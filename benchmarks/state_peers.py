"""Compare two release builds on loopback with fresh identities and verified checkpoints."""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import random
from statistics import median
import sys
from tempfile import TemporaryDirectory
from time import perf_counter

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from native_peers import Peer


def once(peer):
    start = perf_counter()
    result = peer.once()
    assert result.returncode == 0, (result.stdout, result.stderr)
    return (perf_counter() - start) * 1000


def verify(peer, expected):
    paths = {p.name for p in peer.root.iterdir() if p.name != ".fileroach"}
    assert paths == expected.keys(), paths ^ expected.keys()
    for path, value in expected.items():
        assert (peer.root / path).read_bytes() == value, path


def trial(binary, count, repetitions, history=False):
    rng = random.Random(42)
    with TemporaryDirectory(prefix="fileroach-bench.") as temp, ExitStack() as stack:
        a, b = [Peer(binary, Path(temp) / name, stack) for name in ("a", "b")]
        if history:
            a.history = b.history = True
        expected = {str(i): rng.randbytes(4096) for i in range(count)}
        for name, value in expected.items():
            (b.root / name).write_bytes(value)
        a.configure(b, listen=True)
        with a.run():
            b.configure(a, endpoint=a.address())
            results = {"seed_ms": once(b)}
            verify(a, expected)
            results["warm_ms"] = median(once(b) for _ in range(repetitions))
            with b.run():
                b.ready()
                for label, names, size in [
                    ("edit_ms", ["0"], 4096),
                    ("burst_ms", list(expected)[:100], 4096),
                    ("bulk_ms", ["bulk"], 16 * 1024 * 1024),
                ]:
                    samples = []
                    for _ in range(repetitions):
                        edits = {name: rng.randbytes(size) for name in names}
                        start = perf_counter()
                        for name, value in edits.items():
                            (b.root / name).write_bytes(value)
                        b.flush()
                        samples.append((perf_counter() - start) * 1000)
                        expected.update(edits)
                        verify(a, expected)
                    results[label] = median(samples)
        for name in list(expected)[:50]:
            (a.root / name).unlink()
            del expected[name]
        b.configure(a, listen=True)
        with b.run():
            a.configure(b, endpoint=b.address())
            results["reverse_ms"] = once(a)
        for peer in (a, b):
            verify(peer, expected)
        journals = [p for peer in (a, b) for p in peer.state.glob("replica-*.redb")]
        assert len(journals) == 2
        results["journal_bytes"] = sum(p.stat().st_blocks * 512 for p in journals)
        return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--pairs", type=int, default=6)
    parser.add_argument("--files", type=int, default=1000)
    parser.add_argument("--repetitions", type=int, default=1,
                        help="repeat warm syncs and live workloads and take the median")
    parser.add_argument("--history", action="store_true", help="enable history on both peers of the after build")
    args = parser.parse_args()
    if min(args.pairs, args.repetitions) < 1 or args.files < 100:
        parser.error("use positive trial counts and at least 100 files")
    runs = {"before": [], "after": []}
    for index in range(args.pairs):
        for label in (list(runs) if index % 2 == 0 else list(reversed(runs))):
            result = trial(getattr(args, label).resolve(strict=True), args.files, args.repetitions,
                           args.history and label == "after")
            runs[label].append(result)
            print(json.dumps({"pair": index + 1, "build": label, **result}), flush=True)
    for label, rows in runs.items():
        print(json.dumps({"median": label, **{
            key: median(row[key] for row in rows) for key in rows[0]}}))


if __name__ == "__main__":
    main()
