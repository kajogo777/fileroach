"""Run current config-based binaries and older binaries used in benchmark comparisons."""

from functools import lru_cache
from pathlib import Path
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tests"))
from fixtures import sync_command


@lru_cache
def uses_config(binary):
    help_text = subprocess.check_output([binary, "sync", "--help"])
    return b"--config" in help_text


def agent_arguments(args):
    return [
        arg.replace("agent --stdio --root ", "agent --stdio ") if isinstance(arg, str) else arg
        for arg in args
        if arg != "--root"
    ]


def fileroach_sync(binary, local, *args):
    if not uses_config(binary):
        return [binary, "sync", local, *args]
    if "--exec" in args:
        index = args.index("--exec")
        return sync_command(binary, local, agent_arguments(args[index + 2:]), *args[:index])
    endpoint, *options = args
    return sync_command(binary, local, endpoint, *options)


def metadata_dir(binary):
    return ".fileroach" if uses_config(binary) else ".bento"


def fileroach_agent(binary, remote):
    directory = [remote] if uses_config(binary) else ["--root", remote]
    return [binary, "agent", "--stdio", *directory]


def session_config(local):
    local = Path(local)
    custom = local.parent / f".{local.name}-transport.toml"
    return custom if custom.is_file() else local / "fileroach.toml"


def fileroach_flush(binary, local):
    config = ["--config", session_config(local)] if uses_config(binary) else [local]
    return [binary, "flush", *config]


def wait_for_live_ready(binary, process, log, *, timeout=30):
    if not uses_config(binary):
        return
    deadline = time.monotonic() + timeout
    with log.open("rb") as events:
        while process.poll() is None and time.monotonic() < deadline:
            if any(b'"type":"root_ready"' in line for line in events):
                return
            time.sleep(.01)
    diagnostic = log.read_text(errors="replace")[-1500:]
    raise RuntimeError(f"Fileroach did not report ready before the benchmark: {diagnostic}")


def keep_local(binary, local, file):
    options = dict(check=True, capture_output=True, timeout=30)
    if uses_config(binary):
        with tempfile.TemporaryDirectory(prefix="fileroach-bench-review.") as scratch:
            review = Path(scratch) / "review"
            command = [binary, "--config", session_config(local), "conflict"]
            subprocess.run([*command, "review", f"project:{file}", "--output", review], **options)
            subprocess.run([*command, "resolve", "--review", review, "--keep", "local"], **options)
    else:
        subprocess.run([binary, "resolve", file, "--keep", "local", "--workspace", local], **options)
