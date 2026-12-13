"""Time simultaneous saves in independent Docker workspaces syncing to one host.

Pass a host binary and a matching Linux binary for the Docker engine's architecture.
Each warm round includes dispatch through docker run -i and verification on the host.
"""
import argparse
from collections import deque
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import hashlib
import json
import math
import os
from pathlib import Path
import secrets
import select
import subprocess
import sys
import tempfile
import time
from threading import Thread


def identity(directory):
    state = directory / "state"
    state.mkdir(mode=0o700)
    (state / "sandbox.key").touch(mode=0o600)
    (state / "sandbox.key").write_bytes(os.urandom(32))
    os.environ.update(FILEROACH_STATE_DIR=str(state), FILEROACH_SANDBOX_PEER="1")


def edit(peer, trial):
    return f"{peer}-{trial}".encode().ljust(4096, b".")


def writer():
    base = Path("/tmp")
    identity(base)
    root = base / "workspace"
    root.mkdir()
    index, host_key, mode = sys.argv[2:]
    config = base / "fileroach.toml"
    config.write_text(f'''listen = "0.0.0.0:9123"
history = true
[peers.host]
public_key = "{host_key}"
[roots.r{index}]
local = "workspace"
peer = "host"
''')
    with subprocess.Popen(["/fr", "--config", config, "sync", "--json"],
                          stdout=subprocess.PIPE, text=True) as sync:
        try:
            print(json.loads(sync.stdout.readline())["public_key"], flush=True)
            # Drain JSON change events so longer runs cannot fill the pipe.
            Thread(target=deque, args=(sync.stdout, 0), daemon=True).start()
            for line in sys.stdin:
                target = root / "edit"
                if mode == "atomic":
                    staged = base / "stage"
                    staged.write_bytes(edit(index, int(line)))
                    staged.replace(target)
                else:
                    target.write_bytes(edit(index, int(line)))
        finally:
            sync.terminate()


def stop(process):
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def benchmark(args, base, cleanup):
    identity(base)
    host_key = subprocess.check_output([args.host, "identity"], text=True).strip()
    tag = "fr-test-" + secrets.token_hex(6)
    log = cleanup.enter_context((base / "log").open("wb"))
    processes = []

    def remove_containers():
        for _, process in processes:
            process.stdin.close()
        if processes:
            subprocess.run(["docker", "rm", "-f", *[name for name, _ in processes]],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _, process in processes:
            stop(process)

    cleanup.callback(remove_containers)

    def start(i):
        name = f"{tag}-{i}"
        peer = subprocess.Popen([
            "docker", "run", "--rm", "-i", "--init", "--name", name,
            "-p", "127.0.0.1::9123", "-v", f"{args.linux}:/fr:ro",
            "-v", f"{Path(__file__).resolve()}:/writer.py:ro",
            args.image, "python3", "/writer.py", "writer", str(i), host_key, args.mode,
        ], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log)
        processes.append((name, peer))
        if not select.select([peer.stdout], [], [], 60)[0]:
            raise TimeoutError(name)
        key = peer.stdout.readline().decode().strip()
        if not key:
            raise RuntimeError((base / "log").read_text()[-600:])
        address = subprocess.check_output(["docker", "port", name, "9123/tcp"], text=True).strip()
        (base / f"r{i}").mkdir()
        return peer, f'''[peers.p{i}]
public_key = "{key}"
endpoint = "fileroach://{address}"
[roots.r{i}]
local = "r{i}"
peer = "p{i}"
'''

    with ThreadPoolExecutor(max_workers=8) as pool:
        peers, configs = zip(*pool.map(start, range(args.count)))
    sessions = []
    for offset in range(0, args.count, args.roots_per_session):
        batch = configs[offset:offset + args.roots_per_session]
        config = base / f"host-{offset}.toml"
        config.write_text("history = true\n" + "".join(batch))
        events = base / f"events-{offset}"
        sync = subprocess.Popen([args.host, "--config", config, "sync", "--json"],
                                stdout=cleanup.enter_context(events.open("wb")), stderr=log)
        cleanup.callback(stop, sync)
        sessions.append((config, events, sync, len(batch)))
    deadline = time.monotonic() + 90
    for _, events, sync, count in sessions:
        while len({row["root"] for row in map(json.loads, events.read_text().splitlines())
                   if row["type"] == "root_ready"}) < count:
            if sync.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(events.read_text()[-600:] + (base / "log").read_text()[-600:])
            time.sleep(.1)

    paths = [base / f"r{i}" / "edit" for i in range(args.count)]
    times = []
    for trial in range(-3, args.rounds):
        time.sleep(.5)
        pending = {path: edit(i, trial) for i, path in enumerate(paths)}
        trigger = f"{trial}\n".encode()
        start_time = time.perf_counter()
        for peer in peers:
            peer.stdin.write(trigger)
            peer.stdin.flush()
        while pending:
            for path in list(pending):
                if path.exists() and path.read_bytes() == pending[path]:
                    del pending[path]
            if time.perf_counter() - start_time > 30:
                raise TimeoutError(list(pending)[:3], [e.read_text()[-500:] for _, e, _, _ in sessions],
                                   (base / "log").read_text()[-500:])
            if pending:
                time.sleep(.001)
        elapsed = round(1000 * (time.perf_counter() - start_time), 1)
        print(f"round {trial}: {elapsed} ms", file=sys.stderr, flush=True)
        if trial >= 0:
            times.append(elapsed)
    for config, _, _, _ in sessions:
        subprocess.run([args.host, "--config", config, "flush", "--timeout", "30"], check=True,
                       stdout=log, stderr=log, timeout=35)
    print(json.dumps(dict(containers=args.count, image=args.image, history="both", bytes_per_edit=4096,
                          roots_per_session=[s[3] for s in sessions], warmup_rounds=3, save=args.mode, all_visible_ms=times,
                          p95_ms=sorted(times)[math.ceil(.95 * len(times)) - 1],
                          sha256=[hashlib.sha256(p.read_bytes()).hexdigest() for p in (args.host, args.linux)])))


if __name__ == "__main__":
    if sys.argv[1:2] == ["writer"]:
        writer()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("host", type=Path)
        parser.add_argument("linux", type=lambda path: Path(path).resolve())
        parser.add_argument("--mode", choices=("atomic", "inplace"), default="atomic")
        parser.add_argument("--count", type=int, default=100)
        parser.add_argument("--rounds", type=int, default=30)
        parser.add_argument("--roots-per-session", type=int, default=128,
                            help="use 50 to repeat the original two-process comparison")
        parser.add_argument("--image", default="rust:1.93-bookworm")
        args = parser.parse_args()
        if args.rounds < 1 or args.count < 1:
            parser.error("--count and --rounds must be positive")
        if not 1 <= args.roots_per_session <= 128:
            parser.error("--roots-per-session must be between 1 and 128")
        with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
            benchmark(args, Path(directory).resolve(), stack)
