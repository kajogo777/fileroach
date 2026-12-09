"""Exercise the human and structured conflict workflow against real replicas."""

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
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
        assert conflict["reason"] == "divergent_edits" and conflict["can_merge"]
        assert conflict["common"]["File"]["hash"] == hashlib.sha256(b"shared\n").hexdigest()
        assert pair.run("conflict", "show", selector, "--side", "local", "--workspace", local, "--match", token) == b"local change\n"
        shown = json.loads(pair.run("conflict", "show", selector, "--side", "peer", "--workspace", local, "--match", token, "--json"))
        assert shown["token"] == shown["revision"] == token and bytes.fromhex(shown["hex"]) == b"peer change\n"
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
        pair.run("conflict", "resolve", "artifact", "--keep", "peer", "--workspace", local, "--match", artifact["token"])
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
        assert "only permits changes from the peer" in error["message"]
        pair.run("conflict", "resolve", "file", "--keep", "peer", *args)
        assert source.read_bytes() == target.read_bytes() == b"shared"
    print("Receive-only conflicts expose and enforce the permitted choice.")


def discovery_and_legacy(binary, base):
    pair = Pair(binary, base)
    assert b"List, inspect, and resolve sync conflicts" in pair.run("--help")
    help_text = pair.run("conflict", "--help")
    assert all(name in help_text for name in (b"list", b"show", b"resolve"))
    resolve_help = pair.run("conflict", "resolve", "--help")
    assert b"--from-file" in resolve_help and b"--match <TOKEN>" in resolve_help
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
        revision = pair.conflict("file")["token"]
        merged = b"approved merge"
        pair.run("conflict", "resolve", "file", "--from-file", "-", "--match", revision, "--workspace", pair.local,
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
        discovery_and_legacy(binary, base / "discovery-and-legacy")
        if args.fault_injection:
            crash_resume(binary, base / "interrupted", "resolution.after_merge_install", False)
            crash_resume(binary, base / "diverged", "resolution.after_merge_install", True)
            crash_resume(binary, base / "confirmed", "resolution.after_peer_confirmation", False)
