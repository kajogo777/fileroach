//! Configured, multi-root synchronization and local service control (feature `service`).
//! The application owns process signals and rendering. The service owns peer
//! admission, reconnection, config reloads, journal cursors and subscriptions.
//!
//! Subscribe before starting a blocking sync. Both workers consume the same
//! feeds as the CLI. Joining after a one-shot run drains the last updates.
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! use fileroach::{service::SyncService, subscription::{LatestStatus, LiveEvents}};
//! use std::time::Duration;
//!
//! let service = SyncService::new("/srv/sync/fileroach.toml", true);
//! let log = service.subscribe(LiveEvents)?.dispatch(|event| {
//!     println!("{event:?}");
//!     Ok(())
//! });
//! let display = service.subscribe(LatestStatus).sample(Duration::from_millis(250), |s| {
//!     eprintln!("{} {:?}", s.root, s.phase);
//!     Ok(())
//! });
//! let conflicts = service.sync_once()?;
//! log.join().unwrap()?;
//! display.join().unwrap()?;
//! # Ok(())
//! # }
//! ```
//!
//! For a long-running peer, obtain [SyncService::shutdown_handle] before calling
//! [SyncService::sync_live]. Another process can resume a CLI watch by selecting
//! the same root, path and consumer. Registration and reads block on the service.
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! use fileroach::{service::SyncService, subscription::ConfirmedChanges};
//! let service = SyncService::new("/srv/sync/fileroach.toml", true);
//! let root = service.root("project")?;
//! let mut watch = root.subscribe(ConfirmedChanges::new().consumer("index"))?;
//! let batch = watch.recv()?;
//! for change in batch.changes { println!("{}", change.path); }
//! service.ack(&batch.token)?;
//! # Ok(())
//! # }
//! ```

use super::{Config, MAX_HANDSHAKES, Root, Runtime, Slot};
use crate::{
    EventSubscription, Identity, StatusSubscription, SubscriptionSpec, SyncStatus,
    events::Events,
    subscription::{LatestStatus, LiveEvents},
};
use anyhow::Result;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

mod operations;
mod remote;

pub use crate::control::{
    ConflictItem, ConflictKey, ConflictPage, ConflictPreview, Durability, LiveDiff, RootChange,
    RootState, RootStatus, ServiceStatus, Side,
};
pub use crate::policy::{Report as PolicyReport, Verdict};
pub use operations::{Diff, LocalDiff};
pub use remote::{ChangeWatch, FlushOutcome, ServiceRoot, StatusWatch};

/// A configured peer with one or more local roots. Subscribe before starting
/// the service. A separate process can use [Self::root] to follow a running peer.
pub struct SyncService {
    pub(super) path: PathBuf,
    pub(super) explicit: bool,
    pub(super) events: Arc<Events>,
    progress: Mutex<Vec<ProgressSender>>,
    draining: Arc<AtomicBool>,
}

/// Thread-safe graceful shutdown. The first request starts a final flush.
#[derive(Clone)]
pub struct ShutdownHandle(Arc<AtomicBool>);

impl ShutdownHandle {
    /// Returns true for the first request and false if already shutting down.
    pub fn shutdown(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
}

impl SyncService {
    /// Target a config file. Pass true only for an explicitly selected file
    /// allowed to reference roots outside its directory. Validation occurs on use.
    pub fn new(path: impl AsRef<Path>, explicit: bool) -> Self {
        Self {
            path: path.as_ref().to_owned(),
            explicit,
            events: Default::default(),
            progress: Default::default(),
            draining: Default::default(),
        }
    }

    pub fn shutdown_handle(&self) -> ShutdownHandle {
        ShutdownHandle(self.draining.clone())
    }

    /// Follow [LiveEvents] across all roots or sample [LatestStatus] per root.
    /// For [crate::subscription::ConfirmedChanges] select a [Self::root] first.
    pub fn subscribe<S: SubscriptionSpec<Self>>(&self, request: S) -> S::Output {
        request.attach(self)
    }

    fn config(&self) -> Result<Config> {
        Config::load(&self.path, self.explicit)
    }

    fn runtime(&self) -> Result<Arc<Runtime>> {
        let mut runtime = Runtime::new(self.config()?, Arc::new(Identity::for_session()?), None)?;
        runtime.draining = self.draining.clone();
        self.attach_roots(&runtime);
        Ok(Arc::new(runtime))
    }

    /// Reconcile all configured roots and return whether any conflicts remain.
    pub fn sync_once(self) -> Result<bool> {
        let runtime = self.runtime()?;
        super::with_policy_watch(&self.path, &runtime, || runtime.sync_once(&self.events))
    }

    /// Serve, dial and reload until [ShutdownHandle::shutdown] or a fatal error.
    pub fn sync_live(self) -> Result<()> {
        let runtime = self.runtime()?;
        super::validate_live(&runtime.config)?;
        super::check_policy(&self.path, &mut runtime.config.source.clone())?;
        super::sync_live(self, runtime)
    }

