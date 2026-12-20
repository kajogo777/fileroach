"""Exercise symmetric sync through two authenticated native TCP peers."""

import argparse
from base64 import b64decode, b64encode
import hashlib
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib


def wait_for(predicate, *, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if result := predicate():
            return result
        time.sleep(0.02)
    raise AssertionError("peer operation timed out")


class Peer:
    history = None

    def __init__(self, binary, directory, cleanup, *, name="project"):
        self.binary = binary
        self.directory = directory
        self.root = directory / "root"
        self.root.mkdir(parents=True)
        self.state = directory / "state"
        self.config = directory / "fileroach.toml"
        self.log = directory / "events"
        self.name = name
        self.env = os.environ | {"FILEROACH_STATE_DIR": str(self.state)}
        self.key = subprocess.check_output([binary, "identity"], env=self.env, text=True).strip()
        assert len(self.key) == 44 and self.key.endswith("=")
        assert len(b64decode(self.key, validate=True)) == 32
        if sys.platform == "darwin":
            cleanup.callback(subprocess.run, [
                "/usr/bin/security", "delete-generic-password", "-s", "fileroach-peer-identity",
                "-a", str(self.state.resolve()),
            ], check=True, capture_output=True)

    def configure(self, remote, *, endpoint=None, listen=None, direction="both", ignore=(),
                  remote_root=None):
        if listen is True:
            listen = "127.0.0.1:0"
        lines = [f"listen = {json.dumps(listen)}"] if listen else []
        lines += ["[peers.remote]", f'public_key = "{remote.key}"']
        if endpoint:
            lines.append(f'endpoint = "fileroach://{endpoint}"')
        lines += [f"[roots.{self.name}]", 'local = "./root"', 'peer = "remote"',
                  f'direction = "{direction}"', f"ignore = {json.dumps(ignore)}"]
        lines.append(f"remote = {json.dumps(remote_root or remote.name)}")
        if self.history is not None:
            lines.append(f"history = {json.dumps(self.history)}")
        self.config.write_text("\n".join(lines) + "\n")

    @contextmanager
    def run(self, *, expected_exit=False, extra_env=None, once=False, progress=None, stderr=None):
        flags = ["--once"] if once else []
        if progress:
            flags.append("--progress")
        with self.log.open("wb") as output, subprocess.Popen(
                [self.binary, "--config", self.config, "sync", "--json", *flags],
                env=self.env | (extra_env or {}), stdout=output, stderr=progress or stderr or output) as process:
            try:
                yield process
                if not expected_exit:
                    assert process.poll() is None, self.log.read_text()
            except BaseException:
                print(self.log.read_text())
                raise
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=6)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait()

    def listener(self):
        def listening():
            for line in self.log.read_text().splitlines():
                if line.startswith('{"address":'):
                    return json.loads(line)
            return None

        return wait_for(listening)

    def address(self):
        listener = self.listener()
        assert listener["public_key"] == self.key
        return listener["address"]

    def ready(self):
        wait_for(lambda: '"type":"root_ready"' in self.log.read_text())

    def flush(self):
        result = subprocess.run([self.binary, "--config", self.config, "flush", "--timeout", "10"],
                                env=self.env, capture_output=True, timeout=15)
        assert result.returncode == 0, (result.stdout, result.stderr, self.log.read_text())

    def once(self):
        return self.cli("sync", "--once")

    def cli(self, *args):
        return subprocess.run([self.binary, "--config", self.config, *args],
                              env=self.env, capture_output=True, timeout=15)


def content(path, expected):
    return path.is_file() and path.read_bytes() == expected


def git_staging(binary, base, cleanup, faults):
    listener, dialer = (Peer(binary, base / name, cleanup) for name in ("listener", "dialer"))

    def git(directory, *args):
        return subprocess.check_output(["git", "-C", directory, *args], text=True)

    git(listener.root, "init", "-q")
    git(listener.root, "-c", "user.name=fixture", "-c", "user.email=fixture@example.org",
        "commit", "-q", "--allow-empty", "-m", "base")
    git(listener.root, "worktree", "add", "-q", "--detach", str(dialer.root))
    listener.configure(dialer, listen=True, ignore=(".git",))
    (dialer.root / "source").write_text("review this")
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        assert dialer.once().returncode == 0
    before = {}
    for peer in (listener, dialer):
        state = peer.root / ".fileroach"
        before[peer] = (state / "replica").read_bytes()
        assert (state / ".gitignore").read_text().strip() == "*"
        (state / ".gitignore").unlink()  # Simulate an existing pre-upgrade root.
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        assert dialer.once().returncode == 0
    for peer in (listener, dialer):
        assert (peer.root / ".fileroach/replica").read_bytes() == before[peer]
        git(peer.root, "add", "-A")
        assert git(peer.root, "diff", "--cached", "--name-only").splitlines() == ["source"]
    custom = dialer.root / ".fileroach/.gitignore"
    custom.write_text("x\n")
    custom.chmod(0)
    try:
        with listener.run():
            dialer.configure(listener, endpoint=listener.address())
            assert dialer.once().returncode == 0
    finally:
        custom.chmod(0o600)
    assert custom.read_text() == "x\n"
    if faults:
        new_root = dialer.directory / "fresh-root"
        new_root.mkdir()
        git(new_root, "init", "-q")
        (base / "before_git_ignore_install.arm").touch()
        with listener.run():
            dialer.configure(listener, endpoint=listener.address())
            dialer.config.write_text(dialer.config.read_text().replace("./root", "./fresh-root"))
            with dialer.run(once=True, expected_exit=True,
                            extra_env={"FILEROACH_TEST_PAUSE_DIR": str(base)}) as sync:
                wait_for((base / "before_git_ignore_install.waiting").exists)
                sync.kill()
                sync.wait(timeout=5)
            git(new_root, "add", "-A")
            assert not git(new_root, "diff", "--cached", "--name-only")
            marker = new_root / ".fileroach/.gitignore"
            marker.touch(mode=0o600)
            assert dialer.once().returncode == 0
            git(new_root, "add", "-A")
            assert git(new_root, "diff", "--cached", "--name-only").splitlines() == ["source"]
        (base / "before_git_ignore_install.waiting").unlink()
        custom.unlink()
        (base / "before_git_ignore_install.arm").touch()
        with listener.run():
            dialer.configure(listener, endpoint=listener.address())
            with dialer.run(once=True, expected_exit=True,
                            extra_env={"FILEROACH_TEST_PAUSE_DIR": str(base)}) as sync:
                wait_for((base / "before_git_ignore_install.waiting").exists)
                custom.write_text("created concurrently\n")
                (base / "before_git_ignore_install.resume").touch()
                assert sync.wait(timeout=10) == 0
        assert custom.read_text() == "created concurrently\n"


