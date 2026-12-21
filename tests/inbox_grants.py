"""Local versioned S3 grant prototype for docs/rfc-durable-sync.md.

Uses disposable MinIO and synthetic data. No Fileroach crypto or cloud account.
"""

from datetime import datetime, timedelta, timezone
from http.client import HTTPConnection
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from urllib.parse import urlsplit

from inbox_s3 import backend, client, request


BUCKET = "fr-test"


def sign(s3, key):
    return s3.generate_presigned_url(
        "put_object", Params={"Bucket": BUCKET, "Key": key}, ExpiresIn=120,
    )


def put(port, url, payload):
    target = urlsplit(url)
    conn = HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        conn.request("PUT", target.path + "?" + target.query, payload)
        res = conn.getresponse()
        res.read()
        version = res.getheader("x-amz-version-id")
        if res.status != 200 or version in (None, "", "null"):
            raise ValueError(f"No durable version receipt (HTTP {res.status})")
        return version
    finally:
        conn.close()


class GrantTests(unittest.TestCase):
    def setUp(self):
        os.environ["FILEROACH_TEST_MINIO"] = "1"
        self.port, creds = self.enterContext(backend())
        self.s3 = client("s3", f"http://127.0.0.1:{self.port}", creds)
        self.s3.put_bucket_versioning(Bucket=BUCKET, VersioningConfiguration={"Status": "Enabled"})

    def read(self, key, version):
        res = self.s3.get_object(Bucket=BUCKET, Key=key, VersionId=version)
        return res["Body"].read()

    def versions(self, key):
        pages = self.s3.get_paginator("list_object_versions").paginate(
            Bucket=BUCKET, Prefix=key, PaginationConfig={"PageSize": 37},
        )
        for page in pages:
            for entry in page.get("Versions", []):
                if entry["Key"] == key:
                    yield entry["VersionId"]

    def test_reusable_data_and_commit_urls(self):
        for name in ["fr2-test-data", "fr2-test-commit"]:
            url = sign(self.s3, name)
            expected = {}
            for i in range(300):
                payload = str(i).encode()
                expected[put(self.port, url, payload)] = payload
            self.assertEqual(len(expected), 300)
            for version in self.versions(name):
                self.assertEqual(self.read(name, version), expected.pop(version))
            self.assertFalse(expected)
            for method in ("GET", "DELETE"):
                self.assertEqual(request(self.port, method, url, {})[0], 403)
            wrong = url.replace("/fr-test/", "/fr-test/other-")
            self.assertEqual(request(self.port, "PUT", wrong, {}, b"changed")[0], 403)

    def test_lost_response_and_new_sender_process(self):
        name = "fr2-test-commit"
        url = sign(self.s3, name)
        with TemporaryDirectory() as tmp:
            pending = Path(tmp) / "retry"
            pending.write_bytes(os.urandom(8192))
            # The first worker discards its receipt. The second can only retry
            # the exact bytes. The receiver will encounter duplicate versions.
            for _ in range(2):
                result = subprocess.run(
                    [sys.executable, __file__, "send", str(self.port), str(pending)],
                    input=url, text=True, capture_output=True, check=True,
                )
            versions = list(self.versions(name))
            self.assertEqual(len(versions), 2)
            self.assertIn(result.stdout.strip(), versions)
            for version in versions:
                self.assertEqual(self.read(name, version), pending.read_bytes())

    def test_expiry_between_data_and_commit(self):
        data, commit = "fr2-test-data", "fr2-test-commit"
        receipt = put(self.port, sign(self.s3, data), b"pending part")
        past = datetime.now(timezone.utc).replace(tzinfo=None) - timedelta(minutes=5)
        with patch("botocore.auth.get_current_datetime", return_value=past, create=True), \
                patch("botocore.auth.datetime") as clock:
            clock.datetime.utcnow.return_value = past
            expired = sign(self.s3, commit)
        payload = receipt.encode()
        self.assertEqual(request(self.port, "PUT", expired, {}, payload)[0], 403)
        self.assertEqual(list(self.versions(commit)), [])
        # Reconnect and refresh permission for the same stream.
        final = put(self.port, sign(self.s3, commit), payload)
        self.assertEqual(self.read(data, self.read(commit, final).decode()), b"pending part")

    def test_refuse_unversioned_receipt(self):
        self.s3.put_bucket_versioning(Bucket=BUCKET, VersioningConfiguration={"Status": "Suspended"})
        with self.assertRaisesRegex(ValueError, "No durable version"):
            put(self.port, sign(self.s3, "fr2-test-data"), b"unsafe")


if __name__ == "__main__":
    if sys.argv[1:2] == ["send"]:
        print(put(int(sys.argv[2]), sys.stdin.read(), Path(sys.argv[3]).read_bytes()))
    else:
        unittest.main()
