"""Run the existing resource and live edit harness over the native peer transport."""
import argparse
from contextlib import nullcontext
from functools import partial
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import threading
import time

import workload_resources as bench


def config(root, key, endpoint=None, *, history=False, subroots=()):
    lines = ['listen = "0.0.0.0:0"'] if endpoint is None else []
    if history:
        lines.append("history = true")
    lines += ["[peers.other]", f"public_key = {json.dumps(key)}"]
    if endpoint is not None:
        lines.append(f"endpoint = {json.dumps(endpoint)}")
    for name in subroots or ("project",):
        path = Path(root) / name if subroots else root
        lines += [f"[roots.{name}]", f"local = {json.dumps(str(path))}", 'peer = "other"']
    return "\n".join(lines) + "\n"


class NativeSession(bench.Session):
    ssh_carrier = False

    def __init__(self, host, ssh, transport, guest_binary, remote, local, work, *, history="off", subroots=()):
        self.host = host
        self.ssh = ssh
        self.log = work / "events"
        self.diagnostics = work / "diagnostics"
        self.remote_log = work / "guest-events"
        self.remote_pid = f"{remote}.pid"
        self.local_keys = []
        self.listener = None
        self.monitor = None
        self.process = None
        self.remote_bin = shlex.quote(guest_binary)

        def run_guest(cmd, **kwargs):
            return subprocess.check_output([*ssh, cmd], text=True, timeout=10, **kwargs).strip()

        try:
            account = work / "state"
            self.env = os.environ | {"FILEROACH_STATE_DIR": str(account)}
            if transport != ssh:
                if not self.ssh_carrier:
                    raise ValueError("shaping requires --ssh-carrier")
                wrapper_dir = work / "bin"
                wrapper_dir.mkdir()
                wrapper = wrapper_dir / "ssh"
                command = [*transport[:-len(ssh)], shutil.which("ssh")]
                wrapper.write_text("#!/bin/sh\nexec " + shlex.join(map(str, command)) + ' "$@"\n')
                wrapper.chmod(0o700)
                self.env["PATH"] = f"{wrapper_dir}:{os.environ['PATH']}"
            a_key = subprocess.check_output([host, "identity"], env=self.env, text=True).strip()
            self.local_keys.append(account)
            guest_state = remote + ".state"
            state_arg = f"FILEROACH_STATE_DIR={shlex.quote(guest_state)}"
            b_key = run_guest(f"{state_arg} {self.remote_bin} identity")
            remote_cfg = remote + ".toml"
            run_guest(f"cat > {shlex.quote(remote_cfg)}",
                      input=config(remote, a_key, subroots=subroots, history=history in ("receiver", "both")))
            with self.remote_log.open("wb") as out:
                self.listener = subprocess.Popen(
                    [*ssh, f"echo $$ > {shlex.quote(self.remote_pid)}; exec env {state_arg} "
                     f"{self.remote_bin} sync --config {shlex.quote(remote_cfg)} --json"],
                    stderr=out, stdout=out,
                )
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                address = next((json.loads(line)["address"] for line in self.remote_log.read_text().splitlines()
                                if line.startswith('{"address":')), None)
                if address:
                    break
                if self.listener.poll() is not None:
                    raise RuntimeError(self.remote_log.read_text())
                time.sleep(.02)
            else:
                raise RuntimeError("peer failed to listen")
            addr = run_guest("ip -4 -o addr show dev eth0 | awk '{print $4}' | cut -d/ -f1")
            self.config = work / "fileroach.toml"
            port = address.rsplit(":", 1)[1]
            endpoint = f"ssh://{ssh[-1]}/{port}" if self.ssh_carrier else f"fileroach://{addr}:{port}"
            self.config.write_text(config(local, b_key, endpoint, subroots=subroots, history=history in ("sender", "both")))
            root, pid_file = shlex.quote(remote), shlex.quote(self.remote_pid)
            self.monitor = subprocess.Popen(
                [*ssh, f"python3 -u -c {shlex.quote(bench.GUEST)} {root} {pid_file}"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
            )
            assert self.receive() == b"ready\n"
            # A diagnostic can otherwise land in the middle of a JSON event.
            with self.log.open("wb") as out, (self.diagnostics.open("wb") if subroots else nullcontext(out)) as err:
                self.started = time.monotonic()
                self.process = subprocess.Popen([host, "sync", "--json", "--config", self.config],
                                                stdout=out, stderr=err, env=self.env)
            self.stop_sampling = threading.Event()
            self.host_samples = []
            self.ready_at = None
            self.sampler = threading.Thread(target=self.sample_host)
            self.sampler.start()
        except BaseException:
            self.clean_peer()
            if self.monitor is not None:
                self.close_monitor()
            raise

    def sample_host(self):
        with self.log.open("rb") as events:
            tail = b""
            while not self.stop_sampling.is_set() and self.process.poll() is None:
                if self.ready_at is None:
                    tail += events.read()
                    if b'"type":"root_ready"' in tail:
                        self.ready_at = time.monotonic()
                    tail = tail[-24:]
                try:
                    self.host_samples.append(bench.host_sample(self.process.pid))
                except subprocess.CalledProcessError:
                    return
                self.stop_sampling.wait(.025)

    def flush(self):
        subprocess.run([self.host, "flush", "--config", self.config, "--timeout", "25"],
                       env=self.env, check=True, capture_output=True, timeout=30)

    def clean_peer(self):
        if self.listener is not None and self.listener.poll() is None:
            pid_file = shlex.quote(self.remote_pid)
            subprocess.run([*self.ssh, f'if test -f {pid_file}; then kill -TERM "$(cat {pid_file})"; fi'],
                           check=False, capture_output=True, timeout=6)
            try:
                self.listener.wait(timeout=6)
            except subprocess.TimeoutExpired:
                self.listener.kill()
                self.listener.wait()
        for account in self.local_keys:
            subprocess.run(["/usr/bin/security", "delete-generic-password",
                            "-s", "fileroach-peer-identity", "-a", str(account.resolve())],
                           capture_output=True, check=True)

    def close(self):
        try:
            super().close()
        finally:
            self.clean_peer()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--ssh-carrier", action="store_true")
    parser.add_argument("--history", choices=("off", "sender", "receiver", "both"), default="off")
    options, remaining = parser.parse_known_args()
    NativeSession.ssh_carrier = options.ssh_carrier
    sys.argv[1:] = remaining
    bench.Session = partial(NativeSession, history=options.history)
    bench.main()
