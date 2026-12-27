"""Capture a moving APFS image while four roots recover. No process freeze."""

import json
import os
import shutil
import tempfile
import time
from pathlib import Path

from contention import data, prepare, roots
from disk_cut import call, clone, here, mounted

count = 512


def verify(receiver, full):
    counts = []
    for i in roots:
        paths = list((receiver.directory / str(i)).glob("[0-9]*"))
        if full:
            assert len(paths) == count
        for path in paths:
            j = int(path.name)
            assert j in range(count)
            assert path.read_bytes() == data(i, j)
            assert bool(path.stat().st_mode & 0o100) == (j % 7 == 0)
        counts.append(len(paths))
    cursors = list(receiver.state.glob("inbox-v2-*.json"))
    assert len(cursors) == len(roots)
    advanced = 0
    for path in cursors:
        c = json.loads(path.read_bytes())
        if full:
            assert c["next"] == 1 and c["installing"] is None
        advanced += int(c["next"] == 1)
    return counts, advanced


def run(d):
    template = d / "prepared.dmg"
    mnt = d / "vol"
    call(
        "diskutil",
        "image",
        "create",
        "blank",
        "--format",
        "RAW",
        "--size",
        "512MiB",
        "--volumeName",
        "FRBusy",
        "--fs",
        "APFS",
        template,
    )
    with mounted(template, mnt, "noowners"):
        (mnt / "b").mkdir(mode=0o700)
    with mounted(template, mnt):
        b = prepare(mnt / "b", "candidate", count)
    for target in (1, 300, 600, 1150, 1550, 1950, "ack"):
        live = d / "live.dmg"
        frozen = d / "cut.dmg"
        clone(template, live)
        with mounted(live, mnt):
            with b.run(expected_exit=True) as proc:
                if target == "ack":
                    b.wait_active()
                    result = b.cli("drain")
                    assert result.returncode == 0, result.stderr
                else:
                    deadline = time.monotonic() + 20
                    while True:
                        n = sum(
                            sum(1 for name in os.listdir(b.directory / str(i)) if name.isdigit())
                            for i in roots
                        )
                        if n >= target:
                            break
                        assert proc.poll() is None and time.monotonic() < deadline
                        time.sleep(0.001)
                clone(live, frozen)
                proc.kill()
                proc.wait(timeout=5)
            (mnt / "b" / "later").write_text("exclude")
        live.unlink()
        with mounted(frozen, mnt):
            assert not (mnt / "b" / "later").exists()
            counts, advanced = verify(b, target == "ack")
            with b.run():
                b.wait_active()
                for _ in range(2):
                    result = b.cli("drain")
                    assert not result.returncode, result.stderr
                    verify(b, True)
            print(
                json.dumps(
                    {
                        "target": target,
                        "last_seen": n if target != "ack" else count * len(roots),
                        "visible": counts,
                        "cursors": advanced,
                        "verified_twice": count * len(roots),
                    }
                ),
                flush=True,
            )
        frozen.unlink()


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Enable assertions")
    d = Path(tempfile.mkdtemp(prefix="fr-multi.", dir=here))
    try:
        run(d)
    finally:
        if not os.path.ismount(d / "vol"):
            shutil.rmtree(d)
