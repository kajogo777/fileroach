"""Exercise symmetric sync through two authenticated native TCP peers."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time


def wait_for(predicate, *, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := predicate():
            return result
        time.sleep(0.02)
    raise AssertionError("peer operation timed out")


class Peer:
    def __init__(self, binary, directory):
        self.binary = binary
        self.directory = directory
        self.root = directory / "root"
        self.root.mkdir(parents=True)
        self.state = directory / "state"
        self.config = directory / "fileroach.toml"
        self.log = directory / "events"
        self.env = os.environ | {"FILEROACH_STATE_DIR": str(self.state)}
        self.key = subprocess.check_output([binary, "identity"], env=self.env, text=True).strip()
        assert len(self.key) == 64

    def configure(self, remote, *, endpoint=None, listen=False, direction="both", ignore=()):
        lines = ['listen = "127.0.0.1:0"'] if listen else []
        lines += ["[peers.remote]", f'public_key = "{remote.key}"']
        if endpoint:
            lines.append(f'endpoint = "fileroach://{endpoint}"')
        lines += ["[roots.project]", 'local = "./root"', 'peer = "remote"',
                  f'direction = "{direction}"', f"ignore = {json.dumps(ignore)}"]
        self.config.write_text("\n".join(lines) + "\n")

    @contextmanager
    def run(self, *, expected_exit=False, extra_env=None):
        with self.log.open("wb") as output, subprocess.Popen(
                [self.binary, "--config", self.config, "sync", "--json"],
                env=self.env | (extra_env or {}), stdout=output, stderr=output) as process:
            try:
                yield
                if not expected_exit:
                    assert process.poll() is None, self.log.read_text()
            except BaseException:
                print(self.log.read_text())
                raise
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=6)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()

    def address(self):
        def listening():
            for line in self.log.read_text().splitlines():
                if line.startswith('{"address":'):
                    return json.loads(line)["address"]
            return None

        return wait_for(listening)


def content(path, expected):
    return path.is_file() and path.read_bytes() == expected


def lost_acknowledgment(binary, base):
    a, b = sorted((Peer(binary, base / name) for name in ("a", "b")), key=lambda peer: peer.key)
    original = b"last acknowledged revision\n"
    replacement = b"replacement without acknowledgment\n" * 8192
    source, destination = a.root / "fixture", b.root / "fixture"
    source.write_bytes(original)
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        with a.run():
            wait_for(lambda: content(destination, original))
            wait_for(lambda: '"type":"root_ready"' in a.log.read_text())

    source.write_bytes(replacement)
    marker = base / "crash"
    fault = {"FILEROACH_TEST_CRASH_AT": "receiver.before_ack",
             "FILEROACH_TEST_CRASH_MARKER": str(marker)}
    with b.run(expected_exit=True, extra_env=fault):
        a.configure(b, endpoint=b.address())
        with a.run():
            wait_for(lambda: marker.exists())
            assert marker.read_text() == "receiver.before_ack"
            assert content(destination, replacement)

    source.unlink()
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            wait_for(lambda: not destination.exists())
            assert not source.exists()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--faults", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="fileroach-native.") as temporary:
        base = Path(temporary)
        a, b, unauthorized = (Peer(binary, base / name) for name in ("a", "b", "unknown"))
        (a.root / "from-a").write_bytes(b"from the listener\n")
        (a.root / "omit").write_bytes(b"locally excluded\n")
        (b.root / "from-b").write_bytes(b"from the dialing peer\n")
        a.configure(b, listen=True, ignore=("omit",))
        with a.run():
            address = a.address()
            unauthorized.configure(a, endpoint=address)
            result = subprocess.run([binary, "--config", unauthorized.config, "sync", "--once"],
                                    env=unauthorized.env, capture_output=True, timeout=10)
            assert result.returncode != 0 and not list(unauthorized.root.iterdir())
            host, port = address.rsplit(":", 1)
            with socket.create_connection((host, int(port)), timeout=5) as unencrypted:
                unencrypted.sendall(b"\x00\x10" + b"plaintext".ljust(16))
                assert unencrypted.recv(1) == b""
            b.configure(a, endpoint=address)
            with b.run():
                wait_for(lambda: content(a.root / "from-b", b"from the dialing peer\n"))
                wait_for(lambda: content(b.root / "from-a", b"from the listener\n"))
                assert not (b.root / "omit").exists()

        (a.root / "from-b").unlink()
        (b.root / "from-a").write_bytes(b"changed while offline\n")
        b.configure(a, listen=True)
        with b.run():
            a.configure(b, endpoint=b.address(), ignore=("omit",))
            with a.run():
                wait_for(lambda: not (b.root / "from-b").exists())
                wait_for(lambda: content(a.root / "from-a", b"changed while offline\n"))

        (b.root / "forbidden").write_bytes(b"B may not send this\n")
        (a.root / "permitted").write_bytes(b"A may send this\n")
        b.configure(a, listen=True, direction="receive")
        with b.run():
            a.configure(b, endpoint=b.address(), direction="send", ignore=("omit",))
            with a.run():
                wait_for(lambda: content(b.root / "permitted", b"A may send this\n"))
                assert not (a.root / "forbidden").exists()

        if args.faults:
            lost_acknowledgment(binary, base / "recovery")

    print("Native encryption, peer admission, two-way sync, dial reversal and local policy passed.")


if __name__ == "__main__":
    main()
