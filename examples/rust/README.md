# Rust SDK examples

Run these commands from the repository root with Rust 1.93 or later. Start with a disposable directory. A two-way sync can propagate deletions.

## Pair with a listener

Run the [async example](embedded.rs) without arguments to print your local public key.

```sh
cargo run --locked -p fileroach --example embedded
```

Authorize that key on a [listening peer](../../docs/cli.md#start-syncing) with a root named `project`. Verify the listener's public key independently, then set `ENDPOINT` and `PEER_KEY` in your shell. The endpoint can be a direct address such as `fileroach://buildbox:40441` or a Fileroach HTTPS endpoint.

## Reconcile once

[sync_once.rs](sync_once.rs) uses the blocking client. [embedded.rs](embedded.rs) runs the same exchange asynchronously and prints path operations from `LiveEvents`. Both use the CLI identity and exclude Git metadata and environment files.

```sh
mkdir -p ./demo
cargo run --locked -p fileroach --example sync_once -- "$ENDPOINT" "$PEER_KEY" ./demo
cargo run --locked -p fileroach --example embedded -- "$ENDPOINT" "$PEER_KEY" ./demo
```

## Watch a confirmed file

[watch.rs](watch.rs) connects to a local `fileroach sync` process. Use the same config path as that process and choose a root-relative file.

```sh
cargo run --locked -p fileroach --features service --example watch -- \
  /path/to/fileroach.toml project reports/latest.csv
```

The first run prints the file's confirmed version if present. Otherwise it waits for a change. The example acknowledges the batch after stdout flushes. Rerunning resumes the `rust-example` cursor. To discard that cursor and any pending delivery, stop the reader and run the following command.

```sh
fileroach --config /path/to/fileroach.toml watch --root project \
  --path reports/latest.csv --consumer rust-example --forget
```

See the [SDK guide](../../docs/rust.md) for progress, event delivery guarantees and live reconfiguration.
