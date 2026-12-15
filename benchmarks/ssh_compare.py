import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import nullcontext
import hashlib
import json
import math
import os
from pathlib import Path
import random
import re
import select
import shlex
import shutil
import statistics
import subprocess
import time
import tempfile
import sys
from syncthing_fixture import stop_syncthing_guest, syncthing_pair
from seed_resources import SeedResources

from fileroach_runner import fileroach_sync
from native_workloads import NativeSession

parser = argparse.ArgumentParser(description="Benchmark sync against one SSH-accessible guest.")
parser.add_argument("fileroach", type=Path)
parser.add_argument("linux_agent", type=Path)
parser.add_argument("ssh_host")
parser.add_argument("--tomo", type=Path)
parser.add_argument("--mutagen", type=Path)
parser.add_argument("--synx", type=Path)
parser.add_argument("--synx-agent", type=Path)
parser.add_argument("--syncthing", type=Path)
parser.add_argument("--syncthing-agent", type=Path)
parser.add_argument("--syncthing-host")
parser.add_argument("--syncthing-watch-delay", type=float, default=0.1)
parser.add_argument("--rsync", type=Path)
parser.add_argument("--rsync-agent-command")
parser.add_argument("--rsync-fsync", action="store_true", help="flush each rsync file on the receiver")
parser.add_argument("--rsync-warm", action="store_true", help="invoke rsync after each edit or burst")
parser.add_argument("--native", action="store_true", help="run Fileroach over its encrypted TCP peer route")
parser.add_argument("--history", choices=("off", "sender", "receiver", "both"), default="off",
                    help="enable native Fileroach history on the selected benchmark peers")
parser.add_argument("--native-flush", action="store_true",
                    help="time native checkpoint completion after each warm edit or burst")
parser.add_argument("--receiver-cpu", action="store_true",
                    help="sample warm native receiver CPU time via Linux procfs")
parser.add_argument("--skip-fileroach", action="store_true")
parser.add_argument("--iterations", type=int, default=1000)
parser.add_argument("--burst-runs", type=int, default=10)
parser.add_argument("--spacing-ms", type=float, help="minimum pause after each observed edit")
parser.add_argument("--hot-file", action="store_true", help="rewrite the last 4 KiB of the same file for isolated saves")
parser.add_argument("--editor-saves", choices=("pairs", "mixed", "cadence"),
                    help="time atomic save pairs, mixed edits, or edits at different pauses")
parser.add_argument("--editor-seed", type=int, default=6502, help="random order for mixed and cadence runs")
parser.add_argument("--seed-runs", type=int, default=3)
parser.add_argument("--seed-only", action="store_true", help="run the empty-target seed comparison only")
parser.add_argument("--seed-resources", action="store_true", help="sample native endpoint processes during seeds")
parser.add_argument("--disk-backed", action="store_true", help="use the guest's home filesystem instead of /tmp")
parser.add_argument("--seed-files", type=int, default=20000)
parser.add_argument("--files", type=int, default=20000)
parser.add_argument("--rtt-ms", type=float, default=0)
parser.add_argument("--mbps", type=float, default=0)
parser.add_argument("--jitter-ms", type=float, default=0)
parser.add_argument("--work-dir", type=Path, required=True)
parser.add_argument("--keep-fixtures", action="store_true")
parser.add_argument("--receiver-strace", type=Path, help="trace warm receiver disk syscalls with a guest strace binary")
parser.add_argument("--tomo-agent", type=Path, help="matching Tomo guest binary for receiver tracing")
options = parser.parse_args()
if options.editor_saves and (
        options.files < 13 or options.iterations < 1 or options.seed_runs or options.seed_only
        or options.receiver_cpu or options.native_flush or options.hot_file or options.spacing_ms is not None
        or options.rsync or (not options.native and not options.skip_fileroach)):
    parser.error("editor saves need live sync, --seed-runs 0, at least 13 files and no other edit modes")
if options.history != "off" and (not options.native or options.skip_fileroach):
    parser.error("--history requires native Fileroach")
