# Fileroach

<p align="center">
  <img src="docs/site/assets/fileroach-mascot.webp" width="144" alt="Fileroach mascot carrying a file folder">
</p>

Fileroach keeps a local directory in sync with a remote workspace on macOS or Linux. Edit on either side over an authenticated, encrypted connection. Use the CLI or embed the same engine in Rust.

> [!WARNING]
> Fileroach is in early development. Deletions can propagate. Keep separate backups of important files.

## Install

```sh
curl -fsSL https://fileroach.com/install.sh | sh
```

The installer verifies the signed release and asks before installing in `~/.local/bin`. Run `fileroach update` to upgrade. [Release downloads](https://github.com/kajogo777/fileroach/releases) · [Build from source](docs/cli.md#install)

## Start syncing

### 1. Bootstrap

Verify the SSH host first. From your local project (here, `/Users/alex/project`), pair with an existing directory on the remote machine. Linux peers need `systemd-creds` 256 or later for a persistent identity.

```sh
fileroach bootstrap ssh://user@buildbox/work/project
```

### 2. Inspect the config

Peer bootstrap writes `fileroach.toml` on both machines. Check the local path, sync direction and ignore rules before starting. Keep the generated public key.

```sh
cat fileroach.toml
```

```toml
ignore = []

[peers.other]
endpoint = "ssh://user@buildbox/40441"
public_key = "<buildbox public key>"

[roots.project]
local = "/Users/alex/project"
peer = "other"
direction = "both"
ignore = [".git", ".env", ".env.*"]
```

### 3. Sync

Run the two commands printed by bootstrap in separate local terminals.

**Terminal 1** starts the remote peer. Run the printed SSH command and leave it running.

**Terminal 2** starts local sync. Press Ctrl+C here to flush and stop.

```sh
fileroach sync --config /Users/alex/project/fileroach.toml
```

## Monitor sync

| While sync is running | Command |
| --- | --- |
| See progress and pending work | `fileroach status` |
| Wait for outgoing changes to be durable | `fileroach flush` |
| Apply available incoming changes | `fileroach drain` |
| Review conflicting edits | `fileroach conflict list` |
| Follow confirmed changes | `fileroach watch --root project --json` |

Start sync with `--progress` for live counters or `--json` for activity logs. Use [watch and ack](docs/cli.md#watch-confirmed-changes) for work that must survive a restart.

**[Durable sync](docs/cli.md#offline-delivery)** lets a peer keep uploading while the receiver is offline. Grants last up to 24 hours and survive a sender restart. Check `fileroach status` before disconnecting. There’s no fixed upload count or byte allowance. Local disk, workspace metadata limits and provider quotas still apply.

After pairing, choose a setup guide on the receiver.

```sh
fileroach bootstrap s3:// --help
fileroach bootstrap vercel-blob:// --help
```

Run `fileroach bootstrap --help` to see every [peer and store URL](docs/cli.md#set-up-a-peer-or-store).

Other setups include [direct connections](docs/cli.md#start-syncing), [multiple roots](docs/cli.md#one-config-for-several-peers-and-roots) and [Vercel Sandbox](examples/vercel/README.md).

## Embed in Rust

Add the SDK to `Cargo.toml`. Enable the optional `service` feature to run or control the same multi-root service as the CLI.

```toml
[dependencies]
fileroach = { git = "https://github.com/kajogo777/fileroach.git", tag = "v0.7.2" }
```

[Rust examples](examples/rust/README.md) · [SDK guide](docs/rust.md) · [CLI guide](docs/cli.md) · [Security](docs/security.md) · [Benchmarks](docs/performance-progress.md) · [Contributing](CONTRIBUTING.md)
