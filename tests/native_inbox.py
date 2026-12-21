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

    def wait_active(self):
        # Status also succeeds when it reads an inactive service's journal.
        # Wait for the control socket before testing a drain or flush result.
        def active():
            result = self.cli("status", "--json")
            return result.returncode == 0 and json.loads(result.stdout)["active"]
        wait_for(active)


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
            assert instructions.stdout.index(b"No fixed upload count") < instructions.stdout.index(command)
            assert b"24 hours" in instructions.stdout and b"8 GiB" not in instructions.stdout
        assert not list(bucket.iterdir()) and laptop.config.read_bytes() == original
        bucket.rmdir()
        failed = laptop.cli(*args)
        assert failed.returncode and b"Configuration unchanged" in failed.stderr, failed
        assert laptop.config.read_bytes() == original
        bucket.mkdir()
        setup = laptop.cli(*args)
        assert setup.returncode == 0 and b"inbox ready" in setup.stdout, setup
        assert setup.stderr.index(b"No fixed upload count") < setup.stderr.index(b"Checking upload")
        configured = laptop.config.read_bytes()
        assert store.encode() in configured
        repeat = laptop.cli(*args, "--json")
        assert repeat.returncode == 0 and not json.loads(repeat.stdout)["changed"], repeat
        assert laptop.cli("bootstrap", "s3://different-store").returncode
        assert laptop.config.read_bytes() == configured
        probes = set(bucket.iterdir())
        assert len(probes) == 4 and all(obj.stat().st_size == 32 for obj in probes)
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
        laptop.wait_active()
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
    # Both processes restart. The grant survives the sender restart.
    with laptop.run():
        wait_for(lambda: content(laptop.root / "file", b"published"))
        laptop.wait_active()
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


def slow_grant(binary, base):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        b.config.write_text('inbox="mine"\n' + b.config.read_text() +
                            '\n[stores.mine]\nurl="s3://test-bucket"\n')
        with b.run(extra_env={"FILEROACH_TEST_GRANT_DELAY_SECONDS": "38"}):
            wait_for(lambda: '"type":"root_ready"' in b.log.read_text(), timeout=50)
            b.flush()
            assert "timed out" not in a.log.read_text()
        (a.root / "after").write_text("saved")
        a.flush()
    with b.run():
        wait_for(lambda: content(b.root / "after", b"saved"))


def initial_grant_crash(binary, base, receiver_dials):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    def configure(sender=None, receiver=None):
        a.configure(b, listen=receiver is None, endpoint=receiver)
        b.configure(a, listen=sender is None, endpoint=sender)
        b.config.write_text('inbox="mine"\n' + b.config.read_text() +
                            '\n[stores.mine]\nurl="s3://test-bucket"\n')
    configure()
    listener, dialer = (a, b) if receiver_dials else (b, a)
    marker = base / "crash"
    point = "inbox.before_sender_save"
    def run(peer):
        fault = peer is a
        env = {"FILEROACH_TEST_CRASH_AT": point, "FILEROACH_TEST_CRASH_MARKER": str(marker)}
        return peer.run(expected_exit=fault, extra_env=env if fault else None)
    with run(listener) as server:
        if receiver_dials:
            configure(sender=a.address())
        else:
            configure(receiver=b.address())
        with run(dialer) as client:
            assert (server if receiver_dials else client).wait(timeout=15) == -signal.SIGKILL
            assert marker.read_text() == point
    assert not list(a.state.glob("*.sender"))
    with b.run():
        b.wait_active()
        assert b.cli("drain").returncode == 0
        report = json.loads(b.cli("status", "--json").stdout)["roots"]["project"]["inbox"]
        assert report["state"] == "negotiating" and report["expires"] is None, report
    configure()
    with a.run():
        configure(sender=a.address())
        with b.run():
            b.ready()
            b.flush()
            wait_for(lambda: json.loads(b.cli("status", "--json").stdout)["roots"]["project"]["inbox"]["state"] == "ready")


