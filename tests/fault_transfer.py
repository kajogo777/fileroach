"""Inject byte-stream failures against the actual Fileroach binaries."""

import json
import os
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading


def read_frame(stream):
    header = stream.read(4)
    if len(header) != 4:
        return None
    size = struct.unpack(">I", header)[0]
    payload = stream.read(size)
    if len(payload) != size:
        return None
    return header, payload


def adapter(mode, argv):
    child = subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def forward():
        with child.stdin as output:
            if mode == "after-install":
                while chunk := os.read(sys.stdin.fileno(), 65536):
                    output.write(chunk)
                    output.flush()
                return
            while frame := read_frame(sys.stdin.buffer):
                output.write(b"".join(frame))
                output.flush()
                message = json.loads(frame[1])
                if "Put" in message:
                    size = message["Put"][0]["file"]["size"]
                    output.write(sys.stdin.buffer.read(size // 2))
                    output.flush()
                    return

    threading.Thread(target=forward, daemon=True).start()
    while frame := read_frame(child.stdout):
        if mode == "after-install" and isinstance(msg := json.loads(frame[1]), dict) and "Done" in msg:
            child.kill()
            child.wait(timeout=5)
            return 1
        sys.stdout.buffer.write(b"".join(frame))
        sys.stdout.buffer.flush()
    return child.wait(timeout=5)


def run(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-fault.") as temporary:
        for mode in ("before-install", "after-install"):
            temp = Path(temporary) / mode
            local, peer = temp / "local", temp / "peer"
            local.mkdir(parents=True)
            peer.mkdir()
            env = os.environ | {"FILEROACH_STATE_DIR": str(temp / "state")}
            source, target = local / "plain", peer / "plain"
            source.write_text("before")
            usual = [binary, "sync", local, f"local:{peer}", "--once"]
            subprocess.run(usual, env=env, check=True, timeout=10)
            source.write_text("after" * 1024)
            command = [binary, "sync", local, "--once", "--exec", "--", sys.executable,
                       Path(__file__).resolve(), "--adapter", mode, binary, "agent",
                       "--stdio", "--root", peer]
            interrupted = subprocess.run(command, env=env, timeout=10)
            assert interrupted.returncode == 1, mode
            if mode == "before-install":
                assert target.read_text() == "before"
            else:
                assert target.read_text() == "after" * 1024
                source.write_text("later divergent update")
            saved = (source.read_bytes(), target.read_bytes())
            assert subprocess.run(usual, env=env, timeout=10).returncode == 2
            assert (source.read_bytes(), target.read_bytes()) == saved
            print(mode, "preserved complete files and reported the uncertain operation")


if __name__ == "__main__":
    if sys.argv[1] == "--adapter":
        raise SystemExit(adapter(sys.argv[2], sys.argv[3:]))
    run(str(Path(sys.argv[1]).resolve(strict=True)))
