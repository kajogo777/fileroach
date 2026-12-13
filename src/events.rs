use anyhow::Result;
use serde_json::Value;
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    thread,
};

type Callback = Box<dyn Fn(crate::Event<'_>) + Send + Sync>;

pub struct Events {
    pub callback: Option<Callback>,
    queued: Option<SyncSender<Value>>,
    dropped: Arc<AtomicUsize>,
    pub json: bool,
}

impl Events {
    pub fn new(json: bool, live: bool) -> Self {
        let dropped = Arc::new(AtomicUsize::new(0));
        let queued = (json && live).then(|| {
            let (sender, receiver) = sync_channel(128);
            let dropped = dropped.clone();
            thread::spawn(move || {
                let mut output = io::stdout().lock();
                for event in receiver {
                    let count = dropped.swap(0, Ordering::Relaxed);
                    let result = (|| -> Result<()> {
                        if count > 0 {
                            writeln!(
                                output,
                                "{}",
                                serde_json::json!({"type":"gap", "dropped":count})
                            )?;
                        }
                        writeln!(output, "{event}")?;
                        output.flush()?;
                        Ok(())
                    })();
                    if result.is_err() {
                        break;
                    }
                }
            });
            sender
        });
        Self {
            callback: None,
            queued,
            dropped,
            json,
        }
    }

    pub fn embedded(callback: impl Fn(crate::Event<'_>) + Send + Sync + 'static) -> Self {
        Self {
            callback: Some(Box::new(callback)),
            ..Self::new(false, false)
        }
    }

    pub fn write(&self, event: Value) -> Result<()> {
        if let Some(sender) = &self.queued {
            if matches!(sender.try_send(event), Err(TrySendError::Full(_))) {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            writeln!(io::stdout().lock(), "{event}")?;
        }
        Ok(())
    }

    pub fn flush_human(&self) -> Result<()> {
        if !self.json && self.callback.is_none() {
            io::stdout().flush()?;
        }
        Ok(())
    }
}
