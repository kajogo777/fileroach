//! Native, outbound sessions with blocking and async entry points.
use super::{Config, Root, Runtime, Target};
use crate::{
    Blocker, Change, Direction, Identity, IgnoreRule, SkippedEntries, events::Events,
    identity::encode_public_key,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

/// A change or session notification borrowed for the duration of the callback.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event<'a> {
    Change(&'a Change),
    Ready { conflicts: usize },
    Conflicts(usize),
    Skipped(&'a SkippedEntries),
}

/// Outcome of a completed exchange. Inspect conflicts and skipped entries even on success.
#[derive(Debug)]
#[non_exhaustive]
pub struct SyncReport {
    pub conflicts: usize,
    pub blocker: Option<Blocker>,
    pub skipped: Option<SkippedEntries>,
}

/// An authenticated, outbound synchronization client for one local directory.
/// Use one client per disjoint root. For async applications use [Client::into_async].
pub struct Client {
    runtime: Arc<Runtime>,
    name: String,
    events: Events,
}

/// A thread-safe cancellation handle. Stopping is permanent for this client.
#[derive(Clone)]
pub struct StopHandle(Weak<Runtime>);

impl StopHandle {
    /// Interrupt active session I/O. Connection setup may still wait for its timeout.
    /// Reconnect with a new client to reconcile unfinished work.
    pub fn stop(&self) {
        if let Some(runtime) = self.0.upgrade() {
            runtime.stop();
        }
    }
}

/// Configuration for a single peer. Both directions are enabled by default.
#[must_use]
pub struct ClientBuilder {
    identity: Identity,
    endpoint: String,
    remote_key: [u8; 32],
    name: String,
    root: Root,
    journal_directory: Option<PathBuf>,
    events: Events,
}

impl Client {
    /// Pin the approved remote key and map a local directory to the same root name on the peer.
    /// Use a trusted endpoint (fileroach:// or https://).
    pub fn builder(
        identity: Identity,
        endpoint: impl Into<String>,
        remote_key: [u8; 32],
        name: impl Into<String>,
        local: impl Into<PathBuf>,
    ) -> ClientBuilder {
        ClientBuilder {
            identity,
            endpoint: endpoint.into(),
            remote_key,
            name: name.into(),
            root: Root {
                local: local.into(),
                peer: toml::Spanned::new(0..0, "remote".into()),
                remote: None,
                history: None,
                direction: Direction::Both,
                ignore: Vec::new(),
            },
            journal_directory: None,
            events: Events::embedded(|_| {}),
        }
    }

    /// Move this client into an async adapter, retaining the pairing and event callback.
    pub fn into_async(self) -> AsyncClient {
        AsyncClient {
            stop: self.stop_handle(),
            client: Some(self),
        }
    }

    /// Reconcile once, including recovery of earlier interrupted transfers.
    pub fn sync_once(&mut self) -> Result<SyncReport> {
        self.runtime.sync_once(&self.events)?;
        let status = self.runtime.roots[&self.name].status.lock().unwrap();
        Ok(SyncReport {
            conflicts: status.conflicts,
            blocker: status.blocker.clone(),
            skipped: status.skipped.clone(),
        })
    }

    /// Run one continuous connection until stopped or disconnected. The caller controls retries.
    /// Stopping interrupts I/O and can return an error even after some changes were installed.
    pub fn sync_live(&mut self) -> Result<()> {
        let endpoint = self.runtime.config.peers["remote"]
            .endpoint
            .as_deref()
            .unwrap();
        self.runtime
            .dial(&self.name, endpoint, false, &self.events)?;
        Ok(())
    }

    /// Obtain before moving this client to a worker thread.
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle(Arc::downgrade(&self.runtime))
    }
}

/// Async access to the same native engine on any executor.
/// Each active call runs on one dedicated thread. Callbacks run there too.
/// Dropping a pending future requests cancellation and retires this client.
/// The worker may still be finishing I/O when the future is dropped.
pub struct AsyncClient {
    client: Option<Client>,
    stop: StopHandle,
}

impl AsyncClient {
    /// Reconcile once. Completed calls may reuse the same client.
    pub async fn sync_once(&mut self) -> Result<SyncReport> {
        self.run(Client::sync_once).await
    }

    /// Maintain one connection until stopped or disconnected.
    pub async fn sync_live(&mut self) -> Result<()> {
        self.run(Client::sync_live).await
    }

    /// Use this to request cancellation while still awaiting the worker's exit.
    pub fn stop_handle(&self) -> StopHandle {
        self.stop.clone()
    }

    async fn run<T: Send + 'static>(&mut self, sync: fn(&mut Client) -> Result<T>) -> Result<T> {
        // Keep ownership exclusive until the worker returns, even if the caller cancels.
        struct InFlight<'a>(&'a mut AsyncClient);
        impl Drop for InFlight<'_> {
            fn drop(&mut self) {
                if self.0.client.is_none() {
                    self.0.stop.stop();
                }
            }
        }

        let mut client = self
            .client
            .take()
            .context("sync cancelled or worker lost, rebuild the client")?;
        let guard = InFlight(self);
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("fileroach-sync".into())
            .spawn(move || {
                let result = sync(&mut client);
                let _ = tx.send((client, result));
            })?;
        let (client, result) = rx.await.context("sync worker exited unexpectedly")?;
        guard.0.client = Some(client);
        result
    }
}

