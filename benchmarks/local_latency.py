"""Measure save-to-arrival latency with two independent local workspace roots."""

import argparse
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--iterations", type=int, default=1000)
    parser.add_argument("--files", type=int, default=20000)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="bento-local-bench.") as base:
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
        env = os.environ | {"BENTO_STATE_DIR": str(base / "state")}
        log = base / "live.log"
        with log.open("wb") as output:
            session = subprocess.Popen([binary, "sync", local, f"local:{remote}", "--json"],
                                       env=env, stdout=output, stderr=output)
        try:
            deadline = time.monotonic() + 60
            while '"type":"ready"' not in log.read_text():
                if session.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(log.read_text())
                time.sleep(.05)
            samples = {}
            for count, repetitions in ((1, args.iterations), (100, 10), (1000, 5)):
                values = []
                for index in range(repetitions):
                    selected = rng.sample(names, count)
                    marker = f"workload={count} round={index}\n".encode().ljust(4096, b"x")
                    for name in selected:
                        path = local / name
                        staged = staged_dir / path.name
                        staged.write_bytes(path.read_bytes() + marker)
                    started = time.monotonic()
                    for name in selected:
                        path = local / name
                        (staged_dir / path.name).replace(path)
                    pending = set(selected)
                    while pending:
                        if time.monotonic() > started + 90 or session.poll() is not None:
                            raise RuntimeError(f"{len(pending)} files missing\n" + log.read_text()[-3000:])
                        for name in list(pending):
                            with remote.joinpath(name).open("rb") as file:
                                file.seek(-4096, os.SEEK_END)
                                if file.read(4096) == marker:
                                    pending.remove(name)
                        if pending:
                            time.sleep(.001)
                    values.append(round((time.monotonic() - started) * 1000, 3))
                    time.sleep(.010)
                ordered = sorted(values)
                samples[count] = {"p50_ms": statistics.median(values),
                                  "p95_ms": ordered[math.ceil(len(values) * .95) - 1],
                                  "p99_ms": ordered[math.ceil(len(values) * .99) - 1],
                                  "samples_ms": values}
            print(json.dumps({"transport": "local stdio", "files": args.files, "edits": samples}), flush=True)
        finally:
            session.terminate()
            try:
                session.wait(timeout=15)
            except subprocess.TimeoutExpired:
                session.kill()
                session.wait()


if __name__ == "__main__":
    main()
