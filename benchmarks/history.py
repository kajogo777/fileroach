"""Measure native edit arrival and undeletes, or compare two history builds on a warm tree."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import math
from pathlib import Path
import random
from statistics import median
import sys
from tempfile import TemporaryDirectory
from time import perf_counter, sleep

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from native_peers import Peer, content, wait_for


def summary(times):
    ordered = sorted(times)
    return dict(p50_ms=median(times), p95_ms=ordered[math.ceil(.95 * len(times)) - 1],
                p99_ms=ordered[math.ceil(.99 * len(times)) - 1])


def warm_tree(binary, iterations, bursts, flush_each, idle=False):
    with TemporaryDirectory(prefix="fr-warm.") as tmp, ExitStack() as cleanup:
        a, b = [Peer(binary, Path(tmp) / side, cleanup) for side in "ab"]
        a.history = b.history = True
        seed = random.Random(17)
        paths = [Path(str(i // 100)) / str(i) for i in range(10000 if idle else 3000)]
        expected = {path: path.name.encode() if idle else seed.randbytes(10240) for path in paths}
        for peer in (a, b):
            for path, data in expected.items():
                (peer.root / path).parent.mkdir(exist_ok=True)
                (peer.root / path).write_bytes(data)
        b.configure(a, listen=True)
        cleanup.enter_context(b.run())
        a.configure(b, endpoint=b.address())
        cleanup.enter_context(a.run())
        a.ready()
        a.flush()
        sleep(1)
        if idle:
            times = []
            for _ in range(iterations):
                start = perf_counter()
                a.flush()
                times.append(round((perf_counter() - start) * 1000, 3))
            return {"flush_ms": times, **summary(times)}
        rng = random.Random(42)
        results = {}
        for count, times in [(1, iterations), (100, bursts)]:
            arrivals, checkpoints = [], []
            for index in range(times):
                sleep(rng.uniform(.007, .025))
                chosen = rng.sample(paths, count)
                marker = f"{count}-{index}".encode().ljust(4096, b"x")
                pending = set(chosen)
                start = perf_counter()
                for path in chosen:
                    with (a.root / path).open("ab") as file:
                        file.write(marker)
                while pending:
                    for path in list(pending):
                        with (b.root / path).open("rb") as file:
                            file.seek(-len(marker), 2)
                            if file.read() == marker:
                                pending.remove(path)
                    if perf_counter() - start > 10:
                        raise TimeoutError(f"{len(pending)} edits missing")
                    if pending:
                        sleep(.0005)
                arrivals.append(round((perf_counter() - start) * 1000, 3))
                if flush_each:
                    a.flush()
                    checkpoints.append(round((perf_counter() - start) * 1000, 3))
                for path in chosen:
                    expected[path] += marker
            results[str(count)] = {"arrival_ms": arrivals, **summary(arrivals)}
            if flush_each:
                results[str(count)]["flush_ms"] = checkpoints
        a.flush()
        for path, data in expected.items():
            assert (a.root / path).read_bytes() == (b.root / path).read_bytes() == data, path
        return results


def trial(binary, iterations, restore):
    with TemporaryDirectory(prefix="fr-history.") as tmp, ExitStack() as cleanup:
        a, b = [Peer(binary, Path(tmp) / side, cleanup) for side in "ab"]
        if restore:
            a.history = b.history = True
        a.configure(b, listen=True)
        file = a.root / "edit"
        incoming = b.root / "edit"
        file.write_bytes(b"initial")
        times = []
        with a.run():
            b.configure(a, endpoint=a.address())
            with b.run():
                b.ready()
                b.flush()
                wait_for(lambda: content(incoming, b"initial"))
                for i in range(iterations):
                    data = str(i).encode().ljust(4096, b"x")
                    stage = a.directory / "staged"
                    stage.write_bytes(data)
                    start = perf_counter()
                    stage.replace(file)
                    while not content(incoming, data):
                        assert perf_counter() - start < 10, "edit timed out"
                        sleep(.00025)
                    times.append((perf_counter() - start) * 1000)
                a.flush()
        result = {"edits": summary(times)}
        if restore:
            recorded = b.cli("history", "--json")
            assert recorded.returncode == 0, recorded.stderr
            def restores():
                times = []
                for _ in range(min(30, iterations)):
                    incoming.unlink()
                    start = perf_counter()
                    reply = b.cli("restore", "--deleted", "--", "edit")
                    times.append((perf_counter() - start) * 1000)
                    assert reply.returncode == 0 and content(incoming, data), reply.stderr
                return summary(times)

            result["offline_undelete"] = restores()
            b.configure(a, listen=True)
            with b.run():
                b.address()
                result["live_undelete"] = restores()
        return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--iterations", type=int, default=100)
    parser.add_argument("--pairs", type=int, default=2)
    parser.add_argument("--both-history", action="store_true", help="also run undeletes on the before build")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--warm-tree", action="store_true", help="run appends with history on both builds")
    mode.add_argument("--idle-flush", action="store_true", help="flush 10,000 unchanged files with history")
    parser.add_argument("--bursts", type=int, default=25)
    parser.add_argument("--flush-each", action="store_true", help="include a CLI flush after each warm-tree sample")
    args = parser.parse_args()
    if min(args.pairs, args.iterations, args.bursts) < 1 or (args.flush_each and not args.warm_tree):
        parser.error("use positive counts and specify --warm-tree for --flush-each")
    for index in range(args.pairs):
        for label in (("before", "after") if index % 2 == 0 else ("after", "before")):
            binary = getattr(args, label).resolve(strict=True)
            digest = hashlib.sha256(binary.read_bytes()).hexdigest()
            if args.warm_tree or args.idle_flush:
                row = warm_tree(binary, args.iterations, args.bursts, args.flush_each, args.idle_flush)
            else:
                row = trial(binary, args.iterations, args.both_history or label == "after")
            print(json.dumps({"pair": index + 1, "build": label, "sha256": digest, **row}), flush=True)
