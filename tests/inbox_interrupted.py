"""Close a real private Blob PUT mid-body. Input only via the Rust test's pipe."""
import http.client
import json
import sys
from urllib.parse import urlsplit


def interrupt():
    url, ciphertext = json.load(sys.stdin)
    target = urlsplit(url)
    if (target.scheme, target.netloc, target.path) != ("https", "vercel.com", "/api/blob/"):
        raise ValueError("unexpected Blob endpoint")
    body = bytes.fromhex(ciphertext)
    conn = http.client.HTTPSConnection(target.netloc, timeout=10)
    try:
        conn.putrequest("PUT", target.path + "?" + target.query)
        conn.putheader("content-type", "application/octet-stream")
        conn.putheader("x-vercel-blob-access", "private")
        conn.putheader("x-api-version", "12")
        conn.putheader("content-length", str(len(body)))
        conn.endheaders()
        conn.send(body[:len(body) // 2])
    finally:
        conn.close()


if __name__ == "__main__":
    try:
        interrupt()
    except Exception:
        # Transport exceptions can include signed URLs.
        sys.exit("failed to interrupt test upload")
