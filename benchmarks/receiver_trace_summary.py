"""Summarize disk syscalls around verified warm edits in a traced benchmark run."""

import argparse
from bisect import bisect_left
from collections import Counter
import json
from pathlib import Path
import re
import statistics


CALL = re.compile(r"^(\d+\.\d+) (\w+)\((.*)\) = 0 <(\d+\.\d+)>$")
RENAME = {"rename", "renameat", "renameat2"}
SYNC = {"fsync", "fdatasync", "syncfs"}
TEMP = re.compile(r'stage-[a-f0-9]+|[a-f0-9]+\.tmp')
LIVE_FILE = re.compile(r'(?:^|/)f\d{5}\.txt$')
WORKSPACE = re.compile(r"/workspace-(?:fileroach|tomo)-warm-\d+(?=/|>|\")")


def read_trace(path):
    names = {}
    calls = []
    for line in path.read_text().splitlines():
        match = CALL.fullmatch(line)
        if match is None:
            continue
        timestamp, operation, arguments, elapsed = match.groups()
        if operation in RENAME:
            paths = re.findall(r'"([^"]+)"', arguments)
            if len(paths) == 2:
                src, dst = map(Path, paths)
                if TEMP.fullmatch(src.name):
                    names[src.name] = dst.name
                if LIVE_FILE.search(str(dst)):
                    calls.append((float(timestamp), float(elapsed), "publish"))
        if operation in SYNC:
            match = re.search(r"<([^>]+)>", arguments)
            if match:
                calls.append((float(timestamp), float(elapsed), match.group(1)))
    return sorted(calls), names


def category(path, names):
    if path == "publish":
        return path
    match = WORKSPACE.search(path)
    if match is None:
        return "outside_workspace"
    relative = path[match.end():].lstrip("/")
    if relative in (".fileroach", ".tomo/staging"):
        return "state_directory_sync"
    if re.fullmatch(r"d\d{3}", relative):
        return "destination_directory_sync"
    name = Path(relative).name
    target = names.get(name, name)
    if target.endswith(".payload") or LIVE_FILE.search(target):
        return "staged_payload_sync"
    if target.startswith("receipt-"):
        return "receipt_file_sync"
    if target.endswith(".json") and target.startswith(("batch-", "recovery-")):
        return "recovery_record_sync"
    return "other_workspace_sync"


def summarize(directory, tool):
    trace, names = read_trace(directory / f"{tool}-receiver.syscalls")
    events = [(start, elapsed, category(path, names)) for start, elapsed, path in trace]
    starts = [event[0] for event in events]
    windows = [json.loads(line) for line in
               (directory / f"{tool}-receiver.windows.jsonl").read_text().splitlines()]

    results = []
    for index, window in enumerate(windows):
        start = window["started_ns"] / 1e9
        visible = window["ended_ns"] / 1e9
        end = windows[index + 1]["started_ns"] / 1e9 if index + 1 < len(windows) else visible + .15
        relevant = [e for e in events[bisect_left(starts, start):bisect_left(starts, end)]
                    if e[2] != "outside_workspace"]
        counts = Counter(name for _, _, name in relevant)
        if not window["complete"] or counts["publish"] != window["files"]:
            results.append({"files": window["files"], "published": counts["publish"], "complete": False})
            continue
        first_publish = next(at for at, _, name in relevant if name == "publish")
        in_path = [at for at, _, name in relevant if at <= first_publish and name in
                   ("staged_payload_sync", "state_directory_sync", "recovery_record_sync")]
        results.append({"files": window["files"], "complete": True,
                        "calls": dict(counts),
                        "first_sync_to_first_publish_ms": (first_publish - min(in_path)) * 1000 if in_path else None,
                        "arrival_window_ms": (visible - start) * 1000})
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run_directory", type=Path)
    args = parser.parse_args()
    tools = [tool for tool in ("fileroach", "tomo")
             if (args.run_directory / f"{tool}-receiver.syscalls").is_file()]
    if not tools:
        parser.error("the run directory has no receiver syscall captures")
    for tool in tools:
        results = summarize(args.run_directory, tool)
        for files in sorted({row["files"] for row in results}):
            selections = [row for row in results if row["files"] == files]
            matching = [row for row in selections if row["complete"]]
            assert matching, (tool, files, selections)
            categories = sorted({name for row in matching for name in row["calls"]})
            before = [row["first_sync_to_first_publish_ms"] for row in matching
                      if row["first_sync_to_first_publish_ms"] is not None]
            print(json.dumps({"tool": tool, "files": files, "observed": len(selections),
                              "matched": len(matching),
                              "median_calls": {name: statistics.median(row["calls"].get(name, 0)
                                                                     for row in matching)
                                               for name in categories},
                              "median_first_sync_to_first_publish_ms": statistics.median(before) if before else None,
                              "samples": selections}))


if __name__ == "__main__":
    main()
