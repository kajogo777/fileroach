"""Measure Fileroach endpoint cost and edit latency during seed and burst workloads."""

import argparse
from contextlib import contextmanager, nullcontext
import hashlib
import json
import os
from pathlib import Path
import random
import re
import select
import shlex
import subprocess
import sys
import tempfile
import threading
import time

from local_latency import summary

from fileroach_runner import fileroach_flush, fileroach_sync


GUEST = """
import hashlib, json, os, sys, time
from pathlib import Path

root, pid_file = map(Path, sys.argv[1:])

def present(name, suffix):
    try:
        with (root / name).open('rb') as file:
            if suffix is None:
                return True
            file.seek(-len(suffix), 2)
            return file.read() == suffix
    except OSError:
        return False

def resources(reset=False):
    proc = Path('/proc') / pid_file.read_text().strip()
    if reset:
        (proc / 'clear_refs').write_text('5')
    fields = (proc / 'stat').read_text().rsplit(')', 1)[1].split()
    io = dict((key, int(value)) for key, value in
              (line.split(':') for line in (proc / 'io').read_text().splitlines()))
    memory = {line.split(':')[0]: int(line.split()[1]) * 1024
              for line in (proc / 'status').read_text().splitlines()
              if line.startswith(('VmRSS:', 'VmHWM:'))}
    return dict(cpu_seconds=(int(fields[11]) + int(fields[12])) / os.sysconf('SC_CLK_TCK'),
                rss_bytes=memory['VmRSS'], peak_rss_bytes=memory['VmHWM'], read_chars=io['rchar'],
                write_chars=io['wchar'], storage_read_bytes=io['read_bytes'],
                storage_write_bytes=io['write_bytes'])

print('ready', flush=True)
for line in sys.stdin:
    op, payload = json.loads(line)
    if op == 'observe':
        pending = {label: (set(paths), suffix.encode() if suffix is not None else None)
                   for label, (paths, suffix) in payload.items()}
        until = time.monotonic() + 120
        while pending and time.monotonic() < until:
            for label, (paths, suffix) in list(pending.items()):
                paths.difference_update(name for name in list(paths) if present(name, suffix))
                if not paths:
                    print(json.dumps(label), flush=True)
                    del pending[label]
            if pending:
                time.sleep(.001)
        if pending:
            print(json.dumps({'missing': {label: len(paths) for label, (paths, _) in pending.items()}}), flush=True)
    elif op == 'resources':
        print(json.dumps(resources(reset=payload)), flush=True)
    elif op == 'first-seed-file':
        deadline = time.monotonic() + 120
        while not next(root.glob('d*/*.txt'), None) and time.monotonic() < deadline:
            time.sleep(.002)
        print(json.dumps('seed-start' if time.monotonic() < deadline else 'no seed'), flush=True)
    elif op == 'verify':
        digest = hashlib.sha256()
        for name in payload:
            digest.update((root / name).read_bytes())
        print(json.dumps(digest.hexdigest()), flush=True)
"""


def host_sample(pid):
    fields = subprocess.check_output(["ps", "-p", str(pid), "-o", "time=,rss="], text=True).split()
    cpu = 0.0
    for part in fields[0].split(":"):
        cpu = cpu * 60 + float(part)
    return {"cpu_seconds": cpu, "rss_bytes": int(fields[1]) * 1024}


