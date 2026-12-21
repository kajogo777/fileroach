"""Two real CLI peers. Default to a disposable MinIO. Opt in to private Blob explicitly."""
from pathlib import Path
from contextlib import contextmanager
from tempfile import TemporaryDirectory
import argparse
import json
import os
import subprocess
from native_inbox import Sandbox, wait_for, content


@contextmanager
def backend(base, vercel):
    if vercel:
        store = os.environ["FILEROACH_VERCEL_TEST_STORE"]
        assert store.startswith("store_") and os.environ["VERCEL_OIDC_TOKEN"]
        assert not os.environ.get("BLOB_READ_WRITE_TOKEN")
        yield [f"vercel-blob://{store}"], {}, {}
        return
    from inbox_s3 import backend as minio, client
    os.environ["FILEROACH_TEST_MINIO"] = "1"
    with minio() as (port, creds):
        s3 = client("s3", f"http://127.0.0.1:{port}", creds)
        aws = base / "aws"
        aws.write_text('#!/bin/sh\n[ "$*" = "configure export-credentials --format process" ] || exit 1\nprintf "%s" "$SYNTHETIC_SESSION"\n')
        aws.chmod(0o700)
        env = {"FILEROACH_MINIO_PORT": str(port)}
        owner = env | {"PATH": str(base) + os.pathsep + os.environ["PATH"],
                       "SYNTHETIC_SESSION": json.dumps(creds)}
        s3.put_bucket_versioning(Bucket="fr-test", VersioningConfiguration={"Status": "Enabled"})
        yield ["s3://fr-test", "--region", "us-east-1"], owner, env


def exercise(binary, base, args, receiver, sender, count, prefixes):
    a, b = (Sandbox(binary, base / name) for name in ("sender", "receiver"))
    for k in list(a.env):
        if k.startswith(("AWS_", "VERCEL_", "BLOB_", "FILEROACH_VERCEL_")):
            del a.env[k]
    a.env.update(sender)
    b.env.update(receiver)
    b.env["FILEROACH_TEST_PREFIX_LOG"] = str(prefixes)
    a.configure(b, listen=True)
    with a.run():
        b.configure(a, endpoint=a.address())
        result = b.cli("bootstrap", *args)
        assert result.returncode == 0, result.stderr
        with b.run():
            b.ready()
            b.flush()
        (a.root / "first").write_text("pre-restart")
        a.flush()
    secret = next(a.state.glob("*.sender"))
    assert secret.stat().st_mode & 0o777 == 0o600
    before = json.loads(secret.read_bytes())
    assert before["next"] == 1
    with a.run():
        a.address()
        for i in range(count):
            (a.root / "latest").write_text(str(i))
            a.flush()
        data = os.urandom(9 * 1024 * 1024)
        (a.root / "payload").write_bytes(data)
        a.flush()
        after = json.loads(secret.read_bytes())
        assert after["prefix"] == before["prefix"] and after["chain"] != before["chain"]
        assert after["until"] == before["until"] and after["next"] == count + 2
        assert after["stage"] is None and after["last_receipt"]
        assert not any(url.encode() in a.cli("status", "--json").stdout for url in after["grant"]["urls"])
    with b.run():
        wait_for(lambda: content(b.root / "payload", data), timeout=120)
        assert content(b.root / "first", b"pre-restart")
        assert content(b.root / "latest", str(count-1).encode())
        report = json.loads(b.cli("drain", "--json").stdout)
        assert report["checkpoints"] == {"project": count+2}
        assert report["final_sequence_confirmed"] is False
        saved = json.loads(next(b.state.glob("inbox-v2-*.json")).read_bytes())
        assert saved["next"] == after["next"] and saved["chain"] == after["chain"]
        assert saved["previous"] == after["previous"]
        assert saved["grant"] is None
    print(count+2, "checkpoints, sender restart, multipart and repeated drain verified")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("enable assertions")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--vercel", action="store_true", help="requires @vercel/blob installed and a linked private development store")
    parser.add_argument("--count", type=int, default=3)
    opts = parser.parse_args()
    with TemporaryDirectory() as tmp:
        base = Path(tmp)
        prefixes = base / "prefixes"
        with backend(base, opts.vercel) as (args, owner, peer):
            try:
                exercise(opts.binary.resolve(), base, args, owner, peer, opts.count, prefixes)
            finally:
                if opts.vercel and prefixes.exists():
                    print("Cleaning test streams", prefixes.read_text(), flush=True)
                    subprocess.run(["node", "--input-type=module", "-e", """
import {list,del} from '@vercel/blob';
const auth={storeId:process.env.FILEROACH_VERCEL_TEST_STORE,oidcToken:process.env.VERCEL_OIDC_TOKEN};
for(const id of new Set(process.argv.slice(1))){
  if(!/^[0-9a-f]{32}$/.test(id))throw Error("invalid test prefix");
  const prefix='fr2-'+id+'-';
  for(let i=0;i<20;i++){
    const {blobs}=await list({...auth,prefix,limit:100});
    if(!blobs.length)break;
    if(!blobs.every(b=>b.pathname.startsWith(prefix)))throw Error("scope mismatch");
    await del(blobs.map(b=>b.url),auth);
  }
  if((await list({...auth,prefix})).blobs.length)throw Error("cleanup incomplete");
  console.log(prefix,"empty");
}""", *prefixes.read_text().splitlines()], check=True)