def retire_stream(binary, base, mode):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    def configure(sender=None, receiver=None, direction="both"):
        a.configure(b, listen=receiver is None, endpoint=receiver, direction=direction)
        b.configure(a, listen=sender is None, endpoint=sender)
        for peer in ([a, b] if mode == "inherited" else [b]):
            peer.config.write_text('inbox="mine"\n' + peer.config.read_text() +
                                   '\n[stores.mine]\nurl="s3://test-bucket"\n')
    direction = "send" if mode == "inherited" else "both"
    configure(direction=direction)
    src, dst = a.root / "file", b.root / "file"
    src.write_text("keep")
    with a.run():
        configure(sender=a.address(), direction=direction)
        with b.run():
            b.ready()
            b.flush()
        src.unlink()
        a.flush()
    if mode == "inherited":
        with b.run():
            wait_for(lambda: not dst.exists())
        return
    saved, = bucket.iterdir()
    hidden = base / "hidden"
    saved.rename(hidden)
    src.write_text("keep")
    if mode == "policy":
        configure(direction="send")
        with a.run():
            configure(sender=a.address(), direction="send")
            with b.run():
                b.ready()
                b.flush()
        configure()
        src.write_text("after revert")
        with a.run():
            a.address()
            assert a.cli("flush", "--timeout", "3").returncode != 0
        assert not list(bucket.iterdir())
        return
    configure()
    listener, dialer = (a, b) if mode == "receiver" else (b, a)
    with listener.run():
        if mode == "receiver":
            configure(sender=a.address())
        else:
            configure(receiver=b.address())
        def once():
            result = dialer.once()
            if b"already has a session" in result.stderr:
                return False
            assert result.returncode == 0, result.stderr
            return True
        wait_for(once)
        wait_for(lambda: not list(b.state.glob("inbox-v2-*.json")))
    hidden.rename(saved)
    with b.run():
        b.wait_active()
        assert b.cli("drain").returncode != 0
        assert content(dst, b"keep")


def interrupted_handoff(binary, base):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    a.configure(b, listen=True)
    def configure():
        b.configure(a, endpoint=a.address())
        b.config.write_text('inbox="mine"\n' + b.config.read_text() +
                            '\n[stores.mine]\nurl="s3://test-bucket"\n')
    with a.run():
        configure()
        with b.run():
            b.ready()
            b.flush()
        (a.root / "file").write_text("confirmed")
        a.flush()
    with b.run(extra_env={"FILEROACH_TEST_FAIL_CURSOR_ADVANCE": "1"}):
        wait_for(lambda: content(b.root / "file", b"confirmed"))
        assert b.cli("drain").returncode != 0
        report = json.loads(b.cli("status", "--json").stdout)["roots"]["project"]["inbox"]
        assert report["pending"] and report["applied"] == 0, report
    with b.run():
        b.wait_active()
        drained = b.cli("drain")
        assert drained.returncode == 0, drained.stderr
    cursor, = b.state.glob("inbox-v2-*.json")
    old = cursor.read_bytes()
    marker = base / "crash"
    point = "inbox.before_handoff_reply"
    # The receiver coordinates after adoption. Kill the other process
    # after it observes settlement but before it confirms the stream.
    with a.run(expected_exit=True, extra_env={"FILEROACH_TEST_CRASH_AT": point,
                                             "FILEROACH_TEST_CRASH_MARKER": str(marker)}) as proc:
        configure()
        with b.run():
            assert proc.wait(timeout=15) == -signal.SIGKILL
            assert marker.read_text() == point
    assert cursor.read_bytes() == old
    with a.run():
        configure()
        with b.run():
            b.ready()
            b.flush()
            assert json.loads(cursor.read_bytes())["prefix"] != json.loads(old)["prefix"]
            assert content(b.root / "file", b"confirmed")
            assert not list(b.state.glob("*.verified"))


