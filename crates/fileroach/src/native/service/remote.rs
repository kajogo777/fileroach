//! Blocking subscriptions over the running service's local control socket.
use super::{ServiceStatus, SyncService};
use crate::{
    SubscriptionSpec, WatchBatch,
    control::{self, Durability, Reply, Request},
    subscription::{ConfirmedChanges, LatestStatus},
    watch::{Query, status_key},
};
use anyhow::{Context, Result, bail};
use std::{io, path::PathBuf, thread, time::Duration};

/// A selected root of a local service. Readers reconnect after service restarts.
pub struct ServiceRoot {
    path: PathBuf,
    explicit: bool,
    name: String,
}

/// Result of a flush request. Conflicts require user review before the root can settle.
pub enum FlushOutcome {
    /// One or more roots reached their barrier through an offline inbox.
    Inbox {
        roots: Vec<String>,
        checkpoints: std::collections::BTreeMap<String, u64>,
        skipped: std::collections::BTreeMap<String, crate::SkippedEntries>,
    },
    Confirmed(std::collections::BTreeMap<String, crate::SkippedEntries>),
    Conflicts(String),
}

impl SyncService {
    /// Wait for a durable checkpoint for one root or all configured roots.
    pub fn flush(&self, root: Option<&str>, timeout: Option<Duration>) -> Result<FlushOutcome> {
        Self::barrier(control::request_flush(
            &self.path,
            root.map(str::to_owned),
            timeout,
        )?)
    }

    /// Reconcile incoming changes through the live peer or its latest published delivery.
    pub fn drain(&self, root: Option<&str>, timeout: Option<Duration>) -> Result<FlushOutcome> {
        Self::barrier(control::request_barrier(
            &self.path,
            Request::Drain {
                root: root.map(str::to_owned),
            },
            timeout,
        )?)
    }

    fn barrier(reply: Reply) -> Result<FlushOutcome> {
        match reply {
            Reply::InboxBarrier {
                inbox,
                skipped,
                checkpoints,
                ..
            } => Ok(FlushOutcome::Inbox {
                roots: inbox,
                checkpoints,
                skipped,
            }),
            Reply::Flushed { skipped } => Ok(FlushOutcome::Confirmed(skipped)),
            Reply::Error {
                message,
                conflicts: true,
            } => Ok(FlushOutcome::Conflicts(message)),
            Reply::Error { message, .. } => bail!("{message}"),
            _ => bail!("expected flush confirmation"),
        }
    }

    /// Select a root for cross-process status or checkpoint subscriptions.
    pub fn root(&self, name: &str) -> Result<ServiceRoot> {
        self.config()?.select(Some(name))?;
        Ok(ServiceRoot {
            path: self.path.clone(),
            explicit: self.explicit,
            name: name.into(),
        })
    }

    /// Query the running service, falling back to local state when inactive.
    pub fn status(&self, root: Option<&str>) -> Result<ServiceStatus> {
        match self.query(&Request::Status {
            root: root.map(str::to_owned),
        })? {
            Some(reply) => status(reply),
            None => self.config()?.offline_status(root, false),
        }
    }

    /// Acknowledge a delivered batch, including one received in a different process.
    pub fn ack(&self, token: &str) -> Result<()> {
        acknowledged(control::request(
            &self.path,
            &Request::Ack {
                token: token.to_owned(),
            },
        )?)
    }
}

fn status(reply: Reply) -> Result<ServiceStatus> {
    match reply {
        Reply::Status(s) => Ok(s),
        Reply::Error { message, .. } => bail!("{message}"),
        _ => bail!("expected service status"),
    }
}

fn acknowledged(reply: Reply) -> Result<()> {
    match reply {
        Reply::Acknowledged => Ok(()),
        Reply::Error { message, .. } => bail!("{message}"),
        _ => bail!("expected acknowledgement"),
    }
}

impl ServiceRoot {
    /// [LatestStatus] follows connectivity and meaningful state transitions.
    /// [ConfirmedChanges] blocks until the journal has registered the cursor.
    pub fn subscribe<S: SubscriptionSpec<Self>>(&self, request: S) -> S::Output {
        request.attach(self)
    }

    /// Discard the cursor for this filter without first registering a new one.
    pub fn forget(&self, request: ConfirmedChanges) -> Result<()> {
        let mut query = request.0;
        query.forget = true;
        acknowledged(self.watch(query).receive()?)
    }

    fn watch(&self, mut query: Query) -> Watch {
        query.root = self.name.clone();
        Watch {
            path: self.path.clone(),
            explicit: self.explicit,
            query,
            unconfirmed: false,
        }
    }
}

struct Watch {
    path: PathBuf,
    explicit: bool,
    query: Query,
    unconfirmed: bool,
}

impl Watch {
    fn receive(&mut self) -> Result<Reply> {
        let mut delay = Duration::from_millis(100);
        let mut offline = false;
        loop {
            let request = Request::Watch(self.query.clone());
            match control::request_with_timeout(&self.path, &request, None) {
                Ok(Reply::Error { message, .. }) => bail!("{message}"),
                Ok(reply) => return Ok(reply),
                Err(e)
                    if e.is::<control::NoSession>()
                        || e.downcast_ref::<io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::BrokenPipe
                            )
                        }) =>
                {
                    if self.query.status && !offline {
                        offline = true;
                        let config = super::Config::load(&self.path, self.explicit)?;
                        let snapshot =
                            config.offline_status(Some(&self.query.root), self.unconfirmed)?;
                        let root = &snapshot.roots[&self.query.root];
                        if self.query.seen.as_ref() != Some(&status_key(root)?) {
                            return Ok(Reply::Status(snapshot));
                        }
                    }
                    thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(2));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// A blocking reader of a single root's detailed service status.
pub struct StatusWatch(Watch);

impl SubscriptionSpec<ServiceRoot> for LatestStatus {
    type Output = StatusWatch;
    fn attach(self, root: &ServiceRoot) -> Self::Output {
        StatusWatch(root.watch(Query {
            status: true,
            ..Default::default()
        }))
    }
}

impl StatusWatch {
    /// Return the current status first, then wait for a transition, including loss of the service.
    pub fn recv(&mut self) -> Result<ServiceStatus> {
        let snapshot = status(self.0.receive()?)?;
        let root = snapshot
            .roots
            .get(&self.0.query.root)
            .context("missing watch root status")?;
        self.0.query.seen = Some(status_key(root)?);
        self.0.unconfirmed = root.durability == Durability::Unconfirmed;
        Ok(snapshot)
    }
}

/// A durable, blocking reader for a configured service root.
pub struct ChangeWatch(Watch);

impl SubscriptionSpec<ServiceRoot> for ConfirmedChanges {
    type Output = Result<ChangeWatch>;
    fn attach(self, root: &ServiceRoot) -> Self::Output {
        let mut watch = root.watch(self.0);
        let Reply::WatchReady { cursor } = watch.receive()? else {
            bail!("expected watch registration")
        };
        watch.query.cursor = Some(cursor);
        Ok(ChangeWatch(watch))
    }
}

impl ChangeWatch {
    /// Wait for a distinct batch. Call [SyncService::ack] after processing.
    /// Reopening the same subscription replays an unacknowledged batch.
    pub fn recv(&mut self) -> Result<WatchBatch> {
        let Reply::WatchBatch { batch } = self.0.receive()? else {
            bail!("expected a watch batch")
        };
        self.0.query.seen = Some(batch.token.clone());
        Ok(batch)
    }
}
