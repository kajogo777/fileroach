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
parser.add_argument("--skip-fileroach", action="store_true")
parser.add_argument("--iterations", type=int, default=1000)
parser.add_argument("--burst-runs", type=int, default=10)
parser.add_argument("--spacing-ms", type=float, help="minimum pause after each observed edit")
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
options = parser.parse_args()
if options.seed_only and options.seed_runs < 1:
    parser.error("--seed-only requires at least one seed run")
if options.rsync_fsync and not options.rsync:
    parser.error("--rsync-fsync requires --rsync")
if options.rsync_warm and not options.rsync:
    parser.error("--rsync-warm requires --rsync")
if options.native and (options.rtt_ms or options.mbps):
    parser.error("--native uses direct TCP rather than the SSH traffic shaper")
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
    print('ready' if not pending else f'timeout: {len(pending)} paths missing', flush=True)
"""

def remote(cmd, **kwargs):
    return subprocess.run(SSH + [cmd], check=True, **kwargs)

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

def copy_rsync(local, endpoint, log):
    subprocess.run([options.rsync.resolve(), '-a', *(['--fsync'] if options.rsync_fsync else []),
                    '--rsh=' + shlex.join(SSH[:-1]),
                    '--rsync-path=' + options.rsync_agent_command, str(local) + '/',
                    f'{SSH_HOST}:{endpoint}/'], check=True, stdout=log, stderr=log, timeout=90)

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
    monitor = subprocess.Popen(SSH + [f'python3 -u -c {shlex.quote(MONITOR)} {endpoint}'],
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
                                       f'{root}/fileroach', endpoint, local, work)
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
                time.sleep(60 if tool == 'tomo' else 4)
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
            else:
                time.sleep(2)
                rng = random.Random(42)
                samples = {1: [], 100: []}
                for n, repetitions in ((1, options.iterations), (100, options.burst_runs)):
                    for i in range(repetitions):
                        pause = rng.uniform(.007, .025)
                        if options.spacing_ms is not None:
                            pause = max(pause, options.spacing_ms / 1000)
                        time.sleep(pause)
                        chosen = rng.sample(paths, n)
                        marker = f'\n--sample-{n:03}-{i:05}--'.ljust(4095, ' ') + '\n'
                        monitor.stdin.write((json.dumps(['wait', chosen, marker]) + '\n').encode())
                        monitor.stdin.flush()
                        visible = observers.submit(capture_time, monitor)
                        start = time.monotonic()
                        for chosen_path in chosen:
                            with (local / chosen_path).open('ab') as f:
                                f.write(marker.encode())
                        if tool == 'rsync':
                            copy_rsync(local, endpoint, log)
                        reply, observed = visible.result()
                        assert reply == 'ready', (tool, n, i, reply)
                        samples[n].append(round((observed - start) * 1000, 1))
                result = {'tool': tool, 'files': count, 'single': summary(samples[1]),
                          'burst': summary(samples[100])}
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
                  "files": options.files, "seed_files": options.seed_files, "work_dir": str(BASE),
              "single_iterations": 0 if options.seed_only else options.iterations,
              "transport": "native TCP for Fileroach, direct TCP for Syncthing, SSH otherwise"
                  if options.native else "direct TCP for Syncthing, SSH otherwise",
                  "rsync_warm": options.rsync_warm,
                  "minimum_spacing_ms": options.spacing_ms,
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
