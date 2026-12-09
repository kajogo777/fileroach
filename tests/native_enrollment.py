"""Enroll and sync a disposable OrbStack root using a verified SSH login."""

import argparse
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import sys
import tempfile
import time
import tomllib


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=Path)
    parser.add_argument("peer", type=Path)
    parser.add_argument("ssh_host")
    args = parser.parse_args()
    host, peer = (path.resolve(strict=True) for path in (args.host, args.peer))
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]

    def remote(command, **kwargs):
        return subprocess.run([*ssh, command], timeout=20, check=True, **kwargs)

    scratch = remote('mktemp -d "$HOME/.fileroach-enrollment.XXXXXXXX"',
                     text=True, capture_output=True).stdout.strip()
    assert Path(scratch).name.startswith(".fileroach-enrollment.") and len(Path(scratch).name) == 30
    assigned = shlex.quote(scratch)
    try:
        remote(f'mkdir "{scratch}/work"; cat > "{scratch}/fileroach"; chmod 700 "{scratch}/fileroach"',
               input=peer.read_bytes())
        wrapper = '#!/bin/sh\n' + f'export FILEROACH_STATE_DIR={assigned}/state\nexec {assigned}/fileroach "$@"\n'
        remote(f"cat > {assigned}/peer && chmod 700 {assigned}/peer", input=wrapper, text=True)
        port = remote("python3 -c " + shlex.quote(
            'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'),
            text=True, capture_output=True).stdout.strip()
        with tempfile.TemporaryDirectory(prefix="fileroach-ssh-enrollment.") as temporary:
            local = Path(temporary).resolve()
            state = local / "app-state"
            work = local / "work"
            work.mkdir()
            env = os.environ | {"FILEROACH_STATE_DIR": str(state)}
            config = work / "fileroach.toml"
            command = [host, "enroll", "ssh", f"ssh://{args.ssh_host}/{port}", "--local-dir", work,
                       "--remote-dir", f"{scratch}/work", "--peer-binary", f"{scratch}/peer", "--json"]
            try:
                result = subprocess.run(command, env=env, capture_output=True, timeout=20)
                assert result.returncode == 0, (result.stdout, result.stderr)
                event = json.loads(result.stdout)
                assert event["type"] == "enrolled" and event["config"] == str(config)
                assert tomllib.loads(config.read_text())["peers"]["other"]["public_key"] == event["public_key"]
                extra = subprocess.run(command, env=env, capture_output=True, timeout=20)
                assert extra.returncode != 0 and "already exists" in extra.stderr.decode()
                (work / "from-host").write_text("from the host")
                remote(f"printf 'from the guest' > {assigned}/work/from-guest")
                with (local / "events").open("w+b") as log, subprocess.Popen([
                    *ssh, f"echo $$ > {assigned}/pid; exec {assigned}/peer sync --json "
                          f"--config {assigned}/work/fileroach.toml",
                ], stdout=log, stderr=log) as listener:
                    try:
                        deadline = time.monotonic() + 10
                        while True:
                            log.seek(0)
                            if b'"type":"listening"' in log.read():
                                break
                            assert listener.poll() is None and time.monotonic() < deadline
                            time.sleep(.03)
                        result = subprocess.run([host, "sync", "--config", config, "--once"],
                                                env=env, capture_output=True, timeout=20)
                        assert result.returncode == 0, (result.stdout, result.stderr)
                        assert (work / "from-guest").read_text() == "from the guest"
                        assert remote(f"cat {assigned}/work/from-host", capture_output=True).stdout == b"from the host"
                        with (local / "dialer-events").open("w+b") as dial_log, subprocess.Popen(
                            [host, "sync", "--config", config, "--json"],
                            env=env, stdout=dial_log, stderr=dial_log, start_new_session=True,
                        ) as dialer:
                            try:
                                deadline = time.monotonic() + 10
                                while True:
                                    dial_log.seek(0)
                                    if b'"type":"root_ready"' in dial_log.read():
                                        break
                                    assert dialer.poll() is None and time.monotonic() < deadline
                                    time.sleep(.03)
                                (work / "before-interrupt").write_bytes(b"keep the SSH tunnel open")
                                os.killpg(dialer.pid, signal.SIGINT)
                                assert dialer.wait(timeout=9) == 0
                                assert remote(f"cat {assigned}/work/before-interrupt",
                                              capture_output=True).stdout == b"keep the SSH tunnel open"
                            finally:
                                if dialer.poll() is None:
                                    dialer.kill()
                    finally:
                        remote(f'pid=$(cat {assigned}/pid); test "$(readlink "/proc/$pid/exe")" != '
                               f'{assigned}/fileroach || kill -TERM "$pid"')
                        listener.wait(timeout=10)
            finally:
                if sys.platform == "darwin":
                    subprocess.run(["/usr/bin/security", "delete-generic-password", "-s",
                                    "fileroach-peer-identity", "-a", str(state)],
                                   capture_output=True, check=False)
    finally:
        remote(f"rm -r -- {assigned}")
    print("Trusted SSH enrollment created both configs and verified two-way native sync.")


if __name__ == "__main__":
    main()
