# Architecture

Fileroach pairs native filesystem roots through a library-driven reconciler. The CLI owns configuration, peer launch, foreground session control, and rendering. The transport supplies an authenticated ordered stream. The engine never launches commands or interprets synchronized file contents.

| Decision | Rationale |
| --- | --- |
| Three-way reconciliation | Compare each replica with the last common state and keep independent edits visible. |
| Native notifications and bounded dirty sets | Revisit changed paths during normal operation and verify the tree after overflow, restart, or a scheduled interval. |
| Transactional redb recovery journal | Persist operation IDs and expected states before transferring data. Commit changed baseline entries without rewriting the index. |
| Staging and atomic exchange | Verify replacement bytes before publishing and preserve displaced content when a competing write is detected. |
| Bounded batches in each direction | Amortize stream round trips and consolidate directory durability barriers for groups of verified replacements. |
| Replica markers and durable generations | Distinguish a replacement or rolled-back replica from a peer that deliberately deleted files. |

On macOS, FSEvents tracks edits within each root. The existing kqueue also watches the open root directory for moves, deletion and revocation. This avoids subscribing every root to changes throughout its parent's other subtrees. If kqueue hints are unavailable or the descriptor limit is low, the observer keeps the parent watch. After an isolated update to an existing regular file, the sync observer also watches its vnode for in-place writes. It keeps up to four recent files per root, using event-only descriptors on the same kqueue. A write requests a rescan of that path. Moving or deleting the file retires the descriptor. FSEvents still covers evictions, bursts and failed registrations. A failed root identity check forces a full scan on the next refresh.

A bounded replacement batch can stage and verify content while the sender writes its pending journal entries. The `InstallPut` frame authorizes publication only after the sender's commit. The receiver persists the recovery descriptor alongside the already named payloads before exchanging any destinations. It verifies the displaced entries, syncs the destination directories, and persists its generation before acknowledging the batch. The sender records acknowledged results before reporting durable changes or a successful flush.

An empty-peer live seed scans ahead by one batch and sends up to two batches at a time. A journal rollover records the acknowledged window and prepares the next window in one transaction. New-file installs use no-clobber links. Multi-file batches containing only new files use a grouped Linux data flush at eligible ext-family filesystem roots. The workspace root must cross a device boundary and the staging directory must be on that same filesystem. File data is synced before linking new paths. Destination directory sync and the durable generation still precede acknowledgment.
| Ordered byte stream foundation | Reuse the same engine for process transports and authenticated WebSocket sessions. |
| Working-file differential basis | Use verified append prefixes or bounded FastCDC signatures without retaining a permanent second content store. |
| Bounded event delivery | Keep replication independent of an application reading events. A slow reader can miss events and must establish a new barrier. |

Both endpoints retain the common checkpoint and persist their own replica generation after applying changes. Native TCP, SSH, and HTTPS carry the same authenticated and encrypted peer session.

The journal can discard settled operations. [Local history](rfc-history.md) has its own content store and indexes. A peer has no history RPCs. The local owner can inspect and restore files without a connection or an active sync process.

## Symmetric peers

The [peer sync contract](peer-sync.md) defines user workflows, edge cases, and release checks for this design.

Both machines run the same peer. Reachability determines who opens the connection, and authenticated peer identities let concurrent connections settle on one session per workspace pair. A peer can listen for one workspace and dial another. Connection direction is independent of file direction and permissions.

The multi-root service negotiates up to 16 outbound connections per peer at once. A root releases its slot at authorization or on error. Established sync sessions do not consume slots. The listener separately limits inbound handshakes to 16.

Each peer authorizes its own workspace and enforces its own send and receive rules. A transfer requires permission from both sides. A path outside the comparison scope conveys no evidence of a deletion. Re-evaluate newly shared paths against both live workspaces before propagating changes.

Off-machine sync uses a mutually authenticated Fileroach session before exchanging workspace metadata or bytes. Peers generate and protect their own keys and verify public keys through an authenticated channel or a verified public fingerprint. SSH can provision a peer through an existing login. A native listener can accept direct connections on a private network such as a tailnet. HTTPS proxies carry the encrypted session to the sandbox, including across the backend hop. Direct same-machine IPC can use local permissions.

