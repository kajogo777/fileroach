"""Compare default sync behavior on disposable paths on an SSH guest."""

import argparse
from contextlib import contextmanager
from functools import partial
import hashlib
import json
import os
from pathlib import Path
import random
import select
import shlex
import shutil
import subprocess
import tempfile
import time


FILENAME = "document"
BASELINE = b"last synchronized version\n"
LOCAL_EDIT = b"an independent local edit\n"
PEER_EDIT = b"an independent edit on the peer\n"
VERSIONS = {BASELINE: "baseline", LOCAL_EDIT: "local edit", PEER_EDIT: "peer edit"}

# This observer only signals a receiver with the exact disposable workspace as
# its current directory, after observing its file-transfer reads.
CUT_RECEIVER = """
import json, os, pathlib, signal, sys, time
workspace, tool = sys.argv[1:]
target = pathlib.Path(workspace, 'document')
previous = target.read_bytes()
print('ready', flush=True)
end = time.monotonic() + 55
while time.monotonic() < end:
    for process in pathlib.Path('/proc').glob('[0-9]*'):
        try:
            if os.readlink(process / 'cwd') != workspace:
                continue
            args = (process / 'cmdline').read_bytes().split(b'\\0')
            if tool == 'fileroach':
                receiver = b'agent' in args and b'--stdio' in args
            elif tool == 'tomo':
                receiver = b'serve' in args and b'--stdio' in args
            else:
                receiver = b'--server' in args
            if not receiver:
                continue
            read = int((process / 'io').read_text().split('rchar: ')[1].split()[0])
            if read < 8 * 1024 * 1024:
                continue
            if target.stat().st_size != len(previous) or target.read_bytes() != previous:
                raise RuntimeError('the replacement was published before the cut')
            os.kill(int(process.name), signal.SIGKILL)
            print(json.dumps(dict(receiver_read_bytes=read,
                                  previous_bytes_intact=target.read_bytes() == previous)), flush=True)
            sys.exit(0)
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
    time.sleep(.004)
raise RuntimeError('did not observe the receiver transferring the fixture')
"""


