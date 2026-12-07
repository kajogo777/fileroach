# Bento

Bento keeps ordinary workspace files synchronized between two peers. The same Rust executable runs on macOS and Linux. SSH, Docker, and HTTPS are ways to reach the peer.

## Start syncing

Build with Rust 1.93 or later. Create the remote workspace directory. SSH and Docker use Bento if it is on the peer's PATH. They can upload and verify a compatible executable when it is absent. For a different target OS or architecture, place the corresponding build in the directory named by `BENTO_AGENT_DIR`, such as `bento-linux-aarch64`. SSH uses existing credentials and known hosts. Docker uses your selected context.

```sh
cargo build --locked --release
bento sync . ssh://devbox/home/dev/project
bento sync . docker:my-container
bento sync . local:/tmp/other-workspace
bento sync . docker:my-container/opt/project --once
```

Docker defaults to `/workspace`. Bento runs in the foreground, observes changes on both peers, and retries after an established connection drops. Press Ctrl+C to stop. For a custom process transport, pass the executable and arguments separately.

```sh
bento sync . --exec -- ssh -T devbox bento agent --stdio --root /workspace
```

Use `bento status --json` to inspect an active session, `bento diff . PEER` to preview an idle workspace, and `bento flush` to establish a durable synchronization boundary. Commands report unresolved conflicts with exit code 2 where they block completion. Use `bento resolve path --keep local` or `--keep peer` to resolve a reported file conflict after inspecting both versions.

## Configuration

An optional `bento.toml` can select the peer and add ignore globs. Without explicit roots, Bento uses the directory containing the configuration. Root names are user-defined.

```toml
peer = "ssh://devbox/home/dev/workspace"
ignore = ["node_modules/", ".venv/", "*.log"]

[roots.code]
local = "./project"
remote = "project"

[roots.output]
local = "./output"
remote = "output"
direction = "receive"
```

`bento config` prints effective roots, direction, and ignore rules. `send` and `receive` are relative to the machine running the client. Independent writes on the receiving side can produce a conflict. For a named root, use `bento resolve code:path --keep local`.

Built-in exclusions are `.bento`, `.git`, `bento.toml`, `.env`, `.env.*`, `.ssh`, `.aws`, and `.gnupg` at any depth. Patterns containing slashes match root-relative paths. Basename globs apply at any depth. Review sensitive files before authorizing a peer.

## Network peer

Set `BENTO_PEER_TOKEN` to the same 32 random bytes encoded as hexadecimal on both sides. The listening agent accepts a WebSocket through an HTTPS-terminating proxy.

```sh
bento agent --root /workspace --listen 0.0.0.0:8080 --tls-proxy
bento sync . https://sandbox.example.com
```

The Vercel acceptance example creates disposable sandboxes and tests authenticated HTTPS against real workspace files. It needs an authorized Vercel CLI session, a team and project, and a static Linux x86-64 Bento executable.

```sh
python3 examples/vercel/acceptance.py target/release/bento /path/to/linux-bento TEAM PROJECT
```

## Synchronization behavior

- Separate files merge on first connection. Different versions at the same path conflict. With a known shared state, unilateral changes and deletions propagate in an allowed direction.
- Replica identity and durable generations prevent an empty replacement or an older peer snapshot from implying deletion of surviving files.
- Bento streams regular files, preserves executability, and supports empty directories and safe relative symbolic links. Privileged bits, ownership, ACLs, extended attributes, and special files are outside the supported representation. Unilateral file and directory replacements reconcile when the destination still matches the shared state. Bento refuses to remove directories with unexpected contents.
- Bento keeps the recovery database in the user application state directory. The workspace's excluded `.bento/` directory contains its replica marker and temporary data staged on the destination filesystem.
- A lost acknowledgment can leave a path uncertain. If the versions have diverged, Bento reports a conflict. A process crash during installation is recovered from the staging record. If Bento reports a displaced entry under `.bento/recovery-*` or `.bento/batch-*`, preserve that file and inspect both versions before resolving the conflict.

Run `bento sync --json` to consume structured events. Add `--capture` for bounded, verified small-file content in applied events. See the [change consumer](examples/change-consumer/watch.py), [architecture](docs/architecture.md), [wire format](docs/protocol.md), [trust model](docs/security.md), and [product specification](docs/SPEC.md). The [acceptance matrix](docs/acceptance.md) and [benchmark results](docs/benchmarks.md) record test coverage and open release gates.

## OrbStack tests

Build the macOS client and a Linux binary, then use an OrbStack Ubuntu VM and a disposable Docker container as sync targets. The test writes to the guests' own filesystems. The VM fixture uses an unused `~/.local/bin/bento` path.

```sh
cargo test --locked
cargo build --locked --release
docker --context orbstack run --rm \
  --mount "type=bind,src=$PWD,dst=/src,readonly" \
  --mount "type=bind,src=$PWD/target,dst=/out" \
  -e CARGO_TARGET_DIR=/out/orbstack -w /src rust:1.93-bookworm \
  cargo build --locked --release
tests/orbstack.sh target/release/bento target/orbstack/release/bento ubuntu@orb
python3 tests/fault_transfer.py target/release/bento
python3 tests/protocol_validation.py target/release/bento
python3 tests/change_consumer.py target/release/bento
```

For targeted crash recovery checks, compile the separate fault injection build and run it with the test harness.

```sh
cargo build --locked --features fault-injection
python3 tests/fault_boundaries.py target/debug/bento
```
