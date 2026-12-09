"""Exercise two-way sync and replica replacement via real Vercel Sandbox HTTPS."""

import json
import hashlib
import os
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
import time
import uuid


def main():
    if len(sys.argv) != 5:
        raise SystemExit("usage: vercel_acceptance.py HOST_FILEROACH LINUX_X86_64_FILEROACH TEAM PROJECT")
    host, agent = (Path(arg).resolve(strict=True) for arg in sys.argv[1:3])
    team, project = sys.argv[3:]
    cli = ["npx", "--yes", "sandbox@5.0.0"]
    scope = ["--scope", team, "--project"]

    def run(command, *args, **kwargs):
        return subprocess.run(cli + [command, *scope, project, *args], check=True,
                              timeout=65, **kwargs)

    created = []
    with tempfile.TemporaryDirectory(prefix="fileroach-vercel-") as temp:
        base = Path(temp)
        local = base / "work"
        local.mkdir()
        local.joinpath("file.bin").write_bytes(bytes(range(256)) * 4096)
        token = secrets.token_hex(32)
        token_file = base / "session-token"
        token_file.touch(mode=0o600)
        token_file.write_text(token)
        env = os.environ | {"FILEROACH_PEER_TOKEN": token, "FILEROACH_STATE_DIR": str(base / "state")}
        checksum = hashlib.sha256(agent.read_bytes()).hexdigest()

        def exercise(replacement: bool):
            name = f"fileroach-acceptance-{uuid.uuid4().hex[:10]}"
            phase = "replacement" if replacement else "initial"
            started = time.monotonic()
            run("create", "--name", name, "--non-persistent", "--timeout", "3m",
                "--vcpus", "1", "--publish-port", "8080", "--region", "sfo1")
            created.append(name)
            def remote(*args, **kwargs):
                return run("exec", name, "--", *args, **kwargs)
            remote("mkdir", "-p", "/tmp/fileroach-acceptance/work")
            run("copy", str(agent), f"{name}:/tmp/fileroach-acceptance/fileroach")
            run("copy", str(token_file), f"{name}:/tmp/fileroach-acceptance/token")
            digest = remote("sha256sum", "/tmp/fileroach-acceptance/fileroach", capture_output=True, text=True)
            assert digest.stdout.split()[0] == checksum, "sandbox executable checksum mismatch"
            remote("chmod", "700", "/tmp/fileroach-acceptance/fileroach", "/tmp/fileroach-acceptance/token")
            launcher = (
                "import os, pathlib;"
                "base=pathlib.Path('/tmp/fileroach-acceptance');"
                "p=base/'token';token=p.read_text();p.unlink();"
                "bin=str(base/'fileroach');"
                "os.execve(bin,[bin,'agent',str(base/'work'),'--listen',"
                "'0.0.0.0:8080','--tls-proxy'],os.environ|{'FILEROACH_PEER_TOKEN':token})"
            )
            run("exec", "--detach", name, "--", "python3", "-c", launcher)
            domain = run("domain", name, "8080", capture_output=True, text=True).stdout.strip()
            url = domain if domain.startswith("https://") else f"https://{domain}"
            assert url.startswith("https://") and url.endswith(".vercel.run"), "expected a Vercel sandbox domain"
            print(f"{phase} setup: {time.monotonic() - started:.2f}s", flush=True)
            if not replacement:
                remote("python3", "-c", "from pathlib import Path; Path('/tmp/fileroach-acceptance/work/remote').write_text('from guest')")
            started = time.monotonic()
            wrong = env | {"FILEROACH_PEER_TOKEN": secrets.token_hex(32)}
            config = local / "fileroach.toml"
            config.write_text(f'[roots.project]\nlocal = "."\nremote = "."\nremote_endpoint = {json.dumps(url)}\ntoken_env = "FILEROACH_PEER_TOKEN"\n')
            sync = [host, "sync", "--config", config, "--once"]
            rejected = subprocess.run(sync, env=wrong,
                                      capture_output=True, timeout=20, check=False)
            assert rejected.returncode != 0, "incorrect session token was accepted"
            subprocess.run(sync, env=env, timeout=45, check=True)
            print(f"{phase} authentication and synchronization: {time.monotonic() - started:.2f}s", flush=True)
            data = remote("sha256sum", "/tmp/fileroach-acceptance/work/file.bin", capture_output=True, text=True)
            assert data.stdout.split()[0] == hashlib.sha256(local.joinpath("file.bin").read_bytes()).hexdigest()
            assert local.joinpath("remote").read_text() == "from guest"
            if not replacement:
                with local.joinpath("file.bin").open("ab") as f:
                    f.write(b"append verification")
                subprocess.run(sync, env=env, timeout=45, check=True)
                data = remote("sha256sum", "/tmp/fileroach-acceptance/work/file.bin", capture_output=True, text=True)
                assert data.stdout.split()[0] == hashlib.sha256(local.joinpath("file.bin").read_bytes()).hexdigest()
                run("stop", name)
                run("remove", name)
                created.remove(name)

        try:
            exercise(False)
            exercise(True)
        finally:
            for name in created:
                try:
                    run("stop", name)
                finally:
                    run("remove", name)


if __name__ == "__main__":
    main()
