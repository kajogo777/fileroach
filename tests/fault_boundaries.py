"""Kill the actual client or agent at each durable protocol boundary."""

import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from fixtures import sync_command


BEFORE_INSTALL = [
    "journal.before_prepare_commit", "journal.after_prepare_commit",
    "receiver.before_transfer", "receiver.during_transfer", "receiver.after_verification",
    "receiver.before_replacement_record", "receiver.before_exchange",
]
AFTER_INSTALL = [
    "receiver.after_exchange", "receiver.before_ack", "receiver.after_ack",
    "journal.before_finish_commit", "journal.after_finish_commit",
]
BATCH_BARRIERS = {
    "sender.before_batch_install": 0,
    "receiver.waiting_for_batch_install": 0,
    "receiver.before_batch_record": 0,
    "receiver.after_batch_record": 0,
    "receiver.after_batch_swap": 1,
    "receiver.before_batch_directory_sync": 2,
    "receiver.after_batch_directory_sync": 2,
    "receiver.before_ack": 2,
    "receiver.after_ack": 2,
}


def main(binary, timings):
    before = b"last acknowledged version"
    after = b"new revision\n" * 12000
    for point in BEFORE_INSTALL + AFTER_INSTALL:
        with tempfile.TemporaryDirectory(prefix="fileroach-crash.") as temp:
            base = Path(temp)
            local, peer = base / "local", base / "peer"
            local.mkdir()
            peer.mkdir()
            old, new = local / "file", peer / "file"
            marker = base / "crash"
            env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
            command = sync_command(binary, local, f"local:{peer}", "--once")
            old.write_bytes(before)
            subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
            old.write_bytes(after)
            result = subprocess.run(
                command, env=env | {"FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)},
                capture_output=True, timeout=10,
            )
            assert marker.exists() and marker.read_text() == point, (point, result.stderr)
            assert old.read_bytes() == after
            assert new.read_bytes() == (before if point in BEFORE_INSTALL else after), point
            if point == "receiver.before_replacement_record":
                assert len(list(peer.glob(".fileroach/recovery-*.payload"))) == 1
                assert not list(peer.glob(".fileroach/recovery-*.pending"))

            started = time.monotonic()
            recovered = subprocess.run(command, env=env, capture_output=True, timeout=10)
            elapsed = time.monotonic() - started
            if point == "receiver.before_replacement_record":
                assert not list(peer.glob(".fileroach/recovery-*")), point
            if point in ("journal.after_prepare_commit", "receiver.before_replacement_record", "receiver.before_exchange"):
                assert recovered.returncode == 2 and new.read_bytes() == before, (point, recovered.stderr)
                old.write_bytes(before)
                subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
                old.write_bytes(after)
                subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
            else:
                assert recovered.returncode == 0, (point, recovered.stderr)
            assert old.read_bytes() == after == new.read_bytes(), point
            assert not list(peer.glob(".fileroach/recovery-*")), point
            assert not list(peer.glob(".fileroach/stage-*")), point
            print_recovery(point, elapsed, recovered.returncode, timings)
    for point, installed in BATCH_BARRIERS.items():
        with tempfile.TemporaryDirectory(prefix="fileroach-crash-batch.") as temp:
            base = Path(temp)
            local, peer = base / "local", base / "peer"
            peer.mkdir()
            files = [Path("a/first"), Path("b/second")]
            for path in files:
                (local / path).parent.mkdir(parents=True)
                (local / path).write_bytes(before)
            env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
            command = sync_command(binary, local, f"local:{peer}", "--once")
            subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
            contents = b"bounded new files"
            for path in files:
                (local / path).write_bytes(contents)
            marker = base / "crash"
            result = subprocess.run(
                command, env=env | {"FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)},
                capture_output=True, timeout=10,
            )
            assert marker.exists() and marker.read_text() == point, (point, result.stderr)
            expected = [contents] * installed + [before] * (len(files) - installed)
            assert [(peer / path).read_bytes() for path in files] == expected, point
            if point == "receiver.before_batch_record":
                assert len(list(peer.glob(".fileroach/batch-direct-*.payload"))) == 2
                assert not list(peer.glob(".fileroach/batch-*.pending"))
            started = time.monotonic()
            recovered = subprocess.run(command, env=env, capture_output=True, timeout=10)
            elapsed = time.monotonic() - started
            assert recovered.returncode == (0 if installed == len(files) else 2), (point, recovered.stderr)
            assert [(peer / path).read_bytes() for path in files] == expected, point
            assert not list(peer.glob(".fileroach/batch-*")), point
            print_recovery(point, elapsed, recovered.returncode, timings)
    for second_edit in (False, True):
        race_batch(binary, second_edit)
    abort_staging(binary)
    abort_mixed_upload(binary)
    abort_mixed_upload(binary, peer_edit=True)
    confirm_truncation(binary)
    moved_batch_parent(binary)
    changed_cold_seed_source(binary)
    for committed in (False, True):
        crash_seed_roll(binary, committed)
    race_empty_seed(binary)


def crash_seed_roll(binary, committed):
    with tempfile.TemporaryDirectory(prefix="fileroach-seed-roll.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        files = {f"fixture-{index:04d}": f"seed-{index}".encode() for index in range(800)}
        for name, contents in files.items():
            (local / name).write_bytes(contents)
        command = sync_command(binary, local, f"local:{peer}")
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        marker = base / "crash"
        point = "journal.after_seed_roll_commit" if committed else "journal.before_seed_roll_commit"
        killed = subprocess.run(command, env=env | {
            "FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker),
        }, capture_output=True, timeout=20)
        assert killed.returncode and marker.read_text() == point, killed.stderr
        first = {file.name for file in peer.glob("fixture-*")}
        assert len(first) == 512
        assert all((peer / name).read_bytes() == files[name] for name in first)
        missing = files.keys() - first
        if committed:
            concurrent = min(missing)
            (peer / concurrent).write_bytes(b"independent peer edit")
        resumed = subprocess.run([*command, "--once"], env=env, capture_output=True, timeout=20)
        assert resumed.returncode == (2 if committed else 0), resumed.stderr
        assert all((local / name).read_bytes() == contents for name, contents in files.items())
        expected = dict(files) if not committed else {name: files[name] for name in first}
        if committed:
            expected[concurrent] = b"independent peer edit"
        assert {file.name: file.read_bytes() for file in peer.glob("fixture-*")} == expected
        assert not list(peer.glob(".fileroach/stage-*"))
        print(json.dumps({"point": point, "prior_window_preserved": True}))


def race_empty_seed(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-seed-destination.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        for name in ("first", "second"):
            (local / name).write_bytes(b"seed content")
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        command = sync_command(binary, local, f"local:{peer}")
        (base / "before_batch_swap.arm").touch()
        log = base / "events"
        with log.open("wb") as output, subprocess.Popen(
            command, env=env | {"FILEROACH_TEST_PAUSE_DIR": str(base)}, stdout=output, stderr=output,
        ) as process:
            try:
                wait_for_gate(process, base, "before_batch_swap")
                (peer / "first").write_bytes(b"independent creation")
                (base / "before_batch_swap.resume").touch()
                deadline = time.monotonic() + 8
                while b"without overwriting" not in log.read_bytes():
                    assert process.poll() is None and time.monotonic() < deadline, log.read_bytes()
                    time.sleep(.002)
            finally:
                if process.poll() is None:
                    process.terminate()
        resumed = subprocess.run([*command, "--once"], env=env, capture_output=True, timeout=20)
        assert resumed.returncode == 2, resumed.stderr
        assert (peer / "first").read_bytes() == b"independent creation"
        assert (local / "first").read_bytes() == b"seed content"
        assert not list(peer.glob(".fileroach/stage-*"))
        print(json.dumps({"peer_created_file_during_seed": True, "preserved": True}))


def race_batch(binary, second_edit):
    with tempfile.TemporaryDirectory(prefix="fileroach-batch-race.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        command = sync_command(binary, local, f"local:{peer}", "--once")
        for name in ("a", "b"):
            (local / name).write_bytes(b"original")
        subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
        for name in ("a", "b"):
            (local / name).write_bytes(b"sender")
        (base / "before_batch_swap.arm").touch()
        if second_edit:
            (base / "before_batch_restore.arm").touch()
        with subprocess.Popen(command, env=env | {"FILEROACH_TEST_PAUSE_DIR": str(base)},
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
            try:
                wait_for_gate(process, base, "before_batch_swap")
                (peer / "a").write_bytes(b"peer before swap")
                (base / "before_batch_swap.resume").touch()
                if second_edit:
                    wait_for_gate(process, base, "before_batch_restore")
                    (peer / "a").write_bytes(b"peer after swap")
                    (base / "before_batch_restore.resume").touch()
                _, error = process.communicate(timeout=10)
                assert process.returncode and b"destination changed during installation" in error, error
            finally:
                if process.poll() is None:
                    process.kill()
        assert (local / "a").read_bytes() == b"sender"
        assert (peer / "a").read_bytes() == (b"peer after swap" if second_edit else b"peer before swap")
        assert (peer / "b").read_bytes() == b"original"
        if second_edit:
            for _ in range(2):
                recovered = subprocess.run(command, env=env, capture_output=True, timeout=10)
                assert recovered.returncode and b"divergent displaced entry" in recovered.stderr
                assert b"peer before swap" in [p.read_bytes() for p in peer.glob(".fileroach/batch-*.payload")]
        else:
            recovered = subprocess.run(command, env=env, capture_output=True, timeout=10)
            assert recovered.returncode == 2, recovered.stderr
            assert not list(peer.glob(".fileroach/batch-*"))
        print(json.dumps({"peer_edits": 2 if second_edit else 1, "preserved": True}))


def moved_batch_parent(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-batch-parent.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        (local / "dir").mkdir(parents=True)
        peer.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        command = sync_command(binary, local, f"local:{peer}", "--once")
        for name in ("a", "b"):
            (local / "dir" / name).write_bytes(b"old")
        subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
        for name in ("a", "b"):
            (local / "dir" / name).write_bytes(b"new")
        gate = "before_batch_swap"
        (base / f"{gate}.arm").touch()
        with subprocess.Popen(command, env=env | {"FILEROACH_TEST_PAUSE_DIR": str(base)},
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
            try:
                wait_for_gate(process, base, gate)
                (peer / "dir").rename(base / "moved")
                (peer / "dir").mkdir()
                (base / f"{gate}.resume").touch()
                _, error = process.communicate(timeout=10)
                assert process.returncode == 1 and b"destination directory moved during sync" in error, error
            finally:
                if process.poll() is None:
                    process.kill()
        assert not list((peer / "dir").iterdir())
        for name in ("a", "b"):
            assert (base / "moved" / name).read_bytes() == b"old"
            assert (local / "dir" / name).read_bytes() == b"new"
        print(json.dumps({"moved_batch_parent": True, "originals_preserved": True}))


def changed_cold_seed_source(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-cold-seed-source.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        command = sync_command(binary, local, f"local:{peer}")
        (local / "a").write_bytes(b"old")
        (local / "b").write_bytes(b"unchanged")
        gate = "before_upload_sources"
        (base / f"{gate}.arm").touch()
        log = base / "sync.log"
        with log.open("wb") as output, subprocess.Popen(
            command, env=env | {"FILEROACH_TEST_PAUSE_DIR": str(base)}, stdout=output, stderr=output,
        ) as process:
            try:
                wait_for_gate(process, base, gate)
                (local / "a").write_bytes(b"new contents")
                (base / f"{gate}.resume").touch()
                deadline = time.monotonic() + 8
                while b"upload source could not be prepared" not in log.read_bytes():
                    assert process.poll() is None and time.monotonic() < deadline, log.read_bytes()
                    time.sleep(.002)
            finally:
                if process.poll() is None:
                    process.terminate()
        subprocess.run([*command, "--once"], env=env, check=True, capture_output=True, timeout=10)
        assert (peer / "a").read_bytes() == b"new contents"
        assert (peer / "b").read_bytes() == b"unchanged"
        print(json.dumps({"cold_seed_source_changed": True, "retry_converged": True}))


def wait_for_gate(process, base, point):
    deadline = time.monotonic() + 8
    while not (base / f"{point}.waiting").exists():
        assert process.poll() is None and time.monotonic() < deadline, point
        time.sleep(.002)


def abort_staging(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-abort-stage.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        command = sync_command(binary, local, f"local:{peer}", "--once")
        for name in ("a", "b"):
            (local / name).write_bytes(b"original")
        subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
        for name in ("a", "b"):
            (local / name).write_bytes(b"planned replacement")
        (base / "before_batch_stage.arm").touch()
        with subprocess.Popen(command, env=env | {"FILEROACH_TEST_PAUSE_DIR": str(base)},
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
            try:
                wait_for_gate(process, base, "before_batch_stage")
                (local / "a").write_bytes(b"changed")
                (base / "before_batch_stage.resume").touch()
                _, error = process.communicate(timeout=10)
                assert process.returncode and b"source changed during sync" in error, error
            finally:
                if process.poll() is None:
                    process.kill()
        assert all((peer / name).read_bytes() == b"original" for name in ("a", "b"))
        subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
        assert (peer / "a").read_bytes() == b"changed"
        assert (peer / "b").read_bytes() == b"planned replacement"
        print(json.dumps({"staging_aborted": True, "retry_converged": True}))


def abort_mixed_upload(binary, peer_edit=False):
    with tempfile.TemporaryDirectory(prefix="fileroach-abort-upload.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        command = sync_command(binary, local, f"local:{peer}", "--once")
        replacing = local / "existing"
        replacing.write_bytes(b"original")
        subprocess.run(command, env=env, check=True, capture_output=True, timeout=10)
        replacing.write_bytes(b"")
        (local / "new").write_bytes(b"new file")
        gate = "before_upload_sources"
        (base / f"{gate}.arm").touch()
        with subprocess.Popen(command, env=env | {"FILEROACH_TEST_PAUSE_DIR": str(base)},
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
            try:
                wait_for_gate(process, base, gate)
                replacing.write_bytes(b"finished checkout")
                (base / f"{gate}.resume").touch()
                _, error = process.communicate(timeout=10)
                assert process.returncode and b"source changed during sync" in error, error
            finally:
                if process.poll() is None:
                    process.kill()
        assert (peer / "existing").read_bytes() == b"original"
        assert not (peer / "new").exists()

        if peer_edit:
            (peer / "existing").write_bytes(b"independent edit")
        recovered = subprocess.run(command, env=env, capture_output=True, timeout=10)
        assert recovered.returncode == (2 if peer_edit else 0), (recovered.stdout, recovered.stderr)
        assert (peer / "existing").read_bytes() == (b"independent edit" if peer_edit else b"finished checkout")
        assert replacing.read_bytes() == b"finished checkout"
        assert (peer / "new").read_bytes() == b"new file"
        print(json.dumps({"mixed_upload_source_changed": True, "independent_edit": peer_edit,
                          "retry_converged": not peer_edit}))


def confirm_truncation(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-truncation.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        source, destination = local / "file", peer / "file"
        source.write_bytes(b"original")
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        command = sync_command(binary, local, f"local:{peer}", "--json")
        log_path = base / "live.log"
        gate = "before_truncation_rescan"
        with log_path.open("wb") as log, subprocess.Popen(
            command, env=env | {"FILEROACH_TEST_PAUSE_DIR": str(base)}, stdout=log, stderr=log,
        ) as process:
            try:
                deadline = time.monotonic() + 8
                while '"type":"ready"' not in log_path.read_text():
                    assert process.poll() is None and time.monotonic() < deadline
                    time.sleep(.002)
                assert destination.read_bytes() == b"original"
                (base / f"{gate}.arm").touch()
                source.write_bytes(b"")
                wait_for_gate(process, base, gate)
                assert destination.read_bytes() == b"original"
                source.write_bytes(b"finished checkout")
                (base / f"{gate}.resume").touch()
                subprocess.run([binary, "flush", "--config", local / "fileroach.toml"], env=env, check=True, timeout=10)
                assert destination.read_bytes() == b"finished checkout"
                assert '"size":0' not in log_path.read_text()

                (base / f"{gate}.arm").unlink()
                source.write_bytes(b"")
                subprocess.run([binary, "flush", "--config", local / "fileroach.toml"], env=env, check=True, timeout=10)
                assert destination.read_bytes() == b""
            finally:
                if process.poll() is None:
                    process.terminate()
        print(json.dumps({"transient_empty_skipped": True, "persistent_empty_transferred": True}))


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
