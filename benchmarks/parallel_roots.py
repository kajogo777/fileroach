"""Measure warm concurrent root arrivals or rewrite 100 files at a fixed size on one root."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
from threading import Barrier
from time import monotonic, sleep

from native_workloads import NativeSession


def measure(peer, local, roots, paths, rounds, rewrite, active):
    ready = set()
    with peer.log.open() as events:
        while len(ready) < len(roots):
            offset = events.tell()
            line = events.readline()
            if not line.endswith("\n"):
                events.seek(offset)
                if peer.process.poll() is not None or monotonic() - peer.started > 120:
                    raise RuntimeError(f"only {len(ready)} roots ready: {peer.log.read_text()[-500:]} "
                                       f"{peer.diagnostics.read_text()[-500:]}")
                sleep(.02)
            elif '"type":"root_ready"' in line:
                ready.add(json.loads(line)["root"])
            elif '"type":"change"' in line:
                raise RuntimeError(f"initial fixtures differ: {line}")
    elapsed = round(monotonic() - peer.started, 3)
    peer.flush()
    sleep(.5)
    if active == 0:
        return sibling_traffic(peer, local, paths, rounds, elapsed)
    before = peer.mark_resources()
    samples, flushes = [], []
    with ThreadPoolExecutor(active) as pool:
        for trial in range(-2, rounds + 3):
            sleep(.075 if trial < rounds else .1)
            marker = f"edit-{trial}".ljust(4096, "+")
            changed = [roots[(trial * active + i) % len(roots)] for i in range(active)]
            targets = {root: [f"{root}/{i}" for i in (range(100) if rewrite else [trial % 100])]
                       for root in changed}
            peer.send("observe", {root: [names, marker] for root, names in targets.items()})
            start = []
            barrier = Barrier(active + 1, action=lambda: start.append(monotonic()), timeout=15)

            def write(names):
                barrier.wait()
                for path in names:
                    with (local / path).open("r+b" if rewrite else "ab") as file:
                        if rewrite:
                            file.seek(-4096, 2)
                        file.write(marker.encode())
                return monotonic()

            jobs = [pool.submit(write, names) for names in targets.values()]
            barrier.wait()
            arrivals = {}
            for _ in changed:
                name = json.loads(peer.receive())
                assert isinstance(name, str) and name in targets and name not in arrivals, name
                arrivals[name] = round(1000 * (monotonic() - start[0]), 2)
            written = round(1000 * (max(job.result() for job in jobs) - start[0]), 2)
            if trial >= rounds:
                checkpoint = monotonic()
                peer.flush()
                flushes.append(round(1000 * (monotonic() - checkpoint), 2))
            elif trial >= 0:
                samples.append(dict(write_ms=written, arrival_ms=list(arrivals.values())))
    usage = peer.resources(before)
    peer.verify(local, paths)
    diagnostics = peer.diagnostics.read_text()
    sys.stderr.write(diagnostics)
    return dict(ready_s=elapsed, samples=samples, extra_flush_ms=flushes, usage=usage,
                diagnostics=sum(line.startswith("fileroach:") for line in diagnostics.splitlines()))


def sibling_traffic(peer, local, paths, rounds, elapsed):
    unrelated = local / "external"
    unrelated.mkdir()
    files = [unrelated / str(i) for i in range(200)]
    for f in files:
        f.write_bytes(b"initial")
    sleep(.75)
    before = peer.mark_resources()
    sleep(3)
    idle = peer.resources(before)
    before = peer.mark_resources()
    start = monotonic()
    for i in range(rounds):
        for f in files:
            f.write_bytes(bytes([i % 256]))
        sleep(max(0, start + (i + 1) * .05 - monotonic()))
    sleep(1)
    seconds = monotonic() - start
    traffic = peer.resources(before)
    peer.flush()
    peer.verify(local, paths)
    changes = sum('"type":"change"' in line for line in peer.log.read_text().splitlines())
    assert not changes
    return dict(ready_s=elapsed, idle=idle, traffic=traffic, files=len(files), passes=rounds,
                elapsed_s=round(seconds, 3), changes=changes)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mac", type=Path)
    parser.add_argument("linux", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--roots", type=int, default=1)
    parser.add_argument("--active-roots", type=int,
                        help="edit a rotating subset of roots, or 0 to write only outside the synced roots")
    parser.add_argument("--rounds", type=int, default=20)
    parser.add_argument("--history", choices=("both", "off"), default="both")
    parser.add_argument("--rewrite-kib", type=int, help="overwrite the last 4 KiB of 100 files")
    args = parser.parse_args()
    if not 1 <= args.roots <= 128 or args.rounds < 1:
        parser.error("use 1–128 roots and at least one round")
    active = args.roots if args.active_roots is None else args.active_roots
    if not 0 <= active <= args.roots:
        parser.error("active roots must be between 0 and the number of roots")
    if args.rewrite_kib is not None and (args.roots != 1 or active != 1 or args.rewrite_kib < 4):
        parser.error("rewrites require one active root and files of at least 4 KiB")
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", args.ssh_host]
    remote = subprocess.check_output([*ssh, 'mktemp -d "$HOME/.fr-parallel.XXXXXXXX"'], text=True).strip()
    if not re.fullmatch(r"/[./_a-zA-Z0-9-]+/\.fr-parallel\.[a-zA-Z0-9]{8}", remote):
        raise ValueError("unexpected guest directory")
    try:
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            local = work / "tree"
            roots = [f"r{i}" for i in range(args.roots)]
            paths = [f"{root}/{i}" for root in roots for i in range(100)]
            for root in roots:
                (local / root).mkdir(parents=True)
            for path in paths:
                (local / path).write_bytes(path.encode().ljust((args.rewrite_kib or 1) * 1024, b"."))
            subprocess.run([*ssh, f"cat > {remote}/fr && chmod 700 {remote}/fr"],
                           input=args.linux.read_bytes(), check=True)
            # BSD tar can synthesize AppleDouble files for macOS extended attributes.
            with subprocess.Popen(["tar", "--no-xattrs", "-cf", "-", "-C", tmp, "tree"],
                                  env=os.environ | {"COPYFILE_DISABLE": "1"}, stdout=subprocess.PIPE) as tar:
                subprocess.run([*ssh, f"tar -xf - -C {remote}"], stdin=tar.stdout, check=True)
                if tar.wait():
                    raise RuntimeError("fixture copy failed")
            with closing(NativeSession(args.mac.resolve(), ssh, ssh, remote + "/fr", remote + "/tree",
                                       local, work, history=args.history, subroots=roots)) as peer:
                result = measure(peer, local, roots, paths, args.rounds, args.rewrite_kib, active)
            print(json.dumps(dict(roots=args.roots, active_roots=active, history=args.history, rewrite_kib=args.rewrite_kib,
                                  **result)))
    finally:
        subprocess.run([*ssh, "python3 -c " + shlex.quote(f"import shutil; shutil.rmtree({remote!r})")],
                       check=True)


if __name__ == "__main__":
    main()
