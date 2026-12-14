# Fileroach

> [!WARNING]
> Fileroach is still in early development and changing rapidly, so keep separate backups of important files.

<p align="center">
  <img src="docs/site/assets/fileroach-mascot.webp" width="144" alt="Fileroach mascot carrying a file folder">
</p>

Fileroach is a Rust file synchronization engine and CLI for macOS and Linux. Embed it in an application or run the CLI on both peers. Each pair keeps ordinary files synchronized over an authenticated, encrypted connection.

[Website](https://fileroach.vercel.app) · [Benchmarks](docs/performance-progress.md)

## Install

Install the latest stable release on macOS or Linux.

```sh
curl -fsSL https://fileroach.vercel.app/install.sh | sh
```

The installer shows the version and destination and asks for approval. It uses OpenSSL to verify the signed checksum manifest, then checks the archive and executable version before installing in `~/.local/bin`. Set `FILEROACH_INSTALL_DIR` to install elsewhere. For unattended installs, pipe the script into `sh -s -- --yes`. Installing Fileroach, updating it, and bootstrapping peers all fetch signed releases from GitHub without signing in. The Linux installer uses `setsid` to stop downloads and extraction if they time out.

Run `fileroach update` on each machine to update a standalone installation. [GitHub releases](https://github.com/kajogo777/fileroach/releases)

Linux release executables use static musl on ARM64 and x86-64.

To build from a checkout, use Rust 1.93 or later.

```sh
cargo install --locked --path crates/fileroach-cli
```

## Embed in Rust

Point your application at the SDK crate in a local checkout. The SDK depends on `fileroach-core` and builds independently of the CLI.

```toml
[dependencies]
fileroach = { path = "../fileroach/crates/fileroach" }
```

The [runnable example](crates/fileroach/examples/embedded.rs) uses the same identity as the CLI. Run it without arguments to display the local public key. Authorize that key on a listening peer with a root named `project` using the [manual setup](#start-syncing) below. Verify the listener's public key independently. Start with a disposable directory because synchronization can propagate deletions.

```sh
cargo run --locked -p fileroach --example embedded
cargo run --locked -p fileroach --example embedded -- \
  fileroach://buildbox:40441 "$APPROVED_PEER_KEY" ./project
```

The application supplies the local directory, root name and approved peer. No local config file or background daemon is required.

```rust
use fileroach::{Client, Direction, Identity, decode_public_key};

let mut client = Client::builder(
    Identity::load()?,
    "fileroach://buildbox:40441",
    decode_public_key(&std::env::var("APPROVED_PEER_KEY")?)?,
    "project",
    "./project",
)
.direction(Direction::Both)
.ignore(".git")
.ignore(".env")
.ignore(".env.*")
.build()?;

let report = client.sync_once()?;
println!("{} conflicts, skipped {:?}", report.conflicts, report.skipped);
```

For async code, convert the same configured client before starting sync.

```rust
let mut client = client.into_async();
let report = client.sync_once().await?;
client.sync_live().await?;
```

The async adapter works with any executor and uses one sync worker per active call. Callbacks run on the sync worker. Enabling history adds a capture worker during live sync. Dropping a pending sync future requests cancellation and retires the client. To wait for shutdown, call `stop_handle().stop()` from another task and await the running call. Setup and identity loading remain synchronous.

- `sync_once()` reconciles both sides. Inspect conflicts and skipped entries even when the exchange succeeds. Both peers' exclusions apply. Set application-specific ignores explicitly.
- `sync_live()` keeps running through local reconfiguration. Obtain a handle before moving the client to a worker. Both `handle().stop()` and `stop_handle().stop()` interrupt I/O permanently. Rebuild the client after cancellation and reconcile to recover unfinished work. The application handles ordinary disconnects.
- For application-owned state, restore the same key with `Identity::from_secret` and set `journal_directory` to a stable private directory outside every root. Protect the secret in platform storage. Each client owns one non-overlapping directory.
- The high-level client dials `fileroach://` or `https://` listeners. The CLI also supports SSH, inbound connections, automatic reconnects and interactive conflict resolution.

### Change a running client

```rust
let handle = client.handle();
let worker = std::thread::spawn(move || client.sync_live());

// Later, from the application thread
handle.reconfigure()
    .history(true)
    .direction(Direction::Send)
    .ignore("target")
    .apply()?;
```

For an async client use `handle.reconfigure().history(true).apply().await?`. Validation runs off the executor. Once submitted, dropping the apply future does not cancel the change.

Each call edits the latest local settings. `ignore` appends a rule and `ignore_rules([".git", ".env"])` replaces the list. You can also change the endpoint, approved peer key, identity, local directory, root names, journal directory and event callback. Changing directories leaves files and journals in their original locations. Treat a new pairing or journal as a fresh reconciliation.

`apply` validates the whole edit before committing it locally. Invalid edits keep the current session and unchanged settings skip reconnection. Changes interrupt the old connection and renegotiate the pair. Use `on_event` to observe `Event::Ready` after reconciliation. A failed connection returns an error from `sync_live` and leaves the new settings in effect. Keep both peers' trust settings consistent when rotating keys.

Run `cargo doc --no-deps -p fileroach --open` for the Rust API.

## Start syncing

Run matching Fileroach versions on both peers. When upgrading from v0.1.0, move the old `fileroach.toml` files outside the shared directories, update both binaries, and pair the workspaces again.

Public keys use the same 44-character padded Base64 encoding as WireGuard. To update a manual config with hex keys, run the updated `fileroach identity` on each machine, verify the public keys over a trusted channel, and replace the corresponding `public_key` entries.

With a verified SSH login, run this from the local project directory. The remote directory must already exist.

```sh
fileroach bootstrap ssh user@buildbox:/work/project
```

Bootstrapping installs the matching peer binary, exchanges public keys, and configures SSH forwarding to `127.0.0.1:40441` on the peer. Use `--port` to choose another peer port. Run the two commands bootstrap prints. Start the peer in a separate terminal, then start local sync. Press Ctrl+C locally to flush and stop. Linux peers need `systemd-creds` 256 or later for a persistent identity.

For a direct network route, run `fileroach identity` on each machine and verify the two public keys over a trusted channel. Put each machine's `fileroach.toml` in the directory it will share. Start with the build box, where the laptop can reach the listener.

```toml
listen = "100.64.0.10:40441"

[peers.laptop]
public_key = "<laptop public key>"

[roots.project]
local = "."
peer = "laptop"
```

On the laptop, use the build box's public key and hostname. For example, `buildbox` can be a Tailscale MagicDNS name. Use the build box's actual interface address in its `listen` setting.

```toml
[peers.buildbox]
public_key = "<build box public key>"
endpoint = "fileroach://buildbox:40441"

[roots.project]
local = "."
peer = "buildbox"
```

Run `fileroach sync` on both machines. Either side can send updates over the connection. Press Ctrl+C to stop. `fileroach sync --once` on a peer with an endpoint reconciles once against the running peer.

For disposable compute, follow the [Vercel Sandbox walkthrough](examples/vercel/README.md).

| Task | Command |
| --- | --- |
| Check connectivity, last change, and last durable checkpoint | `fileroach status` |
| Wait for durable sync | `fileroach flush` |
| Wait for one root | `fileroach flush --root project` |
| List conflicts in the running session | `fileroach conflict list` |
| Show effective settings | `fileroach config` |
| Validate and format TOML | `fileroach config fmt` |

Use `--config FILE` to select one config explicitly. A flush can resume through a peer reconnect. `flush --timeout SECONDS` bounds the caller's wait, including reconnection.

Run `fileroach diff` while disconnected to see local additions, edits, and deletions since the last shared checkpoint. Use `--root NAME` to select one root. Remote changes and conflicts are checked when sync reconnects.

## Reload a running sync

`fileroach sync` checks the TOML file every 200 ms. Save changes atomically when possible. A valid edit updates the listener, peers and roots together. Added roots start automatically. Removed roots disconnect immediately. Roots with changed settings reconnect, while other roots keep syncing. Run `fileroach flush` first if you need pending work confirmed before changing a mapping.

A rejected edit or failed listener bind leaves the previous permissions in force. Check diagnostics and correct the file. Losing access to the file stops sync. With `--json`, a successful reload emits `config_reloaded` with the current listening address and `affected_roots`. `sync --once` still stops if configuration values change during its run.

## One config for several peers and roots

Use `--peer NAME` and `--root NAME` with `bootstrap ssh` or `bootstrap vercel` to add independent peer/root pairs to one config. Pass the same explicit `--config FILE` for each peer. Run each printed peer start command. Start local sync once if it is not already running. With `--json`, bootstrap returns both argument arrays as `remote_start` and `local_start`.

```sh
fileroach bootstrap ssh user@devbox:/work/api --config ./fileroach.toml \
  --peer devbox --root api --local-dir ./api
fileroach bootstrap ssh user@runner:/work/tests --config ./fileroach.toml \
  --peer runner --root tests --local-dir ./tests
```

Define each connection once under `[peers.NAME]`. Each `[roots.NAME]` names the peer and a local directory. Matching root names pair by default. Set `remote` to the other peer's root name if they differ. Relative local paths start at the config directory. Select the config explicitly to authorize directories outside it.

One config supports up to 128 roots. Fileroach resolves local paths before starting sync and rejects duplicate or nested directories, including paths that overlap through symlinks. This applies even when the roots name different peers. Run `fileroach config` to check the mapping without starting sync.

Direction defaults to `both`. Use `send` or `receive` to restrict changes relative to the local directory. Top-level ignores apply to every root. Each root can add exclusions with its own `ignore` list. Each peer's policy applies regardless of which side connected.

Bootstrap starts with `ignore = [".git", ".env", ".env.*"]`. In a Git checkout it writes exact, root-relative exceptions for eligible tracked files, for example `{ pattern = ".env.*", except = [".env.example", "app/.env.sample"] }`. The exception applies only to that rule. Other exclusions from either peer still apply, including Fileroach’s reserved metadata. New matching paths stay excluded until you edit the config. Bootstrap prints the resulting rules and includes them in `ignore_policy` in JSON. Both peers must support rule exceptions to sync a root that uses them.

Use `fileroach config fmt --check` to validate the source TOML and check formatting in CI without writing. The formatter normalizes spacing around assignment signs and preserves comments and multiline values. See [agent worktrees](docs/agent-worktrees.md) for a setup with separate roots per task and a Git consolidation step.

Run `fileroach config --root project --path .env.example --json` to explain the sharing policy for a path. When file sharing and directory traversal differ, the report shows both. The report lists matching exclusions and exceptions, direction permissions, and whether the peer policy is current, last observed, or unavailable. An included path can still have a filesystem conflict.

## Resolve a conflict

Keep sync running. Use `fileroach conflict list` to see paths such as `project:src/app.ts`. Run `fileroach conflict resolve project:src/app.ts` in a terminal to inspect both versions and choose one. Press Enter to cancel. Use `fileroach conflict show project:src/app.ts --side remote` to print one verified version.

```sh
fileroach conflict review project:src/app.ts --output /tmp/app-review
# Inspect /tmp/app-review/local and /tmp/app-review/remote.
fileroach conflict resolve --review /tmp/app-review --keep remote
```

Create the review directory outside the synced roots. Use `--keep local` to choose the local version, or save a merge to a separate file and pass `--from-file FILE`. Selecting a missing version deletes the file on the other side. Previews and merged inputs support regular files up to 128 KiB. You can choose either permitted version of a larger file.

Fileroach applies a decision only while the reviewed versions match. Exit code 3 and a `stale_conflict` JSON reply mean a version changed. Open a fresh review before retrying. Exit code 2 means unresolved conflicts block completion. A recorded decision interrupted by a crash can resume when the source and destination still match.

## Connection routes

| Endpoint | Setup |
| --- | --- |
| `fileroach://HOST:PORT` | Reach the other peer's listener directly or over a private network. |
| `ssh://USER@HOST/PORT` | Forward to the other peer's listener at `127.0.0.1:PORT` using an existing SSH login. |
| `https://HOST` | Forward WebSockets from an HTTPS proxy to the other peer's listener. |

Each route uses the approved public keys to authenticate the same encrypted Fileroach session. macOS stores the private identity in Keychain. A slow Keychain operation prints an approval hint on stderr, as a `keychain_wait` JSON event for commands using `--json`. Persistent Linux identities require `systemd-creds` 256 or later. [Peer setup and recovery](docs/peer-sync.md)

To migrate an `ssh://HOST//PATH` config, add `listen = "127.0.0.1:40441"` to the peer config, start the peer, and change the local endpoint to `ssh://HOST/40441`.

## Stop sync

An unsupported entry such as an absolute symlink can be skipped when it has no shared version or supported copy on either side. `status` and `flush` report the skip. In JSON, a successful flush includes `skipped` for affected roots. A path with a shared version or a supported copy still conflicts. Use the root's ignore rules to keep generated directories such as `.venv` entirely local.

Press Ctrl+C to give connected roots up to five seconds to flush. Fileroach reports which roots reached a durable checkpoint and exits with an error if any root could not be confirmed. A second Ctrl+C exits immediately. In a script, stop writers and run `fileroach flush --timeout 30` before stopping the peer or destroying a sandbox.

## Recover a file or undo an edit

History is opt-in while [release checks](docs/rfc-history.md#10-single-release-acceptance) are open. To enable it for all local roots, put `history = true` at the top of `fileroach.toml` before the first table header. A setting under `[roots.NAME]` overrides the top-level value. For example, set `history = false` under `[roots.scratch]` to exclude that root.

Enable history on each machine where you want recovery. Capture and retention are automatic, including while the peer is disconnected. Run `fileroach history` to check coverage. Add `--root NAME` when the config has several roots.

```sh
fileroach restore --deleted -- src/parser.rs
fileroach log -- src/parser.rs
fileroach undo -- src/parser.rs
fileroach restore --at "10 minutes ago" --to ../inspection -- src
```

These commands also work with sync stopped. A missing file can be restored immediately. Undo, overwrites and removals produce a plan. Review it, then run `fileroach restore --apply PLAN_ID` with the printed ID. Repeat the same command to resume. Restored files participate in normal sync. Use `--to` with a fresh directory outside your roots to inspect a copy privately.

Fileroach protects prior contents before applying a destructive peer change. For changes made by other programs it can recover the last captured version. A file created and deleted between observations can be missed. Keep a separate backup against disk or workspace loss.

Deleted data can remain in the private `.fileroach/history/` directory after you stop capture. `state prune` leaves it alone. While history is enabled, run `fileroach history --purge -- PATH` to review removal, then repeat with `--apply TOKEN` before `--`. This also expires older tree revisions and saved plans across the root. Finish pending recovery with a history-aware build before disabling history or downgrading.

## Inspect and manage local sync state

Run `fileroach state list --config FILE` to see each root's replica ID, journal size, and workspace storage for receipts, staging and metadata. The report includes account-wide journal and binary cache totals. Downloads use the [platform cache](docs/architecture.md#cache-and-identity) unless you isolate the installation with `FILEROACH_STATE_DIR`. Busy or unreadable journals have no row counts. Run outside a workspace to list account state alone. Pass `--json` for automation.

To reclaim disk space, run these commands from any directory. They cover the current account's state directory across all configs.

```sh
fileroach state prune          # Preview the space you can reclaim
fileroach state prune --apply  # Recheck and remove eligible files
```

Pruning removes older cached peer binaries and idle journals whose workspace marker is verifiably gone. It keeps busy journals, pending operations, unsent checkpoints, queued or unacknowledged watch deliveries and anything it cannot verify. Renaming a workspace preserves its journal. Older journals without marker tracking and workspaces on another filesystem can’t be verified. Pruning leaves workspace files, recovery payloads, credentials and remote installations alone. Sizes are estimates based on allocated disk blocks.

**Breaking storage change.** This build requires format 2 sync journals and binary install descriptors. Older journals and interrupted JSON recovery records are incompatible. Finish pending work and acknowledge outstanding watch batches with the previous build, verify both trees agree and stop both peers. Use `state list` to identify the affected journal files on each machine and move those files aside before reconnecting. A fresh sync can restore previously deleted files or report conflicts. Preserve any displaced content reported under `.fileroach/`. See the [journal layout](docs/architecture.md#journal-layout) and [state audit](docs/state-audit.md).

## Scripting

Use `--json` for structured output. `status --json` reports each root's connection, pending work, and conflict count. Text and JSON status show the current phase and the entries processed and bytes staged locally in the connection. A failed flush identifies the first blocking path and directs you to the full conflict list. During a running session JSON also reports `last_change` and `last_checkpoint_unix_ms` once observed. Both timestamps use the local clock in Unix milliseconds. Per-root `durability` is `confirmed` for an idle, synchronized root, `unconfirmed` for observed outstanding work, and `unknown` when the current backlog cannot be established. The last recorded checkpoint and journal counts can be inspected while inactive. `pending_bytes` is unknown when the total backlog cannot be measured. `active_stage_remaining_bytes` reports bytes left in the current incoming file when known. Activity is retained across reconnects within the same sync process. Start `sync --json` on either peer for live events. `conflict list --json` includes a `next` cursor when more results are available. Pass that cursor as `--after ROOT:PATH`.

### Watch confirmed changes

Run `fileroach watch --root project --path report.md` to receive a confirmed report, even if it arrived before the watch started. Each text line identifies its token, first path, and origin. Use `--json` for the complete batch, including file hashes and deletions. Each change has an `origin` relative to the reader. It can be `local`, `peer`, `both` for an accumulated change with evidence of contributions from both sides, or `unknown` when the checkpoint lacks enough evidence. After handling a batch, run `fileroach ack TOKEN` with the same config. Acknowledgement is idempotent.

The default cursor belongs to this replica, root and exact path filter. Supply `--consumer NAME` for an independent reader. A root-wide watch starts at the current checkpoint. Use `--from-now` for that behavior with a new path-specific cursor. `--ready` prints a registration receipt and `--once` exits after a delivery. Restart the same watch after a monitor deadline or process loss.

Fileroach accumulates the net change per path in the checkpoint journal. An offered batch stays fixed until acknowledged, while later edits accumulate separately. Local sync can serve existing deliveries while the network peer is offline. Keep local sync running to use the control commands. Use `watch --root project --status` to receive the current status and subsequent connection, phase, and blocker changes without acknowledgements. If local sync exits, the watch reports inactive and reconnects when sync restarts. Stop a reader and use its same watch options with `--forget` to release its cursor and pending deliveries. A replica accepts up to 64 cursors. Offline delivery requires the same local and remote root names, identities, and local ignore policy as the last authorized connection. A changed journal binding invalidates old cursors and requires explicit re-registration.

## Synchronization behavior

- Separate files merge on first connection. Different versions at the same path conflict. With a known shared state, unilateral changes and deletions propagate in an allowed direction.
- Replica identity and durable generations prevent an empty replacement or an older peer snapshot from implying deletion of surviving files.
- Fileroach streams regular files, preserves executability, and supports empty directories and safe relative symbolic links. Privileged bits, ownership, ACLs, extended attributes, and special files are outside the supported representation. Unilateral file and directory replacements reconcile when the destination still matches the shared state. Fileroach refuses to remove directories with unexpected contents.
- Fileroach keeps the recovery database in the user application state directory. The workspace's excluded `.fileroach/` directory contains its replica marker and temporary data staged on the destination filesystem.
- After an interrupted install or a lost acknowledgment, Fileroach uses staging records and receipts to recover outcomes it can prove. If independent edits make the outcome uncertain, Fileroach preserves them and reports a conflict. Preserve any reported displaced entry under `.fileroach/recovery-*` or `.fileroach/batch-*` while inspecting both versions.

See the [architecture](docs/architecture.md), [wire format](docs/protocol.md), [trust model](docs/security.md), and [product specification](docs/SPEC.md). The [acceptance matrix](docs/acceptance.md) and [benchmark results](docs/benchmarks.md) record test coverage and open release gates.

## Test the peer protocol

The native CLI suite covers two-way sync, policy, crash recovery, and conflict review across dial reversal. Run it on macOS or a Linux host with a user credential store.

```sh
cargo test --locked
cargo build --locked -p fileroach-cli --features fault-injection
python3 tests/native_peers.py target/debug/fileroach --faults
python3 tests/native_history.py target/debug/fileroach --faults
```

See the [contributor and release guide](CONTRIBUTING.md) for local checks and how versions are published.
