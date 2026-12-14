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
    sync::{Arc, Mutex, Weak, atomic::Ordering, mpsc},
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
    current: Arc<Mutex<Arc<Session>>>,
}

struct Session {
    runtime: Runtime,
    settings: ClientBuilder,
}

/// A thread-safe cancellation handle. Stopping is permanent for this client.
#[derive(Clone)]
pub struct StopHandle(Weak<Mutex<Arc<Session>>>);

impl StopHandle {
    /// Interrupt active session I/O. Connection setup may still wait for its timeout.
    /// Reconnect with a new client to reconcile unfinished work.
    pub fn stop(&self) {
        if let Some(runtime) = self.0.upgrade() {
            runtime.lock().unwrap().runtime.stop();
        }
    }
}

/// Cloneable control of a client while its sync call owns the worker.
#[derive(Clone)]
pub struct ClientHandle<const ASYNC: bool = false>(StopHandle);

impl<const ASYNC: bool> ClientHandle<ASYNC> {
    pub fn stop(&self) {
        self.0.stop();
    }

    /// Accumulate changes. Dropping the builder discards them.
    pub fn reconfigure(&self) -> Reconfigure<ASYNC> {
        Reconfigure {
            handle: self.0.clone(),
            changes: Vec::new(),
        }
    }
}

type Edit = Box<dyn Fn(&mut ClientBuilder) + Send>;

/// Changes are applied in order to the latest settings, including concurrent edits.
#[must_use]
pub struct Reconfigure<const ASYNC: bool = false> {
    handle: StopHandle,
    changes: Vec<Edit>,
}

impl<const ASYNC: bool> Reconfigure<ASYNC> {
    fn edit(mut self, change: impl Fn(&mut ClientBuilder) + Send + 'static) -> Self {
        self.changes.push(Box::new(change));
        self
    }

    pub fn direction(self, direction: Direction) -> Self {
        self.edit(move |b| b.root.direction = direction)
    }
    pub fn history(self, enabled: bool) -> Self {
        self.edit(move |b| b.root.history = Some(enabled))
    }
    /// Append a local exclusion without removing existing rules.
    pub fn ignore(self, rule: impl Into<IgnoreRule>) -> Self {
        let rule = rule.into();
        self.edit(move |b| b.root.ignore.push(rule.clone()))
    }
    /// Replace all user-specified exclusions, retaining mandatory exclusions.
    pub fn ignore_rules(self, rules: impl IntoIterator<Item = impl Into<IgnoreRule>>) -> Self {
        let rules: Vec<_> = rules.into_iter().map(Into::into).collect();
        self.edit(move |b| b.root.ignore = rules.clone())
    }
    pub fn endpoint(self, endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        self.edit(move |b| b.endpoint = endpoint.clone())
    }
    pub fn peer_key(self, key: [u8; 32]) -> Self {
        self.edit(move |b| b.remote_key = key)
    }
    pub fn identity(self, identity: Identity) -> Self {
        let identity = Arc::new(identity);
        self.edit(move |b| b.identity = identity.clone())
    }
    /// Change the synchronized directory. No files are moved between directories.
    pub fn local(self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.edit(move |b| b.root.local = path.clone())
    }
    pub fn root_name(self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.edit(move |b| b.name = name.clone())
    }
    /// Resume matching the remote root to the local root name.
    pub fn default_remote_root(self) -> Self {
        self.edit(|b| b.root.remote = None)
    }
    pub fn remote_root(self, name: impl Into<String>) -> Self {
        let name = name.into();
        self.edit(move |b| b.root.remote = Some(name.clone()))
    }
    /// Switch journal storage. Existing records remain in the old directory.
    pub fn journal_directory(self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.edit(move |b| b.journal_directory = Some(path.clone()))
    }
    pub fn default_journal_directory(self) -> Self {
        self.edit(|b| b.journal_directory = None)
    }
    pub fn on_event(self, callback: impl Fn(Event<'_>) + Send + Sync + 'static) -> Self {
        let events = Arc::new(Events::embedded(callback));
        self.edit(move |b| b.events = events.clone())
    }

    fn commit(self) -> Result<()> {
        let current = self.handle.0.upgrade().context("client was dropped")?;
        loop {
            // Validation may touch the filesystem. Keep stop() responsive and
            // rebase on a concurrent commit instead of overwriting its edits.
            let previous = current.lock().unwrap().clone();
            let old = &previous.runtime;
            let mut settings = previous.settings.clone();
            for edit in &self.changes {
                edit(&mut settings);
            }
            let next = settings.prepare()?;
            let mut guard = current.lock().unwrap();
            if !Arc::ptr_eq(&guard, &previous) {
                continue;
            }
            ensure!(!old.stopped.load(Ordering::Acquire), "sync has stopped");
            if !old
                .config
                .same_root(&next.runtime.config, &next.settings.name)
                || previous.settings.root.remote != next.settings.root.remote
                || old.identity.public() != next.runtime.identity.public()
                || old.journal_directory != next.runtime.journal_directory
                || !Arc::ptr_eq(&previous.settings.events, &next.settings.events)
            {
                old.stop();
                *guard = Arc::new(next);
            }
            return Ok(());
        }
    }
}

impl Reconfigure<false> {
    /// Commit locally and interrupt the old connection. Readiness is reported via [Event::Ready].
    pub fn apply(self) -> Result<()> {
        self.commit()
    }
}

impl Reconfigure<true> {
    /// Validate paths off the executor. Once submitted, cancellation does not undo a commit.
    pub async fn apply(self) -> Result<()> {
        let (send, receive) = tokio::sync::oneshot::channel();
        std::thread::Builder::new().spawn(move || {
            let _ = send.send(self.commit());
        })?;
        receive.await.context("reconfiguration worker exited")?
    }
}

/// Configuration for a single peer. Both directions are enabled by default.
#[must_use]
#[derive(Clone)]
pub struct ClientBuilder {
    identity: Arc<Identity>,
    endpoint: String,
    remote_key: [u8; 32],
    name: String,
    root: Root,
    journal_directory: Option<PathBuf>,
    events: Arc<Events>,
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
            identity: Arc::new(identity),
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
            events: Arc::new(Events::embedded(|_| {})),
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
        let current = self.current.lock().unwrap().clone();
        let slot = &current.runtime.roots[&current.settings.name];
        let result = Runtime::retry_busy(|| current.runtime.sync_once(&current.settings.events));
        slot.history.lock().unwrap().take();
        result?;
        let status = slot.status.lock().unwrap();
        Ok(SyncReport {
            conflicts: status.conflicts,
            blocker: status.blocker.clone(),
            skipped: status.skipped.clone(),
        })
    }

