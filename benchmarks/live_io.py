"""Measure live differential transfer I/O and durable latency on Linux."""

import argparse
from collections import defaultdict
import hashlib
import json
import os
from pathlib import Path
from random import Random
import shutil
import subprocess
import tempfile
import time

from differential import fixture
from local_latency import summary

from fileroach_runner import fileroach_sync


def counters(pid):
    base = Path(f"/proc/{pid}")
    io = dict((key, int(value)) for key, value in
              (line.split(":") for line in (base / "io").read_text().splitlines()))
    stat = (base / "stat").read_text().rsplit(")", 1)[1].split()
    io["cpu_ticks"] = int(stat[11]) + int(stat[12])
    return io


def peak_rss(pid):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith("VmHWM:"):
            return int(line.split()[1]) * 1024
    raise RuntimeError("missing VmHWM")


def await_event(log, process, kind, path=None):
    pending = b""
    deadline = time.monotonic() + 120
    while process.poll() is None and time.monotonic() < deadline:
        pending += log.read()
        while b"\n" in pending:
            record, pending = pending.split(b"\n", 1)
            if not record.startswith(b"{"):
                continue
            event = json.loads(record)
            if event["type"] == kind and (path is None or event["change"]["path"] == path):
                return time.monotonic()
        time.sleep(.001)
    raise RuntimeError(f"missing {kind} for {path}")


def measure(binary, parent, size, appends=None, stages=False):
    with tempfile.TemporaryDirectory(prefix="fileroach-live-io.", dir=parent) as scratch:
        base = Path(scratch)
        lhs, rhs = base / "local", base / "peer"
        lhs.mkdir()
        rhs.mkdir()
        source, target = lhs / "file", rhs / "file"
        fixture(source, size)
        shutil.copyfile(source, target)
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        log = base / "events"
        with log.open("wb") as output, log.open("rb") as events:
            sync = subprocess.Popen(fileroach_sync(binary, lhs, f"local:{rhs}", "--json"),
                                    env=env, stdout=output, stderr=output)
            try:
                await_event(events, sync, "ready")
                child = int(Path(f"/proc/{sync.pid}/task/{sync.pid}/children").read_text().split()[0])
                processes = {"sender": sync.pid, "receiver": child}
                initial = {name: counters(pid) for name, pid in processes.items()}
                elapsed = []
                if appends is None:
                    start = time.monotonic()
                    with source.open("r+b") as out:
                        out.seek(size * 1024 * 1024 // 2)
                        out.write(Random(249).randbytes(1024 * 1024))
                    elapsed.append((await_event(events, sync, "change", "file") - start) * 1000)
                else:
                    for index in range(appends):
                        start = time.monotonic()
                        with source.open("ab") as out:
                            out.write(index.to_bytes(4, "big") * 512)
                        elapsed.append((await_event(events, sync, "change", "file") - start) * 1000)
                metrics = {}
                for name, pid in processes.items():
                    raw = counters(pid)
                    delta = {key: value - initial[name][key] for key, value in raw.items()}
                    delta["cpu_seconds"] = delta.pop("cpu_ticks") / os.sysconf("SC_CLK_TCK")
                    delta["peak_rss_bytes"] = peak_rss(pid)
                    metrics[name] = delta
                with source.open("rb") as left, target.open("rb") as right:
                    assert hashlib.file_digest(left, "sha256").digest() == hashlib.file_digest(right, "sha256").digest()
                timings = defaultdict(list)
                if stages:
                    for line in log.read_text().splitlines():
                        if line.startswith("fileroach-profile "):
                            _, label, microseconds = line.split()
                            timings[label].append(int(microseconds) / 1000)
                print(json.dumps({"case": "append" if appends is not None else "interior rewrite",
                                  "initial_mib": size, "durable_ms": summary(elapsed),
                                  "total_seconds": sum(elapsed) / 1000, "verified": True,
                                  "io": metrics, "stages_ms": {label: summary(values)
                                                                for label, values in timings.items()}}), flush=True)
            finally:
                sync.terminate()
                try:
                    sync.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    sync.kill()
                    sync.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--scratch", type=Path, default=Path("/var/tmp"))
    parser.add_argument("--appends-only", action="store_true")
    parser.add_argument("--stages", action="store_true", help="collect traces from the stage-profile experiment")
    args = parser.parse_args()
    executable = args.binary.resolve(strict=True)
    if not args.appends_only:
        measure(executable, args.scratch, 1024, stages=args.stages)
    measure(executable, args.scratch, 50, appends=100, stages=args.stages)
