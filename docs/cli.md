# Fileroach CLI guide

## Install

Install the latest stable release on macOS or Linux.

```sh
curl -fsSL https://fileroach.com/install.sh | sh
```

The installer shows the version and destination and asks for approval. It uses OpenSSL to verify the signed checksum manifest, then checks the archive and executable version before installing in `~/.local/bin`. Set `FILEROACH_INSTALL_DIR` to install elsewhere. For unattended installs, pipe the script into `sh -s -- --yes`. Installing Fileroach, updating it, and bootstrapping peers all fetch signed releases from GitHub without signing in. The Linux installer uses `setsid` to stop downloads and extraction if they time out.

Run `fileroach update` on each machine to update a standalone installation. [GitHub releases](https://github.com/kajogo777/fileroach/releases)

Linux release executables use static musl on ARM64 and x86-64.

To build from a checkout, use Rust 1.93 or later.

```sh
cargo install --locked --path crates/fileroach-cli
```

## Start syncing

Run matching Fileroach versions on both peers. When upgrading from v0.1.0, move the old `fileroach.toml` files outside the shared directories, update both binaries, and pair the workspaces again.

Public keys use the same 44-character padded Base64 encoding as WireGuard. To update a manual config with hex keys, run the updated `fileroach identity` on each machine, verify the public keys over a trusted channel, and replace the corresponding `public_key` entries.

With a verified SSH login, run this from the local project directory. The remote directory must already exist.

```sh
fileroach bootstrap ssh://user@buildbox/work/project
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

For disposable compute, follow the [Vercel Sandbox walkthrough](../examples/vercel/README.md).

| Task | Command |
| --- | --- |
| List peer and store setup guides | `fileroach bootstrap --help` |
| Check connectivity, last change, and last durable checkpoint | `fileroach status` |
| Wait for outgoing changes to be durable | `fileroach flush` |
| Apply available incoming changes | `fileroach drain` |
| Wait for one root | `fileroach flush --root project` |
| List conflicts in the running session | `fileroach conflict list` |
| Show effective settings | `fileroach config` |
| Validate and format TOML | `fileroach config fmt` |

Use `--config FILE` to select one config explicitly. A flush can resume through a peer reconnect. `flush --timeout SECONDS` bounds the caller's wait, including reconnection.

If a log keeps growing, Fileroach can checkpoint the bytes present when the scan started. It verifies that prefix before sending it. Later appends sync in subsequent rounds. Stop the writer before flushing if you need the complete final log.

Run `fileroach diff` while disconnected to see local additions, edits, and deletions since the last shared checkpoint. Use `--root NAME` to select one root. Remote changes and conflicts are checked when sync reconnects.

## Set up a peer or store

Run `fileroach bootstrap <URL> [OPTIONS]`. Put the URL first. Its scheme selects the allowed flags. Append `--help` to a scheme or a complete URL to see its options and examples without signing in or changing anything.

| Target | Example |
| --- | --- |
| SSH peer | `fileroach bootstrap ssh://user@buildbox/work/project` |
| Vercel Sandbox peer | `fileroach bootstrap vercel-sandbox://build/work/project --scope my-team --project my-app` |
| Amazon S3 store | `fileroach bootstrap s3://my-fileroach-inbox --region us-west-2` |
| Private Vercel Blob store | `fileroach bootstrap vercel-blob://store_EXAMPLE` |

All four accept `--config FILE`, `--root NAME` and `--json`. For a peer, `--root` names the new pair of directories. For a store, it selects an existing receiving root and is required if there are several.

**Peers** use the absolute remote directory in the URL. Encode spaces as `%20`, percent signs as `%25`, `#` as `%23` and `?` as `%3F`. Both peers accept `--peer`, `--local-dir`, `--port`, `--ignore`, `--no-ignore` and `--peer-binary`. Only Vercel Sandbox requires `--scope` and `--project` and supports `--add-root NAME LOCAL_DIR REMOTE_DIR`.

In an SSH bootstrap URL, `/work/project` is a directory. In the generated TOML endpoint `ssh://user@buildbox/40441`, the number is the Fileroach listener port. Use `--port` to change that port. To change the SSH login port, use `ssh://user@buildbox:2222/work/project`. Existing v0.8.0 peer commands still work.

**Stores** take a bucket name or private store ID without a path. Only S3 accepts `--region`. You can also set `AWS_REGION` or `AWS_DEFAULT_REGION`. Follow [guided setup](#guided-setup) on the receiver after pairing.

## Reload a running sync

`fileroach sync` checks the TOML file every 200 ms. Save changes atomically when possible. A valid edit updates the listener, peers and roots together. Added roots start automatically. Removed roots disconnect immediately. Roots with changed settings reconnect, while other roots keep syncing. Before changing a mapping, flush the sender and drain the receiver. Verify a live checkpoint if both sides must agree.

A rejected edit or failed listener bind leaves the previous permissions in force. Check diagnostics and correct the file. Losing access to the file stops sync. With `--json`, a successful reload emits `config_reloaded` with the current listening address and `affected_roots`. `sync --once` still stops if configuration values change during its run.

## One config for several peers and roots

Use `--peer NAME` and `--root NAME` with an SSH or Vercel Sandbox URL to add independent peer/root pairs to one config. Pass the same explicit `--config FILE` for each peer. Run each printed peer start command. Start local sync once if it is not already running. With `--json`, bootstrap returns both argument arrays as `remote_start` and `local_start`.

```sh
fileroach bootstrap ssh://user@devbox/work/api --config ./fileroach.toml \
  --peer devbox --root api --local-dir ./api
fileroach bootstrap ssh://user@runner/work/tests --config ./fileroach.toml \
  --peer runner --root tests --local-dir ./tests
```

To pair several directories with **one Vercel sandbox**, specify them together when you first bootstrap. Create the directories on both machines first. Use an explicit config and repeat `--add-root NAME LOCAL_DIR REMOTE_DIR` for each additional pair.

```sh
fileroach bootstrap "vercel-sandbox://$name/work/repo" --scope "$scope" --project "$project" \
  --config ./fileroach.toml --peer sbx \
  --root repo --local-dir ./repo \
  --ignore .venv --ignore node_modules \
  --add-root reports ./reports /work/reports
```

Start the peer once. All roots use that identity and endpoint. The ignore options customize the primary root only. Additional roots get their own bootstrap defaults and tracked-file exceptions. JSON includes a `roots` array with each root's name, local directory and ignore policy. The top-level `root` and `ignore_policy` still describe the primary root. Re-running bootstrap with an existing peer name is rejected to protect its pairing.

Define each connection once under `[peers.NAME]`. Each `[roots.NAME]` names the peer and a local directory. Matching root names pair by default. Set `remote` to the other peer's root name if they differ. Relative local paths start at the config directory. Select the config explicitly to authorize directories outside it.

One config supports up to 128 roots. Fileroach resolves local paths before starting sync and rejects duplicate or nested directories, including paths that overlap through symlinks. This applies even when the roots name different peers. Run `fileroach config` to check the mapping without starting sync.

Direction defaults to `both`. Use `send` or `receive` to restrict changes relative to the local directory. Top-level ignores apply to every root. Each root can add exclusions with its own `ignore` list. Each peer's policy applies regardless of which side connected.

Bootstrap starts with `ignore = [".git", ".env", ".env.*"]`. In a Git checkout it writes exact, root-relative exceptions for eligible tracked files, for example `{ pattern = ".env.*", except = [".env.example", "app/.env.sample"] }`. The exception applies only to that rule. Other exclusions from either peer still apply, including Fileroach’s reserved metadata. New matching paths stay excluded until you edit the config. Bootstrap prints the resulting rules and includes them in `ignore_policy` in JSON. Both peers must support rule exceptions to sync a root that uses them.

Set the root's policy before the first sync with either bootstrap provider. Repeat `--ignore` to add exclusions. Explicit exclusions apply even to tracked files, so `--ignore '.env.*'` also keeps tracked templates local. Quote globs to prevent shell expansion. Use paths relative to the root, such as `secrets/**`. Patterns with `./` or `../` components are rejected. On macOS, if Git and the filesystem spell a tracked Unicode name differently, bootstrap refuses an exclusion that matches only Git's spelling. Choose a pattern that covers both.

```sh
fileroach bootstrap ssh://user@devbox/work/api --local-dir ./api \
  --ignore .venv --ignore node_modules --ignore '**/__pycache__'
```

Use `--no-ignore .git` only with a peer you trust with the full repository history. **Git objects can contain copies of excluded and deleted files.** Ignoring a working-tree path does not remove committed content from that history. Keep the default for linked worktrees, whose `.git` file points outside the checkout. For a standalone clone, avoid concurrent Git operations and flush before switching writers. `--no-ignore` removes one exact bootstrap default (`.git`, `.env` or `.env.*`). Config-wide, reserved and peer exclusions still apply.

Sharing `.git` also shares its temporary lock files unless an ignore rule excludes them. To keep Git locks local, use `--no-ignore .git --ignore '**/.git/**/*.lock'` at bootstrap or add `"**/.git/**/*.lock"` to the root's `ignore` list. This pattern covers `.git/index.lock` and `.git/worktrees/base/index.lock` while leaving `Cargo.lock` eligible for sync.

Use `fileroach config fmt --check` to validate the source TOML and check formatting in CI without writing. The formatter normalizes spacing around assignment signs and preserves comments and multiline values. See [agent worktrees](agent-worktrees.md) for a setup with separate roots per task and a Git consolidation step.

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

Each route uses the approved public keys to authenticate the same encrypted Fileroach session. macOS stores the private identity in Keychain. A slow Keychain operation prints an approval hint on stderr, as a `keychain_wait` JSON event for commands using `--json`. Persistent Linux identities require `systemd-creds` 256 or later. [Peer setup and recovery](peer-sync.md)

To migrate an `ssh://HOST//PATH` config, add `listen = "127.0.0.1:40441"` to the peer config, start the peer, and change the local endpoint to `ssh://HOST/40441`.

## Offline delivery

Durable sync lets a peer upload encrypted edits while the receiver is offline. A **store** is a private S3 bucket or Vercel Blob store. The **inbox** setting selects which store a root uses for incoming edits.

**Before setup** — Both peers need the new protocol. Old grants and stored uploads cannot be reused. Grants last up to 24 hours, sometimes less. A sender restart preserves the deadline. Reconnect to renew. There’s no fixed upload count or byte allowance. Budget for local staging, provider usage and retained versions. See [offline delivery limits](#offline-delivery-limits).

### Guided setup

On the receiver, choose one guide after pairing. It prints login, store creation and setup commands without contacting the provider.

```sh
fileroach bootstrap s3:// --help
fileroach bootstrap vercel-blob:// --help
```

Use a dedicated private S3 bucket with versioning enabled or a private Vercel Blob store. Bootstrap checks the store and updates the local receiver config. It never changes bucket versioning, permissions or retention.

```sh
# Amazon S3 with an active AWS profile
fileroach bootstrap s3://my-fileroach-inbox --region us-west-2

# Private Vercel Blob with a Vercel OIDC token
fileroach bootstrap vercel-blob://store_EXAMPLE
```

With multiple roots, add `--root NAME`. Use `--config FILE` to select a config explicitly. Setup uses the same URL twice, lists both receipts and reads both 32-byte probes. They remain in storage. Failed checks leave the config unchanged. Repeating setup checks access again. Drain pending work before changing stores manually.

Start the receiver with the printed command. Run `fileroach sync` on the sender. It needs no cloud credentials. Wait for `inbox ready` on the sender and check the remaining grant time before disconnecting.

### Manual configuration

Configure the inbox only on the receiving machine. If both peers inherit a default inbox, set `inbox = false` on the sending root. Continuous sync rejects two receiving offers for one pair to prevent delivery loops. In this example the laptop provides two stores. The first worktree inherits the default, the second uses Vercel Blob and the scratch root opts out. Keep your existing peer definitions and ignores.

```toml
inbox = "personal"

[stores.personal]
url = "s3://my-fileroach-inbox"
region = "us-west-2"

[stores.work]
url = "vercel-blob://store_EXAMPLE"

[roots.agent01]
local = "./worktrees/agent01"
peer = "agent01"
ignore = [".git", ".env", ".env.*"]

[roots.agent02]
local = "./worktrees/agent02"
peer = "agent02"
inbox = "work"
ignore = [".git", ".env", ".env.*"]

[roots.scratch]
local = "./scratch"
peer = "agent03"
inbox = false
```

You can omit the top-level default and put `inbox = "personal"` on just one root. The sender uses its existing root mapping. Both peers' direction and ignore rules still apply. History is independent.

### Owner credentials

- **Amazon S3** uses AWS CLI v2 `aws configure export-credentials --format process`. Select an expiring SSO or assumed-role session with `AWS_PROFILE`. The result must include a session token and UTC expiration. Provide the region in TOML, `AWS_REGION` or `AWS_DEFAULT_REGION`. Use a private versioned bucket without dots in its name. Grant the receiver `s3:ListBucketVersions` on the bucket and `s3:PutObject` and `s3:GetObjectVersion` for `fr2-*`. Retain noncurrent versions. A create-only policy blocks repeated uploads.
- **Vercel Blob** requires a private store and a Vercel OIDC token authorized for it. Use `VERCEL_OIDC_TOKEN_FILE` pointing at a refreshed token outside synced directories, or `VERCEL_OIDC_TOKEN` in the service environment. An expired environment value requires restarting with fresh credentials. The owner requests a PUT delegation and signs individual object URLs locally.

Keep credentials out of TOML. The receiver sends two reusable PUT URLs over the authenticated live session. It attempts renewal halfway through the remaining grant lifetime. The receiver reports a deadline only after the sender confirms saving the grant, including the initial grant. The sender caps its deadline at the earlier of provider expiry and the issued lifetime measured from receipt. Keep both clocks synchronized. Clock differences can shorten the usable interval. S3 grants end by the AWS session deadline. A leaked URL can incur repeated charges until it expires or access is revoked.

### Before leaving a peer unattended

1. Wait for an initial shared checkpoint. Check `fileroach status` on the sender for a ready inbox and enough time remaining. Credential failures can leave ordinary live sync running with offline protection unavailable.
2. Keep the sender's sync process alive. After disconnection, it periodically captures and uploads changes. Stop writers and run `fileroach flush --root project --timeout 30` on the sender before intentional termination. Success through an inbox means storage accepted the encrypted changes. It does not confirm that the recipient has applied them.
3. The receiving sync service checks automatically while disconnected. Run `fileroach drain --root project --timeout 30` on the receiver to wait for available deliveries before testing or reviewing. Use the receiving root's actual name. A disconnected drain can only see published data. A local edit that conflicts with an incoming change blocks installation. Preserve the edit separately before restoring the expected file and retrying.

The receiver scans the commit prefix from the beginning on each pass. It authenticates checkpoints in order and retries gaps. A successful offline drain covers the visible sequence only. Check `fileroach status --json` for the protocol, deadline, pending upload or recovery, sender count (`published`), receiver count (`applied`) and any error. An offline receiver cannot independently confirm the final sender count.

For live connections both barriers use the existing synchronized checkpoint. For offline operations JSON reports `inbox_barrier` with the affected roots, `drain` direction, per-root `checkpoints` counts and `final_sequence_confirmed: false`. A drain alone does not update the live journal or watch acknowledgments. On reconnect the installed versions become the common ancestor for live conflict checks. If this step is interrupted, the receiver keeps its key until the pair confirms a settled handoff. Retry the drain with the same policy or reconnect the original pair. A changed journal baseline or unfinished live file operation can require live reconciliation.

### Offline delivery limits

- The sender scans about every 30 seconds while disconnected. A scan or upload can take longer. Use `flush` after writers stop. After expiry, reconnect with valid receiver credentials to finish pending uploads. Existing uploads can be read after expiry.
- If a policy change, store change, unavailable grant or one-shot session prevents resuming a pending upload, Fileroach retains the frozen upload in a private `*.blocked` directory and warns on the sender. It never replays this upload automatically. Verify the live files before removing that directory. It can contain sensitive keys and encrypted retry data.
- Discovery uses up to 64 MiB of temporary disk per active receiver. A window indexes up to 16,384 commit records. Records beyond the temporary disk budget are read again when needed. Larger backlogs require more listing passes. The receiver keeps 72 bytes per installed checkpoint in a `.verified` file until the stream rotates. Keep that file with the cursor. Listing requests have a cumulative five-minute budget per pass, checked between pages. A timeout, repeated cursor cycle or gap fails the drain. Retry after the provider recovers.
- Small checkpoints fit in a commit. Larger ones use encrypted 8 MiB parts plus a final commit. The manifest can span multiple parts. Recovery replays every checkpoint in order. Listing and replay time grow with retained edits.
- Each process runs up to two offline transfers at once. File contents stream through fixed-size buffers. Metadata grows with file count up to one million entries or 256 MiB of accounted data per manifest, including paths and symlink targets. Exclude files or split the root if a scan hits either limit. Total process memory also includes indexes, encryption buffers, active roots and history.
- Large transfers use private temporary disk space on both machines. An explicit `FILEROACH_MAX_STAGING_BYTES` setting also bounds the checkpoint. Allow space for the checkpoint and for staging files during installation. A missing or damaged part blocks installation of that checkpoint. Wait for a successful `flush` before retiring the sender. Allow more time for large transfers and many files. A CLI timeout leaves the result unconfirmed. Check status and retry.
- An abrupt exit can lose edits that were never captured. The sender persists its grant, key state, encrypted retry bytes and progress outside the synced tree. Restart with the same identity, root, peer and policy. Never copy or roll back that state. See the [security assumptions](inbox-threat-model.md).
- Recovery needs the original receiving identity, root, local journal, inbox cursor and uninterrupted object sequence. Keep the mapping and sharing policy stable until recovery completes. A fresh machine cannot reconstruct the workspace from these deltas alone.
- Uploaded objects remain in the store. Use a dedicated store and retention policy long enough to cover the offline period and recovery. Removing any undelivered object can prevent later delivery. No automatic garbage collection is implemented.

## Stop sync

An unsupported entry such as an absolute symlink can be skipped when it has no shared version or supported copy on either side. `status` and `flush` report the skip. In JSON, a successful flush includes `skipped` for affected roots. A path with a shared version or a supported copy still conflicts. Use the root's ignore rules to keep generated directories such as `.venv` entirely local.

Press Ctrl+C to give connected roots up to five seconds to flush. Fileroach reports which roots reached a durable checkpoint and exits with an error if any root could not be confirmed. A second Ctrl+C exits immediately. In a script, stop writers and run `fileroach flush --timeout 30` before stopping the peer or destroying a sandbox.

## Recover a file or undo an edit

History is opt-in while [release checks](rfc-history.md#10-single-release-acceptance) are open. To enable it for all local roots, put `history = true` at the top of `fileroach.toml` before the first table header. A setting under `[roots.NAME]` overrides the top-level value. For example, set `history = false` under `[roots.scratch]` to exclude that root.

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

Run `fileroach state list --config FILE` to see each root's replica ID, journal size, and workspace storage for receipts, staging and metadata. The report includes account-wide journal and binary cache totals. Downloads use the [platform cache](architecture.md#cache-and-identity) unless you isolate the installation with `FILEROACH_STATE_DIR`. Busy or unreadable journals have no row counts. Run outside a workspace to list account state alone. Pass `--json` for automation.

To reclaim disk space, run these commands from any directory. They cover the current account's state directory across all configs.

```sh
fileroach state prune          # Preview the space you can reclaim
fileroach state prune --apply  # Recheck and remove eligible files
```

Account-wide pruning removes older cached peer binaries and idle journals whose workspace marker is verifiably gone. It keeps busy journals, pending operations, unsent checkpoints, queued or unacknowledged watch deliveries and anything it cannot verify. Renaming a workspace preserves its journal. Older journals without marker tracking and workspaces on another filesystem can’t be verified. Pruning leaves workspace files, recovery payloads, credentials and remote installations alone. Sizes are estimates based on allocated disk blocks.

For a permanently retired pairing, stop all sync processes for that pairing and keep them stopped throughout removal. Older clients can open the journal before taking its lock. Copy the full replica ID from `fileroach state list` and preview that journal alone. This also works for readable 0.5.x journals and journals created without marker tracking.

```sh
fileroach state prune --journal "$replica"
fileroach state prune --journal "$replica" --apply
```

Only use `--apply` after confirming the pairing is gone. Without marker tracking, Fileroach cannot verify workspace removal across all configs. “Unmapped” only describes the config you inspected. The preview warns when removal is unverified and JSON reports `workspace_removal_verified`. With `--journal`, counts cover the selected journal only. A successful preview or removal reports `kept_journals: 0`. Selection leaves all other journals and cached binaries alone. It still refuses a journal in use by the selected or discovered config, a linked or mismatched marker, outstanding work, an unreadable database or an unknown format.

**Breaking storage change.** This build requires format 2 sync journals and binary install descriptors. Older journals and interrupted JSON recovery records are incompatible. Finish pending work and acknowledge outstanding watch batches with the previous build, verify both trees agree and stop both peers. Use `state list` to identify the affected journal files on each machine and move those files aside before reconnecting. A fresh sync can restore previously deleted files or report conflicts. Preserve any displaced content reported under `.fileroach/`. See the [journal layout](architecture.md#journal-layout) and [state audit](state-audit.md).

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

See the [architecture](architecture.md), [wire format](protocol.md), [trust model](security.md), and [product specification](SPEC.md). The [acceptance matrix](acceptance.md) and [benchmark results](benchmarks.md) record test coverage and open release gates.

## Test the peer protocol

The native CLI suite covers two-way sync, policy, crash recovery, and conflict review across dial reversal. Run it on macOS or a Linux host with a user credential store.

```sh
cargo test --locked
cargo build --locked -p fileroach-cli --features fault-injection
python3 tests/native_peers.py target/debug/fileroach --faults
python3 tests/native_history.py target/debug/fileroach --faults
```

See the [contributor and release guide](../CONTRIBUTING.md) for local checks and how versions are published.
