# Offline inbox threat model

**Scope — durable sync with optional inboxes.** The target is a paired worktree that survives the loss of a temporary sender. The receiver must retain its identity, workspace, journal, policy and cursor. The last edits before a sandbox dies can still be lost if no upload completed. A replacement laptop cannot bootstrap from these deltas alone.

## Who can do what

| Actor | Authority and exposure |
| --- | --- |
| Receiving peer | Owns the private store and its bill. Uses temporary AWS credentials or Vercel OIDC. Issues 256 individual upload URLs for each receiving root. Reads the ciphertext and installs eligible changes. |
| Sending peer | Can write authorized changes, including deletions, and use the URLs until they expire. An approved receiver can direct encrypted uploads to a supported cloud provider without sender-side configuration. This discloses network and timing metadata. |
| Bucket operator or network observer | The provider sees the store, object names, sizes, request identities, timing and source addresses. A network observer can see endpoints and traffic patterns. The provider can withhold, reorder or delete data. |
| Holder of a leaked URL | Can consume a slot or incur charges. A URL alone grants no receiver identity or authority to authenticate a checkpoint. Revoking a peer does not revoke an outstanding URL. |
| Local user or process with access to state | Can see plaintext cursor metadata including changed paths, symlink targets, hashes, exclusions and progress. A process controlling the identity, configuration, credential chain or journal is inside the trust boundary. |

Keep state, identity files, cloud configuration and OIDC token files outside every synced tree. Protect access to the service environment and diagnostic logs. Use isolated private stores, restrict owner permissions, monitor spend and expire objects only after the longest recovery window. Preserve the receiving key securely. Its compromise can expose old ciphertext. A compromised authorized writer can intentionally corrupt shared files.

## Invariants and checks

| Invariant | Enforcement and evidence |
| --- | --- |
| Storage receives encrypted contents and paths | One-way Noise K with the paired static keys binds each object name and length. The index is inside the ciphertext. Tests reject the wrong recipient, sender, slot, modified content and truncation. |
| Grants stay scoped | The owner signs individual paths. The sender restricts HTTPS destinations, disables redirects and supplies no local cloud credential. Opt-in checks exercise wrong-key refusal and GET denial with PUT URLs on MinIO and private Vercel Blob. AWS production authorization is unverified. |
| Local policy remains authoritative | Check the mapped peer, last observed direction, combined exclusions, replica and settled journal. Tests change the observed policy after restart, exercise history on and off and verify ignored files stay absent. A disconnected peer cannot learn about a new revocation until contact resumes. |
| Flush requires an acknowledged destination | Persist the receiver cursor before acknowledging readiness. A lost PUT response blocks further success on that grant, including an empty diff after a revert. Tests simulate interrupted activation, expiry and a write followed by a lost response. |
| Recovery preserves independent edits | Verify required objects, the cumulative digest, paths, contents and local conflicts before installing a group. Record the head before writes and retry it before newer heads. Tests cover conflicts, corrupt and superseded slots, an interrupted installation followed by a revert, and recovery after deleting the sender. Individual installs can become visible before a complete group finishes. |
| Parallelism preserves order | Authenticate the head first. Offline uploads and downloads share two permits per process. Indexed recovery can borrow a free permit for a second concurrent read, then merges by sequence. The 32 MiB group budget triggers sequential replay for larger sets. Concurrent encrypted buffers, decoded objects and manifests can exceed that budget in memory. Cumulative state includes tombstones and is subject to live manifest limits. |

## Multipart delivery

Both peers must advertise multipart support. Each encrypted part binds its slot and repeats a random transfer ID, the starting slot and the total size. The receiver checks the sequence and lengths, verifies the baseline, manifest and file hashes, and checks conflicts before installing files. It pins the first slot so a crash retries the entire checkpoint. An incomplete upload can consume slots without producing a recoverable checkpoint.

Both peers can spool plaintext to an unnamed temporary file in the private state directory. Protect that directory as carefully as the workspace. Store setup also writes a random 32-byte probe under a fresh prefix. It contains no user data and can expire under the same retention policy.

## Reconnect and recovery

Only one machine may offer a receiving inbox for a pair of roots. Continuous sync rejects two simultaneous offers before issuing grants. Both machines can still edit files. A disconnected receiver checks for local conflicts before pinning the head of an install. An interrupted installation retries its exact head.

