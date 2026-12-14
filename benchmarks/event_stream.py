"""Compare release binaries on loopback with a draining or stalled JSON subscriber.

python3 benchmarks/event_stream.py /path/to/baseline target/release/fileroach
"""
import argparse
from contextlib import ExitStack
import json
import os
import select
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import threading
import time


def first_event(proc):
    if not select.select([proc.stdout], [], [], 15)[0]:
        raise TimeoutError("peer did not start")
    return json.loads(proc.stdout.readline())


def peer(binary, directory, progress=False):
    (directory / "root").mkdir(parents=True)
    state = directory / "state"
    state.mkdir(mode=0o700)
    key = state / "sandbox.key"
    key.write_bytes(os.urandom(32))
    key.chmod(0o600)
    env = os.environ | {"FILEROACH_SANDBOX_PEER": "1", "FILEROACH_STATE_DIR": str(state)}
    public = sp.check_output([binary, "identity"], env=env, text=True).strip()

    def run(other, stack, endpoint=None):
        config = directory / "peer.toml"
        listen = '' if endpoint else 'listen="127.0.0.1:0"\n'
        dial = f'endpoint="fileroach://{endpoint}"\n' if endpoint else ''
        config.write_text(f'{listen}[peers.other]\npublic_key="{other}"\n{dial}'
                          '[roots.project]\nlocal="root"\npeer="other"\nhistory=false\n')
        command = [binary, "--config", config]
        options = ["--progress"] if progress else []
        proc = stack.enter_context(sp.Popen([*command, "sync", "--json", *options], env=env,
                                           stdout=sp.PIPE, stderr=sp.DEVNULL))
        stack.callback(proc.kill)

        def flush():
            sp.run([*command, "flush", "--timeout", "30"], env=env, timeout=35,
                   stdout=sp.DEVNULL, check=True)

        return proc, flush

    return public, run


def measure(binary, count, stalled, progress=False):
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        base = Path(tmp)
        a, b = base / "a", base / "b"
        ka, sender = peer(binary, a, progress)
        kb, receiver = peer(binary, b)
        batch = a / "batch"
        batch.mkdir()
        for i in range(count):
            (batch / f"{i:08d}").write_bytes(i.to_bytes(8, "big") * 32)
        remote, _ = receiver(ka, stack)
        address = first_event(remote)["address"]
        def discard():
            while remote.stdout.read1(65536):
                pass

        threading.Thread(target=discard, daemon=True).start()
        proc, flush = sender(kb, stack, address)
        assert first_event(proc)["type"] == "root_ready"
        seen = set()
        dropped = 0
        recovered = threading.Event()

        def consume():
            nonlocal dropped
            for line in proc.stdout:
                event = json.loads(line)
                if event["type"] == "gap":
                    dropped += event["dropped"]
                elif event["type"] == "change":
                    path = event["change"]["path"]
                    if path == "sentinel":
                        recovered.set()
                        return
                    seen.add(path)

        reader = threading.Thread(target=consume, daemon=True)
        if not stalled:
            reader.start()
        start = time.perf_counter()
        batch.rename(a / "root/batch")
        flush()
        elapsed = time.perf_counter() - start
        if stalled:
            reader.start()
        for i in range(count):
            assert (b / "root/batch" / f"{i:08d}").read_bytes() == i.to_bytes(8, "big") * 32
        # The directory itself is a change in addition to its files.
        deadline = time.monotonic() + 10
        while len(seen) + dropped < count + 1 and time.monotonic() < deadline:
            time.sleep(.005)
        (a / "root/sentinel").write_bytes(b"ok")
        flush()
        assert recovered.wait(5), "stream did not recover"
        assert len(seen) + dropped == count + 1, (len(seen), dropped, count)
        if stalled and count >= 4096:
            assert dropped > 0, "expected a gap after queue saturation"
        proc.terminate()
        _, status, usage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        rss = usage.ru_maxrss / (1024 ** 2 if sys.platform == "darwin" else 1024)
        return dict(binary=str(binary), stalled=stalled, progress=progress, files=count, seconds=elapsed,
                    peak_mib=rss, cpu_seconds=usage.ru_utime + usage.ru_stime,
                    changes=len(seen), dropped=dropped)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs="+")
    parser.add_argument("--files", type=int, default=2000)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--progress", action="store_true", help="enable sender progress on stderr")
    args = parser.parse_args()
    for run in range(args.runs):
        for stalled in (False, True):
            for binary in args.binaries[::(-1 if run % 2 else 1)]:
                print(json.dumps(measure(binary.resolve(), args.files, stalled, args.progress)), flush=True)
