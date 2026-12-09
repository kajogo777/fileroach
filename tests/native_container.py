"""Sync between the host and a disposable Docker target over an encrypted peer connection."""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace

from native_peers import Peer, content, wait_for


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", type=Path)
    parser.add_argument("guest", type=Path)
    parser.add_argument("--context", default="orbstack")
    args = parser.parse_args()
    docker = ["docker", "--context", args.context]
    host, guest = (path.resolve(strict=True) for path in (args.host, args.guest))

    with tempfile.TemporaryDirectory(prefix="fileroach-native-container.") as temp, ExitStack() as cleanup:
        base = Path(temp).resolve()
        local = Peer(host, base / "laptop", cleanup)
        config = base / "container.toml"
        config.write_text(
            f'listen = "0.0.0.0:40441"\n[peers.laptop]\npublic_key = "{local.key}"\n'
            '[roots.project]\nlocal = "/workspace"\npeer = "laptop"\n'
        )
        launch = (
            "mkdir /workspace; printf 'from container' > /workspace/remote; "
            "exec /fileroach sync --config /peer.toml --json"
        )
        container = subprocess.check_output(
            [*docker, "run", "--rm", "-d", "--publish", "127.0.0.1::40441",
             "--env", "FILEROACH_EPHEMERAL_PEER=1", "--env", "FILEROACH_STATE_DIR=/state",
             "--mount", f"type=bind,src={guest},dst=/fileroach,readonly",
             "--mount", f"type=bind,src={config},dst=/peer.toml,readonly",
             "debian:bookworm-slim", "sh", "-ec", launch],
            text=True, timeout=45,
        ).strip()
        cleanup.callback(subprocess.run, [*docker, "stop", "--time", "3", container],
                         capture_output=True, timeout=12)

        def public_key():
            events = subprocess.check_output([*docker, "logs", container], text=True, timeout=5)
            return next((json.loads(line)["public_key"] for line in events.splitlines()
                         if line.startswith('{"address":')), None)

        address = subprocess.check_output([*docker, "port", container, "40441/tcp"],
                                          text=True, timeout=5).strip()
        local.configure(SimpleNamespace(name="project", key=wait_for(public_key)), endpoint=address)
        (local.root / "host").write_bytes(b"from host")
        result = local.once()
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert content(local.root / "remote", b"from container")
        assert subprocess.check_output([*docker, "exec", container, "cat", "/workspace/host"],
                                       timeout=5) == b"from host"

    print("Verified bidirectional native sync between the host and a disposable container.")


if __name__ == "__main__":
    main()
