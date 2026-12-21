# Durable sync and durable workspaces

**Durable sync** lets an existing workspace receive edits after the sender disappears. The sender uploads encrypted changes to the receiver’s [inbox](cli.md#offline-delivery) while the receiver is offline.

**Offline window** — [Durable sync](rfc-durable-sync.md) allows repeated uploads until the grant expires, within 24 hours. Restarting the sender preserves the deadline. Reconnect to renew.

**Durable workspaces** would let a new machine restore the full synced file tree from storage, even if both original machines are gone.

| Question | Direct sync (original behavior) | Durable sync | Durable workspaces |
| --- | --- | --- | --- |
| Availability | Default | Opt-in since v0.8.0 | Future option |
| What survives outside the sender? | Files already synced to the receiver | Synced files on the receiver plus uploaded edits in its inbox | A complete, restorable workspace checkpoint in storage |
| What if the sender is lost while the receiver is offline? | The last version synced directly | Edits through the last successful upload | The last complete checkpoint |
| Both machines are gone. Can I restore on a new one? | No | No | Yes, with access to storage and recovery keys |
| What must I keep for recovery? | A surviving copy of the files | The original receiving workspace, identity, journal, inbox cursor and required uploads | The stored checkpoint and recovery keys, independent of either machine |

With durable sync, a successful offline `fileroach flush` confirms storage accepted the changes. Run `fileroach drain` on the receiver to apply available changes before using the files. Edits made after the last successful upload can still be lost.
