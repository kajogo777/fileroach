"""Measure upload capacity on the same shaped SSH route as the fairness test."""

import argparse
import json
from pathlib import Path
import random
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
    args = parser.parse_args()
    assert args.mebibytes > 0 and args.mbps > 0
    proxy = Path(__file__).with_name("shape.py")
    command = [sys.executable, proxy, "--rtt-ms", str(args.rtt_ms), "--mbps", str(args.mbps),
               "--", "ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
               "-o", "Compression=no", args.ssh_host]
    size = args.mebibytes * 1024 * 1024
    deadline = 30 + size * 16 / (args.mbps * 1e6)
    with tempfile.TemporaryFile() as sender:
        rng = random.Random(8483)
        for _ in range(args.mebibytes):
            sender.write(rng.randbytes(1024 * 1024))
        sender.seek(0)
        start = time.monotonic()
        upload = subprocess.run(command + ["wc -c"], stdin=sender, capture_output=True,
                                timeout=deadline, check=True)
        elapsed = time.monotonic() - start
        observed = int(upload.stdout)
        assert observed == size, f"expected {size} upload bytes and counted {observed}"
    print(json.dumps({"direction": "upload", "bytes": size, "seconds": elapsed,
                      "mbps": size * 8 / elapsed / 1e6, "added_rtt_ms": args.rtt_ms,
                      "configured_mbps": args.mbps}), flush=True)


if __name__ == "__main__":
    main()
