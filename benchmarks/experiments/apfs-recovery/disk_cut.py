"""Freeze the receiver, clone the mounted APFS image, remount the clone before replay."""

import ctypes
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

sys.path.insert(0, str(Path.cwd() / "tests"))
from native_inbox import Sandbox

here = Path(__file__).resolve().parent
libc = ctypes.CDLL(None, use_errno=True)


def clone(src, dst):
    if libc.clonefile(os.fsencode(src), os.fsencode(dst), 0) != 0:
        raise OSError(ctypes.get_errno(), "clonefile failed")


def call(*cmd):
    return subprocess.check_output(cmd, text=True)


@contextmanager
def mounted(disk, mnt, options="owners"):
    mnt.mkdir(exist_ok=True)
    assert not os.path.ismount(mnt)
    call(
        "diskutil",
        "image",
        "attach",
        "--nobrowse",
        "--mountPoint",
        mnt,
        "--mountOptions",
        options,
        disk,
    )
    try:
        assert os.path.ismount(mnt)
        yield
    finally:
        call("diskutil", "eject", mnt)


def prepare(d, mnt):
    bucket = d / "store"
    bucket.mkdir()
    sender = Sandbox(here / "candidate", d / "sender", bucket)
    b = Sandbox(here / "candidate", mnt / "b", bucket)
    sender.configure(b, listen=True)
    with sender.run():
        b.configure(sender, listen=True, endpoint=sender.address())
        b.config.write_text(
            'inbox="test"\n' + b.config.read_text() + '\n[stores.test]\nurl="s3://test-bucket"\n'
        )
        with b.run():
            b.ready()
            b.flush()
        expected = {}
        for i in range(259):
            name = f"item-{i:03}"
            data = os.urandom((i % 7 + 1) * 4096 + i)
            path = sender.root / name
            path.write_bytes(data)
            path.chmod(0o700 if i % 3 == 0 else 0o600)
            expected[name] = (data, i % 3 == 0)
        sender.flush()
    shutil.rmtree(sender.directory)
    assert len(list(bucket.glob("fr2-*-commit-*"))) == 1
    return b, expected


def wait_stop(proc):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        pid, status = os.waitpid(proc.pid, os.WUNTRACED | os.WNOHANG)
        if pid:
            if os.WIFSTOPPED(status) and os.WSTOPSIG(status) == signal.SIGSTOP:
                return
            proc.returncode = os.waitstatus_to_exitcode(status)
            raise RuntimeError(f"early exit {proc.returncode}")
        time.sleep(0.0005)
    raise TimeoutError("waiting for test hook")


def check(b, expected, low, high, complete):
    paths = list(b.root.glob("item-*"))
    assert low <= len(paths) <= high, (low, len(paths), high)
    for path in paths:
        data, mode = expected[path.name]
        assert path.read_bytes() == data and bool(path.stat().st_mode & 0o100) == mode, path.name
    (cursor,) = b.state.glob("inbox-v2-*.json")
    c = json.loads(cursor.read_bytes())
    assert c["next"] == int(complete) and (c["installing"] is None) == complete, (
        c["next"],
        complete,
    )
    return len(paths)


points = [
    ("receiver.before_seed_data_sync", 0, 0),
    ("receiver.after_seed_data_sync", 0, 0),
    ("first_link", 0, 1),
    ("link_64", 0, 64),
    ("receiver.before_batch_directory_sync", 0, 128),
    ("receiver.after_batch_directory_sync", 128, 128),
    ("link_129", 128, 129),
    ("inbox.after_install", 259, 259),
    ("ack", 259, 259),
]


def exercise(d, rounds):
    mnt = d / "vol"
    template = d / "prepared.dmg"
    call(
        "diskutil",
        "image",
        "create",
        "blank",
        "--format",
        "RAW",
        "--size",
        "256MiB",
        "--volumeName",
        "FRGate",
        "--fs",
        "APFS",
        template,
    )
    with mounted(template, mnt, "noowners"):
        (mnt / "b").mkdir(mode=0o700)
    with mounted(template, mnt):
        b, expected = prepare(d, mnt)
    for trial in range(rounds):
        for point, low, high in points:
            live = d / "live.dmg"
            frozen = d / "cut.dmg"
            clone(template, live)
            with mounted(live, mnt):
                b.binary = here / ("candidate" if point == "ack" else "stop")
                with b.run(expected_exit=True, extra_env={"FR_STOP": point}) as proc:
                    try:
                        if point == "ack":
                            b.wait_active()
                            result = b.cli("drain", "--timeout", "10")
                            assert not result.returncode, result.stderr
                        else:
                            wait_stop(proc)
                        start = time.monotonic_ns()
                        clone(live, frozen)
                        us = (time.monotonic_ns() - start) // 1000
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                            proc.wait(timeout=5)
                assert check(b, expected, high, high, point == "ack") == high
                (mnt / "b" / "later").write_text("exclude after-cut mutations")
            live.unlink()
            with mounted(frozen, mnt):
                assert not (mnt / "b" / "later").exists()
                visible = check(b, expected, low, high, point == "ack")
                staged = list((b.root / ".fileroach").glob("stage-*"))
                values = set(expected.values())
                for path in staged:
                    if point != "receiver.before_seed_data_sync":
                        assert (path.read_bytes(), bool(path.stat().st_mode & 0o100)) in values, (
                            path.name
                        )
                b.binary = here / "candidate"
                with b.run():
                    b.wait_active()
                    for _ in range(2):
                        result = b.cli("drain", "--timeout", "10")
                        assert not result.returncode, result.stderr
                        check(b, expected, 259, 259, True)
                print(
                    json.dumps(
                        {
                            "trial": trial,
                            "point": point,
                            "live": high,
                            "visible": visible,
                            "stages": len(staged),
                            "clone_us": us,
                            "replay_verified": 259,
                            "repeat_drain": True,
                        }
                    ),
                    flush=True,
                )
            frozen.unlink()


if __name__ == "__main__":
    assert __debug__
    if not __debug__:
        sys.exit("enable assertions")
    temp = Path(tempfile.mkdtemp(prefix="fr-cut.", dir=here))
    try:
        exercise(temp, int(sys.argv[1]))
    finally:
        if not os.path.ismount(temp / "vol"):
            shutil.rmtree(temp)