if (options.native_flush or options.receiver_cpu) and (
        not options.native or options.skip_fileroach or options.seed_only):
    parser.error("checkpoint and receiver CPU timing require a native warm run")
if options.seed_only and options.seed_runs < 1:
    parser.error("--seed-only requires at least one seed run")
if options.rsync_fsync and not options.rsync:
    parser.error("--rsync-fsync requires --rsync")
if options.rsync_warm and not options.rsync:
    parser.error("--rsync-warm requires --rsync")
if options.native and (options.rtt_ms or options.mbps):
    parser.error("--native uses direct TCP rather than the SSH traffic shaper")
if options.receiver_strace and (not options.native or options.seed_runs or not options.tomo_agent or not options.tomo):
    parser.error("receiver tracing requires --native --seed-runs 0 --tomo and --tomo-agent")
if options.tomo_agent and not options.receiver_strace:
    parser.error("--tomo-agent is used only with --receiver-strace")
BASE = options.work_dir.resolve()
BASE.mkdir(parents=True, exist_ok=True)
BASE = Path(tempfile.mkdtemp(prefix="run-", dir=BASE))
SSH_HOST = options.ssh_host
SSH = ['ssh', '-T', '-o', 'BatchMode=yes', '-o', 'StrictHostKeyChecking=yes', SSH_HOST]
FILEROACH_TRANSPORT = SSH
if options.rtt_ms or options.mbps:
    if options.mbps <= 0:
        parser.error("--mbps must be positive for shaped transport")
    FILEROACH_TRANSPORT = [sys.executable, str(Path(__file__).with_name("shape.py").resolve()),
                        "--rtt-ms", str(options.rtt_ms), "--mbps", str(options.mbps),
                        "--jitter-ms", str(options.jitter_ms), "--", *SSH]
COUNT = options.files
SIZE = 10_240
ENV = os.environ | {
    'MUTAGEN_DATA_DIRECTORY': str(BASE / 'mutagen-state'),
    'XDG_CACHE_HOME': str(BASE / 'cache'),
    'FILEROACH_STATE_DIR': str(BASE / 'fileroach-state'),
}
MONITOR = """
import hashlib, json, os, sys, time
os.chdir(sys.argv[1])
windows = open(sys.argv[2], 'w', buffering=1) if len(sys.argv) > 2 else None
print('ready', flush=True)
for raw in sys.stdin:
    op, paths, marker = json.loads(raw)
    if op == 'verify':
        digest = hashlib.sha256()
        for path in paths:
            with open(path, 'rb') as f:
                digest.update(f.read())
        print(digest.hexdigest(), flush=True)
        continue
    marker = marker.encode() if marker is not None else None
    started = time.time_ns()
    pending = set(paths)
    deadline = time.monotonic() + 120
    while pending and time.monotonic() < deadline:
        for path in list(pending):
            try:
                if marker is None:
                    if os.path.getsize(path) == 10240:
                        pending.remove(path)
                else:
                    with open(path, 'rb') as f:
                        f.seek(-len(marker), 2)
                        if f.read() == marker:
                            pending.remove(path)
            except (FileNotFoundError, OSError):
                pass
        if pending:
            time.sleep(.015 if marker is None else .002)
    if windows:
        print(json.dumps({'started_ns': started, 'ended_ns': time.time_ns(),
                          'files': len(paths), 'complete': not pending}), file=windows)
    print('ready' if not pending else f'timeout: {len(pending)} paths missing', flush=True)
"""

def remote(cmd, **kwargs):
    return subprocess.run(SSH + [cmd], check=True, **kwargs)

def receiver_cpu(native):
    pid_file = shlex.quote(native.remote_pid)
    output = remote(f'getconf CLK_TCK && cat "/proc/$(cat {pid_file})/stat"',
                    capture_output=True, text=True).stdout
    ticks, stat = output.split("\n", 1)
    # Fields 14 and 15 are user and kernel ticks. Field 2 can contain spaces.
    fields = stat.rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / int(ticks)

