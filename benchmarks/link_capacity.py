"""Measure application capacity on the same shaped SSH route as the fairness test."""

import argparse
import json
from pathlib import Path
import random
import select
import subprocess
import sys
import tempfile
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ssh_host")
    parser.add_argument("--mebibytes", type=int, default=64)
    parser.add_argument("--rtt-ms", type=float, default=100)
    parser.add_argument("--mbps", type=float, default=10)
    parser.add_argument("--download", action="store_true")
    args = parser.parse_args()
    assert args.mebibytes > 0 and args.mbps > 0
    proxy = Path(__file__).with_name("shape.py")
    command = [sys.executable, proxy, "--rtt-ms", str(args.rtt_ms), "--mbps", str(args.mbps),
               "--", "ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
               "-o", "Compression=no", args.ssh_host]
    size = args.mebibytes * 1024 * 1024
    deadline = 30 + size * 16 / (args.mbps * 1e6)
    if args.download:
        # Keep SSH open until the client has counted every byte, including the tail.
        start = time.monotonic()
        with subprocess.Popen(command + [f"head -c {size} /dev/zero; read -r finished"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as peer:
            try:
                observed = 0
                while observed < size:
                    if time.monotonic() > start + deadline or not select.select([peer.stdout], [], [], 10)[0]:
                        raise TimeoutError(f"received {observed} of {size} bytes")
                    block = peer.stdout.read(min(65536, size - observed))
                    if not block:
                        raise EOFError(f"received {observed} of {size} bytes")
                    observed += len(block)
                elapsed = time.monotonic() - start
                peer.stdin.write(b"complete\n")
                assert peer.wait(timeout=10) == 0
            finally:
                if peer.poll() is None:
                    peer.kill()
        direction = "download"
    else:
        elapsed = measure_upload(command, args.mebibytes, size, deadline)
        direction = "upload"
    print(json.dumps({"direction": direction, "bytes": size, "seconds": elapsed,
                      "mbps": size * 8 / elapsed / 1e6, "added_rtt_ms": args.rtt_ms,
                      "configured_mbps": args.mbps}), flush=True)


def measure_upload(command, mebibytes, size, deadline):
    with tempfile.TemporaryFile() as sender:
        rng = random.Random(8483)
        for _ in range(mebibytes):
            sender.write(rng.randbytes(1024 * 1024))
        sender.seek(0)
        start = time.monotonic()
        upload = subprocess.run(command + ["wc -c"], stdin=sender, capture_output=True,
                                timeout=deadline, check=True)
        elapsed = time.monotonic() - start
        observed = int(upload.stdout)
        assert observed == size, f"expected {size} upload bytes and counted {observed}"
        return elapsed


if __name__ == "__main__":
    main()
