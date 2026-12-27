"""Validate the logs and compute nearest-rank tails across all concurrent operations."""

import json
import math
import sys
from pathlib import Path
from statistics import median

folder = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent
cuts = [json.loads(s) for s in (folder / "cuts.jsonl").read_text().splitlines()]
rows = [json.loads(s) for s in (folder / "load.jsonl").read_text().splitlines()]
busy = [json.loads(s) for s in (folder / "busy.jsonl").read_text().splitlines()]
assert [r["target"] for r in busy] == [1, 300, 600, 1150, 1550, 1950, "ack"]
assert all(r["verified_twice"] == 2048 for r in busy)
assert busy[-1]["visible"] == [512] * 4 and busy[-1]["cursors"] == 4
assert len(cuts) == 18 and len({(r["point"], r["trial"]) for r in cuts}) == 18
assert all(r["replay_verified"] == 259 and r["repeat_drain"] for r in cuts)
assert [r["build"] for r in rows] == [
    "idle",
    "baseline",
    "candidate",
    "candidate",
    "baseline",
    "idle",
]


def stats(xs):
    v = sorted(xs)
    return {
        "n": len(v),
        "p50": round(median(v), 3),
        "p95": v[math.ceil(0.95 * len(v)) - 1],
        "p99": v[math.ceil(0.99 * len(v)) - 1],
        "maximum": max(v),
    }


summary = {}
for name in ["idle", "baseline", "candidate"]:
    selected = [r for r in rows if r["build"] == name]
    summary[name] = {
        "seconds": [r["seconds"] for r in selected],
        "edit_ms": stats([x for r in selected for x in r["edit_ms"]]),
        "sync_ms": stats([x for r in selected for x in r["sync_ms"]]),
    }
print(json.dumps(summary, indent=2))
