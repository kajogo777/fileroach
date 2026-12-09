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
            assert select.select([sync.stdout], [], [], 10)[0], "session did not start"
            while True:
                line = sync.stdout.readline()
                assert line, "session ended before ready"
                if json.loads(line)["type"] == "ready":
                    break

            feature = local / "capture-example"
            feature.write_bytes(b"verified capture")
            assert select.select([sync.stdout], [], [], 10)[0], "session did not publish a change"
            event = json.loads(sync.stdout.readline())
            change = event["change"]
            capture = bytes.fromhex(change["capture"]["hex"])
            assert capture == feature.read_bytes()
            assert hashlib.sha256(capture).hexdigest() == change["after"]["File"]["hash"]
            previous = change["after"]

            staged_edit = base / "edit"
            staged_edit.write_bytes(b"b" * 4097)
            staged_edit.replace(feature)
            assert select.select([sync.stdout], [], [], 10)[0], "session did not publish a modification"
            change = json.loads(sync.stdout.readline())["change"]
            assert change["before"] == previous
            assert change["capture"] == {"state": "unavailable"}
            previous = change["after"]

            feature.unlink()
            assert select.select([sync.stdout], [], [], 10)[0], "session did not publish a deletion"
            change = json.loads(sync.stdout.readline())["change"]
            assert change["before"] == previous and change["after"] is None and change["delete"]

            staged = base / "staged"
            staged.mkdir()
            for i in range(1000):
                staged.joinpath(f"{i:04}.txt").write_bytes(b"x" * 4096)
            # No reader drains stdout while the burst is transferred.
            staged.rename(local / "burst")
            subprocess.run([binary, "flush", "--config", local / "fileroach.toml"], env=env, timeout=40, check=True)
            assert len(list((peer / "burst").iterdir())) == 1000
            # The bounded subscriber should report that it missed events.
            # os.read avoids buffering a message while select waits for more bytes.
            pending = b""
            deadline = time.monotonic() + 8
            seen_gap = False
            while time.monotonic() < deadline:
                if not select.select([sync.stdout], [], [], .2)[0]:
                    continue
                data = os.read(sync.stdout.fileno(), 16384)
                if not data:
                    break
                pending += data
                while b"\n" in pending:
                    line, pending = pending.split(b"\n", 1)
                    if json.loads(line)["type"] == "gap":
                        seen_gap = True
                        break
                if seen_gap:
                    break
            assert seen_gap, "subscriber overflow was not reported"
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
