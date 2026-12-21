"""Measure write through verified flush over authenticated loopback TCP."""
import json
from pathlib import Path
import statistics
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from native_inbox import Sandbox, content


def measure(binary, base):
    sender = Sandbox(binary, base / "sender")
    receiver = Sandbox(binary, base / "receiver")
    sender.configure(receiver, listen=True, ignore=[".env"])
    for i in range(300):
        (sender.root / str(i)).write_bytes(bytes(4096))
    samples = []
    with sender.run():
        receiver.configure(sender, endpoint=sender.address())
        with receiver.run():
            receiver.ready()
            receiver.flush()
            assert content(receiver.root / "299", bytes(4096))
            for i in range(1, 111):
                data = bytes([i]) * 4096
                start = time.monotonic()
                (sender.root / str(i)).write_bytes(data)
                sender.flush()
                assert content(receiver.root / str(i), data)
                if i > 10:
                    samples.append((time.monotonic() - start) * 1000)
    return {"binary": binary, "p50_ms": statistics.median(samples),
            "p95_ms": sorted(samples)[94], "samples_ms": samples}


if __name__ == "__main__":
    if not __debug__ or len(sys.argv) < 2:
        sys.exit("Run python3 benchmarks/live_flush.py BINARY [BINARY ...] with assertions enabled")
    for executable in sys.argv[1:]:
        with tempfile.TemporaryDirectory() as directory:
            print(json.dumps(measure(executable, Path(directory))), flush=True)
