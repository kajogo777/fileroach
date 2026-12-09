# Fileroach

Fileroach keeps ordinary files synchronized between a local and a remote workspace. A single Rust executable runs on each side. SSH, Docker, and HTTPS are ways to reach the remote.

## Install

Download the archive for your system and architecture, extract it, and put `fileroach` on your PATH. Releases include `SHA256SUMS` for checking the archives. The Linux binaries are statically linked. [GitHub releases](https://github.com/kajogo777/fileroach/releases)

To build from a checkout, use Rust 1.93 or later.

```sh
cargo install --locked --path .
```

## Start syncing

Create the remote workspace directory. SSH and Docker use Fileroach if it is on the remote's PATH. They can upload and verify a compatible executable when it is absent. For a different target OS or architecture, extract the remote platform's release archive and place the executable in the directory named by `FILEROACH_AGENT_DIR` with a name such as `fileroach-linux-aarch64`. SSH uses existing credentials and known hosts. Docker uses your selected context.

```sh
fileroach sync --remote ssh://devbox/home/dev/project
fileroach sync --remote docker:my-container
fileroach sync --remote local:/tmp/other-workspace
fileroach sync --remote docker:my-container/opt/project --once
```

Docker defaults to `/workspace`. Fileroach runs in the foreground, observes changes on both peers, and retries after an established connection drops. Press Ctrl+C to stop. Restart the same command to reconnect to an existing workspace or to populate an empty replacement at that endpoint. For a custom process transport, pass the executable and arguments separately. The same transport arguments work with `diff` before you start syncing.

```sh
fileroach sync --exec -- ssh -T devbox fileroach agent --stdio --workspace /workspace
```

| Task | Command |
| --- | --- |
| Preview what would change before syncing | `fileroach diff --remote ENDPOINT` |
| Check whether a session is connected, reconnecting, or inactive | `fileroach status` |
| See known conflicts during a live session | `fileroach diff` or `fileroach conflict list` |
| Wait for observed changes to reach both peers durably | `fileroach flush` |
| Check which paths and settings Fileroach will use | `fileroach config` |

`fileroach flush` includes any active transfer. Use `fileroach flush --timeout SECONDS` to limit how long the command waits. The live session can still finish the flush after a timeout. Commands use exit code 2 when unresolved conflicts block completion. Use `fileroach conflict list` to review them while the session is running.

## Resolve a conflict

Keep `fileroach sync` running for the workspace. When it reports a conflict, use `fileroach conflict list` to see the affected paths. In a terminal, `fileroach conflict resolve code:src/app.ts` shows both versions and prompts you to choose one. Press Enter to cancel.

Agents and scripts can save a review directory with the available `local` and `remote` previews and a `review.json` record. Edit a separate file in that directory to create a merge, then pass the directory back to resolve. Fileroach carries the reviewed versions through both commands.

```sh
fileroach conflict review code:src/app.ts --output /tmp/app-review
# Review /tmp/app-review/local and /tmp/app-review/remote. Save your merge as merged.ts.
fileroach conflict resolve --review /tmp/app-review --from-file /tmp/app-review/merged.ts
```

Choose a new review directory outside the synced workspace. Use `conflict show PATH --side local` or `--side remote` to print a single verified preview. To choose an existing version from the review, use `--keep local` or `--keep remote` in place of `--from-file`. Selecting a missing version deletes the file on the other side. A merge requires a bidirectional root and retains the local file's executable bit, or the remote file's when the local file is missing. Previews and merged inputs support regular files up to 128 KiB. Choose a side directly for larger files.

`conflict review --json` returns the review directory and preview paths. `conflict resolve --json` returns a `resolved` reply after durable application. Exit code 3 and a `stale_conflict` reply mean the versions changed. Open a new interactive review or save a fresh review directory before retrying. `conflict list --json` includes a `next` cursor when more entries exist. Join its root and path with a colon and pass it to `--after` to continue. A leading colon selects the unnamed root when a filename itself contains a colon.

Existing scripts can use the top-level `conflicts`, `show`, and `resolve` commands and the `--expect`, `--if-conflict-revision`, and `--merged` aliases. `conflict list --json` and `conflict show --json` expose the reviewed token for clients that pass it directly with `--match`.

If application is interrupted, Fileroach retries a recorded decision when the selected source and destination versions still match. A newer incompatible edit remains a conflict.

## Configuration

An optional `fileroach.toml` can select the remote endpoint and add ignore globs. Run `fileroach sync` once the remote is configured. Commands use the nearest workspace configuration above or in your current directory. With no configuration they use the current directory. Use `--workspace DIR` to select a directory explicitly, including `--workspace .` for the current directory.

The top-level `remote` selects the endpoint. Within a named root, `local` and `remote` select paths on their respective sides. A `local:` transport still calls its other workspace the remote. Without named roots, Fileroach syncs the workspace directory.

```toml
remote = "ssh://devbox/home/dev/workspace"
ignore = ["node_modules/", ".venv/", "*.log"]

[roots.code]
local = "./project"
remote = "project"

[roots.output]
local = "./output"
remote = "output"
direction = "receive"
```

`fileroach config` prints effective roots, direction, and ignore rules with credentials redacted. Configured local roots must resolve within the selected workspace. `send` and `receive` are relative to the machine running the client. Independent writes on the receiving side can produce a conflict. Use a selector such as `code:src/app.ts` to review a named-root conflict.

Built-in exclusions are `.bento`, `.git`, `fileroach.toml`, `bento.toml`, `.env`, `.env.*`, `.ssh`, `.aws`, and `.gnupg` at any depth. Patterns containing slashes match root-relative paths. Basename globs apply at any depth. Review sensitive files before authorizing a peer.

The CLI also accepts positional workspace and endpoint arguments and the older `agent --root` flag. The older top-level `peer` config key and `peer` conflict choice still work. Structured output includes `remote` and retains the previous `peer` fields for scripts. New review directories name the other side's file `remote`.

### Upgrading from Bento

Use `fileroach` on both endpoints. Existing workspaces keep their replica markers and recovery journals in the original state locations. `fileroach.toml` takes precedence over `bento.toml` when both exist. `FILEROACH_STATE_DIR`, `FILEROACH_PEER_TOKEN`, and `FILEROACH_AGENT_DIR` take precedence over their `BENTO_` equivalents. When using the legacy agent directory variable, keep the original agent filenames in that directory.

## Network remote

Set `FILEROACH_PEER_TOKEN` to the same 32 random bytes encoded as hexadecimal on both sides. Pass the network endpoint explicitly with `fileroach sync --remote`. The listening agent accepts a WebSocket through an HTTPS-terminating proxy. Restrict access to the agent's backend socket to the proxy.

```sh
fileroach agent --workspace /workspace --listen 0.0.0.0:8080 --tls-proxy
fileroach sync --remote https://sandbox.example.com
```

The Vercel acceptance example creates disposable sandboxes and tests authenticated HTTPS against real workspace files. It needs an authorized Vercel CLI session, a team and project, and a static Linux x86-64 Fileroach executable.

```sh
python3 examples/vercel/acceptance.py target/release/fileroach /path/to/linux-fileroach TEAM PROJECT
```

## Scripting

Add `--json` when a script needs structured output. `status --json` returns `active`, `connected`, `pending`, and `conflicts`. `flush --json` returns `flushed` after durable acknowledgment. `config --json` returns redacted effective settings. `diff --json` emits JSON Lines marked `preview: true` before a session and returns a `live_conflicts` scope during a live session.

`sync --json` streams change, ready, disconnected, barrier, and gap events as JSON Lines. A disconnected event reports that Fileroach is retrying. A ready event marks initial reconciliation or successful reconnection. After a gap, inspect current state and use `flush` for a fresh boundary. `--capture` adds verified small-file content for consumers that need it. [Change consumer example](examples/change-consumer/watch.py)

`agent --listen ADDRESS --json` reports the bound address in a `listening` record. For `agent --stdio`, stdout carries the sync protocol.

## Synchronization behavior

- Separate files merge on first connection. Different versions at the same path conflict. With a known shared state, unilateral changes and deletions propagate in an allowed direction.
- Replica identity and durable generations prevent an empty replacement or an older peer snapshot from implying deletion of surviving files.
- Fileroach streams regular files, preserves executability, and supports empty directories and safe relative symbolic links. Privileged bits, ownership, ACLs, extended attributes, and special files are outside the supported representation. Unilateral file and directory replacements reconcile when the destination still matches the shared state. Fileroach refuses to remove directories with unexpected contents.
- Fileroach keeps the recovery database in the user application state directory. The workspace's excluded `.bento/` directory contains its replica marker and temporary data staged on the destination filesystem.
- A lost acknowledgment can leave a path uncertain. If the versions have diverged, Fileroach reports a conflict. A process crash during installation is recovered from the staging record. If Fileroach reports a displaced entry under `.bento/recovery-*` or `.bento/batch-*`, preserve that file and inspect both versions before resolving the conflict.

See the [architecture](docs/architecture.md), [wire format](docs/protocol.md), [trust model](docs/security.md), and [product specification](docs/SPEC.md). The [acceptance matrix](docs/acceptance.md) and [benchmark results](docs/benchmarks.md) record test coverage and open release gates.

## OrbStack tests

Build the macOS client and a Linux binary, then use an OrbStack Ubuntu VM and a disposable Docker container as sync targets. The test writes to the guests' own filesystems. The VM fixture uses an unused `~/.local/bin/fileroach` path.

```sh
cargo test --locked
cargo build --locked --release
docker --context orbstack run --rm \
  --mount "type=bind,src=$PWD,dst=/src,readonly" \
  --mount "type=bind,src=$PWD/target,dst=/out" \
  -e CARGO_TARGET_DIR=/out/orbstack -w /src rust:1.93-bookworm \
  cargo build --locked --release
tests/orbstack.sh target/release/fileroach target/orbstack/release/fileroach ubuntu@orb
python3 tests/fault_transfer.py target/release/fileroach
python3 tests/protocol_validation.py target/release/fileroach
python3 tests/change_consumer.py target/release/fileroach
```

For targeted crash recovery checks, compile the separate fault injection build and run it with the test harness.

```sh
cargo build --locked --features fault-injection
python3 tests/fault_boundaries.py target/debug/fileroach
```

## CLI workflow tests

The CLI tests use disposable replicas. The optional agent tests use signed-in Codex CLI agents and verify their results on both peers. They save command traces under `target/workspace-agents` and `target/conflict-agents`.

```sh
cargo build --locked --features fault-injection
python3 tests/workspace_cli.py target/debug/fileroach
python3 tests/conflict_cli.py target/debug/fileroach --fault-injection
python3 tests/workspace_agents.py target/debug/fileroach
python3 tests/conflict_agents.py target/debug/fileroach
```

See the [contributor and release guide](CONTRIBUTING.md) for local checks and how versions are published.