Both replicas need durable evidence of their last common state and any operation that might have applied since. Keep the sender's pending operation before authorizing install. On the receiver, make the installed state and its receipt durable before acknowledgment. Keep the receipt until both peers can recover the corresponding checkpoint. On reconnect, either peer can compare the checkpoint, pending operations, receipts, and current files. Replica replacement, rollback, and an unproven outcome must use conservative reconciliation. Independent edits remain intact.

### Why changing the dialer needs a journal change

The role reversal probe seeded from A to B, changed A, and tested a fresh connection. It produced identical results on macOS APFS and OrbStack Ubuntu Btrfs, using two local roots on each host. The lost-acknowledgment case kills B immediately before it sends the acknowledgment and verifies that the replacement is present before deleting it on A. [Reproducer](../benchmarks/experiments/peer-role-reversal.py)

| Change after A first syncs to B | A dials again | B dials A |
| --- | --- | --- |
| A deletes a shared file | Deletion propagates | Deleted file is restored |
| A edits a shared file | Edit propagates | Conflict between the edit and the old copy |
| A deletes a replacement after B installs it and loses the acknowledgment | Conflict preserves the deletion and B's copy | Deleted replacement is restored |

### Rollout order

1. Add durable receiver receipts and a recoverable common checkpoint on both peers behind the current session roles. Verify crash boundaries before allowing a different peer to resume.
2. Make peer authorization independent of dial direction. Test asymmetric rules, scope changes, concurrent dials, and a reversed dial after a lost acknowledgment. One authorized session may write to a workspace pair at a time.
3. Add encrypted native connections, automatic bootstrapping where an authenticated control channel exists, and a private listener usable over Tailscale. Reject failed identity checks and unsupported secure sessions before sharing metadata.
4. Run the existing sync and power-cut suites plus direction-reversal cases. Measure cold seed, bulk transfer, and live edits on LAN, Tailscale direct and relayed routes, and sandbox HTTPS.

## Journal layout

Each replica keeps one redb file outside its working tree. Before authorizing watches or binding the first checkpoint, the journal writes ASCII `2` under `meta/format` and the local replica ID under `meta/replica`. Open and offline preview reject mismatched formats and replica IDs. There is no automatic conversion. The peer binding and progress counters in `meta` use JSON. Checkpoint messages and receipt hashes continue to use the protocol's existing representation.

The `baseline` table maps relative paths to a one-byte change origin followed by a tagged entry. Origin values 0 through 3 represent unknown, local, peer and both. A file row uses 43 value bytes in total. Within the entry, a directory is a single zero byte. A regular file occupies 42 bytes, consisting of tag 1, one executable byte (0 or 1), a big-endian u64 length and the raw SHA-256 digest. Tag 2 precedes the UTF-8 target of a relative symlink. Decoding validates the entry before it enters a manifest.

A `pending` value contains a 16-byte operation ID, one flag byte for direction, streaming, resolution and generation presence, an optional big-endian u64 install generation and two length-prefixed entries. Zero length represents absence. The table key supplies the path and the header supplies the replica ID. Reconstructing the operation preserves the existing wire representation.

The same write transaction updates the baseline and marks each changed path in `checkpoint_outbox` with its one-byte change origin, including for deletions. For an incremental send, one read transaction resolves those paths against the baseline. An absent path represents a deletion. Multiple edits collapse to the final state. A full send walks the baseline directly. Only an acknowledged send clears the outbox and advances the peer checkpoint. A failed send leaves the paths available after restart.

Watch state shares the journal transaction. Each subscription has a filter, cursor and acknowledgment sequence. `watch_known` stores the entry at the last offer, without origin. `watch_next` stores net changes in the baseline format, with only the origin byte for a deletion. A pending `watch_offer` keeps the exact JSON batch until acknowledgment. These records let readers resume independently even if the baseline advances during delivery.

### Workspace recovery

[Single and batch descriptors](../crates/fileroach-core/src/workspace/install.rs) share the `FRI1` binary format. Each `.pending` record holds a big-endian u16 member count, a scope flag, an optional 32-byte receipt scope and up to 256 members. Each member has its original u8 index, a length-prefixed UTF-8 path, the two entries used by the journal and a 32-byte proof when scoped. Field lengths are big-endian u16. A final SHA-256 checksum covers the local replica ID, descriptor key and record body. The reader limits each record to 4 MiB.

