"""Inject byte-stream failures against the actual Fileroach binaries."""

import json
import os
from pathlib import Path
import random
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time

from fixtures import sync_command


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

    def forward_frames():
        with child.stdin as output:
            if not mode.startswith("before-install"):
                while chunk := os.read(sys.stdin.fileno(), 65536):
                    output.write(chunk)
                    output.flush()
                return
            while frame := read_frame(sys.stdin.buffer):
                output.write(b"".join(frame))
                output.flush()
                message = json.loads(frame[1])
                if "StageReplacement" in message:
                    replacement = message["StageReplacement"]
                    assert replacement["content"] == "whole"
                    size = replacement["upload"]["file"]["size"]
                    partial = sys.stdin.buffer.read(size // 2)
                    assert len(partial) == size // 2
                    output.write(partial)
                    output.flush()
                    print("interrupted halfway through whole-file payload", file=sys.stderr)
                    return

    def forward():
        try:
            forward_frames()
        except BrokenPipeError:
            pass

    threading.Thread(target=forward, daemon=True).start()
    while frame := read_frame(child.stdout):
        message = json.loads(frame[1])
        if (mode == "after-stage" and message == "Staged"
                or mode.startswith("after-install") and isinstance(message, dict) and "Done" in message):
            child.kill()
            child.wait(timeout=5)
            print(f"interrupted at {mode} after observing the peer reply", file=sys.stderr)
            return 1
        sys.stdout.buffer.write(b"".join(frame))
        sys.stdout.buffer.flush()
    return child.wait(timeout=5)


def run(binary):
    modes = ("before-install", "before-install-peer-edit", "before-install-sampled-basis", "after-stage",
             "after-install-both-match", "after-install-local-edit", "after-install-reverted")
    small_replacement = random.Random(192).randbytes(1024 * 1024)
    with tempfile.TemporaryDirectory(prefix="fileroach-fault.") as temporary:
        for mode in modes:
            if mode == "before-install-sampled-basis":
                before = random.Random(193).randbytes(8 * 1024 * 1024)
                after = random.Random(194).randbytes(len(before))
            else:
                before, after = b"before", small_replacement
            temp = Path(temporary) / mode
            local, peer = temp / "local", temp / "peer"
            local.mkdir(parents=True)
            peer.mkdir()
            env = os.environ | {"FILEROACH_STATE_DIR": str(temp / "state")}
            source, target = local / "plain", peer / "plain"
            source.write_bytes(before)
            usual = sync_command(binary, local, f"local:{peer}", "--once")
            subprocess.run(usual, env=env, check=True, timeout=10)
            source.write_bytes(after)
            command = sync_command(binary, local, [sys.executable, Path(__file__).resolve(), "--adapter", mode,
                                                   binary, "agent", "--stdio", peer], "--once")
            interrupted = subprocess.run(command, env=env, timeout=10, stderr=subprocess.PIPE)
            assert interrupted.returncode == 1, (mode, interrupted.stderr)
            if mode.startswith("before-install"):
                assert b"interrupted halfway through whole-file payload" in interrupted.stderr, interrupted.stderr
            else:
                assert f"interrupted at {mode} after observing the peer reply".encode() in interrupted.stderr
            if mode.startswith("after-install"):
                assert target.read_bytes() == after
            else:
                assert target.read_bytes() == before
            if mode == "before-install-peer-edit":
                target.write_bytes(b"independent peer edit")
            elif mode == "after-install-local-edit":
                source.write_bytes(b"later local edit")
            elif mode == "after-install-reverted":
                target.write_bytes(before)
            saved = (source.read_bytes(), target.read_bytes())
            result = subprocess.run(usual, env=env, timeout=10)
            if mode in ("before-install", "before-install-sampled-basis", "after-stage", "after-install-both-match"):
                assert result.returncode == 0 and source.read_bytes() == target.read_bytes() == after, mode
                print(mode, "converged automatically")
            else:
                assert result.returncode == 2 and (source.read_bytes(), target.read_bytes()) == saved, mode
                print(mode, "preserved both files and reported a conflict")


def interrupted_download(binary):
    payload = random.Random(195).randbytes(12 * 1024 * 1024)
    shape = Path(__file__).resolve().parents[1] / "benchmarks/shape.py"
    for independent_edit in (False, True):
        with tempfile.TemporaryDirectory(prefix="fileroach-fault-download.") as temporary:
            root = Path(temporary)
            local, peer = root / "local", root / "peer"
            local.mkdir()
            peer.mkdir()
            env = os.environ | {"FILEROACH_STATE_DIR": str(root / "state")}
            (local / "anchor").write_bytes(b"establish the replica")
            sync_once = sync_command(binary, local, f"local:{peer}", "--once")
            subprocess.run(sync_once, env=env, check=True, timeout=10, capture_output=True)
            (peer / "artifact").write_bytes(payload)
            incoming = local / "artifact"
            command = sync_command(binary, local, [sys.executable, shape, "--rtt-ms", "60",
                                                   "--mbps", "40", "--", binary, "agent", "--stdio", peer])
            with subprocess.Popen(command, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  start_new_session=True) as client:
                try:
                    deadline = time.monotonic() + 10
                    while True:
                        partial = list((local / ".fileroach").glob("stage-*"))
                        if partial and partial[0].stat().st_size >= 2 * 1024 * 1024:
                            break
                        assert client.poll() is None and time.monotonic() < deadline
                        time.sleep(.01)
                    assert not incoming.exists()
                finally:
                    try:
                        os.killpg(client.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
            assert not incoming.exists()
            if independent_edit:
                incoming.write_bytes(b"independent local edit")
            deadline = time.monotonic() + 5
            while True:
                result = subprocess.run(sync_once, env=env, capture_output=True, timeout=10)
                if b"lock acquisition failed because the operation would block" not in result.stderr:
                    break
                assert time.monotonic() < deadline, result.stderr
                time.sleep(.01)
            assert result.returncode == (2 if independent_edit else 0), result.stderr
            assert incoming.read_bytes() == (b"independent local edit" if independent_edit else payload)
            assert (peer / "artifact").read_bytes() == payload
            assert not list((local / ".fileroach").glob("stage-*"))
            print("interrupted download", "preserved both versions" if independent_edit else "converged automatically")


if __name__ == "__main__":
    if sys.argv[1] == "--adapter":
        raise SystemExit(adapter(sys.argv[2], sys.argv[3:]))
    binary = str(Path(sys.argv[1]).resolve(strict=True))
    run(binary)
    interrupted_download(binary)
