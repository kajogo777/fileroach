"""Run against a fault-injection build. No keychain, bucket, or cloud credentials."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile

from native_peers import Peer, wait_for, content


class Sandbox(Peer):
    def __init__(self, binary, directory, bucket=None):
        self.binary = binary
        self.directory = directory
        self.root = directory / "root"
        self.root.mkdir(parents=True)
        self.state = directory / "state"
        self.state.mkdir(mode=0o700)
        key = self.state / "sandbox.key"
        key.write_bytes(os.urandom(32))
        key.chmod(0o600)
        self.config = directory / "fileroach.toml"
        self.log = directory / "events"
        self.name = "project"
        self.env = os.environ | {"FILEROACH_STATE_DIR": str(self.state),
                                 "FILEROACH_SANDBOX_PEER": "1"}
        self.env.pop("FILEROACH_TEST_INBOX", None)
        if bucket is not None:
            self.env["FILEROACH_TEST_INBOX"] = str(bucket)
        self.key = subprocess.check_output([binary, "identity"], env=self.env, text=True).strip()


def exercise(binary, base, store, history):
    bucket = base / "bucket"
    bucket.mkdir()
    agent = Sandbox(binary, base / "agent", bucket)
    laptop = Sandbox(binary, base / "laptop", bucket)
    agent.configure(laptop, listen=True, ignore=[".env"])
    laptop.history = history
    if history:
        (agent.root / "old").write_text("old")
    with agent.run():
        laptop.configure(agent, endpoint=agent.address())
        args = ["bootstrap", store]
        if store.startswith("s3://"):
            args += ["--region", "us-west-2"]
        original = laptop.config.read_bytes()
        for provider, command in (("s3", b"aws s3 mb"), ("vercel-blob", b"vercel blob create-store")):
            instructions = laptop.cli("bootstrap", provider + "://", "--help")
            assert instructions.returncode == 0, instructions
            assert command in instructions.stdout and b"--root" in instructions.stdout
        assert not list(bucket.iterdir()) and laptop.config.read_bytes() == original
        bucket.rmdir()
        failed = laptop.cli(*args)
        assert failed.returncode and b"Configuration unchanged" in failed.stderr, failed
        assert laptop.config.read_bytes() == original
        bucket.mkdir()
        setup = laptop.cli(*args)
        assert setup.returncode == 0 and b"inbox ready" in setup.stdout, setup
        configured = laptop.config.read_bytes()
        assert store.encode() in configured
        repeat = laptop.cli(*args, "--json")
        assert repeat.returncode == 0 and not json.loads(repeat.stdout)["changed"], repeat
        assert laptop.cli("bootstrap", "s3://different-store").returncode
        assert laptop.config.read_bytes() == configured
        probes = set(bucket.iterdir())
        assert len(probes) == 2 and all(obj.stat().st_size == 32 for obj in probes)
        with laptop.run():
            laptop.ready()
            laptop.flush()
            if history:
                assert content(laptop.root / "old", b"old")
        if history:
            (agent.root / "old").unlink()
        (agent.root / ".env").write_text("ignored")
        (agent.root / "new").write_bytes(b"private-code" * 10000)
        agent.flush()
        assert set(bucket.iterdir()) - probes
        (agent.root / "new").write_bytes(b"final")
        agent.flush()
        for obj in bucket.iterdir():
            assert b"private-code" not in obj.read_bytes()
    shutil.rmtree(agent.directory)
    point = "inbox.after_install"
    marker = base / "crash"
    with laptop.run(expected_exit=True, extra_env={"FILEROACH_TEST_CRASH_AT": point,
                                                   "FILEROACH_TEST_CRASH_MARKER": str(marker)}) as proc:
        assert proc.wait(timeout=15) == -signal.SIGKILL
        assert marker.read_text() == point
    with laptop.run():
        wait_for(lambda: content(laptop.root / "new", b"final"))
        assert not (laptop.root / "old").exists()
        assert not (laptop.root / ".env").exists()
        wait_for(lambda: laptop.cli("status", "--json").returncode == 0)
        drained = laptop.cli("drain")
        assert drained.returncode == 0, (drained.stdout, drained.stderr)


def reconnect(binary, base, receiver_dials, conflict):
    bucket = base / "bucket"
    bucket.mkdir()
    agent = Sandbox(binary, base / "agent", bucket)
    laptop = Sandbox(binary, base / "laptop", bucket)

    def configure(receiver_address=None, agent_address=None):
        agent.configure(laptop, listen=receiver_address is None, endpoint=receiver_address)
        laptop.configure(agent, listen=agent_address is None, endpoint=agent_address)
        laptop.config.write_text('inbox = "mine"\n' + laptop.config.read_text()
                                 + '\n[stores.mine]\nurl = "s3://test-bucket"\n')

    configure()
    for name in ("file", "removed"):
        (agent.root / name).write_text("original")
    with agent.run():
        configure(agent_address=agent.address())
        with laptop.run():
            laptop.ready()
            laptop.flush()
        (agent.root / "file").write_text("published")
        (agent.root / "removed").unlink()
        (agent.root / "created").write_text("published")
        agent.flush()
    # Both processes restart. The sender no longer holds its upload grant.
    with laptop.run():
        wait_for(lambda: content(laptop.root / "file", b"published"))
        wait_for(lambda: laptop.cli("status", "--json").returncode == 0)
        drained = laptop.cli("drain")
        assert drained.returncode == 0, (drained.stdout, drained.stderr)
        assert not (laptop.root / "removed").exists()
        assert content(laptop.root / "created", b"published")
    for name in ("file", "removed"):
        (agent.root / name).write_text("original")
    (agent.root / "created").unlink()
    (laptop.root / "independent").write_text("local")
    if conflict:
        (laptop.root / "file").write_text("independent edit")

    point = "inbox.after_adoption"
    marker = base / "crash"
    fault = {"FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)}
    listener, dialer = (agent, laptop) if receiver_dials else (laptop, agent)
    for crash in (True, False):
        configure()
        def run(peer):
            inject = crash and peer is laptop
            return peer.run(expected_exit=inject, extra_env=fault if inject else None)
        with run(listener) as server:
            if receiver_dials:
                configure(agent_address=agent.address())
            else:
                configure(receiver_address=laptop.address())
            with run(dialer) as client:
                if crash:
                    proc = client if receiver_dials else server
                    assert proc.wait(timeout=15) == -signal.SIGKILL
                    assert marker.read_text() == point
                    continue
                wait_for(lambda: content(agent.root / "independent", b"local"))
                wait_for(lambda: content(laptop.root / "removed", b"original"))
                wait_for(lambda: not (laptop.root / "created").exists())
                if conflict:
                    assert laptop.cli("flush", "--timeout", "3").returncode != 0
                    assert content(laptop.root / "file", b"independent edit")
                else:
                    laptop.flush()
                    assert content(laptop.root / "file", b"original")
                assert content(agent.root / "file", b"original")


def double_offer(binary, base):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    def offer(peer):
        peer.config.write_text('inbox = "mine"\n' + peer.config.read_text()
                               + '\n[stores.mine]\nurl = "s3://test-bucket"\n')
        (peer.root / "file").write_text(peer.directory.name)
    a.configure(b, listen=True)
    offer(a)
    with a.run():
        b.configure(a, endpoint=a.address())
        offer(b)
        with b.run():
            wait_for(lambda: "both peers configured an inbox" in b.log.read_text())
            assert not list(bucket.iterdir())
            assert content(a.root / "file", b"a") and content(b.root / "file", b"b")


def multipart(binary, base):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        assert b.cli("bootstrap", "s3://test-bucket", "--region", "us-east-1").returncode == 0
        probes = set(bucket.iterdir())
        with b.run():
            b.ready()
            b.flush()
        data = b"multi-part-data!" * (2 * 1024 * 1024 + 1)
        (a.root / "large").write_bytes(data)
        (a.root / "small").write_bytes(b"another file")
        a.flush()
        parts = sorted(set(bucket.iterdir()) - probes)
        assert len(parts) == 2, parts
        (a.root / "later").write_bytes(b"after large checkpoint")
        a.flush()
    shutil.rmtree(a.directory)
    # No early install, even with valid first and subsequent committed objects.
    last = parts[-1].read_bytes()
    parts[-1].unlink()
    for invalid in (None, last[:-1], b"bad" + last[3:]):
        if invalid is not None:
            parts[-1].write_bytes(invalid)
        with b.run():
            wait_for(lambda: b.cli("status").returncode == 0)
            assert b.cli("drain").returncode != 0
            assert not any((b.root / name).exists() for name in ("small", "large", "later")), list(b.root.iterdir())
    parts[-1].write_bytes(last)
    # Reject a local conflict before installing any other file.
    (b.root / "small").write_bytes(b"independent")
    with b.run():
        wait_for(lambda: b.cli("status").returncode == 0)
        assert b.cli("drain").returncode != 0
        assert content(b.root / "small", b"independent") and not (b.root / "large").exists()
    (b.root / "small").unlink()
    # Restart between file installation and recording cursor advancement.
    with b.run(expected_exit=True, extra_env={"FILEROACH_TEST_CRASH_AT": "inbox.after_install",
                                             "FILEROACH_TEST_CRASH_MARKER": str(base / "crash")}) as proc:
        assert proc.wait(timeout=45) == -signal.SIGKILL
    with b.run():
        wait_for(lambda: b.cli("status").returncode == 0)
        wait_for(lambda: content(b.root / "later", b"after large checkpoint"), timeout=45)
        assert b.cli("drain").returncode == 0
        assert content(b.root / "large", data) and content(b.root / "small", b"another file")


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions")
    with tempfile.TemporaryDirectory() as tmp:
        double_offer(sys.argv[1], Path(tmp))
    with tempfile.TemporaryDirectory() as tmp:
        multipart(sys.argv[1], Path(tmp))
    for url, enabled in [("s3://test-bucket", False), ("vercel-blob://test", True)]:
        with tempfile.TemporaryDirectory() as tmp:
            exercise(sys.argv[1], Path(tmp), url, enabled)

    for receiver_dials in (False, True):
        for conflict in (False, True):
            with tempfile.TemporaryDirectory() as tmp:
                reconnect(sys.argv[1], Path(tmp), receiver_dials, conflict)
