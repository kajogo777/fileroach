# FileRoach state audit

The first section summarizes current storage. The historical audit below describes the original layout. The 10,000-file comparison measures the initial compact format before account-wide pruning and durable watches. The current baseline adds one origin byte per entry. The record comparison measures format 2. The [current journal format](architecture.md#journal-layout) and [CLI guide](../README.md#inspect-and-manage-local-sync-state) describe the implemented changes.

## Current layout

Each peer resolves its own paths. A config can name multiple roots, and a single account can use several configs. The shared state directory defaults to `~/Library/Application Support/fileroach` on macOS and `~/.local/state/fileroach` on Linux. `XDG_STATE_HOME` selects its `fileroach` subdirectory. `FILEROACH_STATE_DIR` overrides both state and cache with the same explicit directory.

```text
<config>/fileroach.toml                            TOML roots, endpoints, public keys and policy
<state>/                                           shared by the local account
├── identity.lock                                  serializes access to identity
├── peer.cred                                      Linux encrypted systemd credential
├── sandbox.key                                    sandbox only, 32 private bytes, mode 0600
├── replica-<id>.redb                              one sync journal per local replica
└── replica-<id>.marker                            hard link to replica when supported
<cache>/verified-peer-binaries/<key>/<tag>/<os-arch>/fileroach
<root>/.fileroach/                                 private to this workspace
├── .gitignore                                     excludes local state from Git
├── lock                                           workspace writer lock
├── replica                                        hex ID and device/inode text
├── generation                                     big-endian u64
├── receipt-<generation>                           scope and binary proofs
├── stage-<id>                                     temporary filesystem entry
├── recovery-<id>.pending or batch-direct-<id>.pending   FRI1 install record
└── <key>[-<index>].payload                        staged or displaced entry
/tmp/fileroach-<uid>/<digest>.{sock,lock}           local session control
```

The platform cache defaults to `~/Library/Caches/fileroach` on macOS or `~/.cache/fileroach` on Linux. An absolute `XDG_CACHE_HOME` selects its `fileroach` subdirectory. SSH installs use `ssh-bin/fileroach-<version>` under the remote `FILEROACH_STATE_DIR` or `~/.fileroach`.

On macOS the private key lives in Keychain under service `fileroach-peer-identity`, keyed by the canonical state directory. Persistent private keys are independent of configs, journals and cache cleanup. The [journal layout](architecture.md#journal-layout) includes durable watch delivery in the same redb transaction. The account-wide prune command skips unacknowledged work. Workspace recovery stays on the destination filesystem for atomic installs. Session lock files can persist after exit. Removing them while another process is opening a session can break exclusion.

## End-to-end validation

On Apple Silicon macOS, I compared release builds of `820dc74` and format 2 over authenticated TCP loopback. Reproduce with `python3 benchmarks/state_peers.py BEFORE AFTER --pairs 6 --repetitions 5`. The harness alternates build order and creates new roots and identities for each trial. It verifies all file contents after initial sync, after each live flush and after restarting with the other peer dialing.

| Measure | 820dc74 | Format 2 | Change |
|---|---:|---:|---:|
| Seed 1,000 × 4 KiB files | 2,544.9 ms | 2,219.5 ms | -12.8% |
| Warm one-shot sync | 146.0 ms | 144.0 ms | -1.4% |
| Write and flush one file | 79.1 ms | 78.3 ms | -1.0% |
| Write and flush 100 files | 154.2 ms | 103.8 ms | -32.7% |
| Write and flush 16 MiB | 139.7 ms | 141.3 ms | +1.2% |
| Restart, reverse dialer and propagate 50 deletions | 1,288.3 ms | 1,265.3 ms | -1.8% |
| Allocated journal bytes across both peers | 2,027,520 | 663,552 | -67.3% |

Numbers are medians across six trials per build. Each warm and live result first takes the median of five repetitions within that trial. Seed and reversal run once per trial. The bulk workload creates a file and then replaces it four times. Timing excludes content checks. Allocation counts filesystem blocks after shutdown, excluding synchronized files, staging and caches.

An earlier single-sample run overlapping Linux tests showed slower warm and bulk medians. The repeated run included a slow third trial for format 2. All trials are included. A separate check timed 60 verified 16 MiB replacements per build, 15 per fresh peer pair after initial creation. Median write-to-flush time was 135.7 ms before and 134.8 ms after. The small bulk timing difference changed sign between workloads. This workload does not establish tail latency or throughput on a physical network.

Native peer fault tests passed on macOS and Linux. QEMU power cuts covered nine ext4 and ten Btrfs scenarios, checking the guest disk before Fileroach restarted and verifying reversed dial direction. The tests cover specific interruption points.

## Historical audit

Audited the Rust runtime at `3321d43` plus local working-tree changes, with redb 3.1.3. This covers both peers, bootstrap and CLI tools. Proposed history and agent features, build products, benchmark outputs and external tools' own credentials are outside the runtime inventory.

**Fix test isolation first.** On this Mac, the dominant pattern is hundreds of small databases left in the user state directory. For a large live tree, the highest leverage change measured here is compact baseline values. Keep redb as the single transactional engine, keep file installs on the destination filesystem, and drop legacy readers in one clean break.

## After implementation

I compared the original build at `3321d43` with the new journal on macOS. Each trial started two native peers with 10,000 identical 4 KiB files named `item-000000.bin` through `item-009999.bin`. After the initial one-shot sync, the dialing peer rewrote every hundredth file and synced again. I stopped both peers and measured allocated blocks. Each journal had 10,000 baseline rows, zero pending operations and an empty outbox.

| Allocated journal bytes | Original | Compact |
|---|---:|---:|
| Listener | 3,325,952 | 1,814,528 |
| Dialer | 5,611,520 | 1,896,448 |
| Both peers | 8,937,472 | 3,710,976 |

This workload used **58.5% less allocated journal space** across both peers. This is one trial per layout, including redb's page allocation after churn. Different filesystems, edit histories and path lengths can change the result. The test excludes synchronized file contents, staging, receipts and executable caches.

### Format 2 record sizes

| Fixture | Previous compact JSON | Binary | Reduction |
|---|---:|---:|---:|
| Pending send with before and after file entries | 386 B | 105 B | 73% |
| Scoped replacement batch with 256 members | 144,339 B | 33,607 B | 77% |

These compare encoded values only. They exclude table keys, database pages, filesystem block rounding and payload contents. The prior sizes use the previous JSON field layout without whitespace. The [pending fixture](../crates/fileroach-core/src/journal.rs) uses `src/main.rs`, two 4,096-byte file snapshots, streaming enabled and no install generation. The [batch fixture](../crates/fileroach-core/src/workspace/install.rs) uses eight-byte paths, before and after file entries, a repeated 32-byte scope filled with 7 and proofs filled with each member index. The new record includes the checksum. JSON byte-array sizes vary with their values. Settled roots retain neither type of record.

## Where the bytes went

Local snapshot from `fileroach state list --json`, filesystem block counts and a read-only redb scan of all 233 journals. The scan counted row key and value lengths without exporting paths or contents. There was no selected config. These are machine-specific observations. They exclude other machines, workspace directories, exported reviews and OS credential storage.

| Component | Count | Bytes |
|---|---:|---:|
| Journal file lengths | 233 | 186,560,512 (177.9 MiB) |
| Journal allocated blocks | 233 | 88,436,736 (84.3 MiB) |
| Live table keys and values combined | 41,296 rows | 8,114,385 (7.7 MiB) |
| Verified peer binary cache | Separate directory | 10.3 MiB allocated |

The first three rows measure the same files in different ways. Live data accounts for 9.2% of allocated journal bytes. The difference includes database structure, page allocation and unused space. It is not an estimate of recoverable space. Report allocated blocks alongside file lengths, especially on sparse filesystems.

| redb table | Rows | Key bytes | Value bytes |
|---|---:|---:|---:|
| meta | 471 | 4,036 | 17,331 |
| baseline | 21,293 | 243,392 | 2,380,666 |
| pending | 19,532 | 175,788 | 5,293,172 |
| checkpoint_outbox | 0 | 0 | 0 |

**Reproduced test leakage.** Running `FILEROACH_STATE_DIR="$scratch/state" cargo test --locked --lib` with a fresh temporary parent passed 23 tests. After the workspace tempdirs disappeared, three databases remained, allocating 560 KiB in total. Two had one baseline row each. The third had 256 baseline rows and 257 pending operations. [Three protocol tests](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/protocol.rs#L2420) create temporary roots but open normal journals outside them. Without isolation the journal resolver uses the real account.

The account had 152 one-row baselines, 76 with 256 rows and five with 337. Exactly 76 journals had 257 pending rows each, accounting for every pending row. The counts are consistent with 76 runs of the test pattern. They cannot establish provenance or authorize deletion. The remaining five were not attributed. The large pending share is specific to this sample and should not drive the normal steady-state design.

## Durable state inventory

### Account and credentials

[State path resolution](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/journal.rs#L563) chooses the first applicable absolute path below. Call it **S**. Each process resolves its own environment.

1. `$FILEROACH_STATE_DIR` directly, disabling legacy directory lookup.
2. `$XDG_STATE_HOME/fileroach`, including on macOS.
3. `~/Library/Application Support/fileroach` on macOS or `~/.local/state/fileroach` otherwise.

| Location | Format and ownership | Lifetime |
|---|---|---|
| `S/replica-<32 hex>.redb` | One database per local physical replica, outside the root. Names contain no config or path. | Survives workspace removal, config changes and re-creation. No automatic retirement. |
| `S/identity.lock` | File lock serializing identity access | Lock released on close. File can remain. |
| macOS Keychain | Generic password service `fileroach-peer-identity`, account is canonical S, 32 secret bytes | Persistent. Changing S can select another identity. |
| Linux `S/peer.cred` | Encrypted user credential via systemd-creds, staged as `.peer-<public key hex>` | Persistent. Keep separate from journal cleanup. |
| Sandbox `S/sandbox.key` | Raw 32-byte private key, mode 0600, explicit S | Sandbox lifetime. Non-sandbox ephemeral sessions can generate a RAM-only key via `FILEROACH_EPHEMERAL_PEER=1`. |
| `S/verified-peer-binaries/<signing key SHA-256>/<tag>/<platform>/fileroach` | Verified native executable, one per key/version/platform | Re-downloadable cache. No eviction found. |

Sources include [identity](../crates/fileroach/src/identity.rs), [journal open](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/journal.rs#L140) and [release cache](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/peer_release.rs#L37). Moving all of S to a cache directory or routinely clearing it risks losing identity and shared history.

### Journal contents

[Journal](../crates/fileroach-core/src/journal.rs) uses string keys and byte values. The initiating session holds baseline state in memory. A paired responder can mirror checkpoints into its own database without loading another full baseline. The working trees hold the user content. The journal retains metadata and proofs of progress, with no general content archive.

| Table and key | Value | Purpose |
|---|---|---|
| `meta/binding` | JSON peer replica, optional hex key pair joined by a colon, ignore list | Determines when prior knowledge applies |
| `meta/generation`, `meta/peer_checkpoint` | JSON integers | Peer progress and checkpoint acknowledgment |
| `baseline/<relative path>` | JSON Entry, e.g. File with size, 64 hex SHA-256 characters and executable flag, Directory or Symlink with target | Last agreed state for three-way reconciliation |
| `pending/<relative path>` | JSON Operation including path again, root ID, operation ID, flags, optional install generation, action, before and after | Durable intent, retry and lost-ack recovery |
| `checkpoint_outbox/<relative path>` | Copy of encoded baseline value, zero bytes for deletion | Latest changed state awaiting peer acknowledgment |

[Prepare and finish](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/journal.rs#L446) persist intent and then update baseline, pending, outbox and generations transactionally. Seed rollover can prepare the next batch in the same commit. [Checkpoint transmission](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/journal.rs#L357) reads baseline for full sends or outbox for incremental sends, then clears outbox after success. A peer change, ignore change or generation regression affects reuse. Never infer a safe delete from a missing baseline.

### Workspace on each peer

**W** is `<root>/.fileroach/`, excluded from sync. [Workspace open](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/workspace.rs#L335) locks W and checks ownership. [Atomic writes](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/workspace.rs#L2456) stage, sync, rename and sync the directory. Keeping payloads here allows same-filesystem publication and recovery even when S is on another volume.

| File under W | Representation | Retention |
|---|---|---|
| `lock` | OS lock on a file | File may persist. Lock belongs to open workspace. |
| `replica` | 32 hex ID, newline, decimal device and inode separated by a colon | Copied marker on another physical directory gets a fresh ID on open. |
| `generation` | 8-byte big-endian u64 | Effective generation is max of this and highest receipt filename. |
| `receipt-<16 hex generation>` | 32-byte scope followed by 1–256 proofs of 32 bytes each | 64–8,224 logical bytes per group. Peer compaction starts at 128 groups through acknowledged progress. Local scope cleanup can run earlier. Limit 16,384 groups. |
| `stage-<id>` | Temporary metadata bytes, regular content, directory or symlink | Removed on completion or by workspace recovery. |
| `recovery-<id>.json` and `.payload` | Single installation descriptor with path, before, after and optional receipt. Payload is a filesystem entry. | May hold a displaced user version. Recovery stops on ambiguity. |
| `batch-direct-<id>.json` and `batch-direct-<id>-<index>.payload` | JSON array of payload names, applications and optional receipts, plus staged or displaced files | Recovery also recognizes `batch-*` descriptors. Unreferenced direct payload cleanup follows descriptor recovery. |

See [recovery](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/workspace.rs#L495), [receipts](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/workspace.rs#L715), [batch records](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/workspace.rs#L1454) and [payload naming](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/protocol.rs#L2093). Small receipts can each cost a filesystem block. Staging can dwarf the database for large transfers. `FILEROACH_MAX_STAGING_BYTES` defaults to u64::MAX and limits checked staging requests, not total state. Never sweep W by age.

### Config, remote setup, exports and transient files

| Location | State and format |
|---|---|
| [Config](../crates/fileroach-cli/src/settings.rs) | Explicit `--config` or nearest ancestor `fileroach.toml`. TOML roots, paths, direction, ignores, endpoints and padded Base64 public keys. [Edits](../crates/fileroach-cli/src/config_edit.rs) lock the parent directory and stage `.fileroach-config-*` beside the file. |
| [SSH bootstrap](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/bootstrap.rs#L273) | Remote root `fileroach.toml` and `$FILEROACH_STATE_DIR/ssh-bin/fileroach-<version>` or `~/.fileroach/ssh-bin/fileroach-<version>`. Temporary `.install.*` binary. Default SSH install path differs from S. Remote runtime separately resolves S and W. |
| [Vercel sandbox](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/bootstrap.rs#L587) | Guest `/tmp/.fileroach-peer.XXXXXXXX/` contains executable, TOML and explicit S at `.fileroach/`. Failure cleanup attempts removal. Successful setup leaves the directory for the detached peer. Its synced root has its own W. |
| [Downloads and update](../crates/fileroach-cli/src/peer_release.rs) | Temporary directories in cache or system temp hold checksums, signature and tar.gz. Temporary executable beside destination for atomic install or replacement. |
| [Saved review](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/conflict_review.rs#L97) | User-selected directory outside local roots. Pretty `review.json` stores config path, conflict key and revision. Optional raw `local` and `remote` files, up to 128 KiB each. Explicit export retained by user. |
| [Session control](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/control.rs#L193) | `/tmp/fileroach-<uid>/<first 16 SHA-256 bytes of config path as hex>.sock` and sibling `.lock`. Unix socket carries JSON. Stale socket replaced on bind. |
| [Fault injection only](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/lib.rs#L38) | Caller-selected crash marker contains point name. Pause directory holds caller gates `.arm`, `.resume` and generated `.waiting` markers. |

### Memory and wire

* [SyncSession](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/lib.rs#L223) can hold local, peer and baseline path maps concurrently, plus conflicts, retries, pending paths, receipt candidates and transient plans. [Workspace](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/workspace.rs#L173) also retains per-file fingerprints, up to 64 append proofs, receipt generations and observer state. Writable redb cache is configured for 2 MiB per open database. No RSS measurement was made.
* [Protocol](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/protocol.rs#L210) uses length-prefixed JSON control frames, binary file streams, deltas and optional zstd. [Operation proofs](https://github.com/kajogo777/fileroach/blob/3321d43b5c81a888c834410d54f9170c5c18af47/src/protocol.rs#L1995) hash serialized JSON tuples. Changing shared serde implementations affects proof identity. Transfer compression does not compress journal rows.
* Runtime connection state, Noise keys, watcher queues and conflict lists live in memory. [Events](../crates/fileroach/src/events.rs) emits stdout JSON lines with a 128-event queue in live JSON mode and gap reporting. No persistent event log, chunk store or separate conflict database was found.

## Clean break and optimization order

1. **Isolate tests.** Inject a temporary state directory into the three protocol tests, shared across reconnects within each test. Avoid changing process-wide environment in parallel tests. Check that the parent user directory stays untouched and that dropping fixtures removes journals. Audit subprocess harnesses for the same property.
2. **Remove compatibility branches together.** Delete `BENTO_STATE_DIR`, sibling `Bento` or `bento` journal migration, `.bento` rename, `peer-<id>.json` v1 import, bare Snapshot row fallback, empty legacy pending markers, ID-only replica markers and 40-byte generation reads. Keep old private paths excluded from sync to prevent accidental publication. Replace migration tests with rejection and fresh-start coverage. Use a single format identifier and reject unknown state. No converter or dual reader. Finish outstanding installs with the existing build before intentionally reinitializing both peers. Retain credentials. A fresh sync loses shared deletion knowledge and can restore deleted paths or surface conflicts.
3. **Shrink active journals while keeping one database engine.** Use a tagged byte value for baseline entries with raw digest, u64 size and flags. Keep uncommon metadata and pending operations in JSON initially. Share one decoder across open, preview, mirror and checkpoint. Avoid adding a serialization dependency. Replace duplicated outbox values with a set of dirty paths, resolving each against baseline in the same read transaction. Missing baseline means deletion. Measure extra lookups and test repeated edits, delete/recreate, interrupted sends and role reversal.
4. **Reduce technology overlap.** Keep TOML for user config, JSON for CLI, wire and recovery descriptors, redb for transactions and OS credentials for secrets. `toml` handles typed reads, `toml_edit` preserves comments during edits and Taplo only formats. Remove Taplo if willing to narrow `config fmt` behavior, or make formatting optional. Dropping the direct `toml_edit` dependency alone leaves it transitive. Avoid a second database, compression layer or a shared writable account database that would couple independent sessions.
5. **Make retention visible.** Extend [state list](../crates/fileroach-cli/src/state_cli.rs) with totals by class, pending/outbox counts when readable, W receipt and payload bytes, cache versions and explicit busy/unknown status. Current cleanup is dry-run only and sees references from one config. Offer separate cache pruning and explicit replica retirement. Never classify disconnected roots as garbage. Measure receipt block use before redesigning compaction. Profile path duplication before interning strings.

## Storage experiment

Synthetic macOS run using the project's redb 3.1.3 and a 2 MiB cache. Each case created a fresh database with baseline and outbox tables, inserted 100,000 sorted 25-byte paths like `src/pkg0000/file000000.rs` in one transaction, committed, closed and measured file length and allocated blocks. JSON file values were 115 bytes for size 4096, a 64-digit hex hash and executable false. The 42-byte placeholder models tag, size, digest and flags. The dirty set used empty values for every key.

| Case | Logical MiB | Allocated MiB |
|---|---:|---:|
| JSON baseline, empty outbox | 32.1 | 28.7 |
| 42-byte baseline, empty outbox | 16.1 | 14.4 |
| JSON baseline, full copied outbox | 64.3 | 57.3 |
| JSON baseline, full path-only outbox | 64.3 | 35.0 |

Compact values saved 50% of allocated space in the baseline experiment. Path-only tracking saved 39% of total allocation in the full-outbox experiment and nothing with an empty outbox. These effects cannot be added. This is a layout comparison, not a production speed or steady-state guarantee. Before shipping, benchmark realistic incremental commits, peak and settled blocks, reopen time, RSS and checkpoint latency. Run lost-ack, crash-boundary and power-cut tests against the new format.