class Suite:
    def __init__(self, args, base, remote_root):
        self.args = args
        self.base = base
        self.remote_root = remote_root
        self.ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o",
                    "StrictHostKeyChecking=yes", args.ssh_host]

    def remote(self, command, **kwargs):
        return subprocess.run([*self.ssh, command], check=True,
                              capture_output=True, timeout=30, **kwargs).stdout

    def fixture(self, tool, scenario):
        key = f"{tool}-{scenario}"
        local = self.base / key
        local.mkdir()
        peer = f"{self.remote_root}/{key}"
        self.remote(f"mkdir {peer}")
        (local / FILENAME).write_bytes(BASELINE)
        return local, peer

    @contextmanager
    def run_sync(self, tool, local, peer, *, once=True):
        if tool == "fileroach":
            command = [
                self.args.fileroach, "sync", local, "--json", *(["--once"] if once else []),
                "--exec", "--", *self.ssh,
                f"cd {peer} && exec {self.remote_root}/fileroach agent --stdio --root {peer}",
            ]
        elif tool == "tomo":
            command = [self.args.tomo, "sync", "--plain", f"{self.args.ssh_host}:{peer}"]
        else:
            command = [
                self.args.rsync, "-a", "--rsh=" + shlex.join(self.ssh[:-1]),
                f"--rsync-path=cd {peer} && exec {shlex.quote(self.args.rsync_agent)}",
                str(local) + "/", f"{self.args.ssh_host}:{peer}/",
            ]
        env = os.environ | {"FILEROACH_STATE_DIR": str(self.base / "state")}
        log = self.base / f"{local.name}.log"
        with log.open("wb") as output, subprocess.Popen(
            command, cwd=local, env=env, stdout=output, stderr=output,
        ) as process:
            try:
                yield process, log
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()

    def peer_bytes(self, peer, limit=128):
        return self.remote(f"if test -f {peer}/{FILENAME}; then head -c {limit} {peer}/{FILENAME}; fi")

    def sync_complete(self, tool, local, peer, predicate):
        with self.run_sync(tool, local, peer) as (process, log):
            if tool != "tomo":
                assert process.wait(timeout=60) == 0, log.read_bytes()[-4000:]
            deadline = time.monotonic() + 40
            while not predicate():
                assert time.monotonic() < deadline and (tool != "tomo" or process.poll() is None), (
                    tool, log.read_bytes()[-4000:]
                )
                time.sleep(.025)
            if tool == "tomo":
                # Let the live session checkpoint its index before ending it.
                time.sleep(.35)

    def baseline(self, tool, local, peer):
        self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == BASELINE)

    def interrupted(self, tool, payload, expected_hash):
        local, peer = self.fixture(tool, "interrupt")
        self.baseline(tool, local, peer)
        monitor = [*self.ssh, f"python3 -u -c {shlex.quote(CUT_RECEIVER)} {peer} {tool}"]
        with subprocess.Popen(monitor, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as observer:
            try:
                assert select.select([observer.stdout], [], [], 10)[0] and observer.stdout.readline() == b"ready\n"
                staged = self.base / "replacement"
                shutil.copyfile(payload, staged)
                staged.replace(local / FILENAME)
                with self.run_sync(tool, local, peer):
                    assert select.select([observer.stdout], [], [], 60)[0], tool
                    witness = observer.stdout.readline()
                    if not witness:
                        raise RuntimeError(observer.stderr.read().decode(errors="replace"))
                    cut = json.loads(witness)
                    assert observer.wait(timeout=10) == 0
            finally:
                if observer.poll() is None:
                    observer.terminate()
        def matches():
            return self.remote(f"sha256sum {peer}/{FILENAME}").decode().split()[0] == expected_hash

        if tool == "fileroach":
            with self.run_sync(tool, local, peer) as (process, log):
                status = process.wait(timeout=30)
                assert status in (0, 2), log.read_bytes()[-4000:]
            if status == 2:
                assert self.peer_bytes(peer) == BASELINE
                self.resolve_fileroach(local, peer)
                recovery = "explicit keep-local after conflict"
            else:
                recovery = "converged on restart"
            assert matches()
        else:
            self.sync_complete(tool, local, peer, matches)
            recovery = "converged on restart" if tool == "tomo" else "converged after rerunning copy"
        return dict(tool=tool, scenario="interrupted_replacement", **cut, recovery=recovery,
                    retry_digest_matches=True)

    def resolve_fileroach(self, local, peer):
        with self.run_sync("fileroach", local, peer, once=False) as (process, log):
            deadline = time.monotonic() + 10
            while b'"action":"conflict"' not in log.read_bytes():
                assert time.monotonic() < deadline and process.poll() is None, log.read_bytes()[-2000:]
                time.sleep(.025)
            subprocess.run([self.args.fileroach, "resolve", FILENAME, "--keep", "local",
                            "--workspace", local], check=True, capture_output=True, timeout=30)

    def diverged(self, tool, trial):
        local, peer = self.fixture(tool, f"conflict-{trial}")
        self.baseline(tool, local, peer)
        (local / FILENAME).write_bytes(LOCAL_EDIT)
        self.remote(f"cat > {peer}/{FILENAME}", input=PEER_EDIT)
        result = dict(tool=tool, scenario="offline_divergence", trial=trial)
        if tool == "fileroach":
            with self.run_sync(tool, local, peer) as (process, log):
                assert process.wait(timeout=30) == 2, log.read_bytes()[-4000:]
            assert (local / FILENAME).read_bytes() == LOCAL_EDIT and self.peer_bytes(peer) == PEER_EDIT
            result.update(local="local edit", peer="peer edit", conflict=True)
        elif tool == "tomo":
            self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == (local / FILENAME).read_bytes())
            conflict = json.loads(self.tomo(local, "conflicts", "show", FILENAME, "--json"))
            winner = VERSIONS[(local / FILENAME).read_bytes()]
            result.update(local=winner, peer=winner, conflict=True,
                          conflict_versions={side: self.tomo_version(partial(self.tomo, local),
                                                                    conflict[side]["id"])
                                             for side in ("winner", "loser")},
                          local_history=self.tomo_history(partial(self.tomo, local)),
                          peer_history=self.tomo_history(partial(self.peer_tomo, peer)))
        else:
            self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == LOCAL_EDIT)
            result.update(local="local edit", peer="local edit", conflict=False)
        return result

    def tomo(self, local, *argv):
        return subprocess.check_output([self.args.tomo, *argv], cwd=local,
                                       stderr=subprocess.PIPE, timeout=15)

    def peer_tomo(self, peer, *argv):
        # The bundled agent is installed in each disposable Tomo workspace.
        return self.remote(f"cd {peer} && set -- .tomo/bin/tomo-* && exec \"$1\" {shlex.join(argv)}")

    def tomo_history(self, tomo):
        history = json.loads(tomo("log", FILENAME, "--json"))
        return sorted({self.tomo_version(tomo, entry["id"]) for entry in history if entry["present"]})

    def tomo_version(self, tomo, version):
        return VERSIONS[tomo("restore", FILENAME, "--version", str(version), "--stdout")]

    def replace_peer(self, tool):
        local, peer = self.fixture(tool, "replace")
        self.baseline(tool, local, peer)
        self.remote(f"mv {peer} {peer}-discarded && mkdir {peer}")
        self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == BASELINE)
        assert (local / FILENAME).read_bytes() == BASELINE
        return dict(tool=tool, scenario="empty_replacement_peer", source_preserved=True, reseeded=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fileroach", type=Path)
    parser.add_argument("fileroach_agent", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--tomo", type=Path, required=True)
    parser.add_argument("--rsync", type=Path, required=True)
    parser.add_argument("--rsync-agent", required=True)
    args = parser.parse_args()
    for name in ("fileroach", "fileroach_agent", "tomo", "rsync"):
        setattr(args, name, getattr(args, name).resolve(strict=True))
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]
    prefix = "/tmp/fileroach-reliability."
    remote_root = subprocess.check_output([*ssh, f"mktemp -d {prefix}XXXXXXXX"], text=True).strip()
    assert remote_root.startswith(prefix) and remote_root.removeprefix(prefix).isalnum()
    try:
        # Tomo's control socket needs a short absolute path on macOS.
        with tempfile.TemporaryDirectory(prefix="relay.", dir="/tmp") as directory:
            suite = Suite(args, Path(directory), remote_root)
            suite.remote(f"cat > {remote_root}/fileroach && chmod 700 {remote_root}/fileroach",
                         input=args.fileroach_agent.read_bytes())
            rng = random.Random(12345)
            payload = suite.base / "large"
            digest = hashlib.sha256()
            with payload.open("wb") as file:
                for _ in range(128):
                    chunk = rng.randbytes(2**20)
                    digest.update(chunk)
                    file.write(chunk)
            for tool in ("fileroach", "tomo", "rsync"):
                print(json.dumps(suite.interrupted(tool, payload, digest.hexdigest())), flush=True)
                for trial in range(3):
                    print(json.dumps(suite.diverged(tool, trial)), flush=True)
                print(json.dumps(suite.replace_peer(tool)), flush=True)
    finally:
        subprocess.run([*ssh, f"rm -rf {remote_root}"], check=True, timeout=30)


if __name__ == "__main__":
    main()