def capture(proc, timeout=125):
    if not select.select([proc.stdout], [], [], timeout)[0]:
        raise TimeoutError('remote monitor stopped responding')
    reply = proc.stdout.readline().decode().strip()
    if not reply:
        raise RuntimeError('monitor exited')
    return reply


def capture_time(proc):
    return capture(proc), time.monotonic()


def fileroach_ready(process, filename):
    deadline = time.monotonic() + 125
    with filename.open('rb') as log:
        while time.monotonic() < deadline:
            position = log.tell()
            line = log.readline()
            if line.endswith(b'\n'):
                if b'"type":"ready"' in line:
                    assert json.loads(line)['conflicts'] == 0, line
                    return time.monotonic()
                continue
            log.seek(position)
            if process.poll() is not None:
                raise RuntimeError('Fileroach exited before durable readiness')
            time.sleep(.005)
    raise TimeoutError('Fileroach did not report durable readiness')

def prepare(name, count):
    path = BASE / name
    path.mkdir()
    digest = hashlib.sha256()
    rng = random.Random(6971)
    files = []
    for i in range(count):
        subdir = path / f'd{i // 100:03}'
        if i % 100 == 0:
            subdir.mkdir()
        file = subdir / f'f{i:05}.txt'
        if options.editor_saves and i < 12:
            data = b'line = "sample"\n' * (8192 if i == 2 else 640)
        else:
            data = rng.randbytes(SIZE)
        file.write_bytes(data)
        digest.update(data)
        files.append(str(file.relative_to(path)))
    return path, files, digest.hexdigest()

def elapsed_ms(start):
    return round((time.monotonic() - start) * 1000, 1)

def summary(values):
    return {'median_ms': round(statistics.median(values), 1),
            'p95_ms': sorted(values)[math.ceil(len(values) * .95) - 1],
            'p99_ms': sorted(values)[math.ceil(len(values) * .99) - 1],
            'samples_ms': values}

