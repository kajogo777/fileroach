"""Report reconciliation results when a previously listening peer dials.

Run with a Fileroach binary built with the fault-injection feature.
"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tests"))
from fixtures import sync_command


def trial(binary, scenario, reverse):
    original = b"version before the offline operation\n"
    replacement = b"updated version after exchange\n" * 8192
    with tempfile.TemporaryDirectory(prefix="fileroach-role-check.") as temporary:
        base = Path(temporary)
        a, b = base / "a", base / "b"
        a.mkdir()
        b.mkdir()
        left, right = a / "fixture", b / "fixture"
        env = os.environ | {"FILEROACH_STATE_DIR": str(base / "state")}

        def sync(local, peer, *, check, **extra_env):
            command = sync_command(binary, local, f"local:{peer}", "--once")
            return subprocess.run(command, env=env | extra_env, check=check,
                                  capture_output=True, timeout=15)

        left.write_bytes(original)
        sync(a, b, check=True)
        assert left.read_bytes() == right.read_bytes() == original
        if scenario == "offline-edit":
            left.write_bytes(replacement)
        else:
            if scenario == "lost-ack-then-delete":
                left.write_bytes(replacement)
                marker = base / "crash"
                stopped = sync(a, b, check=False,
                               FILEROACH_TEST_CRASH_AT="receiver.before_ack",
                               FILEROACH_TEST_CRASH_MARKER=str(marker))
                assert stopped.returncode and marker.read_text() == "receiver.before_ack"
                assert left.read_bytes() == right.read_bytes() == replacement
            left.unlink()

        local, peer = (b, a) if reverse else (a, b)
        result = sync(local, peer, check=False)
        assert result.returncode in (0, 2), (result.stdout, result.stderr)

        def version(path):
            if not path.exists():
                return "absent"
            return {original: "original", replacement: "replacement"}[path.read_bytes()]

        return dict(scenario=scenario, dialer="B" if reverse else "A",
                    a=version(left), b=version(right), exit=result.returncode)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    binary = parser.parse_args().binary.resolve(strict=True)
    for scenario in ("offline-delete", "offline-edit", "lost-ack-then-delete"):
        for reverse in (False, True):
            print(json.dumps(trial(binary, scenario, reverse)))


if __name__ == "__main__":
    main()