On reconnect, the receiver verifies the peer binding, generation, policy and original journal digest. It freezes the cursor and records the installed versions and pending mirror in one journal transaction. The pending mirror makes the receiver the coordinator for reconciliation. A persisted prefix makes retrying the transaction safe after a crash. This lets live sync distinguish an unpublished revert from a stale receiver copy, and surface divergent edits as conflicts. Inbox receipt alone never advances the live journal.

The CI process test covers both dial directions, rejection of two offers, an initially empty pair, sender removal, independent edits, deletions, recreations and conflicting edits. It kills the receiver after file installation and after the journal transaction, then restarts it. A unit test injects ENOSPC after a partial cursor write and verifies that the previous cursor survives and a retry succeeds.

## Operational limits and remaining validation

- Verify the production AWS CLI credential chain and HTTPS path against an isolated AWS bucket. S3 GET needs owner list permission to distinguish a missing object from denied access. The signed create-only PUT cannot enforce the client's per-object size cap. Establish spending alerts and a retention policy before issuing grants.
- Exercise an extended outage spanning automatic credential refresh. Short grant expiry, credential replacement and an interrupted Vercel upload were tested separately. The lost-response test uses a local fixture.
- Check disk exhaustion during journal commits. A Linux run using a 32 MiB tmpfs verified that two consecutive staging failures preserved the old file and a subsequent drain installed the complete 8 MiB update after freeing space. See the [four-root memory measurement](benchmarks.md#near-limit-recovery) for capacity planning.
- Treat a drain as recovery of visible contiguous data. A missing head cannot prove freshness or that the sender finished. Retain a trusted completion record separately if that guarantee is required.

## References

[Noise one-way patterns](https://noiseprotocol.org/noise.html#one-way-handshake-patterns) · [AWS presigned URLs](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html) · [S3 GetObject permissions](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html) · [Vercel private storage](https://vercel.com/docs/vercel-blob/private-storage)

## Provider checks

Run from the repository root. The S3 check requires Python 3 with botocore supporting conditional PutObject. The first command compares Fileroach's signed URLs against AWS SDK output with temporary synthetic credentials. Only the second starts a disposable MinIO container, requests temporary STS credentials, and tests missing keys, conditional writes, duplicate rejection, range reads and decryption. The container uses a random loopback port and temporary storage. Production endpoint validation stays enabled.

```sh
cargo test --release -p fileroach --features cli --lib s3_interop -- --ignored --nocapture
FILEROACH_TEST_MINIO=1 cargo test --release -p fileroach --features cli --lib s3_interop -- --ignored --nocapture
```

If the pinned image is unavailable, set `FILEROACH_MINIO_IMAGE` to a trusted local image with a `minio` entrypoint. The OrbStack run used a Linux arm64 binary built from the Go module `github.com/minio/minio@RELEASE.2025-09-07T16-13-09Z` (commit `07c3a429bfed`) on Alpine 3.23. The fixture uses path-style HTTP over loopback. It also checks denial of an expired signature, an altered key, an omitted signed condition and a read with PUT credentials.

Use an isolated development project for Vercel. Sign in through the CLI, connect a private test store to that project, and set `FILEROACH_VERCEL_TEST_STORE` to its store ID. The project must supply a valid `VERCEL_OIDC_TOKEN` or the service must have a refreshed `VERCEL_OIDC_TOKEN_FILE`. The CLI login is for managing the store. The Rust provider uses OIDC. The live check requires Python 3 for the mid-upload disconnect. It writes one encrypted fixture and attempts to delete that key. If interrupted, inspect the printed key for cleanup.

```sh
vercel env run --environment development -- cargo test --release -p fileroach --features cli --lib vercel_private_roundtrip -- --ignored --nocapture
```

### December 20 provider results

Both opt-in tests passed. Private Vercel Blob rejected an altered key, a GET using the PUT URL and a duplicate PUT. Its duplicate response was HTTP 400 with an explicit “already exists” message. A generic 400 fails the test. The owner read and decrypted the original object. A separate two-process run recovered two offline saves after removal of the sender. Listing the private store after cleanup returned no blobs.

The MinIO test used temporary STS credentials and confirmed missing-key 404, create 200, duplicate 412, range 206 and matching decrypted contents. The local container was removed. Vercel also refused a payload one byte larger than a deliberately reduced grant limit and a PUT after a short grant expired. Both responses returned 403 with the corresponding provider error. A renewed delegation extended the original lifetime. Closing the HTTPS connection halfway through the encrypted PUT left no visible partial object. The same URL then accepted the full fixture. A separate process test removed the OIDC file, checked that drain failed without changing local bytes, then atomically installed a different CLI-issued token. The running receiver recovered both deliveries without restarting.
