"""Stress four inbox roots with multipart files using a fault-injection binary."""
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from native_inbox import Sandbox, wait_for


def exercise(binary, base):
    bucket = base / "bucket"
    bucket.mkdir()
    sender, receiver = (Sandbox(binary, base / name, bucket) for name in ("agent", "laptop"))
    roots = range(4)
    size = 31 * 1024 * 1024
    large_size = 129 * 1024 * 1024
    for peer in (sender, receiver):
        for i in roots:
            (peer.directory / str(i)).mkdir()

    def configure(peer, other, address=None):
        peer.configure(other, listen=address is None, endpoint=address)
        header = peer.config.read_text().split("[roots.")[0]
        if address:
            header = 'inbox="test"\n' + header + '[stores.test]\nurl="s3://test-bucket"\n'
        peer.config.write_text(header + "".join(
            f'[roots.r{i}]\nlocal="./{i}"\npeer="remote"\n' for i in roots))

    configure(sender, receiver)
    with sender.run():
        configure(receiver, sender, sender.address())
        with receiver.run():
            wait_for(lambda: receiver.log.read_text().count('"type":"root_ready"') >= 4)
            receiver.flush()
        large = sender.directory / "0/large"
        with large.open("wb") as out:
            for _ in range(large_size // 1048576):
                out.write(b"z" * 1048576)
        result = subprocess.run([binary, "--config", sender.config, "flush", "--root", "r0", "--timeout", "90"],
                                env=sender.env, capture_output=True, timeout=100)
        assert not result.returncode, result.stderr
        assert len(list(bucket.iterdir())) == 5
        for j in (1, 2):
            for i in roots:
                (sender.directory / str(i) / str(j)).write_bytes(bytes([i + j]) * size)
            sender.flush()
    shutil.rmtree(sender.directory)
    with receiver.run() as process:
        peak = 0
        start = time.monotonic()
        while not all((receiver.directory / str(i) / "2").exists() for i in roots):
            assert process.poll() is None and time.monotonic() - start < 120
            peak = max(peak, int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(process.pid)])))
            time.sleep(.02)
        elapsed = time.monotonic() - start
        assert receiver.cli("drain").returncode == 0
        for i in roots:
            for j in (1, 2):
                assert (receiver.directory / str(i) / str(j)).read_bytes() == bytes([i + j]) * size
        with (receiver.directory / "0/large").open("rb") as restored:
            for _ in range(large_size // 1048576):
                assert restored.read(1048576) == b"z" * 1048576
            assert not restored.read(1)
        print(f"4 roots, 377 MiB verified, {elapsed:.2f}s, sampled receiver peak {peak / 1024:.1f} MiB")


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions")
    with tempfile.TemporaryDirectory() as tmp:
        exercise(sys.argv[1], Path(tmp))
