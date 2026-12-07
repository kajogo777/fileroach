# Bento

Bento synchronizes a live workspace between two peers. The peers use their own filesystems and run the same Rust binary. The client starts the remote agent over SSH or Docker, and the agent serves only the workspace directory it was launched with.

## Start syncing

Build with Rust 1.93 or later and install the appropriate build of `bento` on each peer. Create the workspace directory on the peer. SSH uses your existing credentials and known hosts, and Docker uses your selected Docker context.

```sh
cargo build --locked --release
bento sync . ssh://devbox/home/dev/project
bento sync . docker:my-container
bento sync . docker:my-container/opt/project --once
```

Docker defaults to `/workspace`. The foreground client checks both peers every 500 milliseconds and retries after a connection drops. Press Ctrl+C to stop. Use `--once` for a single reconciliation pass or `bento diff . PEER` to preview file changes and conflicts. Both commands exit with code 2 when paths conflict.

An optional `bento.toml` in the local workspace can select the peer, direction, and additional ignore globs.

```toml
peer = "ssh://devbox/home/dev/project"
direction = "both"
ignore = ["node_modules/", "dist/", "*.log"]
```

`bento sync` uses that configuration. `send` and `receive` are relative to the machine running the client. Edits on the destination side of a one-way sync can cause a conflict. `bento config` shows the parsed workspace settings.

## Reconciliation

- Bento merges separate files on first connection. If both peers have different contents at the same path, it reports a conflict and keeps both files. To resolve a conflict, choose the desired contents and put them at the path on both peers.
- After the peers agree on a file, a unilateral edit or deletion propagates in an allowed direction. Concurrent changes and files with uncertain transfer outcomes require the peers to agree before synchronization of that path resumes.
- Each workspace stores a replica identity in `.bento/`. A fresh identity starts a new reconciliation. An empty replacement guest receives the files from a populated peer.
- Bento streams regular files and verifies their content before installation. It preserves executability. Empty directories, symlink targets, special files, ownership, timestamps, and complete permission modes are outside this first implementation.
- The built-in exclusions are `.bento`, `.git`, `bento.toml`, `.env`, `.env.*`, `.ssh`, `.aws`, and `.gnupg` at any depth. Review the selected root and add ignore patterns for other sensitive files. Patterns with slashes match relative paths, and basename globs apply at any depth.
- If Bento reports a file saved under `.bento/recovery-*`, copy that file to a safe location and resolve the reported destination before removing the recovery file and resuming sync.

The initial release supports one root on macOS and Linux. It scans metadata on each poll, caches hashes for files with unchanged metadata during the connection, and streams entire changed files. The `bento agent --stdio --root DIR` entry point and the Rust library can run over another authenticated stream. The protocol uses four-byte big-endian lengths for JSON requests and replies. A successful file header is followed by exactly the declared byte count of raw content.

## OrbStack tests

Build the macOS client and a Linux binary, then run both against an OrbStack Ubuntu VM and a disposable Docker container. The test writes into the guests' own filesystems. It stages a temporary agent in the VM using an unused `~/.local/bin/bento` path.

```sh
cargo build --locked --release
docker --context orbstack run --rm \
  --mount "type=bind,src=$PWD,dst=/src,readonly" \
  --mount "type=bind,src=$PWD/target,dst=/out" \
  -e CARGO_TARGET_DIR=/out/orbstack -w /src rust:1.93-bookworm \
  cargo build --locked --release
tests/orbstack.sh target/release/bento target/orbstack/release/bento ubuntu@orb
```
