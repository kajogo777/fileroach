# Architecture

Bento pairs native filesystem roots through a library-driven reconciler. The CLI owns configuration, peer launch, foreground session control, and rendering. The transport supplies an authenticated ordered stream. The engine never launches commands or interprets synchronized file contents.

| Decision | Rationale |
| --- | --- |
| Three-way reconciliation | Compare each replica with the last common state and keep independent edits visible. |
| Native notifications and bounded dirty sets | Revisit changed paths during normal operation and verify the tree after overflow, restart, or a scheduled interval. |
| Transactional redb recovery journal | Persist operation IDs and expected states before transferring data. Commit changed baseline entries without rewriting the index. |
| Staging and atomic exchange | Verify replacement bytes before publishing and preserve displaced content when a competing write is detected. |
| Bounded batches in each direction | Amortize stream round trips and consolidate directory durability barriers for groups of verified replacements. |
| Replica markers and durable generations | Distinguish a replacement or rolled-back replica from a peer that deliberately deleted files. |
| Ordered byte stream foundation | Reuse the same engine for process transports and authenticated WebSocket sessions. |
| Working-file differential basis | Use verified append prefixes or bounded FastCDC signatures without retaining a permanent second content store. |
| Bounded event delivery | Keep replication independent of an application reading events. A slow reader can miss events and must establish a new barrier. |

The initiating peer owns the common baseline. Both endpoints persist their replica generation after applying an observed revision. SSH, Docker, and the generic process transport run the same agent command. A network agent accepts a session token over a trusted TLS-terminating proxy or a loopback listener.

The journal can discard settled operations. Future history can reuse content identities and applied events when an explicit capture mechanism owns the bytes.
