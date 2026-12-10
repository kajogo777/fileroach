"""Compare Linux durable private stages against one verified pack plus reflinks."""

from concurrent.futures import ThreadPoolExecutor
import fcntl
import hashlib
import json
import math
import os
from pathlib import Path
import random
import struct
import tempfile
import time


FICLONERANGE = 0x4020940D
TRIALS = 24
WORKERS = 8
block = os.statvfs(Path.home()).f_frsize
payloads = [random.Random(i).randbytes(14 * 1024) for i in range(100)]
checksums = [hashlib.sha256(content).hexdigest() for content in payloads]
modes = [0o700 if i % 10 == 0 else 0o600 for i in range(len(payloads))]
length = (len(payloads[0]) + block - 1) // block * block
manifest = list(zip(checksums, modes))


def write_verified(path, content, mode):
    with path.open("xb") as file:
        file.write(content)
        os.fchmod(file.fileno(), mode)
        file.flush()
        os.fsync(file.fileno())


def individual(root, jobs):
    with ThreadPoolExecutor(WORKERS) as executor:
        list(executor.map(lambda job: write_verified(*job), jobs))
    write_verified(root / "intent", json.dumps(manifest).encode(), 0o600)


def packed(root, jobs):
    with (root / "intent-pack").open("x+b") as pack:
        # Page-aligned ranges let Btrfs share verified extents with private stages.
        pack.write(json.dumps(manifest).encode())
        start = (pack.tell() + block - 1) // block * block
        pack.seek(start)
        for content in payloads:
            pack.write(content)
            pack.seek(length - len(content), os.SEEK_CUR)
        pack.truncate(start + length * len(payloads))
        pack.flush()
        os.fsync(pack.fileno())

        def clone(item):
            i, (path, content, mode) = item
            with path.open("xb") as file:
                request = struct.pack("qQQQ", pack.fileno(), start + i * length, length, 0)
                fcntl.ioctl(file.fileno(), FICLONERANGE, request)
                file.truncate(len(content))
                os.fchmod(file.fileno(), mode)
                os.fsync(file.fileno())

        with ThreadPoolExecutor(WORKERS) as executor:
            list(executor.map(clone, enumerate(jobs)))


results = {"individual": [], "packed": []}
for trial in range(TRIALS):
    order = (individual, packed) if trial % 2 == 0 else (packed, individual)
    for stage in order:
        with tempfile.TemporaryDirectory(prefix=".fileroach-pack.", dir=Path.home()) as tmp:
            root = Path(tmp)
            jobs = [(root / str(i), content, modes[i]) for i, content in enumerate(payloads)]
            start = time.monotonic()
            stage(root, jobs)
            fd = os.open(root, os.O_DIRECTORY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
            results[stage.__name__].append((time.monotonic() - start) * 1000)
            for i, (path, _, mode) in enumerate(jobs):
                assert hashlib.sha256(path.read_bytes()).hexdigest() == checksums[i]
                assert path.stat().st_mode & 0o777 == mode
for name, samples in results.items():
    p95 = sorted(samples)[math.ceil(len(samples) * .95) - 1]
    print(json.dumps({"algorithm": name, "trials": TRIALS, "files_each": len(payloads),
                      "bytes_each": len(payloads[0]), "workers": WORKERS, "p95_ms": p95,
                      "samples_ms": samples}))
