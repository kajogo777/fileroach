"""Verify peer-encrypted sync through a disposable Vercel Sandbox HTTPS route."""

import argparse
from base64 import b64encode
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time
import tomllib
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
        reports = scratch / "local reports"
        reports.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(state)}
        config = scratch / "fileroach.toml"
        created = False
        try:
            sandbox("create", "--name", name, "--non-persistent", "--timeout", "3m",
                    "--vcpus", "1", "--publish-port", "8080", "--region", "sfo1")
            created = True
            remote("mkdir", "-p", f"{base}/work", f"{base}/reports")
            remote("sh", "-c", f"printf 'done' > {base}/reports/result.txt")
            (local / "node_modules").mkdir()
            (local / "node_modules/local").write_text("excluded")
            remote("sh", "-c", f"printf 'from guest' > {base}/work/remote.txt")
            result = subprocess.run([host, "bootstrap", "vercel", name, "--scope", args.team,
                                     "--project", args.project, "--local-dir", local,
                                     "--remote-dir", f"{base}/work", "--peer-binary", agent,
                                     "--ignore", "node_modules", "--ignore", ".venv", "--no-ignore", ".git",
                                     "--add-root", "reports", reports, f"{base}/reports",
                                     "--config", config, "--json"], env=env, timeout=120,
                                    capture_output=True)
            assert result.returncode == 0, (result.stdout, result.stderr)
            bootstrapped = json.loads(result.stdout)
            assert bootstrapped["type"] == "bootstrapped"
            assert bootstrapped["local_start"] == ["fileroach", "sync", "--config", str(config)]
            saved = tomllib.loads(config.read_text())
            approved = saved["peers"]["other"]
            primary, output = bootstrapped["roots"]
            assert primary["ignore_policy"] == bootstrapped["ignore_policy"]
            assert primary["ignore_policy"]["ignore"] == [".env", ".env.*", "node_modules", ".venv"]
            assert saved["roots"][primary["root"]]["ignore"] == primary["ignore_policy"]["ignore"]
            assert output["root"] == "reports"
            assert output["ignore_policy"]["ignore"] == [".git", ".env", ".env.*"]
            assert approved["endpoint"].endswith(".vercel.run")
            assert approved["public_key"] == bootstrapped["public_key"]
            assert not (local / "remote.txt").exists()
            remote("test", "!", "-e", f"{base}/work/.fileroach")
            subprocess.run(bootstrapped["remote_start"], check=True, timeout=45, capture_output=True)
            payload = bytes(range(256)) * 4096
            (local / "payload.bin").write_bytes(payload)

            def connect(selected_config):
                return subprocess.run([host, "sync", "--config", selected_config, "--once"],
                                      env=env, timeout=35, capture_output=True)

            started = time.monotonic()
            while True:
                result = connect(config)
                if result.returncode == 0:
                    break
                assert time.monotonic() < started + 20, (result.stdout, result.stderr)
                time.sleep(0.2)
            rejected = scratch / "wrong.toml"
            wrong_key = b64encode(secrets.token_bytes(32)).decode("ascii")
            rejected.write_text(config.read_text().replace(bootstrapped["public_key"], wrong_key))
            assert connect(rejected).returncode != 0
            observed = remote("sha256sum", f"{base}/work/payload.bin", capture_output=True, text=True)
            assert observed.stdout.split()[0] == hashlib.sha256(payload).hexdigest()
            assert (local / "remote.txt").read_text() == "from guest"
            assert (reports / "result.txt").read_text() == "done"
            remote("test", "!", "-e", f"{base}/work/node_modules")
            print(json.dumps(dict(route="Vercel HTTPS with an inner Noise session", bootstrapped=True,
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
                                    check=False, capture_output=True)


if __name__ == "__main__":
    main()
