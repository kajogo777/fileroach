"""Compare failure recovery on disposable workspaces on a Linux guest."""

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
import sys
import tempfile
import time

from syncthing_fixture import stop_syncthing_guest, syncthing_pair

from fileroach_runner import fileroach_sync, keep_local


FILENAME = "document"
BASELINE = b"last synchronized version\n"
LOCAL_EDIT = b"an independent local edit\n"
PEER_EDIT = b"an independent edit on the peer\n"
VERSIONS = {b"": "absent", BASELINE: "baseline", LOCAL_EDIT: "local edit", PEER_EDIT: "peer edit"}

# Only signal the receiver identified by this fixture's exact path.
CUT_RECEIVER = """
import json, os, pathlib, signal, sys, time
workspace, tool, syncthing_home, threshold = sys.argv[1:]
threshold = int(threshold)
target = pathlib.Path(workspace, 'document')
previous = target.read_bytes()
print('ready', flush=True)
end = time.monotonic() + 40
maximum_read = 0
while time.monotonic() < end:
    for process in pathlib.Path('/proc').glob('[0-9]*'):
        try:
            args = (process / 'cmdline').read_bytes().split(b'\\0')
            if tool == 'syncthing':
                receiver = b'serve' in args and os.fsencode(syncthing_home) in args
            elif tool == 'synx':
                receiver = b'--agent' in args and os.fsencode(workspace) in args
            elif tool == 'mutagen':
                receiver = b'synchronizer' in args and (
                    b'FILEROACH_RELIABILITY=' + os.fsencode(workspace)
                    in (process / 'environ').read_bytes().split(b'\\0')
                )
            else:
                if os.readlink(process / 'cwd') != workspace:
                    continue
                receiver = {
                    'fileroach': b'agent' in args and b'--stdio' in args,
                    'tomo': b'serve' in args and b'--stdio' in args,
                    'rsync': b'--server' in args,
                }[tool]
            if not receiver:
                continue
            read = int((process / 'io').read_text().split('rchar: ')[1].split()[0])
            maximum_read = max(maximum_read, read)
            if read < threshold:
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
raise RuntimeError(f'did not observe the cut threshold; maximum receiver reads: {maximum_read} bytes')
"""


