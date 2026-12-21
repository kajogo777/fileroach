# Durable sync security and recovery

**Limits first.** A disconnected drain cannot prove that storage showed the latest edit. A successful offline flush confirms provider acceptance. Keep the receiver’s original workspace, journal, identity, policy, private state and all referenced objects. A replacement machine cannot restore the workspace from these edits alone.

## Trust boundaries

| Actor | Authority and exposure |
| --- | --- |
| Receiver | Owns a private store, reads and lists versions, and delegates two reusable PUT URLs per stream. Pays storage, operation and transfer charges. |
| Sender | Can change shared paths, including deletions, and keep copies of anything it sends. No owner credentials are needed. |
| Provider | Observes request identities, opaque names, sizes, sequence numbers and timing. Can omit, reorder or delete objects. |
| Holder of a PUT URL | Can repeatedly upload until expiry, cause charges and disrupt delivery. A URL alone cannot authenticate a checkpoint. Revoking a peer stops renewal. |
| Local process with state access | Can read pending keys, signed URLs, paths, digests and exclusions. A compromised endpoint can also retain files or replace state. |

Keep state, credential files and backups outside every synced tree. Use a private dedicated store, retain noncurrent versions and set spending alerts. S3 presigned PUT URLs do not enforce the client’s part-size limit. Setup leaves two random 32-byte probes. Interrupted or repeated PUTs can leave unreferenced copies. Fileroach does not automatically delete cloud objects.

## Keys and crash boundaries

The receiver generates a new 32-byte secret for each stream and shares it over the confirmed Noise IK session. The [symmetric chain](https://signal.org/docs/specifications/doubleratchet/#symmetric-key-ratchet) derives independent message and next-chain keys using HMAC-SHA256 with distinct labels. The message key derives a fresh record key from a domain-separated SHA-256 digest of the negotiated peer keys, root names, replica identities, direction, ignore policy, stream ID, prior commit digest, record type, sequence, part number and 32-byte random salt.

Each record uses [ring ChaCha20-Poly1305](https://docs.rs/ring/latest/ring/aead/struct.LessSafeKey.html) with that digest as associated data and a single-use key with nonce zero. The encrypted checkpoint includes the baseline digest, length-prefixed manifest and file contents. Each part authenticates the previous receipt and ciphertext digest. A distinct final record commits the chain and total length. Small changes fit in this record alone.

1. The receiver persists its cursor before confirming readiness. The sender persists a grant only after confirmation. Cursor files use mode 0600 with atomic replacement and file and directory sync. Reads require ownership by the current effective user and no group or public permissions. A renewed deadline becomes visible on the receiver only after the sender confirms saving its grant.
2. The sender captures an encrypted spool, freezes each pending upload on disk and records the returned receipt in the next sealed record. A lost reply retries the same bytes. Before uploading the commit, the sender persists the next chain key with the commit digest. Pending commits do not count toward confirmed publication.
3. The receiver starts each listing from the beginning. Unverified positions and candidate records last only for the current pass. A private file holds up to 64 MiB of candidate bodies. A bounded index tracks up to 16,384 candidate receipts, retrieving uncached bytes again before authentication. The receiver repeats the listing for longer streams. The verified index retains a ciphertext digest and a receipt hash per installed checkpoint. It checks references, authentication, the baseline, paths, file hashes and conflicts before installing. A failed list or a visible gap fails the drain. A local plaintext temporary file is needed for reconstruction.
4. The receiver pins the commit digest before installation and advances its chain together with the durable cursor. Partial installs can be visible during recovery. Reconnecting records the installed sequence and a separate copy of the stream’s file metadata in the live journal. This costs up to one extra manifest per journal. It lets an interrupted handoff resume after unrelated files synced live, without rolling back the newer live versions. Adoption keeps the receiving key. The same stream can resume after a crash with a pending journal mirror only if the adopted baseline still matches and there is no pending filesystem operation. Both peers confirm the new stream after live settlement before replacing the cursor. The sender’s current live tree supersedes unconsumed edits during a successful live handoff.

After root admission, encrypted keepalives allow slow store operations to finish without extending the authentication deadline. If permissions change or the store cannot issue a grant, live sync can continue under the current policy. An incompatible pending upload is isolated in private state. Treat the retained sender cursor as sensitive until the operator has verified recovery and removed that blocked stream.

Long-term identity keys alone do not supply stream keys. The current chain can expose pending and future changes until a fresh live exchange. This design assumes honest, non-rolled-back local state. Atomic replacement does not guarantee physical erasure on copy-on-write storage. Snapshots, backups, process dumps and filesystem rollback may retain earlier secrets. There is no independent protocol audit or hardware rollback protection. Do not claim audited forward secrecy.

## Reproducing checks

From the repository root, use a disposable MinIO container, synthetic temporary credentials and a fault-injection build. The loopback endpoint is unavailable in ordinary builds.

```sh
cargo build --locked -p fileroach-cli --features fault-injection
FILEROACH_TEST_SLOW_GRANT=1 python3 tests/native_inbox.py target/debug/fileroach
uv run --with botocore tests/inbox_grants.py -v
uv run --with botocore tests/inbox_provider_e2e.py target/debug/fileroach --count 300
FILEROACH_TEST_MINIO=1 uv run --with botocore cargo test --locked -p fileroach --features cli --lib s3_interop -- --ignored
```

For private Blob, use the [isolated development project and npm setup](rfc-durable-sync.md#reproduction). The run incurs charges. Use an absolute path to the test binary. The fixture records generated prefixes, removes only this run’s objects and verifies cleanup.

```sh
export repo="$PWD" work FILEROACH_VERCEL_TEST_STORE
(
  cd "$LINKED_PROJECT" || exit 1
  vercel env run -e development -- sh -c '
    unset BLOB_READ_WRITE_TOKEN
    cd "$work" || exit 1
    exec python3 "$repo/tests/inbox_provider_e2e.py" "$repo/target/debug/fileroach" --vercel --count 130'
)
```