def editor_saves(local, paths, monitor, observers):
    """Time visibility of the final saved version. Include retries in the samples."""
    paired = options.editor_saves == "pairs"
    cases = ["inside", "outside"] if paired else [
        "append", "rewrite", "atomic", "larger", "eight", "spaced", "rapid"]
    if options.editor_saves == "cadence":
        # Match the preceding pause across all three edit styles and both tools.
        cases = [f"{style}@{ms}" for style in ("append", "rewrite", "atomic") for ms in (10, 40, 90, 350)]
    samples = {case: [] for case in cases}
    rng = random.Random(options.editor_seed)
    targets = {"rewrite": paths[:1], "larger": paths[2:3], "eight": paths[3:11],
               "rapid": paths[11:12]}
    for i in range(options.iterations):
        if paired:
            order = cases if i % 2 == 0 else cases[::-1]
        else:
            rng.shuffle(cases)
            order = cases
        for label in order:
            case, _, pause_ms = label.partition("@")
            if pause_ms:
                time.sleep(int(pause_ms) / 1000)
            else:
                time.sleep(.25 if paired else .35 if case == "spaced" else rng.uniform(.007, .025))
            chosen = targets.get(case, paths[1:2])
            if not paired:
                # Draw once per case to keep the order reproducible across tools.
                index = rng.randrange(12, len(paths))
                if case == "append":
                    chosen = [paths[index]]
            marker = f"# revision-{i:05d}-{case:<7}\n" if paired else f"# {label:<9} {i:05d}\n"
            if case == "append":
                marker = marker.ljust(4095) + "\n"
            size = 131072 if case == "larger" else SIZE
            payload = (b'line = "sample"\n' * (size // 16))[:-len(marker)] + marker.encode()
            monitor.stdin.write((json.dumps(["wait", chosen, marker]) + "\n").encode())
            monitor.stdin.flush()
            visible = observers.submit(capture_time, monitor)
            for j in range(5 if case == "rapid" else 1):
                start = time.monotonic()
                for name in chosen:
                    path = local / name
                    if case == "append":
                        with path.open("ab") as file:
                            file.write(marker.encode())
                    elif case == "rewrite":
                        path.write_bytes(payload)
                    else:
                        temp = path.with_name(".saving-" + path.name)
                        if paired:
                            parent = path.parent if case == "inside" else local.parent
                            temp = parent / f".tmp-{i}-edit.txt"
                        if case == "rapid" and j < 4:
                            temp.write_bytes(payload[:-len(marker)] + f"# rapid-{i:05d}-{j:02d}\n".encode())
                        else:
                            temp.write_bytes(payload)
                        temp.replace(path)
                if case == "rapid" and j < 4:
                    time.sleep(.02)
            reply, observed = visible.result()
            assert reply == "ready", (case, i, reply)
            samples[label].append(round((observed - start) * 1000, 2))
    return {case: summary(values) for case, values in samples.items()}


def copy_rsync(local, endpoint, log):
    subprocess.run([options.rsync.resolve(), '-a', *(['--fsync'] if options.rsync_fsync else []),
                    '--rsh=' + shlex.join(SSH[:-1]),
                    '--rsync-path=' + options.rsync_agent_command, str(local) + '/',
                    f'{SSH_HOST}:{endpoint}/'], check=True, stdout=log, stderr=log, timeout=90)

def traced_receiver(tool, root, endpoint):
    trace = f"{endpoint}.trace"
    remote(f"mkdir {shlex.quote(trace)}")
    if tool == "fileroach":
        executable, wrapper = f"{root}/fileroach", f"{endpoint}.receiver"
    else:
        architecture = remote("uname -m", capture_output=True, text=True).stdout.strip()
        version = subprocess.check_output([options.tomo.resolve(), "--version"], text=True).split()[-1]
        assert architecture in ("aarch64", "x86_64") and re.fullmatch(r"\d+\.\d+\.\d+", version)
        binary_dir = f"{endpoint}/.tomo/bin"
        remote(f"mkdir -p {shlex.quote(binary_dir)}")
        executable = f"{root}/tomo-agent"
        wrapper = f"{binary_dir}/tomo-{version}-{architecture}-unknown-linux-musl"
    tracer = shlex.join([f"{root}/strace", "--kill-on-exit", "--seccomp-bpf", "-ff", "-ttt", "-T", "-y",
                         "-e", "trace=fsync,fdatasync,syncfs,rename,renameat,renameat2,link,linkat,unlink,unlinkat",
                         "-o", f"{trace}/syscalls", executable])
    script = "#!/bin/sh\n"
    if tool == "fileroach":
        script += f'if test "$1" != sync; then exec {shlex.quote(executable)} "$@"; fi\n'
    script += f'exec {tracer} "$@"\n'
    remote(f"cat > {shlex.quote(wrapper)} && chmod 700 {shlex.quote(wrapper)}", input=script, text=True)
    return trace, wrapper

def measure(tool, root, count, kind, trial):
    local, paths, checksum = prepare(f'{tool}-{kind}-{trial}', count)
    endpoint = f'{root}/workspace-{tool}-{kind}-{trial}'
    remote(f'mkdir {endpoint}')
    if kind == 'warm':
        tar = subprocess.Popen(['tar', '--no-xattrs', '--no-mac-metadata', '-C', str(local), '-cf', '-', '.'],
                               stdout=subprocess.PIPE, env=os.environ | {'COPYFILE_DISABLE': '1'})
        remote(f'tar -xf - -C {endpoint}', stdin=tar.stdout)
        tar.stdout.close()
        assert tar.wait() == 0
        actual = remote(f"find {endpoint} -type f | wc -l", capture_output=True, text=True)
        assert int(actual.stdout) == count, actual.stdout
    trace = None
    guest_binary = f'{root}/fileroach'
    if options.receiver_strace and tool in ("fileroach", "tomo"):
        trace, guest_binary = traced_receiver(tool, root, endpoint)
    monitor_args = ["python3", "-u", "-c", MONITOR, endpoint]
    if trace is not None:
        monitor_args.append(f"{trace}/windows.jsonl")
    monitor = subprocess.Popen(SSH + [shlex.join(monitor_args)],
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    assert capture(monitor) == 'ready'
    sync = None
    guest_sync = None
    native = None
    if tool == "syncthing":
        guest_host = options.syncthing_host or options.ssh_host.split("@")[-1] + ".orb.local"
        pair = syncthing_pair(options.syncthing.resolve(), SSH, remote, root, local, endpoint,
                              guest_host, options.syncthing_watch_delay, trial)
    session = f'fileroach-benchmark-{os.getpid()}'
    resource_meter = nullcontext()
    if kind == 'seed' and options.seed_resources:
        guest_names = {'tomo': ['tomo', 'tomo-*'], 'mutagen': ['mutagen-agent', 'mutagen']}.get(tool, [tool])
        resource_meter = SeedResources(SSH, getattr(options, tool), guest_names)
    log_path = BASE / f'{tool}-{kind}.log'
    with log_path.open('wb') as log, resource_meter as meter, ThreadPoolExecutor(2) as observers:
        mutagen_created = False
        command_exit = None
        durable_ready = None
        try:
            if kind == 'seed':
                monitor.stdin.write((json.dumps(['wait', paths, None]) + '\n').encode())
                monitor.stdin.flush()
                visible = observers.submit(capture_time, monitor)
            start = time.monotonic()
            if tool == 'fileroach' and options.native:
                work = Path(tempfile.mkdtemp(prefix='native.', dir=BASE))
                native = NativeSession(options.fileroach.resolve(), SSH, SSH,
                                       guest_binary, endpoint, local, work, history=options.history)
                start = native.started
                sync = native.process
            elif tool == 'fileroach':
                sync = subprocess.Popen(fileroach_sync(options.fileroach.resolve(), str(local), *(['--json'] if kind == 'seed' else []), '--exec', '--', *FILEROACH_TRANSPORT,
                                         f'{root}/fileroach agent --stdio --root {endpoint}'),
                                        env=ENV, stdout=log, stderr=log)
                if kind == 'seed':
                    durable_ready = observers.submit(fileroach_ready, sync, log_path)
            elif tool == 'tomo':
                sync = subprocess.Popen([options.tomo.resolve(), 'sync', '--plain',
                                         f'{SSH_HOST}:{endpoint}'], cwd=local, env=ENV,
                                        stdout=log, stderr=log)
            elif tool == 'synx':
                sync = subprocess.Popen([options.synx.resolve(), '--remote-synx', f'{root}/synx', str(local),
                                         f'{SSH_HOST}:{endpoint}'], cwd=local, env=ENV,
                                        stdout=log, stderr=log)
            elif tool == 'rsync':
                if kind == 'seed':
                    copy_rsync(local, endpoint, log)
                    command_exit = elapsed_ms(start)
            elif tool == 'syncthing':
                local_command, remote_command = pair
                guest_sync = subprocess.Popen(remote_command, stdout=log, stderr=log)
                sync = subprocess.Popen(local_command, stdout=log, stderr=log)
            else:
                subprocess.run([options.mutagen.resolve(), 'sync', 'create', '--name', session,
                                '--no-global-configuration', str(local), f'{SSH_HOST}:{endpoint}'],
                               env=ENV, check=True, stdout=log, stderr=log, timeout=90)
                mutagen_created = True
                command_exit = elapsed_ms(start)
            if kind == 'seed':
                reply, observed = visible.result()
                assert reply == 'ready', (tool, reply)
                seed = round((observed - start) * 1000, 1)
            else:
                time.sleep(60 if tool == 'tomo' and not options.editor_saves else 4)
                if sync is not None:
                    assert sync.poll() is None, (tool, sync.returncode)
            monitor.stdin.write((json.dumps(['verify', paths, None]) + '\n').encode())
            monitor.stdin.flush()
            assert capture(monitor) == checksum
            if kind == 'seed':
                result = {'tool': tool, 'seed_ms': seed, 'files': count, 'trial': trial}
                if tool == 'rsync':
                    result['command_exit_ms'] = command_exit
                elif tool == 'mutagen':
                    result['session_create_exit_ms'] = command_exit
                if durable_ready is not None:
                    result['durable_ready_ms'] = round((durable_ready.result() - start) * 1000, 1)
                if meter is not None:
                    result['resources'] = meter.finish()
            elif options.editor_saves:
                time.sleep(2)
                result = dict(tool=tool, files=count, editor_saves=options.editor_saves,
                              seed=options.editor_seed, results=editor_saves(local, paths, monitor, observers))
                if native:
                    result["root_ready"] = native.log.read_bytes().count(b'"type":"root_ready"')
            else:
                time.sleep(2)
                rng = random.Random(42)
                samples = {1: [], 100: []}
                checkpoints = {1: [], 100: []}
                if native and options.receiver_cpu:
                    cpu_start = receiver_cpu(native)
                for n, repetitions in ((1, options.iterations), (100, options.burst_runs)):
                    for i in range(repetitions):
                        pause = rng.uniform(.007, .025)
                        if options.spacing_ms is not None:
                            pause = max(pause, options.spacing_ms / 1000)
                        time.sleep(pause)
                        hot_save = options.hot_file and n == 1
                        chosen = [paths[0]] if hot_save else rng.sample(paths, n)
                        marker = f'\n--sample-{n:03}-{i:05}--'.ljust(4095, ' ') + '\n'
                        monitor.stdin.write((json.dumps(['wait', chosen, marker]) + '\n').encode())
                        monitor.stdin.flush()
                        visible = observers.submit(capture_time, monitor)
                        start = time.monotonic()
                        for chosen_path in chosen:
                            with (local / chosen_path).open('r+b' if hot_save else 'ab') as f:
                                if hot_save:
                                    f.seek(-len(marker), 2)
                                f.write(marker.encode())
                        if tool == 'rsync':
                            copy_rsync(local, endpoint, log)
                        reply, observed = visible.result()
                        assert reply == 'ready', (tool, n, i, reply)
                        samples[n].append(round((observed - start) * 1000, 1))
                        if native and options.native_flush:
                            native.flush()
                            checkpoints[n].append(elapsed_ms(start))
                if native and options.receiver_cpu:
                    cpu_seconds = receiver_cpu(native) - cpu_start
                result = {'tool': tool, 'files': count, 'single': summary(samples[1]),
                          'burst': summary(samples[100])}
                if native and options.native_flush:
                    result.update(single_flush=summary(checkpoints[1]), burst_flush=summary(checkpoints[100]))
                if native and options.receiver_cpu:
                    result["receiver_cpu_seconds"] = round(cpu_seconds, 3)
            if kind == "warm":
                updated = hashlib.sha256()
                for path in paths:
                    updated.update((local / path).read_bytes())
                monitor.stdin.write((json.dumps(['verify', paths, None]) + '\n').encode())
                monitor.stdin.flush()
                assert capture(monitor) == updated.hexdigest()
        finally:
            monitor.stdin.close()
            try:
                monitor.wait(timeout=5)
            except subprocess.TimeoutExpired:
                monitor.kill()
                monitor.wait()
            if native is not None:
                native.close()
            elif sync is not None and sync.poll() is None:
                sync.terminate()
                try:
                    sync.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    sync.kill()
                    sync.wait()
            if trace is not None:
                with (BASE / f"{tool}-receiver.syscalls").open("wb") as output:
                    remote(f"cat {shlex.quote(trace)}/syscalls.*", stdout=output)
                with (BASE / f"{tool}-receiver.windows.jsonl").open("wb") as output:
                    remote(f"cat {shlex.quote(trace)}/windows.jsonl", stdout=output)
            if guest_sync is not None:
                stop_syncthing_guest(remote, f"{root}/syncthing-home-{local.name}")
                if guest_sync.poll() is None:
                    guest_sync.terminate()
                    try:
                        guest_sync.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        guest_sync.kill()
                        guest_sync.wait()
            if tool == 'mutagen':
                try:
                    if mutagen_created:
                        subprocess.run([options.mutagen.resolve(), 'sync', 'terminate', session],
                                       env=ENV, stdout=log, stderr=log, check=True, timeout=15)
                finally:
                    subprocess.run([options.mutagen.resolve(), 'daemon', 'stop'],
                                   env=ENV, stdout=log, stderr=log, check=True, timeout=15)
        if meter is not None:
            meter.teardown()
        if not options.keep_fixtures:
            artifacts = [endpoint]
            if native is not None:
                artifacts.extend(endpoint + suffix for suffix in ('.state', '.toml', '.pid'))
            if tool == 'syncthing':
                artifacts.append(f"{root}/syncthing-home-{local.name}")
                shutil.rmtree(local.parent / f"syncthing-host-{local.name}")
            remote("rm -rf -- " + shlex.join(artifacts), capture_output=True)
            shutil.rmtree(local)
        print(json.dumps(result), flush=True)

print(json.dumps({"host": os.uname().sysname, "machine": os.uname().machine,
                  "fileroach_history": options.history,
                  "files": options.files, "seed_files": options.seed_files, "work_dir": str(BASE),
              "single_iterations": 0 if options.seed_only else options.iterations,
              "transport": "native TCP for Fileroach, direct TCP for Syncthing, SSH otherwise"
                  if options.native else "direct TCP for Syncthing, SSH otherwise",
                  "rsync_warm": options.rsync_warm,
                  "minimum_spacing_ms": options.spacing_ms,
                  "hot_file": options.hot_file,
                  "jitter_ms_per_leg": options.jitter_ms,
                  "additional_rtt_ms": options.rtt_ms, "bandwidth_limit_mbps": options.mbps,
                  "disk_backed": options.disk_backed, "rsync_fsync": options.rsync_fsync}), flush=True)
location = '"$HOME/.fileroach-compare.XXXXXXXX"' if options.disk_backed else '/tmp/fileroach-compare.XXXXXXXX'
root = remote(f'mktemp -d {location}', capture_output=True, text=True).stdout.strip()
assert re.fullmatch(r"/[./_a-zA-Z0-9-]+/\.?fileroach-compare\.[a-zA-Z0-9]{8}", root)
failed = False
try:
    if options.disk_backed:
        filesystem = remote(f"stat -f -c %T {root}", capture_output=True, text=True).stdout.strip()
        if filesystem in ('tmpfs', 'ramfs'):
            raise RuntimeError(f'the benchmark needs a disk-backed peer, got {filesystem}')
    remote(f'cat > {root}/fileroach && chmod 700 {root}/fileroach', input=options.linux_agent.read_bytes())
    if options.receiver_strace:
        for name, file in (("strace", options.receiver_strace), ("tomo-agent", options.tomo_agent)):
            remote(f"cat > {root}/{name} && chmod 700 {root}/{name}", input=file.read_bytes())
    for tool in ("synx", "syncthing"):
        agent = getattr(options, f"{tool}_agent")
        if getattr(options, tool):
            if not agent:
                parser.error(f"--{tool}-agent is required with --{tool}")
            remote(f"cat > {root}/{tool} && chmod 700 {root}/{tool}", input=agent.read_bytes())
    if options.rsync and not options.rsync_agent_command:
        parser.error("--rsync-agent-command is required with --rsync")
    tools = ([] if options.skip_fileroach else ["fileroach"]) + [
        tool for tool in ("tomo", "mutagen", "synx", "syncthing", "rsync") if getattr(options, tool)
    ]
    for trial in range(options.seed_runs):
        if not tools:
            break
        start = trial % len(tools)
        for tool in tools[start:] + tools[:start]:
            try:
                measure(tool, root, options.seed_files, 'seed', trial)
            except Exception as error:
                failed = True
                print(json.dumps({'tool': tool, 'trial': trial, 'error': str(error)}), flush=True)
    for tool in tools:
        try:
            if (tool != 'rsync' or options.rsync_warm) and not options.seed_only:
                measure(tool, root, options.files, 'warm', 0)
        except Exception as error:
            failed = True
            print(json.dumps({"tool": tool, "error": str(error)}), flush=True)
finally:
    remote(f'rm -rf {root}')
    if not options.keep_fixtures and not failed:
        for folder in BASE.iterdir():
            if folder.is_dir():
                shutil.rmtree(folder)
if failed:
    raise SystemExit(1)
