"""Run against a fault-injection build. No keychain, bucket, or cloud credentials."""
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
        laptop.config.write_text('inbox = "personal"\n' + laptop.config.read_text()
                                 + f'\n[stores.personal]\nurl = "{store}"\n')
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
        assert list(bucket.iterdir())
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


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions")
    with tempfile.TemporaryDirectory() as tmp:
        double_offer(sys.argv[1], Path(tmp))
    for url, enabled in [("s3://test-bucket", False), ("vercel-blob://test", True)]:
        with tempfile.TemporaryDirectory() as tmp:
            exercise(sys.argv[1], Path(tmp), url, enabled)

    for receiver_dials in (False, True):
        for conflict in (False, True):
            with tempfile.TemporaryDirectory() as tmp:
                reconnect(sys.argv[1], Path(tmp), receiver_dials, conflict)
