"""Stress four inbox roots with multipart files using a fault-injection binary."""
import argparse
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
        assert len(list(bucket.iterdir())) == 18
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


def peak_rss(peer, server, action, timeout=180):
    args = [peer.binary, "--config", peer.config, action, "--timeout", str(timeout)]
    with subprocess.Popen(args, env=peer.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as command:
        peak = 0
        deadline = time.monotonic() + timeout + 10
        while command.poll() is None:
            if time.monotonic() > deadline:
                command.kill()
                raise TimeoutError(action)
            peak = max(peak, int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(server.pid)])))
            time.sleep(.015)
        assert not command.returncode, command.communicate()
        return peak / 1024


def scale(binary, base, mib, count):
    store = base / "store"
    store.mkdir()
    a, b = [Sandbox(binary, base / name, store) for name in ("a", "b")]
    a.configure(b, listen=True)
    with a.run() as sender:
        b.configure(a, listen=True, endpoint=a.address())
        b.config.write_text('inbox="test"\n' + b.config.read_text() +
                            '\n[stores.test]\nurl="s3://test-bucket"\n')
        with b.run():
            b.ready()
            b.flush()
        for i in range(count):
            (a.root / str(i)).write_bytes(str(i).encode())
        if mib:
            with (a.root / "blob").open("wb") as out:
                for i in range(mib):
                    out.write(bytes([i % 251]) * 1048576)
        send = peak_rss(a, sender, "flush")
    shutil.rmtree(a.directory)
    with b.run() as receiver:
        b.address()
        # Large metadata cases include creating and durably syncing every file.
        receive = peak_rss(b, receiver, "drain", max(180, count // 50))
        for i in range(count):
            assert (b.root / str(i)).read_bytes() == str(i).encode()
        if mib:
            with (b.root / "blob").open("rb") as restored:
                for i in range(mib):
                    assert restored.read(1048576) == bytes([i % 251]) * 1048576
                assert not restored.read(1)
        print(f"{mib} MiB, {count} tiny files verified, {len(list(store.iterdir()))} parts, "
              f"sampled sender/receiver peaks {send:.1f}/{receive:.1f} MiB", flush=True)
        return send, receive


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--scale", action="store_true", help="Vary file size and count on a single root")
    args = parser.parse_args()
    if args.scale:
        peaks = []
        for size, files in [(65, 0), (513, 0), (1025, 0), (0, 1000), (0, 10000), (0, 50000)]:
            with tempfile.TemporaryDirectory() as temp:
                measurements = scale(args.binary.resolve(), Path(temp), size, files)
                if size:
                    peaks.append(measurements)
        # Bound variation across file sizes, including sampling and allocator overhead.
        for side in zip(*peaks):
            assert max(side) - min(side) < 24, side
    else:
        with tempfile.TemporaryDirectory() as tmp:
            exercise(args.binary.resolve(), Path(tmp))
