"""Exercise config discovery, per-root barriers, and independent live recovery."""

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
from fixtures import root, write_config


def await_condition(predicate, process, log):
    deadline = time.monotonic() + 12
    while not predicate():
        assert process.poll() is None and time.monotonic() < deadline, log.read_text()
        time.sleep(.025)


def await_text(log, expected, process):
    await_condition(lambda: expected in log.read_text(), process, log)


@contextmanager
def foreground(pair, *args, cwd=None, explicit=True):
    log = pair.base / "session.log"
    command = [pair.binary, *(pair.args if explicit else []), *args]
    with log.open("wb") as output, subprocess.Popen(
        command, cwd=cwd, env=pair.env, stdout=output, stderr=output,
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
        f'exec {shlex.quote(str(pair.binary))} agent --stdio peer\n'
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
    write_config(pair.config, {"code": root("src", f"local:{pair.peer}", "code")})
    cwd = pair.local / "src/sub"

    def discover(*args, expected=0):
        response = subprocess.run([binary, *args], cwd=cwd, env=pair.env, capture_output=True, timeout=8)
        assert response.returncode == expected, (args, response.stdout, response.stderr)
        return response.stdout

    help_text = discover("config", "--help")
    assert b'remote_endpoint = "ssh://' in help_text and b"both, send, and receive" in help_text
    assert b"--workspace" not in discover("sync", "--help")
    settings = json.loads(discover("config", "--json"))
    assert settings["roots"]["code"]["remote"] == "code"
    assert settings["roots"]["code"]["remote_endpoint"] == f"local:{pair.peer}"
    assert json.loads(discover("status", "--json"))["active"] is False
    assert json.loads(discover("flush", "--json", expected=1))["type"] == "error"
    assert b'would send "code:main.txt"' in discover("diff")
    assert not (pair.peer / "code/main.txt").exists()

    with foreground(pair, "sync", cwd=cwd, explicit=False) as (process, log):
        await_text(log, "Selected roots synchronized. Watching for changes.", process)
        assert b"code  Connected" in discover("status")
        assert json.loads(discover("status", "--json"))["roots"]["code"]["state"] == "connected"
        assert b"no known conflicts" in discover("diff")
        assert json.loads(discover("diff", "--json"))["scope"] == "live_conflicts"
        (pair.local / "src/after.txt").write_text("new local edit")
        assert json.loads(pair.run("flush", "--root", "code", "--json", "--timeout", "5"))["type"] == "flushed"
        assert (pair.peer / "code/after.txt").read_text() == "new local edit"

    assert process.returncode == 0
    assert b"Inactive." in discover("status")
    assert b"No changes to apply." in discover("diff")
    assert b"Selected roots synchronized." in discover("sync", "--once")
    assert not (pair.peer / "code/.env").exists()

    write_config(pair.config, {"code": root("src", "https://user:private@invalid.test/?secret=yes", "code",
                                          token_env="FIXTURE_TOKEN")})
    settings = json.loads(pair.run("config", "--json"))
    endpoint = settings["roots"]["code"]["remote_endpoint"]
    assert "private" not in endpoint and "secret" not in endpoint
    assert "--config" in json.loads(discover("sync", "--once", "--json", expected=1))["message"]
    pair.config.write_text("unknown_setting = true\n")
    error = json.loads(discover("config", "--json", expected=1))
    assert "fileroach.toml" in error["message"] and "unknown_setting" in error["message"]
    print("Config discovery, preview, live status, durable flush, and clean stop passed.")


def multiroot(binary, base):
    pair = Pair(binary, base)
    launcher = write_peer_launcher(pair)
    config_dir = base / "central"
    config_dir.mkdir()
    pair.config = config_dir / "fileroach.toml"
    pair.args = ["--config", pair.config]
    first, second, destination = base / "local", base / "results", base / "destination"
    for directory in (second, destination):
        directory.mkdir()
    roots = {
        "source": root(first, [launcher]),
        "results": root(second, f"local:{destination}"),
    }
    write_config(pair.config, roots)
    (first / "source.txt").write_text("surviving file")
    (second / "results.txt").write_text("first version")
    rejected = subprocess.run([binary, "config"], cwd=config_dir, capture_output=True, timeout=5)
    assert rejected.returncode and b"--config" in rejected.stderr
    assert b'would send "source:source.txt"' in pair.run("diff")
    assert not (pair.peer / "source.txt").exists()

    with foreground(pair, "sync", "--json") as (process, log):
        await_text(log, '"type":"ready"', process)
        old_remote = int((base / "peer.pid").read_text())
        os.kill(old_remote, signal.SIGSTOP)
        try:
            # Leave a source barrier waiting on a healthy-looking but stalled transport.
            with subprocess.Popen([binary, *pair.args, "flush", "--root", "source"],
                                  env=pair.env, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as waiting:
                time.sleep(.1)
                try:
                    (second / "results.txt").write_text("edited during remote stall")
                    pair.run("flush", "--root", "results", "--timeout", "3")
                    assert (destination / "results.txt").read_text() == "edited during remote stall"
                    assert waiting.poll() is None
                    assert json.loads(pair.run("status", "--root", "results", "--json"))["connected"]
                    pair.peer.rename(base / "retired")
                finally:
                    os.kill(old_remote, signal.SIGKILL)
                assert waiting.communicate(timeout=8) and waiting.returncode == 1
        except BaseException:
            try:
                os.kill(old_remote, signal.SIGCONT)
            except ProcessLookupError:
                pass
            raise

        await_condition(
            lambda: json.loads(pair.run("status", "--json"))["roots"]["source"]["state"] == "reconnecting",
            process, log,
        )
        status = json.loads(pair.run("status", "--json"))
        assert status["roots"]["results"]["state"] == "connected"
        assert json.loads(pair.run("flush", "--json", status=1))["type"] == "error"
        assert json.loads(pair.run("conflict", "list", "--json"))["unavailable"] == ["source"]
        (first / "offline.txt").write_text("edit made offline")
        pair.peer.mkdir()
        await_condition(lambda: log.read_text().count('"type":"ready"') >= 2, process, log)
        pair.run("flush", "--timeout", "5")
        assert (pair.peer / "source.txt").read_text() == "surviving file"
        assert (pair.peer / "offline.txt").read_text() == "edit made offline"
        assert not (base / "retired/offline.txt").exists()

    # A missing endpoint on startup must leave the other root available.
    pair.peer.rename(base / "initially-unavailable")
    with foreground(pair, "sync", "--json") as (process, log):
        await_condition(
            lambda: json.loads(pair.run("status", "--json"))["roots"]["source"]["state"] == "reconnecting",
            process, log,
        )
        await_text(log, '"root":"results","type":"root_ready"', process)
        (second / "results.txt").write_text("available at startup")
        pair.run("flush", "--root", "results", "--timeout", "3")
        assert (destination / "results.txt").read_text() == "available at startup"
    print("Central config, isolated flush during a stalled transport, independent startup, and remote replacement passed.")


def migrate_state(binary, base):
    pair = Pair(binary, base)
    pair.env.pop("FILEROACH_STATE_DIR")
    pair.env.pop("BENTO_STATE_DIR", None)
    pair.env["XDG_STATE_HOME"] = str(base / "state")
    source, target = pair.local / "file", pair.peer / "file"
    source.write_bytes(b"base")
    pair.run("sync", "--once")
    metadata = pair.local / ".fileroach"
    replacement = metadata.with_name(".bento")
    identity = (metadata / "replica").read_bytes()
    metadata.rename(replacement)
    modern = base / "state/fileroach"
    old = base / "state/bento"
    modern.rename(old)
    target.unlink()
    pair.run("sync", "--once")
    assert not source.exists(), "migration lost the common version for a remote deletion"
    assert (metadata / "replica").read_bytes() == identity
    assert not replacement.exists() and not list(old.glob("replica-*"))
    assert list(modern.glob("replica-*"))
    replacement.mkdir()
    pair.run("sync", "--once", status=1)
    assert (metadata / "replica").read_bytes() == identity
    print("Bento workspace state and journals migrated without losing the acknowledged baseline.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="fileroach-workspace.") as directory:
        base = Path(directory)
        configuration_and_lifecycle(binary, base / "config")
        multiroot(binary, base / "multi")
        migrate_state(binary, base / "migration")
