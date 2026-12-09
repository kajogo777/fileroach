"""Time a real Linux source release switch, remote test build, and archive publication."""

import argparse
from contextlib import ExitStack, contextmanager
import hashlib
import json
import os
from pathlib import Path
from queue import Empty
import re
import shlex
import stat
import subprocess
import sys
import tempfile
import time

from agent_workloads import watching
from native_workloads import NativeSession
from reliability_compare import Suite

from fileroach_runner import fileroach_flush, uses_config, wait_for_live_ready

ARTIFACT = "linux-source.tar.gz"
SELFTESTS = ("vdso_test_gettimeofday", "vdso_test_clock_getres")
TIMEOUT = 300

# Run on the peer. The seed watcher uses metadata, then a separate pass reads and
# verifies every tracked file. The branch and edit watchers verify content as it arrives.
OBSERVE = """
import hashlib, json, os, stat, sys, time
from pathlib import Path

root = Path(sys.argv[1])

def matches(name, expected):
    path = root / name
    if expected is None:
        return not os.path.lexists(path)
    try:
        mode = path.lstat().st_mode
        if isinstance(expected, str):
            return stat.S_ISLNK(mode) and os.readlink(path) == expected
        size, executable, digest = expected
        if not stat.S_ISREG(mode) or bool(mode & 0o111) != executable or path.stat().st_size != size:
            return False
        return digest is None or hashlib.sha256(path.read_bytes()).hexdigest() == digest
    except (FileNotFoundError, NotADirectoryError):
        return False

pending = json.load(sys.stdin) if sys.argv[2] == 'verify' else json.loads(sys.stdin.readline())
if sys.argv[2] == 'verify':
    mismatches = [name for name, data in pending.items() if not matches(name, data)]
    missing_links = [name for name in mismatches if isinstance(pending[name], str)
                     and not os.path.lexists(root / name)]
    failures = sorted(set(mismatches) - set(missing_links))
    if failures:
        raise SystemExit(f'{len(failures)} verification failures: {failures[:12]}')
    print(json.dumps({'verified_count': len(pending) - len(missing_links),
                      'missing_links': missing_links}), flush=True)
    raise SystemExit

print('ready', flush=True)
deadline = time.monotonic() + int(sys.argv[3])
while pending and time.monotonic() < deadline:
    for label, paths in list(pending.items()):
        for name, expected in list(paths.items()):
            if matches(name, expected):
                del paths[name]
        if not paths:
            print(label, flush=True)
            del pending[label]
    if pending:
        time.sleep(.01)
if pending:
    raise SystemExit(f'waiting for {sum(map(len, pending.values()))} files: '
                     f'{[(label, list(paths)[:5]) for label, paths in pending.items()][:12]}')
"""


def run(command, **kwargs):
    return subprocess.run(command, check=True, timeout=TIMEOUT, **kwargs)


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def entry(path):
    if path.is_symlink():
        return os.readlink(path)
    if not path.is_file():
        return None
    metadata = path.stat()
    return metadata.st_size, bool(metadata.st_mode & 0o111), digest(path)


def paths(output):
    return [os.fsdecode(item) for item in output.split(b"\0") if item]


