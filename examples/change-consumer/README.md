# Watch verified file changes

Use an existing paired root and run `fileroach sync` on its listening peer. This example reads change events on the peer that opens the connection. [Peer setup](../../docs/peer-sync.md#native-branch-setup)

## Start the event stream

In Terminal 1, select the dialer's config and start sync. Wait for the `root_ready` event.

```bash
config='/absolute/path/to/fileroach.toml'
fileroach sync --config "$config" --json --capture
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

Terminal 1 shows a `change` event with the verified small-file contents in hexadecimal. The `flush` command returns after the shared checkpoint is durable. Check `hello.txt` inside the listening peer's root when it succeeds.
