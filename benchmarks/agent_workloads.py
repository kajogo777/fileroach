"""Measure when coding-agent edits and checkpoint artifacts become usable on a peer."""

import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
from queue import Queue
import random
import re
import select
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import threading
import time

from local_latency import summary
from native_workloads import NativeSession
from reliability_compare import Suite

from fileroach_runner import fileroach_flush, wait_for_live_ready

MODEL = "checkpoints/model.safetensors"
WORKFLOWS = ("patch", "generate", "upload", "download")
REPLACEMENTS = ("checkpoint-patch", "checkpoint-rewrite")


WATCH = """
import hashlib, json, sys, time
from pathlib import Path

root = Path(sys.argv[1])
pending = json.loads(sys.stdin.readline())
print('ready', flush=True)
deadline = time.monotonic() + (int(sys.argv[2]) if len(sys.argv) > 2 else 120)
while pending and time.monotonic() < deadline:
    for label, files in list(pending.items()):
        for name, expected in list(files.items()):
            path = root / name
            try:
                if expected is None:
                    visible = not path.exists()
                elif isinstance(expected, int):
                    visible = path.stat().st_size == expected
                elif isinstance(expected, dict):
                    tail = bytes.fromhex(expected['tail'])
                    with path.open('rb') as stream:
                        visible = False
                        if stream.seek(0, 2) == expected['size']:
                            stream.seek(-len(tail), 2)
                            visible = stream.read() == tail
                else:
                    visible = hashlib.sha256(path.read_bytes()).hexdigest() == expected
            except FileNotFoundError:
                visible = False
            if visible:
                del files[name]
        if not files:
            print(label, flush=True)
            del pending[label]
    if pending:
        time.sleep(.002)
if pending:
    raise SystemExit(f'file expectations not met: {list(pending)}')
"""

GENERATOR = """from pathlib import Path
directory = Path("generated")
directory.mkdir(exist_ok=True)
for index in range(600):
    fields = ''.join(f"    field_{field}: int\\n" for field in range(60))
    text = f"from typing import TypedDict\\n\\nclass Request{index}(TypedDict):\\n" + fields
    (directory / f"schema_{index:03}.py").write_text(text)
"""

BASE_TEST = """import unittest
from app import value

class TestPatch(unittest.TestCase):
    def test_value(self):
        self.assertEqual(value(), 1)
"""
PATCH_TEST = BASE_TEST.replace("value(), 1", "value(), 2") + """
    def test_rename_and_delete(self):
        from pathlib import Path
        self.assertTrue(Path("renamed.py").is_file())
        self.assertFalse(Path("legacy.py").exists())
"""


def digest(data):
    return hashlib.sha256(data).hexdigest()


def write(root, files, scratch):
    for name, body in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        scratch.write_bytes(body)
        scratch.replace(path)


@contextmanager
def watching(command, expectations, *, timeout=125):
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as monitor:
        reader = None
        try:
            monitor.stdin.write(json.dumps(expectations) + "\n")
            monitor.stdin.close()
            assert select.select([monitor.stdout], [], [], 15)[0]
            assert monitor.stdout.readline().strip() == "ready"
            arrivals = Queue()

            def collect():
                for line in monitor.stdout:
                    arrivals.put((line.strip(), time.monotonic()))
                arrivals.put((None, time.monotonic()))

            reader = threading.Thread(target=collect)
            reader.start()

            def receive():
                observed = {}
                for _ in expectations:
                    label, arrived = arrivals.get(timeout=timeout)
                    if label is None:
                        raise RuntimeError(f"file monitor exited before observing {expectations.keys() - observed.keys()}")
                    assert label in expectations and label not in observed, (label, expectations.keys())
                    observed[label] = arrived
                return observed

            yield receive
            assert monitor.wait(timeout=5) == 0
        finally:
            Suite.stop(monitor)
            if reader is not None:
                reader.join()


