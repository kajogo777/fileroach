# Durable sync without a fixed upload count

**Breaking change in this tree.** Both peers need protocol 2 and a new live connection. There is no reader or fallback for old uploads. The released v0.8.1 binary uses the earlier protocol.

## Limits to show before setup

| Constraint | Behavior |
| --- | --- |
| Offline time | Up to 24 hours from grant issuance. The provider can cut this short. Show the actual deadline and time left before disconnecting. Renewal requires a live connection to the receiver. |
| Expiry or outage | Keep pending work on disk. Report that uploads are blocked. Never report an unconfirmed checkpoint as durable. Earlier commits remain recoverable with valid receiver credentials and retained data. |
| Capacity | No fixed Fileroach upload count, file size or cumulative byte allowance. Provider quotas, bandwidth, storage costs, local disk and filesystem limits still apply. A leaked upload URL can cause repeated charges until it expires or the provider revokes access. |
| Memory | Share two active offline transfers per process. Stream data and manifest pages through bounded buffers. The existing workspace limit of one million entries or 256 MiB of accounted metadata per manifest remains. Total process memory also includes caches, history and other roots. |
| Discovery | New Vercel objects can arrive behind the current listing cursor. Rescan the commit prefix from the beginning. Listing cost grows with retained commits. Each pass allows five minutes of listing requests, checked between pages. A 16,384-record discovery window uses at most 64 MiB of temporary disk and advances through longer streams with additional passes. A scan cannot prove that the sender has finished. |
| Recovery | Keep the receiving workspace, journal, cursor, protected key state and every referenced object. Retention must cover the full recovery period, even if it extends beyond grant expiry. [Durable workspaces](durability-spec.md) are separate. |
| Security | Later identity-key theft alone must not expose v2 uploads. A compromised endpoint can expose local files and pending keys. Current chain-key theft can expose future edits until a fresh live key exchange. |

## Direct uploads

Keep the existing store URLs and commands. During a confirmed Noise IK session, establish one stream per paired root and direction. Agree on an opaque stream ID, baseline and policy binding. Persist the initial receiver state before confirming readiness.

Issue **two reusable signed PUT URLs** for that stream. One accepts linked data parts. The other accepts small commit records. Each PUT must return a distinct, retrievable object reference. Only the receiver can list or read objects. The sender gets no signing key, cloud login, delete permission or read permission. No online signing function is required.

### Amazon S3

