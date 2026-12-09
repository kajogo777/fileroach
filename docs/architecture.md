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

A bounded replacement batch can stage and verify content while the sender writes its pending journal entries. The `InstallPut` frame authorizes publication only after the sender's commit. The receiver persists the recovery descriptor alongside the already named payloads before exchanging any destinations. It verifies the displaced entries, syncs the destination directories, and persists its generation before acknowledging the batch. The sender records acknowledged results before reporting durable changes or a successful flush.

An empty-peer live seed scans ahead by one batch and sends up to two batches at a time. A journal rollover records the acknowledged window and prepares the next window in one transaction. New-file installs use no-clobber links. Multi-file batches containing only new files use a grouped Linux data flush at eligible ext-family filesystem roots. The workspace root must cross a device boundary and the staging directory must be on that same filesystem. File data is synced before linking new paths. Destination directory sync and the durable generation still precede acknowledgment.
| Ordered byte stream foundation | Reuse the same engine for process transports and authenticated WebSocket sessions. |
| Working-file differential basis | Use verified append prefixes or bounded FastCDC signatures without retaining a permanent second content store. |
| Bounded event delivery | Keep replication independent of an application reading events. A slow reader can miss events and must establish a new barrier. |

The initiating peer owns the common baseline. Both endpoints persist their replica generation after applying an observed revision. SSH, Docker, and the generic process transport run the same agent command. A network agent accepts a session token over a trusted TLS-terminating proxy or a loopback listener.

The journal can discard settled operations. Future history can reuse content identities and applied events when an explicit capture mechanism owns the bytes.

## Proposed symmetric peers

The [peer sync contract](peer-sync.md) defines user workflows, edge cases, and release checks for this design.

Both machines run the same peer. Reachability determines who opens the connection, and authenticated peer identities let concurrent connections settle on one session per workspace pair. A peer can listen for one workspace and dial another. Connection direction is independent of file direction and permissions.

Each peer authorizes its own workspace and enforces its own send and receive rules. A transfer requires permission from both sides. A path outside the comparison scope conveys no evidence of a deletion. Re-evaluate newly shared paths against both live workspaces before propagating changes.

Off-machine sync uses a mutually authenticated Fileroach session before exchanging workspace metadata or bytes. Peers generate and protect their own keys and enroll public keys through an authenticated channel or a verified public fingerprint. SSH can provision a peer through an existing login. A native listener can accept direct connections on a private network such as a tailnet. HTTPS proxies carry the encrypted session to the sandbox, including across the backend hop. Direct same-machine IPC can use local permissions.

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
3. Add encrypted native connections, automatic enrollment where an authenticated control channel exists, and a private listener usable over Tailscale. Reject failed identity checks and unsupported secure sessions before sharing metadata.
4. Run the existing sync and power-cut suites plus direction-reversal cases. Measure cold seed, bulk transfer, and live edits on LAN, Tailscale direct and relayed routes, and sandbox HTTPS.