The single-file key is `recovery-<id>`. Its payload is `<key>.payload`. Batch keys use `batch-direct-<id>` with `<key>-<index>.payload`. Deriving names keeps them local to the descriptor. Stages, payloads and descriptors stay together under `.fileroach/` so the descriptor publication barrier persists the adjacent payload name. Startup inventories receipts and recovery names in one pass. An unknown recovery format blocks cleanup. Replaying a valid record verifies each member independently before retaining proofs and releasing payloads.

### Local history

With `history = true`, one owner per configured root holds the workspace lock across reconnects. A session shares the lock and archive with this owner. The owner watches the root separately from replication and stores complete observations, per-path versions, before/after events, pending reconciliation guards and small objects in a private redb database under `.fileroach/history/`. File contents are keyed by SHA-256. Files above 64 KiB use private clones where available and verified copies elsewhere. A lineage marker binds the archive to the local replica. Account-wide pruning leaves this state intact.

The multi-root service shares up to eight background history workers. Each root has one scheduled observation at a time. History queries and sync sessions access the same per-root owner directly. A retired root gets a final observation before its owner closes.

New history indexes divide a 16 MiB cache target by the number of history-enabled roots, with a per-index minimum of 256 KiB and a maximum of 2 MiB. Existing owners keep their cache size across reloads. Adding roots never requires reopening an active archive. The recovery journal keeps its separate 2 MiB cache.

Protected destructive installs use `FRI2`. After the magic come a big-endian u64 sequence, u64 Unix milliseconds and a one-byte restore flag, followed by the existing member layout. Before the checksum, previously uncaptured small files can be stored as index, big-endian u32 length and bytes, up to 1 MiB in total. Other uncovered files must be durable in the archive before displacement. After installation and receipt handling, a rename from `.pending` to `.ready` transfers ownership without changing the payload key. Startup resolves interrupted members and inventories both descriptor types before sweeping orphaned payloads.

The owner indexes ready records transactionally before removing them. An installed change awaiting a complete observation survives restart. An indexed change can supply a file's prior contents even without a complete tree revision. Restore plans record expected entries and progress. A restore publishes new local changes through the checked installer. The next shared checkpoint can settle the restore guards. No history operation rewinds replica generations or replays a peer's journal.

### Account-wide pruning

When possible, the journal directory contains a second hard link to the workspace's `.fileroach/replica` marker, named `replica-<id>.marker`. Both names share the same data. The journal records the marker device and inode in `meta/marker` as two big-endian u64 values. This lets a rename preserve the association without a registry of config files or workspace paths. Sync can proceed if the filesystem cannot create the link.

Account-wide pruning requires a matching regular marker with only one remaining link, a supported journal format and empty pending, outbox, watch change and watch offer tables. An unavailable or replaced marker leaves the journal intact. Pruning takes the same exclusive file lock as redb and rechecks the inspected file and marker before removing the journal and marker link. The cache sweep separately targets regular executables from older releases in the verified binary cache.

An explicit `state prune --journal ID` selects one retired pairing and skips cache cleanup. When the journal and filesystem both lack a marker, the operator can confirm retirement by ID with `--apply`. The command holds the config directory lock through deletion, checks current and legacy replica markers in configured roots, and reuses the queue and journal lock checks. Unversioned journals must have a readable binding, baseline and pending table. A failed relink records `meta/marker_lost` and blocks pruning until a successful relink restores marker tracking. Keep legacy clients offline during removal because older writers cannot detect an unlink between opening and locking the journal.

### Cache and identity

Downloaded peer executables live under `verified-peer-binaries/<signing-key digest>/<version>/<platform>/fileroach` in the platform cache. The default base is `~/Library/Caches/fileroach` on macOS or `~/.cache/fileroach` on Linux. An absolute `XDG_CACHE_HOME` selects `$XDG_CACHE_HOME/fileroach`. An explicit `FILEROACH_STATE_DIR` takes priority for both state and cache to isolate sandboxes and test accounts. Inventory and pruning also inspect the former cache in application state. Bootstrap only loads the selected cache. Credential locations and pinned SSH installations are independent of cache cleanup.
