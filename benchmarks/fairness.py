"""Measure interactive changes during a throttled bulk transfer with a real guest."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import random
import select
import shlex
import statistics
import subprocess
import sys
import tempfile
import time

from fileroach_runner import fileroach_sync, metadata_dir

WATCH = """
import json, os, sys, time
os.chdir(sys.argv[1])
print('ready', flush=True)
for line in sys.stdin:
    file, ending = json.loads(line)
    suffix = ending.encode()
    end = time.monotonic()+15
    while time.monotonic() < end:
        try:
            with open(file,'rb') as stream:
                stream.seek(-len(suffix), 2)
                if stream.read() == suffix:
                    print('ready', flush=True)
                    break
        except OSError:
            pass
        time.sleep(.002)
    else:
        print('timeout', flush=True)
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host_binary", type=Path)
    parser.add_argument("linux_binary", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--mebibytes", type=int, default=500)
    parser.add_argument("--edits", type=int, default=60)
    parser.add_argument("--rtt-ms", type=float, default=100)
    parser.add_argument("--mbps", type=float, default=10)
    parser.add_argument("--bulk-warmup", type=float, default=.5, help="seconds of bulk transfer before edits")
    parser.add_argument("--download", action="store_true", help="pull bulk data from the guest")
    args = parser.parse_args()
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]

    def remote(command, timeout=30, **options):
        return subprocess.run(ssh + [command], check=True, timeout=timeout, **options)

    remote_root = remote("mktemp -d /tmp/fileroach-fairness.XXXXXXXX", capture_output=True, text=True).stdout.strip()
    assert remote_root.removeprefix("/tmp/fileroach-fairness.").isalnum()
    with tempfile.TemporaryDirectory(prefix="fileroach-fairness.") as base:
        base = Path(base)
        local = base / "local"
        local.mkdir()
        source = base / "bulk"
        checksum = hashlib.sha256()
        rng = random.Random(6017)
        with source.open("wb") as output:
            for _ in range(args.mebibytes):
                chunk = rng.randbytes(1024 * 1024)
                checksum.update(chunk)
                output.write(chunk)
        remote(f"cat > {remote_root}/fileroach && chmod 700 {remote_root}/fileroach && mkdir {remote_root}/work",
               input=args.linux_binary.read_bytes())
        if args.download:
            with source.open("rb") as data:
                remote(f"cat > {remote_root}/source && test $(wc -c < {remote_root}/source) = {source.stat().st_size}",
                       stdin=data, timeout=120)
        monitor = subprocess.Popen(ssh + [f"python3 -u -c {shlex.quote(WATCH)} {remote_root}/work"],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        assert monitor.stdout.readline().strip() == "ready"
        log = base / "sync.log"
        proxy = Path(__file__).with_name("shape.py").resolve()
        command = fileroach_sync(args.host_binary.resolve(), local, "--json", "--exec", "--",
                   sys.executable, proxy, "--rtt-ms", str(args.rtt_ms), "--mbps", str(args.mbps), "--",
                   *ssh, f"{remote_root}/fileroach agent --stdio --root {remote_root}/work")
        with log.open("wb") as output:
            sync = subprocess.Popen(command, stdout=output, stderr=output,
                                    env=os.environ | {"FILEROACH_STATE_DIR": str(base / "state")})

        def measure(phase):
            values = []
            for i in range(args.edits):
                text = f"phase={phase} edit={i}\n".ljust(4096, "!")
                monitor.stdin.write(json.dumps(["interactive", text]) + "\n")
                monitor.stdin.flush()
                staged = base / "write"
                staged.write_text(text)
                start = time.monotonic()
                staged.replace(local / "interactive")
                assert select.select([monitor.stdout], [], [], 20)[0], "remote monitor stopped"
                assert monitor.stdout.readline().strip() == "ready", log.read_text()[-3000:]
                values.append(round((time.monotonic() - start) * 1000, 2))
                time.sleep(.010)
            ordered = sorted(values)
            return {"p50_ms": statistics.median(values), "p95_ms": ordered[math.ceil(.95 * len(values)) - 1],
                    "samples_ms": values}

        def staged_download_bytes():
            if (local / "bulk").exists():
                return args.mebibytes * 1024 * 1024
            sizes = []
            for path in (local / metadata_dir(args.host_binary.resolve())).glob("stage-*"):
                try:
                    sizes.append(path.stat().st_size)
                except FileNotFoundError:
                    continue
            return max(sizes, default=0)

        try:
            end = time.monotonic() + 30
            while '"type":"ready"' not in log.read_text():
                assert sync.poll() is None and time.monotonic() < end, log.read_text()
                time.sleep(.05)
            baseline = measure("baseline") if args.edits else None
            start = time.monotonic()
            if args.download:
                remote(f"mv {remote_root}/source {remote_root}/work/bulk")
            else:
                source.replace(local / "bulk")
            direction = "download" if args.download else "upload"
            if baseline is not None:
                time.sleep(args.bulk_warmup)
                before = staged_download_bytes() if args.download else None
                loaded = measure("bulk")
                after = staged_download_bytes() if args.download else None
                elapsed_until_edits = time.monotonic() - start
                print(json.dumps({"phase": "interactive", "bulk_mib": args.mebibytes, "direction": direction,
                                  "baseline": baseline, "loaded": loaded,
                                  "p95_ratio": loaded["p95_ms"] / baseline["p95_ms"],
                                  "staged_download_bytes_before_edits": before,
                                  "staged_download_bytes_after_edits": after,
                                  "elapsed_until_all_edits_seconds": elapsed_until_edits}), flush=True)
            end = start + 120 + args.mebibytes * (3.25 if args.download else 1.25)
            while '"path":"bulk"' not in log.read_text():
                assert sync.poll() is None and time.monotonic() < end, log.read_text()[-3000:]
                time.sleep(1)
            if args.download:
                with (local / "bulk").open("rb") as data:
                    actual = hashlib.file_digest(data, "sha256").hexdigest()
            else:
                digested = remote(f"sha256sum {remote_root}/work/bulk", capture_output=True, text=True)
                actual = digested.stdout.split()[0]
            assert actual == checksum.hexdigest()
            print(json.dumps({"phase": "bulk", "bulk_mib": args.mebibytes,
                              "direction": direction, "seconds": time.monotonic() - start,
                              "verified": True}), flush=True)
        finally:
            sync.terminate()
            try:
                sync.wait(timeout=15)
            except subprocess.TimeoutExpired:
                sync.kill()
                sync.wait()
            monitor.stdin.close()
            monitor.wait(timeout=20)
            remote(f"rm -rf {remote_root}")


if __name__ == "__main__":
    main()
