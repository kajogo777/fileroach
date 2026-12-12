"""Exercise durable watch/ack through real peer sessions and process restarts."""
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import selectors
import subprocess
import sys
import tempfile

from native_peers import Peer, content, wait_for


@contextmanager
def watch(peer, *options):
    with subprocess.Popen([peer.binary, "--config", peer.config, "watch", "--root", peer.name,
                           "--json", *options], env=peer.env, stdout=subprocess.PIPE, bufsize=0) as process:
        try:
            yield process
        finally:
            process.terminate()
            process.wait(timeout=5)


def event(process):
    with selectors.DefaultSelector() as selector:
        selector.register(process.stdout, selectors.EVENT_READ)
        assert selector.select(12), "watch remained asleep"
    line = process.stdout.readline()
    assert line, "watch exited before delivery"
    return json.loads(line)


def once(peer, *options):
    reply = peer.cli("watch", "--root", peer.name, "--json", "--once", *options)
    assert reply.returncode == 0, reply.stderr
    return json.loads(reply.stdout)


def ack(peer, token):
    reply = peer.cli("ack", token)
    assert reply.returncode == 0, reply.stderr


def run(binary, base, cleanup, faults=True):
    listener, dialer = (Peer(binary, base / side, cleanup) for side in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    path = ("--path", "report.md")
    with listener.run():
        address = listener.address()
        dialer.configure(listener, endpoint=address)
        with dialer.run():
            dialer.ready()
            dialer.flush()
            with watch(listener, "--status") as status:
                first_status = event(status)
                assert first_status["roots"]["project"]["state"] == "connected"
                (listener.root / "temporary-pipe").write_text("shared")
                listener.flush()
                fifo = base / "temporary-pipe-stage"
                os.mkfifo(fifo)
                fifo.replace(dialer.root / "temporary-pipe")
                # Force verification of the special file. Some native file
                # watchers do not signal FIFO creation until another path changes.
                blocked = dialer.cli("flush", "--root", dialer.name, "--timeout", "10")
                assert blocked.returncode == 2, (blocked.stdout, blocked.stderr)
                wait_for(lambda: event(status)["roots"]["project"]["conflicts"] == 1)
                restored = base / "temporary-pipe-restored"
                restored.write_text("shared")
                restored.replace(dialer.root / "temporary-pipe")
                dialer.flush()
            with watch(listener, *path, "--ready", "--from-now") as sleeping:
                assert event(sleeping)["type"] == "ready"
                (dialer.root / "report.md").write_text("one")
                first = event(sleeping)
            assert first["changes"][0]["path"] == "report.md"
            assert first["changes"][0]["origin"] == "peer"
            own = once(dialer, *path)
            assert own["changes"][0]["origin"] == "local"
            ack(dialer, own["token"])
            (dialer.root / "report.md").write_text("two")
            dialer.flush()
            assert once(listener, *path) == first  # frozen in flight
            separate = once(listener, *path, "--consumer", "dashboard")
            assert separate["token"] != first["token"]
            ack(listener, separate["token"])
            forgotten = listener.cli("watch", "--root", listener.name, *path, "--consumer", "dashboard", "--forget")
            assert forgotten.returncode == 0
            fresh = listener.cli("watch", "--root", listener.name, *path, "--consumer", "dashboard", "--once")
            assert fresh.returncode == 0 and b"report.md" in fresh.stdout
            ack(listener, fresh.stdout.decode().split()[0])
            assert listener.cli("watch", "--root", listener.name, *path, "--consumer", "dashboard", "--forget").returncode == 0
            (listener.root / "report.md").write_text("listener contribution")
            listener.flush()
            assert content(dialer.root / "report.md", b"listener contribution")
    journal_id = (listener.root / ".fileroach/replica").read_text().splitlines()[0]
    assessment = listener.cli("state", "cleanup", "--dry-run", "--replica", journal_id, "--json")
    assert assessment.returncode == 0, assessment.stderr
    assessment = json.loads(assessment.stdout)
    assert assessment["replica"] == journal_id
    assert assessment["discards_unconfirmed_work"] is False
    assert assessment["discards_watch_deliveries"] is True
    assert assessment["recovery"]["unacknowledged_batches"] == 1
    assert assessment["recovery"]["queued_watch_changes"] == 1
    # Both engines were stopped. Multiple offline edits collapse into one version.
    (dialer.root / "report.md").write_text("three")
    (dialer.root / "report.md").write_text("four")
    listener.configure(dialer, listen=address, remote_root="another-task")
    with listener.run():
        listener.address()
        assert listener.cli("ack", first["token"]).returncode != 0
        with watch(listener, *path, "--once") as wrong_root, selectors.DefaultSelector() as selector:
            selector.register(wrong_root.stdout, selectors.EVENT_READ)
            assert not selector.select(0.5), "wrong mapping returned an old delivery"

    listener.configure(dialer, listen=address)
    broken = listener.directory / "broken"
    broken.mkdir()
    (broken / ".fileroach").write_text("unavailable state")
    with listener.config.open("a") as config:
        config.write('\n[roots.aaa]\nlocal = "./broken"\npeer = "remote"\n')
    with listener.run():
        listener.address()
        # Serve a committed delivery after restarting with the source offline.
        assert once(listener, *path) == first
        with dialer.run():
            dialer.ready()
            dialer.flush()
            assert content(listener.root / "report.md", b"four")
            assert once(listener, *path) == first
            ack(listener, first["token"])
            ack(listener, first["token"])
            replay = once(listener, *path)
            assert replay["changes"][0]["action"] == "modified"
            assert replay["changes"][0]["origin"] == "both"
            assert replay["changes"][0]["version"]["File"]["size"] == 4
            ack(listener, replay["token"])
            ack(listener, first["token"])
            with watch(dialer, "--ready", "--from-now") as broad:
                assert event(broad)["type"] == "ready"
                (listener.root / "report.md").unlink()
                deleted = event(broad)
                assert [(c["path"], c["action"], c["origin"]) for c in deleted["changes"]] == [
                    ("report.md", "deleted", "peer")
                ]
                ack(dialer, deleted["token"])
            removed = once(listener, *path)
            ack(listener, removed["token"])
    if faults:
        # Lose the receiver after publishing the file, before committing the
        # checkpoint containing its watch notification.
        marker = base / "crashed"
        env = {"FILEROACH_TEST_CRASH_AT":"checkpoint.before_mirror_commit",
               "FILEROACH_TEST_CRASH_MARKER":str(marker)}
        with listener.run(expected_exit=True, extra_env=env) as receiver:
            listener.address()
            surviving_watch = cleanup.enter_context(watch(listener, *path, "--ready"))
            assert event(surviving_watch)["type"] == "ready"
            live_status = cleanup.enter_context(watch(listener, "--status"))
            event(live_status)
            with dialer.run():
                (dialer.root / "report.md").write_text("after crash")
                wait_for(marker.exists)
                assert receiver.wait(timeout=5) != 0
                wait_for(lambda: event(live_status)["roots"]["project"]["phase"] == "inactive")
                assert content(listener.root / "report.md", b"after crash")
        with listener.run():
            listener.address()
            with dialer.run():
                dialer.ready()
                dialer.flush()
                recovered = event(surviving_watch)
                assert recovered == once(listener, *path)
                assert recovered["changes"][0]["action"] == "added"
                assert recovered["changes"][0]["version"]["File"]["size"] == 11
                ack(listener, recovered["token"])


def offline_path_registration(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / side, cleanup) for side in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    (dialer.root / "report").write_text("confirmed")
    with listener.run():
        dialer.configure(listener, endpoint=listener.address())
        with dialer.run():
            dialer.ready()
            dialer.flush()
        marker = base / "crash"
        env = {"FILEROACH_TEST_CRASH_AT": "checkpoint.before_send",
               "FILEROACH_TEST_CRASH_MARKER": str(marker)}
        with dialer.run(expected_exit=True, extra_env=env) as process:
            dialer.ready()
            (dialer.root / "unrelated").write_text("unconfirmed")
            wait_for(marker.exists)
            assert process.wait(timeout=5) != 0
    with dialer.run():
        report = once(dialer, "--path", "report")
        assert report["changes"][0]["path"] == "report"
        with watch(dialer, "--path", "unrelated", "--once") as pending, selectors.DefaultSelector() as selector:
            selector.register(pending.stdout, selectors.EVENT_READ)
            assert not selector.select(0.5), "unconfirmed path produced a delivery"


def replica_replacement(binary, base, cleanup):
    listener, dialer = (Peer(binary, base / side, cleanup) for side in ("listener", "dialer"))
    listener.configure(dialer, listen=True)
    (dialer.root / "report").write_text("task A")
    with listener.run():
        address = listener.address()
        dialer.configure(listener, endpoint=address)
        with dialer.run():
            dialer.ready()
            dialer.flush()
            active = cleanup.enter_context(watch(listener, "--path", "report"))
            original = event(active)
            waiting = cleanup.enter_context(watch(listener, "--path", "later", "--ready"))
            assert event(waiting)["type"] == "ready"
    for peer in (listener, dialer):
        peer.root.rename(peer.root.with_name("old-root"))
        peer.root.mkdir()
    (dialer.root / "report").write_text("new task B")
    listener.configure(dialer, listen=address)
    with listener.run():
        listener.address()
        with dialer.run():
            dialer.ready()
            dialer.flush()
            for process in (active, waiting):
                assert process.wait(timeout=10) != 0
                error = json.loads(process.stdout.read())
                assert error["type"] == "error" and "watch scope changed" in error["message"], error
            replacement = once(listener, "--path", "report")
            assert replacement["token"] != original["token"]
            assert replacement["changes"][0]["version"]["File"]["size"] == len("new task B")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="fileroach-watch.") as directory, ExitStack() as cleanup:
        binary, base = Path(sys.argv[1]).resolve(), Path(directory)
        run(binary, base / "watch", cleanup, "--faults" in sys.argv)
        replica_replacement(binary, base / "replica", cleanup)
        if "--faults" in sys.argv:
            offline_path_registration(binary, base / "offline", cleanup)
    print("Durable watch delivery, independent cursors, reconnect and acknowledgements passed.")
