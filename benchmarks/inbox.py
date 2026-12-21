"""Time encrypted offline recovery with local object storage and isolated peers.

Run from the repo root. The fleet measurement sums drain wall time in groups of
four, excluding setup and publication. No cloud credentials or network required.
"""
import argparse
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile
import time


def build():
    command = ["cargo", "test", "--release", "-p", "fileroach", "--features", "cli",
               "--lib", "--no-run", "--message-format=json"]
    output = subprocess.check_output(command, text=True)
    return next(row["executable"] for row in map(json.loads, output.splitlines())
                if row.get("executable") and row["target"]["name"] == "fileroach")


def wave(binary, size, files):
    with tempfile.TemporaryDirectory() as tmp:
        jobs = []
        try:
            for index in range(size):
                state = Path(tmp).resolve() / str(index)
                state.mkdir(mode=0o700)
                with (state / "output").open("wb") as log:
                    env = os.environ | {"FR_INBOX_CHILD": "1", "FR_INBOX_BENCH": str(files),
                                        "FILEROACH_STATE_DIR": str(state),
                                        "FILEROACH_TEST_INBOX": str(state)}
                    proc = subprocess.Popen(
                        [binary, "--exact", "native::inbox::tests::offline_roundtrip", "--nocapture"],
                        env=env, stdout=log, stderr=log)
                jobs.append((state, proc))
            deadline = time.monotonic() + 90
            while not all((path / "ready").exists() for path, _ in jobs):
                for path, proc in jobs:
                    if proc.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError((path / "output").read_text()[-2000:])
                time.sleep(.025)
            start = time.monotonic()
            for path, _ in jobs:
                (path / "go").touch()
            for path, proc in jobs:
                if proc.wait(timeout=120):
                    raise RuntimeError((path / "output").read_text()[-2000:])
            elapsed = time.monotonic() - start
            samples = [json.loads(line.removeprefix("INBOX_SAMPLE "))
                       for path, _ in jobs for line in (path / "output").read_text().splitlines()
                       if line.startswith("INBOX_SAMPLE ")]
            if len(samples) != size:
                raise RuntimeError("Missing inbox benchmark samples")
            return elapsed, samples
        finally:
            for _, proc in jobs:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--roots", type=int, default=20)
    parser.add_argument("--files", type=int, default=1,
                        help="Cycle the 120 saves across this many files per worktree")
    args = parser.parse_args()
    if not 1 <= args.files <= 120:
        parser.error("expected 1 to 120 files")
    if args.roots < 1:
        parser.error("expected at least one root")
    binary = build()
    saves, drains, waves = [], [], []
    for offset in range(0, args.roots, 4):
        duration, results = wave(binary, min(4, args.roots - offset), args.files)
        waves.append(duration)
        for sample in results:
            saves.extend(sample["capture_us"])
            drains.append(sample["drain_us"])
    print(json.dumps({"roots": args.roots, "files": args.files, "wave_seconds": waves, "fleet_seconds": sum(waves),
                      "median_drain_ms": statistics.median(drains) / 1000,
                      "median_capture_ms": statistics.median(saves) / 1000,
                      "p95_capture_ms": sorted(saves)[len(saves)*95//100] / 1000}, indent=2))