class Kernel:
    def __init__(self, args, directory):
        self.directory = directory
        self.tree = directory / "linux"
        self.tree.mkdir()
        self.archive = directory / "package.tar.gz"
        (directory / "CaseProbe").touch()
        if (directory / "caseprobe").exists():
            raise ValueError("--scratch must be on a case-sensitive filesystem for Linux source")

        self.git_command = ["git", f"--git-dir={directory / 'git'}", f"--work-tree={self.tree}",
                            "-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false",
                            "-c", "core.autocrlf=false", "-c", "user.name=Fileroach Benchmark",
                            "-c", "user.email=benchmark@localhost"]
        self.extract(args.archive)
        if args.seed_only:
            self.base = {str(path.relative_to(self.tree)): info for path in self.tree.rglob("*")
                         if (info := entry(path)) is not None}
            self.load_seed_manifest()
        else:
            self.prepare_fixture(args.patch)
            self.load_manifests()

    def extract(self, archive):
        print("Extracting Linux 6.12", file=sys.stderr, flush=True)
        run(["tar", "-xf", archive, "--strip-components=1", "-C", self.tree])

    def prepare_fixture(self, patch_path):
        self.git("init", "--initial-branch=base")
        self.git("add", "--force", "--all")
        self.git("commit", "-qm", "Linux 6.12")
        self.git("switch", "-c", "stable")
        patch = run(["xz", "-dc", patch_path], capture_output=True).stdout
        self.git("apply", "--index", "-", input=patch)
        self.git("commit", "-qm", "Linux 6.12.12")
        with self.archive.open("wb") as package:
            self.git("-c", "tar.fast.tar.gz.command=gzip -1", "archive", "--format=fast.tar.gz",
                     "--prefix=linux-6.12.12/", "stable", stdout=package)

    def load_seed_manifest(self):
        assert len(self.base) > 80_000 and None not in self.base.values()
        # Time the paths every tool can publish, and audit symlinks separately.
        self.seed = {name: info[:2] + (None,) for name, info in self.base.items() if isinstance(info, tuple)}

    def load_manifests(self):
        self.git("switch", "base")
        self.base = {name: entry(self.tree / name) for name in paths(self.git("ls-files", "-z"))}
        self.load_seed_manifest()
        self.git("switch", "stable")
        changed = paths(self.git("diff", "--no-renames", "--name-only", "-z", "base", "stable"))
        self.changed = {name: entry(self.tree / name) for name in changed}
        self.revision = self.base | self.changed
        self.probes = [name for name in changed if name.startswith("drivers/") and name.endswith(".c")
                       and self.changed[name] is not None][:12]
        assert self.changed and len(self.probes) == 12
        self.package = entry(self.archive)

    def git(self, *command, stdout=subprocess.PIPE, **kwargs):
        return run([*self.git_command, *command], cwd=self.tree, stdout=stdout,
                   stderr=subprocess.PIPE, **kwargs).stdout

    def reset(self):
        self.git("reset", "--hard")
        self.git("clean", "-fdx")
        self.git("switch", "base")

    def prepare_edits(self):
        staged = []
        for index, name in enumerate(self.probes):
            target = self.tree / name
            temporary = self.directory / f"editor-save-{index}"
            temporary.write_bytes(target.read_bytes() + b"\n/* Benchmarked foreground edit. */\n")
            temporary.chmod(stat.S_IMODE(target.stat().st_mode))
            staged.append((name, temporary, entry(temporary)))
        return staged