class Suite:
    def __init__(self, args, base, remote_root):
        self.args = args
        self.base = base
        self.remote_root = remote_root
        self.ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o",
                    "StrictHostKeyChecking=yes", args.ssh_host]
        self.transport = self.ssh
        self.syncthing_pairs = {}
        self.mutagen_sessions = {}

    def remote(self, command, **kwargs):
        return self.remote_command(command, capture_output=True, **kwargs).stdout

    def remote_command(self, command, **kwargs):
        return subprocess.run([*self.ssh, command], check=True, timeout=30, **kwargs)

    def fixture(self, tool, scenario):
        key = f"{tool}-{scenario.replace('_', '-')}"
        local = self.base / key
        local.mkdir()
        peer = f"{self.remote_root}/{key}"
        self.remote(f"mkdir {peer}")
        (local / FILENAME).write_bytes(BASELINE)
        return local, peer

    @contextmanager
    def run_sync(self, tool, local, peer, *, once=True):
        log = self.base / f"{local.name}.log"
        if tool == "mutagen":
            with self.mutagen_sync(local, peer):
                yield None, log
            return
        guest_command = None
        if tool == "fileroach":
            command = fileroach_sync(self.args.fileroach, local, "--json", *(["--once"] if once else []),
                "--exec", "--", *self.transport,
                f"cd {peer} && exec {self.remote_root}/fileroach agent --stdio --root {peer}",
            )
        elif tool == "tomo":
            command = [self.args.tomo, "sync", "--plain", f"{self.args.ssh_host}:{peer}"]
        elif tool == "synx":
            command = [self.args.synx, "--remote-synx", f"{self.remote_root}/synx",
                       str(local), f"{self.args.ssh_host}:{peer}"]
        elif tool == "syncthing":
            if local not in self.syncthing_pairs:
                self.syncthing_pairs[local] = syncthing_pair(
                    self.args.syncthing, self.ssh, self.remote_command, self.remote_root, local, peer,
                    self.args.syncthing_host, 0.1, len(self.syncthing_pairs),
                )
            command, guest_command = self.syncthing_pairs[local]
        else:
            command = [
                self.args.rsync, "-a", "--rsh=" + shlex.join(self.ssh[:-1]),
                f"--rsync-path=cd {peer} && exec {shlex.quote(self.args.rsync_agent)}",
                str(local) + "/", f"{self.args.ssh_host}:{peer}/",
            ]
        env = os.environ | {"FILEROACH_STATE_DIR": str(self.base / "state")}
        with log.open("wb") as output:
            guest = subprocess.Popen(guest_command, stdout=output, stderr=output) if guest_command else None
            try:
                with subprocess.Popen(command, cwd=local, env=env, stdout=output, stderr=output) as process:
                    try:
                        yield process, log
                    finally:
                        self.stop(process)
            finally:
                if guest:
                    stop_syncthing_guest(self.remote_command, self.syncthing_home(local))
                    self.stop(guest)

    def syncthing_home(self, local):
        return f"{self.remote_root}/syncthing-home-{local.name}"

    @contextmanager
    def benchmark_sync(self, tool, local, peer):
        """Give each independent timing trial a fresh live session."""
        try:
            with self.run_sync(tool, local, peer, once=False) as running:
                yield running
        finally:
            if tool == "mutagen" and local in self.mutagen_sessions:
                session = self.mutagen_sessions.pop(local)
                try:
                    self.mutagen(local, "sync", "terminate", session)
                finally:
                    self.mutagen(local, "daemon", "stop")
                    shutil.rmtree(self.base / f"{local.name}-daemon")
            if tool == "syncthing" and local in self.syncthing_pairs:
                del self.syncthing_pairs[local]
                shutil.rmtree(local.parent / f"syncthing-host-{local.name}")
                self.remote(f"rm -rf -- {shlex.quote(self.syncthing_home(local))}")

    @staticmethod
    def stop(process):
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()

    def mutagen(self, local, *args):
        store = self.base / f"{local.name}-daemon"
        env = os.environ | {"MUTAGEN_DATA_DIRECTORY": str(store), "MUTAGEN_SSH_PATH": str(store / "bin")}
        result = subprocess.run([self.args.mutagen, *args], env=env, capture_output=True, timeout=40)
        if result.returncode:
            raise RuntimeError(result.stderr.decode(errors="replace"))
        return result.stdout

    @contextmanager
    def mutagen_sync(self, local, peer):
        if local not in self.mutagen_sessions:
            directory = self.base / f"{local.name}-daemon" / "bin"
            directory.mkdir(parents=True)
            # Mark only this fixture's SSH agent so the cut can identify it.
            ssh = directory / "ssh"
            ssh.write_text(f"#!/bin/sh\n"
                           f"exec {shlex.quote(sys.executable)} {shlex.quote(str(Path(__file__).resolve()))} "
                           f"--fixture-ssh {shlex.quote(peer)} \"$@\"\n")
            ssh.chmod(0o700)
            (directory / "scp").symlink_to(shutil.which("scp"))
            self.mutagen(local, "sync", "create", "--name", local.name, "--no-global-configuration",
                         str(local), f"{self.args.ssh_host}:{peer}")
            self.mutagen_sessions[local] = local.name
        else:
            self.mutagen(local, "sync", "resume", local.name)
        try:
            yield
        finally:
            self.mutagen(local, "sync", "pause", local.name)

    def peer_bytes(self, peer, limit=128):
        return self.remote(f"if test -f {peer}/{FILENAME}; then head -c {limit} {peer}/{FILENAME}; fi")

    def sync_complete(self, tool, local, peer, predicate):
        with self.run_sync(tool, local, peer) as (process, log):
            if tool in ("fileroach", "rsync"):
                assert process.wait(timeout=60) == 0, log.read_bytes()[-4000:]
            deadline = time.monotonic() + 40
            while (tool == "synx" and b"initial sync:" not in log.read_bytes()) or not predicate():
                assert time.monotonic() < deadline, (tool, self.status(tool, local, log))
                if tool in ("tomo", "synx", "syncthing"):
                    assert process.poll() is None, (tool, self.status(tool, local, log))
                time.sleep(.05)
            if tool == "tomo":
                # Let the live session checkpoint its index before ending it.
                time.sleep(.35)
            if tool == "mutagen":
                self.mutagen(local, "sync", "flush", local.name)

    def baseline(self, tool, local, peer):
        self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == BASELINE)

    def interrupted(self, tool, payload, expected_hash):
        local, peer = self.fixture(tool, "interrupt")
        self.baseline(tool, local, peer)
        monitor = [*self.ssh, f"python3 -u -c {shlex.quote(CUT_RECEIVER)} {peer} {tool} "
                              f"{self.syncthing_home(local)} {min(8 * 2**20, payload.stat().st_size // 4)}"]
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
                        raise RuntimeError(observer.stderr.read().decode(errors="replace").splitlines()[-1])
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
            recovery = ("converged after rerunning copy" if tool == "rsync"
                        else "converged on restart")
        return dict(tool=tool, scenario="interrupted_replacement", replacement_bytes=payload.stat().st_size,
                    **cut, recovery=recovery, retry_digest_matches=True)

    def resolve_fileroach(self, local, peer):
        with self.run_sync("fileroach", local, peer, once=False) as (process, log):
            deadline = time.monotonic() + 10
            while b'"action":"conflict"' not in log.read_bytes():
                assert time.monotonic() < deadline and process.poll() is None, log.read_bytes()[-2000:]
                time.sleep(.025)
            keep_local(self.args.fileroach, local, FILENAME)

    def diverged(self, tool, trial, *, delete=False):
        scenario = "offline_delete_versus_edit" if delete else "offline_divergence"
        local, peer = self.fixture(tool, f"{scenario}-{trial}")
        self.baseline(tool, local, peer)
        if delete:
            (local / FILENAME).unlink()
        else:
            (local / FILENAME).write_bytes(LOCAL_EDIT)
        self.remote(f"cat > {peer}/{FILENAME}", input=PEER_EDIT)
        result = dict(tool=tool, scenario=scenario, trial=trial)
        if tool == "fileroach":
            with self.run_sync(tool, local, peer) as (process, log):
                assert process.wait(timeout=30) == 2, log.read_bytes()[-4000:]
            assert self.local_bytes(local) == (b"" if delete else LOCAL_EDIT)
            assert self.peer_bytes(peer) == PEER_EDIT
            result.update(conflict=True)
        elif tool == "tomo":
            self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == self.local_bytes(local))
            conflicts = json.loads(self.tomo(local, "conflicts", "list", "--json"))
            result.update(conflict=bool(conflicts),
                          local_history=self.tomo_history(partial(self.tomo, local)),
                          peer_history=self.tomo_history(partial(self.peer_tomo, peer)))
            if conflicts:
                conflict = json.loads(self.tomo(local, "conflicts", "show", FILENAME, "--json"))
                result["conflict_versions"] = {
                    side: (self.tomo_version(partial(self.tomo, local), conflict[side]["id"])
                           if conflict[side]["present"] else "absent")
                    for side in ("winner", "loser")
                }
        elif tool == "mutagen":
            with self.run_sync(tool, local, peer) as (_, log):
                self.mutagen(local, "sync", "flush", local.name)
                status = self.status(tool, local, log)
            result.update(conflict="Conflicts:" in status, status=self.relevant_status(status))
        elif tool == "syncthing":
            self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == self.local_bytes(local))
            copies = self.conflict_copies(local, peer)
            result.update(conflict=bool(copies), conflict_copies=copies)
        elif tool == "synx":
            self.sync_complete(tool, local, peer, lambda: True)
            copies = self.conflict_copies(local, peer)
            diagnostics = self.relevant_status((self.base / f"{local.name}.log").read_text())
            result.update(conflict=bool(copies) or any("conflict" in line.lower() for line in diagnostics),
                          conflict_copies=copies, status=diagnostics)
        else:
            # The benchmark uses ordinary one-way rsync -a without --delete.
            self.sync_complete(tool, local, peer, lambda: self.peer_bytes(peer) == (PEER_EDIT if delete else LOCAL_EDIT))
            result.update(conflict=False)
        result.update(local=VERSIONS[self.local_bytes(local)], peer=VERSIONS[self.peer_bytes(peer)])
        return result

    @staticmethod
    def local_bytes(local):
        target = local / FILENAME
        return target.read_bytes() if target.is_file() else b""

    def conflict_copies(self, local, peer):
        copies = [path.read_bytes() for path in local.glob("*conflict*") if path.is_file()]
        remote = self.remote(f"find {peer} -maxdepth 1 -type f -iname '*conflict*' -exec cat '{{}}' ';'")
        # Conflicts contain the fixture's one-line version strings.
        copies.extend(remote.splitlines(keepends=True))
        return sorted({VERSIONS[copy] for copy in copies})

    def status(self, tool, local, log):
        if tool == "mutagen":
            return self.mutagen(local, "sync", "list", "--long", local.name).decode(errors="replace")
        return log.read_text(errors="replace")

    @staticmethod
    def relevant_status(status):
        return [line.strip() for line in status.splitlines()
                if any(word in line.lower() for word in ("conflict", "emptied", "marker missing", "halted"))]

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
        with self.run_sync(tool, local, peer) as (process, log):
            if tool in ("fileroach", "rsync"):
                process.wait(timeout=45)
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                if self.peer_bytes(peer) == BASELINE or self.local_bytes(local) != BASELINE:
                    break
                status = self.relevant_status(self.status(tool, local, log))
                if (process is not None and process.poll() is not None) or status:
                    break
                time.sleep(.1)
            source, target = self.local_bytes(local), self.peer_bytes(peer)
            assert self.peer_bytes(f"{peer}-discarded") == BASELINE
            return dict(tool=tool, scenario="empty_replacement_peer", local=VERSIONS[source],
                        peer=VERSIONS[target], source_preserved=source == BASELINE, reseeded=target == BASELINE,
                        status=self.relevant_status(self.status(tool, local, log)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fileroach", type=Path)
    parser.add_argument("fileroach_agent", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--tomo", type=Path)
    parser.add_argument("--rsync", type=Path)
    parser.add_argument("--rsync-agent")
    parser.add_argument("--mutagen", type=Path)
    parser.add_argument("--synx", type=Path)
    parser.add_argument("--synx-agent", type=Path)
    parser.add_argument("--syncthing", type=Path)
    parser.add_argument("--syncthing-agent", type=Path)
    parser.add_argument("--syncthing-host")
    parser.add_argument("--replacement-mib", type=int, default=16)
    scenario_names = ("interrupted_replacement", "offline_divergence", "offline_delete_versus_edit",
                      "empty_replacement_peer")
    parser.add_argument("--scenarios", choices=scenario_names, nargs="+", default=scenario_names)
    tools = ("fileroach", "tomo", "rsync", "mutagen", "synx", "syncthing")
    parser.add_argument("--tools", choices=tools, nargs="+")
    args = parser.parse_args()
    if args.replacement_mib <= 0:
        parser.error("--replacement-mib must be positive")
    selected = args.tools or [tool for tool in tools if getattr(args, tool)]
    args.syncthing_host = args.syncthing_host or args.ssh_host.split("@")[-1] + ".orb.local"
    for tool in selected:
        if not getattr(args, tool):
            parser.error(f"--{tool} is required for that tool")
        if tool in ("rsync", "synx", "syncthing") and not getattr(args, f"{tool}_agent"):
            parser.error(f"--{tool}-agent is required for that tool")
    for name in ("fileroach", "fileroach_agent", "tomo", "rsync", "mutagen", "synx", "synx_agent",
                 "syncthing", "syncthing_agent"):
        value = getattr(args, name)
        if value is not None:
            setattr(args, name, value.resolve(strict=True))
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]
    prefix = "/tmp/fileroach-reliability."
    remote_root = subprocess.check_output([*ssh, f"mktemp -d {prefix}XXXXXXXX"], text=True).strip()
    assert remote_root.startswith(prefix) and remote_root.removeprefix(prefix).isalnum()
    try:
        # Tomo's control socket needs a short absolute path on macOS.
        with tempfile.TemporaryDirectory(prefix="relay.", dir="/tmp") as directory:
            suite = Suite(args, Path(directory), remote_root)
            for tool in ("fileroach", "synx", "syncthing"):
                if tool in selected:
                    suite.remote(f"cat > {remote_root}/{tool} && chmod 700 {remote_root}/{tool}",
                                 input=getattr(args, f"{tool}_agent").read_bytes())
            rng = random.Random(12345)
            payload = suite.base / "large"
            digest = hashlib.sha256()
            with payload.open("wb") as file:
                for _ in range(args.replacement_mib):
                    chunk = rng.randbytes(2**20)
                    digest.update(chunk)
                    file.write(chunk)
            failures = []
            try:
                for tool in selected:
                    scenarios = [
                        ("interrupted_replacement", partial(suite.interrupted, tool, payload, digest.hexdigest())),
                        *(("offline_divergence", partial(suite.diverged, tool, trial)) for trial in range(3)),
                        *(("offline_delete_versus_edit", partial(suite.diverged, tool, trial, delete=True))
                          for trial in range(3)),
                        ("empty_replacement_peer", partial(suite.replace_peer, tool)),
                    ]
                    for scenario, run in scenarios:
                        if scenario not in args.scenarios:
                            continue
                        try:
                            result = run()
                        except (AssertionError, KeyError, RuntimeError, subprocess.SubprocessError) as error:
                            result = dict(tool=tool, scenario=scenario, error=str(error))
                            failures.append((tool, scenario))
                        print(json.dumps(result), flush=True)
            finally:
                for local in suite.mutagen_sessions:
                    suite.mutagen(local, "daemon", "stop")
            if failures:
                raise SystemExit(f"Unverified observations: {failures}")
    finally:
        subprocess.run([*ssh, f"rm -rf {remote_root}"], check=True, timeout=30)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--fixture-ssh"]:
        workspace, *argv = sys.argv[2:]
        if argv and "synchronizer" in argv[-1]:
            argv[-1] = f"export FILEROACH_RELIABILITY={shlex.quote(workspace)}; {argv[-1]}"
        os.execvp("ssh", ["ssh", *argv])
    main()
