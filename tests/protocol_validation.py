"""Exercise rejection paths through the installed stdio executable."""

import argparse
import hashlib
import json
from pathlib import Path
import struct
import subprocess
import tempfile


def frame(value):
    body = json.dumps(value, separators=(",", ":")).encode()
    return struct.pack(">I", len(body)) + body


def hello(version, root=None):
    return frame({"Hello": {"version": version, "root": root, "ignore": []}})


def upload(path, content, expected=None):
    return {"id": "01" * 16, "path": path, "before": expected,
            "file": {"size": len(content), "hash": hashlib.sha256(content).hexdigest(),
                     "executable": False}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--version", default=14, type=int)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="bento-validation.") as tmp:
        parent = Path(tmp)
        root, outside = parent / "root", parent / "outside"
        root.mkdir()
        outside.mkdir()
        secret = outside / "protected"
        secret.write_bytes(b"unrelated fixture")
        (root / "link").symlink_to(outside, target_is_directory=True)

        def run(data, diagnostic=None):
            result = subprocess.run([binary, "agent", "--stdio", "--root", root], input=data,
                                    capture_output=True, timeout=8)
            if diagnostic is None:
                assert result.returncode == 0, result.stderr
            else:
                assert result.returncode != 0 and diagnostic in result.stderr, result.stderr
            assert secret.read_bytes() == b"unrelated fixture"

        handshake = hello(args.version)
        run(hello(0), b"incompatible")
        run(hello(args.version, "../outside"), b"invalid")
        run(hello(args.version, "link"), b"authorized root")
        run(handshake + struct.pack(">I", 64 * 1024 * 1024 + 1), b"size")
        run(handshake + b"\x00\x00\x00\x01\xff", b"expected value")

        for path in ["../outside/protected", str(secret), ".bento/replica"]:
            run(handshake + frame({"Put": [upload(path, b"unexpected")]}), b"path")
        run(handshake + frame({"Put": [upload("link/protected", b"unexpected")]}) + b"unexpected",
            b"directory")

        good = upload("good", b"before")
        run(handshake + frame({"Put": [good, good]}), b"repeated operation ID")
        run(handshake + frame({"Put": [good]}) + b"before")
        run(handshake + frame({"Put": [good]}) + b"before", b"without overwriting")
        changed = upload("good", b"after!", {"File": good["file"]})
        run(handshake + frame({"Put": [changed]}) + b"wrong!", b"source changed")
        assert (root / "good").read_bytes() == b"before"
        print("Stdio validation, confinement, replay and invalid digest checks passed.")


if __name__ == "__main__":
    main()
