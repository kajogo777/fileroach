//! Typed requests for [Client::subscribe](crate::Client::subscribe).
//!
//! [LatestStatus] and [LiveEvents] attach immediately. Only [ConfirmedChanges]
//! waits for journal registration and requires acknowledgement.

use super::{StopHandle, WatchSubscription};
use crate::{EventSubscription, StatusSubscription, watch::Query};
use anyhow::Result;
use std::pin::Pin;

mod private {
    pub trait Sealed {}
}

/// Selects the return type of [subscribe](crate::Client::subscribe).
/// Implemented only by [LatestStatus], [LiveEvents] and [ConfirmedChanges].
pub trait SubscriptionSpec<Source = StopHandle>: private::Sealed {
    /// The reader, registration result or future for this request and source.
    type Output;

    #[doc(hidden)]
    fn attach(self, source: &Source) -> Self::Output;
}

/// Current sync state for a progress display or dashboard.
///
/// On an embedded client, returns `Result<StatusSubscription>` immediately. [StatusSubscription::changed]
/// yields the current [crate::SyncStatus] first, then the newest sampled state.
/// Readers share one snapshot and skip intermediate updates if they fall behind.
/// Follows live reconfiguration. No queue, replay or acknowledgement.
/// With the `service` feature, a `SyncService` returns `ServiceProgress` for all
/// roots. A `ServiceRoot` returns a blocking `StatusWatch` for one running peer.
///
/// ```no_run
/// # async fn progress(client: &fileroach::Client) -> anyhow::Result<()> {
/// use fileroach::subscription::LatestStatus;
/// let mut status = client.subscribe(LatestStatus)?;
/// while let Some(s) = status.changed().await {
///     println!("{} entries processed", s.entries_processed);
/// }
/// # Ok(())
/// # }
/// ```
///
/// Only confirmed batches can be acknowledged.
///
/// ```compile_fail,E0599
/// # async fn progress(client: &fileroach::Client) -> anyhow::Result<()> {
/// let status = client.subscribe(fileroach::subscription::LatestStatus)?;
/// status.ack("token").await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct LatestStatus;

impl private::Sealed for LatestStatus {}
impl SubscriptionSpec for LatestStatus {
    type Output = Result<StatusSubscription>;

    fn attach(self, handle: &StopHandle) -> Self::Output {
        let session = handle.session()?;
        Ok(session.runtime.roots[&session.settings.name].subscribe_status())
    }
}

/// Ordered, best-effort activity for logs and notifications.
///
/// Returns `Result<EventSubscription>` immediately. [EventSubscription::next]
/// yields an owned [crate::Event]. The bounded queue reports missed notifications
/// with [crate::Event::Gap]. Sync never waits for the reader. No replay or ack.
///
/// Registration fails if another event reader or an [on_event](crate::ClientBuilder::on_event)
/// callback is active. Status readers and durable cursors are independent.
/// A `SyncService` uses the same reader for all configured roots.
///
/// ```no_run
/// # async fn log(client: &fileroach::AsyncClient) -> anyhow::Result<()> {
/// use fileroach::subscription::LiveEvents;
/// let mut events = client.subscribe(LiveEvents)?;
/// while let Some(event) = events.next().await {
///     println!("{event:?}");
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct LiveEvents;

impl private::Sealed for LiveEvents {}
impl SubscriptionSpec for LiveEvents {
    type Output = Result<EventSubscription>;

    fn attach(self, handle: &StopHandle) -> Self::Output {
        handle.session()?.settings.events.subscribe()
    }
}

/// Confirmed net changes for an indexer or other resumable consumer.
///
/// With the `service` feature, `ServiceRoot::subscribe` blocks on registration
/// and returns `Result<ChangeWatch>`. Acknowledge via `SyncService::ack`.
///
/// On an embedded client, await registration under Tokio to get a [WatchSubscription]. Start after
/// a successful sync or alongside live sync. Registration waits for an authorized
/// journal. Each [consumer](Self::consumer) and path filter has its own cursor.
///
/// [WatchSubscription::next] yields a [crate::WatchBatch]. Edits between checkpoints
/// may be combined. Batches repeat until [acknowledged](WatchSubscription::ack),
/// even after restart. Subscribe again after reconfiguration to verify the scope.
///
/// ```no_run
/// # async fn index(handle: fileroach::ClientHandle) -> anyhow::Result<()> {
/// # fn process(_: &fileroach::WatchBatch) -> anyhow::Result<()> { Ok(()) }
/// use fileroach::subscription::ConfirmedChanges;
/// let request = ConfirmedChanges::new().path("reports/latest.csv").consumer("index");
/// let mut watch = handle.subscribe(request).await?;
/// let batch = watch.next().await?;
/// process(&batch)?;
/// watch.ack(&batch.token).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Default)]
#[must_use]
pub struct ConfirmedChanges(pub(crate) Query);

impl ConfirmedChanges {
    /// Follow the whole root from registration, or resume its existing cursor.
    pub fn new() -> Self {
        Self::default()
    }

    /// Select an exact root-relative path, initially including its confirmed version.
    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.0.path = Some(path.into());
        self
    }

    /// Name an independent reader of the same filter.
    pub fn consumer(mut self, name: impl Into<String>) -> Self {
        self.0.consumer = Some(name.into());
        self
    }

    /// Skip the initial version on first registration. Existing cursors always resume.
    pub fn from_now(mut self) -> Self {
        self.0.from_now = true;
        self
    }
}

impl private::Sealed for ConfirmedChanges {}
impl SubscriptionSpec for ConfirmedChanges {
    type Output = Pin<Box<dyn Future<Output = Result<WatchSubscription>> + Send>>;

    fn attach(self, handle: &StopHandle) -> Self::Output {
        Box::pin(WatchSubscription::register(handle, self.0))
    }
}
