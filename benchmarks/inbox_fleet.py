"""Kill a fleet of independent senders, then restart one multi-root receiver."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
from pathlib import Path
import shutil
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from native_inbox import Sandbox, content, wait_for


def exercise(binary, base, count, rounds):
    storage = base / "storage"
    storage.mkdir()
    receiver = Sandbox(binary, base / "receiver", storage)
    agents = [Sandbox(binary, base / f"peer{i}", storage) for i in range(count)]
    config = ['inbox="private"', '[stores.private]', 'url="s3://test-bucket"']
    destinations = []
    with ExitStack() as stack:
        processes = []
        for i, peer in enumerate(agents):
            name = f"agent{i}"
            peer.configure(receiver, listen=True, remote_root=name)
            (peer.root / "initial").write_text(name)
            processes.append(stack.enter_context(peer.run(expected_exit=True)))
            config.extend([f'[peers.{name}]', f'public_key="{peer.key}"',
                           f'endpoint="fileroach://{peer.address()}"',
                           f'[roots.{name}]', f'peer="{name}"', 'remote="project"',
                           f'local="./{name}"', 'ignore=[".env"]'])
            destinations.append(receiver.directory / name)
            destinations[-1].mkdir()
        receiver.config.write_text("\n".join(config) + "\n")
        with receiver.run():
            wait_for(lambda: receiver.log.read_text().count('"type":"root_ready"') >= count,
                     timeout=90)
            receiver.flush()
            for i, peer in enumerate(agents):
                assert content(destinations[i] / "initial", f"agent{i}".encode())
                status = json.loads(peer.cli("status", "--json").stdout)
                assert status["roots"]["project"]["inbox"]["state"] == "ready"
        for i, directory in enumerate(destinations):
            (directory / "local").write_text(f"keep{i}")

        def publish(i):
            peer = agents[i]
            (peer.root / "initial").unlink()
            (peer.root / ".env").write_bytes(b"ignored")
            for n in range(rounds):
                (peer.root / f"file{n}").write_bytes(bytes([i, n]) * 32768)
                (peer.root / "latest").write_text(f"{i}-{n}")
                peer.flush()
            processes[i].kill()
            processes[i].wait(timeout=10)

        start = time.monotonic()
        with ThreadPoolExecutor(max_workers=count) as pool:
            list(pool.map(publish, range(count)))
        print(f"Published {count * rounds} saves in {time.monotonic() - start:.2f}s", flush=True)
    for peer in agents:
        shutil.rmtree(peer.directory)
    assert len(list(storage.glob("fr2-*-commit-*"))) >= count * rounds
    start = time.monotonic()
    with receiver.run():
        wait_for(lambda: all(content(d / "latest", f"{i}-{rounds - 1}".encode())
                             for i, d in enumerate(destinations)), timeout=120)
        elapsed = time.monotonic() - start
        result = receiver.cli("drain", "--timeout", "12")
        assert result.returncode == 0, result.stderr
        for i, d in enumerate(destinations):
            assert not (d / "initial").exists() and not (d / ".env").exists()
            assert content(d / "local", f"keep{i}".encode())
            for n in range(rounds):
                assert content(d / f"file{n}", bytes([i, n]) * 32768)
    print(f"Verified {count} roots, automatic recovery in {elapsed:.2f}s")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", help="CLI built with --features fault-injection")
    parser.add_argument("--agents", type=int, default=24)
    parser.add_argument("--rounds", type=int, default=12)
    args = parser.parse_args()
    if not __debug__ or not 1 <= args.agents <= 128 or not 1 <= args.rounds <= 240:
        parser.error("Enable assertions and specify 1–128 agents and 1–240 rounds")
    with tempfile.TemporaryDirectory() as tmp:
        exercise(args.binary, Path(tmp), args.agents, args.rounds)
