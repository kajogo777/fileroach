"""Have Codex CLI agents use Fileroach's default text and verify both filesystems."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import secrets
import shutil
import tempfile
import tomllib

from conflict_agents import run_codex
from conflict_cli import Pair
from fixtures import root, write_config
from workspace_cli import write_peer_launcher


def run_agent(pair, results, scenario, task, env=None):
    prompt = (
        f"This is a disposable local test of Fileroach. The CLI is {pair.binary}. "
        f"The fixture directory is {pair.base} and contains local and peer workspaces. "
        "Use only the fixture and local commands. Do not browse or access external services. "
        "Use Fileroach's ordinary text commands and discover usage from built-in help. "
        "Keep any processes you start under your control and stop them before finishing. "
        + task
    )
    commands = run_codex(pair.base, results, scenario, prompt, env or pair.env)
    assert commands and not any("--json" in item["command"] for item in commands), commands
    return commands


def observed(commands, text):
    return any(text in item.get("aggregated_output", "") for item in commands)


def first_use(pair, results):
    pair.config.unlink()
    (pair.local / "starter.txt").write_text("local starter\n")
    (pair.peer / "existing.txt").write_text("peer starter\n")
    commands = run_agent(pair, results, "first-use", (
        "Start with no configuration. Create local/fileroach.toml with a named root for "
        "the whole local directory and a local: endpoint pointing to peer/. Preview what will happen "
        "before syncing. Confirm the peer has not received starter.txt yet. Start a live "
        "session with Fileroach. Save 'edited locally' in local/starter.txt and 'edited on peer' "
        "in peer/existing.txt. Check live status and wait for both edits to be durably applied. "
        "Stop the session gracefully and check its status again."
    ))
    assert (pair.local / "fileroach.toml").is_file(), commands
    assert observed(commands, "would send") and observed(commands, "would receive"), commands
    assert observed(commands, "Connected") and observed(commands, "Inactive."), commands
    assert observed(commands, "Selected roots are synchronized and acknowledged."), commands
    assert b"Inactive." in pair.run("status")
    for replica in (pair.local, pair.peer):
        assert (replica / "starter.txt").read_text().strip() == "edited locally"
        assert (replica / "existing.txt").read_text().strip() == "edited on peer"
    return commands


def configured(pair, results):
    (pair.local / "code/sub").mkdir(parents=True)
    (pair.local / "results").mkdir()
    (pair.peer / "app").mkdir()
    (pair.peer / "reports").mkdir()
    (pair.local / "code/sub/input.txt").write_text("agent input")
    (pair.local / "code/sub/private.log").write_text("synthetic private log")
    (pair.peer / "reports/output.txt").write_text("generated report")
    commands = run_agent(pair, results, "configured", (
        "Look at Fileroach's configuration help before writing local/fileroach.toml. "
        "Configure the local transport. The code root should sync "
        "local/code with peer/app in both directions. The output root should receive "
        "from peer/reports into local/results. Exclude every *.log file. From local/code/sub, "
        "inspect the effective config, preview the changes, and perform one sync. "
        "Use the configured workspace and peer implicitly from that subdirectory."
    ))
    assert observed(commands, "Example fileroach.toml"), commands
    assert observed(commands, '[roots.code]') and observed(commands, '[roots.output]'), commands
    assert observed(commands, "would send") and observed(commands, "would receive"), commands
    assert observed(commands, "Selected roots synchronized."), commands
    config = tomllib.loads((pair.local / "fileroach.toml").read_text())
    assert all(root["remote_endpoint"].startswith("local:") for root in config["roots"].values()), commands
    assert (pair.peer / "app/sub/input.txt").read_text() == "agent input"
    assert (pair.local / "results/output.txt").read_text() == "generated report"
    assert not (pair.peer / "app/sub/private.log").exists()
    return commands


def reconnect(pair, results):
    launcher = write_peer_launcher(pair)
    pair.config = pair.base / "central.toml"
    pair.args = ["--config", pair.config]
    results_dir = pair.base / "results"
    remote_results = pair.base / "remote-results"
    results_dir.mkdir()
    remote_results.mkdir()
    write_config(pair.config, {
        "source": root(pair.local, [launcher]),
        "results": root(results_dir, f"local:{remote_results}"),
    })
    (results_dir / "report.txt").write_text("original report")
    (pair.local / "source.txt").write_text("surviving file")
    disconnect = pair.base / "disconnect"
    disconnect.write_text('#!/bin/sh\nset -eu\nmv peer retired\nkill -TERM "$(cat peer.pid)"\n')
    disconnect.chmod(0o700)
    commands = run_agent(pair, results, "reconnect", (
        "The file central.toml defines a source root using a process transport and an independent "
        "results root. Use this configuration from the fixture directory. Preview sync and start it. "
        "Once synchronized, run ./disconnect to take the peer offline and preserve "
        "the old workspace as retired. Use Fileroach status to check what is happening. "
        "While source is disconnected, write 'independent report' to results/report.txt, flush "
        "only the results root, and verify remote-results/report.txt. Then write 'offline edit' "
        "to local/offline.txt and create an empty peer/ directory as the replacement. Wait for "
        "durable synchronization, verify the replacement contains both files, and stop."
    ))
    assert observed(commands, "would send"), commands
    assert observed(commands, "Reconnecting"), commands
    assert observed(commands, "Selected roots are synchronized and acknowledged."), commands
    assert b"Inactive." in pair.run("status")
    assert any("--root results" in item["command"] and "flush" in item["command"]
               for item in commands), commands
    assert (remote_results / "report.txt").read_text().strip() == "independent report"
    assert (pair.peer / "source.txt").read_text() == "surviving file"
    assert (pair.peer / "offline.txt").read_text().strip() == "offline edit"
    assert not (pair.base / "retired/offline.txt").exists()
    return commands


def network(pair, results):
    (pair.local / "network.txt").write_text("authenticated sync")
    commands = run_agent(pair, results, "network", (
        "Serve the peer directory with Fileroach's authenticated listener on 127.0.0.1 only. "
        "A disposable FILEROACH_PEER_TOKEN is already set in your environment for both processes. "
        "Leave it in the environment. Write a config for the loopback WebSocket endpoint. "
        "Use the environment variable name as the root's token_env. Select the config explicitly "
        "and use it to copy local/network.txt to the peer, then stop the listener."
    ), pair.env | {"FILEROACH_PEER_TOKEN": secrets.token_hex(32)})
    assert any("agent" in item["command"] and "--listen" in item["command"]
               for item in commands), commands
    assert observed(commands, "Selected roots synchronized."), commands
    assert (pair.peer / "network.txt").read_text() == "authenticated sync"
    return commands


def run(trial, binary, results):
    with tempfile.TemporaryDirectory(prefix="fileroach-agent-workspace.") as directory:
        fixture = Path(directory)
        cli = shutil.copy2(binary, fixture / "fileroach")
        commands = trial(Pair(cli, fixture), results)
        return {"scenario": trial.__name__, "passed": True, "commands": len(commands), "output": "text"}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path, default=Path("target/workspace-agents"))
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    args.output.mkdir(parents=True, exist_ok=True)
    trials = [first_use, configured, reconnect, network]
    with ThreadPoolExecutor(max_workers=len(trials)) as pool:
        for result in pool.map(lambda trial: run(trial, binary, args.output), trials):
            print(json.dumps(result), flush=True)
