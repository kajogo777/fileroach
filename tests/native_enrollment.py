"""Test first sync and restart on an OrbStack workspace with no remote listener."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib


def wait_ready(process, log_path):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and process.poll() is None:
        lines = log_path.read_text().splitlines()
        if any('"type":"root_ready"' in line for line in lines):
            return lines
        time.sleep(.03)
    raise AssertionError(log_path.read_text())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=Path)
    parser.add_argument("peer", type=Path)
    parser.add_argument("ssh_host")
    args = parser.parse_args()
    host, peer = (path.resolve(strict=True) for path in (args.host, args.peer))
    ssh_bin = shutil.which("ssh")
    ssh = [ssh_bin, "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]

    def remote(command, **kwargs):
        return subprocess.run([*ssh, command], timeout=20, check=True, **kwargs)

    scratch = remote('mktemp -d "$HOME/.fileroach-enrollment.XXXXXXXX"',
                     text=True, capture_output=True).stdout.strip()
    assert Path(scratch).name.startswith(".fileroach-enrollment.") and len(Path(scratch).name) == 30
    guest = f"{scratch}/work with spaces"
    quoted_guest = shlex.quote(guest)
    guest_state = f"{scratch}/state"
    try:
        remote(f"mkdir {quoted_guest}")
        remote(f"cd {quoted_guest} && printf 'from guest' > from-guest")
        architecture = remote("uname -m", capture_output=True, text=True).stdout.strip()
        with tempfile.TemporaryDirectory(prefix="fileroach-ssh-enrollment.") as temporary:
            local = Path(temporary).resolve()
            state = local / "app-state"
            work = local / "work"
            work.mkdir()
            config = work / "fileroach.toml"
            (work / "from-host").write_text("from host")
            binary_version = subprocess.check_output([host, "--version"], text=True).split()[1]
            # Seed the verified release cache with the binary built for this fixture.
            pin = Path(__file__).resolve().parents[1] / "src/release-signing-key.der"
            fingerprint = hashlib.sha256(pin.read_bytes()).hexdigest()
            cached = state / f"verified-peer-binaries/{fingerprint}/v{binary_version}/linux-{architecture}/fileroach"
            cached.parent.mkdir(parents=True, mode=0o700)
            shutil.copyfile(peer, cached)
            cached.chmod(0o700)

            shim = local / "ssh"
            assignment = f"export FILEROACH_STATE_DIR={shlex.quote(guest_state)}; "
            shim.write_text(f"#!{sys.executable}\n"
                            "import os, sys\n"
                            f"ssh = {ssh_bin!r}\n"
                            "args = sys.argv[1:]\n"
                            f"assert args[-2] == {args.ssh_host!r}\n"
                            f"args[-1] = {assignment!r} + args[-1]\n"
                            "os.execv(ssh, [ssh, *args])\n")
            shim.chmod(0o700)
            env = os.environ | {"FILEROACH_STATE_DIR": str(state),
                                "PATH": f"{local}{os.pathsep}{os.environ['PATH']}"}
            command = [host, "enroll", "ssh", f"{args.ssh_host}:{guest}", "--json"]
            log_path = local / "events"
            try:
                invalid = subprocess.run([host, "enroll", "ssh", f"{args.ssh_host}:{scratch}/missing"],
                                         cwd=work, env=env, capture_output=True, timeout=15)
                assert invalid.returncode != 0 and not config.exists(), invalid
                with log_path.open("wb") as log, subprocess.Popen(
                    command, cwd=work, env=env, stdout=log, stderr=log, start_new_session=True,
                ) as enrollment:
                    try:
                        lines = wait_ready(enrollment, log_path)
                        event = next(json.loads(line) for line in lines if '"type":"enrolled"' in line)
                        assert event["config"] == str(config)
                        approved = tomllib.loads(config.read_text())["peers"]["other"]
                        assert approved["public_key"] == event["public_key"]
                        assert approved["endpoint"] == f"ssh://{args.ssh_host}/{guest}"
                        assert (work / "from-guest").read_text() == "from guest"
                        assert remote(f"cat {quoted_guest}/from-host", capture_output=True).stdout == b"from host"
                        installed = shlex.quote(f"{guest_state}/ssh-bin/fileroach-{binary_version}")
                        guest_config = tomllib.loads(remote(f"cat {quoted_guest}/fileroach.toml",
                                                           text=True, capture_output=True).stdout)
                        assert "listen" not in guest_config
                        assert "endpoint" not in guest_config["peers"]["other"]
                        checksum = remote(f"sha256sum {installed}", capture_output=True).stdout.split()[0]
                        assert checksum.decode() == hashlib.sha256(peer.read_bytes()).hexdigest()
                        status = remote(f"FILEROACH_STATE_DIR={shlex.quote(guest_state)} {installed} status "
                                        f"--config {quoted_guest}/fileroach.toml --json", capture_output=True)
                        assert b'"connected"' in status.stdout, status.stdout

                        extra = subprocess.run(command, cwd=work, env=env, capture_output=True, timeout=15)
                        assert extra.returncode != 0 and b"already exists" in extra.stderr
                        second_root = local / "second-root"
                        second_root.mkdir()
                        duplicate = local / "duplicate.toml"
                        duplicate.write_text(config.read_text() +
                                             f'\n[roots.second]\nlocal = {json.dumps(str(second_root))}\n'
                                             'peer = "other"\nremote = "second"\n')
                        checked = subprocess.run([host, "config", "--config", duplicate],
                                                 env=env, capture_output=True, timeout=15)
                        assert checked.returncode != 0 and b"serves one root pair" in checked.stderr
                        (work / "before-interrupt").write_bytes(b"flush through SSH")
                        os.killpg(enrollment.pid, signal.SIGINT)
                        assert enrollment.wait(timeout=9) == 0, log_path.read_text()
                        assert remote(f"cat {quoted_guest}/before-interrupt",
                                      capture_output=True).stdout == b"flush through SSH"
                    finally:
                        if enrollment.poll() is None:
                            os.killpg(enrollment.pid, signal.SIGTERM)
                direct = remote(f"FILEROACH_STATE_DIR={shlex.quote(guest_state)} {installed} sync "
                                f"--config {quoted_guest}/fileroach.toml 2>&1 || test $? -eq 1",
                                capture_output=True)
                assert b"Enrolled SSH peers start over SSH" in direct.stdout, direct.stdout
                remote(f"cd {quoted_guest} && printf 'after restart' > restarted")
                restart = subprocess.run([host, "sync", "--once"], cwd=work, env=env,
                                         capture_output=True, timeout=20)
                assert restart.returncode == 0, (restart.stdout, restart.stderr)
                assert (work / "restarted").read_text() == "after restart"
            finally:
                if sys.platform == "darwin":
                    subprocess.run(["/usr/bin/security", "delete-generic-password", "-s",
                                    "fileroach-peer-identity", "-a", str(state)],
                                   capture_output=True, check=False)
    finally:
        remote(f"rm -r -- {shlex.quote(scratch)}")
    print("SSH enrollment selected the peer binary, started sync, flushed on Ctrl+C, and reconnected.")


if __name__ == "__main__":
    main()