def state_management(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    (a.root / ".bento").mkdir()
    (a.root / ".bento/private").write_bytes(b"excluded")
    (a.root / "file").write_bytes(b"sync")
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            b.ready()
            b.flush()
            replica = (b.root / ".fileroach/replica").read_text().splitlines()[0]
            busy = json.loads(b.cli("state", "prune", "--apply", "--json").stdout)
            assert busy["kept_journals"] == 1 and not busy["allocated_bytes"], busy
    assert (a.root / ".bento/private").is_file() and not (b.root / ".bento").exists()
    report = json.loads(b.cli("state", "list", "--json").stdout)
    journal = report["journals"][replica]
    assert journal["info"] == dict(status="available", current_format=True,
                                    baseline=1, pending=0, outbox=0, queued_watch_changes=0,
                                    unacknowledged_batches=0), journal
    assert Path(report["cache_dir"]) == b.state
    assert report["roots"][b.name]["workspace"]["metadata"]["count"] >= 2
    path = Path(journal["path"])
    selected = ("state", "prune", "--journal", replica, "--apply", "--json")
    assert "still belongs" in json.loads(b.cli(*selected).stdout)["message"]
    moved = base / "moved"
    b.root.rename(moved)
    assert "marker" in json.loads(b.cli(*selected).stdout)["message"]
    assert json.loads(b.cli("state", "prune", "--apply", "--json").stdout)["kept_journals"] == 1
    assert path.exists() and content(moved / "file", b"sync")
    shutil.rmtree(moved)
    binary_dir = b.state / "verified-peer-binaries" / ("aa" * 32) / "v0.0.1/linux-aarch64"
    binary_dir.mkdir(parents=True)
    old = binary_dir / "fileroach"
    old.write_bytes(b"old peer")
    targeted = json.loads(b.cli("state", "prune", "--journal", replica, "--json").stdout)
    assert targeted["workspace_removal_verified"] and targeted["dry_run"]
    assert targeted["journals"]["count"] == 1 and targeted["cached_binaries"]["count"] == 0
    b.config.unlink()  # global cleanup works even without a config
    preview = json.loads(b.cli("state", "prune", "--json").stdout)
    assert preview["dry_run"] and preview["journals"]["count"] == 1, preview
    assert preview["cached_binaries"]["count"] == 1 and path.exists() and old.exists()
    applied = json.loads(b.cli("state", "prune", "--apply", "--json").stdout)
    assert not applied["dry_run"] and applied["allocated_bytes"] == preview["allocated_bytes"]
    assert not path.exists() and not path.with_suffix(".marker").exists() and not old.exists()
    assert json.loads(b.cli("state", "prune", "--json").stdout)["allocated_bytes"] == 0
    assert content(a.root / "file", b"sync")


def cache_locations(binary, base):
    env = os.environ | {"XDG_STATE_HOME": str(base / "state"), "XDG_CACHE_HOME": str(base / "cache")}
    env.pop("FILEROACH_STATE_DIR", None)
    def state(*args):
        return json.loads(subprocess.check_output([binary, "state", *args, "--json"], env=env, cwd=base))
    state_dir, cache_dir = (base / name / "fileroach" for name in ("state", "cache"))
    binaries = []
    for directory in (state_dir, cache_dir):
        executable = directory / "verified-peer-binaries" / ("ab" * 32) / "v0.0.1/linux-x86_64/fileroach"
        executable.parent.mkdir(parents=True)
        executable.write_bytes(b"old binary")
        binaries.append(executable)
    report = state("list")
    assert Path(report["cache_dir"]) == cache_dir and Path(report["state_dir"]) == state_dir
    assert report["cache_usage"]["count"] == 2
    assert state("prune")["cached_binaries"]["count"] == 2 and all(p.exists() for p in binaries)
    assert state("prune", "--apply")["cached_binaries"]["count"] == 2
    assert not any(p.exists() for p in binaries)


def config_formatting(binary, base):
    base.mkdir()
    config = base / "fileroach.toml"
    key = b64encode(bytes(range(32))).decode("ascii")
    source = (
        '# Provisioning notes\n'
        '[peers.buildbox]\n'
        f'public_key="{key}" # verified out of band\n'
        'endpoint="fileroach://buildbox:40441"\n'
        '[roots.project]\nlocal="."\npeer="buildbox"\nignore=["target","dist"]\n'
    )

    def run(*options):
        return subprocess.run([binary, "--config", config, "config", *options],
                              capture_output=True, text=True, timeout=5)

    config.write_text(source)
    config.chmod(0o640)
    result = run("fmt", "--check")
    assert result.returncode == 1 and "needs formatting" in result.stderr, result.stderr
    assert config.read_text() == source
    result = run("fmt", "--json")
    assert result.returncode == 0 and json.loads(result.stdout)["changed"], result.stderr
    formatted = config.read_text()
    assert tomllib.loads(formatted) == tomllib.loads(source)
    assert "# Provisioning notes" in formatted and "# verified out of band" in formatted
    assert config.stat().st_mode & 0o777 == 0o640
    assert run("fmt", "--check").returncode == 0
    invalid = source.replace('peer="buildbox"', 'peer="buidbox"')
    config.write_text(invalid)
    result = run("fmt")
    assert result.returncode == 1 and ':7:' in result.stderr, result.stderr
    assert 'roots.project.peer refers to unknown peer "buidbox"' in result.stderr
    assert 'Did you mean "buildbox"?' in result.stderr
    assert config.read_text() == invalid


def live_bursts(binary, base, cleanup):
    a, b = (Peer(binary, base / side, cleanup) for side in "ab")
    a.history = b.history = True

    def save(path, value):
        staged = base / "staged"
        staged.write_bytes(value)
        staged.replace(path)

    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            b.ready()
            # A burst larger than one batch must drain and rearm the watcher
            # without a flush or a periodic full scan to discover later edits.
            for wave, count in enumerate((160, 100, 1)):
                expected = {}
                for i in range(count):
                    path = f"task-{i}"
                    expected[path] = f"{wave}-{i}".encode()
                    save(b.root / path, expected[path])
                wait_for(lambda: all(content(a.root / p, v) for p, v in expected.items()))

            # A flush must cover edits from both peers even when scans overlap.
            save(a.root / "result", b"done")
            save(b.root / "next", b"work")
            b.flush()
            assert content(a.root / "next", b"work")
            assert content(b.root / "result", b"done")


def shutdown_flush(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / name, cleanup) for name in ("listener", "dialer"))
    # The final JSON change can arrive while stderr is printing the flush result.
    diagnostics = base / "shutdown.log"
    listener.configure(dialer, listen=True)
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        with diagnostics.open("wb") as err, dialer.run(expected_exit=True, stderr=err) as process:
            dialer.ready()
            (dialer.root / "final").write_bytes(b"confirmed on shutdown")
            process.send_signal(signal.SIGINT)
            assert process.wait(timeout=8) == 0, dialer.log.read_text()
            assert "project: flushed before shutdown" in diagnostics.read_text()
            assert content(listener.root / "final", b"confirmed on shutdown")

    listener.configure(dialer, listen=True)
    with diagnostics.open("wb") as err, listener.run(expected_exit=True, stderr=err) as process:
        dialer.configure(listener, endpoint=listener.address())
        with dialer.run() as stalled:
            dialer.ready()
            stalled.send_signal(signal.SIGSTOP)
            try:
                (listener.root / "pending").write_bytes(b"surviving local edit")
                process.send_signal(signal.SIGINT)
                assert process.wait(timeout=9) == 1, listener.log.read_text()
                assert "project: shutdown flush timed out" in diagnostics.read_text()
                assert content(listener.root / "pending", b"surviving local edit")
            finally:
                stalled.send_signal(signal.SIGCONT)
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        result = dialer.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert content(dialer.root / "pending", b"surviving local edit")