class Workflows(Suite):
    def module_path(self, index):
        if self.args.modules <= 300:
            return f"modules/module_{index:03}.py"
        return f"modules/module_{index // 100:03}/part_{index:05}.py"

    def prepare_workspace_assets(self):
        assets = self.base / "assets"
        assets.mkdir()
        self.assets = {}
        rng = random.Random(382)
        remaining = self.args.workspace_mib
        while remaining:
            count = min(64, remaining)
            name = f"assets/shard-{len(self.assets):03}.bin"
            path = self.base / name
            checksum = hashlib.sha256()
            with path.open("wb") as output:
                for _ in range(count):
                    block = rng.randbytes(2**20)
                    output.write(block)
                    checksum.update(block)
            self.assets[name] = path.stat().st_size, checksum.hexdigest()
            remaining -= count

    def monitor(self, peer, timeout=120):
        return [*self.ssh, f"python3 -u -c {shlex.quote(WATCH)} {peer} {timeout}"]

    def rsync(self, local, peer, *, download=False, checksum=True):
        endpoints = [str(local) + "/", f"{self.args.ssh_host}:{peer}/"]
        if download:
            endpoints.reverse()
        subprocess.run(
            [self.args.rsync, "-a", "--delete", *(["--checksum"] if checksum else []),
             "--rsh=" + shlex.join(self.ssh[:-1]),
             f"--rsync-path={shlex.quote(self.args.rsync_agent)}", *endpoints],
            check=True, capture_output=True, timeout=120,
        )

    def rsync_same_timestamp(self):
        local, peer = self.fixture("rsync", "same-timestamp")
        target = local / "document"
        before = target.read_bytes()
        after = b"X" + before[1:]
        self.rsync(local, peer, checksum=False)
        earlier = target.stat()
        write(local, {"document": after}, self.base / "atomic-save")
        os.utime(target, ns=(earlier.st_atime_ns, earlier.st_mtime_ns))
        self.rsync(local, peer, checksum=False)
        quick_copy = self.peer_bytes(peer) == after
        self.rsync(local, peer)
        assert self.peer_bytes(peer) == after
        return dict(tool="rsync", task="same_timestamp_probe", default_synced_edit=quick_copy,
                    checksum_synced_edit=True)

    @contextmanager
    def workspace(self, tool, task, trial, existing_checkpoint=None):
        local, peer = self.fixture(tool, f"{task}-{trial}")
        scratch = self.base / "atomic-save"
        files = {self.module_path(i): f"VALUE = {i}\n".encode() for i in range(self.args.modules)}
        files.update({
            "app.py": b"def value():\n    return 1\n",
            "test_app.py": BASE_TEST.encode(),
            "legacy.py": b"OLD = True\n",
            "generate.py": GENERATOR.encode(),
            **{f"probe_{i}.py": b"REVISION = 'before'\n" for i in range(self.args.probes)},
        })
        write(local, files, scratch)
        expectations = {name: digest(body) for name, body in files.items()}
        if self.assets:
            (local / "assets").mkdir()
            for name, (size, _) in self.assets.items():
                os.link(self.base / name, local / name)
                expectations[name] = size
        if existing_checkpoint is not None:
            # Establish the shared checkpoint outside the timed overwrite.
            (local / MODEL).parent.mkdir()
            shutil.copyfile(existing_checkpoint, local / MODEL)
            with existing_checkpoint.open("rb") as model:
                self.remote(f"mkdir {peer}/checkpoints && cat > {peer}/{MODEL}", stdin=model)
            expectations[MODEL] = existing_checkpoint.stat().st_size
        with ExitStack() as stack:
            with watching(self.monitor(peer), {"baseline": expectations}) as receive:
                started = time.monotonic()
                if tool == "rsync":
                    self.rsync(local, peer)
                elif tool == "fileroach" and self.args.native:
                    work = Path(tempfile.mkdtemp(prefix="native.", dir=self.base))
                    active = NativeSession(self.args.fileroach, self.ssh, self.transport,
                                           f"{self.remote_root}/fileroach", peer, local, work)
                    stack.callback(active.close)
                    process, log = active.process, active.log
                else:
                    process, log = stack.enter_context(self.benchmark_sync(tool, local, peer))
                seed_visible = receive()["baseline"] - started
            if tool == "fileroach":
                if self.args.native:
                    active.ready()
                    command = [self.args.fileroach, "flush", "--config", active.config, "--timeout", "30"]
                    env = active.env
                else:
                    wait_for_live_ready(self.args.fileroach, process, log)
                    command = fileroach_flush(self.args.fileroach, local)
                    env = os.environ | {"FILEROACH_STATE_DIR": str(self.base / "state")}
                subprocess.run(command, check=True, capture_output=True, env=env, timeout=35)
            elif tool == "mutagen":
                self.mutagen(local, "sync", "flush", local.name)
            elif tool in ("tomo", "syncthing"):
                time.sleep(.35)
            seed = {}
            if self.assets:
                binary_bytes = sum(size for size, _ in self.assets.values())
                verified = self.remote(f"cd {peer} && sha256sum assets/shard-*.bin").decode().splitlines()
                assert dict(line.split()[::-1] for line in verified) == {
                    name: checksum for name, (_, checksum) in self.assets.items()
                }
                seed = dict(workspace_asset_bytes=binary_bytes, workspace_modules=self.args.modules,
                            workspace_seed_visible_seconds=seed_visible, workspace_assets_verified=True)
            measure_resources = tool == "fileroach" and self.args.native and self.args.measure_unloaded
            if measure_resources:
                before = active.mark_resources()
            try:
                yield local, peer, scratch, seed
            except Exception:
                if tool == "fileroach" and self.args.native:
                    print(active.log.read_text()[-3000:], file=sys.stderr)
                    print(active.remote_log.read_text()[-3000:], file=sys.stderr)
                raise
            if tool in ("fileroach", "tomo", "syncthing"):
                assert process.poll() is None, log.read_text()[-3000:]
            if measure_resources:
                seed["native_resources"] = active.resources(before)

    def patch_and_test(self, tool, local, peer, scratch):
        changed = {self.module_path(i): f"VALUE = {i + 1000}\n".encode() for i in range(24)}
        changed.update({"app.py": b"def value():\n    return 2\n", "test_app.py": PATCH_TEST.encode()})
        expected = {name: digest(body) for name, body in changed.items()}
        expected["renamed.py"] = digest(b"OLD = True\n")
        expected["legacy.py"] = None
        with watching(self.monitor(peer), {"patch": expected}) as receive:
            start = time.monotonic()
            write(local, changed, scratch)
            (local / "legacy.py").rename(local / "renamed.py")
            if tool == "rsync":
                self.rsync(local, peer)
            arrival = receive()["patch"]
        self.remote(f"cd {peer} && python3 -B -m unittest -q")
        return dict(paths=len(expected), visible_ms=(arrival - start) * 1000,
                    tests_passed_ms=(time.monotonic() - start) * 1000)

    def generate(self, tool, local, peer):
        # Compute the exact expected output once outside the measured workspace.
        reference = self.base / "generated-reference"
        if not reference.exists():
            reference.mkdir()
            subprocess.run([sys.executable, "-c", GENERATOR], cwd=reference, check=True)
        expected = {str(path.relative_to(reference)): digest(path.read_bytes())
                    for path in (reference / "generated").glob("*.py")}
        with watching(self.monitor(peer), {"generated": expected}) as receive:
            start = time.monotonic()
            subprocess.run([sys.executable, "generate.py"], cwd=local, check=True)
            produced = time.monotonic()
            if tool == "rsync":
                self.rsync(local, peer)
            arrival = receive()["generated"]
        self.remote(f"cd {peer} && python3 -B -c " + shlex.quote(
            "from generated.schema_599 import Request599; assert len(Request599.__annotations__) == 60"))
        imported = time.monotonic()
        verify = """
import hashlib, json, sys
from pathlib import Path

expected = json.load(sys.stdin)
files = sorted(str(path) for path in Path('generated').glob('*.py'))
if files != sorted(expected):
    raise SystemExit('generated file set changed after arrival')
for name in files:
    if hashlib.sha256(Path(name).read_bytes()).hexdigest() != expected[name]:
        raise SystemExit(f'generated file changed after arrival: {name}')
"""
        self.remote(f"cd {peer} && python3 -c {shlex.quote(verify)}", input=json.dumps(expected).encode())
        return dict(files=len(expected), generation_ms=(produced - start) * 1000,
                    visible_ms=(arrival - start) * 1000,
                    import_passed_ms=(imported - start) * 1000, sha256_verified=True)

    def edit_probes(self, local, scratch, edits):
        issued = {}
        for name, body in edits.items():
            time.sleep(self.args.probe_interval)
            issued[name] = time.monotonic()
            write(local, {name: body}, scratch)
        return issued

    def checkpoint(self, tool, local, peer, scratch, checkpoint, size, checksum, download):
        model = MODEL
        staged = self.base / "publish-model.safetensors"
        names = [f"probe_{i}.py" for i in range(self.args.probes)] if tool != "rsync" else []
        edits = {
            name: f"REVISION = '{i:04}-during-checkpoint'".encode().ljust(self.args.probe_bytes, b"#") + b"\n"
            for i, name in enumerate(names)
        }
        unloaded = None
        if self.args.measure_unloaded and names:
            baseline = {name: body.replace(b"during", b"before") for name, body in edits.items()}
            with watching(self.monitor(peer), {name: {name: digest(body)} for name, body in baseline.items()}) as receive:
                began = self.edit_probes(local, scratch, baseline)
                finished = receive()
            unloaded = summary([(finished[name] - began[name]) * 1000 for name in names])
        if download:
            remote_staged = f"{self.remote_root}/publish-model"
            with checkpoint.open("rb") as source:
                self.remote(f"cat > {remote_staged} && sync -d {remote_staged}", stdin=source)
        else:
            shutil.copyfile(checkpoint, staged)
            with staged.open("rb") as contents:
                os.fsync(contents.fileno())
        model_watch = {"checkpoint": {model: size}}
        probe_watch = {name: {name: digest(body)} for name, body in edits.items()}
        timeout = self.args.artifact_timeout
        model_receiver = ([sys.executable, "-u", "-c", WATCH, local, str(timeout)] if download
                          else self.monitor(peer, timeout))
        with ExitStack() as stack:
            if download:
                model_arrivals = stack.enter_context(watching(model_receiver, model_watch, timeout=timeout + 5))
                probe_arrivals = stack.enter_context(watching(self.monitor(peer, timeout), probe_watch,
                                                              timeout=timeout + 5))
            else:
                model_arrivals = stack.enter_context(watching(model_receiver, model_watch | probe_watch,
                                                              timeout=timeout + 5))
            start = time.monotonic()
            if download:
                self.remote(f"mkdir -p {peer}/checkpoints && mv {self.remote_root}/publish-model {peer}/{model}")
            else:
                (local / "checkpoints").mkdir()
                staged.replace(local / model)
            issued = self.edit_probes(local, scratch, edits)
            staged_during_edits = None
            if self.args.measure_unloaded:
                if download:
                    staged_during_edits = max((path.stat().st_size for path in (local / ".fileroach").glob("stage-*")),
                                             default=0)
                else:
                    observed = self.remote(f"find {peer}/.fileroach -name 'stage-*' -type f -printf '%s\\n'")
                    staged_during_edits = max(map(int, observed.split()), default=0)
            if tool == "rsync":
                self.rsync(local, peer, download=download)
            arrivals = model_arrivals()
            if download:
                arrivals.update(probe_arrivals())
        complete = arrivals.pop("checkpoint")
        if download:
            with (local / model).open("rb") as contents:
                actual = hashlib.file_digest(contents, "sha256").hexdigest()
        else:
            actual = self.remote(f"sha256sum {peer}/{model}").decode().split()[0]
        assert actual == checksum, (tool, model)
        overlapping = [name for name in edits if issued[name] < complete]
        return dict(artifact_bytes=size, artifact_visible_seconds=complete - start, sha256_verified=True,
                    unloaded_edit_latency=unloaded, staged_bytes_during_edits=staged_during_edits,
                    source_edits_during_transfer=len(overlapping),
                    source_edits_arrived_before_artifact=sum(arrivals[name] < complete for name in overlapping),
                    source_edit_latency=summary([(arrivals[name] - issued[name]) * 1000
                                                 for name in overlapping]) if overlapping else None)

    def replace_checkpoint(self, tool, local, peer, checkpoint, size, checksum, changed_bytes):
        staged = self.base / "publish-model.safetensors"
        shutil.copyfile(checkpoint, staged)
        with staged.open("rb") as model:
            model.seek(-32, os.SEEK_END)
            tail = model.read().hex()
        with watching(self.monitor(peer), {"checkpoint": {MODEL: {"size": size, "tail": tail}}}) as receive:
            start = time.monotonic()
            staged.replace(local / MODEL)
            if tool == "rsync":
                self.rsync(local, peer)
            arrival = receive()["checkpoint"]
        actual = self.remote(f"sha256sum {peer}/{MODEL}").decode().split()[0]
        assert actual == checksum, (tool, MODEL)
        return dict(artifact_bytes=size, changed_payload_bytes=changed_bytes,
                    artifact_visible_seconds=arrival - start, sha256_verified=True)


