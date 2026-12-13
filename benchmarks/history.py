"""Measure native one-file edits through peer visibility, plus offline undeletes."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
from statistics import median
import sys
from tempfile import TemporaryDirectory
from time import perf_counter, sleep

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from native_peers import Peer, content, wait_for


def summary(times):
    ordered = sorted(times)
    return dict(p50_ms=median(times), p95_ms=ordered[int(.95 * len(times))],
                p99_ms=ordered[int(.99 * len(times))])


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
    args = parser.parse_args()
    for index in range(args.pairs):
        for label in (("before", "after") if index % 2 == 0 else ("after", "before")):
            row = trial(getattr(args, label).resolve(), args.iterations, label == "after")
            print(json.dumps({"pair": index + 1, "build": label, **row}), flush=True)
