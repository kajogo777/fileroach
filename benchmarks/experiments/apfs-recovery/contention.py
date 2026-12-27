"""Run offline inbox recovery alongside durable live edits and a separate sync writer."""

import fcntl
import json
import math
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path.cwd() / "tests"))
from native_inbox import Sandbox, wait_for

here = Path(__file__).resolve().parent
now = time.perf_counter
roots = range(4)


def stats(values):
    v = sorted(values)
    return [
        len(v),
        round(statistics.median(v), 2),
        v[math.ceil(0.95 * len(v)) - 1],
        v[math.ceil(0.99 * len(v)) - 1],
    ]


def data(i, j):
    return i.to_bytes(2, "big") + j.to_bytes(4, "big") + bytes([j % 251]) * 4090


def prepare(base, build, count):
    bucket = base / "store"
    bucket.mkdir()
    a, b = [Sandbox(here / build, base / name, bucket) for name in ("sender", "receiver")]

    def configure(peer, other, address=None):
        peer.configure(other, listen=address is None, endpoint=address)
        header = peer.config.read_text().split("[roots.")[0]
        if address:
            header = 'inbox="test"\n' + header + '[stores.test]\nurl="s3://test-bucket"\n'
        for i in roots:
            (peer.directory / str(i)).mkdir()
        peer.config.write_text(
            header + "".join(f'[roots.r{i}]\nlocal="./{i}"\npeer="remote"\n' for i in roots)
        )

    configure(a, b)
    with a.run():
        configure(b, a, a.address())
        with b.run():
            wait_for(
                lambda: b.log.read_text().count('"type":"root_ready"') >= len(roots), timeout=30
            )
            b.flush()
        for i in roots:
            for j in range(count):
                p = a.directory / str(i) / f"{j:05}"
                p.write_bytes(data(i, j))
                p.chmod(0o700 if j % 7 == 0 else 0o600)
        subprocess.run(
            [a.binary, "--config", a.config, "flush", "--timeout", "90"],
            check=True,
            env=a.env,
            timeout=100,
            capture_output=True,
        )
    shutil.rmtree(a.directory)
    return b


def writer(path, stop):
    samples = []
    with path.open("wb", buffering=0) as f:
        while not stop.is_set():
            t = now()
            assert f.write(b"s" * 4096) == 4096
            fcntl.fcntl(f, fcntl.F_FULLFSYNC)
            samples.append(round((now() - t) * 1e3, 3))
            stop.wait(0.02)
    return samples


def exercise(base, build, count):
    bg = prepare(base, build, count) if build != "idle" else None
    a, b = [Sandbox(here / "baseline", base / name) for name in ("liveA", "liveB")]
    a.history = b.history = True
    a.configure(b, listen=True)

    def edit(j):
        content = data(5, j)
        start = now()
        tmp = a.directory / "save"
        tmp.write_bytes(content)
        tmp.replace(a.root / "edit")
        a.flush()
        elapsed = round((now() - start) * 1000, 3)
        assert (b.root / "edit").read_bytes() == content
        return elapsed

    def drain():
        result = subprocess.run(
            [bg.binary, "--config", bg.config, "drain", "--timeout", "120"],
            env=bg.env,
            check=False,
            capture_output=True,
            timeout=130,
        )
        end = now()
        assert result.returncode == 0, result.stderr
        return end

    def compete():
        samples = []
        stop = threading.Event()
        with ThreadPoolExecutor(2) as pool:
            start = now()
            if bg:
                (base / "before_batch_publication.resume").touch()
                finish = pool.submit(drain)
            sync = pool.submit(writer, base / "load", stop)
            try:
                while (not finish.done()) if bg else (now() - start < 6):
                    if samples:
                        time.sleep(0.010)
                        if bg and finish.done():
                            break
                    samples.append(edit(10 + len(samples)))
            finally:
                stop.set()
            end = finish.result() if bg else now()
            latencies = sync.result()
        return {
            "build": build,
            "files": count * len(roots) if bg else 0,
            "seconds": round(end - start, 4),
            "edit": stats(samples),
            "sync": stats(latencies),
            "edit_ms": samples,
            "sync_ms": latencies,
        }

    with a.run():
        b.configure(a, endpoint=a.address())
        with b.run():
            b.ready()
            b.flush()
            for j in range(5):
                edit(j)
            if bg:
                (base / "before_batch_publication.arm").touch()
                with bg.run(extra_env={"FILEROACH_TEST_PAUSE_DIR": str(base)}):
                    wait_for((base / "before_batch_publication.waiting").exists, timeout=20)
                    row = compete()
                    result = bg.cli("drain")
                    assert not result.returncode, result.stderr
                    for i in roots:
                        for j in range(count):
                            p = bg.directory / str(i) / f"{j:05}"
                            assert p.read_bytes() == data(i, j)
                            assert bool(p.stat().st_mode & 0o100) == (j % 7 == 0)
                    cursors = list(bg.state.glob("inbox-v2-*.json"))
                    assert len(cursors) == len(roots)
                    for cursor in cursors:
                        c = json.loads(cursor.read_bytes())
                        assert c["next"] >= 1 and c["installing"] is None
            else:
                row = compete()
    print(json.dumps(row), flush=True)


if __name__ == "__main__":
    if not __debug__:
        sys.exit("enable assertions")
    for build in sys.argv[2:]:
        with tempfile.TemporaryDirectory(prefix="fr-load.", dir=here) as d:
            exercise(Path(d), build, int(sys.argv[1]))
