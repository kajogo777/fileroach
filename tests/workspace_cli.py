"""Exercise default CLI text, script replies, and recovery with live replicas."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shlex
import signal
import subprocess
import tempfile
import time

from conflict_cli import Pair


def await_text(log, expected, process):
    deadline = time.monotonic() + 12
    while expected not in log.read_text():
        assert process.poll() is None and time.monotonic() < deadline, log.read_text()
        time.sleep(.025)


@contextmanager
def foreground(pair, *args, cwd=None):
    log = pair.base / "session.log"
    with log.open("wb") as output, subprocess.Popen(
        [pair.binary, *args], cwd=cwd, env=pair.env, stdout=output, stderr=output,
    ) as process:
        try:
            yield process, log
        finally:
            if process.poll() is None:
                process.send_signal(signal.SIGINT)
            try:
                process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise


def write_peer_launcher(pair):
    launcher = pair.base / "serve-peer"
    launcher.write_text(
        f'#!/bin/sh\ncd {shlex.quote(str(pair.base))}\nprintf "%s\\n" "$$" > peer.pid\n'
        f'exec {shlex.quote(str(pair.binary))} agent --stdio --root peer\n'
    )
    launcher.chmod(0o700)
    return launcher


def configuration_and_lifecycle(binary, base):
    pair = Pair(binary, base)
    (pair.local / "src/sub").mkdir(parents=True)
    (pair.peer / "code").mkdir()
    (pair.local / "src/main.txt").write_text("local code")
    (pair.local / "src/.env").write_text("synthetic secret")
    (pair.peer / "code/notes.txt").write_text("peer work")
    config = pair.local / "fileroach.toml"
    config.write_text(
        f'remote = "local:{pair.peer}"\n[roots.code]\nlocal = "src"\nremote = "code"\n'
    )
    cwd = pair.local / "src/sub"

    help_text = pair.run("config", "--help")
    assert b'remote = "ssh://' in help_text and b'local = "src"' in help_text
    assert b"both, send, and receive" in help_text and b"peer = " not in help_text
    human = pair.run("config", cwd=cwd)
    assert b'local = ' in human and b'remote = ' in human and b'peer = ' not in human
    settings = json.loads(pair.run("config", "--json", cwd=cwd))
    assert settings["type"] == "config" and settings["roots"]["code"]["remote"] == "code"
    assert settings["remote"] == settings["peer"] == f"local:{pair.peer}"
    assert json.loads(pair.run("config", ".", "--json", cwd=cwd))["peer"] is None
    assert b"Inactive." in pair.run("status", cwd=cwd)
    assert b"Inactive." in pair.run("status", "--workspace", pair.local)
    assert json.loads(pair.run("status", "--json", cwd=cwd))["active"] is False
    stopped = json.loads(pair.run("flush", "--json", status=1, cwd=cwd))
    assert stopped["type"] == "error" and "Start one with fileroach sync" in stopped["message"]

    preview = pair.run("diff", cwd=cwd)
    assert b'would send "code":"main.txt"' in preview and b'would receive "code":"notes.txt"' in preview
    assert b".env" not in preview and not (pair.peer / "code/main.txt").exists()
    records = [json.loads(line) for line in pair.run(
        "diff", "--workspace", pair.local, "--remote", f"local:{pair.peer}", "--json",
    ).splitlines()]
    assert {line["change"]["path"] for line in records} == {"main.txt", "notes.txt", "sub"}
    assert all(line["type"] == "change" and line["preview"] is True for line in records)

    with foreground(pair, "sync", cwd=cwd) as (process, log):
        await_text(log, "Workspace synchronized. Watching for changes.", process)
        assert b"Connected." in pair.run("status", cwd=cwd)
        status = json.loads(pair.run("status", "--json", cwd=cwd))
        assert status["active"] and status["connected"] and status["conflicts"] == 0
        assert b"Live session has no known conflicts" in pair.run("diff", cwd=cwd)
        live = json.loads(pair.run("diff", "--json", cwd=cwd))
        assert live["scope"] == "live_conflicts" and live["conflicts"] == []
        assert json.loads(pair.run("conflict", "list", "--json", cwd=cwd))["items"] == []

        (pair.local / "src/after.txt").write_text("new local edit")
        assert json.loads(pair.run("flush", "--workspace", pair.local, "--json", "--timeout", "5"))["type"] == "flushed"
        assert (pair.peer / "code/after.txt").read_text() == "new local edit"

    assert process.returncode == 0
    assert b"Inactive." in pair.run("status", cwd=cwd)
    assert b"No changes to apply." in pair.run("diff", cwd=cwd)
    assert b"Workspace synchronized." in pair.run("sync", "--once", cwd=cwd)
    assert b"Workspace synchronized." in pair.run("sync", "--once", "--workspace", pair.local, "--remote", f"local:{pair.peer}")
    assert not (pair.peer / "code/.env").exists()

    settings = json.loads(pair.run("config", "--workspace", pair.local,
                                   "--remote", "https://user:private@invalid.test/?secret=yes", "--json"))
    assert settings["remote"] == settings["peer"]
    assert "private" not in settings["remote"] and "secret" not in settings["remote"]
    config.write_text('remote = "https://invalid.test"\n')
    error = json.loads(pair.run("sync", "--once", "--json", status=1, cwd=cwd))
    assert "--remote" in error["message"]
    config.write_text("unknown_setting = true\n")
    error = json.loads(pair.run("config", "--json", status=1, cwd=cwd))
    assert "fileroach.toml" in error["message"] and "unknown_setting" in error["message"]
    print("Configured workspace discovery, preview, live status, durable flush, and clean stop passed.")


def reconnect(binary, base):
    pair = Pair(binary, base)
    launcher = write_peer_launcher(pair)
    (pair.local / "source.txt").write_text("surviving file")
    transport = ["--exec", "--", launcher]
    assert b'would send "source.txt"' in pair.run("diff", pair.local, *transport)
    assert not (pair.peer / "source.txt").exists()

    with foreground(pair, "sync", pair.local, "--json", *transport) as (process, log):
        await_text(log, '"type":"ready"', process)
        pair.peer.rename(base / "retired")
        old_peer = int((base / "peer.pid").read_text())
        os.kill(old_peer, signal.SIGTERM)
        await_text(log, '"type":"disconnected"', process)
        assert b"Reconnecting." in pair.run("status", pair.local)
        status = json.loads(pair.run("status", pair.local, "--json"))
        assert status["active"] and not status["connected"]
        pair.run("diff", pair.local, "--json", status=1)
        (pair.local / "offline.txt").write_text("edit made offline")
        pair.peer.mkdir()

        deadline = time.monotonic() + 12
        while log.read_text().count('"type":"ready"') < 2:
            assert process.poll() is None and time.monotonic() < deadline, log.read_text()
            time.sleep(.025)
        pair.run("flush", pair.local, "--timeout", "5")
        assert (pair.peer / "source.txt").read_text() == "surviving file"
        assert (pair.peer / "offline.txt").read_text() == "edit made offline"
    print("Custom transport preview, disconnect, and automatic replacement passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="fileroach-workspace.") as directory:
        base = Path(directory)
        configuration_and_lifecycle(binary, base / "config")
        reconnect(binary, base / "reconnect")
