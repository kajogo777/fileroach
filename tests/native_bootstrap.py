"""Test one-login SSH bootstrap and separate sync over a forwarded listener."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
import unicodedata
from urllib.parse import quote


def wait_ready(process, log_path, marker='"type":"root_ready"'):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and process.poll() is None:
        if marker in log_path.read_text():
            return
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

    scratch = remote('mktemp -d "$HOME/.fileroach-bootstrap.XXXXXXXX"',
                     text=True, capture_output=True).stdout.strip()
    assert Path(scratch).name.startswith(".fileroach-bootstrap.") and len(Path(scratch).name) == 29
    guest = f"{scratch}/work with spaces"
    quoted_guest = shlex.quote(guest)
    guest_state = f"{scratch}/state"
    guest_pid = shlex.quote(f"{scratch}/listener.pid")
    try:
        remote(f"mkdir {quoted_guest}")
        remote(f"cd {quoted_guest} && printf 'from guest' > from-guest && printf 'MODE=test' > .env && printf 'peer private fixture' > .env.production")
        architecture = remote("uname -m", capture_output=True, text=True).stdout.strip()
        allocate_port = "import socket; s = socket.socket(); s.bind(('127.0.0.1', 0)); print(s.getsockname()[1])"
        port = remote(f"python3 -c {shlex.quote(allocate_port)}", capture_output=True, text=True).stdout.strip()
        assert int(port) > 0
        with tempfile.TemporaryDirectory(prefix="fileroach-ssh-bootstrap.") as temporary:
            local = Path(temporary).resolve()
            state = local / "app-state"
            work = local / "team's work"
            work.mkdir()
            config = work / "fileroach.toml"
            repo = local / "repo"
            subprocess.run(["git", "init", "-q", str(repo)], check=True)
            subprocess.run(["git", "-C", repo, "-c", "user.name=fixture", "-c",
                            "user.email=test@example.org", "commit", "--allow-empty", "-qm", "base"], check=True)
            subprocess.run(["git", "-C", repo, "worktree", "add", "-q", "--detach", str(work)], check=True)
            (work / "from-host").write_text("from host")
            (work / ".env.example").write_text("PUBLIC=1")
            (work / ".env.local").write_text("PRIVATE=1")
            (work / ".gitignore").write_text(".env.local\n")
            nested = work / "embedded"
            subprocess.run(["git", "init", "-q", nested], check=True)
            (nested / ".env.private").write_text("nested fixture")
            (work / "app").mkdir()
            (work / "app/.env.local").write_text("tracked fixture with a reused basename")
            (work / ".env.settings").mkdir()
            (work / ".env.settings/template").write_text("tracked descendant")
            (work / ".env.settings/private").write_text("private sibling")
            tracked_env = [".env.example", ".env.settings/template", "app/.env.local"]
            if sys.platform == "darwin":
                unicode_path = unicodedata.normalize("NFD", ".env.café")
                (work / unicode_path).write_text("tracked Unicode template")
                subprocess.run(["git", "-C", work, "config", "core.precomposeUnicode", "true"], check=True)
                tracked_env.insert(0, unicode_path)
            case_probe = work / "case-probe"
            case_probe.touch()
            if (work / "CASE-PROBE").exists() and sys.platform == "darwin":
                (work / ".env.case").write_text("tracked case template")
                subprocess.run(["git", "-C", work, "add", "-f", ".env.case"], check=True)
                (work / ".env.case").rename(work / ".ENV.CASE")
                tracked_env.insert(1, ".ENV.CASE")
            case_probe.unlink()
            subprocess.run(["git", "-C", work, "add", "-f", *(p for p in tracked_env if p != ".ENV.CASE")], check=True)
            binary_version = subprocess.check_output([host, "--version"], text=True).split()[1]
            installed = shlex.quote(f"{guest_state}/ssh-bin/fileroach-{binary_version}")
            peer_status = (f"FILEROACH_STATE_DIR={shlex.quote(guest_state)} {installed} status "
                           f"--config {quoted_guest}/fileroach.toml --json")
            # Seed the verified release cache with the binary built for this fixture.
            pin = Path(__file__).resolve().parents[1] / "crates/fileroach-cli/src/release-signing-key.der"
            fingerprint = hashlib.sha256(pin.read_bytes()).hexdigest()
            cached = state / f"verified-peer-binaries/{fingerprint}/v{binary_version}/linux-{architecture}/fileroach"
            cached.parent.mkdir(parents=True, mode=0o700)
            shutil.copyfile(peer, cached)
            cached.chmod(0o700)

            shim = local / "ssh"
            ssh_calls = local / "ssh-calls"
            assignment = f"export FILEROACH_STATE_DIR={shlex.quote(guest_state)}; "
            record_pid = f"printf '%s\\n' \"$$\" > {guest_pid}; exec "
            shim.write_text(f"#!{sys.executable}\n"
                            "import os, sys\n"
                            f"ssh = {ssh_bin!r}\n"
                            "args = sys.argv[1:]\n"
                            "forward = '-W' in args\n"
                            f"assert args[-1 if forward else -2] == {args.ssh_host!r}\n"
                            f"with open({str(ssh_calls)!r}, 'a') as calls:\n"
                            "    print('forward' if forward else 'ssh', file=calls)\n"
                            "if not forward:\n"
                            f"    prefix = {record_pid!r} if ' sync --config ' in args[-1] else ''\n"
                            f"    args[-1] = {assignment!r} + prefix + args[-1]\n"
                            "os.execv(ssh, [ssh, *args])\n")
            shim.chmod(0o700)
            env = os.environ | {"FILEROACH_STATE_DIR": str(state),
                                "PATH": f"{local}{os.pathsep}{os.environ['PATH']}"}
            command = [host, "bootstrap", f"ssh://{args.ssh_host}{quote(guest)}", "--port", port, "--json"]
            log_path = local / "events"
            listener_log = local / "listener-events"
            listener = None
            try:
                missing_git = subprocess.run(command, cwd=work, env=env | {"PATH": str(local)},
                                             capture_output=True, timeout=15)
                assert missing_git.returncode != 0 and b"inspect this checkout" in missing_git.stderr
                assert not config.exists() and not ssh_calls.exists()
                invalid = subprocess.run([host, "bootstrap", f"ssh://{args.ssh_host}{quote(scratch)}/missing"],
                                         cwd=work, env=env, capture_output=True, timeout=15)
                assert invalid.returncode != 0 and not config.exists(), invalid
                assert ssh_calls.read_text().splitlines() == ["ssh"]
                bootstrap = subprocess.run(command, cwd=work, env=env, capture_output=True, timeout=30)
                assert bootstrap.returncode == 0, (bootstrap.stdout, bootstrap.stderr)
                assert ssh_calls.read_text().splitlines() == ["ssh", "ssh"]
                event = json.loads(bootstrap.stdout)
                assert event["type"] == "bootstrapped"
                assert event["config"] == str(config)
                assert event["local_start"] == ["fileroach", "sync", "--config", str(config)]
                assert not (work / "from-guest").exists() and not (work / ".fileroach").exists()
                remote(f"test ! -e {quoted_guest}/from-host && test ! -e {quoted_guest}/.fileroach")
                with listener_log.open("wb") as log:
                    listener = subprocess.Popen(event["remote_start"], env=env, stdout=log, stderr=log)
                wait_ready(listener, listener_log, f"Listening on 127.0.0.1:{port}")
                with log_path.open("wb") as log, subprocess.Popen(
                    [host, *event["local_start"][1:], "--json"], cwd=local, env=env,
                    stdout=log, stderr=log, start_new_session=True,
                ) as sync:
                    try:
                        wait_ready(sync, log_path)
                        local_config = tomllib.loads(config.read_text())
                        approved = local_config["peers"]["other"]
                        assert approved["public_key"] == event["public_key"]
                        assert approved["endpoint"] == f"ssh://{args.ssh_host}/{port}"
                        assert "forward" in ssh_calls.read_text().splitlines()
                        legacy = local / "legacy.toml"
                        legacy.write_text(config.read_text().replace(approved["endpoint"],
                                          f"ssh://{args.ssh_host}/{guest}"))
                        rejected = subprocess.run([host, "config", "--config", legacy],
                                                  env=env, capture_output=True, timeout=15)
                        assert rejected.returncode != 0 and b"PEER_PORT" in rejected.stderr
                        rules = [".git", ".env", {"pattern": ".env.*", "except": tracked_env}]
                        assert local_config["roots"]["project"]["ignore"] == rules
                        assert event["ignore_policy"]["ignore"] == rules
                        assert not (work / ".env.production").exists()
                        if ".ENV.CASE" in tracked_env:
                            remote(f"test -f {quoted_guest}/.ENV.CASE")
                        if sys.platform == "darwin":
                            assert remote(f"cat {quoted_guest}/{shlex.quote(unicode_path)}", capture_output=True).stdout == b"tracked Unicode template"
                        remote(f"test ! -e {quoted_guest}/embedded/.env.private && "
                               f"test ! -e {quoted_guest}/.env.settings/private && "
                               f"test -f {quoted_guest}/.env.settings/template && test -f {quoted_guest}/app/.env.local")
                        (work / ".env.created-later").write_text("future private fixture")
                        subprocess.run([host, "flush", "--config", config, "--timeout", "10"], env=env, check=True)
                        remote(f"test ! -e {quoted_guest}/.env.created-later")
                        remote(f"test ! -e {quoted_guest}/.env.local && test -f {quoted_guest}/.env.example")
                        assert (work / "from-guest").read_text() == "from guest"
                        assert not (work / ".env").exists()
                        assert remote(f"cat {quoted_guest}/from-host", capture_output=True).stdout == b"from host"
                        remote(f"test ! -e {quoted_guest}/.git")
                        guest_config = tomllib.loads(remote(f"cat {quoted_guest}/fileroach.toml",
                                                           text=True, capture_output=True).stdout)
                        assert guest_config["listen"] == f"127.0.0.1:{port}"
                        assert "endpoint" not in guest_config["peers"]["other"]
                        assert not guest_config["roots"]["project"].get("ignore")
                        checksum = remote(f"sha256sum {installed}", capture_output=True).stdout.split()[0]
                        assert checksum.decode() == hashlib.sha256(peer.read_bytes()).hexdigest()
                        status = json.loads(remote(peer_status, capture_output=True).stdout)
                        assert status["roots"]["project"]["state"] == "connected", status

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
                        assert checked.returncode == 0, checked.stderr
                        (work / "before-interrupt").write_bytes(b"flush through SSH")
                        os.killpg(sync.pid, signal.SIGINT)
                        assert sync.wait(timeout=9) == 0, log_path.read_text()
                        assert remote(f"cat {quoted_guest}/before-interrupt",
                                      capture_output=True).stdout == b"flush through SSH"
                    finally:
                        if sync.poll() is None:
                            os.killpg(sync.pid, signal.SIGTERM)
                deadline = time.monotonic() + 8
                while True:
                    status = json.loads(remote(peer_status, capture_output=True).stdout)
                    if status["roots"]["project"]["state"] != "connected":
                        break
                    assert time.monotonic() < deadline, status
                    time.sleep(.05)
                remote(f"cd {quoted_guest} && printf 'after restart' > restarted")
                updated, removed = re.subn(r"^ignore = \[\n.*?^\]\n", "", config.read_text(), flags=re.M | re.S)
                assert removed == 1
                config.write_text(updated)
                restart = subprocess.run([host, "sync", "--once"], cwd=work, env=env,
                                         capture_output=True, timeout=20)
                assert restart.returncode == 0, (restart.stdout, restart.stderr)
                assert (work / "restarted").read_text() == "after restart"
                assert (work / ".env").read_text() == "MODE=test"
                assert remote(f"cat {quoted_guest}/.git", capture_output=True).stdout == (work / ".git").read_bytes()
            finally:
                if listener is not None:
                    try:
                        remote(f'if test -f {guest_pid}; then pid=$(cat {guest_pid}); '
                               f'if test "$(readlink /proc/$pid/exe)" = {installed}; then kill -TERM "$pid"; fi; fi',
                               capture_output=True)
                    finally:
                        try:
                            listener.wait(timeout=6)
                        except subprocess.TimeoutExpired:
                            listener.kill()
                            listener.wait(timeout=3)
                if sys.platform == "darwin":
                    subprocess.run(["/usr/bin/security", "delete-generic-password", "-s",
                                    "fileroach-peer-identity", "-a", str(state)],
                                   capture_output=True, check=False)
    finally:
        remote(f"rm -r -- {shlex.quote(scratch)}")
    print("SSH bootstrap used one login and left files untouched. Forwarded sync, flush, and reconnect passed.")


if __name__ == "__main__":
    main()
