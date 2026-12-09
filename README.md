# Fileroach

<p align="center">
  <img src="docs/site/assets/fileroach-mascot.webp" width="144" alt="Fileroach mascot carrying a file folder">
</p>

Fileroach keeps ordinary files synchronized between a local and a remote workspace. A single Rust executable runs on each side. SSH, Docker, and HTTPS are ways to reach the remote.

## Install

Download the archive for your system and architecture, extract it, and put `fileroach` on your PATH. Releases include `SHA256SUMS` for checking the archives. The Linux binaries are statically linked. [GitHub releases](https://github.com/kajogo777/fileroach/releases)

To build from a checkout, use Rust 1.93 or later.

```sh
cargo install --locked --path .
```

## Start syncing

Create the local and remote directories and put a `fileroach.toml` in your project.

```toml
[roots.project]
local = "."
remote = "."
remote_endpoint = "ssh://devbox/home/dev/project"
```

Run `fileroach sync` from the project's directory or a subdirectory. Fileroach finds the nearest `fileroach.toml` and runs in the foreground. Press Ctrl+C to stop. Use `sync --once` for one reconciliation. SSH uses existing credentials and known hosts. Docker uses your selected context and defaults to `/workspace`. SSH and Docker can provision a verified executable when Fileroach is absent from the remote PATH. For a different platform, put the extracted executable in `FILEROACH_AGENT_DIR` with a name such as `fileroach-linux-aarch64`.

| Task | Command |
| --- | --- |
| Preview before starting | `fileroach diff` |
| Check each root's connectivity and conflicts | `fileroach status` |
| Wait for all roots to acknowledge changes | `fileroach flush` |
| Wait for one root | `fileroach flush --root project` |
| Show effective settings | `fileroach config` |

Use `--config FILE` with these commands to select one config explicitly. A live `diff` shows known conflicts and reports unavailable roots. `flush --timeout SECONDS` bounds the caller's wait. The session can still finish a barrier after the caller times out.

## One config for several destinations

Each `[roots.NAME]` pairs a local directory with a remote directory. `remote_endpoint` is the connection address. `remote` is relative to the endpoint's directory. Use `"."` for the directory itself. Endpoints include `ssh://HOST/path`, `docker:CONTAINER/path` and `local:/absolute/path` for another directory on the same machine.

```toml
ignore = ["*.log"]

[roots.source]
local = "/home/sam/projects/site"
remote = "site"
remote_endpoint = "ssh://buildbox/home/team"

[roots.reports]
local = "/home/sam/reports"
remote = "reports"
remote_endpoint = "docker:reporting/workspace"
direction = "receive"
```

```sh
fileroach sync --config ~/.config/fileroach.toml
fileroach status --config ~/.config/fileroach.toml
fileroach flush --config ~/.config/fileroach.toml --root reports
```

Every config lists at least one root. Relative local paths start at the config's directory. Select the config explicitly to authorize local paths outside that directory. Local roots must be disjoint, and remote roots at the same destination must be disjoint. Each live root connects and retries independently. A flush for the whole config succeeds once all roots acknowledge their changes.

Direction defaults to `both`. `send` sends local changes, and `receive` receives remote changes. Top-level ignores apply to all roots, and a root's `ignore` adds exclusions. Patterns containing slashes match root-relative paths. Basename globs apply at any depth. Run `fileroach config` to see the effective settings and built-in exclusions.

## Resolve a conflict

Keep sync running. Use `fileroach conflict list` to see paths such as `project:src/app.ts`. Run `fileroach conflict resolve project:src/app.ts` in a terminal to inspect both versions and choose one. Press Enter to cancel. Use `fileroach conflict show project:src/app.ts --side remote` to print one verified version.

```sh
fileroach conflict review project:src/app.ts --output /tmp/app-review
# Inspect /tmp/app-review/local and /tmp/app-review/remote.
fileroach conflict resolve --review /tmp/app-review --keep remote
```

Create the review directory outside the synced roots. Use `--keep local` to choose the local version, or save a merge to a separate file and pass `--from-file FILE`. Selecting a missing version deletes the file on the other side. Previews and merged inputs support regular files up to 128 KiB. You can choose either permitted version of a larger file.

Fileroach applies a decision only while the reviewed versions match. Exit code 3 and a `stale_conflict` JSON reply mean a version changed. Open a fresh review before retrying. Exit code 2 means unresolved conflicts block completion. A recorded decision interrupted by a crash can resume when the source and destination still match.

## External transports

A process transport is an argument array in the same `remote_endpoint` field. The executable runs from the config's directory. Select the file explicitly with `--config` to authorize the command.

```toml
[roots.project]
local = "."
remote = "."
remote_endpoint = ["ssh", "-T", "devbox", "fileroach", "agent", "--stdio", "/workspace"]
```

For HTTPS, the root names the environment variable holding its credential. Select the config explicitly with `--config`. Set `FILEROACH_PEER_TOKEN` on the listening side to the same 32 random bytes encoded as hexadecimal. The listener accepts WebSockets through an HTTPS-terminating proxy. Restrict access to the backend socket to the proxy.

```toml
[roots.project]
local = "."
remote = "."
remote_endpoint = "https://sandbox.example.com"
token_env = "SANDBOX_PROJECT_TOKEN"
```

```sh
fileroach agent --listen 0.0.0.0:8080 --tls-proxy /workspace
```

Follow the [Vercel Sandbox walkthrough](examples/vercel/README.md) to set up an HTTPS sync using the two CLIs.

## Scripting

Use `--json` for structured output. `status --json` includes connection, pending transfer, and conflict status for each root. `sync --json` streams changes, `root_ready`, `ready`, `disconnected`, `barrier`, and `gap` events. A `barrier` names the root that durably acknowledged its changes. After a gap, inspect current state and flush again. Use `--capture` to include verified small-file content. [Watch sync events](examples/change-consumer/README.md)

`conflict list --json` returns a `next` cursor for another page. Join its root and path as `root:path` and pass it to `--after`. The `unavailable` list identifies disconnected roots. `agent --listen ADDRESS DIRECTORY --json` reports the bound address. `agent --stdio DIRECTORY` uses stdout for the sync protocol.

## Synchronization behavior

- Separate files merge on first connection. Different versions at the same path conflict. With a known shared state, unilateral changes and deletions propagate in an allowed direction.
- Replica identity and durable generations prevent an empty replacement or an older peer snapshot from implying deletion of surviving files.
- Fileroach streams regular files, preserves executability, and supports empty directories and safe relative symbolic links. Privileged bits, ownership, ACLs, extended attributes, and special files are outside the supported representation. Unilateral file and directory replacements reconcile when the destination still matches the shared state. Fileroach refuses to remove directories with unexpected contents.
- Fileroach keeps the recovery database in the user application state directory. The workspace's excluded `.fileroach/` directory contains its replica marker and temporary data staged on the destination filesystem. Existing Bento replica metadata and journals are moved to the Fileroach locations on first use.
- A lost acknowledgment can leave a path uncertain. If the versions have diverged, Fileroach reports a conflict. A process crash during installation is recovered from the staging record. If Fileroach reports a displaced entry under `.fileroach/recovery-*` or `.fileroach/batch-*`, preserve that file and inspect both versions before resolving the conflict.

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
