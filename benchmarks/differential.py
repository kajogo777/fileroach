"""Measure same-host differential and append traffic through the real binaries."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile
import time

from fileroach_runner import fileroach_sync


def fixture(path, mebibytes):
    rng = random.Random(8371)
    with path.open("wb") as output:
        for _ in range(mebibytes):
            output.write(rng.randbytes(1024 * 1024))


def digest(path):
    with path.open("rb") as contents:
        return hashlib.file_digest(contents, "sha256").digest()


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--mebibytes", type=int, default=1024)
    parser.add_argument("--appends", type=int, default=100)
    args = parser.parse_args()
    agent = args.binary.resolve()
    proxy = Path(__file__).with_name("wire_count.py").resolve()
    with tempfile.TemporaryDirectory(prefix="fileroach-delta.") as base:
        base = Path(base)
        local, remote = base / "local", base / "remote"
        local.mkdir()
        remote.mkdir()
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        source, target = local / "file", remote / "file"

        def sync():
            counter = base / "bytes.json"
            command = fileroach_sync(agent, local, "--once", "--exec", "--", sys.executable, proxy,
                       counter, "--", agent, "agent", "--stdio", "--root", remote)
            start = time.monotonic()
            subprocess.run(command, env=env, stdout=subprocess.DEVNULL, timeout=180, check=True)
            counts = json.loads(counter.read_text())
            counts["seconds"] = time.monotonic() - start
            return counts

        fixture(source, args.mebibytes)
        shutil.copyfile(source, target)
        sync()
        with source.open("r+b") as file:
            file.seek(source.stat().st_size // 2)
            file.write(random.Random(249).randbytes(1024 * 1024))
        counts = sync()
        assert digest(source) == digest(target), "incorrect differential reconstruction"
        print(json.dumps({"case":"1 MiB interior rewrite", "file_bytes": source.stat().st_size, **counts}), flush=True)

        fixture(source, 100)
        shutil.copyfile(source, target)
        sync()
        next_file = base / "insert"
        with source.open("rb") as raw, next_file.open("wb") as file:
            file.write(raw.read(16 * 1024))
            file.write(b"x" * 4096)
            shutil.copyfileobj(raw, file)
        next_file.replace(source)
        counts = sync()
        assert digest(source) == digest(target), "incorrect shifted reconstruction"
        print(json.dumps({"case":"4 KiB shifted insert", "file_bytes": source.stat().st_size, **counts}), flush=True)

        fixture(source, 50)
        shutil.copyfile(source, target)
        sync()
        total = {"to_peer": 0, "from_peer": 0, "seconds": 0}
        for i in range(args.appends):
            with source.open("ab") as out:
                out.write(random.Random(i).randbytes(2048))
            counts = sync()
            for key in total:
                total[key] += counts[key]
        assert digest(source) == digest(target), "incorrect append reconstruction"
        print(json.dumps({"case":"repeated appends", "appended_bytes": args.appends * 2048,
                          "iterations":args.appends, **total}), flush=True)


if __name__ == "__main__":
    run()