def previews_and_listener_events(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    a.configure(b, listen=True)
    unavailable = a.cli("diff", "--root", "project", "--json")
    assert unavailable.returncode == 0, unavailable.stderr
    assert not json.loads(unavailable.stdout)["roots"]["project"]["checkpoint_available"]
    assert not (a.root / ".fileroach").exists()

    def reported(peer, path, action, body):
        for line in peer.log.read_text().splitlines():
            try:
                change = json.loads(line).get("change", {})
            except json.JSONDecodeError:
                continue
            if change.get("path") == path and change["action"] == action:
                if (change.get("after") or {}).get("File", {}).get("hash") == hashlib.sha256(body).hexdigest():
                    return True
        return False

    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            b.ready()
            for name in ("modify", "delete"):
                (b.root / name).write_bytes(b"from the dialer")
            (a.root / "from-listener").write_bytes(b"from the listener")
            a.flush()
            b.flush()
            wait_for(lambda: reported(a, "modify", "receive", b"from the dialer"))
            wait_for(lambda: reported(a, "from-listener", "send", b"from the listener"))

    (a.root / "modify").write_bytes(b"local revision")
    (a.root / "delete").unlink()
    (a.root / "fresh").write_bytes(b"an offline creation")
    assert content(b.root / "modify", b"from the dialer")
    preview = a.cli("diff", "--json")
    assert preview.returncode == 0, preview.stderr
    report = json.loads(preview.stdout)
    assert report["scope"] == "local_since_checkpoint", report
    changes = report["roots"]["project"]["changes"]
    assert {item["path"]: item["change"] for item in changes} == {
        "modify": "modified", "delete": "deleted", "fresh": "added",
    }, report
    assert content(b.root / "delete", b"from the dialer")
    assert not (b.root / "fresh").exists()

    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        with a.run():
            a.ready()
            a.flush()
            wait_for(lambda: reported(b, "modify", "receive", b"local revision"))


def recover_nonreplacement(binary, base, cleanup, point, *, create, install_by_dialer=False):
    origin, dest = (Peer(binary, base / name, cleanup) for name in ("origin", "dest"))
    source = origin.root / "item"
    replica = dest.root / "item"
    (origin.root / "anchor").write_bytes(b"shared anchor")
    if not create:
        source.write_bytes(b"old content")
    server, client = (origin, dest) if install_by_dialer else (dest, origin)
    server.configure(client, listen=True)
    with server.run():
        client.configure(server, endpoint=server.address())
        with client.run():
            client.ready()
            client.flush()

    if create:
        source.write_bytes(b"new content")
    else:
        source.unlink()
    marker = base / "fault"
    fault = {"FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)}
    with server.run(expected_exit=server is dest, extra_env=fault if server is dest else None):
        client.configure(server, endpoint=server.address())
        with client.run(expected_exit=client is dest, extra_env=fault if client is dest else None):
            wait_for(marker.exists)
            assert marker.read_text() == point
            assert replica.exists() == (create == (".after_" in point))

    delete_after = create and point != "receiver.before_transfer"
    if delete_after:
        source.unlink()
    else:
        source.write_bytes(b"later version")
    (dest.root / "independent").write_bytes(b"kept during recovery")
    client.configure(server, listen=True)
    with client.run():
        server.configure(client, endpoint=client.address())
        with server.run():
            server.ready()
            server.flush()
            if delete_after:
                assert not replica.exists()
            else:
                assert content(replica, b"later version")
            assert content(origin.root / "independent", b"kept during recovery")


def recover_fresh_batch(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    (a.root / "anchor").write_bytes(b"shared anchor")
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        with a.run():
            a.ready()
            a.flush()
    names = [f"fresh-{i:02}.txt" for i in range(16)]
    for name in names:
        (a.root / name).write_bytes(b"fresh payload")
    marker = base / "fault"
    fault = {"FILEROACH_TEST_CRASH_AT": "receiver.after_batch_create", "FILEROACH_TEST_CRASH_MARKER": str(marker)}
    with b.run(expected_exit=True, extra_env=fault):
        a.configure(b, endpoint=b.address())
        with a.run():
            wait_for(marker.exists)
            published = [name for name in names if (b.root / name).exists()]
            assert len(published) == 1, published
    (a.root / published[0]).unlink()
    (b.root / "local").write_bytes(b"independent")
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            b.ready()
            b.flush()
            assert not (b.root / published[0]).exists()
            assert all(content(b.root / name, b"fresh payload") for name in names if name not in published)
            assert content(a.root / "local", b"independent")


def lost_acknowledgment(binary, base, cleanup, crash_point, *, independent_edit=False, sender_crash=False):
    a, b = sorted((Peer(binary, base / name, cleanup) for name in ("a", "b")),
                  key=lambda peer: b64decode(peer.key, validate=True))
    original = b"last acknowledged revision\n"
    replacement = b"replacement without acknowledgment\n" * 8192
    source, destination = a.root / "fixture", b.root / "fixture"
    source.write_bytes(original)
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        with a.run():
            wait_for(lambda: content(destination, original))
            wait_for(lambda: '"type":"root_ready"' in a.log.read_text())

    source.write_bytes(replacement)
    marker = base / "crash"
    fault = {"FILEROACH_TEST_CRASH_AT": crash_point,
             "FILEROACH_TEST_CRASH_MARKER": str(marker)}
    with b.run(expected_exit=not sender_crash, extra_env=None if sender_crash else fault):
        a.configure(b, endpoint=b.address())
        result = subprocess.run([a.binary, "--config", a.config, "sync", "--once"],
                                env=a.env | (fault if sender_crash else {}),
                                capture_output=True, timeout=30)
        diagnostics = (result.stdout, result.stderr, b.log.read_text())
        assert result.returncode != 0, diagnostics
        assert marker.exists() and marker.read_text() == crash_point, diagnostics
        assert content(destination, replacement), diagnostics

    source.unlink()
    newer = b"independent destination edit\n"
    if independent_edit:
        destination.write_bytes(newer)
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            if independent_edit:
                b.ready()
                assert b.cli("flush", "--timeout", "10").returncode == 2
                assert content(destination, newer)
            else:
                wait_for(lambda: not destination.exists())
            assert not source.exists()


def simultaneous_dial(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    with socket.socket() as a_port, socket.socket() as b_port:
        a_port.bind(("127.0.0.1", 0))
        b_port.bind(("127.0.0.1", 0))
        a_address = f"127.0.0.1:{a_port.getsockname()[1]}"
        b_address = f"127.0.0.1:{b_port.getsockname()[1]}"
    a.configure(b, endpoint=b_address, listen=a_address)
    b.configure(a, endpoint=a_address, listen=b_address)
    with a.run(), b.run():
        a.ready()
        b.ready()
        (a.root / "one").write_bytes(b"from A")
        (b.root / "two").write_bytes(b"from B")
        a.flush()
        b.flush()
        assert content(a.root / "two", b"from B")
        assert content(b.root / "one", b"from A")


def root_validation(binary, base):
    base.mkdir()
    config = base / "fileroach.toml"
    key = b64encode(bytes(range(32))).decode("ascii")
    other_key = b64encode(bytes(reversed(range(32)))).decode("ascii")
    header = f'[peers.a]\npublic_key = "{key}"\n[peers.b]\npublic_key = "{other_key}"\n'

    def check(paths):
        peers = ("a", "b")
        config.write_text(header + "[roots]\n" + "".join(
            f'[roots.r{i}]\nlocal = "{path}"\npeer = "{peers[i % 2]}"\n'
            for i, path in enumerate(paths)))
        return subprocess.run([binary, "--config", config, "config", "--json"],
                              capture_output=True, timeout=10)

    paths = [f"dir{i}" for i in range(129)]
    for path in paths:
        (base / path).mkdir()
    (base / "dir0" / "child").mkdir()
    (base / "alias").symlink_to("dir0", target_is_directory=True)
    for pair in [("dir0", "dir0"), ("dir0", "dir1/../dir0"), ("dir0", "alias"),
                 ("dir0", "dir0/child"), ("alias/child", "dir0")]:
        result = check(pair)
        assert result.returncode and b'overlap' in result.stderr, (pair, result)
    assert not (base / "dir0" / ".fileroach").exists()
    for count in (100, 128):
        result = check(paths[:count])
        assert result.returncode == 0, result.stderr
        assert len(json.loads(result.stdout)["roots"]) == count
    for invalid in ([], paths):
        result = check(invalid)
        assert result.returncode and b"between 1 and 128 roots" in result.stderr, result


def download_race(binary, base, cleanup, *, history, batch, change):
    # Start with a durable shared version. Change the source again after the
    # receiver journals the transfer, either side of the sender opening it.
    receiver, sender = (Peer(binary, base / side, cleanup) for side in ("receiver", "sender"))
    sender.history = receiver.history = history
    names = ["a", "b", "c"] if batch else ["a"]
    for name in names:
        (sender.root / name).write_bytes(b"common")
    sender.configure(receiver, listen=True)
    env = {"FILEROACH_TEST_PAUSE_DIR": str(base)}
    with sender.run(extra_env=env):
        receiver.configure(sender, endpoint=sender.address())
        seed = receiver.once()
        assert seed.returncode == 0, seed.stderr
        for name in names:
            assert content(receiver.root / name, b"common")
            (sender.root / name).write_bytes(b"pending")
        source, target = sender.root / names[-1], receiver.root / names[-1]
        if change == "truncate":
            source.write_bytes(b"")
        gate = base / ("before_batch_download" if batch else "before_download")
        if change == "open":
            gate = base / "download_sources_open"
        gate.with_suffix(".arm").touch()
        with receiver.run(extra_env=env):
            try:
                wait_for(lambda: gate.with_suffix(".waiting").exists(), timeout=6)
                if change == "delete":
                    source.unlink()
                elif change == "open":
                    source.write_bytes(b"updated")  # same inode and size, wrong digest
                elif change == "replace":
                    staged = base / "stage"
                    staged.write_bytes(b"updated")  # same size, new inode
                    staged.replace(source)
                else:
                    source.write_bytes(b"latest" * 512)
                if change == "both":
                    target.write_bytes(b"independent")
            finally:
                gate.with_suffix(".arm").unlink()
                gate.with_suffix(".resume").touch()
            receiver.ready()
            log = receiver.log.read_text()
            assert "uncertain_transfer" not in log, log
            if change == "both":
                assert "divergent_edits" in log, log
                assert content(target, b"independent") and content(source, b"latest" * 512)
                assert receiver.cli("flush", "--timeout", "5").returncode == 2
            else:
                receiver.flush()
                if change == "delete":
                    assert not source.exists() and not target.exists()
                else:
                    expected = b"updated" if change in ("replace", "open") else b"latest" * 512
                    assert content(target, expected) and content(source, expected)
            if change == "open":
                assert "source changed during sync" in log, log
            for name in names[:-1]:
                assert content(receiver.root / name, b"pending"), log


def shared_git_locks(binary, base, cleanup):
    a, b = (Peer(binary, base / side, cleanup) for side in ("a", "b"))
    locks = [".git/index.lock", ".git/worktrees/base/index.lock", "repo/.git/refs/heads/main.lock"]
    shared = [".git/HEAD", ".git/refs/heads/main", "Cargo.lock"]
    for name in locks + shared:
        path = a.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"local")
    a.configure(b, listen=True)
    with a.run():
        for ignore in (["**/.git/**/*.lock"], []):
            b.configure(a, endpoint=a.address(), ignore=ignore)
            result = b.once()
            assert result.returncode == 0, result.stderr
            for name in shared:
                assert content(b.root / name, b"local"), name
            for name in locks:
                if ignore:
                    assert not (b.root / name).exists(), name
                else:
                    assert content(b.root / name, b"local"), name


def continuous_appends(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / side, cleanup) for side in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        with dialer.run():
            dialer.ready()
            for sender, receiver in ((listener, dialer), (dialer, listener)):
                name = sender.directory.name + ".log"
                source, target = sender.root / name, receiver.root / name
                source.write_bytes(b"a" * 1048576)
                stop = threading.Event()

                def append():
                    with source.open("ab", buffering=0) as log:
                        while not stop.wait(0.0001):
                            log.write(b"line\n")

                writer = threading.Thread(target=append)
                writer.start()
                try:
                    wait_for(lambda: source.stat().st_size > 1048576)
                    for revision in (b"first", b"second"):
                        boundary = source.stat().st_size
                        (sender.root / (name + ".status")).write_bytes(revision)
                        dialer.flush()
                        assert content(receiver.root / (name + ".status"), revision)
                        received = target.read_bytes()
                        assert len(received) >= boundary and source.read_bytes().startswith(received)
                        assert writer.is_alive()
                finally:
                    stop.set()
                    writer.join()
                dialer.flush()
                assert content(target, source.read_bytes())
                log = dialer.log.read_text()
                assert log.count('"type":"root_ready"') == 1, log


def atomic_save_races(binary, base, cleanup):
    source, peer = (Peer(binary, base / name, cleanup) for name in ("source", "peer"))
    for root in (source.root, peer.root):
        (root / "src").mkdir()
        (root / "src/edit").write_bytes(b"original")
    peer.configure(source, listen=True)
    with peer.run():
        source.configure(peer, endpoint=peer.address())
        with source.run(extra_env={"FILEROACH_TEST_PAUSE_DIR": str(base)}):
            source.ready()
            target = peer.root / "src/edit"
            temp = source.root / "src/.saving"
            for name, value in (("before_upload_sources", b"renamed"),
                                ("before_scan_open", b"scanned")):
                gate = base / name
                gate.with_suffix(".arm").touch()
                temp.write_bytes(value)
                wait_for(lambda: gate.with_suffix(".waiting").exists())
                temp.replace(source.root / "src/edit")
                gate.with_suffix(".resume").touch()
                wait_for(lambda: content(target, value))
                source.flush()
                assert not (peer.root / "src/.saving").exists()
                log = source.log.read_text()
                assert log.count('"type":"root_ready"') == 1, log
                assert '"path":"src/.saving"' not in log, log
                for suffix in (".arm", ".waiting", ".resume"):
                    gate.with_suffix(suffix).unlink()

            # Replacing the source in the same window must replan against
            # the peer's independent edit, never publish the stale snapshot.
            gate = base / "before_upload_sources"
            gate.with_suffix(".arm").touch()
            edit = source.root / "src/edit"
            edit.write_bytes(b"pending")
            wait_for(lambda: gate.with_suffix(".waiting").exists())
            edit.write_bytes(b"updated")
            target.write_bytes(b"independent")
            gate.with_suffix(".resume").touch()
            wait_for(lambda: "divergent_edits" in source.log.read_text())
            assert content(edit, b"updated") and content(target, b"independent")
            assert source.log.read_text().count('"type":"root_ready"') == 1


def download_races(binary, base, cleanup):
    for history in (False, True):
        for batch in (False, True):
            for change in ("truncate", "replace", "delete", "both", "open"):
                download_race(binary, base / f"{history}-{batch}-{change}", cleanup,
                              history=history, batch=batch, change=change)


def flush_reconnect(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    with socket.socket() as port:
        port.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{port.getsockname()[1]}"
    b.configure(a, listen=address)
    a.configure(b, endpoint=address)
    gate = base / "install"
    gate.mkdir()
    (gate / "before_batch_swap.arm").touch()
    with b.run(expected_exit=True, extra_env={"FILEROACH_TEST_PAUSE_DIR": str(gate)}) as receiver:
        with a.run():
            a.ready()
            staged = a.directory / "staged"
            staged.mkdir()
            for i in range(12):
                (staged / f"file-{i}").write_bytes(b"verified after reconnect")
            staged.rename(a.root / "batch")
            wait_for(lambda: (gate / "before_batch_swap.waiting").exists())
            timed_out = a.cli("flush", "--timeout", "1")
            assert timed_out.returncode == 1, (timed_out.stdout, timed_out.stderr)
            command = [a.binary, "--config", a.config, "flush", "--timeout", "15"]
            with subprocess.Popen(command, env=a.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as barrier:
                time.sleep(.2)
                assert barrier.poll() is None
                receiver.kill()
                receiver.wait(timeout=5)
                with b.run():
                    output, errors = barrier.communicate(timeout=16)
                    assert barrier.returncode == 0, (output, errors, a.log.read_text(), b.log.read_text())
                    assert all(content(b.root / "batch" / f"file-{i}", b"verified after reconnect") for i in range(12))


def recover_installed_batches(binary, base, cleanup, *, receiver_crash):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    paths = tuple(f"file-{index:03}" for index in range(100 if receiver_crash else 300))
    for name in paths:
        (a.root / name).write_bytes(b"common before batch")
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        result = a.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
    for name in paths:
        (a.root / name).write_bytes(b"new batch revision")

    marker = base / "crash"
    point = "receiver.before_ack" if receiver_crash else "journal.before_finish_commit"
    fault = {"FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)}
    with b.run(expected_exit=receiver_crash, extra_env=fault if receiver_crash else None):
        a.configure(b, endpoint=b.address())
        with a.run(expected_exit=not receiver_crash, extra_env=None if receiver_crash else fault):
            wait_for(marker.exists)
            assert marker.read_text() == point
            assert all(content(b.root / name, b"new batch revision") for name in paths)

    oldest, newest, edited = paths[0], paths[-1], paths[-2]
    for name in (oldest, newest, edited):
        (a.root / name).unlink()
    (b.root / edited).write_bytes(b"independent edit after the crash")

    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        result = b.once()
        assert result.returncode == 2, (result.stdout, result.stderr, a.log.read_text())
        for name in (oldest, newest):
            assert not (a.root / name).exists() and not (b.root / name).exists()
        assert not (a.root / edited).exists()
        assert content(b.root / edited, b"independent edit after the crash")


def recover_partial_batch(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    paths = ("alpha", "beta", "gamma", "delta")
    for name in paths:
        (a.root / name).write_bytes(b"before swap")
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        result = a.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
    for name in paths:
        (a.root / name).write_bytes(b"verified batch revision")

    marker = base / "crash"
    point = "receiver.after_batch_swap"
    with b.run(expected_exit=True, extra_env={"FILEROACH_TEST_CRASH_AT": point,
                                             "FILEROACH_TEST_CRASH_MARKER": str(marker)}):
        a.configure(b, endpoint=b.address())
        with a.run():
            wait_for(marker.exists)
            installed = [name for name in paths if content(b.root / name, b"verified batch revision")]
            assert len(installed) == 1, installed
    (a.root / installed[0]).unlink()
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        result = b.once()
        assert result.returncode == 0, (result.stdout, result.stderr, a.log.read_text())
        assert not (b.root / installed[0]).exists()
        assert all(content(b.root / name, b"verified batch revision") for name in paths if name not in installed)


def checkpoint_takeover(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    source, destination = a.root / "file", b.root / "file"
    source.write_bytes(b"checkpointed file")
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        result = a.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert content(destination, b"checkpointed file")

    source.unlink()
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        result = b.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert not source.exists() and not destination.exists()


def replace_peer_key(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    source, destination = a.root / "file", b.root / "file"
    source.write_bytes(b"surviving revision")
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        result = a.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert content(destination, b"surviving revision")

    source.unlink()
    a.configure(b, listen=True)
    with a.run(extra_env={"FILEROACH_EPHEMERAL_PEER": "1"}):
        listener = a.listener()
        assert a.key != listener["public_key"]
        a.key = listener["public_key"]
        b.configure(a, endpoint=listener["address"])
        result = b.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert content(source, b"surviving revision")
        assert content(destination, b"surviving revision")


def parallel_roots(binary, base, cleanup):
    # More roots than the peer admission limit.
    a, b = [Peer(binary, base / side, cleanup) for side in "ab"]
    names = [f"r{i:02}" for i in range(20)]
    for peer in (a, b):
        for name in names:
            (peer.root / name).mkdir()
    roots = [f'[roots.{name}]\nlocal = "root/{name}"\npeer = "remote"\n' for name in names]
    b.config.write_text(f'listen = "127.0.0.1:0"\nhistory = true\n[peers.remote]\n'
                        f'public_key = "{a.key}"\n' + "".join(roots))
    with b.run():
        header = (f'history = true\n[peers.remote]\npublic_key = "{b.key}"\n'
                  f'endpoint = "fileroach://{b.address()}"\n')
        a.config.write_text(header + "".join(roots))
        with a.run():
            def revisions(roots, previous=None):
                status = json.loads(a.cli("status", "--json").stdout)["roots"]
                current = {n: status[n].get("history", {}).get("last_revision") for n in roots}
                if all(rev and (previous is None or rev != previous[n]) for n, rev in current.items()):
                    return current

            wait_for(lambda: a.log.read_text().count('"type":"root_ready"') == len(names), timeout=45)
            # An initial empty snapshot alone cannot prove the workers woke for the edits.
            before = wait_for(lambda: revisions(names), timeout=30)
            for name in names:
                (a.root / name / "data").write_text(name)
            after = wait_for(lambda: revisions(names, before), timeout=30)
            a.flush()
            assert all(content(b.root / n / "data", n.encode()) for n in names)
            # Retiring other roots must leave the retained root running.
            replacement = a.config.with_suffix(".new")
            replacement.write_text(header + roots[0])
            replacement.replace(a.config)
            wait_for(lambda: '"type":"config_reloaded"' in a.log.read_text())
            (a.root / names[0] / "data").write_text("still connected")
            wait_for(lambda: content(b.root / names[0] / "data", b"still connected"))
            wait_for(lambda: revisions(names[:1], after), timeout=30)
            a.flush()


def live_reload(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / name, cleanup) for name in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        original = dialer.config.read_text()

        def status():
            return json.loads(dialer.cli("status", "--json").stdout)["roots"]

        def reload(source):
            count = dialer.log.read_text().count('"type":"config_reloaded"')
            tmp = dialer.config.with_suffix(".new")
            tmp.write_text(source)
            tmp.replace(dialer.config)
            wait_for(lambda: dialer.log.read_text().count('"type":"config_reloaded"') > count)
            return next(json.loads(line)["affected_roots"] for line in reversed(
                dialer.log.read_text().splitlines()) if '"type":"config_reloaded"' in line)

        progress = dialer.directory / "progress.log"
        with progress.open("wb") as output, dialer.run(progress=output):
            dialer.ready()
            wait_for(lambda: "project  Idle" in progress.read_text())
            dialer.config.write_text("invalid = [")
            wait_for(lambda: "reload rejected" in progress.read_text())
            # A failed listener bind must also leave the running policy intact.
            dialer.config.write_text(f'listen = "{listener.address()}"\n' + original)
            wait_for(lambda: progress.read_text().count("reload rejected") == 2)
            (dialer.root / "still-live").write_bytes(b"valid policy")
            wait_for(lambda: content(listener.root / "still-live", b"valid policy"))
            extra = dialer.directory / "extra"
            extra.mkdir()
            (extra / "sample").write_text("archive")
            addition = """
[roots.extra]
local = "extra"
peer = "remote"
history = true
"""
            assert reload('listen = "127.0.0.1:0"\n' + original + addition) == ["extra"]
            wait_for(lambda: "extra  Connecting" in progress.read_text())
            wait_for(lambda: status().get("extra", {}).get("history", {}).get("last_revision"))
            assert dialer.log.read_text().count('"type":"root_ready"') == 1
            assert reload(original) == ["extra"]
            assert set(status()) == {"project"}
            assert dialer.log.read_text().count('"type":"root_ready"') == 1
            assert reload('history = true\nignore = ["secret"]\n' + original) == ["project"]
            wait_for(lambda: status()["project"].get("history", {}).get("last_revision"))
            wait_for(lambda: dialer.log.read_text().count('"type":"root_ready"') == 2)
            (dialer.root / "secret").write_bytes(b"private")
            (dialer.root / "sent").write_bytes(b"sent")
            dialer.flush()
            assert content(listener.root / "sent", b"sent")
            assert not (listener.root / "secret").exists()
            reload("history = true\n" + original + "history = false\n")
            wait_for(lambda: content(listener.root / "secret", b"private"))
            assert "history" not in status()["project"]
            wait_for(lambda: dialer.log.read_text().count('"type":"root_ready"') == 3)


def live_revocation(binary, base, cleanup):
    listener, dialer, replacement = (
        Peer(binary, base / name, cleanup) for name in ("listener", "dialer", "replacement")
    )
    listener.configure(dialer, listen=True)
    with listener.run() as process:
        dialer.configure(listener, endpoint=listener.address())
        with dialer.run():
            listener.ready()
            atomic_config = listener.config.with_suffix(".new")
            atomic_config.write_text("# Formatting only\n" + listener.config.read_text())
            atomic_config.replace(listener.config)
            time.sleep(0.4)
            (dialer.root / "before-revocation").write_bytes(b"still authorized")
            dialer.flush()
            assert content(listener.root / "before-revocation", b"still authorized")

            atomic_config.write_text(listener.config.read_text().replace(dialer.key, replacement.key))
            atomic_config.replace(listener.config)
            wait_for(lambda: not json.loads(listener.cli("status", "--json").stdout)["connected"])
            assert process.poll() is None
            assert "Flushing connected roots" not in listener.log.read_text()
        (dialer.root / "after-revocation").write_bytes(b"no longer authorized")
        assert dialer.once().returncode != 0
        assert not (listener.root / "after-revocation").exists()
        replacement.configure(listener, endpoint=listener.address())
        (replacement.root / "authorized").write_bytes(b"replacement")
        assert replacement.once().returncode == 0
        assert content(listener.root / "authorized", b"replacement")


def revoke_staged_download(binary, base, cleanup, *, count, once):
    listener, dialer = (Peer(binary, base / name, cleanup) for name in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    point = "before_file_publication" if count == 1 else "before_batch_publication"
    payloads = {f"file-{index}": f"staged bytes {index}".encode() for index in range(count)}
    for name, data in payloads.items():
        (listener.root / name).write_bytes(data)
    gate = base / "gate"
    gate.mkdir()
    (gate / f"{point}.arm").touch()

    def connected():
        return json.loads(listener.cli("status", "--json").stdout)["connected"]

    with listener.run():
        dialer.configure(listener, endpoint=listener.address(), direction="receive")
        with dialer.run(expected_exit=True, extra_env={"FILEROACH_TEST_PAUSE_DIR": str(gate)},
                        once=once) as process:
            try:
                wait_for((gate / f"{point}.waiting").exists)
                assert connected()
                assert not any((dialer.root / name).exists() for name in payloads)
                new_config = dialer.config.with_suffix(".new")
                new_config.write_text(dialer.config.read_text().replace('"receive"', '"send"'))
                new_config.replace(dialer.config)
                wait_for(lambda: not connected())
            finally:
                (gate / f"{point}.resume").touch()
            if once:
                assert process.wait(timeout=5) != 0, dialer.log.read_text()
                assert "Restart sync to apply the new config" in dialer.log.read_text()
            else:
                wait_for(lambda: "direction_blocked" in dialer.log.read_text())
                assert process.poll() is None
                assert dialer.cli("flush", "--timeout", "5").returncode == 2
            assert not any((dialer.root / name).exists() for name in payloads)
            assert all(content(listener.root / name, data) for name, data in payloads.items())


def observable_upload(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / name, cleanup) for name in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    publication = base / "before_file_publication"
    checkpoint = base / "before_checkpoint_send"
    env = {"FILEROACH_TEST_PAUSE_DIR": str(base)}

    def status(peer):
        reply = peer.cli("status", "--json")
        assert reply.returncode == 0, reply.stderr
        return json.loads(reply.stdout)["roots"]["project"]

    with listener.run(extra_env=env):
        dialer.configure(listener, endpoint=listener.address())
        with dialer.run(extra_env=env):
            dialer.ready()
            dialer.flush()
            confirmed_at = status(dialer)["last_checkpoint_unix_ms"]
            publication.with_suffix(".arm").touch()
            checkpoint.with_suffix(".arm").touch()
            payload = b"x" * (64 * 1024)
            # This gate measures a single complete upload. Creating an empty
            # file first can legitimately trigger a separate zero-byte install.
            staged_source = base / "staged-upload"
            staged_source.write_bytes(payload)
            staged_source.replace(dialer.root / "upload")
            try:
                wait_for(publication.with_suffix(".waiting").exists)
                root = status(dialer)
                assert root["phase"] == "transferring" and root["pending"], root
                assert root["durability"] == "unconfirmed" and root["pending_bytes"] is None
                assert root["journal"]["prepared_paths"] == 1
                staged = status(listener)
                assert staged["staged_bytes"] == len(payload)
                assert staged["active_stage_remaining_bytes"] == 0
                assert staged["durability"] == "unconfirmed"
                publication.with_suffix(".resume").touch()
                wait_for(checkpoint.with_suffix(".waiting").exists)
                root = status(dialer)
                assert root["last_checkpoint_unix_ms"] == confirmed_at
                assert root["journal"]["checkpoint_paths"] == 1 and root["durability"] == "unconfirmed"
            finally:
                publication.with_suffix(".resume").touch()
                checkpoint.with_suffix(".resume").touch()
            dialer.flush()
            assert content(listener.root / "upload", payload)
            completed = status(dialer)
            assert completed["durability"] == "confirmed" and completed["pending_bytes"] == 0
            assert completed["journal"]["checkpoint_paths"] == 0
    offline = status(dialer)
    assert offline["durability"] == "unknown"
    assert offline["last_checkpoint_unix_ms"] >= confirmed_at


def outstanding_after_disconnect(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / name, cleanup) for name in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    used = base / "before_checkpoint_send"
    env = {"FILEROACH_TEST_PAUSE_DIR": str(base)}

    def status():
        return json.loads(dialer.cli("status", "--json").stdout)["roots"]["project"]

    with listener.run(expected_exit=True) as process:
        address = listener.address()
        dialer.configure(listener, endpoint=address)
        with dialer.run(extra_env=env):
            dialer.ready()
            dialer.flush()
            used.with_suffix(".arm").touch()
            (dialer.root / "hold").write_text("must survive reconnect")
            try:
                wait_for(used.with_suffix(".waiting").exists)
                process.kill()
                assert process.wait(timeout=5) != 0
            finally:
                used.with_suffix(".resume").touch()
            wait_for(lambda: status()["state"] == "reconnecting")
            interrupted = status()
            assert interrupted["durability"] == "unconfirmed"
            assert interrupted["journal"]["checkpoint_paths"] == 1
            listener.configure(dialer, listen=address)
            with listener.run():
                listener.address()
                dialer.flush()
                assert content(listener.root / "hold", b"must survive reconnect")
                assert status()["durability"] == "confirmed"


def policy_observation(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / name, cleanup) for name in ("listener", "dialer"))
    listener.configure(dialer, listen=True, direction="receive", ignore=(".env.private",))
    dialer.configure(listener, endpoint="127.0.0.1:40441")

    def report(path):
        reply = dialer.cli("config", "--root", dialer.name, "--path", path, "--json")
        assert reply.returncode == 0, reply.stderr
        return json.loads(reply.stdout)

    assert report(".env.example")["peer_policy"] == "unavailable"
    missing_root = dialer.cli("config", "--path", ".env.example")
    assert missing_root.returncode == 2 and b"--root" in missing_root.stderr
    assert dialer.cli("state", "list", "--replica", "a" * 32).returncode == 2
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        dialer.config.write_text(dialer.config.read_text().replace(
            "ignore = []",
            'ignore = [{pattern = ".env.*", except = [".env.example", ".env.private", ".env.settings/template"]}]',
        ))
        (dialer.root / ".env.example").write_text("template")
        (dialer.root / ".env.private").write_text("keep local")
        with dialer.run():
            dialer.ready()
            dialer.flush()
            template = report(".env.example")
            assert template["peer_policy"] == "current"
            assert template["send"] and template["receive"] is False
            assert template["local_rules"] == [{"pattern": ".env.*", "effect": "exception"}]
            assert "directory" not in template
            parent = report(".env.settings")
            assert parent["send"] is False and parent["directory"]["send"] is True
            assert parent["local_rules"] == [{"pattern": ".env.*", "effect": "excluded"}]
            assert parent["directory"]["local_rules"] == [{"pattern": ".env.*", "effect": "exception"}]
            text = dialer.cli("config", "--root", dialer.name, "--path", ".env.settings")
            assert b"file  send excluded" in text.stdout and b"directory  send included" in text.stdout
            private = report(".env.private")
            assert private["send"] is False
            assert private["peer_rules"] == [{"pattern": ".env.private", "effect": "excluded"}]
            assert report(".fileroach/replica")["reserved"]
            assert content(listener.root / ".env.example", b"template")
            assert not (listener.root / ".env.private").exists()
    last = report(".env.private")
    assert last["peer_policy"] == "last_observed" and last["send"] is False


def unsupported_virtualenv_link(binary, base, cleanup):
    laptop, worker = (Peer(binary, base / name, cleanup) for name in ("laptop", "worker"))
    worker.configure(laptop, listen=True)
    path = "app/.venv/bin/python"
    with worker.run():
        laptop.configure(worker, endpoint=worker.address())
        with laptop.run():
            laptop.ready()
            link = worker.root / path
            link.parent.mkdir(parents=True)
            link.symlink_to("/usr/bin/python3.14")
            (worker.root / "report").write_text("test result")
            for peer in (laptop, worker):
                flushed = peer.cli("flush", "--root", peer.name, "--json", "--timeout", "10")
                assert flushed.returncode == 0, flushed.stderr
                skipped = json.loads(flushed.stdout)["skipped"]["project"]
                assert skipped == {"count": 1, "first_path": path}
                status = json.loads(peer.cli("status", "--json").stdout)["roots"]["project"]
                assert status["skipped"] == skipped and status["conflicts"] == 0
            assert content(laptop.root / "report", b"test result")
            assert link.is_symlink()
            assert not (laptop.root / path).is_symlink()
            text = laptop.cli("flush", "--timeout", "10")
            assert text.returncode == 0 and path.encode() in text.stdout
            (laptop.root / path).write_text("keep supported copy")
            assert laptop.cli("flush", "--timeout", "10").returncode == 2
            assert content(laptop.root / path, b"keep supported copy")
            assert link.is_symlink()
            link.unlink()
            laptop.flush()
            assert content(worker.root / path, b"keep supported copy")
        link.unlink()
        (laptop.root / path).unlink()
        one_shot_path = worker.root / "one-shot-link"
        one_shot_path.symlink_to("/usr/bin/python3.14")
        once = laptop.cli("sync", "--once", "--json", "--progress")
        assert once.returncode == 0, once.stderr
        assert b"project  Idle" in once.stderr and b"B staged locally" in once.stderr, once.stderr
        events = [json.loads(line) for line in once.stdout.splitlines()]
        assert any(event["type"] == "skipped" and event["skipped"]["first_path"] == "one-shot-link" for event in events)


def slow_keychain_notice(binary, base, cleanup):
    a, b = (Peer(binary, base / name, cleanup) for name in ("a", "b"))
    env = {"FILEROACH_TEST_SLOW_KEYCHAIN": "1"}
    a.configure(b, listen=True)
    with a.run(extra_env=env):
        a.address()
        lines = [json.loads(line) for line in a.log.read_text().splitlines()]
        assert [line["type"] for line in lines] == ["keychain_wait", "listening"], lines
    human = subprocess.run([binary, "identity"], env=a.env | env, capture_output=True, timeout=10)
    assert human.returncode == 0 and human.stdout.decode().strip() == a.key
    assert b"approve access" in human.stderr and len(human.stderr.splitlines()) == 1


def observable_seed(binary, base, cleanup, faults=False):
    source, receiver = (Peer(binary, base / name, cleanup) for name in ("source", "receiver"))
    for n in range(1024):
        (source.root / f"f{n}").write_bytes(b"data" * 2048)
    if faults:
        (base / "seed_progress.arm").touch()
    receiver.configure(source, listen=True)
    with receiver.run():
        source.configure(receiver, endpoint=receiver.address())
        from native_watch import watch, event
        monitor = cleanup.enter_context(watch(receiver, "--status"))
        event(monitor)
        with source.run(extra_env={"FILEROACH_TEST_PAUSE_DIR": str(base)}):
            def status(peer):
                return json.loads(peer.cli("status", "--json").stdout)["roots"]["project"]
            if faults:
                wait_for((base / "seed_progress.waiting").exists)
            observed = wait_for(lambda: (s if (s := status(receiver))["entries_processed"] > 0 else None))
            assert observed["last_progress_unix_ms"] and observed["staged_bytes"] > 0
            if faults:
                assert observed["phase"] == "transferring" and observed["pending"], observed
                wait_for(lambda: event(monitor)["roots"]["project"]["phase"] == "transferring")
                assert "bytes staged" in receiver.cli("status").stdout.decode()
                assert observed.get("last_checkpoint_unix_ms") is None
                (base / "seed_progress.resume").touch()
            source.flush()
            assert status(source)["phase"] == "synced"
            assert "synced" in source.cli("status").stdout.decode()
            before = status(receiver)["entries_processed"]
            for size in (128, 10 * 1024 * 1024):
                payload = b"z" * size
                # Publish a complete fixture to keep this a progress test.
                staged = base / "listener-source"
                staged.write_bytes(payload)
                staged.replace(receiver.root / "listener-change")
                source.flush()
                assert content(source.root / "listener-change", payload)
                current = status(receiver)
                assert current["entries_processed"] > before and not current["pending"], current
                before = current["entries_processed"]
            (receiver.root / "pipe").write_text("shared")
            source.flush()
            fifo = base / "pipe-stage"
            os.mkfifo(fifo)
            fifo.replace(receiver.root / "pipe")
            (receiver.root / "ok").write_text("arrived")
            wait_for(lambda: content(source.root / "ok", b"arrived"))
            for peer, side in [(source, "remote"), (receiver, "local")]:
                failed = peer.cli("flush", "--timeout", "10")
                message = (failed.stderr + failed.stdout).decode()
                assert failed.returncode == 2 and side in message and "pipe" in message, message
                assert "conflict list" in message
                snapshot = status(peer)
                assert snapshot["phase"] == "blocked" and snapshot["blocker"]["path"] == "pipe", snapshot
                assert snapshot["blocker"][f"{side}_unsupported"]
            restored = base / "pipe-restored"
            restored.write_text("shared")
            restored.replace(receiver.root / "pipe")
            source.flush()
            assert status(source)["blocker"] is None
            for peer in (source, receiver):
                def transitions():
                    events = map(json.loads, peer.log.read_text().splitlines())
                    return [(e["type"], e.get("conflicts", e.get("count"))) for e in events
                            if e["type"] in ("root_ready", "conflicts")]
                wait_for(lambda: len(transitions()) >= 3)
                assert transitions() == [("root_ready", 0), ("conflicts", 1), ("conflicts", 0)]


def independent_roots(binary, base, cleanup):
    a, b, offline = (Peer(binary, base / name, cleanup) for name in ("a", "b", "offline"))
    for peer in (a, b):
        (peer.directory / "results").mkdir()
    (a.directory / "waiting").mkdir()
    b.configure(a, listen=True)
    with b.config.open("a") as config:
        config.write('\n[roots.artifacts]\nlocal = "./results"\npeer = "remote"\n')
    with b.run():
        a.configure(b, endpoint=b.address())
        with socket.socket() as port:
            port.bind(("127.0.0.1", 0))
            offline_endpoint = f'fileroach://127.0.0.1:{port.getsockname()[1]}'
            with a.config.open("a") as config:
                config.write('\n[roots.artifacts]\nlocal = "./results"\npeer = "remote"\n'
                             f'[peers.offline]\npublic_key = "{offline.key}"\n'
                             f'endpoint = "{offline_endpoint}"\n'
                             '[roots.waiting]\nlocal = "./waiting"\npeer = "offline"\n')
            with a.run():
                expected = b"data from the artifacts root"
                (a.directory / "results" / "job").write_bytes(expected)
                wait_for(lambda: content(b.directory / "results" / "job", expected))
                result = a.cli("flush", "--root", "artifacts", "--timeout", "10")
                assert result.returncode == 0, (result.stdout, result.stderr)

                def project_ready():
                    roots = json.loads(a.cli("status", "--json").stdout)["roots"]
                    return roots if roots["project"]["state"] == "connected" else None

                status = wait_for(project_ready)
                assert status["artifacts"]["state"] == "connected"
                assert status["waiting"]["state"] != "connected"
                assert not (b.root / "job").exists()


def conflict_takeover(binary, base, cleanup):
    a = Peer(binary, base / "a", cleanup, name="source")
    b = Peer(binary, base / "b", cleanup, name="build")
    source, destination = a.root / "file", b.root / "file"
    source.write_bytes(b"common")
    b.configure(a, listen=True)
    with b.run():
        a.configure(b, endpoint=b.address())
        result = a.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
    source.write_bytes(b"edited on A")
    destination.write_bytes(b"edited on B")
    review = base / "review"
    with b.run():
        a.configure(b, endpoint=b.address())
        with a.run():
            a.ready()
            b.ready()
            for peer in (a, b):
                listed = peer.cli("conflict", "list", "--json")
                assert listed.returncode == 0, (listed.stdout, listed.stderr)
                assert json.loads(listed.stdout)["items"][0]["root"] == peer.name
                diff = peer.cli("diff", "--root", peer.name)
                assert diff.returncode == 2, (diff.stdout, diff.stderr)
            result = b.cli("conflict", "review", "build:file", "--output", review)
            assert result.returncode == 0, (result.stdout, result.stderr, b.log.read_text())
            assert content(review / "local", b"edited on B")
            assert content(review / "remote", b"edited on A")
            assert b.cli("flush", "--timeout", "10").returncode == 2

    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            a.ready()
            b.ready()
            result = b.cli("conflict", "resolve", "--review", review, "--keep", "local")
            assert result.returncode == 0, (result.stdout, result.stderr, b.log.read_text())
            b.flush()
            assert content(source, b"edited on B") and content(destination, b"edited on B")


def reject_removed_cli(binary, base):
    base.mkdir()
    config = base / "fileroach.toml"
    config.write_text('[roots.project]\nlocal = "."\nremote = "."\n'
                      'remote_endpoint = "ssh://unused.example/project"\n')
    for command in ("agent", "dial"):
        result = subprocess.run([binary, command, "--help"], capture_output=True, timeout=8)
        assert result.returncode == 2 and b"unrecognized subcommand" in result.stderr, result
    original = config.read_bytes()
    for arguments in (("sync", "--once"), ("config", "fmt")):
        result = subprocess.run([binary, "--config", config, *arguments], capture_output=True, timeout=8)
        assert result.returncode != 0 and b"remote_endpoint" in result.stderr, result
        assert config.read_bytes() == original


def reconcile_model(binary, base, cleanup):
    local, peer = (Peer(binary, base / name, cleanup) for name in ("local", "peer"))
    model = [dict(common=None, local=None, peer=None) for _ in range(5)]
    paths = [f"file-{index}" for index in range(len(model))]
    random = 0x4821_A9ED
    mask = (1 << 64) - 1

    def next_random():
        nonlocal random
        random ^= (random << 13) & mask
        random ^= random >> 7
        random ^= (random << 17) & mask
        return random

    def mutate(side, root, index):
        action = next_random() % 7
        path = root / paths[index]
        if action == 0 and model[index][side] is not None:
            path.unlink()
            model[index][side] = None
        elif action in (1, 2):
            value = str(next_random())
            path.write_text(value)
            model[index][side] = value

    def rename(side, root):
        source = next_random() % len(model)
        destination = next_random() % len(model)
        if model[source][side] is not None and model[destination][side] is None:
            (root / paths[source]).rename(root / paths[destination])
            model[destination][side], model[source][side] = model[source][side], None

    peer.configure(local, listen=True)
    with peer.run():
        local.configure(peer, endpoint=peer.address())
        for round_number in range(40):
            for index in range(len(model)):
                mutate("local", local.root, index)
                mutate("peer", peer.root, index)
            rename("local", local.root)
            rename("peer", peer.root)
            if round_number % 11 == 3:
                continue

            conflict = False
            for state in model:
                if state["local"] == state["peer"]:
                    state["common"] = state["local"]
                elif state["local"] == state["common"]:
                    state["local"] = state["common"] = state["peer"]
                elif state["peer"] == state["common"]:
                    state["peer"] = state["common"] = state["local"]
                else:
                    conflict = True

            result = local.once()
            assert result.returncode == (2 if conflict else 0), (round_number, result)
            for name, state in zip(paths, model):
                for side, root in (("local", local.root), ("peer", peer.root)):
                    path = root / name
                    observed = path.read_text() if path.is_file() else None
                    assert observed == state[side], (round_number, side, name, observed, state)


def scoped_ignore_obstruction(binary, base, cleanup, private_name=".env", tracked_dir=".env"):
    listener, dialer = (Peer(binary, base / side, cleanup) for side in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    (listener.root / private_name).write_text("private")
    (dialer.root / tracked_dir).mkdir()
    (dialer.root / tracked_dir / "template").write_text("tracked template")
    (dialer.root / "independent").write_text("available")
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        config = dialer.config.read_text().replace(
            "ignore = []", f'ignore = [{{pattern = ".env*", except = ["{tracked_dir}/template"]}}]')
        dialer.config.write_text(config)
        with dialer.run():
            wait_for(lambda: content(listener.root / "independent", b"available"))
            blocked = dialer.cli("flush", "--timeout", "5")
            assert blocked.returncode == 2, (blocked.stdout, blocked.stderr)
            assert f'"project:{tracked_dir}"'.encode() in dialer.cli("conflict", "list").stdout
            assert content(listener.root / private_name, b"private")
            assert content(dialer.root / tracked_dir / "template", b"tracked template")
            (listener.root / private_name).unlink()
            dialer.flush()
            assert content(listener.root / tracked_dir / "template", b"tracked template")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--faults", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="fileroach-native.") as temporary, ExitStack() as cleanup:
        base = Path(temporary)
        git_staging(binary, base / "git", cleanup, args.faults)
        shared_git_locks(binary, base / "git-locks", cleanup)
        continuous_appends(binary, base / "appends", cleanup)
        a, b = sorted((Peer(binary, base / name, cleanup) for name in ("a", "b")),
                      key=lambda peer: b64decode(peer.key, validate=True))
        scoped_ignore_obstruction(binary, base / "scoped-ignore", cleanup)
        probe = base / "case-probe"
        probe.touch()
        if (base / "CASE-PROBE").exists():
            scoped_ignore_obstruction(binary, base / "scoped-alias", cleanup, ".ENV")
        folded_probe = base / "case-ß"
        folded_probe.touch()
        if (base / "case-ss").exists():
            scoped_ignore_obstruction(binary, base / "scoped-unicode-alias", cleanup, ".env.ß", ".env.ss")
        cache_locations(binary, base / "cache-locations")
        state_management(binary, base / "state-management", cleanup)
        unauthorized = Peer(binary, base / "unknown", cleanup)
        (a.root / "from-a").write_bytes(b"from the listener\n")
        (b.root / "from-b").write_bytes(b"from the dialing peer\n")
        (a.root / ".git").mkdir()
        (a.root / ".git/HEAD").write_bytes(b"ref: refs/heads/main\n")
        (a.root / ".env.example").write_bytes(b"MODE=development\n")
        (b.root / ".env").write_bytes(b"MODE=test\n")
        (b.root / ".env.local").write_bytes(b"MODE=local\n")
        (a.root / ".fileroach").mkdir(mode=0o700)
        (a.root / ".fileroach/local-only").write_bytes(b"local scratch\n")
        (a.root / "fileroach.toml").write_bytes(b"# local config\n")
        a.configure(b, listen=True, ignore=(".env.local",))
        with a.run():
            address = a.address()
            unauthorized.configure(a, endpoint=address)
            result = unauthorized.once()
            assert result.returncode != 0 and not list(unauthorized.root.iterdir())
            host, port = address.rsplit(":", 1)
            with socket.create_connection((host, int(port)), timeout=5) as unencrypted:
                unencrypted.sendall(b"\x00\x10" + b"plaintext".ljust(16))
                assert unencrypted.recv(1) == b""
            b.configure(a, endpoint=address, remote_root="other-root")
            assert b.once().returncode != 0
            assert not (b.root / "from-a").exists()
            b.configure(a, endpoint=address)
            assert b.once().returncode == 0
            assert content(b.root / "from-a", b"from the listener\n")
            assert content(b.root / ".git/HEAD", b"ref: refs/heads/main\n")
            assert content(b.root / ".env.example", b"MODE=development\n")
            assert content(a.root / ".env", b"MODE=test\n")
            assert not (a.root / ".env.local").exists()
            assert not (b.root / ".fileroach/local-only").exists()
            assert not (b.root / "fileroach.toml").exists()
            with b.run():
                a.ready()
                b.ready()
                wait_for(lambda: content(a.root / "from-b", b"from the dialing peer\n"))
                wait_for(lambda: content(b.root / "from-a", b"from the listener\n"))

                def root_status(peer):
                    return json.loads(peer.cli("status", "--json").stdout)["roots"][peer.name]

                first_checkpoint = {peer: root_status(peer).get("last_checkpoint_unix_ms", 0)
                                    for peer in (a, b)}
                (a.root / ".git/HEAD").write_bytes(b"ref: refs/heads/task\n")
                a.flush()
                assert content(b.root / ".git/HEAD", b"ref: refs/heads/task\n")

                def status_for_change(peer, path, action):
                    root = root_status(peer)
                    change = root.get("last_change", {})
                    return (change.get("path") == path and change.get("action") == action
                            and change["unix_ms"] >= first_checkpoint[peer]
                            and root.get("last_checkpoint_unix_ms", 0) > first_checkpoint[peer])

                wait_for(lambda: status_for_change(a, ".git/HEAD", "send"))
                wait_for(lambda: status_for_change(b, ".git/HEAD", "receive"))
                (b.root / ".env").write_bytes(b"MODE=production\n")
                b.flush()
                assert content(a.root / ".env", b"MODE=production\n")
                wait_for(lambda: status_for_change(b, ".env", "send"))
                wait_for(lambda: status_for_change(a, ".env", "receive"))

        (a.root / "from-b").unlink()
        (b.root / "from-a").write_bytes(b"changed while offline\n")
        b.configure(a, listen=True)
        with b.run():
            a.configure(b, endpoint=b.address(), ignore=(".env.local",))
            with a.run():
                wait_for(lambda: not (b.root / "from-b").exists())
                wait_for(lambda: content(a.root / "from-a", b"changed while offline\n"))

        (b.root / "forbidden").write_bytes(b"B may not send this\n")
        (a.root / "permitted").write_bytes(b"A may send this\n")
        b.configure(a, listen=True, direction="receive")
        with b.run():
            a.configure(b, endpoint=b.address(), direction="send", ignore=(".env.local",))
            with a.run():
                wait_for(lambda: content(b.root / "permitted", b"A may send this\n"))
                assert not (a.root / "forbidden").exists()

        if args.faults:
            revoke_staged_download(binary, base / "revoked-single", cleanup, count=1, once=False)
            revoke_staged_download(binary, base / "revoked-batch", cleanup, count=3, once=True)
            lost_acknowledgment(binary, base / "recovery", cleanup, "receiver.before_ack")
            lost_acknowledgment(binary, base / "independent-edit", cleanup, "receiver.before_ack",
                                independent_edit=True)
            lost_acknowledgment(binary, base / "checkpoint", cleanup, "checkpoint.after_mirror_commit")
            lost_acknowledgment(binary, base / "deferred-checkpoint", cleanup, "checkpoint.before_send",
                                sender_crash=True)
            recover_installed_batches(binary, base / "batch-ack", cleanup, receiver_crash=True)
            recover_installed_batches(binary, base / "batch-history", cleanup, receiver_crash=False)
            recover_partial_batch(binary, base / "partial-batch", cleanup)
            atomic_save_races(binary, base / "atomic-save", cleanup)
            download_races(binary, base / "download-races", cleanup)
            flush_reconnect(binary, base / "flush-reconnect", cleanup)
            recover_fresh_batch(binary, base / "fresh-batch", cleanup)
            recover_nonreplacement(binary, base / "before-staging", cleanup,
                                   "receiver.before_transfer", create=True)
            for install_by_dialer in (False, True):
                for create in (False, True):
                    for phase in ("before", "after"):
                        install = "create" if create else "delete"
                        recover_nonreplacement(binary, base / f"{install_by_dialer}-{phase}-{install}",
                                               cleanup, f"receiver.{phase}_{install}_rename",
                                               create=create, install_by_dialer=install_by_dialer)
        simultaneous_dial(binary, base / "simultaneous", cleanup)
        policy_observation(binary, base / "policy", cleanup)
        unsupported_virtualenv_link(binary, base / "virtualenv", cleanup)
        if args.faults and sys.platform == "darwin":
            slow_keychain_notice(binary, base / "keychain-notice", cleanup)
        observable_seed(binary, base / "progress", cleanup, args.faults)
        if args.faults:
            observable_upload(binary, base / "upload-progress", cleanup)
            outstanding_after_disconnect(binary, base / "unconfirmed-work", cleanup)
        independent_roots(binary, base / "independent", cleanup)
        checkpoint_takeover(binary, base / "takeover", cleanup)
        replace_peer_key(binary, base / "replacement-key", cleanup)
        parallel_roots(binary, base / "parallel", cleanup)
        live_reload(binary, base / "reload", cleanup)
        live_revocation(binary, base / "revocation", cleanup)
        conflict_takeover(binary, base / "conflict", cleanup)
        previews_and_listener_events(binary, base / "preview", cleanup)
        root_validation(binary, base / "root-validation")
        config_formatting(binary, base / "formatting")
        from native_watch import offline_path_registration, replica_replacement, run as watch_recovery
        watch_recovery(binary, base / "watch", cleanup, args.faults)
        replica_replacement(binary, base / "watch-replica", cleanup)
        if args.faults:
            offline_path_registration(binary, base / "watch-offline", cleanup)
        live_bursts(binary, base / "bursts", cleanup)
        shutdown_flush(binary, base / "shutdown", cleanup)
        reject_removed_cli(binary, base / "removed-cli")
        reconcile_model(binary, base / "model", cleanup)

    print("Native encryption, admission, dial reversal, policy, and conflict review passed.")


if __name__ == "__main__":
    main()
