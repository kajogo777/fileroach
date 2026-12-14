# Fileroach Rust SDK

Add the SDK to your application's `Cargo.toml`. It builds independently of the CLI.

```toml
[dependencies]
fileroach = { git = "https://github.com/kajogo777/fileroach.git", tag = "v0.7.2" }
```

The [runnable example](../examples/rust/embedded.rs) uses the same identity as the CLI. Run it without arguments to display the local public key. Authorize that key on a listening peer with a root named `project` using the [manual setup](cli.md#start-syncing). Verify the listener's public key independently. Start with a disposable directory because synchronization can propagate deletions.

Run the [examples](../examples/rust/README.md) from the Fileroach repository root.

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

The async adapter works with any executor and uses one sync worker per active call. Enabling history adds a capture worker during live sync. Dropping a pending sync future requests cancellation and retires the client. To wait for shutdown, call `stop_handle().stop()` from another task and await the running call. Setup and identity loading remain synchronous.

- `sync_once()` reconciles both sides. Inspect conflicts and skipped entries even when the exchange succeeds. Both peers' exclusions apply. Set application-specific ignores explicitly.
- `sync_live()` keeps running through local reconfiguration. Obtain a handle before moving the client to a worker. Both `handle().stop()` and `stop_handle().stop()` interrupt I/O permanently. Rebuild the client after cancellation and reconcile to recover unfinished work. The application handles ordinary disconnects. If a file changes during upload, the client can return an error. Retry after the source settles. The configured service retries automatically.
- For application-owned state, restore the same key with `Identity::from_secret` and set `journal_directory` to a stable private directory outside every root. Protect the secret in platform storage. Each client owns one non-overlapping directory.
- The high-level client dials `fileroach://` or `https://` listeners. The optional `service` feature adds SSH, inbound connections, automatic reconnects and local control. The CLI provides interactive conflict review.

## Upgrading from 0.6.4

The callback receives an owned `Event` on a delivery thread. Match `Event::Change { root, change }` for path operations. Read the conflict count from `Event::Ready(status)` and `Event::Conflicts(status)`. For a one-shot sync, read skipped entries from `Event::Completed(status)` or the returned report. Handle `Event::Gap` by refreshing state. Callers of the low-level `SyncSession::report_peer_changes` now pass only the current changes.

## Observe synchronization

Use `client.subscribe(request)` on a `Client`, `AsyncClient` or live handle. Type `fileroach::subscription::` to see the available requests and their delivery guarantees in your editor.

| Request | Receiver | CLI |
| --- | --- | --- |
| `LatestStatus` | `StatusSubscription` shares the latest snapshot | `fileroach sync --progress` |
| `LiveEvents` | `EventSubscription` delivers ordered, best-effort activity | `fileroach sync --json` |
| `ConfirmedChanges::new()` | `WatchSubscription` replays confirmed batches until acknowledged | `fileroach watch` and `fileroach ack` |

### Run or control the same service as the CLI

Enable `features = ["service"]` on the `fileroach` dependency. The [CLI](../crates/fileroach-cli/src/sync_events.rs) uses [SyncService](../crates/fileroach/src/native/service.rs) to run a configuration with one or more roots. It subscribes to `LiveEvents` for output and samples `LatestStatus` for `--progress`, including roots added during reload. The application handles process signals and can request a final flush with `service.shutdown_handle().shutdown()` from another thread. Obtain the handle before moving the service into `sync_live()`.

A separate process can use the same configuration to query status, flush roots, review conflicts, inspect policy or history, and resume watches. These service calls are blocking. Pass `true` only for an explicitly selected config allowed to reference directories outside its parent.

```rust
use fileroach::{service::SyncService, subscription::ConfirmedChanges};

let service = SyncService::new("/srv/sync/fileroach.toml", true);
let root = service.root("project")?;
let mut changes = root.subscribe(ConfirmedChanges::new().consumer("index"))?;
let batch = changes.recv()?;
process(&batch)?;
service.ack(&batch.token)?;
```

This uses the same cursor as `fileroach watch --root project --consumer index` for that config. Reopening the watch before acknowledgement replays the batch. Use `root.subscribe(LatestStatus).recv()?` to follow service state without a durable cursor.

### Current status

A status reader receives the current snapshot first. Slow readers skip intermediate samples. Multiple readers share the latest snapshot, including across live reconfiguration. Call `latest()` for an immediate read or await `changed()`. Both mark the returned snapshot as seen.

```rust
// Start with a configured Client. Move sync to a worker while observing it.
let mut status = client.subscribe(fileroach::subscription::LatestStatus)?;
let worker = std::thread::spawn(move || client.sync_once());
while let Some(s) = status.changed().await {
    println!("{} {:?} · {} entries · {} bytes staged", s.root, s.phase,
             s.entries_processed, s.staged_bytes);
}
let report = worker.join().unwrap()?;
```

Status includes conflicts, blockers, skipped entries, history and failures. Counters cover the current connection. Staged bytes count local writes, and remaining bytes refer to the current stage. The CLI samples progress on stderr so JSON Lines on stdout remain unchanged.

### Activity events

Call `let mut events = client.subscribe(fileroach::subscription::LiveEvents)?` before starting sync and read `events.next().await` concurrently. The reader drains queued events after the client drops. For a callback, use `on_event` on the builder or live reconfiguration. One reader or callback can be active at a time. Only callbacks need a delivery thread. Sync and client shutdown never wait for callback completion.

| Event | Use |
| --- | --- |
| `Ready(SyncStatus)` | Initialize after each live connection settles, including after reconfiguration. |
| `Conflicts(SyncStatus)` | React to a changed conflict count after readiness, including a return to zero. |
| `Completed(SyncStatus)` | Inspect the final summary of a successful one-shot exchange. |
| `Change { root, change }` | Show a path operation or conflict. |
| `Checkpoint { root, pending }` | Observe a checkpoint commit or acknowledgement. More work can remain. |
| `Barrier { root }` | An explicit flush confirmed changes on both peers. |
| `Listening { address, public_key }` | Discover the bound address of a service listener. |
| `ConfigReloaded { address, affected_roots }` | Observe an accepted service configuration. |
| `Gap { dropped }` | Refresh state after missed notifications. |

The [CLI subscriber](../crates/fileroach-cli/src/sync_events.rs) maps `Ready`, `Conflicts` and `Change` to `root_ready`, `conflicts` and `change` in JSON. It prints `skipped` from `Completed` when needed. Use the sync call's result for success or failure.

The shared queue holds up to 2,048 notifications plus an overflow marker. Eight slots are reserved for checkpoints and transitions, so a single batch of more than 2,040 changes can overflow even with a fast reader. Memory depends on paths and metadata. Sync continues and the CLI reports a `gap` record in JSON mode. The one-shot CLI drains its output after sync. Without an event subscriber the SDK creates no event queue.

### Confirmed changes

A durable watch follows net changes at confirmed checkpoints. Edits can be combined, and ignored or unsynchronized filesystem activity is outside its scope. Registration waits for an authorized journal. Start it after a successful sync or alongside live sync. Journal operations use Tokio's blocking pool. Status and activity events work with any executor.

```rust
// Use a handle while another task runs sync_live().
let request = fileroach::subscription::ConfirmedChanges::new()
    .path("reports/latest.csv")
    .consumer("index");
let mut watch = handle.subscribe(request).await?;
loop {
    let batch = watch.next().await?;
    process(&batch.changes)?;
    watch.ack(&batch.token).await?;
}
```

Omit `path` to follow the whole root from registration. An exact path initially includes its confirmed version unless you call `from_now()`. Reopening the same filter and consumer resumes its cursor. Make processing idempotent because unacknowledged batches repeat. After reconfiguration, open a new watch to verify the mapping. Dropping a watch retains its cursor and journal tracking cost. Call `forget().await?` to discard both the cursor and pending deliveries.

## Change a running client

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

`apply` validates the whole edit before committing it locally. Invalid edits keep the current session and unchanged settings skip reconnection. Changes interrupt the old connection and renegotiate the pair. Use `on_event` to observe `Event::Ready` after reconnection. A failed connection returns an error from `sync_live` and leaves the new settings in effect. Keep both peers' trust settings consistent when rotating keys.

Run `cargo doc --no-deps -p fileroach --features service --open` for the Rust API.