    /// Continue through local reconfiguration. The caller controls retries after disconnects.
    /// Stopping interrupts I/O and can return an error even after some changes were installed.
    pub fn sync_live(&mut self) -> Result<()> {
        loop {
            let current = self.current.lock().unwrap().clone();
            let settings = &current.settings;
            let dial = || {
                Runtime::retry_busy(|| {
                    current.runtime.dial(
                        &settings.name,
                        &settings.endpoint,
                        false,
                        &settings.events,
                    )
                })
            };
            let result = if settings.root.history_enabled() {
                let slot = &current.runtime.roots[&settings.name];
                let root = &current.runtime.config.roots[&settings.name];
                std::thread::scope(|scope| {
                    // Dropping the sender also releases the history worker on unwind.
                    let (done, running) = mpsc::channel::<()>();
                    scope.spawn(move || {
                        slot.capture_history(root, |delay| {
                            running.recv_timeout(delay) == Err(mpsc::RecvTimeoutError::Timeout)
                        })
                    });
                    let result = dial();
                    drop(done);
                    result
                })
            } else {
                dial()
            };
            // A replacement revokes the old session, but keeps this call alive.
            if Arc::ptr_eq(&current, &self.current.lock().unwrap()) {
                return result.map(|_| ());
            }
        }
    }

    pub fn handle(&self) -> ClientHandle {
        ClientHandle(self.stop_handle())
    }

    /// Obtain before moving this client to a worker thread.
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle(Arc::downgrade(&self.current))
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

    /// Continue through local reconfiguration until stopped or disconnected.
    pub async fn sync_live(&mut self) -> Result<()> {
        self.run(Client::sync_live).await
    }

    pub fn handle(&self) -> ClientHandle<true> {
        ClientHandle(self.stop.clone())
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

    /// Enable local history capture during synchronization.
    pub fn history(mut self, enabled: bool) -> Self {
        self.root.history = Some(enabled);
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
        self.events = Arc::new(Events::embedded(callback));
        self
    }

    /// Validate local paths, endpoint, key and policies without opening a connection.
    pub fn build(self) -> Result<Client> {
        Ok(Client {
            current: Arc::new(Mutex::new(Arc::new(self.prepare()?))),
        })
    }

    fn prepare(mut self) -> Result<Session> {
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
                    endpoint: Some(self.endpoint.clone()),
                    public_key: encode_public_key(self.remote_key),
                },
            )]),
            roots: BTreeMap::from([(self.name.clone(), self.root.clone())]),
        };
        config.validate(Path::new("."), None, true)?;
        self.root.local = config.roots[&self.name].local.clone();
        let mut runtime = Runtime::new(config, self.identity.clone(), None)?;
        if let Some(directory) = self.journal_directory {
            let directory = directory.canonicalize()?;
            ensure!(
                directory.is_dir()
                    && !directory.starts_with(&runtime.config.roots[&self.name].local),
                "journal directory must be a directory outside the synchronized root"
            );
            self.journal_directory = Some(directory.clone());
            runtime.journal_directory = Some(directory);
        }
        Ok(Session {
            runtime,
            settings: self,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn independent_edits_merge_and_revalidate_the_complete_configuration() -> Result<()> {
        let client = Client::builder(
            Identity::generate()?,
            "fileroach://localhost:4000",
            Identity::generate()?.public(),
            "original",
            ".",
        )
        .remote_root("server")
        .build()?;
        let handle = client.handle();
        let rename = handle
            .reconfigure()
            .root_name("renamed")
            .default_remote_root();
        let policy = handle.reconfigure().history(true).ignore("private");
        std::thread::scope(|scope| -> Result<()> {
            let worker = scope.spawn(|| rename.apply());
            policy.apply()?;
            worker.join().unwrap()
        })?;
        assert!(
            handle
                .reconfigure()
                .history(false)
                .remote_root("bad/name")
                .apply()
                .is_err()
        );
        let current = client.current.lock().unwrap().clone();
        let root = &current.runtime.config.roots["renamed"];
        assert_eq!(root.remote("renamed"), "renamed");
        assert!(root.history_enabled());
        assert_eq!(root.ignore, vec!["private".into(), "fileroach.toml".into()]);
        handle.reconfigure().history(true).apply()?;
        assert!(Arc::ptr_eq(&current, &client.current.lock().unwrap()));
        Ok(())
    }
}
