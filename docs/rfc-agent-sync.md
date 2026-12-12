# RFC · Sync guarantees for remote agent work

**Status** · Draft

An orchestrator needs to know which worker edits reached the surviving copy before it hands off a task or destroys its sandbox. Fileroach v0.5.2 already exposes sync phases, checkpoints, and durable change batches. This proposal extends those interfaces so an orchestrator can see what remains at risk, identify worker edits, and verify sharing rules. [Orchestrator wishlist](https://github.com/kajogo777/fileroach/issues/19)

## Proposal

1. **Expose outstanding work.** Extend per-root `status` and `watch --status` with the last confirmed checkpoint, known unconfirmed work, and the first blocker. Include pending bytes when measurable and represent an unknown backlog explicitly. Push meaningful state changes without emitting an event for every byte. The orchestrator can stop writers and use `flush` to confirm the final checkpoint before teardown.
2. **Attribute durable changes.** Add origin to each net path change delivered by `watch`. Express origin relative to the reader as local, peer, both, or unknown. Report `both` only when there is evidence of changes on both sides. Keep the origin and file version together across replay. Reuse the existing cursor and `ack` behavior.
3. **Make sharing rules inspectable.** Use `config --root NAME --path PATH` to explain sharing in either direction. Show file and directory rules when they differ. Show the applicable configured or reserved rule, any bootstrap exception, and whether the peer’s policy is current or last observed. Explicit exclusions on either peer still take precedence over bootstrap exceptions.
4. **Expose task lifecycle state.** Reuse root status and `flush` for readiness and final confirmation. Use `state list` to discover replica IDs and `state cleanup --dry-run --replica ID` to see whether removing that journal would discard unconfirmed work or pending watch deliveries.

The orchestrator owns worker startup, shutdown, provider deadlines, sandbox deletion, Git branch selection, and signing. Fileroach exposes sync and artifact state so the orchestrator can make those decisions. [Agent worktree guide](agent-worktrees.md)

## Acceptance

- With a transfer paused, status distinguishes staged data from confirmed work. Disconnecting or losing the peer shows which work remains unconfirmed, and reconnecting confirms it once both peers checkpoint.
- After a restart, an unacknowledged change batch returns the same token, file version, and origin. A later batch preserves the distinction between edits made by each peer.
- A tracked template can sync while an explicit exclusion keeps a credential path local. Policy inspection explains both outcomes, including when peer policy is unavailable.
- Teardown can identify the exact replica journal and determine whether deleting it would drop work or undelivered changes.

Implement outstanding work and change attribution first. Before choosing a progress format, determine what the peer can measure cheaply enough to report during a large seed.
