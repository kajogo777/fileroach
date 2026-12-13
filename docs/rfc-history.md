# RFC · Automatic local history and time travel

**Status** · Implementation under test, 12 December 2026. Set `history = true` at the top of the config for all local roots or under an individual root. An explicit root setting takes precedence. [Initial measurements](#11-implementation-results) exceed the proposed latency budgets. Keep the default off pending acceptance.

When a local tool or remote agent removes a protected directory, the owner should be able to unplug the network, restart Fileroach and restore the last good files on the surviving machine. Recovery should work even if the agent is gone, the history indexer was stopped, or the owner never ran a history command.

**Decision.** Prepare immutable copies of observed files in the background. For a destructive install, protect the exact entry about to be displaced and transfer ownership of its recovery record to local history before reporting success. Build searchable history and automatic tree revisions asynchronously. Keep the policy local, the wire protocol unchanged and the command surface small.

## 1. Required capabilities

| ID | Requirement | Observable result |
| --- | --- | --- |
| H1 | Recover peer deletes and overwrites | Every successful protected removal or replacement has a durable, locally addressable before-version through its retention period. This includes the first change during adoption. |
| H2 | Travel back in time | An owner can inspect a path, export a retained version, or restore a selected file, subtree or root by time or revision. Complete revisions are automatic. Known gaps and expired data are explicit. |
| H3 | Keep sync fast | A covered delete adds zero content reads, copies, network exchanges or synchronous durability barriers for history on the normal recorded install path. Measure total latency and throughput under background load. |
| H4 | Restore directly | Lookup uses an index and bounded recent records. File recovery needs no peer, tree scan, or replay from the beginning. Tree recovery writes only changed entries. |
| H5 | Preserve new work | Restore is a new, reversible local change. Concurrent edits, excluded children, independent peer changes and unsafe paths receive the same protection as ordinary installs. |
| H6 | Require no tuning | Once release gates pass, enable protection by default for eligible roots. Choose capture strategy, revision frequency, worker limits and retention automatically. Offer a local opt-out and explicit purge. |
| H7 | Bound failure impact | Bound memory, staging, pending records and storage. If protection fails, return a specific retryable failure before displacing an unprotected entry. Keep unrelated roots running. |
| H8 | Recover local changes and undo them offline | Each local root preserves the last durably captured version across external edits and deletions. An owner can reverse a recorded change or restore without rewinding unrelated work. |

**Scope.** Each configured root maintains local history independently of connection state or dial direction. It covers regular file bytes and the executable bit, directories, and validated relative symlinks. It excludes ignored paths, unsupported entries and private state. Preserve the metadata Fileroach can represent. A peer identity identifies a connection participant, never a specific process or human author. A version created and destroyed entirely on a disconnected agent is outside the surviving machine's observations.

**Relationship to the spec.** This advances the optional history phase. The history-free engine remains independently usable. Protected mode adds one admission rule to the installer. It may reject a destructive change when it cannot secure the prior entry. This is a deliberate availability tradeoff. Event consumers and background indexers never get an unbounded wait on the session thread. [Consumer isolation](SPEC.md#146-consumer-isolation) · [History principles](SPEC.md#15-future-history-checkpoints-and-undoredo) · [Design audit](performance-followup.md#wireguard-inspired-philosophy)

## 2. Owner experience

Whether a local editor or a peer deleted `src/parser.rs`, the first command recovers it if the path is absent and history covers the deletion. The second previews undoing the latest recorded change to that path. The remaining examples show investigation, offline export and a tree preview that returns plan ID `p72` for review.

~~~sh
fileroach restore --deleted -- src/parser.rs
fileroach undo -- src/parser.rs
fileroach log -- src/
fileroach restore --revision r184 --to ../inspection -- src/
fileroach restore --at "10 minutes ago" -- src/
fileroach restore --apply p72
~~~

Use existing `--root` and `--config` selection. A multi-root config requires a unique target for restore. `--json` exposes the same decisions as human output. Root-relative paths follow `--`. A literal `.` selects the entire root.

- `log` pages through retained changes with local sequence, observation time, action, origin when proven, and restorable IDs. A deletion shows an ID for the **prior contents**. A path version and a complete tree revision have distinct types. A user can recover a deleted file while the first tree revision is still building. Keep a latest-deletion marker through pruning so an expired or unavailable deletion cannot silently select an older incarnation of the path. Bound these markers to the searchable history interval and report expiry beyond it.
- `--deleted` on a directory selects the latest complete subtree before the removal began. Child deletions can span batches. Use a retained pre-removal manifest when the boundary is known. If grouping is ambiguous, show candidate revisions and individually recoverable children. Never assemble a supposedly complete directory from unrelated last-deleted files.
- `--at` resolves once to the latest retained complete observation at or before the requested instant. Show its actual time, scope and ID. Return the nearest choices on clock ambiguity, a known capture gap or expiry. `--revision` is exact. `--to` exports to a fresh destination outside active roots, with the same path and link checks.
- Pure additions use exclusive creation. Replacements and removals produce a review plan. `--apply` binds approval to the selected revision, root identity, scope and expected live entries. Expired or stale plans require a fresh preview. Report created, replaced, removed, skipped and conflicted paths, plus a resume ID for interrupted work.
- `status` reports protection state per root, coverage, latest complete revision, oldest available time, known gaps, storage use and any blocking path. `flush` keeps its existing meaning of durable synchronization. It includes the required before-version protection for admitted destructive changes. Building the next complete historical tree proceeds independently. [Flush contract](SPEC.md#182-flush)

### Undo on a local root

`fileroach undo -- PATH` previews the inverse of the latest recorded change touching that path, with its origin and affected entries. With no path, preview the last recorded change in the selected root. Show the observed grouping when multiple saves coalesced. A more recent change missing its prior contents must surface a gap. Never skip it and undo an earlier change instead. Use `fileroach undo --change c42` to target a specific change from `log`, including one received from a peer or made by a previous restore.

Undo uses the same review plan and `restore --apply` command. Bind each changed entry to both its recorded result and its prior state. If the live entry differs from the recorded result, show a conflict, even if the newer contents were already present at preview time. Recheck at apply. Offer extraction of the old bytes elsewhere. A plan ID names one operation across retries.

| Selected change | Checked inverse |
| --- | --- |
| Delete A | Recreate A only at an absent path. |
| Edit A to B | Restore A only while the current entry still matches B. |
| Create B | Remove B only after review, while it still matches and its contents are protected. |
| Rename or tree operation | Reverse only proven members within the selected scope. Require both endpoints of a proven rename. Show uncertain groupings as individual changes. |
| Restore or undo | Invert only the members that actually applied. Undoing an undo provides redo through the same mechanism. |

For example, a local build tool overwrites `settings.toml` and a peer edits `README.md` a minute later. Undoing the settings change only touches `settings.toml`. The result is a new local revision and follows ordinary sync rules when connected.

## 3. Where this fits today

The three-way reconciler can legitimately propagate a deletion when the other side still matches the common ancestor. The redb journal, replica generation and receipts establish what applied. Their checkpoint can outlive the file bytes. A JSON change carries before/after entries and an optional operation ID, but the live event queue can drop records under load. Neither source alone can supply H1. [Reconciler](../crates/fileroach-core/src/lib.rs#L1493) · [Journal](../crates/fileroach-core/src/journal.rs) · [Change](../crates/fileroach-core/src/lib.rs#L249) · [Event delivery](../crates/fileroach/src/events.rs#L19)

The installer already records expected entries, privately displaces the old entry, verifies it and cleans it up. History must cover each route below, including the path where a metadata batch succeeds only in part.

| Existing route | Required integration |
| --- | --- |
| [Local observation](../crates/fileroach-core/src/observer.rs#L55) and [workspace refresh](../crates/fileroach-core/src/workspace.rs#L811) | Compare verified live entries with the previous protected path state before replacing the manifest. Keep local capture active across peer disconnects. |
| [Single install](../crates/fileroach-core/src/workspace.rs#L1592) and [metadata apply](../crates/fileroach-core/src/workspace.rs#L1485) | Admit the preimage before mutation. Route direct destructive shortcuts such as receipt-free empty-directory removal through recorded installation when protected. Skip absent-to-absent retries. |
| [Replacement batches](../crates/fileroach-core/src/workspace.rs#L1337) and [single-file fallback](../crates/fileroach-core/src/protocol.rs#L2252) | Pin every displaced entry before the first exchange. Record outcomes separately for each member. |
| [Remote metadata application](../crates/fileroach-core/src/protocol.rs#L1827) and [local receive](../crates/fileroach-core/src/lib.rs#L1268) | Hand off successful members on both sides of a session, including an applied prefix followed by error. |
| [Restart cleanup](../crates/fileroach-core/src/workspace.rs#L443) and [receipt compaction](../crates/fileroach-core/src/workspace.rs#L711) | Discover pins before reclaiming objects. Resolve active installs before discarding evidence. Keep history independently readable after compaction. |

> **Implementation note · Sync storage.** The [format 2 journal](architecture.md#journal-layout) stores the current common baseline, outstanding operations and dirty checkpoint paths. Its binding can change when a root switches peers. History needs its own root-local lineage and retention policy so an offline owner can still restore a file after a rebind or sync reset. Share the [entry encoding](../crates/fileroach-core/src/record.rs) and verified content IDs. A baseline digest alone cannot establish that historical bytes exist. The durable watch queue coalesces edits and releases batches on acknowledgment. It cannot supply intermediate versions or act as the retention index.

## 4. Capture and storage

A **covered entry** has a durable, independently owned representation matching the exact expected entry. For a regular file, the lookup key is its existing SHA-256 content ID and size. The path record carries the executable bit. Links and directories fit in the record. A cached filename or an earlier revision of the same path cannot establish coverage. [Entry model](../crates/fileroach-core/src/workspace.rs#L62)

Use an owner-only `.fileroach/history/` namespace in the existing excluded workspace state, on the workspace volume. Bind its versioned header to the local replica identity. A replacement root starts a separate lineage. A copied or mismatched archive requires explicit local selection for export before reuse. The peer protocol grants no history inspection, retention or purge authority. This protects against agent actions propagated through sync. Direct owner-level OS access, loss of the entire root including private state, and device failure are separate failure domains.

| Durable structure | Role |
| --- | --- |
| Immutable objects keyed by digest | Store one standalone file per distinct regular-file content within a root initially. Publish with private staging, verification, data sync, exclusive naming and directory sync. |
| Pending descriptors | Bounded records in the existing state directory, keyed by lineage, local sequence and member. Include format version, scope, before/after entries, observation time, provenance and operation proof when available. |
| Local history database | Separate transactional index for path versions, deletion lookups, time to revision, shared manifest nodes, object ownership and restore progress. Start with redb to reuse existing storage expertise. |
| Complete revision | Root reference to a persistent ordered directory index. Copy only changed branches. Publish the root and its references together once every reachable object is durable. |

**Adoption and ongoing capture.** Feed the initial verified scan and subsequent dirty paths to bounded workers. Reuse authenticated transfer data only after content verification. Clone an exclusively owned verified stage when cheap, or capture from the installed path later and check the complete digest. Avoid holding up the entire seed. For a mutable source, verify the independent copy against the expected identity. A rename or hard link can leave a writer with access to the same inode. If a background capture loses a race, record the gap and retry the latest version. Prioritize a missing preimage needed by a pending destructive install.

Use capability probes for same-volume clones, with a verified streaming fallback. Reuse the Linux append path’s capability checks where applicable. A clone still needs durability and an independently writable destination. Keep archive objects read-only to normal code paths. Hash streamed restores inline and scrub retained objects in the background. A clone can rely on the verified private source under the ordinary trusted-storage model. Ingestion checks and scrubs cannot detect every latent media fault at clone time. Quarantine a known-bad object and mark dependent versions unavailable. [Linux FICLONE](https://man7.org/linux/man-pages/man2/ioctl_ficlone.2.html) · [Apple File System clones](https://developer.apple.com/documentation/foundation/about-apple-file-system) · [Current append implementation](../crates/fileroach-core/src/workspace.rs#L2254)

### Local edits and deletions outside Fileroach

Fileroach controls the ordering of its own installs. An editor, shell or local agent can unlink a file before the watcher runs. H8 therefore guarantees recovery of the last **durably captured** state. A file created and deleted between observations may have no recoverable copy. If A was captured and a local tool wrote B and immediately removed it, Fileroach can offer A with its capture time. It cannot certify B from a deletion notification.

Keep a durable per-path reference to the latest protected entry even while the first complete tree is building. Hold it through disconnection, restart and delayed scans. On a verified change, transfer the old reference into retention and record the observed transition in the same transaction that advances the path state. On deletion, store a tombstone. If capture of the replacement fails, keep the previous bytes available, mark the gap and retry. Apply the same retention floor to local prior versions. Under storage pressure report degraded capture immediately. External writers can continue making changes outside Fileroach’s control.

A running root owner observes paths while the peer is offline. After downtime, compare the retained state with the selected live paths before servicing undo or undelete. A verified absence can establish a net deletion even when its time or origin is unknown. Distinguish inaccessible paths and exclusions from absence. Deduplicate watcher echoes of installs and restores using durable operation evidence. Where evidence is ambiguous, expose the observed difference and avoid attributing it to an actor.

## 5. Acknowledgment and crash recovery

> **Implementation note · Installer.** [Single and batch descriptors](../crates/fileroach-core/src/workspace/install.rs) retain the `FRI1` reader. Protected destructive changes use [`FRI2`](architecture.md#local-history). The key stays fixed across the `.pending` to `.ready` rename and original indices identify displaced payloads. A bounded set of small before-versions can travel inside this local descriptor. They never travel over the peer protocol. Startup inventories both suffixes before sweeping payloads.

**Installer invariant.** Before Fileroach performs a destructive mutation, a durable intent owns the verified prior entry. Before successful return or peer acknowledgment, a durable applied record links that entry to its path. Before deleting that record, a committed history transaction owns the same reference. A working file, queued task or receipt digest alone never counts as ownership.

1. **Admit.** Under the workspace writer lock, reserve pending capacity, acquire pins against garbage collection and check exact coverage. On a miss, seal the prior entry first. On failure, leave the path intact and report a blocked change. A retry rechecks the live destination.
2. **Prepare.** Extend the shared installation descriptor with versioned history fields. Use the existing atomic write and directory barrier. Enforce size limits before publication, split oversized batches, and recover pins from these records on startup. Allocate ordered IDs under the root writer, above both the committed high-water mark and every surviving pending sequence. Tie replay to the install ID and member as well as the sequence.
3. **Apply.** Keep the existing parent validation, exchange or exclusive rename, displaced-entry check, directory sync and receipt or generation ordering. An entry already equal to the requested result produces no new deletion. A mismatch takes the existing rollback or uncertainty path.
4. **Hand off.** For a fully proven success, rename `<key>.pending` to `<key>.ready` in **the same state directory**, then sync that directory using the existing cleanup barrier. The name is the outcome marker. Retain displaced payloads until the handoff is durable. Defer their removal to bounded cleanup. Classify ready records separately from stages, active installs and orphaned payloads. Successful return requires the marker to be durable. [Cleanup](../crates/fileroach-core/src/workspace.rs#L1663) · [Atomic writes](../crates/fileroach-core/src/workspace.rs#L2463)
5. **Index.** A worker inserts path versions and durable object references idempotently, commits them, then unlinks consumed records. Readers merge the index with the bounded ready set under a consistent view. This permits immediate offline restore with a paused indexer. GC must see pins held by readers, pending records and any in-flight handoff.

The same-directory rename is an optimization to validate. It replaces descriptor deletion on paths already paying for cleanup sync. If a path lacks a sufficient barrier, add one and measure it separately. For mixed outcomes, durably publish a per-member result before releasing original recovery evidence. An interrupted operation with an ambiguous outcome retains its preimage for inspection. Keep the outcome separate from a proven deletion. Track unresolved members individually so advancing the index never skips a hole.

| Interruption | Required result on reopen |
| --- | --- |
| Object durable, intent absent | Working entry untouched. Reclaim the orphan after a complete pin inventory. |
| Intent present, mutation unclear | Inspect the original payload, installed entry and available proof. Keep uncertain bytes. Retry only proven unpublished work. |
| Exchange complete, receipt durable, ready rename interrupted | Resolve from surviving evidence before payload cleanup. A failed sync leaves the operation pending. |
| Ready durable, index stale, acknowledgment lost | Restore immediately from ready records. Deduplicate retries and suppress a second physical mutation. |
| Index committed, ready record still present | Return one version. Repeat cleanup safely. |
| Restore or pruning interrupted | Resume from committed members and durable reachability. Preserve intervening edits. |

**Startup order.** Under the root lock, inventory both active and ready descriptors before the existing orphan sweep. Validate owner, lineage, version, length, member count and paths. Reconstruct the pending path index and pins, then recover active installs. A ready record proves success even if the live path has since changed. Exclude ready records from install replay. Reclaim a displaced payload only after checking its ownership and matching the expected displaced entry. Preserve divergent payloads for review. A malformed record stops destructive admission and reclamation for that root.

History evidence has its own lifetime. Once handed off, sync may compact receipts and journal entries normally. A full queue must trigger bounded draining or a retryable admission error. No successful acknowledgment may depend on a later worker run.

## 6. Automatic time travel

Use the same root-local sequence allocator for observations and installs, independent of wall time and peer clocks. A single ordered publisher associates captured entries with the matching observation even if workers finish out of order. Start with the verified baseline. Publish subsequent complete revisions from changed paths after each settled burst, periodically during continuous activity, and at clean shutdown when possible. The scheduler bounds delay and adjusts to load. Coalescing tree observations never discards a protected destructive record.

A complete revision describes one observed manifest in its recorded scope. Every included entry is reconstructable. During watcher overflow, restart, scope change or lost capture, close the continuous interval, verify the tree again and establish a new baseline before declaring complete coverage. Events that disappeared between observations cannot be reconstructed. A multi-file application transaction still needs coordination with its writer.

**Example.** Revision `r184` contains an uncommitted source tree. A peer removes 800 files in several batches. Keep the last complete pre-change revision pinned during that reconciliation, expose each admitted deletion immediately, then publish the resulting tree when complete. The owner can restore `r184` even if the indexer saw the deletion batches out of order. When a first baseline never completed, report exactly which files are available instead of claiming a complete tree.

## 7. Restore and reconciliation

1. Resolve the requested version locally. A path lookup uses an ordered predecessor query and a bounded pending lookup. A subtree diff descends changed manifest branches where both sides have verified manifests. Refresh dirty live paths before preview and verify the selected scope after observation gaps or an offline interval. A cold tree preview may require a scan. A single-file restore only inspects its destination and ancestors.
2. Pin the source and the entries a restore will displace. Exclude currently unauthorized paths and reject unsafe links, case collisions and obstructed parents. Limit removals to tracked, in-scope entries expressly reviewed in the plan. Protect newly created or excluded children. Create parents first and remove empty directories last.
3. Stage each changed file by clone or one streaming copy. Use checked installs under the root writer lock. Route history requests to a local root owner even during reconnect. This requires a control path independent of the [connected session request handler](../crates/fileroach/src/native.rs#L774). With no session, acquire the same lock offline. Serialize with sync in bounded batches, recording completed members durably. A retry revalidates all remaining preconditions and never overwrites intervening edits. Multi-path restoration can be partially visible. A failed member must be reported.
4. Record restore intent before publication, including the previous live entry, target and known common checkpoint. Mark installed paths dirty. Report local durability as soon as the requested installs and progress are durable. Let ordinary reconciliation propagate the edits according to direction. Keep replica identity, receipt sequence and common checkpoint monotonic.
5. **Guard against a repeated deletion.** Suppose both peers had A, the peer deleted A, and the owner restored A offline before the common checkpoint settled. The local entry can equal the old ancestor. While restore intent is pending, reject any inbound operation that would silently undo it, on either session role. If recovery proves the shared deletion, reconcile the restoration as a new creation. If the peer already matches, settle normally. Otherwise preserve the local file and surface a conflict. Retire intent after confirmed convergence, explicit resolution or a superseding verified local edit that inherits the unresolved divergence. [Three-way decision](../crates/fileroach-core/src/lib.rs#L1509) · [Checked resolution](../crates/fileroach-core/src/conflict.rs#L245)

## 8. Retention and pressure

> **Review point · Pruning.** Keep the existing account-wide `state prune` preview and apply workflow. A missing workspace marker can establish eligibility for sync journal cleanup only. It grants no authority to delete history. Count archive bytes separately from sync state and disposable downloads. Report expired history as reclaimable only after the root owner has checked retention, readers, active installs, ready records, restore plans and object reachability. Keep a reviewed purge separate from routine pruning. The marker hard link is suitable for identifying a workspace but cannot protect mutable file contents.

Use a local budget per volume with coordinated reservations across active roots. Account for object allocation, metadata, tail records, displaced payloads, temporary copies and staging. Preserve free space for foreground work, start reclamation above the reserve and stop after recovering a margin. Treat allocation estimates as advisory and handle real quota, inode and write failures. Keep worker count, queued bytes, open files and disk concurrency bounded. Throttle speculative work when foreground latency rises.

Keep recent revisions densely, then retain progressively fewer hourly and daily representatives. Prioritize recovery from destructive operations over intermediate observations. The proposed minimum keeps every protected before-version for at least 24 hours after successful handoff, including across restart, unless the owner explicitly purges it. Start the expiry clock at durable indexing to give delayed records the full window. Defer expiry on detected clock anomalies. Keep the pre-change revision of an active removal pinned. Apply the same minimum to that revision after completion. The minimum prevents a burst of agent writes from immediately evicting the files the owner needs. Measure this default before rollout. If capacity cannot support the guarantee, reject the next affected destructive operation and expose the blocker. Never silently shorten the promised window.

Keep the latest complete manifest, protected versions, active readers, pending installs and restores pinned. Retire obsolete references transactionally, then reclaim unreachable data in bounded passes coordinated with pin acquisition. Treat a missing or unreadable index conservatively and suspend collection until ownership can be established. Storage for the current manifest on a copying volume can approach a second full working set. Report degraded tree coverage when a baseline cannot fit. Continue exact per-entry protection wherever capacity permits.

Working-tree deletion leaves historical copies. Expose local inventory, opt-out and an explicit reviewed purge by root or path. Purge reports affected revisions and removes references to the selected data, invalidating complete revisions that can no longer be reconstructed. Shared objects survive while independently referenced. Resolve active recovery obligations before purge. Disabling future capture and cleaning a sync journal are separate from purging history.

## 9. Prior art and design choices

| Evidence | Application to Fileroach |
| --- | --- |
| Syncthing versions remote replacements and deletions and can thin older versions by age. [File versioning](https://docs.syncthing.net/users/versioning.html) | Protect the receiving side locally. Give destructive events a guaranteed recovery window before thinning. |
| Tomo documents adaptive coalescing under write bursts. [History modes](https://tomo-sync.dev/docs/configuration.html) | Group automatic tree revisions under load and preserve every protected before-version independently. |
| Restic references immutable content and trees by identity. [Repository design](https://restic.readthedocs.io/en/latest/100_references.html) | Share unchanged contents and manifest branches across revisions. Make object lifetime follow reachability. |
| Lillibridge, Eshghi and Bhagwat measured how deduplication fragmentation can degrade restore performance as backups age. [FAST 2013](https://www.usenix.org/conference/fast13/technical-sessions/presentation/lillibridge) | Start with directly clonable whole files. Measure aged archives and append-heavy storage growth before introducing chunk layouts or delta chains. |
| Pillai et al. found that application crash protocols depend on filesystem-specific persistence behavior. [OSDI 2014](https://www.usenix.org/conference/osdi14/technical-sessions/presentation/pillai) | Verify the actual descriptor, rename, file and directory barriers on each supported filesystem. |
| Mohan et al. explored bounded workloads with crashes after persistence operations. [OSDI 2018](https://www.usenix.org/system/files/osdi18-mohan.pdf) | Enumerate small sequences of delete, replace, restore, retry and GC around each durable transition, then exercise real power cuts. |

## 10. Single-release acceptance

These criteria apply together. The measurements below cover only part of the required matrix.

| Gate | Evidence required |
| --- | --- |
| H1, H7 · Durability | Extend [fault injection](../tests/fault_boundaries.py) and [guest power cuts](../tests/power_cut.py). After every successful protected mutation, restart offline with indexing paused and recover the exact prior hash, executable bit or link target. Exercise mixed batches, lost acknowledgments, receipt compaction, both dial directions, older peers and open writers. |
| H2, H6 · History | Test automatic adoption, first delete during baseline, continuous edits, observer overflow, clock reversal, scope changes, directory removal across batches, immediate expiry pressure, purge and concurrent collection. Verify the protected window through restart and exact gap reporting. |
| H3 · Sync | Randomize paired history-on/off runs on APFS, reflink-capable Linux and a copying volume with identical durability. Measure source edits, seed, mass deletion, large appends, sustained contention and idle cost. Separate covered hits, cold misses and saturated storage. Trace reads, bytes, barriers and wire messages. [Live I/O](../benchmarks/live_io.py) · [Agent workloads](../benchmarks/agent_workloads.py) |
| H4 · Restore | Measure invocation through local durable publication, including lookup, staging and commit. Test cold and warm caches, live and stopped sessions, a small file, a large clone, portable copy, and a sparse tree change. Compare against the same checked install from an already selected object. Track scaling with archive age, object count and pending depth. |
| H8 · Local undo | Exercise local shell deletions, editor replacements and recursive removal with the peer offline. Restart before watcher delivery, restore a captured file, and report a missed intermediate version accurately. Undo a creation, edit, deletion and partial tree restore. Retry the same plan, race a new edit, and reconnect after undo both before and after deletion propagation. Verify that unrelated work survives. |
| H5 · Reconciliation | Verify the offline A/delete/A case with an unconfirmed checkpoint, simultaneous peer edits, receive-only policy, changed parents, case collisions, excluded children and interruption after each member. Repeat after role reversal. |

**Proposed performance decision.** Before comparison, estimate run-to-run variation with repeated baseline runs. On representative steady-state workloads require the upper 95% confidence bound on added p95 and p99 sync latency and throughput loss to stay within a predeclared 2% margin. Report absolute times and confidence intervals. A noisy result is inconclusive. For a single-file restore target at most 5 ms added p95 over the same direct checked install on reference local SSDs, measured separately for a live and stopped session. Require zero history-only full-content passes on the verified clone path, one streaming pass for a copy, and zero unchanged file rewrites on a tree restore. Publish cold adoption and pressure results separately. The relative and absolute margins are proposed engineering gates, subject to review before benchmarking.

**Release scope.** Deliver local and peer recovery, undo, automatic revisions, retention and resumable restore together. All eight requirements gate the same release, including disabled-path behavior, upgrade testing and documentation of retained data. An older remote peer needs no archive capability. Drain pending records before a supported local downgrade. A legacy local binary can bypass protection. On return to a history-aware binary, treat an unverified interval as a gap and rebuild coverage. Verify the on-disk compatibility strategy with old binaries before release. Unsupported local formats must fail visibly.

**Open measurements.** Determine whether the proposed minimum window fits real agent churn, whether cold capture on copying filesystems can keep up with seed throughput, and whether same-directory handoff passes crash testing without an extra barrier. If a platform requires another sync, preserve durability and report the performance cost before enabling that path by default.

## 11. Implementation results

The native CLI has a single opt-in implementation of capture, offline and live recovery, log, undo, review, resume, export, time selection and retention. The peer protocol and format 2 sync journal are unchanged. See the [owner instructions](../README.md#recover-a-file-or-undo-an-edit) and [storage layout](architecture.md#local-history).

### Latency on this development machine

Two alternating pairs of release builds on Apple silicon, local APFS, encrypted loopback. The baseline was built from the working tree before the history changes. The comparison enables history at both ends. Each pair exercised 100 successive 4 KiB replacements per build. Times below are the medians of the two per-run statistics in milliseconds. Visibility ends when the receiving file matches. Flush includes the durable peer checkpoint. The file and directory selection safety checks added after timing do not change the measured sync path.

| Operation | Baseline | History enabled |
| --- | ---: | ---: |
| Edit to peer visibility, p50 | 69.65 | 69.69 |
| Edit to peer visibility, p95 | 79.97 | 83.17 |
| Edit to peer visibility, p99 | 83.31 | 88.45 |
| Single edit through flush | 73.52 | 78.24 |
| 100 edits through flush | 100.80 | 102.25 |
| 16 MiB through flush | 154.54 | 156.94 |
| Initial 300-file seed | 841.73 | 965.21 |
| Unchanged one-shot sync | 126.32 | 165.35 |
| Reverse direction with 50 deletions | 1160.07 | 2549.73 |

The flush benchmarks took three repetitions per workload per pair. Each reverse run was measured once per build per pair. Enabled reverse runs took 1274 and 3826 ms. That spread warrants investigation. Median p95 visibility increased about 4% and p99 about 6%. Two pairs cannot establish a meaningful upper 95% confidence bound. The 2% gate remains open.

Each enabled run also measured 30 local undeletes per mode including CLI invocation, pathname lookup, publication and content verification after timing. The running owner had no connected peer. The p95 ranges were 45.7–45.9 ms with a running owner and 59.6–64.6 ms with sync stopped. In a separate in-process experiment, 40 alternating operations compared a checked install from known bytes against undeleting an immediately removed file. Warm p95 was 12.1 vs 28.8 ms. Reopening the root each time gave 18.4 vs 37.8 ms. Both exceed the proposed 5 ms overhead budget. The experiment includes discovering the local deletion. It excludes process startup and teardown.

~~~sh
python3 benchmarks/history.py BEFORE AFTER
python3 benchmarks/state_peers.py BEFORE AFTER --history --pairs 2 --files 300 --repetitions 3
cargo test --locked --release --lib measure_undelete_overhead -- --ignored --nocapture
~~~

A [separate Mac-to-Btrfs profile](performance-progress.md#history-and-sync-latency-on-a-warm-tree) includes history placement controls, comparison with Tomo and the candidate seal and capture changes. The earlier local APFS numbers above measure a different route and workload.

### Durability evidence and limits

[Native history tests](../tests/native_history.py) exercise authenticated peer deletion and overwrite, local deletion, offline restore, executable flags, safe link export, stale undo refusal, time selection, a 72-entry tree, review paging, retry, purge and disabled history. Five receiver process kills cover delete rename, handoff, pre-acknowledgment, index commit and descriptor cleanup. A sixth interrupts a two-file restore after its first publication. All recovered the expected bytes. A retention test checks that a delayed handoff receives a fresh minimum window at indexing.

The [native guest power-cut suite](../tests/power_cut.py) passed 10 ext4 and 11 Btrfs scenarios with history enabled. One scenario per filesystem specifically checks a peer delete, power loss and offline undelete. The remaining cases exercise existing synchronization and recovery behavior. These are simulated cuts on virtual block devices. They do not establish physical power-loss behavior on APFS or long-term media integrity.

The implementation uses a 4,096-descriptor admission limit per root, time-based thinning, a 30-day ordinary horizon and a 24-hour horizon under free-space pressure. These settings still need sustained pressure and clock-fault testing. Global volume reservations, bounded background integrity scrubbing, full coverage-gap tracking across policy or binary changes, and migration of mismatched lineages remain open. A peer directory removal that spans several observations may require explicit revision selection. Standalone edits made and lost between captures cannot be recovered. A local archive shares the volume's failure domain.
