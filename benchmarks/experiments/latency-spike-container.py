"""Exercise the prototype modes against a disposable OrbStack container."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

import sys as _fixture_sys
from pathlib import Path as _FixturePath
_fixture_sys.path.insert(0, str(_FixturePath(__file__).resolve().parents[1]))

from fileroach_runner import fileroach_sync


host, guest = (Path(arg).resolve(strict=True) for arg in sys.argv[1:3])
docker = ["docker", "--context", "orbstack"]
container = subprocess.check_output([
    *docker, "run", "--rm", "-d", "--network", "none",
    "--tmpfs", "/work:rw,nosuid,nodev,size=128m",
    "--mount", f"type=bind,src={guest},dst=/bento,readonly",
    "debian:bookworm-slim", "sleep", "120",
], text=True).strip()
try:
    with tempfile.TemporaryDirectory(prefix="spike-container.") as temp:
        base = Path(temp)
        local = base / "local"
        local.mkdir()
        names = []
        for index in range(640):
            target = local / f"d{index // 80}" / f"f{index:05}.txt"
            target.parent.mkdir(exist_ok=True)
            target.write_bytes(index.to_bytes(4, "big") * 2560)
            names.append(target)
        log = base / "events"
        with log.open("wb") as output:
            process = subprocess.Popen(fileroach_sync(host, local, "--json", "--exec", "--", *docker, "exec", "-i",
                "-e", "BENTO_SPIKE=parallel,group-sync", container, "/bento", "agent",
                "--stdio", "--root", "/work",
            ), env=os.environ | {"BENTO_SPIKE": "early,append,wire-trace",
                                 "BENTO_STATE_DIR": str(base / "state")},
               stdout=output, stderr=output)
        try:
            deadline = time.monotonic() + 30
            while '"type":"ready"' not in log.read_text():
                assert process.poll() is None and time.monotonic() < deadline, log.read_text()[-2000:]
                time.sleep(.02)
            changed = names[:100]
            for file in changed:
                with file.open("ab") as out:
                    out.write(b"append" * 680)
            expected = {
                str(file.relative_to(local)): hashlib.sha256(file.read_bytes()).hexdigest()
                for file in names
            }
            deadline = time.monotonic() + 15
            while True:
                hashes = subprocess.check_output([
                    *docker, "exec", container, "sh", "-c",
                    "find /work -type f -name 'f*.txt' -exec sha256sum {} +",
                ], text=True, timeout=10)
                actual = {path.removeprefix("/work/"): digest
                          for digest, path in (row.split() for row in hashes.splitlines())}
                if actual == expected:
                    break
                assert process.poll() is None and time.monotonic() < deadline, log.read_text()[-2000:]
                time.sleep(.02)
            assert "SPIKE_APPEND_BYTES=" in log.read_text(), log.read_text()[-2000:]
            print("Verified 640 seeded files and a 100-edit append burst in OrbStack Docker.")
        finally:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
finally:
    subprocess.run([*docker, "stop", "-t", "1", container], capture_output=True, timeout=10)
