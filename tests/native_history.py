"""Exercise local history, authenticated peer changes and restart boundaries."""
from contextlib import ExitStack
import argparse
import json
import os
from pathlib import Path
import tempfile
import shutil
import time

from native_peers import Peer as NativePeer, wait_for, content


class Peer(NativePeer):
    history = True


def query(peer, *args):
    reply = peer.cli(args[0], "--json", *args[1:])
    assert reply.returncode == 0, (args, reply.stderr, reply.stdout)
    return json.loads(reply.stdout)["report"]


def config_defaults(binary, base, cleanup):
    a, b = [NativePeer(binary, base / side, cleanup) for side in ("a", "b")]
    b.configure(a, listen=True)
    for name in ("extra", "scratch"):
        (b.directory / name).mkdir()
    config = b.config.read_text() + """
[roots.extra]
local = "extra"
peer = "remote"

[roots.scratch]
local = "scratch"
peer = "remote"
history = false
"""
    b.config.write_text("history = true\n" + config)
    file = b.directory / "extra" / "work"
    file.write_text("captured")
    with b.run():
        b.address()
        for name in ("project", "extra"):
            assert query(b, "history", "--root", name)["last_revision"]
        assert b.cli("history", "--root", "scratch").returncode
    file.unlink()
    query(b, "restore", "--root", "extra", "--deleted", "--", "work")
    assert file.read_text() == "captured"
    assert not (b.directory / "scratch" / ".fileroach/history").exists()
    b.config.write_text("history = false\n" + config.replace("history = false", "history = true"))
    assert b.cli("history", "--root", "project").returncode
    assert query(b, "history", "--root", "scratch")["last_revision"]


def history(binary, base, cleanup):
    a, b = [Peer(binary, base / side, cleanup) for side in ("a", "b")]
    b.configure(a, listen=True, ignore=("private",))
    file = b.root / "work"
    file.write_bytes(b"before")
    file.chmod(0o700)
    (b.root / "private").write_text("ignored")
    (b.root / "link").symlink_to("work")
    first = query(b, "history")["last_revision"]
    assert all(row["path"] != "private" for row in query(b, "log")["changes"])
    file.unlink()
    query(b, "restore", "--deleted", "--", "work")
    assert content(file, b"before") and os.access(file, os.X_OK)
    file.write_bytes(b"second")
    plan = query(b, "undo", "--", "work")["plan"]
    file.write_bytes(b"third")
    assert b.cli("restore", "--apply", plan).returncode and content(file, b"third")
    plan = query(b, "undo", "--", "work")["plan"]
    query(b, "restore", "--apply", plan)
    assert content(file, b"second")
    query(b, "restore", "--apply", plan)
    output = base / "export"
    query(b, "restore", "--revision", first, "--to", output, "--", ".")
    assert content(output / "work", b"before")
    assert os.readlink(output / "link") == "work"
    with b.run():
        a.configure(b, endpoint=b.address())
        with a.run():
            a.ready()
            a.flush()
            wait_for(lambda: content(a.root / "work", b"second"))
            (a.root / "work").unlink()
            a.flush()
            assert not file.exists()
            query(b, "restore", "--deleted", "--", "work")
            assert content(file, b"second")
            b.flush()
            wait_for(lambda: content(a.root / "work", b"second"))
            (a.root / "work").write_bytes(b"fourth")
            a.flush()
            assert content(file, b"fourth")
            plan = query(b, "undo", "--", "work")["plan"]
            query(b, "restore", "--apply", plan)
            assert content(file, b"second")
    assert content(file, b"second")


