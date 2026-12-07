"""Kill the actual client or agent at each durable protocol boundary."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


BEFORE_INSTALL = [
    "journal.before_prepare_commit", "journal.after_prepare_commit",
    "receiver.before_transfer", "receiver.during_transfer", "receiver.after_verification",
    "receiver.before_exchange",
]
AFTER_INSTALL = [
    "receiver.after_exchange", "receiver.before_ack", "receiver.after_ack",
    "journal.before_finish_commit", "journal.after_finish_commit",
]
BATCH_BARRIERS = ["receiver.before_batch_directory_sync", "receiver.after_batch_directory_sync"]


def main(binary, timings):
    before = b"last acknowledged version"
    after = b"new revision\n" * 12000
    for point in BEFORE_INSTALL + AFTER_INSTALL:
        with tempfile.TemporaryDirectory(prefix="bento-crash.") as temp:
            base = Path(temp)
            local, peer = base / "local", base / "peer"
            local.mkdir()
            peer.mkdir()
            old, new = local / "file", peer / "file"
            marker = base / "crash"
            env = os.environ | {"BENTO_STATE_DIR": str(base / "state")}
            command = [binary, "sync", local, f"local:{peer}", "--once"]
            old.write_bytes(before)
            subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
            old.write_bytes(after)
            result = subprocess.run(
                command, env=env | {"BENTO_TEST_CRASH_AT": point, "BENTO_TEST_CRASH_MARKER": str(marker)},
                capture_output=True, timeout=10,
            )
            assert marker.exists() and marker.read_text() == point, (point, result.stderr)
            assert old.read_bytes() == after
            assert new.read_bytes() == (before if point in BEFORE_INSTALL else after), point

            started = time.monotonic()
            recovered = subprocess.run(command, env=env, capture_output=True, timeout=10)
            elapsed = time.monotonic() - started
            if point in BEFORE_INSTALL and point != "journal.before_prepare_commit":
                assert recovered.returncode == 2 and new.read_bytes() == before, (point, recovered.stderr)
                old.write_bytes(before)
                subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
                old.write_bytes(after)
                subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
            else:
                assert recovered.returncode == 0, (point, recovered.stderr)
            assert old.read_bytes() == after == new.read_bytes(), point
            assert not list(peer.glob(".bento/recovery-*")), point
            assert not list(peer.glob(".bento/stage-*")), point
            print_recovery(point, elapsed, recovered.returncode, timings)
    for point in BATCH_BARRIERS:
        with tempfile.TemporaryDirectory(prefix="bento-crash-batch.") as temp:
            base = Path(temp)
            local, peer = base / "local", base / "peer"
            peer.mkdir()
            files = [Path("a/first"), Path("b/second")]
            for path in files:
                (local / path).parent.mkdir(parents=True)
                (local / path).write_bytes(before)
            env = os.environ | {"BENTO_STATE_DIR": str(base / "state")}
            command = [binary, "sync", local, f"local:{peer}", "--once"]
            subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
            contents = b"bounded new files"
            for path in files:
                (local / path).write_bytes(contents)
            marker = base / "crash"
            result = subprocess.run(
                command, env=env | {"BENTO_TEST_CRASH_AT": point, "BENTO_TEST_CRASH_MARKER": str(marker)},
                capture_output=True, timeout=10,
            )
            assert marker.exists() and marker.read_text() == point, (point, result.stderr)
            assert all((peer / path).read_bytes() == contents for path in files), point
            assert list(peer.glob(".bento/batch-*.json")), point
            started = time.monotonic()
            recovered = subprocess.run(command, env=env, capture_output=True, timeout=10)
            elapsed = time.monotonic() - started
            assert recovered.returncode == 0, (point, recovered.stderr)
            assert all((peer / path).read_bytes() == contents for path in files), point
            assert not list(peer.glob(".bento/batch-*")), point
            print_recovery(point, elapsed, recovered.returncode, timings)


def print_recovery(point, elapsed, status, timings):
    if timings:
        print(json.dumps({"point": point, "seconds_to_reconciliation": elapsed,
                          "reconciliation_exit": status}), flush=True)
    else:
        print(point, "recovered", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--timings", action="store_true")
    args = parser.parse_args()
    main(str(args.binary.resolve(strict=True)), args.timings)
