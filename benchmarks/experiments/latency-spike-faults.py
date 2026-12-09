"""Focused process-crash and conflict checks for local performance prototypes."""

import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import time

import sys as _fixture_sys
from pathlib import Path as _FixturePath
_fixture_sys.path.insert(0, str(_FixturePath(__file__).resolve().parents[1]))

from fileroach_runner import fileroach_agent, fileroach_sync, metadata_dir


BINARY = str(Path(sys.argv[1]).resolve(strict=True))
NAMES = [f"file-{i:04}.txt" for i in range(24)]
OLD = b"old revision" * 800
NEW = b"new revision" * 800


def fixture(root):
    left, right = root / "local", root / "peer"
    left.mkdir()
    right.mkdir()
    for name in NAMES:
        (left / name).write_bytes(OLD)
    return left, right


def sync_command(left, right, once=True):
    return fileroach_sync(BINARY, left, f"local:{right}", *(["--once"] if once else []))


def sync(command, env, codes=(0,)):
    result = subprocess.run(command, env=env, capture_output=True, timeout=30)
    assert result.returncode in codes, (result.returncode, result.stderr)
    return result


def fault_test(root, mode, initial, point, expected):
    left, right = fixture(root)
    command = sync_command(left, right, once=mode != "early")
    env = os.environ | {"BENTO_STATE_DIR": str(root / "state"), "BENTO_SPIKE": mode}
    if not initial:
        sync(command, env)
        for name in NAMES:
            (left / name).write_bytes(NEW)
    marker = root / "crashed"
    completed = sync(
        command, env | {"BENTO_TEST_CRASH_AT": point, "BENTO_TEST_CRASH_MARKER": str(marker)},
        codes=(1, -9),
    )
    assert marker.is_file() and marker.read_text() == point, completed.stderr
    for name in NAMES:
        file = right / name
        assert (file.read_bytes() if file.exists() else None) == expected, (mode, point, name)
    sync(sync_command(left, right), env, codes=(0,) if expected is not None else (0, 2))
    assert not list((right / metadata_dir(BINARY)).glob("stage-*"))
    assert not list((right / metadata_dir(BINARY)).glob("batch-*"))
    return {"experiment": mode, "boundary": point, "verified": True}


def parallel_conflict(root):
    left, right = fixture(root)
    command = sync_command(left, right)
    env = os.environ | {"BENTO_STATE_DIR": str(root / "state"), "BENTO_SPIKE": "parallel"}
    sync(command, env)
    for name in NAMES:
        (left / name).write_bytes(NEW)
    gate = root / "resume-swap"
    process = subprocess.Popen(command, env=env | {"BENTO_SPIKE_TEST_SWAP_GATE": str(gate)},
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        deadline = time.monotonic() + 5
        while not gate.with_suffix(".waiting").exists():
            assert process.poll() is None and time.monotonic() < deadline
            time.sleep(.002)
        (right / NAMES[0]).write_bytes(b"independent peer edit")
        gate.touch()
        _, error = process.communicate(timeout=10)
        assert process.returncode != 0 and b"destination changed during installation" in error, error
        assert (left / NAMES[0]).read_bytes() == NEW
        assert (right / NAMES[0]).read_bytes() == b"independent peer edit"
        assert {(right / n).read_bytes() for n in NAMES[1:]} <= {OLD, NEW}
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
    sync(command, env, codes=(2,))
    assert (right / NAMES[0]).read_bytes() == b"independent peer edit"
    assert not list((right / metadata_dir(BINARY)).glob("batch-*"))
    return {"experiment": "parallel", "boundary": "peer edit between check and swap", "verified": True}


def frame(item):
    body = json.dumps(item, separators=(",", ":")).encode()
    return struct.pack(">I", len(body)) + body


def snapshot(contents):
    return {"size": len(contents), "hash": hashlib.sha256(contents).hexdigest(), "executable": False}


def append_integrity(root):
    left, right = fixture(root)
    for name in NAMES[:2]:
        (right / name).write_bytes(OLD)
    suffix = b"append revision"
    handshake = frame({"Hello": {"version": 18, "ignore": [], "root": None}})
    uploads = [
        {"id": f"{i:032x}", "path": name, "file": snapshot(OLD + suffix),
         "before": {"File": snapshot(OLD)}, "append_from": len(OLD)}
        for i, name in enumerate(NAMES[:2])
    ]
    command = fileroach_agent(BINARY, right)
    request = handshake + frame({"Put": uploads})
    bad = subprocess.run(command, input=request + suffix + b"!" * len(suffix),
                         capture_output=True, timeout=10)
    assert bad.returncode and b"source changed" in bad.stderr
    assert all((right / name).read_bytes() == OLD for name in NAMES[:2])
    subprocess.run(command, input=request + suffix * 2, check=True, capture_output=True, timeout=10)
    assert all((right / name).read_bytes() == OLD + suffix for name in NAMES[:2])
    return {"experiment": "append", "boundary": "mixed batch with a bad suffix", "verified": True}


for label, control in (
    ("parallel", lambda root: fault_test(root, "parallel", False, "receiver.before_batch_directory_sync", NEW)),
    ("parallel-race", parallel_conflict),
    ("append", append_integrity),
    ("barrier-before", lambda root: fault_test(root, "group-sync", True, "receiver.before_seed_group_barrier", None)),
    ("barrier-after", lambda root: fault_test(root, "group-sync", True, "receiver.after_seed_group_barrier", None)),
    ("barrier-published", lambda root: fault_test(root, "group-sync", True, "receiver.before_batch_directory_sync", OLD)),
    ("early", lambda root: fault_test(root, "early", True, "journal.after_prepare_commit", None)),
):
    with tempfile.TemporaryDirectory(prefix=f"spike-{label}.") as root:
        print(json.dumps(control(Path(root))), flush=True)