class Workflow(Suite):
    @contextmanager
    def benchmark_sync(self, tool, local, peer):
        if tool != "fileroach" or not self.args.native:
            with super().benchmark_sync(tool, local, peer) as active:
                yield active
            return
        scratch = Path(tempfile.mkdtemp(prefix="native.", dir=self.base))
        session = NativeSession(self.args.fileroach, self.ssh, self.ssh,
                                f"{self.remote_root}/fileroach", peer, local, scratch)
        try:
            self.native_session = session
            yield session.process, session.log
        finally:
            session.close()

    def command(self, command):
        return [*self.ssh, command]

    def observe(self, peer, mode):
        return self.command(shlex.join(["python3", "-u", "-c", OBSERVE, peer, mode, str(TIMEOUT)]))

    def verify(self, peer, manifest, *, allow_missing_links=False):
        answer = run(self.observe(peer, "verify"), input=json.dumps(manifest).encode(), capture_output=True)
        result = json.loads(answer.stdout)
        missing = result["missing_links"]
        assert not missing or allow_missing_links, missing[:12]
        assert result["verified_count"] + len(missing) == len(manifest)
        return len(missing)

    def fileroach_diagnostics(self, log):
        with log.open(errors="replace") as events:
            for line in events:
                if "Reconnecting to the remote" in line or "Retrying peer connection" in line:
                    yield {"retry": line.strip()}
                elif '"action":"conflict"' in line:
                    try:
                        yield json.loads(line)["change"]
                    except (json.JSONDecodeError, KeyError):
                        continue

    def seed_profile(self, process, log):
        deadline = time.monotonic() + TIMEOUT
        while True:
            output = log.read_text(errors="replace")
            ready = output.find('"type":"ready"')
            if ready >= 0:
                break
            if process.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError("Fileroach did not report seed ready")
            time.sleep(.05)
        totals = {}
        for label, elapsed in re.findall(r"^kernel-seed-profile ([a-z_]+) (\d+)$", output[:ready], re.M):
            phase = totals.setdefault(label, {"samples": 0, "total_us": 0})
            phase["samples"] += 1
            phase["total_us"] += int(elapsed)
        if not totals:
            raise RuntimeError("seed profiling needs binaries built with the kernel seed profile patch")
        return totals

    def rsync(self, local, peer, *, checksum=False):
        return run([self.args.rsync, "-a", "--delete", *(["--checksum"] if checksum else []),
                    "--rsh=" + shlex.join(self.ssh[:-1]),
                    f"--rsync-path={shlex.quote(self.args.rsync_agent)}",
                    f"{local}/", f"{self.args.ssh_host}:{peer}/"], capture_output=True)

    def settle(self, tool, local, process, log):
        if tool == "fileroach":
            if self.args.native:
                session = self.native_session
                run([self.args.fileroach, "flush", "--config", session.config], env=session.env, capture_output=True)
            else:
                env = os.environ | {"FILEROACH_STATE_DIR": str(self.base / "state")}
                run(fileroach_flush(self.args.fileroach, local), env=env, capture_output=True)
        elif tool == "mutagen":
            self.mutagen(local, "sync", "flush", local.name)
        elif tool in ("tomo", "syncthing"):
            time.sleep(.5)
        if process is not None and process.poll() is not None:
            raise RuntimeError(log.read_text(errors="replace")[-2500:])

    def build_and_test(self, peer, output):
        programs = [f"{output}/{name}" for name in SELFTESTS]
        make = shlex.join(["make", "-j2", "-C", f"{peer}/tools/testing/selftests/vDSO",
                           f"OUTPUT={output}", *programs])
        result = self.remote(" && ".join([f"mkdir {shlex.quote(output)}", make, *programs]))
        for name in SELFTESTS:
            assert name.encode() in result
        assert result.count(b"[PASS]") == 7 and b"[FAIL]" not in result

    def artifact(self, kernel, tool, peer):
        edits = kernel.prepare_edits() if tool != "rsync" else []
        ready = {name: {name: info} for name, _, info in edits}
        ready["artifact"] = {ARTIFACT: kernel.package[:2] + (None,)}
        staged = kernel.directory / "publish"
        os.link(kernel.archive, staged)
        with watching(self.observe(peer, "watch"), ready, timeout=TIMEOUT + 5) as receive:
            published = time.monotonic()
            staged.replace(kernel.tree / ARTIFACT)
            initiated = {}
            if tool == "rsync":
                self.rsync(kernel.tree, peer)
            for index, (name, temporary, _) in enumerate(edits):
                time.sleep(max(0, published + .12 + index * .035 - time.monotonic()))
                initiated[name] = time.monotonic()
                temporary.replace(kernel.tree / name)
            observed = receive()
        self.verify(peer, {ARTIFACT: kernel.package, **{name: info for name, _, info in edits}})
        latencies = [observed[name] - initiated[name] for name, _, _ in edits]
        return dict(archive_visible_s=observed["artifact"] - published, archive_verified=True,
                    foreground_latency_ms=[1000 * delay for delay in latencies],
                    foreground_ahead=sum(observed[name] < observed["artifact"] for name, _, _ in edits))

    def trial(self, kernel, tool, trial):
        if not self.args.seed_only:
            kernel.reset()
        peer = f"{self.remote_root}/{tool}-{trial}"
        output = f"{peer}-build"
        self.remote(f"mkdir {shlex.quote(peer)}")
        row = dict(tool=tool, trial=trial)
        phase = "seed"
        process, log = None, None
        try:
            with ExitStack() as stack:
                with watching(self.observe(peer, "watch"), {"seed": kernel.seed}, timeout=TIMEOUT + 5) as receive:
                    started = time.monotonic()
                    if tool == "rsync":
                        self.rsync(kernel.tree, peer)
                    else:
                        process, log = stack.enter_context(self.benchmark_sync(tool, kernel.tree, peer))
                    row["seed_visible_s"] = receive()["seed"] - started
                if tool == "fileroach":
                    wait_for_live_ready(self.args.fileroach, process, log, timeout=TIMEOUT)
                    if self.args.seed_only and uses_config(self.args.fileroach):
                        row["durable_ready_s"] = time.monotonic() - started
                if tool == "fileroach" and self.args.seed_profile:
                    row["seed_profile"] = self.seed_profile(process, log)
                self.settle(tool, kernel.tree, process, log)
                missing = self.verify(peer, kernel.base, allow_missing_links=tool == "tomo")
                row.update(seed_verified=missing == 0, seed_missing_symlinks=missing)
                seed_result = f"{missing} symlinks missing" if missing else "verified"
                print(f"{tool} #{trial}: seed at {row['seed_visible_s']:.2f}s ({seed_result})",
                      file=sys.stderr, flush=True)
                if self.args.seed_only:
                    return row

                phase = "switch"
                changed = {name: info for name, info in kernel.changed.items() if not isinstance(info, str)}
                with watching(self.observe(peer, "watch"), {"switch": changed}, timeout=TIMEOUT + 5) as receive:
                    started = time.monotonic()
                    kernel.git("switch", "stable")
                    row["checkout_s"] = time.monotonic() - started
                    if tool == "rsync":
                        self.rsync(kernel.tree, peer, checksum=True)
                    visible = receive()["switch"]
                self.build_and_test(peer, output)
                row.update(switch_visible_s=visible - started,
                           switch_to_tests_s=time.monotonic() - started, tests_passed=True)
                self.settle(tool, kernel.tree, process, log)
                missing = self.verify(peer, kernel.revision, allow_missing_links=tool == "tomo")
                row.update(switch_verified=missing == 0, switch_missing_symlinks=missing)
                switch_result = f"{missing} symlinks missing" if missing else "verified"
                print(f"{tool} #{trial}: remote tests passed ({switch_result})", file=sys.stderr, flush=True)
                phase = "archive"
                row.update(self.artifact(kernel, tool, peer))
                self.settle(tool, kernel.tree, process, log)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired, AssertionError, Empty, OSError,
                RuntimeError) as error:
            row["error"] = f"{type(error).__name__}: {error}"[-1200:]
            row["failed_phase"] = phase
            if getattr(error, "stderr", None):
                row["stderr"] = error.stderr.decode(errors="replace")[-1800:]
            if log is not None and log.is_file():
                with log.open("rb") as log_reader:
                    log_reader.seek(max(0, log.stat().st_size - 2500))
                    row["sync_log_tail"] = log_reader.read().decode(errors="replace")
        finally:
            self.remote(f"rm -rf -- {shlex.quote(peer)} {shlex.quote(output)}")
            if tool == "fileroach" and log is not None:
                diagnostics = list(self.fileroach_diagnostics(log))
                if diagnostics:
                    row["fileroach_diagnostics"] = diagnostics
        return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path, help="official linux-6.12.tar.xz")
    parser.add_argument("patch", type=Path, help="official patch-6.12.12.xz")
    parser.add_argument("fileroach", type=Path)
    parser.add_argument("fileroach_agent", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--scratch", type=Path, required=True, help="local case-sensitive filesystem")
    parser.add_argument("--tomo", type=Path)
    parser.add_argument("--mutagen", type=Path)
    parser.add_argument("--syncthing", type=Path)
    parser.add_argument("--syncthing-agent", type=Path)
    parser.add_argument("--syncthing-host")
    parser.add_argument("--rsync", type=Path)
    parser.add_argument("--rsync-agent", default="rsync")
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--seed-only", action="store_true", help="measure and verify only the initial seed")
    parser.add_argument("--native", action="store_true", help="run Fileroach over the native encrypted peer route")
    parser.add_argument("--seed-profile", action="store_true", help="profile only the seed with instrumented Fileroach binaries")
    args = parser.parse_args()
    args.seed_only |= args.seed_profile
    if args.native and (not args.seed_only or args.seed_profile):
        parser.error("--native currently measures the seed-only workload")
    if args.trials < 1:
        parser.error("--trials must be positive")
    if args.seed_profile and (args.tomo or args.rsync or args.mutagen or args.syncthing):
        parser.error("--seed-profile uses only instrumented Fileroach binaries")
    if args.syncthing and not args.syncthing_agent:
        parser.error("--syncthing-agent is required with --syncthing")
    args.syncthing_host = args.syncthing_host or args.ssh_host.split("@")[-1] + ".orb.local"
    tools = ["fileroach", *(tool for tool in ("rsync", "mutagen", "syncthing", "tomo") if getattr(args, tool))]
    for option in ("archive", "patch", "fileroach", "fileroach_agent", "scratch", "tomo", "rsync",
                   "mutagen", "syncthing", "syncthing_agent"):
        if getattr(args, option) is not None:
            setattr(args, option, getattr(args, option).resolve(strict=True))
    with tempfile.TemporaryDirectory(prefix="krn.", dir=args.scratch) as directory:
        root = Path(directory)
        if args.tomo and len(os.fsencode(root / "linux/.tomo/state/ctl.sock")) >= 104:
            parser.error("Tomo needs a shorter --scratch path for its control socket")
        suite = Workflow(args, root, "")
        peer_root = suite.remote('mktemp -d "$HOME/.fileroach-kernel.XXXXXXXX"').decode().strip()
        if not re.fullmatch(r"/[./_a-zA-Z0-9-]+/\.fileroach-kernel\.[a-zA-Z0-9]{8}", peer_root):
            raise RuntimeError(f"unexpected remote temporary directory: {peer_root!r}")
        suite.remote_root = peer_root
        try:
            filesystem = suite.remote(f"findmnt -n -o FSTYPE -T {peer_root}").decode().strip()
            if filesystem in ("tmpfs", "ramfs"):
                raise RuntimeError(f"the benchmark needs a disk-backed peer, got {filesystem}")
            suite.remote(f"cat > {peer_root}/fileroach && chmod 700 {peer_root}/fileroach",
                         input=args.fileroach_agent.read_bytes())
            if args.syncthing:
                suite.remote(f"cat > {peer_root}/syncthing && chmod 700 {peer_root}/syncthing",
                             input=args.syncthing_agent.read_bytes())
            kernel = Kernel(args, root)
            if args.seed_only:
                scenario = "linux-6.12-seed-profile" if args.seed_profile else "linux-6.12-seed"
            else:
                scenario = "linux-6.12-to-6.12.12"
            print(json.dumps(dict(scenario=scenario, peer_filesystem=filesystem,
                                  fileroach_transport="native" if args.native else "ssh",
                                  source_paths=len(kernel.base), source_bytes=sum(
                                      info[0] for info in kernel.base.values() if isinstance(info, tuple)),
                                  symlinks=sum(isinstance(info, str) for info in kernel.base.values()),
                                  changed_paths=None if args.seed_only else len(kernel.changed),
                                  archive_bytes=None if args.seed_only else kernel.package[0],
                                  source_archive_sha256=digest(args.archive), patch_sha256=digest(args.patch),
                                  trials=args.trials, tools=tools)), flush=True)
            failed = False
            for trial in range(args.trials):
                # Rotate order so every tool can run first as well as after a competitor.
                for tool in tools[trial % len(tools):] + tools[:trial % len(tools)]:
                    print(f"Starting {tool} #{trial}", file=sys.stderr, flush=True)
                    row = suite.trial(kernel, tool, trial)
                    print(json.dumps(row), flush=True)
                    failed |= "error" in row
            return int(failed)
        finally:
            suite.remote(f"rm -rf -- {shlex.quote(peer_root)}")


if __name__ == "__main__":
    raise SystemExit(main())
