"""Sample endpoint CPU and RSS during a matched cross-tool seed."""

import inspect
import json
from pathlib import Path
import select
import shlex
import subprocess
import threading

INTERVAL = .05

class Samples:
    def __init__(self, baseline):
        self.baseline = set(baseline)
        self.cpu = {}
        self.peak_rss = 0
        self.count = 0

    def add(self, snapshot):
        current = {pid: usage for pid, usage in snapshot.items() if pid not in self.baseline}
        if current:
            self.count += 1
        for pid, (cpu, _) in current.items():
            self.cpu[pid] = max(cpu, self.cpu.get(pid, 0))
        self.peak_rss = max(self.peak_rss, sum(rss for _, rss in current.values()))

    def report(self):
        return dict(cpu_seconds=round(sum(self.cpu.values()), 4) if self.count else None,
                    peak_sampled_rss_bytes=self.peak_rss if self.count else None,
                    nonempty_samples=self.count, process_count=len(self.cpu), sampled_pids=sorted(self.cpu))


GUEST = inspect.getsource(Samples) + '''
import json, os, select, sys, time
from pathlib import Path

names = {name for name in sys.argv[1:] if not name.endswith('*')}
prefixes = tuple(name[:-1] for name in sys.argv[1:] if name.endswith('*'))
ticks = os.sysconf('SC_CLK_TCK')
page = os.sysconf('SC_PAGE_SIZE')

def snapshot():
    usage = {}
    for process in Path('/proc').iterdir():
        if not process.name.isdecimal():
            continue
        try:
            prefix, _, values = (process / 'stat').read_text().rpartition(')')
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        name = prefix.partition('(')[2]
        if name not in names and not name.startswith(prefixes):
            continue
        fields = values.split()
        usage[int(process.name)] = ((int(fields[11]) + int(fields[12])) / ticks, int(fields[21]) * page)
    return usage

samples = Samples(snapshot())
print('ready', flush=True)
while not select.select([sys.stdin], [], [], .05)[0]:
    samples.add(snapshot())
if sys.stdin.readline().strip() != 'report':
    raise SystemExit
samples.add(snapshot())
print(json.dumps(samples.report()), flush=True)
if sys.stdin.readline().strip() == 'teardown':
    deadline = time.monotonic() + 2
    while (remaining := sorted(set(samples.cpu).intersection(snapshot()))) and time.monotonic() < deadline:
        time.sleep(.05)
    print(json.dumps(remaining), flush=True)
'''


def cpu_seconds(value):
    seconds = 0.0
    days, marker, rest = value.partition('-')
    if marker:
        seconds = int(days) * 24 * 60 * 60
        value = rest
    clock = 0.0
    for part in value.split(':'):
        clock = clock * 60 + float(part)
    return seconds + clock


def host_snapshot(executable):
    report = subprocess.check_output(['ps', '-x', '-o', 'pid=,rss=,time=,comm='], text=True)
    usage = {}
    for line in report.splitlines():
        columns = line.split(maxsplit=3)
        if len(columns) == 4 and Path(columns[3]).name == executable:
            pid, rss, elapsed, _ = columns
            usage[int(pid)] = (cpu_seconds(elapsed), int(rss) * 1024)
    return usage


class SeedResources:
    def __init__(self, ssh, host_binary, guest_names):
        self.executable = host_binary.resolve().name
        self.host = Samples(host_snapshot(self.executable))
        command = shlex.join(['python3', '-u', '-c', GUEST, *guest_names])
        self.guest = subprocess.Popen([*ssh, command], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.stop = threading.Event()
        self.worker = threading.Thread(target=self.sample_host)
        self.result = None

    def __enter__(self):
        readable, _, _ = select.select([self.guest.stdout], [], [], 10)
        if not readable or self.guest.stdout.readline().strip() != 'ready':
            self.guest.kill()
            self.guest.communicate()
            raise RuntimeError('seed resource collector did not start')
        self.worker.start()
        return self

    def sample_host(self):
        while not self.stop.is_set():
            self.host.add(host_snapshot(self.executable))
            self.stop.wait(INTERVAL)

    def finish(self):
        if self.result is None:
            self.stop.set()
            self.worker.join()
            self.host.add(host_snapshot(self.executable))
            self.guest.stdin.write('report\n')
            self.guest.stdin.flush()
            readable, _, _ = select.select([self.guest.stdout], [], [], 5)
            if not readable:
                raise TimeoutError('seed resource collector did not report')
            self.result = dict(host=self.host.report(), guest=json.loads(self.guest.stdout.readline()))
        return self.result

    def teardown(self):
        guest, _ = self.guest.communicate(input='teardown\n', timeout=5)
        self.result['sampled_pids_after_teardown'] = {
            'host': sorted(set(self.host.cpu).intersection(host_snapshot(self.executable))),
            'guest': json.loads(guest),
        }

    def __exit__(self, exc_type, *_):
        if self.guest.poll() is None:
            self.stop.set()
            self.worker.join()
            self.guest.kill()
            self.guest.communicate()