def directory_and_time(binary, base, cleanup):
    a, b = [Peer(binary, base / side, cleanup) for side in ("a", "b")]
    b.configure(a, listen=True)
    directory = b.root / "tree"
    directory.mkdir()
    data = os.urandom(1024 * 128)
    for index in range(70):
        (directory / str(index)).write_text(str(index))
    (directory / "large").write_bytes(data)
    revision = query(b, "history")["last_revision"]
    first = query(b, "log", "--", "tree/")
    second = query(b, "log", "--after", first["next"])
    assert len({r["path"] for page in (first, second) for r in page["changes"]}) == 72
    at = str(time.time_ns() // 1_000_000)
    (directory / "large").write_text("changed")
    plan = query(b, "restore", "--at", at, "--", "tree")["plan"]
    query(b, "restore", "--apply", plan)
    assert content(directory / "large", data)
    for index in range(70):
        (directory / str(index)).write_text("newer")
    preview = query(b, "restore", "--revision", revision, "--", "tree")
    assert preview["next_offset"] == 64
    page = query(b, "restore", "--review", preview["plan"], "--offset", "64")
    assert len(page["changes"]) == 6 and page["next_offset"] is None
    query(b, "restore", "--apply", preview["plan"])
    shutil.rmtree(directory)
    query(b, "restore", "--deleted", "--", "tree")
    assert content(directory / "large", data)
    assert (directory / "42").read_text() == "42"
    assert b.cli("restore", "--deleted", "--", "tree").returncode
    assert b.cli("restore", "--revision", revision, "--", "../unsafe").returncode
    assert b.cli("restore", "--revision", revision, "--", ".fileroach").returncode
    # Purge requires a fresh review and must not be part of ordinary state pruning.
    a.history = False
    a.configure(b, listen=True)
    assert a.cli("history").returncode and not (a.root / ".fileroach/history").exists()
    a.history = True
    a.configure(b, listen=True)
    source = a.root / "journal"
    source.write_text("initial")
    query(a, "history")
    source.unlink()
    review = query(a, "history", "--purge", "--", "journal")
    query(a, "history", "--purge", "--apply", review["apply"], "--", "journal")
    assert a.cli("restore", "--deleted", "--", "journal").returncode
    assert not source.exists()


def interrupted(binary, base, cleanup, point):
    a, b = [Peer(binary, base / side, cleanup) for side in ("a", "b")]
    b.configure(a, listen=True)
    file = b.root / "source"
    file.write_text("survives")
    with b.run():
        address = b.address()
        a.configure(b, endpoint=address)
        assert a.once().returncode == 0
    b.configure(a, listen=address)
    (a.root / "source").unlink()
    marker = base / "marker"
    with b.run(expected_exit=True, extra_env={
        "FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)
    }) as proc:
        b.address()
        a.once()
        wait_for(marker.exists)
        proc.wait(timeout=5)
    assert not file.exists()
    query(b, "restore", "--deleted", "--", "source")
    assert file.read_text() == "survives"


def interrupted_restore(binary, base, cleanup):
    a, b = [Peer(binary, base / side, cleanup) for side in ("a", "b")]
    b.configure(a, listen=True)
    files = [b.root / name for name in ("first", "second")]
    for path in files:
        path.write_text("original")
    revision = query(b, "history")["last_revision"]
    for path in files:
        path.write_text("replacement")
    plan = query(b, "restore", "--revision", revision)["plan"]
    marker = base / "marker"
    b.env.update(FILEROACH_TEST_CRASH_AT="history.after_restore_member",
                 FILEROACH_TEST_CRASH_MARKER=str(marker))
    assert b.cli("restore", "--apply", plan).returncode and marker.exists()
    del b.env["FILEROACH_TEST_CRASH_AT"]
    assert [path.read_text() for path in files] == ["original", "replacement"]
    query(b, "restore", "--apply", plan)
    assert all(path.read_text() == "original" for path in files)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--faults", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp, ExitStack() as cleanup:
        config_defaults(args.binary.resolve(), Path(temp) / "config", cleanup)
        history(args.binary.resolve(), Path(temp) / "history", cleanup)
        directory_and_time(args.binary.resolve(), Path(temp) / "tree", cleanup)
        if args.faults:
            interrupted_restore(args.binary.resolve(), Path(temp) / "resume", cleanup)
            for point in ["receiver.after_delete_rename", "receiver.before_receipt_rename",
                          "receiver.after_receipt_rename", "history.after_handoff",
                          "receiver.before_ack", "history.after_index", "history.after_cleanup"]:
                interrupted(args.binary.resolve(), Path(temp) / point, cleanup, point)
        print("native history passed")
