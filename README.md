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

From your local project, pair with an existing directory on a machine you trust. Verify the SSH host first. Linux peers need `systemd-creds` 256 or later for a persistent identity.

```sh
fileroach bootstrap ssh user@buildbox:/work/project
```

Run the two commands it prints, starting the remote peer first. Press Ctrl+C locally to flush and stop. For other setups, see [direct connections](docs/cli.md#start-syncing), [multiple roots](docs/cli.md#one-config-for-several-peers-and-roots), or [Vercel Sandbox](examples/vercel/README.md).

| While sync is running | Command |
| --- | --- |
| See progress and pending work | `fileroach status` |
| Wait for both peers to confirm changes | `fileroach flush` |
| Review conflicting edits | `fileroach conflict list` |
| Follow confirmed changes | `fileroach watch --root project --json` |

Start sync with `--progress` for live counters or `--json` for activity logs. Use [watch and ack](docs/cli.md#watch-confirmed-changes) for work that must survive a restart.

## Embed in Rust

Add the SDK from a local checkout. Enable the optional `service` feature to run or control the same multi-root service as the CLI.

```toml
[dependencies]
fileroach = { path = "../fileroach/crates/fileroach" }
```

[Rust examples](examples/rust/README.md) · [SDK guide](docs/rust.md) · [CLI guide](docs/cli.md) · [Security](docs/security.md) · [Benchmarks](docs/performance-progress.md) · [Contributing](CONTRIBUTING.md)
