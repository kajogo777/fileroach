"""Measure initial sync, unchanged reconnect, pre-seeding, and a local rename."""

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


def inventory(root):
    result = {}
    for path in root.rglob("*"):
        relative = path.relative_to(root)
        if relative.parts[0] in (".fileroach", ".bento", "fileroach.toml"):
            continue
        if path.is_symlink():
            result[str(relative)] = ("link", path.readlink().as_posix())
        elif path.is_dir():
            result[str(relative)] = ("directory",)
        else:
            with path.open("rb") as stream:
                result[str(relative)] = ("file", path.stat().st_size,
                                         hashlib.file_digest(stream, "sha256").hexdigest(),
                                         bool(path.stat().st_mode & 0o111))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--fixture", type=Path, help="exported repository tree without Git metadata")
    parser.add_argument("--dataset", default="synthetic")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    proxy = Path(__file__).with_name("wire_count.py").resolve()
    with tempfile.TemporaryDirectory(prefix="fileroach-reconnect.") as scratch:
        base = Path(scratch)
        left, right, seeded = base / "left", base / "right", base / "seeded"
        if args.fixture:
            shutil.copytree(args.fixture, left, symlinks=True)
        else:
            rng = random.Random(10173)
            left.mkdir()
            for number in range(25):
                directory = left / str(number)
                directory.mkdir()
                for file in range(40):
                    directory.joinpath(str(file)).write_bytes(rng.randbytes(10240))
            with (left / "original").open("wb") as stream:
                for _ in range(16):
                    stream.write(rng.randbytes(1024 * 1024))
        right.mkdir()
        shutil.copytree(left, seeded, symlinks=True)
        counter = base / "wire.json"
        state = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}
        files = inventory(left)
        content_bytes = sum(row[1] for row in files.values() if row[0] == "file")

        def measure(case, peer, changed):
            command = fileroach_sync(binary, left, "--once", "--exec", "--", sys.executable, proxy,
                       counter, "--", binary, "agent", "--stdio", "--root", peer)
            start = time.monotonic()
            result = subprocess.run(command, env=state, stdout=subprocess.PIPE, check=True, timeout=180)
            elapsed = time.monotonic() - start
            assert bool(result.stdout) == changed, result.stdout
            assert inventory(left) == inventory(peer)
            print(json.dumps({"case": case, "dataset": args.dataset, "file_bytes": content_bytes,
                              "entries": len(files), "seconds": elapsed,
                              "applied_changes": len(result.stdout.splitlines()),
                              **json.loads(counter.read_text())}), flush=True)

        measure("empty replica", right, True)
        measure("unchanged reconnect", right, False)
        measure("identical pre-seeded replacement", seeded, False)
        if not args.fixture:
            (left / "original").rename(left / "renamed")
            measure("16 MiB rename", seeded, True)


if __name__ == "__main__":
    main()
