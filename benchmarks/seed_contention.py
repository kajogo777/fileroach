"""Measure saves on a separate live root while a cold seed shares its receiver volume."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
from pathlib import Path
import random
import re
import subprocess
import tempfile
import time

from local_latency import summary
from native_workloads import NativeSession
from workload_resources import edit_probe, seed

PROBE_PAUSE = .025


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host_binary", type=Path)
    parser.add_argument("guest_binary", type=Path)
    parser.add_argument("ssh_host")
    args = parser.parse_args()
    host = args.host_binary.resolve(strict=True)
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]

    def remote(command, **kwargs):
        return subprocess.check_output([*ssh, command], timeout=45, **kwargs)

    guest = remote('mktemp -d "$HOME/.fileroach-seed-contention.XXXXXXXX"').decode().strip()
    if not re.fullmatch(r"/[./_a-zA-Z0-9-]+/\.fileroach-seed-contention\.[a-zA-Z0-9]{8}", guest):
        raise RuntimeError(f"unexpected temporary directory: {guest!r}")
    try:
        remote(f"cat > {guest}/fileroach && chmod 700 {guest}/fileroach && mkdir {guest}/live {guest}/cold",
               input=args.guest_binary.read_bytes())
        with tempfile.TemporaryDirectory(prefix="fileroach-contention.") as scratch, ExitStack() as stack:
            root = Path(scratch)
            folders = {name: root / name for name in ("live", "cold", "live-state", "cold-state")}
            for directory in folders.values():
                directory.mkdir()
            NativeSession.ssh_carrier = True

            def start(name):
                return NativeSession(host, ssh, ssh, f"{guest}/fileroach", f"{guest}/{name}",
                                     folders[name], folders[f"{name}-state"])

            probe = folders["live"] / "save.txt"
            probe.write_text("initial\n")
            live = start("live")
            stack.callback(live.close)
            live.ready()
            live.flush()
            rng = random.Random(6971)
            paths = []
            for index in range(20_000):
                path = f"d{index // 100:03}/f{index:05}.txt"
                target = folders["cold"] / path
                if index % 100 == 0:
                    target.parent.mkdir()
                target.write_bytes(rng.randbytes(10_240))
                paths.append(path)
            (folders["cold"] / "interactive.txt").write_text("probe\n")

            def save(number):
                body = f"edit {number}\n".ljust(4096, "#")
                live.send("observe", {"save": ([probe.name], body)})
                issued = edit_probe(probe, body)
                return issued, (live.event("save") - issued) * 1000

            unloaded = []
            for index in range(30):
                unloaded.append(save(index)[1])
                time.sleep(PROBE_PAUSE)
            cold = start("cold")
            stack.callback(cold.close)
            with ThreadPoolExecutor(max_workers=1) as worker:
                completion = worker.submit(seed, cold, folders["cold"], paths, False, 0, True)
                overlapped = []
                while cold.ready_at is None and not completion.done():
                    issued, elapsed = save(30 + len(overlapped))
                    if cold.ready_at is None or issued < cold.ready_at:
                        overlapped.append(elapsed)
                    time.sleep(PROBE_PAUSE)
                result = completion.result()
            if len(overlapped) < 15:
                raise RuntimeError(f"only {len(overlapped)} saves overlapped the cold seed")
            live.flush()
            print(json.dumps({"unloaded": summary(unloaded), "during_seed": summary(overlapped),
                              "seed": result, "seed_sha256_verified": True}))
    finally:
        remote(f"rm -rf -- {guest}")


if __name__ == "__main__":
    main()