impl ClientBuilder {
    /// Map to a differently named remote root.
    pub fn remote_root(mut self, name: impl Into<String>) -> Self {
        self.root.remote = Some(name.into());
        self
    }

    /// Restrict transfers relative to the local directory.
    pub fn direction(mut self, direction: Direction) -> Self {
        self.root.direction = direction;
        self
    }

    /// Add a local exclusion. Both peers' exclusions apply.
    pub fn ignore(mut self, rule: impl Into<IgnoreRule>) -> Self {
        self.root.ignore.push(rule.into());
        self
    }

    /// Use an existing private directory for this replica's journal instead of the default state path.
    /// Keep this path stable across restarts and outside all synchronized directories.
    pub fn journal_directory(mut self, path: impl Into<PathBuf>) -> Self {
        self.journal_directory = Some(path.into());
        self
    }

    /// Receive synchronous notifications. Keep callbacks short to avoid blocking network I/O.
    pub fn on_event(mut self, callback: impl Fn(Event<'_>) + Send + Sync + 'static) -> Self {
        self.events = Events::embedded(callback);
        self
    }

    /// Validate local paths, endpoint, key and policies without opening a connection.
    pub fn build(self) -> Result<Client> {
        ensure!(
            self.endpoint.starts_with("fileroach://") || self.endpoint.starts_with("https://"),
            "expected a fileroach:// or https:// endpoint"
        );
        let mut config = Config {
            source: String::new(),
            listen: None,
            history: None,
            ignore: Vec::new(),
            peers: BTreeMap::from([(
                "remote".into(),
                Target {
                    endpoint: Some(self.endpoint),
                    public_key: encode_public_key(self.remote_key),
                },
            )]),
            roots: BTreeMap::from([(self.name.clone(), self.root)]),
        };
        config.validate(Path::new("."), None, true)?;
        let mut runtime = Runtime::new(config, self.identity)?;
        if let Some(directory) = self.journal_directory {
            let directory = directory.canonicalize()?;
            ensure!(
                directory.is_dir()
                    && !directory.starts_with(&runtime.config.roots[&self.name].local),
                "journal directory must be a directory outside the synchronized root"
            );
            runtime.journal_directory = Some(directory);
        }
        Ok(Client {
            runtime: Arc::new(runtime),
            name: self.name,
            events: self.events,
        })
    }
}
