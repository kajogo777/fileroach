use crate::{Change, Event, SyncStatus};
use anyhow::{Result, ensure};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, OnceLock},
    thread,
};
use tokio::sync::{mpsc, watch};

// Both CLI output and SDK callbacks run on a single consumer per subscription.
// A slow consumer may lose notifications, but never holds a producer lock.
const CAPACITY: usize = 2048;
// Path bursts leave room for checkpoint notifications and lifecycle transitions.
const BURST_LIMIT: usize = CAPACITY - 8;
const CHECKPOINT_LIMIT: usize = CAPACITY - 4;
enum Message {
    Event(Box<Event>),
    Gap(usize),
    Changes(String, Vec<Change>),
}

#[derive(Default)]
struct Pending {
    messages: VecDeque<Message>,
    // Bound the number of notifications, including paths inside batches.
    count: usize,
}

/// Latest sampled state. Slow readers skip intermediate updates without
/// accumulating work. Returned snapshots never hold a lock on the producer.
pub struct StatusSubscription(watch::Receiver<Arc<SyncStatus>>);

impl StatusSubscription {
    /// Wait for a snapshot, including the current one on first use.
    /// Returns None after the client is dropped.
    pub async fn changed(&mut self) -> Option<Arc<SyncStatus>> {
        self.0.changed().await.ok()?;
        Some(self.latest())
    }

    /// Read the current snapshot and mark it seen.
    pub fn latest(&mut self) -> Arc<SyncStatus> {
        self.0.borrow_and_update().clone()
    }

    /// Take an unseen snapshot immediately. Returns an error once the feed has closed and drained.
    pub fn try_changed(&mut self) -> Result<Option<Arc<SyncStatus>>, watch::error::RecvError> {
        match self.0.has_changed() {
            Ok(true) => Ok(Some(self.latest())),
            Ok(false) => Ok(None),
            Err(e) if !self.0.borrow().has_changed() => Err(e),
            Err(_) => Ok(Some(self.latest())),
        }
    }
}

#[derive(Default)]
pub(crate) struct StatusFeed(OnceLock<watch::Sender<Arc<SyncStatus>>>);

impl StatusFeed {
    pub fn subscribe(&self, snapshot: SyncStatus) -> StatusSubscription {
        let snapshot = Arc::new(snapshot);
        let tx = self.0.get_or_init(|| watch::Sender::new(snapshot.clone()));
        if tx.receiver_count() == 0 {
            tx.send_replace(snapshot);
        }
        let mut rx = tx.subscribe();
        rx.mark_changed();
        StatusSubscription(rx)
    }

    pub fn publish(&self, snapshot: impl FnOnce() -> SyncStatus) {
        if let Some(tx) = self.0.get()
            && tx.receiver_count() != 0
        {
            tx.send_replace(Arc::new(snapshot()));
        }
    }
}

struct Queue {
    pending: std::sync::Weak<Mutex<Pending>>,
    wake: mpsc::Sender<()>,
}

/// One ordered, bounded reader. Dropping it releases the subscription.
/// A slow reader receives [Event::Gap] when notifications are lost.
pub struct EventSubscription {
    wake: mpsc::Receiver<()>,
    pending: Arc<Mutex<Pending>>,
    batch: Option<(String, std::vec::IntoIter<Change>, usize)>,
}

impl EventSubscription {
    /// Wait for the next event. Drains queued messages before returning None
    /// when the client is dropped. Cancelling the wait loses no event.
    pub async fn next(&mut self) -> Option<Event> {
        loop {
            if let Some(event) = self.pop() {
                return Some(event);
            }
            self.wake.recv().await?;
        }
    }

    /// Consume this subscription on a separate worker. Join it after dropping the
    /// producer to drain output, or detach it without delaying synchronization.
    pub fn dispatch(
        mut self,
        mut consume: impl FnMut(Event) -> Result<()> + Send + 'static,
    ) -> thread::JoinHandle<Result<()>> {
        thread::spawn(move || {
            loop {
                while let Some(event) = self.pop() {
                    consume(event)?;
                }
                if self.wake.blocking_recv().is_none() {
                    return Ok(());
                }
            }
        })
    }

