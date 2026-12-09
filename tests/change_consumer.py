"""Verify content captures, a slow subscriber, and a synchronization barrier."""

import hashlib
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time

from fixtures import sync_command


def event_reader(stream):
    pending = b""

    def wait_for(predicate, description, *, timeout=10):
        nonlocal pending
        deadline = time.monotonic() + timeout
        while True:
            while b"\n" in pending:
                line, pending = pending.split(b"\n", 1)
                event = json.loads(line)
                if predicate(event):
                    return event
            remaining = deadline - time.monotonic()
            assert remaining > 0 and select.select([stream], [], [], remaining)[0], description
            data = os.read(stream.fileno(), 16384)
            assert data, f"session ended while waiting: {description}"
            pending += data

    return wait_for


def main(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-consumer.") as temporary:
        base = Path(temporary)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        sync = subprocess.Popen(sync_command(binary, local, f"local:{peer}", "--json", "--capture"),
                                env=env, stdout=subprocess.PIPE)
        try:
            wait_for = event_reader(sync.stdout)
            wait_for(lambda event: event["type"] == "ready", "session did not start")

            feature = local / "capture-example"

            def change_to(snapshot, description):
                def matches(event):
                    if event["type"] != "change" or event["change"]["path"] != feature.name:
                        return False
                    after = event["change"]["after"]
                    if snapshot is None:
                        return after is None
                    return after is not None and after.get("File", {}).get("hash") == snapshot

                return wait_for(matches, description)["change"]

            captured = b"verified capture"
            feature.write_bytes(captured)
            change = change_to(hashlib.sha256(captured).hexdigest(), "session did not publish the capture")
            capture = bytes.fromhex(change["capture"]["hex"])
            assert capture == feature.read_bytes()
            assert hashlib.sha256(capture).hexdigest() == change["after"]["File"]["hash"]
            previous = change["after"]

            staged_edit = base / "edit"
            replacement = b"b" * 4097
            staged_edit.write_bytes(replacement)
            staged_edit.replace(feature)
            change = change_to(hashlib.sha256(replacement).hexdigest(), "session did not publish the modification")
            assert change["before"] == previous
            assert change["capture"] == {"state": "unavailable"}
            previous = change["after"]

            feature.unlink()
            change = change_to(None, "session did not publish the deletion")
            assert change["before"] == previous and change["after"] is None and change["delete"]

            staged = base / "staged"
            staged.mkdir()
            for i in range(1000):
                staged.joinpath(f"{i:04}.txt").write_bytes(b"x" * 4096)
            # No reader drains stdout while the burst is transferred.
            staged.rename(local / "burst")
            subprocess.run([binary, "flush", "--config", local / "fileroach.toml"], env=env, timeout=40, check=True)
            assert len(list((peer / "burst").iterdir())) == 1000
            wait_for(lambda event: event["type"] == "gap", "subscriber overflow was not reported", timeout=8)
            subprocess.run([binary, "flush", "--config", local / "fileroach.toml"], env=env, timeout=15, check=True)
            print("Verified changes, content captures, bounded slow subscriber, and a new durable boundary")
        finally:
            sync.terminate()
            try:
                sync.wait(timeout=15)
            except subprocess.TimeoutExpired:
                sync.kill()
                sync.wait()


if __name__ == "__main__":
    main(str(Path(sys.argv[1]).resolve(strict=True)))
