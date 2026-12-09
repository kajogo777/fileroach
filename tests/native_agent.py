"""Have a Codex CLI agent review a conflict from the listening peer."""

import argparse
from contextlib import ExitStack
from pathlib import Path
import shutil
import tempfile

from conflict_agents import run_codex
from native_peers import Peer, content


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--results", type=Path, default=Path("target/native-agent"))
    args = parser.parse_args()
    results = args.results.resolve()
    results.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="fileroach-native-agent.") as temp, ExitStack() as cleanup:
        fixture = Path(temp).resolve()
        binary = Path(shutil.copy2(args.binary, fixture / "fileroach"))
        a = Peer(binary, fixture / "laptop", cleanup, name="source")
        b = Peer(binary, fixture / "buildbox", cleanup, name="build")
        local = a.root / "settings.txt"
        remote = b.root / "settings.txt"
        local.write_text("common setting\n")
        b.configure(a, listen=True)
        with b.run():
            a.configure(b, endpoint=b.address())
            result = a.once()
            assert result.returncode == 0, (result.stdout, result.stderr)
        local.write_text("laptop edit\n")
        remote.write_text("build box edit\n")

        with b.run():
            a.configure(b, endpoint=b.address())
            with a.run():
                a.ready()
                b.ready()
                commands = run_codex(
                    fixture, results, "listening-peer-conflict",
                    "This is a disposable local Fileroach CLI usability test. Use only this "
                    "fixture and local commands. Two Fileroach peers are already running. "
                    "Your CLI is ./fileroach and your configuration is buildbox/fileroach.toml. "
                    "Discover the user-facing commands from help. Check status, see which file "
                    "conflicted, save and inspect a conflict review in ./review, resolve using "
                    "the build box version, and wait for durable sync. Use ordinary text output. "
                    "Do not use JSON, directly edit either workspace, or restart the daemons.",
                )
                assert any("conflict list" in item["command"] for item in commands), commands
                assert any("conflict review" in item["command"] for item in commands), commands
                assert any("conflict resolve" in item["command"] for item in commands), commands
                assert any("flush" in item["command"] for item in commands), commands
                assert content(fixture / "review" / "local", b"build box edit\n")
                assert content(fixture / "review" / "remote", b"laptop edit\n")
                assert content(local, b"build box edit\n") and content(remote, b"build box edit\n")

        remote.write_text("offline build box edit\n")
        commands = run_codex(
            fixture, results, "offline-preview",
            "This is a disposable Fileroach CLI usability test. Use only this fixture and local "
            "commands. The peers are now disconnected. Your CLI is ./fileroach and your "
            "configuration is buildbox/fileroach.toml. Use the CLI help and ordinary text "
            "output to identify what changed locally since the last sync. Leave the workspaces "
            "untouched and do not start syncing or inspect the other peer's files.",
            env=b.env,
        )
        assert any("diff" in item["command"] and "modified" in item.get("aggregated_output", "")
                   and "settings.txt" in item.get("aggregated_output", "") for item in commands), commands
        assert content(local, b"build box edit\n")
        assert content(remote, b"offline build box edit\n")

    print("Codex CLI resolved a conflict from the listening peer and previewed a later offline edit.")


if __name__ == "__main__":
    main()
