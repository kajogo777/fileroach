"""Keep two independent workspaces active on one local authenticated listener."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import time

from fixtures import root, write_config


def stop(process):
    if process.poll() is None:
        process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def wait_for(log, pattern, process):
    deadline = time.monotonic() + 8
    while True:
        output = log.read_text()
        if match := re.search(pattern, output):
            return match
        assert process.poll() is None and time.monotonic() < deadline, output
        time.sleep(.025)


def main(binary):
    with tempfile.TemporaryDirectory(prefix="fileroach-network.") as directory, ExitStack() as cleanup:
        base = Path(directory)
        peer = base / "peer"
        peer.mkdir()
        first, second = base / "client-first", base / "client-second"
        for local, name in ((first, "first"), (second, "second")):
            local.mkdir()
            (peer / name).mkdir()
            (local / "fixture").write_text(name)
        env = os.environ | {"FILEROACH_PEER_TOKEN": secrets.token_hex(32),
                            "FILEROACH_STATE_DIR": str(base / "state")}
        stdio_json = subprocess.run([binary, "agent", "--stdio", peer, "--json"],
                                    env=env, timeout=5, capture_output=True)
        assert stdio_json.returncode == 2 and not stdio_json.stdout

        def launch(name, *command):
            log = base / name
            with log.open("wb") as output:
                process = subprocess.Popen([binary, *command], env=env, stdout=output, stderr=output)
            cleanup.callback(stop, process)
            return process, log

        listener, server_log = launch("listener.log", "agent", "--listen", "127.0.0.1:0", peer, "--json")
        ready = wait_for(server_log, r'(?m)^\{[^\n]*"type":"listening"[^\n]*\}$', listener)
        address = json.loads(ready[0])["address"]
        assert address.startswith("127.0.0.1:")
        endpoint = f"ws://{address}"
        for local, name in ((first, "first"), (second, "second")):
            write_config(local / "fileroach.toml", {
                "project": root(".", endpoint, name, token_env="FILEROACH_PEER_TOKEN"),
            })
        first_config = first / "fileroach.toml"
        second_config = second / "fileroach.toml"
        running, client_log = launch("first.log", "sync", "--config", first_config, "--json")
        wait_for(client_log, '"type":"ready"', running)
        rejected = subprocess.run(
            [binary, "sync", "--config", second_config, "--once", "--json"],
            env=env | {"FILEROACH_PEER_TOKEN": secrets.token_hex(32)}, timeout=8, capture_output=True,
        )
        assert rejected.returncode == 1 and not (peer / "second" / "fixture").exists()
        assert json.loads(rejected.stdout)["type"] == "error"
        result = subprocess.run([binary, "sync", "--config", second_config, "--once"], env=env,
                                timeout=8, capture_output=True)
        assert result.returncode == 0, (result.stdout, result.stderr, server_log.read_text())
        assert (peer / "second" / "fixture").read_text() == "second"
        (first / "fixture").write_text("updated first")
        subprocess.run([binary, "flush", "--config", first_config, "--timeout", "5"], env=env, check=True, timeout=8)
        assert (peer / "first" / "fixture").read_text() == "updated first"
        assert running.poll() is None and listener.poll() is None
        print("Concurrent authenticated workspace sessions and durable flush passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    main(parser.parse_args().binary.resolve(strict=True))
