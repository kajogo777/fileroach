"""Verify peer-encrypted sync through a disposable Vercel Sandbox HTTPS route."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=Path)
    parser.add_argument("agent", type=Path)
    parser.add_argument("team")
    parser.add_argument("project")
    args = parser.parse_args()
    host, agent = (binary.resolve(strict=True) for binary in (args.host, args.agent))
    cli = ["npx", "--yes", "sandbox@5.0.0"]
    name = f"fileroach-peer-{uuid.uuid4().hex[:10]}"
    base = "/tmp/fileroach-native-verify"

    def sandbox(command, *more, **options):
        return subprocess.run([*cli, command, "--scope", args.team, "--project", args.project, *more],
                              timeout=65, check=True, **options)

    def remote(*more, **options):
        return sandbox("exec", name, "--", *more, **options)

    with tempfile.TemporaryDirectory(prefix="fileroach-native-vercel.") as temporary:
        scratch = Path(temporary).resolve()
        state = scratch / "state"
        local = scratch / "work"
        local.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(state)}
        public = subprocess.check_output([host, "identity"], env=env, text=True).strip()
        config = scratch / "fileroach.toml"
        remote_cfg = scratch / "remote.toml"
        remote_cfg.write_text(f'listen = "0.0.0.0:8080"\n[peers.laptop]\npublic_key = "{public}"\n'
                              f'[roots.project]\nlocal = "{base}/work"\npeer = "laptop"\n')
        created = False
        try:
            sandbox("create", "--name", name, "--non-persistent", "--timeout", "3m",
                    "--vcpus", "1", "--publish-port", "8080", "--region", "sfo1")
            created = True
            remote("mkdir", "-p", f"{base}/work")
            sandbox("copy", str(agent), f"{name}:{base}/fileroach")
            sandbox("copy", str(remote_cfg), f"{name}:{base}/fileroach.toml")
            digest = remote("sha256sum", f"{base}/fileroach", capture_output=True, text=True)
            assert digest.stdout.split()[0] == hashlib.sha256(agent.read_bytes()).hexdigest()
            remote("chmod", "700", f"{base}/fileroach")
            remote("sh", "-c", f"printf 'from guest' > {base}/work/remote.txt")
            sandbox("exec", "--detach", name, "--", "sh", "-c",
                    f"FILEROACH_EPHEMERAL_PEER=1 FILEROACH_STATE_DIR={base}/state "
                    f"exec {base}/fileroach sync --config {base}/fileroach.toml --json > {base}/log 2>&1")
            domain = sandbox("domain", name, "8080", capture_output=True, text=True).stdout.strip()
            url = domain if domain.startswith("https://") else f"https://{domain}"
            assert url.endswith(".vercel.run")
            for _ in range(8):
                log = remote("cat", f"{base}/log", capture_output=True, text=True).stdout
                listener = next((json.loads(line) for line in log.splitlines() if line.startswith('{"address":')), None)
                if listener is not None:
                    break
                time.sleep(.25)
            else:
                raise AssertionError(log)
            payload = bytes(range(256)) * 4096
            (local / "payload.bin").write_bytes(payload)

            def connect(key):
                config.write_text(f'[peers.sandbox]\nendpoint = {json.dumps(url)}\npublic_key = "{key}"\n'
                                  f'[roots.project]\nlocal = {json.dumps(str(local))}\npeer = "sandbox"\n')
                return subprocess.run([host, "sync", "--config", config, "--once"],
                                      env=env, timeout=35, capture_output=True)

            assert connect(secrets.token_hex(32)).returncode != 0
            started = time.monotonic()
            result = connect(listener["public_key"])
            assert result.returncode == 0, (result.stdout, result.stderr)
            observed = remote("sha256sum", f"{base}/work/payload.bin", capture_output=True, text=True)
            assert observed.stdout.split()[0] == hashlib.sha256(payload).hexdigest()
            assert (local / "remote.txt").read_text() == "from guest"
            print(json.dumps(dict(route="Vercel HTTPS with an inner Noise session",
                                  verified=True, seconds=time.monotonic() - started)))
        finally:
            try:
                if created:
                    try:
                        sandbox("stop", name)
                    finally:
                        sandbox("remove", name)
            finally:
                if sys.platform == "darwin":
                    subprocess.run(["/usr/bin/security", "delete-generic-password", "-s",
                                    "fileroach-peer-identity", "-a", str(state)],
                                   check=True, capture_output=True)


if __name__ == "__main__":
    main()