class Session:
    def __init__(self, host, ssh, transport, guest_binary, remote, local, work):
        self.host = host
        self.local = local
        self.env = os.environ | {"FILEROACH_STATE_DIR": str(work / "state")}
        self.log = work / "events"
        root, pid_file = shlex.quote(remote), shlex.quote(f"{remote}.pid")
        self.monitor = subprocess.Popen(
            [*ssh, f"python3 -u -c {shlex.quote(GUEST)} {root} {pid_file}"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
        )
        try:
            assert self.receive() == b"ready\n"
            with self.log.open("wb") as out:
                self.started = time.monotonic()
                self.process = subprocess.Popen(
                    fileroach_sync(host, local, "--json", "--exec", "--", *transport,
                     f"echo $$ > {pid_file}; exec {guest_binary} agent --stdio --root {root}"),
                    stdout=out, stderr=out, env=self.env,
                )
        except BaseException:
            self.close_monitor()
            raise
        self.stop_sampling = threading.Event()
        self.host_samples = []
        self.ready_at = None
        self.sampler = threading.Thread(target=self.sample_host)
        self.sampler.start()

    def flush(self):
        subprocess.run(fileroach_flush(self.host, self.local), env=self.env,
                       check=True, capture_output=True, timeout=30)

    def sample_host(self):
        with self.log.open("rb") as events:
            tail = b""
            while not self.stop_sampling.is_set() and self.process.poll() is None:
                if self.ready_at is None:
                    tail += events.read()
                    if b'"type":"ready"' in tail:
                        self.ready_at = time.monotonic()
                    tail = tail[-16:]
                try:
                    self.host_samples.append(host_sample(self.process.pid))
                except subprocess.CalledProcessError:
                    return
                self.stop_sampling.wait(.025)

    def send(self, op, value=None):
        remaining = memoryview((json.dumps([op, value]) + "\n").encode())
        while remaining:
            remaining = remaining[self.monitor.stdin.write(remaining):]

    def receive(self):
        if not select.select([self.monitor.stdout], [], [], 125)[0]:
            raise TimeoutError("guest monitor did not respond")
        line = self.monitor.stdout.readline()
        if not line:
            raise RuntimeError("guest monitor closed")
        return line

    def event(self, expected):
        label = json.loads(self.receive())
        if label != expected:
            raise RuntimeError(f"expected {expected}, got {label}\n{self.log.read_text()[-2000:]}")
        return time.monotonic()

    def ready(self):
        deadline = self.started + 120
        while self.ready_at is None:
            if self.process.poll() is not None or time.monotonic() >= deadline:
                raise RuntimeError(self.log.read_text()[-3000:])
            time.sleep(.005)
        return self.ready_at

    def resources(self, start=None):
        self.send("resources")
        guest = json.loads(self.receive())
        host = host_sample(self.process.pid)
        host_before, guest_before, offset = start if start else ({}, {}, 0)
        host_peak = max(host_before.get("rss_bytes", 0), host["rss_bytes"],
                        max((sample["rss_bytes"] for sample in self.host_samples[offset:]), default=0))
        measured = {"host": {"cpu_seconds": round(host["cpu_seconds"] - host_before.get("cpu_seconds", 0), 4),
                             "peak_sampled_rss_bytes": host_peak},
                    "guest": {key: value if key.endswith("rss_bytes") else
                              round(value - guest_before.get(key, 0), 4) for key, value in guest.items()}}
        if start:
            measured["host"]["start_rss_bytes"] = host_before["rss_bytes"]
            measured["guest"]["start_rss_bytes"] = guest_before["rss_bytes"]
        return measured

    def mark_resources(self):
        self.send("resources", True)
        return host_sample(self.process.pid), json.loads(self.receive()), len(self.host_samples)

    def verify(self, local, paths):
        digest = hashlib.sha256()
        for name in paths:
            digest.update((local / name).read_bytes())
        self.send("verify", paths)
        assert json.loads(self.receive()) == digest.hexdigest()

    def close_monitor(self):
        self.monitor.stdin.close()
        wait_for(self.monitor)

    def close(self):
        self.stop_sampling.set()
        self.sampler.join()
        self.process.terminate()
        wait_for(self.process)
        self.close_monitor()


def wait_for(process):
    try:
        process.wait(timeout=10)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def append(file, marker):
    with file.open("ab") as out:
        out.write(marker.encode())


def edit_probe(target, marker):
    staged = target.parent.parent / "probe-save"
    staged.write_text(marker)
    started = time.monotonic()
    staged.replace(target)
    return started


def seed(session, local, paths, loaded, trial, empty_peer):
    probe = "interactive.txt"
    gate = None
    if empty_peer:
        session.send("first-seed-file")
        gate = session.event("seed-start")
    elif loaded:
        session.send("observe", {"seed-start": ([paths[0]], None)})
        gate = session.event("seed-start")
    if loaded:
        marker = f"seed-probe-{trial}".ljust(4096, "!")
        session.send("observe", {"probe": ([probe], marker)})
        issued = edit_probe(local / probe, marker)
        arrival = session.event("probe")
    ready = session.ready()
    resources = session.resources()
    session.verify(local, [*paths, probe])
    return dict(case="seed_with_edit" if loaded else "seed", trial=trial,
                ready_seconds=ready - session.started,
                seed_started_seconds=gate - session.started if gate is not None else None,
                foreground_ms=(arrival - issued) * 1000 if loaded else None,
                probe_issued_before_ready=issued < ready if loaded else None,
                probe_arrived_before_ready=arrival < ready if loaded else None, resources=resources)


def wait_for_durable_batch(session, offset, expected):
    with session.log.open("rb") as events:
        events.seek(offset)
        deadline = time.monotonic() + 30
        while expected:
            position = events.tell()
            line = events.readline()
            if not line.endswith(b"\n"):
                events.seek(position)
                if session.process.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(f"missing {len(expected)} durable change events")
                time.sleep(.001)
                continue
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            if event.get("type") == "change":
                change = event["change"]
                size = ((change["after"] or {}).get("File") or {}).get("size")
                name = change["path"]
                if change["action"] == "send" and name in expected and size == expected[name]:
                    del expected[name]
        return time.monotonic()


def warm(session, local, paths, trials, singles, measure_durable, measure_flush):
    session.ready()
    probe = "interactive.txt"
    rng = random.Random(42)
    baseline = []
    first = session.mark_resources()
    for index in range(singles):
        suffix = f"isolated-{index}".ljust(4096, "!")
        session.send("observe", {"probe": ([probe], suffix)})
        started = edit_probe(local / probe, suffix)
        baseline.append((session.event("probe") - started) * 1000)
        time.sleep(.025)
    isolated_resources = session.resources(first)

    def bursts(loaded):
        durations = []
        durable = []
        flushed = []
        foreground = []
        first = session.mark_resources()
        for index in range(trials):
            chosen = rng.sample(paths, 100)
            suffix = f"burst-{int(loaded)}-{index}".ljust(4096, "!")
            probe_suffix = f"during-burst-{index}".ljust(4096, "!")
            checks = {"burst": (chosen, suffix)}
            if loaded:
                checks["probe"] = ([probe], probe_suffix)
            if measure_durable:
                expected = {name: (local / name).stat().st_size + len(suffix) for name in chosen}
                offset = session.log.stat().st_size
            session.send("observe", checks)
            started = time.monotonic()
            for name in chosen:
                append(local / name, suffix)
            overlapping = False
            if loaded:
                time.sleep(.005)
                overlapping = not select.select([session.monitor.stdout], [], [], 0)[0]
                issued = edit_probe(local / probe, probe_suffix)
            arrivals = {}
            for _ in checks:
                label = json.loads(session.receive())
                if not isinstance(label, str) or label not in checks or label in arrivals:
                    raise RuntimeError(f"guest missed edits {label}")
                arrivals[label] = time.monotonic()
            durations.append((arrivals["burst"] - started) * 1000)
            if overlapping:
                foreground.append((arrivals["probe"] - issued) * 1000)
            if measure_durable:
                durable.append((wait_for_durable_batch(session, offset, expected) - started) * 1000)
            if measure_flush:
                session.flush()
                flushed.append((time.monotonic() - started) * 1000)
            time.sleep(.025)
        result = {"arrival": summary(durations), "resources": session.resources(first),
                  "overlapping_probes": summary(foreground) if foreground else None}
        if measure_durable:
            result["durable"] = summary(durable)
        if measure_flush:
            result["flush"] = summary(flushed)
        return result

    burst_only = bursts(False)
    with_probe = bursts(True)
    session.verify(local, [*paths, probe])
    return dict(case="burst", isolated=summary(baseline), isolated_resources=isolated_resources,
                burst_only=burst_only, burst_with_probe=with_probe)


def bulk_upload(session, local, mib):
    session.ready()
    name = "artifact.bin"
    stage = local.parent / "artifact-stage"
    random_bytes = random.Random(420)
    suffix = "fileroach-bulk-workload\n"
    with stage.open("wb") as output:
        for _ in range(mib):
            output.write(random_bytes.randbytes(1024 * 1024))
        output.write(suffix.encode())
    size = stage.stat().st_size
    resources = session.mark_resources()
    session.send("observe", {"bulk": ([name], suffix)})
    started = time.monotonic()
    stage.replace(local / name)
    visible = session.event("bulk")
    usage = session.resources(resources)
    session.verify(local, [name])
    return dict(case="bulk", bytes=size, arrival_seconds=visible - started,
                mbps=size * 8 / (visible - started) / 1e6, resources=usage, verified=True)


@contextmanager
def ext4_fixture(remote, mountpoint, files):
    # Benchmark only. Create and format our own sparse image on the guest's
    # disk-backed filesystem, then mount it as the workspace root.
    prefix = "/var/tmp/fileroach-workload-ext4."
    disk = remote(f"mktemp {prefix}XXXXXXXX", capture_output=True, text=True).stdout.strip()
    assert disk.startswith(prefix) and disk.removeprefix(prefix).isalnum()
    size = max(512, (files * 32768 + 2**20 - 1) // 2**20)
    try:
        remote(f"truncate -s {size}M {disk} && "
               f"mkfs.ext4 -q -F -E lazy_itable_init=0,lazy_journal_init=0 {disk} && "
               f"sudo -n mount -o loop,nosuid,nodev {disk} {mountpoint}")
        remote(f'sudo -n rmdir {mountpoint}/lost+found && '
               f'sudo -n chown "$(id -u):$(id -g)" {mountpoint}')
        yield
    finally:
        remote(f"if mountpoint -q {mountpoint}; then sudo -n umount {mountpoint} || exit 1; fi; "
               f"rm -f {disk}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host_binary", type=Path)
    parser.add_argument("guest_binary", type=Path)
    parser.add_argument("ssh_host")
    parser.add_argument("--seed-trials", type=int, default=6)
    parser.add_argument("--files", type=int, default=20000)
    parser.add_argument("--skip-warm", action="store_true")
    parser.add_argument("--empty-seed", action="store_true", help="seed a completely empty peer")
    storage = parser.add_mutually_exclusive_group()
    storage.add_argument("--ext4-volume", action="store_true",
                         help="mount a disposable disk-backed ext4 image on the guest using sudo")
    storage.add_argument("--disk-backed", action="store_true",
                         help="use the guest's home filesystem instead of /tmp")
    parser.add_argument("--bursts", type=int, default=20)
    parser.add_argument("--bulk-mib", type=int, default=0, help="also send a verified synthetic bulk file")
    parser.add_argument("--isolated-edits", type=int, default=60)
    parser.add_argument("--durable-bursts", action="store_true",
                        help="also time the durable change events for each burst")
    parser.add_argument("--flush-bursts", action="store_true",
                        help="also time the explicit shared-checkpoint barrier after each burst")
    parser.add_argument("--rtt-ms", type=float, default=0)
    parser.add_argument("--mbps", type=float, default=0)
    args = parser.parse_args()
    if args.ext4_volume and not (args.empty_seed and args.skip_warm):
        parser.error("--ext4-volume requires --empty-seed --skip-warm")
    if args.seed_trials < 0 or (args.skip_warm and args.seed_trials == 0):
        parser.error("select at least one workload")
    if args.bulk_mib < 0:
        parser.error("--bulk-mib must be nonnegative")
    if args.files < 1 or (not args.skip_warm and min(args.files // 100, args.bursts, args.isolated_edits) < 1):
        parser.error("warm runs require 100 files and positive sample counts")
    if args.rtt_ms < 0 or args.mbps < 0 or (args.rtt_ms and not args.mbps):
        parser.error("shaping requires nonnegative RTT and positive bandwidth")
    host = args.host_binary.resolve(strict=True)
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", args.ssh_host]
    transport = ssh
    if args.mbps:
        transport = [sys.executable, str(Path(__file__).with_name("shape.py").resolve()),
                     "--rtt-ms", str(args.rtt_ms), "--mbps", str(args.mbps), "--", *ssh]

    def remote(command, **kwargs):
        return subprocess.run([*ssh, command], check=True, timeout=90, **kwargs)

    location = '"$HOME/.fileroach-workload.XXXXXXXX"' if args.disk_backed else '/tmp/fileroach-workload.XXXXXXXX'
    guest = remote(f"mktemp -d {location}", capture_output=True, text=True).stdout.strip()
    assert re.fullmatch(r"/[./_a-zA-Z0-9-]+/\.?fileroach-workload\.[a-zA-Z0-9]{8}", guest)
    try:
        if args.disk_backed:
            filesystem = remote(f"stat -f -c %T {guest}", capture_output=True, text=True).stdout.strip()
            if filesystem in ("tmpfs", "ramfs"):
                raise RuntimeError(f"the benchmark needs a disk-backed peer, got {filesystem}")
        remote(f"cat > {guest}/fileroach && chmod 700 {guest}/fileroach", input=args.guest_binary.read_bytes())
        with tempfile.TemporaryDirectory(prefix="fileroach-workload.") as temp:
            base = Path(temp)
            local = base / "local"
            local.mkdir()
            paths = []
            rng = random.Random(6971)
            for i in range(args.files):
                target = local / f"d{i // 100:03}" / f"f{i:05}.txt"
                if i % 100 == 0:
                    target.parent.mkdir()
                target.write_bytes(rng.randbytes(10240))
                paths.append(str(target.relative_to(local)))

            @contextmanager
            def session(name, preseed=False):
                (local / "interactive.txt").write_text("probe\n")
                peer = f"{guest}/{name}"
                if args.empty_seed and not preseed:
                    remote(f"mkdir {peer}")
                else:
                    remote(f"mkdir {peer}; printf 'probe\\n' > {peer}/interactive.txt")
                if preseed:
                    with subprocess.Popen(["tar", "--no-xattrs", "--no-mac-metadata", "--exclude=.fileroach", "--exclude=.bento", "--exclude=fileroach.toml",
                                           "-cf", "-", "-C", str(local), "."], stdout=subprocess.PIPE) as archive:
                        remote(f"tar -xf - -C {peer}", stdin=archive.stdout)
                        assert archive.wait() == 0
                work = base / name
                work.mkdir()
                volume = ext4_fixture(remote, peer, args.files) if args.ext4_volume else nullcontext()
                with volume:
                    active = Session(host, ssh, transport, f"{guest}/fileroach", peer, local, work)
                    try:
                        yield active
                    finally:
                        active.close()
                if args.ext4_volume:
                    remote(f"rmdir {peer}")
                else:
                    remote(f"rm -rf {peer}")

            for trial in range(args.seed_trials):
                for loaded in (False,) if args.empty_seed else (False, True):
                    with session(f"seed-{int(loaded)}-{trial}") as active:
                        print(json.dumps(seed(active, local, paths, loaded, trial, args.empty_seed)),
                              flush=True)
            if not args.skip_warm:
                with session("warm", preseed=True) as active:
                    print(json.dumps(warm(active, local, paths, args.bursts, args.isolated_edits,
                                          args.durable_bursts, args.flush_bursts)), flush=True)
                    if args.bulk_mib:
                        print(json.dumps(bulk_upload(active, local, args.bulk_mib)), flush=True)
    finally:
        remote(f"rm -rf --one-file-system {guest}")


if __name__ == "__main__":
    main()
