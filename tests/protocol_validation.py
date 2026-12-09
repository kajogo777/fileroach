"""Exercise rejection paths through the installed stdio executable."""

import argparse
import hashlib
from io import BytesIO
import json
from pathlib import Path
import struct
import subprocess
import tempfile
import time

from fixtures import local_config


def frame(value):
    body = json.dumps(value, separators=(",", ":")).encode()
    return struct.pack(">I", len(body)) + body


def hello(version, root=None):
    return frame({"Hello": {"version": version, "root": root, "ignore": []}})


def upload(path, content, expected=None):
    return {"id": "01" * 16, "path": path, "before": expected,
            "file": {"size": len(content), "hash": hashlib.sha256(content).hexdigest(),
                     "executable": False}}


def replies(data):
    stream = BytesIO(data)
    while header := stream.read(4):
        (size,) = struct.unpack(">I", header)
        yield json.loads(stream.read(size))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--version", default=19, type=int)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="fileroach-validation.") as tmp:
        parent = Path(tmp)
        root, outside = parent / "root", parent / "outside"
        root.mkdir()
        outside.mkdir()
        secret = outside / "protected"
        secret.write_bytes(b"unrelated fixture")
        (root / "link").symlink_to(outside, target_is_directory=True)
        excluded = root / "nested" / ".git" / "worktrees"
        excluded.mkdir(parents=True)
        local_config(root, "https://127.0.0.1:1", token_env="FILEROACH_TEST_TOKEN")
        rejected = subprocess.run([binary, "sync", "--once"], cwd=root, capture_output=True, timeout=8)
        assert rejected.returncode != 0 and b"--config" in rejected.stderr

        def run(data, diagnostic=None):
            result = subprocess.run([binary, "agent", "--stdio", root], input=data,
                                    capture_output=True, timeout=8)
            if diagnostic is None:
                assert result.returncode == 0, result.stderr
            else:
                assert result.returncode != 0 and diagnostic in result.stderr, result.stderr
            assert secret.read_bytes() == b"unrelated fixture"
            return list(replies(result.stdout))

        handshake = hello(args.version)
        run(hello(0), b"incompatible")
        run(hello(args.version, "../outside"), b"invalid")
        run(hello(args.version, "link"), b"authorized root")
        run(hello(args.version, "nested/.git/worktrees"), b"root path is excluded")
        assert not (excluded / ".fileroach").exists()
        run(handshake + struct.pack(">I", 8 * 1024 * 1024 + 1), b"size")
        run(handshake + b"\x00\x00\x00\x01\xff", b"expected value")

        for path in ["../outside/protected", str(secret), ".fileroach/replica"]:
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

        (root / "another").write_bytes(b"before")
        other = dict(changed, path="another", id="02" * 16)
        staged = frame({"StagePut": [changed, other]}) + b"after!" * 2
        install = frame("InstallPut")
        before_stage = run(handshake)[0]["Hello"]["generation"]
        for data, diagnostic in (
            (install, b"no staged upload"),
            (staged, b"fill whole buffer"),
            (staged + install[:-1], b"fill whole buffer"),
            (staged + frame("Barrier"), b"expected staged upload install frame"),
            (frame({"StagePut": [changed, upload("absent", b"new")]}), b"file replacements"),
        ):
            result = run(handshake + data, diagnostic)
            assert all("Done" not in reply for reply in result)
            assert (root / "good").read_bytes() == (root / "another").read_bytes() == b"before"
            assert run(handshake)[0]["Hello"]["generation"] == before_stage
            assert not list(root.glob(".fileroach/batch-direct-*"))
        _, committed = run(handshake + staged + install)
        assert committed["Done"]["generation"] == before_stage + 1
        assert (root / "good").read_bytes() == (root / "another").read_bytes() == b"after!"
        (root / "good").write_bytes(b"before")

        first = frame({"SeedPair": [upload("seed-first", b"abc")]}) + b"abc"
        second = frame({"Put": [upload("seed-next", b"def")]}) + b"def"
        _, a, b = run(handshake + first + second)
        assert a["Done"]["generation"] + 1 == b["Done"]["generation"]
        assert (root / "seed-first").read_bytes() == b"abc"
        assert (root / "seed-next").read_bytes() == b"def"

        first = frame({"SeedPair": [upload("seed-partial", b"ghi")]}) + b"ghi"
        broken = frame({"Put": [upload("seed-incomplete", b"jkl")]}) + b"j"
        _, ack, error = run(handshake + first + broken, b"fill whole buffer")
        assert ack["Done"]["generation"] == b["Done"]["generation"] + 1
        assert "Error" in error
        assert (root / "seed-partial").read_bytes() == b"ghi"
        assert not (root / "seed-incomplete").exists()
        assert not list(root.glob(".fileroach/stage-*"))

        first = frame({"SeedPair": [upload("seed-safe", b"mno")]}) + b"mno"
        _, ack, error = run(handshake + first + frame({"Put": [changed]}),
                            b"invalid upload batch")
        assert "Done" in ack and "Error" in error
        assert (root / "good").read_bytes() == b"before"

        capabilities = run(handshake)[0]["Hello"]
        assert capabilities["staged_seed"] and capabilities["large_seed_files"]
        seed_body = b"s" * (128 * 1024)
        following_body = b"t" * (256 * 1024)
        staged_seed = frame({"StageSeedPair": [upload("seed-gated", seed_body)]}) + seed_body
        following = frame({"Put": [upload("seed-following", following_body)]}) + following_body
        generation = run(handshake)[0]["Hello"]["generation"]
        for data, diagnostic in ((staged_seed, b"fill whole buffer"),
                                 (staged_seed + following, b"expected staged seed install frame")):
            result = run(handshake + data, diagnostic)
            assert all("Done" not in reply for reply in result)
            assert not (root / "seed-gated").exists() and not (root / "seed-following").exists()
            assert run(handshake)[0]["Hello"]["generation"] == generation
            assert not list(root.glob(".fileroach/stage-*"))
        _, a, b = run(handshake + staged_seed + install + following)
        assert a["Done"]["generation"] == generation + 1
        assert b["Done"]["generation"] == generation + 2
        assert (root / "seed-gated").read_bytes() == seed_body
        assert (root / "seed-following").read_bytes() == following_body

        tail = [upload("seed-tail-first", seed_body),
                dict(upload("seed-tail-last", following_body), id="02" * 16)]
        _, ack = run(handshake + frame({"Put": tail}) + seed_body + following_body)
        assert ack["Done"]["generation"] == generation + 3
        assert (root / "seed-tail-first").read_bytes() == seed_body
        assert (root / "seed-tail-last").read_bytes() == following_body

        oversized = upload("too-large", b"")
        oversized["file"]["size"] = 1024 * 1024 + 1
        run(handshake + frame({"StageSeedPair": [oversized]}), b"oversized file in batch")
        over_budget = [upload(f"over-budget-{i}", b"") for i in range(5)]
        for i, item in enumerate(over_budget):
            item["id"] = f"{i + 1:02x}" * 16
            item["file"]["size"] = 1024 * 1024
        run(handshake + frame({"StageSeedPair": over_budget}), b"oversized file batch")
        replacements = [upload("seed-gated", following_body, {"File": upload("seed-gated", seed_body)["file"]}),
                        dict(other, id="03" * 16)]
        run(handshake + frame({"StagePut": replacements}), b"oversized file in batch")
        assert (root / "seed-gated").read_bytes() == seed_body

        assert run(handshake)[0]["Hello"]["staged_replacement"]
        large = b"replacement" * 8192
        upload_large = upload("good", large, {"File": good["file"]})
        gated = frame({"StageReplacement": {"upload": upload_large, "content": "whole"}})
        generation = run(handshake)[0]["Hello"]["generation"]
        for data, diagnostic in ((gated + large[:4096], b"fill whole buffer"),
                                 (gated + large, b"fill whole buffer"),
                                 (gated + large + frame("Barrier"), b"expected staged replacement install frame")):
            result = run(handshake + data, diagnostic)
            assert all("Done" not in reply for reply in result)
            assert (root / "good").read_bytes() == b"before"
            assert run(handshake)[0]["Hello"]["generation"] == generation
            assert not list(root.glob(".fileroach/stage-*"))
        _, staged, committed = run(handshake + gated + large + install)
        assert staged == "Staged" and committed["Done"]["generation"] == generation + 1
        assert (root / "good").read_bytes() == large

        model = b"model basis" * (800 * 1024)
        (root / "model").write_bytes(model)
        basis = upload("model", model)["file"]
        assert run(handshake)[0]["Hello"]["sampled_basis"]
        samples = [{"offset": offset, "bytes": list(model[offset:offset + 32])}
                   for offset in range(0, 7 * 1024, 1024)]
        request = {"SampledBasis": {"path": "model", "file": basis, "samples": samples}}
        assert "Basis" in run(handshake + frame(request))[1]
        for sample in samples:
            sample["bytes"] = [255] * 32
        assert run(handshake + frame(request))[1] == "NoBasis"
        assert (root / "model").read_bytes() == model

        live = root / "changing"
        live.mkdir()
        racing = subprocess.Popen([binary, "agent", "--stdio", root], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            contents = b"fixture" * (64 * 1024)
            split = 128 * 1024
            path = "changing/protected"
            racing.stdin.write(handshake + frame({"Put": [upload(path, contents)]}) + contents[:split])
            racing.stdin.flush()
            deadline = time.monotonic() + 8
            while not any(candidate.stat().st_size for candidate in root.glob(".fileroach/stage-*")):
                assert racing.poll() is None and time.monotonic() < deadline
                time.sleep(.01)
            live.rename(root / "previous")
            live.symlink_to(outside, target_is_directory=True)
            _, error = racing.communicate(input=contents[split:], timeout=8)
            assert racing.returncode != 0 and b"directory" in error, error
            assert secret.read_bytes() == b"unrelated fixture"
            assert not (root / "previous" / "protected").exists()
        finally:
            if racing.poll() is None:
                racing.kill()
                racing.wait()
        print("Stdio validation, confinement, replay and invalid digest checks passed.")


if __name__ == "__main__":
    main()