    fn pop(&mut self) -> Option<Event> {
        loop {
            if let Some((root, changes, charged)) = &mut self.batch {
                if let Some(change) = changes.next() {
                    return Some(Event::Change {
                        root: root.clone(),
                        change,
                    });
                }
                self.pending.lock().unwrap().count -= *charged;
                self.batch = None;
            }
            let message = {
                let mut pending = self.pending.lock().unwrap();
                let message = pending.messages.pop_front()?;
                pending.count -= 1;
                message
            };
            match message {
                Message::Event(event) => return Some(*event),
                Message::Gap(dropped) => return Some(Event::Gap { dropped }),
                Message::Changes(root, changes) => {
                    let charged = changes.len() - 1;
                    self.batch = Some((root, changes.into_iter(), charged));
                }
            }
        }
    }
}

impl Queue {
    fn push(&self, mut message: Message) {
        let Some(queue) = self.pending.upgrade() else {
            return;
        };
        let mut pending = queue.lock().unwrap();
        let wake = pending.messages.is_empty();
        let limit = match &message {
            Message::Changes(..) => BURST_LIMIT,
            Message::Event(e) if matches!(e.as_ref(), Event::Checkpoint { .. }) => CHECKPOINT_LIMIT,
            _ => CAPACITY,
        };
        let available = limit.saturating_sub(pending.count);
        let total = if let Message::Changes(_, changes) = &mut message {
            let count = changes.len();
            if available > 0 {
                changes.truncate(available);
                // Repeated conflicts can leave a nearly empty, oversized vector.
                if changes.capacity() > 2 * changes.len() {
                    changes.shrink_to_fit();
                }
            }
            count
        } else {
            1
        };
        let accepted = available.min(total);
        if accepted != 0 {
            pending.count += accepted;
            pending.messages.push_back(message);
        }
        let dropped = total - accepted;
        if dropped != 0 {
            if let Some(Message::Gap(n)) = pending.messages.back_mut() {
                *n += dropped;
            } else {
                pending.count += 1;
                pending.messages.push_back(Message::Gap(dropped));
            }
        }
        drop(pending);
        if wake {
            let _ = self.wake.try_send(());
        }
    }
}

#[derive(Default)]
pub(crate) struct Events {
    queue: OnceLock<Mutex<Queue>>,
}

impl Events {
    pub fn embedded(mut callback: impl FnMut(Event) + Send + 'static) -> Self {
        let events = Self::default();
        events
            .subscribe()
            .expect("fresh event source")
            .dispatch(move |event| {
                callback(event);
                Ok(())
            });
        events
    }

    pub(crate) fn subscribe(&self) -> Result<EventSubscription> {
        let (tx, wake) = mpsc::channel(1);
        let pending = Arc::new(Mutex::new(Pending::default()));
        let queue = Queue {
            pending: Arc::downgrade(&pending),
            wake: tx,
        };
        if let Err(queue) = self.queue.set(Mutex::new(queue)) {
            let mut current = self.queue.get().unwrap().lock().unwrap();
            ensure!(
                current.pending.strong_count() == 0,
                "an event reader or callback is already active"
            );
            *current = queue.into_inner().unwrap();
        }
        Ok(EventSubscription {
            pending,
            batch: None,
            wake,
        })
    }

