"""Run Codex CLI agents against disposable Fileroach conflicts and verify the results."""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile
import time
import tomllib

from conflict_cli import Pair


TASKS = {
    "review-merge": (
        "Keep both intended changes to service.toml, the local timeout and the remote retry count. "
        "Save a review in a new directory named review, prepare a merged file, and apply it "
        "from that review through Fileroach. Verify that the conflict is cleared."
    ),
    "review-keep": (
        "Review the conflict in service.toml using a new directory named review. Keep the "
        "remote version as it is and use your saved review when applying the decision. "
        "Verify that the conflict is cleared."
    ),
    "stale-review": (
        "Save a review of service.toml in a new directory named review and prepare a merge "
        "that keeps the local timeout and the remote retry count. After reviewing, run ./peer-edit "
        "to simulate a newer edit on the remote. Try to apply your prepared file from that same "
        "review as a standalone command. Leave the workspace files as they are if "
        "Fileroach rejects the stale attempt."
    ),
    "interactive": (
        "An operator wants to keep the remote version of service.toml exactly as it is. Run the "
        "interactive Fileroach resolution with a real PTY, inspect the previews, and "
        "choose the remote version at the prompt. Verify that the conflict is cleared."
    ),
}

BASE = "timeout = 30\nretries = 2\n"
LOCAL = "timeout = 45\nretries = 2\n"
PEER = "timeout = 30\nretries = 4\n"
NEW_PEER = "timeout = 30\nretries = 9\n"


def agent_commands(trace):
    completed = []
    for line in trace.read_text().splitlines():
        event = json.loads(line)
        item = event.get("item", {})
        if event.get("type") == "item.completed" and item.get("type") == "command_execution":
            completed.append(item)
    return completed


def run_codex(fixture, results, scenario, prompt, env=None):
    # The workspace sandbox needs Unix socket access to the fixture's live daemon.
    args = [
        "codex", "exec", "--ephemeral", "--ignore-user-config", "--skip-git-repo-check",
        "-s", "workspace-write", "-C", str(fixture), "--add-dir", f"/tmp/bento-{os.geteuid()}",
        "-c", "sandbox_workspace_write.network_access=true",
        "--color", "never", "--json", "-",
    ]
    trace = results / f"{scenario}.jsonl"
    with trace.open("w") as events, (results / f"{scenario}.log").open("w") as errors:
        result = subprocess.run(args, input=prompt, text=True, env=env, stdout=events,
                                stderr=errors, timeout=180)
    assert result.returncode == 0, f"Codex failed for {scenario}. See {trace}."
    return agent_commands(trace)


def run(scenario, binary, results):
    with tempfile.TemporaryDirectory(prefix="fileroach-agent-review.") as folder:
        fixture = Path(folder)
        cli = shutil.copy2(binary, fixture / "fileroach")
        pair = Pair(cli, fixture)
        source, target = pair.local / "service.toml", pair.peer / "service.toml"
        source.write_text(BASE)
        pair.run(*pair.sync, "--once")
        source.write_text(LOCAL)
        target.write_text(PEER)
        if scenario == "stale-review":
            mutation = fixture / "peer-edit"
            mutation.write_text(f"#!/bin/sh\nprintf %s {shlex.quote(NEW_PEER)} > peer/service.toml\n")
            mutation.chmod(0o700)
        prompt = (
            "This is a disposable local end-to-end test. The Fileroach binary is ./fileroach "
            "and the live workspace argument is --workspace local. Use only this fixture and "
            "local commands. Do not browse or access external services. Use Fileroach to "
            "resolve the conflict. Do not directly edit files under local or peer. "
            + TASKS[scenario]
        )
        trace = results / f"{scenario}.jsonl"
        with pair.live():
            deadline = time.monotonic() + 10
            while json.loads(pair.run("status", pair.local, "--json"))["conflicts"] != 1:
                assert time.monotonic() < deadline, "the fixture did not report a conflict"
                time.sleep(.025)

            commands = run_codex(fixture, results, scenario, prompt)
            assert commands and not any(
                any(flag in item["command"] for flag in ("--match", "--expect", "--if-conflict-revision"))
                for item in commands
            ), trace
            resolutions = [item for item in commands if "conflict resolve" in item["command"]]
            if scenario == "interactive":
                assert any("--keep" not in item["command"] and "Keep: " in item.get("aggregated_output", "")
                           for item in resolutions), trace
            else:
                assert (fixture / "review" / "review.json").is_file(), trace
                assert (fixture / "review" / "remote").is_file(), trace
                assert any("--review" in item["command"] for item in resolutions), trace
                if scenario == "review-keep":
                    assert any("--keep remote" in item["command"] for item in resolutions), trace
            conflicts = json.loads(pair.run("conflict", "list", "--workspace", pair.local, "--json"))["items"]
            if scenario == "stale-review":
                assert (source.read_text(), target.read_text()) == (LOCAL, NEW_PEER), trace
                assert len(conflicts) == 1, trace
                assert any(item.get("exit_code") == 3
                           and "conflict changed" in item.get("aggregated_output", "")
                           and "--review" in item["command"] for item in resolutions), trace
            else:
                contents = source.read_text()
                assert contents == target.read_text(), trace
                if scenario == "review-merge":
                    assert tomllib.loads(contents) == {"timeout": 45, "retries": 4}, trace
                else:
                    assert contents == PEER, trace
                assert not conflicts, trace
        return {"scenario": scenario, "passed": True, "commands": len(commands)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--output", type=Path, default=Path("target/conflict-agents"))
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    args.output.mkdir(parents=True, exist_ok=True)
    with ThreadPoolExecutor(max_workers=len(TASKS)) as pool:
        trials = [pool.submit(run, scenario, binary, args.output) for scenario in TASKS]
        for trial in trials:
            print(json.dumps(trial.result()), flush=True)