Use a private [versioned bucket](https://docs.aws.amazon.com/AmazonS3/latest/userguide/versioning-workflows.html). Sign two exact keys. Each PUT changes the current version while preserving prior versions. Bind references to the exact key and returned version ID. Never depend on the latest version. Reject missing or null version IDs even on HTTP success. The receiver needs permission to list versions and read specific versions.

Use a dedicated bucket with versioning enabled and retain noncurrent versions. Existing create-only bucket policies can prevent reuse. Never weaken a policy or change an existing bucket silently. Test repeated writes and retrieval of both versions before enabling. A bucket with suspended versioning fails the check. [Temporary AWS credentials](https://docs.aws.amazon.com/AmazonS3/latest/userguide/using-presigned-url.html) can expire well before 24 hours.

### Private Vercel Blob

Use [signed PUT URLs](https://vercel.com/docs/vercel-blob/vercel-signed-urls) with fixed private base paths, provider-generated random suffixes, overwrites disabled and per-object size bounds. Save the returned pathname. Accept only paths in the expected store and stream. Keep the delegation signing token on the receiver.

The [live provider check](#private-vercel-blob-test) verified repeated writes. During setup, test two writes with the same URL and verify both private objects, their separate paths and their bytes. If this fails, report the incompatibility. Never silently grant broader access.

**A Vercel list cursor is valid only for one pass.** During a live test, writes arrived behind the cursor. Start each poll and each drain from the beginning of the commit prefix, including after restart. Page through all results, deduplicating by immutable receipt on disk. If a gap appears, rescan with backoff. Preserve any verified contiguous progress and report an incomplete drain on timeout. Treat rate limits, interrupted listings and authorization errors as failures. Bound the work of one drain to a specific observed checkpoint. Report the applied sequence and whether the sender independently confirmed the final sequence. Do not declare completion from an empty page, repeated scans or grant expiry alone.

Keep large data parts out of this listing. The receiver indexes verified receipt hashes on disk across the stream. Duplicate versions with new receipt IDs can require fresh reads against verified digests. A full pass incurs [list operations](https://vercel.com/docs/vercel-blob/usage-and-pricing#operation-rate-limits). Rotate the prefix after a successful live handoff to keep normal scans short. Do not drop unacknowledged commits to reduce cost.

## Grant lifecycle

- Set the deadline to the earliest of issuance plus 24 hours, provider authorization expiry and any shorter owner policy. Refresh proactively while connected. Show the remaining lifetime of the last confirmed grant. The receiver extends the reported deadline only after the sender acknowledges its durable save. Disconnecting or restarting cannot reset it.
- Persist the grant and pending work in protected sender state outside the synced tree. On restart take the exclusive root lock, verify the peer and policy and resume the same stream. Loss or rollback of state requires reconciliation.
- After expiry, stop starting PUTs. Record any valid in-flight receipts. A missing reply leaves that object unconfirmed. Keep pending work and report the blockage in `status`, JSON and `flush`. On reconnect reconcile committed work and renew permission for the same stream if still authorized. If the original authorization is unavailable after a policy or store change, retain the frozen bytes and cursor in a private blocked directory. Continue live reconciliation under the new policy without replaying the blocked upload. A one-shot session also isolates pending work because it issues no grant.
- Removing a peer stops renewal. Existing URLs may still accept writes until expiry. Check local authorization before applying changes. Keep URLs out of logs and diagnostics. The store can observe object sizes, timing and addresses and can withhold or delete objects.

## Publication and recovery

1. Number checkpoints in order. Include the stream ID, sequence, previous commit digest and baseline in authenticated records. Use checked counters. Small changes can fit in a commit alone.
2. Stage the exact encrypted records and retry state on private disk before upload. Write large data and manifest pages first. Record each provider receipt durably. Each encrypted data part links to the previous receipt and digest. The commit links to the last part. The manifest can span parts.
3. Publish the authenticated commit last. Retry lost replies with identical ciphertext. A new receipt may leave an unreferenced copy. Freeze commit bytes before first publication. Never regenerate the same checkpoint with different contents. Confirm `flush` only after all referenced objects and the commit have durable receipts and local progress is persisted.
4. Page through commit versions or suffixed names. Store discovery state on disk. Provider listing order and timestamps never define checkpoint order. Deduplicate identical authenticated commits, block conflicting authenticated records for the same sequence and never skip gaps. Revisit incomplete listings. A missing tail cannot prove freshness.
5. Follow authenticated references within the expected stream, verify every part and check for local conflicts before installing. Pin interrupted installs for idempotent recovery. Advance the cursor after durable installation. Record the adopted sequence and baseline digest transactionally. Keep the decryption cursor through interrupted or conflicted sessions. Confirm settlement with the peer before replacing the cursor and reclaiming its verified index. Cleanup is manual. Reclaim superseded and orphaned objects only when recovery and retry no longer need them.

## Forward secrecy independent of credentials

Establish fresh independent randomness over the confirmed live channel. Use a reviewed [symmetric-key ratchet](https://signal.org/docs/specifications/doubleratchet/) per stream and a fresh message key per checkpoint. Use ring ChaCha20-Poly1305 for authenticated records and a distinct final commit. The record format is specific to Fileroach and needs independent review. Bind both peers, direction, root, policy, stream, sequence and record type. Never derive keys from a URL or permanent identity alone.

Protect the in-progress checkpoint key until the part receipts and final encrypted commit are durable locally. Before sending that commit, persist the next chain state and exact retry bytes atomically. Retire the previous key once exact retries are possible without it. Commit the receiver's next state with the durable install cursor, then retire the preceding key. Never erase pending decryption keys on URL expiry. Use private state and exclude historical secrets from backups. Local rollback protection relies on the filesystem and operator. There is no hardware monotonic counter. Require independent review of the protocol, crash transitions and platform key erasure before claiming forward secrecy.

## Verification

See the [threat model and reproduction commands](inbox-threat-model.md). The native CLI transferred 302 checkpoints with versioned MinIO and 132 with a private Vercel development store. Each run included a sender restart, multipart recovery, two listing pages or more and a second drain. Private test prefixes were removed and checked. S3 coverage uses MinIO by design. No production AWS account was used.

The 24-hour scheduling test advances the clock. The large encrypted spool test streams 8 GiB plus 17 bytes through encryption and decryption without storing a complete file. The manifest test round-trips a manifest larger than 32 MiB. These are separate component tests. A full day of wall-clock operation and an end-to-end file above 8 GiB remain unverified.

### Private Vercel Blob test

On December 20, 2026, the [provider fixture](../tests/inbox_vercel_grants.mjs) used a private development store in iad1, development OIDC and `@vercel/blob` 2.4.0. Uploads used the signed URL alone. Owner reads bypassed the cache. Payloads were synthetic bytes.

| Check | Observed result |
| --- | --- |
| One data URL | 2,051 distinct paths including two identical payloads, a 33,619,968-byte object and 2,048 small writes. All 15 pages matched the receipts. |
| One commit URL | 300 distinct paths across three pages. |
| Full stress run | Including two expiry fixtures, all 2,353 objects were listed across 18 pages. All 34,222,080 bytes matched by SHA-256. |
| Permissions | Anonymous read, GET and DELETE with the PUT URL, changed path, changed suffix flag and changed overwrite flag all returned HTTP 403. |
| Limits | A 257-byte PUT under a 256-byte grant and a PUT after a six-second grant expired both returned HTTP 403. A fresh grant worked. Vercel issued 86,400-second grants. The run did not last 24 hours. |
| Interrupted upload | Closing the connection halfway through 64 KiB left no object visible on inspection. The same URL then accepted the full payload. |
| Concurrent listing | Start with eight writes. Read five entries and insert 32 more. Continuing from that cursor found 14 of 40 total in one run and 19 of 40 in another. Fresh scans found all 40, including one over eight pages. |

This checks provider behavior with a finite number of operations. It does not establish an unlimited provider quota, durability under a provider outage, long-term token validity after issuer rotation or correct v2 encryption, checkpoint recovery and key retirement. Run those checks separately.

#### Reproduction

Use an isolated **private** development store linked to a Vercel project. Set `FILEROACH_VERCEL_TEST_STORE` to its store ID and `LINKED_PROJECT` to the absolute path of that linked project outside synced folders. The test incurs storage, transfer and operation charges. The default is a small check. Add `--recovery` for the interruption and pagination cases or `--stress` for thousands of writes and reads. Stress pacing assumes a Pro account. Check [current provider limits and pricing](https://vercel.com/docs/vercel-blob/usage-and-pricing) first.

Run from the repository root with Node, npm, Python 3 and the Vercel CLI.

```sh
work=$(mktemp -d)
cp tests/inbox_vercel_grants.mjs tests/inbox_interrupted.py "$work/"
npm install --prefix "$work" --ignore-scripts --no-save @vercel/blob@2.4.0
export FILEROACH_VERCEL_TEST_STORE
(
  cd "$LINKED_PROJECT" || exit 1
  vercel env run -e development -- sh -c 'unset BLOB_READ_WRITE_TOKEN; exec node "$@"' _ "$work/inbox_vercel_grants.mjs" --recovery
)
```

The fixture prints a random test prefix, deletes only objects under that prefix and checks that the prefix is empty. If interrupted, inspect and clean up that exact prefix. The test keeps all expected receipts in memory to compare results. The production implementation must use a disk-backed index.