    fn queue(&self) -> Option<std::sync::MutexGuard<'_, Queue>> {
        self.queue
            .get()
            .map(|q| q.lock().unwrap())
            .filter(|q| q.pending.strong_count() != 0)
    }

    pub(crate) fn subscribed(&self) -> bool {
        self.queue().is_some()
    }

    pub(crate) fn emit(&self, event: Event) {
        if let Some(queue) = self.queue() {
            queue.push(Message::Event(Box::new(event)));
        }
    }

    pub(crate) fn changes(&self, name: &str, changes: Vec<Change>) {
        if !changes.is_empty()
            && let Some(queue) = self.queue()
        {
            queue.push(Message::Changes(name.to_owned(), changes));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc::sync_channel, time::Duration};

    #[tokio::test(flavor = "current_thread")]
    async fn unread_progress_coalesces_independently_of_overflow_and_closes() {
        let feed = StatusFeed::default();
        feed.publish(|| panic!("no reader should need a snapshot"));
        let mut slow = feed.subscribe(Default::default());
        let mut fast = feed.subscribe(Default::default());
        let events = Events::default();
        let mut reader = events.subscribe().unwrap();
        let initial = slow.changed().await.unwrap();
        for i in 1..=10_000 {
            feed.publish(|| SyncStatus {
                entries_processed: i,
                ..Default::default()
            });
            events.emit(Event::Checkpoint {
                root: "test".into(),
                pending: true,
            });
            if i % 100 == 0 {
                assert_eq!(fast.changed().await.unwrap().entries_processed, i);
            }
        }
        assert_eq!(initial.entries_processed, 0);
        assert_eq!(slow.changed().await.unwrap().entries_processed, 10_000);
        assert!(slow.try_changed().unwrap().is_none());
        drop(feed);
        assert!(slow.changed().await.is_none());
        drop(events);
        for _ in 0..CHECKPOINT_LIMIT {
            assert!(matches!(
                reader.next().await,
                Some(Event::Checkpoint { .. })
            ));
        }
        assert!(
            matches!(reader.next().await, Some(Event::Gap { dropped }) if dropped == 10_000 - CHECKPOINT_LIMIT)
        );
        assert!(reader.next().await.is_none());
    }

    #[test]
    fn dropping_a_reader_releases_the_backlog_and_permits_resubscription() {
        let events = Events::default();
        let reader = events.subscribe().unwrap();
        let backlog = Arc::downgrade(&reader.pending);
        events.emit(Event::Ready(Default::default()));
        drop(reader);
        assert!(backlog.upgrade().is_none());
        assert!(!events.subscribed());
        let mut next = events.subscribe().unwrap();
        assert!(next.pop().is_none());
    }

    #[test]
    fn stalled_batch_keeps_its_budget_and_preserves_path_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (release, blocked) = sync_channel(1);
        let events = Events::embedded(move |event| {
            let first = matches!(&event, Event::Change { change, .. } if change.path == "0");
            tx.send(event).unwrap();
            if first {
                blocked.recv_timeout(Duration::from_secs(10)).unwrap();
            }
        });
        let changes = |range: std::ops::Range<usize>| {
            events.changes(
                "test",
                range
                    .map(|i| Change {
                        path: i.to_string(),
                        action: crate::Action::Send,
                        delete: false,
                        operation_id: None,
                        conflict: None,
                        before: None,
                        after: None,
                    })
                    .collect(),
            );
        };
        let next = || rx.recv_timeout(Duration::from_secs(2)).unwrap();
        changes(0..BURST_LIMIT);
        assert!(matches!(next(), Event::Change { change, .. } if change.path == "0"));
        // Only the item in the callback has left the queue budget.
        changes(BURST_LIMIT..BURST_LIMIT + 5);
        events.emit(Event::Checkpoint {
            root: "test".into(),
            pending: false,
        });
        release.send(()).unwrap();
        for i in 1..=BURST_LIMIT {
            assert!(matches!(next(), Event::Change { change, .. } if change.path == i.to_string()));
        }
        assert!(matches!(next(), Event::Gap { dropped: 4 }));
        assert!(matches!(next(), Event::Checkpoint { pending: false, .. }));
    }

    #[test]
    fn blocked_callback_does_not_block_producers_and_reports_gaps_in_order() {
        let (started, waiting) = sync_channel(1);
        let (release, blocked) = sync_channel(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let mut first = true;
        let events = Events::embedded(move |event| {
            if std::mem::take(&mut first) {
                started.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            tx.send(event).unwrap();
        });
        let send = || {
            events.emit(Event::Checkpoint {
                root: "test".into(),
                pending: false,
            })
        };
        send();
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..25_000 {
                        send();
                    }
                });
            }
        });
        assert_eq!(
            events
                .queue()
                .unwrap()
                .pending
                .upgrade()
                .unwrap()
                .lock()
                .unwrap()
                .count,
            CHECKPOINT_LIMIT + 1
        );
        events.emit(Event::Ready(Default::default()));
        release.send(()).unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for _ in 0..=CHECKPOINT_LIMIT {
            assert!(matches!(next(), Event::Checkpoint { .. }));
        }
        assert!(matches!(next(), Event::Gap {dropped} if dropped == 100_000 - CHECKPOINT_LIMIT));
        assert!(matches!(next(), Event::Ready(_)));
        send();
        assert!(matches!(next(), Event::Checkpoint { .. }));
        drop(events);
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
    }
}
