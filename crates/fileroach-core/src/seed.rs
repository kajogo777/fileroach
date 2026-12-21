use super::{Action, Change, Direction, Entry, Operation, Snapshot, SyncSession, random_id};
use anyhow::{Result, anyhow};
use std::io::{BufRead, Write};

pub(crate) struct SeedChange {
    path: String,
    id: String,
    file: Snapshot,
}

impl SeedChange {
    pub fn into_change(self) -> Change {
        Change {
            path: self.path,
            action: Action::Send,
            delete: false,
            conflict: None,
            operation_id: Some(self.id),
            before: None,
            after: Some(Entry::File(self.file)),
        }
    }
}

impl<R: BufRead, W: Write> SyncSession<R, W> {
    pub(crate) fn try_seed_empty_peer(
        &mut self,
        dry_run: bool,
        verify: bool,
    ) -> Result<(bool, Vec<SeedChange>)> {
        if !self.initial
            || dry_run
            || verify
            || matches!(self.direction, Direction::Receive)
            || !self.baseline.files.is_empty()
            || !self.baseline.pending.is_empty()
            || !self.baseline.retry.is_empty()
        {
            return Ok((false, Vec::new()));
        }
        self.peer.scan(false, false)?;
        if !self.peer.manifest.is_empty() {
            return Ok((true, Vec::new()));
        }

        let scanner = self.local.seed_scanner()?;
        let install_generation = self.install_generation()?;
        let batch_files = self.batch_files;
        let file_limit = if self.peer.large_seed_files {
            crate::protocol::MAX_SEED_FILE
        } else {
            crate::protocol::MAX_SMALL_FILE
        };
        let mut confirmed = Vec::new();
        let mut changes = Vec::new();
        let scanned = std::thread::scope(|scope| {
            // At most two batches are on the wire and one scanned batch is
            // queued for its next turn. The channel only holds snapshots.
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let scan = std::thread::Builder::new()
                .spawn_scoped(scope, move || scanner.walk(batch_files, file_limit, sender))?;
            let mut batches = receiver.into_iter();
            let transfer = (|| -> Result<()> {
                while let Some(first) = batches.next() {
                    self.local.report_activity("transferring", 0);
                    let split = first.len();
                    let operations = first
                        .into_iter()
                        .chain(batches.next().into_iter().flatten())
                        .map(|(path, file)| {
                            Ok(Operation {
                                id: random_id()?,
                                streaming: false,
                                resume_resolution: false,
                                install_generation,
                                root: self.local.id.clone(),
                                path,
                                action: Action::Send,
                                before: None,
                                after: Some(Entry::File(file)),
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    self.local.report_activity("transferring", 0);
                    let (first, next) = operations.split_at(split);
                    let journal = &mut self.journal;
                    let baseline = &mut self.baseline;
                    let generation = self.peer.generation;
                    let prior = std::mem::take(&mut confirmed);
                    let prepare = |journal: &mut super::Journal, baseline: &mut super::Baseline| {
                        if prior.is_empty() {
                            journal.prepare(baseline, &operations)
                        } else {
                            journal.roll_seed(baseline, prior, generation, &operations)
                        }
                    };
                    if next.is_empty() {
                        prepare(journal, baseline)?;
                        if let Err(error) = self.peer.put(first, &self.local) {
                            if error.is::<crate::protocol::UploadNotStarted>() {
                                journal.finish(baseline, std::iter::empty(), first, None)?;
                            }
                            return Err(error);
                        }
                    } else if !self.peer.staged_seed {
                        prepare(journal, baseline)?;
                        self.peer.send_seed_pair(first, next, &self.local)?;
                        self.peer.upload_ack()?;
                    } else {
                        // The first batch can enter private staging during the
                        // journal commit. Only the install frame permits publication.
                        let staged = std::thread::scope(|scope| {
                            let prepared = std::thread::Builder::new()
                                .spawn_scoped(scope, || prepare(journal, baseline))?;
                            let staged = self.peer.stage_seed_pair(first, &self.local);
                            prepared
                                .join()
                                .map_err(|_| anyhow!("seed journal worker panicked"))??;
                            Ok::<_, anyhow::Error>(staged)
                        })?;
                        if let Err(error) = staged {
                            journal.finish(baseline, std::iter::empty(), &operations, None)?;
                            return Err(error);
                        }
                        crate::crash_at("sender.before_seed_install");
                        self.peer.install_seed_pair(next, &self.local)?;
                        self.peer.upload_ack()?;
                    }
                    self.record_seed(first, &mut confirmed, &mut changes)?;
                    #[cfg(feature = "fault-injection")]
                    crate::pause_at("seed_progress")?;
                    if !next.is_empty() {
                        self.peer.upload_ack()?;
                        self.record_seed(next, &mut confirmed, &mut changes)?;
                    }
                }
                Ok(())
            })();
            drop(batches);
            let scan = scan.join().map_err(|_| anyhow!("seed scanner panicked"))?;
            transfer?;
            scan
        });

        let scan = match scanned {
            Ok(scan) => scan,
            Err(error) => {
                self.journal
                    .finish(&mut self.baseline, confirmed, &[], None)?;
                return Err(error);
            }
        };
        if !confirmed.is_empty() {
            self.local.advance()?;
            self.journal.finish(
                &mut self.baseline,
                confirmed,
                &[],
                Some(self.peer.generation),
            )?;
        }
        self.local.complete_seed_scan(scan);
        Ok((true, changes))
    }

    fn record_seed(
        &mut self,
        operations: &[Operation],
        confirmed: &mut Vec<(String, Option<Entry>)>,
        changes: &mut Vec<SeedChange>,
    ) -> Result<()> {
        for operation in operations {
            self.update_after_apply(operation)?;
            confirmed.push((operation.path.clone(), operation.after.clone()));
            changes.push(SeedChange {
                path: operation.path.clone(),
                id: operation.id.clone(),
                file: super::operation_file(operation).clone(),
            });
        }
        Ok(())
    }
}
