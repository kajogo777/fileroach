import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import random
import select
import shlex
import shutil
import statistics
import subprocess
import time
import tempfile
import sys
import socket
import xml.etree.ElementTree as ET

parser = argparse.ArgumentParser(description="Benchmark sync over SSH against one guest.")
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
parser.add_argument("--skip-fileroach", action="store_true")
parser.add_argument("--iterations", type=int, default=1000)
parser.add_argument("--burst-runs", type=int, default=10)
parser.add_argument("--spacing-ms", type=float, help="minimum pause after each observed edit")
parser.add_argument("--seed-runs", type=int, default=3)
parser.add_argument("--seed-files", type=int, default=20000)
parser.add_argument("--files", type=int, default=20000)
parser.add_argument("--rtt-ms", type=float, default=0)
parser.add_argument("--mbps", type=float, default=0)
parser.add_argument("--jitter-ms", type=float, default=0)
parser.add_argument("--work-dir", type=Path, required=True)
parser.add_argument("--keep-fixtures", action="store_true")
options = parser.parse_args()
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

def syncthing_pair(root, local, endpoint, trial):
    host_dir = local.parent / f"syncthing-host-{local.name}"
    guest_dir = f"{root}/syncthing-home-{local.name}"
    host_dir.mkdir()
    remote(f"mkdir {guest_dir}")
    executable = options.syncthing.resolve()
    subprocess.run([executable, "generate", "--home", host_dir, "--no-port-probing"],
                   check=True, capture_output=True)
    remote(f"{root}/syncthing generate --home {guest_dir} --no-port-probing", capture_output=True)
    host_config = host_dir / "config.xml"
    guest_xml = remote(f"cat {guest_dir}/config.xml", capture_output=True).stdout
    host_xml = ET.fromstring(host_config.read_bytes())
    guest_xml = ET.fromstring(guest_xml)

    def identifier(config):
        return config.find("device").attrib["id"]

    local_id = identifier(host_xml)
    guest_id = identifier(guest_xml)
    port = 32000 + ((os.getpid() + trial) % 20000)
    guest_host = options.syncthing_host or options.ssh_host.split("@")[-1] + ".orb.local"
    guest_address = socket.gethostbyname(guest_host)
    folder = "fileroach-comparison"

    def configure(config, own, peer, path, local_listen, peer_address):
        for original in config.findall("folder"):
            config.remove(original)
        device = ET.SubElement(config, "device", {"id": peer, "name": "benchmark-peer",
                                                "compression": "metadata", "introducer": "false"})
        ET.SubElement(device, "address").text = peer_address
        shared = ET.SubElement(config, "folder", {"id": folder, "path": str(path), "type": "sendreceive",
                                                   "rescanIntervalS": "3600", "fsWatcherEnabled": "true",
                                                   "fsWatcherDelayS": str(options.syncthing_watch_delay)})
        ET.SubElement(shared, "filesystemType").text = "basic"
        ET.SubElement(shared, "minDiskFree", {"unit": "MiB"}).text = "100"
        ET.SubElement(shared, "device", {"id": own})
        ET.SubElement(shared, "device", {"id": peer})
        service = config.find("gui")
        service.set("enabled", "false")
        settings = config.find("options")
        for tag in ("globalAnnounceEnabled", "localAnnounceEnabled", "relaysEnabled", "natEnabled", "crashReportingEnabled"):
            value = settings.find(tag)
            if value is None:
                value = ET.SubElement(settings, tag)
            value.text = "false"
        for tag in ("listenAddress", "urAccepted"):
            for value in settings.findall(tag):
                settings.remove(value)
        ET.SubElement(settings, "listenAddress").text = local_listen
        ET.SubElement(settings, "urAccepted").text = "-1"
        minimum = settings.find("minHomeDiskFree")
        if minimum is None:
            minimum = ET.SubElement(settings, "minHomeDiskFree")
        minimum.set("unit", "MiB")
        minimum.text = "100"

    configure(host_xml, local_id, guest_id, local, "tcp://127.0.0.1:0",
              f"tcp://{guest_address}:{port}")
    configure(guest_xml, guest_id, local_id, endpoint, f"tcp://0.0.0.0:{port}",
              "tcp://127.0.0.1:1")
    host_config.write_bytes(ET.tostring(host_xml))
    remote(f"cat > {guest_dir}/config.xml", input=ET.tostring(guest_xml))
    return [executable, "serve", "--no-browser", "--no-restart", "--no-upgrade", "--home", host_dir], (
        SSH + [f"echo $$ > {guest_dir}/pid; exec {root}/syncthing serve --no-browser --no-restart --no-upgrade --home {guest_dir}"]
    )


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
    pair = syncthing_pair(root, local, endpoint, trial) if tool == "syncthing" else None
    session = f'fileroach-benchmark-{os.getpid()}'
    with (BASE / f'{tool}-{kind}.log').open('wb') as log:
        try:
            if kind == 'seed':
                monitor.stdin.write((json.dumps(['wait', paths, None]) + '\n').encode())
                monitor.stdin.flush()
            start = time.monotonic()
            if tool == 'fileroach':
                sync = subprocess.Popen([options.fileroach.resolve(), 'sync', str(local), '--exec', '--', *FILEROACH_TRANSPORT,
                                         f'{root}/fileroach agent --stdio --root {endpoint}'],
                                        env=ENV, stdout=log, stderr=log)
            elif tool == 'tomo':
                sync = subprocess.Popen([options.tomo.resolve(), 'sync', '--plain',
                                         f'{SSH_HOST}:{endpoint}'], cwd=local, env=ENV,
                                        stdout=log, stderr=log)
            elif tool == 'synx':
                sync = subprocess.Popen([options.synx.resolve(), '--remote-synx', f'{root}/synx', str(local),
                                         f'{SSH_HOST}:{endpoint}'], cwd=local, env=ENV,
                                        stdout=log, stderr=log)
            elif tool == 'rsync':
                subprocess.run([options.rsync.resolve(), '-a', '--rsh=' + shlex.join(SSH[:-1]),
                                '--rsync-path=' + options.rsync_agent_command, str(local) + '/',
                                f'{SSH_HOST}:{endpoint}/'], check=True, stdout=log, stderr=log, timeout=90)
            elif tool == 'syncthing':
                local_command, remote_command = pair
                guest_sync = subprocess.Popen(remote_command, stdout=log, stderr=log)
                sync = subprocess.Popen(local_command, stdout=log, stderr=log)
            else:
                subprocess.run([options.mutagen.resolve(), 'sync', 'create', '--name', session,
                                '--no-global-configuration', str(local), f'{SSH_HOST}:{endpoint}'],
                               env=ENV, check=True, stdout=log, stderr=log, timeout=90)
            if kind == 'seed':
                reply = capture(monitor)
                assert reply == 'ready', (tool, reply)
                seed = elapsed_ms(start)
            else:
                time.sleep(60 if tool == 'tomo' else 4)
                if sync is not None:
                    assert sync.poll() is None, (tool, sync.returncode)
            monitor.stdin.write((json.dumps(['verify', paths, None]) + '\n').encode())
            monitor.stdin.flush()
            assert capture(monitor) == checksum
            if kind == 'seed':
                print(json.dumps({'tool': tool, 'seed_ms': seed, 'files': count, 'trial': trial}), flush=True)
                return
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
                    start = time.monotonic()
                    for chosen_path in chosen:
                        with (local / chosen_path).open('ab') as f:
                            f.write(marker.encode())
                    reply = capture(monitor)
                    assert reply == 'ready', (tool, n, i, reply)
                    samples[n].append(elapsed_ms(start))
            print(json.dumps({'tool': tool, 'files': count, 'single': summary(samples[1]),
                              'burst': summary(samples[100])}), flush=True)
        finally:
            monitor.stdin.close()
            try:
                monitor.wait(timeout=5)
            except subprocess.TimeoutExpired:
                monitor.kill()
                monitor.wait()
            if sync is not None and sync.poll() is None:
                sync.terminate()
                try:
                    sync.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    sync.kill()
                    sync.wait()
            if guest_sync is not None and guest_sync.poll() is None:
                guest_sync.terminate()
                try:
                    guest_sync.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    guest_sync.kill()
                    guest_sync.wait()
                remote(f'kill "$(cat {root}/syncthing-home-{local.name}/pid)" 2>/dev/null || true')
            if tool == 'mutagen':
                subprocess.run([options.mutagen.resolve(), 'sync', 'terminate', session],
                               env=ENV, stdout=log, stderr=log, timeout=15)
                subprocess.run([options.mutagen.resolve(), 'daemon', 'stop'],
                               env=ENV, stdout=log, stderr=log, timeout=15)

print(json.dumps({"host": os.uname().sysname, "machine": os.uname().machine,
                  "files": options.files, "seed_files": options.seed_files, "work_dir": str(BASE),
                  "single_iterations": options.iterations, "transport": "SSH",
                  "minimum_spacing_ms": options.spacing_ms,
                  "jitter_ms_per_leg": options.jitter_ms,
                  "additional_rtt_ms": options.rtt_ms, "bandwidth_limit_mbps": options.mbps}), flush=True)
root = remote('mktemp -d /tmp/fileroach-compare.XXXXXXXX', capture_output=True, text=True).stdout.strip()
assert root.startswith('/tmp/fileroach-compare.') and root[len('/tmp/fileroach-compare.'):].isalnum()
failed = False
try:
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
    for tool in tools:
        try:
            for trial in range(options.seed_runs):
                measure(tool, root, options.seed_files, 'seed', trial)
            if tool != 'rsync':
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
