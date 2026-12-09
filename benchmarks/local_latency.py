"""Measure save-to-arrival latency with two independent local workspace roots."""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import random
import shutil
import statistics
import subprocess
import tempfile
import time

from fileroach_runner import fileroach_sync


def summary(values):
    ordered = sorted(values)
    return {"p50_ms": statistics.median(values),
            "p95_ms": ordered[math.ceil(len(values) * .95) - 1],
            "p99_ms": ordered[math.ceil(len(values) * .99) - 1],
            "samples_ms": values}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--iterations", type=int, default=1000)
    parser.add_argument("--files", type=int, default=20000)
    parser.add_argument("--ack", action="store_true", help="also time the durable applied event")
    parser.add_argument("--capture", action="store_true", help="enable content in emitted events")
    parser.add_argument("--replace", action="store_true", help="replace files with 4 KiB versions")
    parser.add_argument("--singles-only", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="fileroach-local-bench.") as base:
        base = Path(base)
        local, remote = base / "local", base / "peer"
        local.mkdir()
        staged_dir = base / "stage"
        staged_dir.mkdir()
        rng = random.Random(17409)
        names = []
        for index in range(args.files):
            directory = local / f"d{index // 100:03}"
            if index % 100 == 0:
                directory.mkdir()
            path = directory / f"f{index:05}.txt"
            path.write_bytes(rng.randbytes(10240))
            names.append(path.relative_to(local))
        shutil.copytree(local, remote)
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        log = base / "live.log"
        command = fileroach_sync(binary, local, f"local:{remote}", "--json")
        if args.capture:
            command.append("--capture")
        with log.open("wb") as output, log.open("rb") as events:
            session = subprocess.Popen(command,
                                       env=env, stdout=output, stderr=output)
            try:
                run(local, remote, staged_dir, names, rng, args, log, events, session)
            finally:
                session.terminate()
                try:
                    session.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    session.kill()
                    session.wait()


def run(local, remote, staged_dir, names, rng, args, log, events, session):
    deadline = time.monotonic() + 60
    while '"type":"ready"' not in log.read_text():
        if session.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(log.read_text())
        time.sleep(.05)
    samples = {}
    acknowledgments = {}
    workloads = [(1, args.iterations)]
    if not args.singles_only:
        workloads.extend([(100, 10), (1000, 5)])
    for count, repetitions in workloads:
        track_ack = args.ack and count == 1
        values = []
        acks = []
        for index in range(repetitions):
            selected = rng.sample(names, count)
            marker = f"workload={count} round={index}\n".encode().ljust(4096, b"x")
            expected = {}
            for name in selected:
                path = local / name
                staged = staged_dir / path.name
                contents = marker if args.replace else path.read_bytes() + marker
                staged.write_bytes(contents)
                if track_ack:
                    expected[str(name)] = hashlib.sha256(contents).hexdigest()
            events.seek(0, os.SEEK_END)
            started = time.monotonic()
            for name in selected:
                path = local / name
                (staged_dir / path.name).replace(path)
            pending = set(selected)
            arrival = None
            acknowledged = None
            while pending or (track_ack and expected):
                if time.monotonic() > started + 90 or session.poll() is not None:
                    raise RuntimeError(f"{len(pending)} files missing\n" + log.read_text()[-3000:])
                for name in list(pending):
                    with remote.joinpath(name).open("rb") as file:
                        file.seek(-4096, os.SEEK_END)
                        if file.read(4096) == marker:
                            pending.remove(name)
                if not pending and arrival is None:
                    arrival = time.monotonic()
                if track_ack and expected:
                    observe_acknowledgments(events, expected, args.capture and args.replace)
                    if not expected:
                        acknowledged = time.monotonic()
                if pending or (track_ack and expected):
                    time.sleep(.001)
            values.append(round((arrival - started) * 1000, 3))
            if track_ack:
                acks.append(round((acknowledged - started) * 1000, 3))
            time.sleep(.010)
        samples[count] = summary(values)
        if track_ack:
            acknowledgments[count] = summary(acks)
    print(json.dumps({"transport": "local stdio", "files": args.files, "edits": samples,
                      "capture": args.capture, "replace": args.replace,
                      "acknowledgments": acknowledgments}), flush=True)


def observe_acknowledgments(events, expected, captured):
    while expected:
        offset = events.tell()
        line = events.readline()
        if not line.endswith(b"\n"):
            events.seek(offset)
            return
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if event.get("type") == "change":
            change = event["change"]
            path = change["path"]
            digest = (change.get("after") or {}).get("File", {}).get("hash")
            if digest is not None and expected.get(path) == digest and change["action"] == "send":
                if captured:
                    content = bytes.fromhex(change["capture"]["hex"])
                    assert hashlib.sha256(content).hexdigest() == digest
                del expected[path]


if __name__ == "__main__":
    main()
