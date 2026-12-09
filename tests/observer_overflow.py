"""Exercise recovery after filling the Linux inotify queue of a stopped client."""

import argparse
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time

from fixtures import sync_command


def wait_for(predicate, process, log):
    deadline = time.monotonic() + 12
    while not predicate():
        if process.poll() is not None or time.monotonic() > deadline:
            raise RuntimeError(log.read_text())
        time.sleep(.025)


def main(binary, exhaustion):
    queue_limit = int(Path("/proc/sys/fs/inotify/max_queued_events").read_text())
    with tempfile.TemporaryDirectory(prefix="fileroach-overflow.") as temp:
        base = Path(temp)
        local, peer = base / "local", base / "peer"
        local.mkdir()
        peer.mkdir()
        log = base / "out"
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        if exhaustion:
            source = base / "exhausted.c"
            source.write_text("""
                #include <errno.h>
                #include <stdint.h>
                int inotify_add_watch(int fd, const char *path, uint32_t mask) {
                    errno = ENOSPC;
                    return -1;
                }
            """)
            library = base / "exhausted.so"
            subprocess.run(["cc", "-shared", "-fPIC", "-o", library, source], check=True)
            env["LD_PRELOAD"] = str(library)
        with log.open("wb") as output:
            process = subprocess.Popen(sync_command(binary, local, f"local:{peer}", "--json"),
                                       env=env, stdout=output, stderr=output)
        try:
            wait_for(lambda: '"type":"ready"' in log.read_text(), process, log)
            if exhaustion:
                assert "native watcher degraded" in log.read_text()
                (local / "fallback").write_bytes(b"verified after watcher exhaustion")
                wait_for(lambda: (peer / "fallback").exists(), process, log)
                assert (peer / "fallback").read_bytes() == b"verified after watcher exhaustion"
                print("Converged using the filesystem verification fallback after inotify ENOSPC.")
                return
            process.send_signal(signal.SIGSTOP)
            # SIGSTOP freezes all client threads. Distinct path names prevent
            # identical consecutive events from being coalesced by inotify.
            for index in range(queue_limit // 2 + 1024):
                path = local / f"churn-{index:07}"
                path.write_text("temporary")
                path.unlink()
            (local / "survived").write_bytes(b"after overflow")
            process.send_signal(signal.SIGCONT)
            wait_for(lambda: (peer / "survived").exists(), process, log)
            assert (peer / "survived").read_bytes() == b"after overflow"
            assert not list(peer.glob("churn-*"))
            print(f"Converged after exceeding the {queue_limit}-event inotify queue.")
        finally:
            if process.poll() is None:
                process.send_signal(signal.SIGCONT)
                process.terminate()
                try:
                    process.wait(timeout=12)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--exhaustion", action="store_true", help="inject ENOSPC using cc and a glibc build")
    args = parser.parse_args()
    main(str(args.binary.resolve(strict=True)), args.exhaustion)
