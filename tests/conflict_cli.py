"""Exercise the human and structured conflict workflow against real replicas."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import pty
import select
import signal
import subprocess
import tempfile
import time


class Pair:
    def __init__(self, binary, base):
        self.binary = binary
        self.base = base
        self.local, self.peer = base / "local", base / "peer"
        self.local.mkdir(parents=True)
        self.peer.mkdir()
        self.env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        self.sync = ["sync", self.local, f"local:{self.peer}"]

    def run(self, *args, status=0, **kwargs):
        result = subprocess.run([self.binary, *args], capture_output=True, env=self.env, timeout=12, **kwargs)
        assert result.returncode == status, (args, result.returncode, result.stdout, result.stderr)
        return result.stdout

    def conflict(self, path):
        return json.loads(self.run("conflict", "list", "--workspace", self.local, "--json", "--path", path))["items"][0]

    @contextmanager
    def live(self, extra_env=None, *, human=False):
        events = self.base / "live.log"
        with events.open("wb") as log, subprocess.Popen(
            [self.binary, *self.sync, *([] if human else ["--json"])], env=self.env | (extra_env or {}),
            stdout=log, stderr=log,
        ) as process:
            try:
                deadline = time.monotonic() + 10
                while True:
                    status = json.loads(self.run("status", self.local, "--json"))
                    if status["connected"]:
                        break
                    assert process.poll() is None and time.monotonic() < deadline, events.read_text()
                    time.sleep(.025)
                yield process
            finally:
                if process.poll() is None:
                    process.terminate()
                try:
                    process.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


def workflow(binary, base):
    pair = Pair(binary, base)
    local, peer = pair.local, pair.peer
    script = "note:merge.py"
    selector = f":{script}"
    for path in (script, "delete", "type"):
        (local / path).write_bytes(b"shared\n")
    pair.run(*pair.sync, "--once")
    (local / script).write_bytes(b"local change\n")
    (local / script).chmod(0o700)
    (peer / script).write_bytes(b"peer change\n")
    (local / "delete").unlink()
    (peer / "delete").write_bytes(b"peer updated the file\n")
    (local / "type").write_bytes(b"edited file")
    (peer / "type").unlink()
    (peer / "type").mkdir()
    (local / "artifact").write_bytes(b"local" * 70000)
    (peer / "artifact").write_bytes(b"peer" * 70000)
    for side, content in ((local, b"local"), (peer, b"peer")):
        (side / "extra").mkdir()
        for index in range(130):
            (side / "extra" / f"{index:03}").write_bytes(content)

    preview = pair.run("diff", local, f"local:{peer}", "--json", status=2)
    assert any(row["change"]["path"] == script and row["change"]["action"] == "conflict"
               for row in map(json.loads, preview.splitlines()))

    with pair.live() as process:
        report = json.loads(pair.run("conflict", "list", "--workspace", local, "--json"))
        assert report["type"] == "conflicts" and len(report["items"]) == 128
        assert report["next"]["root"] == ""
        more = json.loads(pair.run("conflict", "list", "--workspace", local, "--json", "--after", report["next"]["path"]))
        assert more["next"] is None and len(more["items"]) == 6
        items = report["items"] + more["items"]
        assert [item["path"] for item in items] == sorted({item["path"] for item in items})
        assert b"both versions changed" in pair.run("conflict", "list", "--workspace", local, "--path", selector)

        conflict = pair.conflict(selector)
        token = conflict["token"]
        assert conflict["revision"] == token
        assert conflict["remote"] == conflict["peer"]
        assert conflict["can_keep_remote"] == conflict["can_keep_peer"]
        assert conflict["reason"] == "divergent_edits" and conflict["can_merge"]
        assert conflict["common"]["File"]["hash"] == hashlib.sha256(b"shared\n").hexdigest()
        assert pair.run("conflict", "show", selector, "--side", "local", "--workspace", local, "--match", token) == b"local change\n"
        shown = json.loads(pair.run("conflict", "show", selector, "--side", "peer", "--workspace", local, "--match", token, "--json"))
        assert shown["token"] == shown["revision"] == token and bytes.fromhex(shown["hex"]) == b"peer change\n"
        canonical = json.loads(pair.run("conflict", "show", selector, "--side", "remote", "--workspace", local, "--match", token, "--json"))
        assert shown["side"] == "peer" and canonical == (shown | {"side": "remote"})
        assert pair.conflict("delete")["reason"] == "delete_versus_edit"
        assert not pair.conflict("type")["can_merge"]
        assert not pair.conflict("type")["can_keep_peer"]

        os.kill(process.pid, signal.SIGSTOP)
        try:
            previous_stat = (peer / script).stat()
            (peer / script).write_bytes(b"peer newer!\n")
            os.utime(peer / script, ns=(previous_stat.st_atime_ns, previous_stat.st_mtime_ns))
        finally:
            os.kill(process.pid, signal.SIGCONT)
        stale = json.loads(pair.run("conflict", "resolve", selector, "--from-file", "-", "--match", token,
                                    "--workspace", local, "--json", input=b"outdated merge\n", status=3))
        assert stale["type"] == "stale_conflict"
        assert (local / script).read_bytes() == b"local change\n"
        assert (peer / script).read_bytes() == b"peer newer!\n"
        current = pair.conflict(selector)["token"]
        assert current != token
        pair.run("conflict", "show", selector, "--side", "peer", "--workspace", local, "--match", token, status=3)
        merged = b"reviewed merge\n"
        pair.run("conflict", "resolve", selector, "--from-file", "-", "--workspace", local, input=merged, status=2)
        resolution = pair.run("conflict", "resolve", selector, "--from-file", "-", "--match", current,
                              "--workspace", local, "--json", input=merged)
        assert json.loads(resolution) == {"type": "resolved"}
        assert (local / script).read_bytes() == (peer / script).read_bytes() == merged
        assert all(os.access(root / script, os.X_OK) for root in (local, peer))
        assert not json.loads(pair.run("conflict", "list", "--workspace", local, "--json", "--path", selector))["items"]
        assert json.loads(pair.run("status", local, "--json"))["conflicts"] == 133

        pair.run("conflict", "resolve", "delete", "--keep", "local", "--workspace", local,
                 "--match", pair.conflict("delete")["token"])
        assert not (peer / "delete").exists()
        artifact = pair.conflict("artifact")
        too_large = pair.run("conflict", "show", "artifact", "--side", "peer", "--workspace", local, "--json", status=1)
        assert "128 KiB" in json.loads(too_large)["message"]
        pair.run("conflict", "resolve", "artifact", "--keep", "remote", "--workspace", local, "--match", artifact["token"])
        assert (local / "artifact").read_bytes() == (peer / "artifact").read_bytes()
        (local / "unrelated").write_bytes(b"other edits continue")
        pair.run("flush", local, "--timeout", "10", status=2)
        assert (peer / "unrelated").read_bytes() == b"other edits continue"

    print("Conflict list, previews, stale rejection, merge, deletion and independent sync passed.")


def receive_only(binary, base):
    pair = Pair(binary, base)
    source, target = pair.local / "file", pair.peer / "file"
    target.write_bytes(b"shared")
    (pair.local / "fileroach.toml").write_text('direction = "receive"\n')
    pair.run(*pair.sync, "--once")
    source.write_bytes(b"unexpected local change")
    with pair.live():
        item = pair.conflict("file")
        assert item["reason"] == "direction_blocked"
        assert item["can_keep_peer"] and not item["can_keep_local"] and not item["can_merge"]
        args = ["--workspace", pair.local, "--match", item["token"], "--json"]
        error = json.loads(pair.run("conflict", "resolve", "file", "--keep", "local", *args, status=1))
        assert "only permits changes from the remote" in error["message"]
        pair.run("conflict", "resolve", "file", "--keep", "peer", *args)
        assert source.read_bytes() == target.read_bytes() == b"shared"
    print("Receive-only conflicts expose and enforce the permitted choice.")


def saved_review(binary, base):
    pair = Pair(binary, base)
    file = "app.ts"
    source, target = pair.local / file, pair.peer / file
    source.write_bytes(b"local version\n")
    target.write_bytes(b"peer version\n")
    directory = base / "review"
    with pair.live():
        review = ["conflict", "review", file, "--workspace", pair.local, "--output"]
        json_result = json.loads(pair.run(*review, directory, "--json"))
        assert Path(json_result["local"]).read_bytes() == b"local version\n"
        assert Path(json_result["remote"]) == directory.resolve() / "remote"
        assert json_result["remote"] == json_result["peer"]
        assert (directory / "remote").read_bytes() == b"peer version\n"
        assert directory.stat().st_mode & 0o077 == 0
        assert (directory / "local").stat().st_mode & 0o077 == 0
        pair.run(*review, directory, status=1)
        pair.run(*review, pair.local / "review", status=1)
        assert not (pair.local / "review").exists()
        pair.run("conflict", "resolve", "--review", directory, "--keep", "local", "--workspace", pair.peer, status=1)
        target.write_bytes(b"newer peer edit\n")
        save_merge = ["conflict", "resolve", "--workspace", pair.local, "--from-file", "-", "--json", "--review"]
        rejected = json.loads(pair.run(*save_merge, directory, input=b"stale merge\n", status=3))
        assert rejected["type"] == "stale_conflict"
        assert source.read_bytes() == b"local version\n" and target.read_bytes() == b"newer peer edit\n"
        current = base / "new-review"
        pair.run(*review, current)
        # Records saved before the naming change only contain the peer fields.
        record_path = current / "review.json"
        record = json.loads(record_path.read_text())
        del record["conflict"]["remote"], record["conflict"]["can_keep_remote"]
        record_path.write_text(json.dumps(record))
        pair.run(*save_merge, current, input=b"reviewed merge\n")
        assert source.read_bytes() == target.read_bytes() == b"reviewed merge\n"
    print("Review folders carry the reviewed versions through resolution and reject stale decisions.")


def at_prompt(pair, answer, status=0, update=None):
    master, slave = pty.openpty()
    try:
        with subprocess.Popen([pair.binary, "conflict", "resolve", "app.ts", "--workspace", pair.local],
                              stdin=slave, stdout=slave, stderr=slave, env=pair.env) as resolve:
            try:
                output = bytearray()
                deadline = time.monotonic() + 8
                while b"Keep: " not in output:
                    assert resolve.poll() is None and time.monotonic() < deadline, output
                    if select.select([master], [], [], .1)[0]:
                        output.extend(os.read(master, 8192))
                assert b"Local" in output and b"Remote" in output, output
                if update:
                    update()
                os.write(master, answer + b"\n")
                assert resolve.wait(timeout=8) == status, output
            finally:
                if resolve.poll() is None:
                    resolve.kill()
                    resolve.wait()
    finally:
        os.close(slave)
        os.close(master)


def interactive_review(binary, base):
    pair = Pair(binary, base)
    source, target = pair.local / "app.ts", pair.peer / "app.ts"
    source.write_bytes(b"local version\n")
    target.write_bytes(b"peer version\n")
    with pair.live():
        at_prompt(pair, b"", status=1)
        assert source.read_bytes() == b"local version\n" and target.read_bytes() == b"peer version\n"
        at_prompt(pair, b"local", status=3, update=lambda: target.write_bytes(b"newer peer edit\n"))
        assert source.read_bytes() == b"local version\n" and target.read_bytes() == b"newer peer edit\n"
        at_prompt(pair, b"remote")
        assert source.read_bytes() == target.read_bytes() == b"newer peer edit\n"
    print("Interactive resolution protects the displayed versions and supports safe cancellation.")


def discovery_and_legacy(binary, base):
    pair = Pair(binary, base)
    assert b"List, inspect, and resolve sync conflicts" in pair.run("--help")
    help_text = pair.run("conflict", "--help")
    assert all(name in help_text for name in (b"list", b"show", b"review", b"resolve"))
    resolve_help = pair.run("conflict", "resolve", "--help")
    assert b"possible values: local, remote" in resolve_help
    assert b"--from-file" in resolve_help and b"--match <TOKEN>" in resolve_help
    assert b"Pass a path to review both versions" in resolve_help
    assert b"--if-conflict-revision" not in resolve_help

    source, target = pair.local / "file", pair.peer / "file"
    source.write_bytes(b"shared")
    pair.run(*pair.sync, "--once")
    with pair.live(human=True) as process:
        os.kill(process.pid, signal.SIGSTOP)
        try:
            source.write_bytes(b"local change")
            target.write_bytes(b"peer change")
        finally:
            os.kill(process.pid, signal.SIGCONT)
        deadline = time.monotonic() + 8
        log = base / "live.log"
        while "Run fileroach conflict list to review conflicts." not in log.read_text():
            assert process.poll() is None and time.monotonic() < deadline, log.read_text()
            time.sleep(.025)
        item, = json.loads(pair.run("conflicts", pair.local, "--path", "file", "--json"))["items"]
        revision = item["revision"]
        assert item["token"] == revision
        assert pair.run("conflict", "show", "file", "--side", "peer", "--if-conflict-revision", revision, "--workspace", pair.local) == b"peer change"
        assert pair.run("show", "file", "--side", "peer", "--expect", revision, "--workspace", pair.local) == b"peer change"
        pair.run("resolve", "file", "--merged", "-", "--expect", revision, "--workspace", pair.local,
                 input=b"legacy merge")
        assert source.read_bytes() == target.read_bytes() == b"legacy merge"
    print("Help and live notices point to the new commands. Legacy commands and flags still work.")


def crash_resume(binary, base, point, peer_changes):
    pair = Pair(binary, base)
    source, target = pair.local / "file", pair.peer / "file"
    source.write_bytes(b"shared")
    pair.run(*pair.sync, "--once")
    source.write_bytes(b"local")
    target.write_bytes(b"peer")
    marker = base / "crash"
    env = {"FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)}
    with pair.live(env) as process:
        review = base / "review"
        pair.run("conflict", "review", "file", "--output", review, "--workspace", pair.local)
        merged = b"approved merge"
        pair.run("conflict", "resolve", "--review", review, "--from-file", "-", "--workspace", pair.local,
                 input=merged, status=1)
        assert process.wait(timeout=8) == -signal.SIGKILL and marker.read_text() == point
    assert source.read_bytes() == merged
    assert target.read_bytes() == (merged if point == "resolution.after_peer_confirmation" else b"peer")
    if peer_changes:
        target.write_bytes(b"new peer edit")
    end = time.monotonic() + 8
    while True:
        result = subprocess.run([binary, *pair.sync, "--once"], capture_output=True, env=pair.env, timeout=12)
        if b"lock acquisition failed because the operation would block" not in result.stderr:
            break
        assert time.monotonic() < end, result.stderr
        time.sleep(.025)
    assert result.returncode == (2 if peer_changes else 0), result.stderr
    assert source.read_bytes() == merged
    assert target.read_bytes() == (b"new peer edit" if peer_changes else merged)
    print(point, "preserved the new peer edit" if peer_changes else "converged on restart")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--fault-injection", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="fileroach-conflicts.") as temporary:
        base = Path(temporary)
        workflow(binary, base / "workflow")
        receive_only(binary, base / "receive-only")
        saved_review(binary, base / "saved-review")
        interactive_review(binary, base / "interactive-review")
        discovery_and_legacy(binary, base / "discovery-and-legacy")
        if args.fault_injection:
            crash_resume(binary, base / "interrupted", "resolution.after_merge_install", False)
            crash_resume(binary, base / "diverged", "resolution.after_merge_install", True)
            crash_resume(binary, base / "confirmed", "resolution.after_peer_confirmation", False)