    // Replace the root set as a unit. A stalled display retains at most one set
    // of readers, regardless of how often the configuration changes.
    pub(super) fn attach_roots(&self, runtime: &Runtime) {
        self.progress.lock().unwrap().retain(|sender| {
            let Some(readers) = sender.roots.upgrade() else {
                return false;
            };
            let mut roots = readers.lock().unwrap();
            *roots = runtime
                .roots
                .values()
                .map(|slot| slot.subscribe_status())
                .collect();
            !matches!(
                sender.wake.try_send(()),
                Err(mpsc::TrySendError::Disconnected(_))
            )
        });
    }
}

impl SubscriptionSpec<SyncService> for LiveEvents {
    type Output = Result<EventSubscription>;
    fn attach(self, service: &SyncService) -> Self::Output {
        service.events.subscribe()
    }
}

type Readers = Arc<Mutex<Vec<StatusSubscription>>>;
struct ProgressSender {
    roots: std::sync::Weak<Mutex<Vec<StatusSubscription>>>,
    wake: mpsc::SyncSender<()>,
}

/// A sampled [LatestStatus] reader for every configured root, including roots
/// added by a reload. Each root coalesces independently.
pub struct ServiceProgress {
    roots: Readers,
    wake: mpsc::Receiver<()>,
}

impl SubscriptionSpec<SyncService> for LatestStatus {
    type Output = ServiceProgress;
    fn attach(self, service: &SyncService) -> Self::Output {
        let (wake, rx) = mpsc::sync_channel(1);
        let roots = Readers::default();
        service.progress.lock().unwrap().push(ProgressSender {
            roots: Arc::downgrade(&roots),
            wake,
        });
        ServiceProgress { roots, wake: rx }
    }
}

impl ServiceProgress {
    /// Sample changed roots on one worker. Closing the service delivers the
    /// final snapshots immediately, even for a sync shorter than the interval.
    pub fn sample(
        self,
        interval: Duration,
        mut consume: impl FnMut(&SyncStatus) -> Result<()> + Send + 'static,
    ) -> thread::JoinHandle<Result<()>> {
        thread::spawn(move || {
            let mut updates = Vec::new();
            loop {
                let closed = matches!(
                    self.wake.recv_timeout(interval),
                    Err(mpsc::RecvTimeoutError::Disconnected)
                );
                for reader in self.roots.lock().unwrap().iter_mut() {
                    if let Ok(Some(s)) = reader.try_changed() {
                        updates.push(s);
                    }
                }
                for update in updates.drain(..) {
                    consume(&update)?;
                }
                if closed {
                    return Ok(());
                }
            }
        })
    }
}

// Bound outstanding offers per peer, including reconnects across reloads.
// The permit ends at authorization, before a long-lived sync session begins.
#[derive(Default)]
pub(super) struct Admissions {
    active: Mutex<usize>,
    ready: Condvar,
}

pub(super) struct Permit<'a>(&'a Admissions);

impl Admissions {
    pub(super) fn acquire(&self) -> Permit<'_> {
        let active = self.active.lock().unwrap();
        *self
            .ready
            .wait_while(active, |n| *n >= MAX_HANDSHAKES)
            .unwrap() += 1;
        Permit(self)
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.active.lock().unwrap() -= 1;
        self.0.ready.notify_one();
    }
}

struct HistoryJob {
    slot: Arc<Slot>,
    root: Root,
    due: Instant,
    busy: u8,
}

// One outstanding job per live history root, including across config reloads.
// Remove a job while polling so another worker can never run it concurrently.
#[derive(Default)]
struct HistoryQueue {
    jobs: Vec<HistoryJob>,
    workers: usize,
}

#[derive(Default)]
pub(super) struct HistoryWorkers {
    queue: Mutex<HistoryQueue>,
    wake: Condvar,
}

impl HistoryWorkers {
    pub(super) fn wake(&self) {
        // A worker checking a retired slot must enter wait before notification.
        let _queue = self.queue.lock().unwrap();
        self.wake.notify_all();
    }

    pub(super) fn schedule<'s>(
        &'s self,
        scope: &'s thread::Scope<'s, '_>,
        slot: Arc<Slot>,
        root: Root,
    ) {
        let mut queue = self.queue.lock().unwrap();
        queue.jobs.push(HistoryJob {
            slot,
            root,
            due: Instant::now(),
            busy: 0,
        });
        if queue.workers < 8 {
            queue.workers += 1;
            scope.spawn(|| self.run());
        }
        self.wake.notify_one();
    }

    fn run(&self) {
        let mut queue = self.queue.lock().unwrap();
        loop {
            let Some((index, job)) = queue
                .jobs
                .iter()
                .enumerate()
                .min_by_key(|(_, j)| (!j.slot.stopped.load(Ordering::Acquire), j.due))
            else {
                queue.workers -= 1;
                return;
            };
            let stopped = job.slot.stopped.load(Ordering::Acquire);
            if !stopped && let Some(delay) = job.due.checked_duration_since(Instant::now()) {
                queue = self.wake.wait_timeout(queue, delay).unwrap().0;
                continue;
            }
            let mut job = queue.jobs.swap_remove(index);
            drop(queue);
            if stopped {
                job.slot.finish_history();
                queue = self.queue.lock().unwrap();
            } else {
                let delay = job.slot.poll_history(&job.root, &mut job.busy);
                job.due = Instant::now() + delay;
                queue = self.queue.lock().unwrap();
                queue.jobs.push(job);
                self.wake.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_only_blocks_the_full_peer_until_a_permit_drops() {
        let peer = Admissions::default();
        let mut held = (0..MAX_HANDSHAKES)
            .map(|_| peer.acquire())
            .collect::<Vec<_>>();
        let (tx, done) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let _permit = peer.acquire();
                tx.send(()).unwrap();
            });
            let other = Admissions::default();
            let _independent = other.acquire();
            assert_eq!(
                done.recv_timeout(Duration::from_millis(30)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            held.pop();
            done.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        drop(held);
        assert_eq!(*peer.active.lock().unwrap(), 0);
    }
}