def checkpoint_digest(path):
    with path.open("rb") as data:
        return path.stat().st_size, hashlib.file_digest(data, "sha256").hexdigest()


def make_checkpoint(path, mebibytes, seed=732):
    count = mebibytes * 2**20
    header = json.dumps({"weights": {"dtype": "U8", "shape": [count], "data_offsets": [0, count]}}).encode()
    rng = random.Random(seed)
    with path.open("wb") as output:
        output.write(struct.pack("<Q", len(header)) + header)
        for _ in range(mebibytes):
            output.write(rng.randbytes(2**20))
    return checkpoint_digest(path)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fileroach", type=Path)
    parser.add_argument("fileroach_agent", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--tomo", type=Path)
    parser.add_argument("--mutagen", type=Path)
    parser.add_argument("--syncthing", type=Path)
    parser.add_argument("--syncthing-agent", type=Path)
    parser.add_argument("--syncthing-host")
    parser.add_argument("--rsync", type=Path)
    parser.add_argument("--rsync-agent")
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--checkpoint-mib", type=int, default=256)
    parser.add_argument("--checkpoint-file", type=Path, help="existing checkpoint for upload and download tasks")
    parser.add_argument("--artifact-timeout", type=int, default=120, help="seconds to observe a published artifact")
    parser.add_argument("--disk-backed", action="store_true", help="use the peer's home directory instead of /tmp")
    parser.add_argument("--probes", type=int, default=8)
    parser.add_argument("--probe-bytes", type=int, default=0, help="minimum bytes per foreground save")
    parser.add_argument("--probe-interval", type=float, default=.035, help="seconds between foreground saves")
    parser.add_argument("--measure-unloaded", action="store_true", help="time the same edits before the bulk transfer")
    parser.add_argument("--modules", type=int, default=300)
    parser.add_argument("--workspace-mib", type=int, default=0)
    parser.add_argument("--tasks", choices=WORKFLOWS + REPLACEMENTS, nargs="+", default=WORKFLOWS)
    parser.add_argument("--rtt-ms", type=float, default=0)
    parser.add_argument("--mbps", type=float, default=0)
    parser.add_argument("--native", action="store_true", help="use native encrypted Fileroach peers")
    parser.add_argument("--ssh-carrier", action="store_true", help="carry the native encrypted protocol over SSH")
    args = parser.parse_args()
    if min(args.trials, args.checkpoint_mib, args.probes) < 1 or args.rsync and not args.rsync_agent:
        parser.error("positive trial, size and probe counts are required, plus --rsync-agent with --rsync")
    if args.modules < 24 or args.workspace_mib < 0:
        parser.error("workspace requires at least 24 modules and a nonnegative asset size")
    if args.artifact_timeout < 1:
        parser.error("--artifact-timeout must be positive")
    if args.checkpoint_file and (set(args.tasks).isdisjoint(("upload", "download"))
                                 or set(args.tasks).intersection(REPLACEMENTS)):
        parser.error("--checkpoint-file requires upload or download and cannot be used with replacement tasks")
    if (min(args.rtt_ms, args.mbps) < 0 or (args.rtt_ms and not args.mbps)
            or (args.mbps and (args.tomo or args.mutagen or args.syncthing or args.rsync))):
        parser.error("shaping requires a positive bandwidth and a Fileroach-only run")
    if args.syncthing and not args.syncthing_agent:
        parser.error("--syncthing-agent is required with --syncthing")
    if args.native and args.mbps and not args.ssh_carrier:
        parser.error("the SSH traffic shaper requires --ssh-carrier in native mode")
    if args.ssh_carrier and not args.native:
        parser.error("--ssh-carrier requires --native")
    if min(args.probe_bytes, args.probe_interval) < 0:
        parser.error("foreground save size and interval must be nonnegative")
    NativeSession.ssh_carrier = args.ssh_carrier
    args.syncthing_host = args.syncthing_host or args.ssh_host.split("@")[-1] + ".orb.local"
    tools = [tool for tool in ("fileroach", "tomo", "rsync", "mutagen", "syncthing") if getattr(args, tool)]
    for name in (*tools, "fileroach_agent", "syncthing_agent"):
        if getattr(args, name):
            setattr(args, name, getattr(args, name).resolve(strict=True))
    if args.checkpoint_file:
        args.checkpoint_file = args.checkpoint_file.resolve(strict=True)
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]
    template = '.fileroach-agent-workloads.XXXXXXXX'
    location = f'"$HOME/{template}"' if args.disk_backed else f'/tmp/{template}'
    root = subprocess.check_output([*ssh, f"mktemp -d {location}"], text=True).strip()
    if not re.fullmatch(r"/[./_a-zA-Z0-9-]+/\.fileroach-agent-workloads\.[a-zA-Z0-9]{8}", root):
        raise RuntimeError(f"unexpected remote temporary directory: {root!r}")
    try:
        with tempfile.TemporaryDirectory(prefix="flow.", dir="/tmp") as tmp:
            suite = Workflows(args, Path(tmp), root)
            if args.disk_backed and suite.remote(f"stat -f -c %T {root}").strip() in (b"tmpfs", b"ramfs"):
                raise RuntimeError("the benchmark needs a disk-backed peer")
            if args.mbps:
                suite.transport = [sys.executable, Path(__file__).with_name("shape.py"),
                                   "--rtt-ms", str(args.rtt_ms), "--mbps", str(args.mbps), "--", *ssh]
            suite.remote(f"cat > {root}/fileroach && chmod 700 {root}/fileroach",
                         input=args.fileroach_agent.read_bytes())
            if args.syncthing:
                suite.remote(f"cat > {root}/syncthing && chmod 700 {root}/syncthing",
                             input=args.syncthing_agent.read_bytes())
            suite.prepare_workspace_assets()
            checkpoint = suite.base / "checkpoint"
            if args.checkpoint_file:
                checkpoint = args.checkpoint_file
                size, checksum = checkpoint_digest(checkpoint)
            elif any(task not in ("patch", "generate") for task in args.tasks):
                size, checksum = make_checkpoint(checkpoint, args.checkpoint_mib)
            versions = {}
            if "checkpoint-patch" in args.tasks:
                patched = suite.base / "checkpoint-patch"
                shutil.copyfile(checkpoint, patched)
                with patched.open("r+b") as output:
                    output.seek(-2**20, os.SEEK_END)
                    output.write(random.Random(733).randbytes(2**20))
                versions["checkpoint-patch"] = (patched, *checkpoint_digest(patched), 2**20)
            if "checkpoint-rewrite" in args.tasks:
                rewritten = suite.base / "checkpoint-rewrite"
                versions["checkpoint-rewrite"] = (rewritten, *make_checkpoint(rewritten, args.checkpoint_mib, 734),
                                                  args.checkpoint_mib * 2**20)
            if args.rsync and "patch" in args.tasks:
                print(json.dumps(suite.rsync_same_timestamp()), flush=True)
            for trial in range(args.trials):
                start = trial % len(tools)
                for tool in tools[start:] + tools[:start]:
                    for task in args.tasks:
                        existing_checkpoint = checkpoint if task in REPLACEMENTS else None
                        with suite.workspace(tool, task, trial, existing_checkpoint) as (local, peer, scratch, seed):
                            if task == "patch":
                                result = suite.patch_and_test(tool, local, peer, scratch)
                            elif task == "generate":
                                result = suite.generate(tool, local, peer)
                            elif task in REPLACEMENTS:
                                result = suite.replace_checkpoint(tool, local, peer, *versions[task])
                            else:
                                result = suite.checkpoint(tool, local, peer, scratch, checkpoint, size,
                                                          checksum, download=task == "download")
                        print(json.dumps(dict(tool=tool, task=task, trial=trial, **result, **seed)), flush=True)
                        suite.remote(f"rm -rf {peer}")
                        shutil.rmtree(local)
    finally:
        subprocess.run([*ssh, f"rm -rf {root}"], check=True, timeout=30)


if __name__ == "__main__":
    main()