def recover_tail(binary, base, receiver_dials, crash):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    def configure(sender=None, receiver=None):
        a.configure(b, listen=receiver is None, endpoint=receiver)
        b.configure(a, listen=sender is None, endpoint=sender)
        b.config.write_text('inbox="mine"\n' + b.config.read_text() +
                            '\n[stores.mine]\nurl="s3://test-bucket"\n')
    configure()
    src, dst = a.root / "file", b.root / "file"
    src.write_text("initial")
    with a.run():
        configure(sender=a.address())
        with b.run():
            b.ready()
            b.flush()
        src.write_text("first")
        a.flush()
    receipt, = bucket.iterdir()
    good = receipt.read_bytes()
    receipt.write_bytes((1).to_bytes(8, "big") + good[8:])
    with b.run():
        b.wait_active()
        failed = b.cli("drain")
        assert failed.returncode and b"missing checkpoint 1" in failed.stderr, failed.stderr
        assert dst.read_text() == "initial"
    receipt.write_bytes(good)
    with b.run():
        wait_for(lambda: content(dst, b"first"))
        assert b.cli("drain").returncode == 0
    cursor, = b.state.glob("inbox-v2-*.json")
    src.write_text("second")
    with a.run():
        a.address()
        a.flush()
    assert len(list(bucket.iterdir())) == 2
    dst.write_text("independent")
    (b.root / "unrelated").write_text("live change")
    configure()
    listener, dialer = (a, b) if receiver_dials else (b, a)
    marker = base / "crash"
    def run(peer):
        fault = peer is b and crash
        env = {"FILEROACH_TEST_CRASH_AT": "inbox.after_adoption",
               "FILEROACH_TEST_CRASH_MARKER": str(marker)}
        return peer.run(expected_exit=fault, extra_env=env if fault else None)
    with run(listener) as server:
        if receiver_dials:
            configure(sender=a.address())
        else:
            configure(receiver=b.address())
        with run(dialer) as client:
            if crash:
                assert (client if receiver_dials else server).wait(timeout=15) == -signal.SIGKILL
                assert marker.read_text() == "inbox.after_adoption"
            else:
                wait_for(lambda: '"type":"conflict' in b.log.read_text() or
                         '"conflicts":1' in b.log.read_text())
                wait_for(lambda: content(a.root / "unrelated", b"live change"))
                assert b.cli("flush", "--timeout", "3").returncode != 0
    assert cursor.exists() and dst.read_text() == "independent"
    dst.write_text("first")
    with b.run():
        b.wait_active()
        result = b.cli("drain")
        assert result.returncode == 0, result.stderr
        assert content(dst, b"second")
        assert json.loads(cursor.read_bytes())["next"] == 2
    # A second adoption must mirror the extended prefix, even if the first
    # reconnect crashed with a pending journal mirror.
    configure()
    with a.run():
        configure(sender=a.address())
        with b.run():
            b.ready()
            b.flush()
            assert content(dst, b"second") and content(src, b"second")
            for root in (a.root, b.root):
                assert content(root / "unrelated", b"live change")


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
        assert len(parts) == 6, parts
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
            b.wait_active()
            assert b.cli("drain").returncode != 0
            assert not any((b.root / name).exists() for name in ("small", "large", "later")), list(b.root.iterdir())
    parts[-1].write_bytes(last)
    # Reject a local conflict before installing any other file.
    (b.root / "small").write_bytes(b"independent")
    with b.run():
        b.wait_active()
        assert b.cli("drain").returncode != 0
        assert content(b.root / "small", b"independent") and not (b.root / "large").exists()
    (b.root / "small").unlink()
    # Restart between file installation and recording cursor advancement.
    with b.run(expected_exit=True, extra_env={"FILEROACH_TEST_CRASH_AT": "inbox.after_install",
                                             "FILEROACH_TEST_CRASH_MARKER": str(base / "crash")}) as proc:
        assert proc.wait(timeout=45) == -signal.SIGKILL
    with b.run():
        b.wait_active()
        wait_for(lambda: content(b.root / "later", b"after large checkpoint"), timeout=45)
        assert b.cli("drain").returncode == 0
        assert content(b.root / "large", data) and content(b.root / "small", b"another file")


