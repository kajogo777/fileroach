"""Check the durable flush reply during a throttled OrbStack download."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import time

from fixtures import sync_command


def wait_for(session, predicate, log):
    deadline = time.monotonic() + 15
    while not predicate():
        assert session.poll() is None and time.monotonic() < deadline, log.read_text()
        time.sleep(.025)


def check(host_binary, guest_binary, ssh_host):
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", ssh_host]

    def remote(command, **kwargs):
        return subprocess.run([*ssh, command], check=True, timeout=15, **kwargs)

    peer = remote("mktemp -d /tmp/fileroach-flush.XXXXXXXX", capture_output=True, text=True).stdout.strip()
    assert re.fullmatch(r"/tmp/fileroach-flush\.[a-zA-Z0-9]{8}", peer), peer
    try:
        remote(f"mkdir {peer}/workspace && cat > {peer}/agent && chmod 700 {peer}/agent",
               input=guest_binary.read_bytes())
        with tempfile.TemporaryDirectory(prefix="fileroach-flush.") as directory:
            base = Path(directory)
            local = base / "workspace"
            local.mkdir()
            env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
            shaper = Path(__file__).resolve().parents[1] / "benchmarks" / "shape.py"
            command = sync_command(host_binary, local, [sys.executable, shaper, "--rtt-ms", "0",
                       "--mbps", "3", "--", *ssh, f"{peer}/agent agent --stdio {peer}/workspace"], "--json")
            events = base / "events.jsonl"
            with events.open("wb") as log, subprocess.Popen(
                command, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True
            ) as session:
                try:
                    wait_for(session, lambda: '"type":"ready"' in events.read_text(), events)
                    content = hashlib.shake_256(b"flush download fixture").digest(9 * 1024**2)
                    remote(f"cat > {peer}/publish && mv {peer}/publish {peer}/workspace/download", input=content)
                    download = local / "download"
                    wait_for(session, lambda: any(file.stat().st_size for file in local.glob(".fileroach/stage-*")), events)
                    assert not download.exists(), events.read_text()
                    barrier = [host_binary, "flush", "--config", command[3]]
                    start = time.monotonic()
                    with subprocess.Popen(barrier, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as flush:
                        try:
                            # A bounded caller can stop waiting while the default caller still waits for durability.
                            limited = subprocess.run([*barrier, "--timeout", "1", "--json"], env=env,
                                                     capture_output=True, timeout=4)
                            limited_reply = json.loads(limited.stdout)
                            assert limited.returncode == 1 and limited_reply["type"] == "error"
                            assert "timed out" in limited_reply["message"], limited_reply
                            time.sleep(max(0, 16 - (time.monotonic() - start)))
                            assert flush.poll() is None and not download.exists(), events.read_text()
                            output, error = flush.communicate(timeout=60)
                            assert flush.returncode == 0, (output, error, events.read_text())
                        finally:
                            if flush.poll() is None:
                                flush.terminate()
                    assert hashlib.sha256(download.read_bytes()).digest() == hashlib.sha256(content).digest()
                    assert '"durable":true,"root":"project","type":"barrier"' in events.read_text(), events.read_text()
                    print(json.dumps({"elapsed_s": round(time.monotonic() - start, 3),
                                      "durable_barrier": True, "sha256_verified": True,
                                      "limited_flush_timed_out": True}))
                finally:
                    if session.poll() is None:
                        os.killpg(session.pid, signal.SIGTERM)
                    session.wait(timeout=5)
    finally:
        remote(f"rm -r {peer}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host_binary", type=Path)
    parser.add_argument("guest_binary", type=Path)
    parser.add_argument("ssh_host")
    args = parser.parse_args()
    check(args.host_binary.resolve(strict=True), args.guest_binary.resolve(strict=True), args.ssh_host)
