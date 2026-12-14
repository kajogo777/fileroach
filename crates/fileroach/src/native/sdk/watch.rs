//! Checkpoint-backed observation shares the CLI's cursor and acknowledgement format.
use super::{Session, StopHandle};
use crate::{WatchBatch, WatchRead, watch::Query};
use anyhow::{Context, Result, ensure};
use std::sync::{Arc, Weak, atomic::Ordering};
use tokio::sync::watch;

/// A durable cursor opened by [crate::subscription::ConfirmedChanges].
/// [Self::next] replays unacknowledged batches, including across restarts.
/// Dropping the reader leaves its cursor intact. Use [Self::forget] to discard it.
pub struct WatchSubscription {
    session: Weak<Session>,
    query: Query,
    signal: watch::Receiver<()>,
}

impl WatchSubscription {
    pub(super) fn register(
        handle: &StopHandle,
        mut query: Query,
    ) -> impl Future<Output = Result<Self>> + Send + 'static {
        // Bind at subscribe time. A reconfiguration before the first poll must
        // never redirect an outstanding request to a different replica.
        let scope = handle.session().map(|session| {
            query.root = session.settings.name.clone();
            let signal = session.runtime.roots[&query.root].watch.subscribe();
            Self {
                session: Arc::downgrade(&session),
                query,
                signal,
            }
        });
        async move {
            let mut reader = scope?;
            let WatchRead::Registered(id) = reader.read().await? else {
                unreachable!()
            };
            reader.query.cursor = Some(id);
            Ok(reader)
        }
    }

    // No disk work runs on the async executor or under the sync worker's locks.
    async fn journal<T: Send + 'static>(
        &self,
        op: impl FnOnce(&Query, &crate::WatchSource, &std::path::Path) -> Result<T> + Send + 'static,
    ) -> Result<Option<T>> {
        let weak = self.session.clone();
        let query = self.query.clone();
        tokio::runtime::Handle::try_current()
            .context("journal watches require a Tokio runtime")?
            .spawn_blocking(move || {
                let session = weak.upgrade().context("client dropped or reconfigured")?;
                let runtime = &session.runtime;
                let slot = &runtime.roots[&query.root];
                ensure!(
                    !slot.stopped.load(Ordering::Acquire),
                    "watch stopped or reconfigured"
                );
                runtime.restore_watch(&query.root, slot)?;
                let source = slot.watch.source.lock().unwrap().clone();
                let Some(source) = source else {
                    return Ok(None);
                };
                let result = op(&query, &source, &session.settings.root.local)?;
                Ok(Some(result))
            })
            .await?
    }

    async fn read(&mut self) -> Result<WatchRead> {
        loop {
            // Arm before the read so a racing checkpoint cannot be missed.
            self.signal.borrow_and_update();
            if let Some(delivery) = self.journal(Query::read).await?.flatten() {
                return Ok(delivery);
            }
            self.signal
                .changed()
                .await
                .context("client dropped or reconfigured")?;
        }
    }

    /// Wait for a batch. Without an acknowledgement the same batch is returned again.
    pub async fn next(&mut self) -> Result<WatchBatch> {
        let WatchRead::Batch(batch) = self.read().await? else {
            unreachable!()
        };
        Ok(batch)
    }

    /// Advance this cursor after processing the batch. Repeating an ack is safe.
    pub async fn ack(&self, token: &str) -> Result<()> {
        ensure!(
            token.split_once('.').map(|(id, _)| id) == self.query.cursor.as_deref(),
            "token belongs to a different watch"
        );
        let token = token.to_owned();
        self.modify(move |_, source| {
            ensure!(source.ack(&token)?, "unknown watch token");
            Ok(())
        })
        .await
    }

    /// Delete this cursor and discard any pending deliveries.
    pub async fn forget(self) -> Result<()> {
        self.modify(|q, source| {
            source.forget(
                &q.root,
                q.path.as_deref(),
                q.consumer.as_deref(),
                q.cursor.as_deref(),
            )
        })
        .await
    }

    async fn modify(
        &self,
        op: impl FnOnce(&Query, &crate::WatchSource) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.journal(move |q, source, dir| {
            ensure!(source.matches_root(dir)?, "root replica changed");
            op(q, source)
        })
        .await?
        .context("journal unavailable")?;
        if let Some(session) = self.session.upgrade() {
            session.runtime.roots[&self.query.root].watch.wake();
        }
        Ok(())
    }
}