def sender_crash(binary, base, point, expire=False, change=None):
    bucket = base / "bucket"
    bucket.mkdir()
    a, b = (Sandbox(binary, base / name, bucket) for name in ("a", "b"))
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        b.config.write_text('inbox="mine"\n' + b.config.read_text() +
                            '\n[stores.mine]\nurl="s3://test-bucket"\n')
        with b.run():
            b.ready()
            b.flush()
    state = next(a.state.glob("*.sender"))
    before = json.loads(state.read_bytes())
    marker = base / "crash"
    (a.root / "private").write_bytes(b"secret-value" * 9000)
    with a.run(expected_exit=True, extra_env={"FILEROACH_TEST_CRASH_AT": point,
                                             "FILEROACH_TEST_CRASH_MARKER": str(marker)}) as proc:
        assert proc.wait(timeout=20) == -signal.SIGKILL
        assert marker.read_text() == point
    pending = json.loads(state.read_bytes())
    assert pending["stage"] is not None
    for ext in [".wire", ".spool"]:
        assert b"secret-value" not in state.with_suffix(ext).read_bytes()
    if point in ["inbox.before_commit", "inbox.after_commit_put"]:
        assert pending["chain"] != before["chain"]
    else:
        assert pending["chain"] == before["chain"]
    (a.root / "private").write_bytes(b"next")
    if expire:
        pending["grant"]["issued"] = 0
        pending["until"] = pending["grant"]["until"] = 1
        state.write_text(json.dumps(pending))
        with a.run():
            address = a.address()
            blocked = a.cli("flush", "--timeout", "3")
            assert blocked.returncode and b"expired" in blocked.stderr, blocked.stderr
            assert not list(bucket.glob("*-commit-*"))
            assert json.loads(state.read_bytes()) == pending
            assert json.loads(a.cli("status", "--json").stdout)["roots"]["project"]["inbox"]["pending"]
            b.config.write_text(b.config.read_text().replace(
                next(line for line in b.config.read_text().splitlines() if line.startswith("endpoint = ")),
                f'endpoint = "fileroach://{address}"'))
            if change == "restrict":
                b.config.write_text(b.config.read_text().replace('ignore = []', 'ignore = ["private"]'))
            elif change == "remove":
                b.configure(a, endpoint=address)
            env = {"FILEROACH_TEST_GRANT_UNAVAILABLE":"1"} if change == "outage" else None
            with b.run(extra_env=env):
                b.ready()
                b.flush()
                if change:
                    blocked, = a.state.glob("*.blocked")
                    assert json.loads((blocked / "sender").read_bytes()) == pending
                    assert (blocked / "wire").stat().st_size and (blocked / "spool").stat().st_size
                    assert not list(bucket.glob(f'fr2-{before["prefix"]}-commit-*'))
                    if change == "restrict":
                        assert not (b.root / "private").exists()
                    else:
                        assert content(b.root / "private", b"next")
                    return
                assert content(b.root / "private", b"next")
                assert len(list(bucket.glob(f'fr2-{before["prefix"]}-commit-*'))) == 1
                assert json.loads(state.read_bytes())["prefix"] != before["prefix"]
        return
    with a.run():
        a.address()
        a.flush()
        saved = json.loads(state.read_bytes())
        assert saved["stage"] is None and saved["next"] == 2
        assert saved["prefix"] == before["prefix"] and saved["until"] == before["until"]
        assert not state.with_suffix(".spool").exists() and not state.with_suffix(".wire").exists()
    first = [f for f in bucket.glob("*-commit-*") if int.from_bytes(f.read_bytes()[:8], "big") == 0]
    assert len(first) == (2 if point == "inbox.after_commit_put" else 1)
    assert len({f.read_bytes() for f in first}) == 1
    if point == "inbox.after_part_put":
        parts = list(bucket.glob("*-data-*"))
        assert len(parts) == 2 and parts[0].read_bytes() == parts[1].read_bytes()
    if point == "inbox.before_commit":
        # A later visible commit cannot authorize skipping an earlier one.
        missing = first[0].read_bytes()
        first[0].unlink()
        with b.run():
            b.wait_active()
            assert b.cli("drain").returncode != 0
            assert not (b.root / "private").exists()
        first[0].write_bytes(missing)
    with b.run():
        wait_for(lambda: content(b.root / "private", b"next"))
        assert b.cli("drain").returncode == 0
        c = json.loads(next(b.state.glob("inbox-v2-*.json")).read_bytes())
        assert c["chain"] == saved["chain"] and c["next"] == 2
        if point == "inbox.after_commit_put":
            # Same sequence under a new receipt with different bytes must
            # fail even after the corresponding chain key was retired.
            extra = first[0].with_name(first[0].name + "extra")
            extra.write_bytes(first[0].read_bytes()[:-1] + bytes([first[0].read_bytes()[-1] ^ 1]))
            assert b.cli("drain").returncode != 0
            assert content(b.root / "private", b"next")


if __name__ == "__main__":
    if not __debug__:
        sys.exit("Enable Python assertions")
    if os.environ.get("FILEROACH_TEST_SLOW_GRANT"):
        with tempfile.TemporaryDirectory() as tmp:
            slow_grant(sys.argv[1], Path(tmp))
    for receiver_dials in (True, False):
        with tempfile.TemporaryDirectory() as tmp:
            initial_grant_crash(sys.argv[1], Path(tmp), receiver_dials)
    for mode in ("sender", "receiver", "policy", "inherited"):
        with tempfile.TemporaryDirectory() as tmp:
            retire_stream(sys.argv[1], Path(tmp), mode)
    with tempfile.TemporaryDirectory() as tmp:
        interrupted_handoff(sys.argv[1], Path(tmp))
    for fault in ["after_capture", "after_part_put", "before_commit", "after_commit_put"]:
        with tempfile.TemporaryDirectory() as tmp:
            sender_crash(sys.argv[1], Path(tmp), "inbox." + fault)
    with tempfile.TemporaryDirectory() as tmp:
        sender_crash(sys.argv[1], Path(tmp), "inbox.before_commit", expire=True)
    for change in ["restrict", "remove", "outage"]:
        with tempfile.TemporaryDirectory() as tmp:
            sender_crash(sys.argv[1], Path(tmp), "inbox.before_commit", expire=True, change=change)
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
            with tempfile.TemporaryDirectory() as tmp:
                recover_tail(sys.argv[1], Path(tmp), receiver_dials, conflict)
