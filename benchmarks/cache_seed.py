"""Measure empty-destination seed time with verified source page residency on Linux."""

import argparse
import ctypes
import hashlib
import json
import mmap
import os
from pathlib import Path
import random
import subprocess
import tempfile
import time

from fileroach_runner import fileroach_sync


def residency(paths):
    mincore = ctypes.CDLL(None, use_errno=True).mincore
    mincore.argtypes = (ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p)
    resident = total = 0
    for path in paths[::100]:
        with path.open("rb") as source, mmap.mmap(source.fileno(), 0, access=mmap.ACCESS_COPY) as pages:
            n = (len(pages) + mmap.PAGESIZE - 1) // mmap.PAGESIZE
            flags = (ctypes.c_ubyte * n)()
            location = ctypes.addressof(ctypes.c_ubyte.from_buffer(pages))
            if mincore(location, len(pages), flags) != 0:
                error = ctypes.get_errno()
                raise OSError(error, os.strerror(error))
            resident += sum(flag & 1 for flag in flags)
            total += n
    return resident / total


def trial(args, mode, index):
    with tempfile.TemporaryDirectory(prefix="fileroach-cache-seed.", dir=args.scratch) as temporary:
        base = Path(temporary)
        source, destination = base / "source", base / "destination"
        source.mkdir()
        destination.mkdir()
        checksum = hashlib.sha256()
        rng = random.Random(17409)
        paths = []
        for number in range(args.files):
            directory = source / f"d{number // 100:04}"
            if number % 100 == 0:
                directory.mkdir()
            path = directory / f"f{number:06}.bin"
            content = rng.randbytes(10240)
            checksum.update(content)
            with path.open("wb") as handle:
                handle.write(content)
                if mode == "cold":
                    handle.flush()
                    os.fdatasync(handle.fileno())
                    os.posix_fadvise(handle.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
            paths.append(path)
        fraction = residency(paths)
        expected_fraction = fraction <= .05 if mode == "cold" else fraction >= .95
        assert expected_fraction, (mode, fraction)
        start = time.monotonic()
        subprocess.run(fileroach_sync(args.binary, source, f"local:{destination}", "--once"),
                       env=os.environ | {"FILEROACH_STATE_DIR": str(base / "state")},
                       check=True, timeout=180, stdout=subprocess.DEVNULL)
        seconds = time.monotonic() - start
        peer = hashlib.sha256()
        for path in paths:
            peer.update(destination.joinpath(path.relative_to(source)).read_bytes())
        assert checksum.digest() == peer.digest()
        print(json.dumps({"mode": mode, "trial": index, "files": args.files,
                          "source_page_fraction": fraction, "seconds": seconds,
                          "verified": True}), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--scratch", type=Path, default=Path("/var/tmp"))
    parser.add_argument("--files", type=int, default=20000)
    parser.add_argument("--trials", type=int, default=3)
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    for iteration in range(args.trials):
        for state in ("warm", "cold"):
            trial(args, state, iteration)
