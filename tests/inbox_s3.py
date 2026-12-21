"""Pipe fixture used by provider::interop::s3_interop. Requires botocore.

By default compare every signed parameter with the AWS SDK offline. Set
FILEROACH_TEST_MINIO=1 to also exercise a disposable Docker MinIO instance.
"""
from contextlib import contextmanager
from datetime import datetime, timezone, timedelta
from http.client import HTTPConnection
import json
import os
import secrets
import subprocess
import sys
import time
from unittest.mock import patch
from urllib.parse import urlsplit, parse_qs

from botocore.config import Config
from botocore.session import Session


def client(service, url, creds):
    return Session().create_client(
        service, endpoint_url=url, region_name="us-east-1",
        aws_access_key_id=creds["AccessKeyId"],
        aws_secret_access_key=creds["SecretAccessKey"],
        aws_session_token=creds.get("SessionToken"),
        config=Config(signature_version="s3v4" if service == "s3" else "v4",
                      proxies={}, s3={"us_east_1_regional_endpoint": "regional", "addressing_style": "path" if url else "virtual"}))


@contextmanager
def backend():
    creds = {"AccessKeyId": secrets.token_hex(10), "SecretAccessKey": secrets.token_hex(20)}
    if os.environ.get("FILEROACH_TEST_MINIO") != "1":
        creds.update(SessionToken=secrets.token_urlsafe(100) + "+/=",
                     Expiration=(datetime.now(timezone.utc) + timedelta(minutes=15)).isoformat())
        yield None, creds
        return

    env = os.environ | {"MINIO_ROOT_USER": creds["AccessKeyId"],
                        "MINIO_ROOT_PASSWORD": creds["SecretAccessKey"]}
    container = subprocess.check_output([
        "docker", "run", "--rm", "-d", "--tmpfs", "/data",
        "-p", "127.0.0.1::9000", "-e", "MINIO_ROOT_USER", "-e", "MINIO_ROOT_PASSWORD",
        os.environ.get("FILEROACH_MINIO_IMAGE", "quay.io/minio/minio:RELEASE.2025-09-07T16-13-09Z"),
        "server", "/data"
    ], env=env, text=True).strip()
    try:
        address = subprocess.check_output(["docker", "port", container, "9000/tcp"],
                                          text=True).strip()
        port = int(address.removeprefix("127.0.0.1:"))
        for _ in range(100):
            conn = HTTPConnection("127.0.0.1", port, timeout=2)
            try:
                conn.request("GET", "/minio/health/ready")
                if conn.getresponse().status == 200:
                    break
            except OSError:
                pass
            finally:
                conn.close()
            time.sleep(.1)
        else:
            raise RuntimeError("MinIO not ready")
        endpoint = f"http://127.0.0.1:{port}"
        client("s3", endpoint, creds).create_bucket(Bucket="fr-test")
        session = client("sts", endpoint, creds).assume_role(
            RoleArn="arn:aws:iam::123456789012:role/test", RoleSessionName="fileroach",
            DurationSeconds=900)["Credentials"]
        session["Expiration"] = session["Expiration"].isoformat()
        yield port, session
    finally:
        subprocess.run(["docker", "rm", "-f", container], check=True, stdout=subprocess.DEVNULL)


def verify(s3, method, url):
    target = urlsplit(url)
    query = parse_qs(target.query)
    stamp = datetime.strptime(query["X-Amz-Date"][0], "%Y%m%dT%H%M%SZ")
    params = {"Bucket": "fr-test", "Key": target.path.split("/")[-1]}
    if method == "put_object":
        params["IfNoneMatch"] = "*"
    with patch("botocore.auth.get_current_datetime", return_value=stamp, create=True), \
            patch("botocore.auth.datetime") as clock:
        clock.datetime.utcnow.return_value = stamp
        expected = urlsplit(s3.generate_presigned_url(method, Params=params, ExpiresIn=120))
    if (target.netloc, target.path, query) != (expected.netloc, expected.path,
                                              parse_qs(expected.query)):
        raise RuntimeError(f"AWS SDK disagrees on {method}")


def request(port, method, url, headers, body=None):
    target = urlsplit(url)
    conn = HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request(method, target.path + "?" + target.query, body, headers)
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def run():
    with backend() as (port, creds):
        print(json.dumps([port, creds]), flush=True)
        put, get, expired, ciphertext = json.load(sys.stdin)
        data = bytes.fromhex(ciphertext)
        s3 = client("s3", f"http://127.0.0.1:{port}" if port else None, creds)
        verify(s3, "put_object", put)
        verify(s3, "get_object", get)
        verify(s3, "put_object", expired)
        if port:
            headers = {"If-None-Match": "*", "Content-Type": "application/octet-stream"}
            assert request(port, "GET", get, {})[0] == 404
            assert request(port, "PUT", expired, headers, data)[0] == 403
            wrong_key = put.replace("/fr-test/", "/fr-test/other-")
            assert request(port, "PUT", wrong_key, headers, data)[0] == 403
            assert request(port, "PUT", put, {}, data)[0] in (400, 403)
            assert request(port, "PUT", put, headers, data)[0] == 200
            assert request(port, "PUT", put, headers, b"duplicate")[0] == 412
            assert request(port, "GET", put, headers)[0] == 403
            assert request(port, "GET", get, {"Range": "bytes=0-0"}) == (206, data[:1])
            status, received = request(port, "GET", get, {})
            assert status == 200 and received == data
            data = received
        print("MinIO + botocore" if port else "botocore only (offline)", file=sys.stderr)
        sys.stdout.buffer.write(data)


if __name__ == "__main__":
    if sys.stdout.isatty() or not __debug__:
        raise RuntimeError("Run through the Rust test with Python assertions enabled")
    run()
