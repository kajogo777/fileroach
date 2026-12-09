"""Measure a warm 10,000-file workspace against an OrbStack VM."""

import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import tempfile
import time

from fileroach_runner import fileroach_sync


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host_binary", type=Path)
    parser.add_argument("linux_binary", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--seconds", type=int, default=1800)
    parser.add_argument("--files", type=int, default=10000)
    args = parser.parse_args()
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]

    def remote(command, **kwargs):
        return subprocess.run(ssh + [command], check=True, timeout=30, **kwargs)

    root = remote("mktemp -d /tmp/fileroach-idle.XXXXXXXX", capture_output=True, text=True).stdout.strip()
    assert root.removeprefix("/tmp/fileroach-idle.").isalnum()
    base = shlex.quote(root)
    with tempfile.TemporaryDirectory(prefix="fileroach-idle.") as tmp:
        local = Path(tmp) / "local"
        local.mkdir()
        for i in range(args.files):
            directory = local / f"dir-{i // 100:03}"
            if i % 100 == 0:
                directory.mkdir()
            directory.joinpath(f"{i % 100:03}.txt").write_bytes(i.to_bytes(4, "big") * 2560)
        remote(f"cat > {base}/fileroach && chmod 700 {base}/fileroach && mkdir {base}/work",
               input=args.linux_binary.read_bytes())
        with subprocess.Popen(["tar", "--no-xattrs", "--no-mac-metadata", "-cf", "-", "-C", str(local), "."],
                              env=os.environ | {"COPYFILE_DISABLE": "1"}, stdout=subprocess.PIPE) as tar:
            remote(f"tar -xf - -C {base}/work", stdin=tar.stdout)
            tar.stdout.close()
            assert tar.wait() == 0
        assert int(remote(f"find {base}/work -type f | wc -l", capture_output=True, text=True).stdout) == args.files
        log = Path(tmp) / "sync"
        with log.open("wb") as out:
            sync = subprocess.Popen(fileroach_sync(args.host_binary.resolve(), local, "--json", "--exec", "--", *ssh,
                                     f"echo $$ > {base}/pid; exec {base}/fileroach agent --stdio --root {base}/work"),
                                    env=os.environ | {"FILEROACH_STATE_DIR": str(Path(tmp)/"state")},
                                    stdout=out, stderr=out)
        try:
            connected = time.monotonic()
            deadline = connected + 120
            peak_rss = 0
            while '"type":"ready"' not in log.read_text():
                if time.monotonic() > deadline or sync.poll() is not None:
                    raise RuntimeError(log.read_text())
                rss = subprocess.check_output(["ps", "-p", str(sync.pid), "-o", "rss="], text=True)
                peak_rss = max(peak_rss, int(rss or 0) * 1024)
                time.sleep(.02)
            ready_seconds = time.monotonic() - connected

            def sample():
                host = subprocess.check_output(["ps", "-p", str(sync.pid), "-o", "time=,rss="], text=True).split()
                clock = 0
                for part in host[0].split(":"):
                    clock = clock * 60 + float(part)
                node = remote(f'pid=$(cat {base}/pid); awk \'{{print $14+$15, $24}}\' /proc/$pid/stat; getconf CLK_TCK; getconf PAGE_SIZE; awk \'/VmHWM/ {{print $2}}\' /proc/$pid/status',
                              capture_output=True, text=True).stdout.split()
                return {"host_cpu_seconds": clock, "host_rss_bytes": int(host[1]) * 1024,
                        "guest_cpu_seconds": int(node[0]) / int(node[2]),
                        "guest_rss_bytes": int(node[1]) * int(node[3]),
                        "guest_peak_rss_bytes": int(node[4]) * 1024}

            start = time.monotonic()
            baseline = sample()
            metadata = sum(path.stat().st_size for path in Path(tmp, "state").glob("*.redb"))
            print(json.dumps({"phase": "start", "files": args.files,
                              "ready_seconds": ready_seconds, "host_peak_sampled_rss_bytes": max(peak_rss, baseline["host_rss_bytes"]),
                              "metadata_bytes": metadata, **baseline}), flush=True)
            rows = [baseline]
            for at in range(60, args.seconds, 60):
                time.sleep(max(0, start + at - time.monotonic()))
                rows.append(sample())
            time.sleep(max(0, start + args.seconds - time.monotonic()))
            rows.append(sample())
            elapsed = time.monotonic() - start
            print(json.dumps({"phase": "result", "seconds": elapsed, "files": args.files, "samples": rows,
                              "host_cpu_percent": 100 * (rows[-1]["host_cpu_seconds"] - baseline["host_cpu_seconds"]) / elapsed,
                              "guest_cpu_percent": 100 * (rows[-1]["guest_cpu_seconds"] - baseline["guest_cpu_seconds"]) / elapsed}),
                  flush=True)
        finally:
            sync.terminate()
            try:
                sync.wait(timeout=10)
            except subprocess.TimeoutExpired:
                sync.kill()
                sync.wait()
            remote(f"rm -rf {base}")


if __name__ == "__main__":
    run()
