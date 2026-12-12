# Watch verified file changes

Use an existing paired root and run `fileroach sync` on its listening peer. You can read change events on either peer. [Peer setup](../../docs/peer-sync.md#native-branch-setup)

## Start the event stream

In Terminal 1, select the dialer's config and start sync. Wait for the `root_ready` event.

```bash
config='/absolute/path/to/fileroach.toml'
fileroach sync --config "$config" --json
```

## Write a file and flush it

In Terminal 2, use the same config and the matching local root.

```bash
config='/absolute/path/to/fileroach.toml'
root_dir='/absolute/path/to/the/shared/directory'
fileroach status --config "$config"
```

```bash
printf 'Hello from Fileroach\n' > "$root_dir/hello.txt"
fileroach flush --config "$config"
```

Terminal 1 shows a `change` event with the path and verified file hash. The `flush` command returns after the shared checkpoint is durable. Check `hello.txt` inside the listening peer's root when it succeeds.

## Wake a reviewer once

An orchestrator can queue a review when the following watch returns its single delivery.

```bash
fileroach watch --config "$config" --root project --path runs/7/report.md --once --json
```

Store the batch and its token together in the review queue. Use the token as the queue's deduplication key. Once the queue transaction commits, acknowledge it with `fileroach ack --config "$config" TOKEN`. If the orchestrator restarts between those steps, the same token and versions are available again. A Claude Code Monitor can consume the concise text line directly. A Codex, pi or OpenCode adapter can use the JSON line to schedule a turn. The orchestrator chooses the session, worker lifetime, and review policy.
