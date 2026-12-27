use crate::IgnoreRule;
use crate::{
    Action, Change, Direction, PairedWorkspace,
    delta::{self, Content, Signature},
    journal::{Journal, Operation},
    observer,
    workspace::{
        BatchEvidence, Entry, Incoming, Installed, Manifest, Patch, Receipt, RecoveryReceipt,
        Snapshot, Workspace, valid_id, valid_path,
    },
};
use crate::{ChangeOrigin, journal::CheckpointEntry};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::{self, BufRead, BufReader, BufWriter, Read, Write},
    os::fd::{AsFd, BorrowedFd},
    path::Path,
    time::{Duration, Instant},
};

const VERSION: u8 = 19;
pub(crate) const MAX_BATCH_BYTES: u64 = 4 * 1024 * 1024;
pub(crate) const MAX_BATCH_FILES: usize = 128;
pub(crate) const MAX_SEED_FILES: usize = 256;
pub(crate) const MAX_METADATA_BATCH: usize = 64;
pub(crate) const MAX_SMALL_FILE: u64 = 64 * 1024;
// Larger files retain delta transfer. A batch still has a 4 MiB total budget.
const MAX_LIVE_FILE: u64 = delta::THRESHOLD - 1;
pub(crate) const MAX_SEED_FILE: u64 = 1024 * 1024;
pub(crate) const STREAM_CHUNK: u64 = 64 * 1024;
const DOWNLOAD_CHUNK: u64 = 48 * 1024;
const DOWNLOAD_WINDOW: usize = 3;
const MAX_DOWNLOAD_WINDOW: usize = 20;
const DOWNLOAD_DRAIN_BUDGET: Duration = Duration::from_millis(80);
const DOWNLOAD_INTERACTIVE_CHUNK: u64 = 16 * 1024;
const DOWNLOAD_INTERACTIVE_WINDOW: Duration = Duration::from_millis(500);
const DOWNLOAD_FOREGROUND_PAUSE: Duration = Duration::from_millis(170);
const DOWNLOAD_PROGRESS_INTERVAL: Duration = Duration::from_millis(400);
const MAX_SCAN_PAGE: usize = 128;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_CHANGE_REPORT: usize = 32;
pub(super) const MAX_MANIFEST_ENTRIES: usize = 1_000_000;
pub(super) const MAX_MANIFEST_BYTES: usize = 256 * 1024 * 1024;
const UPLOAD_BUFFER: usize = 64 * 1024;

#[derive(Deserialize, Serialize)]
struct Origin {
    replica: String,
    generation: u64,
}

#[derive(Debug)]
pub(crate) struct UploadNotStarted;

impl std::fmt::Display for UploadNotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("upload source could not be prepared")
    }
}

// Grants contain bearer URLs. Clear owned JSON strings on every exit,
// including failed writes or a reply that arrives in the wrong phase.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
struct PrivateValue(serde_json::Value);
impl PrivateValue {
    fn take(mut self) -> serde_json::Value {
        self.0.take()
    }
}
impl Drop for PrivateValue {
    fn drop(&mut self) {
        fn clear(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::String(s) => zeroize::Zeroize::zeroize(s),
                serde_json::Value::Array(items) => items.iter_mut().for_each(clear),
                serde_json::Value::Object(map) => map.values_mut().for_each(clear),
                _ => {}
            }
        }
        clear(&mut self.0);
    }
}

#[derive(Deserialize, Serialize)]
enum Request {
    Hello {
        version: u8,
        ignore: Vec<IgnoreRule>,
        root: Option<String>,
        #[serde(default)]
        origin: Option<Origin>,
    },
    Scan {
        verify: bool,
    },
    Get {
        #[serde(default)]
        transfer: bool,
        path: String,
        file: Snapshot,
        before: Option<Snapshot>,
        signatures: Vec<Signature>,
    },
    GetBatch(Vec<Download>),
    Basis {
        path: String,
        file: Snapshot,
    },
    SampledBasis {
        path: String,
        file: Snapshot,
        samples: [delta::BasisSample; delta::BASIS_SAMPLES],
    },
    Encoded {
        upload: Upload,
        content: Content,
    },
    StageReplacement {
        upload: Upload,
        content: Content,
    },
    Put(Vec<Upload>),
    StagePut(Vec<Upload>),
    InstallPut,
    SeedPair(Vec<Upload>),
    StageSeedPair(Vec<Upload>),
    Apply(Vec<Operation>),
    Barrier,
    Receipts {
        after: u64,
    },
    Checkpoint {
        generation: u64,
        receiver_generation: u64,
        count: u64,
        full: bool,
        #[serde(default)]
        transfers_pending: bool,
        #[serde(default)]
        change_origins: bool,
    },
    Finish {
        conflicts: bool,
    },
    InboxHandoff(String),
    Progress {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inbox: Option<PrivateValue>,
        pending: bool,
        conflicts: usize,
        flushed: bool,
        #[serde(default)]
        blocker: Option<crate::Blocker>,
        #[serde(default)]
        skipped: Option<crate::SkippedEntries>,
    },
    Changes(Vec<Change>),
    ConflictResult(serde_json::Value),
    BeginUpload(Upload),
    Reuse {
        upload: Upload,
        basis: String,
    },
    UploadChunk {
        id: String,
        size: u64,
    },
    FinishUpload {
        id: String,
    },
    BeginRead {
        path: String,
        file: Snapshot,
    },
    ReadChunk {
        size: u64,
    },
}

#[derive(Deserialize, Serialize)]
struct Upload {
    id: String,
    path: String,
    file: Snapshot,
    before: Option<Entry>,
}

#[derive(Deserialize, Serialize)]
struct Download {
    path: String,
    file: Snapshot,
}

#[derive(Deserialize, Serialize)]
enum Reply {
    Hello {
        version: u8,
        id: String,
        generation: u64,
        #[serde(default)]
        staged_seed: bool,
        #[serde(default)]
        large_seed_files: bool,
        #[serde(default)]
        batch_file_limit: u64,
        #[serde(default)]
        staged_replacement: bool,
        #[serde(default)]
        sampled_basis: bool,
        #[serde(default)]
        durable_receipt: bool,
        #[serde(default)]
        needs_checkpoint: bool,
        #[serde(default)]
        checkpoint_generation: Option<u64>,
        #[serde(default)]
        change_origins: bool,
    },
    Barrier(u64),
    Finished,
    Progress,
    InboxRenewed(PrivateValue),
    FlushRequested,
    ConflictRequest(serde_json::Value),
    ConflictDelivered,
    Receipts {
        proofs: Vec<Receipt>,
        next: Option<u64>,
    },
    Checkpointed,
    Patch {
        entries: Patch,
        more: bool,
    },
    Dirty,
    Chunk,
    Ready(Content),
    Staged,
    Batch,
    Basis(Vec<Signature>),
    NoBasis,
    Done {
        generation: u64,
    },
    Error(String),
}

fn send(writer: &mut impl Write, message: &impl Serialize) -> Result<()> {
    frame(writer, message)?;
    writer.flush()?;
    Ok(())
}

fn frame(writer: &mut impl Write, message: &impl Serialize) -> Result<()> {
    let bytes = zeroize::Zeroizing::new(serde_json::to_vec(message)?);
    ensure!(
        bytes.len() <= MAX_FRAME,
        "protocol frame exceeds size limit"
    );
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    Ok(())
}

fn receive<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&size),
        "invalid protocol frame size"
    );
    let mut bytes = zeroize::Zeroizing::new(vec![0; size]);
    reader.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn copy_file(reader: &mut dyn Read, writer: &mut impl Write, size: u64) -> Result<()> {
    let transferred = io::copy(&mut reader.take(size), writer)?;
    ensure!(transferred == size, "source shrank during transfer");
    Ok(())
}

pub(super) fn manifest_entry_bytes(path_bytes: usize, entry: Option<&Entry>) -> usize {
    let target_bytes = match entry {
        Some(Entry::Symlink(target)) => target.len(),
        _ => 0,
    };
    std::mem::size_of::<(String, Entry)>() + path_bytes + target_bytes
}

/// Client end of a Fileroach protocol stream.
pub struct Peer<R, W> {
    reader: R,
    writer: W,
    pub(crate) manifest: Manifest,
    manifest_bytes: usize,
    dirty: bool,
    pub(crate) generation: u64,
    pub(crate) staged_seed: bool,
    pub(crate) large_seed_files: bool,
    pub(crate) batch_file_limit: u64,
    pub(crate) staged_replacement: bool,
    sampled_basis: bool,
    pub(crate) durable_receipt: bool,
    pub(crate) needs_checkpoint: bool,
    pub(crate) checkpoint_generation: Option<u64>,
    change_origins: bool,
    flush_requested: bool,
    conflict_request: Option<serde_json::Value>,
    download: Option<BulkDownload>,
}

struct BulkDownload {
    target: Incoming,
    size: u64,
    requested: u64,
    pending: VecDeque<u64>,
    credits: DownloadCredits,
    foreground_at: Option<Instant>,
    progressed_at: Instant,
}

struct DownloadCredits {
    limit: usize,
    sample: Option<(Instant, u64)>,
}

impl DownloadCredits {
    fn new() -> Self {
        Self {
            limit: DOWNLOAD_WINDOW,
            sample: None,
        }
    }

    fn receive(&mut self, size: u64, now: Instant) {
        let Some((start, bytes)) = self.sample else {
            self.sample = Some((now, 0));
            return;
        };
        let bytes = bytes + size;
        let sample_chunks = if self.limit == DOWNLOAD_WINDOW { 2 } else { 8 };
        if bytes < sample_chunks * DOWNLOAD_CHUNK {
            self.sample = Some((start, bytes));
            return;
        }
        // Size the idle queue from receive pacing. The cap also bounds the
        // number of replies an edit must drain if the link slows abruptly.
        let estimated_chunks = u128::from(bytes) * DOWNLOAD_DRAIN_BUDGET.as_nanos()
            / now.duration_since(start).as_nanos().max(1)
            / u128::from(DOWNLOAD_CHUNK);
        self.limit =
            estimated_chunks.clamp(DOWNLOAD_WINDOW as u128, MAX_DOWNLOAD_WINDOW as u128) as usize;
        self.sample = Some((now, 0));
    }
}

impl<R: BufRead, W: Write> Peer<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            manifest: Manifest::new(),
            manifest_bytes: 0,
            dirty: false,
            generation: 0,
            staged_seed: false,
            large_seed_files: false,
            batch_file_limit: MAX_SMALL_FILE,
            staged_replacement: false,
            sampled_basis: false,
            durable_receipt: false,
            needs_checkpoint: false,
            checkpoint_generation: None,
            change_origins: false,
            flush_requested: false,
            conflict_request: None,
            download: None,
        }
    }

    fn request(&mut self, request: Request) -> Result<Reply> {
        self.drain_download()?;
        send(&mut self.writer, &request)?;
        self.reply()
    }

    fn reply(&mut self) -> Result<Reply> {
        loop {
            match receive(&mut self.reader)? {
                Reply::Error(error) => bail!("peer: {error}"),
                Reply::Dirty => self.dirty = true,
                Reply::FlushRequested if self.durable_receipt => self.flush_requested = true,
                Reply::ConflictRequest(request) if self.durable_receipt => {
                    self.queue_conflict_request(request)?;
                }
                reply => return Ok(reply),
            }
        }
    }

    fn queue_conflict_request(&mut self, request: serde_json::Value) -> Result<()> {
        ensure!(
            self.conflict_request.is_none(),
            "only one peer conflict request may be pending"
        );
        self.conflict_request = Some(request);
        Ok(())
    }

    pub(crate) fn take_conflict_request(&mut self) -> Option<serde_json::Value> {
        self.conflict_request.take()
    }

    pub(crate) fn deliver_conflict_result(&mut self, result: serde_json::Value) -> Result<()> {
        ensure!(
            matches!(
                self.request(Request::ConflictResult(result))?,
                Reply::ConflictDelivered
            ),
            "invalid peer conflict delivery acknowledgment"
        );
        Ok(())
    }

    pub(crate) fn hello(
        &mut self,
        local: &Workspace,
        ignore: &[IgnoreRule],
        root: Option<&str>,
    ) -> Result<(String, u64)> {
        match self.request(Request::Hello {
            version: VERSION,
            ignore: ignore.to_vec(),
            root: root.map(str::to_owned),
            origin: Some(Origin {
                replica: local.id.clone(),
                generation: local.generation()?,
            }),
        })? {
            Reply::Hello {
                version: VERSION,
                id,
                generation,
                staged_seed,
                large_seed_files,
                batch_file_limit,
                staged_replacement,
                sampled_basis,
                durable_receipt,
                needs_checkpoint,
                checkpoint_generation,
                change_origins,
            } => {
                self.generation = generation;
                self.staged_seed = staged_seed;
                self.large_seed_files = large_seed_files;
                // Older v19 replies omit this field and accept only 64 KiB live files.
                self.batch_file_limit = batch_file_limit.clamp(MAX_SMALL_FILE, MAX_LIVE_FILE);
                self.staged_replacement = staged_replacement;
                self.sampled_basis = sampled_basis;
                self.durable_receipt = durable_receipt;
                self.needs_checkpoint = needs_checkpoint;
                self.checkpoint_generation = checkpoint_generation;
                self.change_origins = change_origins;
                Ok((id, generation))
            }
            _ => bail!("incompatible Fileroach peer protocol"),
        }
    }

    pub(crate) fn checkpoint(
        &mut self,
        generation: u64,
        count: u64,
        full: bool,
        transfers_pending: bool,
        entries: &mut dyn Iterator<Item = Result<CheckpointEntry>>,
    ) -> Result<()> {
        self.drain_download()?;
        frame(
            &mut self.writer,
            &Request::Checkpoint {
                generation,
                receiver_generation: self.generation,
                count,
                full,
                transfers_pending,
                change_origins: self.change_origins,
            },
        )?;
        let mut page = Vec::with_capacity(MAX_SCAN_PAGE);
        loop {
            for entry in entries.take(MAX_SCAN_PAGE) {
                page.push(entry?);
            }
            if page.is_empty() {
                break;
            }
            if self.change_origins {
                frame(&mut self.writer, &page)?;
            } else {
                let legacy: Vec<_> = page.iter().map(|(path, value, _)| (path, value)).collect();
                frame(&mut self.writer, &legacy)?;
            }
            page.clear();
        }
        self.writer.flush()?;
        ensure!(
            matches!(self.reply()?, Reply::Checkpointed),
            "peer did not durably store the checkpoint"
        );
        self.needs_checkpoint = false;
        self.checkpoint_generation = Some(generation);
        Ok(())
    }

    pub(crate) fn receipts(&mut self, mut record: impl FnMut(Receipt)) -> Result<()> {
        let mut after = 0;
        loop {
            let Reply::Receipts { proofs, next } = self.request(Request::Receipts { after })?
            else {
                bail!("invalid durable receipt reply");
            };
            ensure!(
                proofs.len() < 3 * MAX_SEED_FILES,
                "receipt page exceeds its limit"
            );
            for proof in proofs {
                record(proof);
            }
            match next {
                Some(cursor) if cursor > after && cursor <= self.generation => after = cursor,
                Some(_) => bail!("invalid receipt cursor"),
                None => return Ok(()),
            }
        }
    }

    pub(crate) fn barrier(&mut self) -> Result<u64> {
        match self.request(Request::Barrier)? {
            Reply::Barrier(generation) => {
                self.generation = generation;
                Ok(generation)
            }
            _ => bail!("expected a durable peer barrier"),
        }
    }

    fn applied(&mut self) -> Result<bool> {
        let reply = self.reply()?;
        Ok(self.record_application(reply))
    }

    fn record_application(&mut self, reply: Reply) -> bool {
        if let Reply::Done { generation } = reply {
            self.generation = generation;
            true
        } else {
            false
        }
    }

    pub(crate) fn scan(&mut self, verify: bool, report: bool) -> Result<BTreeSet<String>> {
        self.start_scan(verify)?;
        self.finish_scan(report)
    }

    pub(crate) fn start_scan(&mut self, verify: bool) -> Result<()> {
        self.dirty = false;
        self.drain_download()?;
        send(&mut self.writer, &Request::Scan { verify })
    }

    pub(crate) fn finish_scan(&mut self, report: bool) -> Result<BTreeSet<String>> {
        let mut changed = BTreeSet::new();
        let mut last_path = None;
        let mut scan_entries = 0;
        let mut scan_bytes = 0;
        loop {
            let Reply::Patch { entries, more } = self.reply()? else {
                bail!("expected peer workspace changes");
            };
            ensure!(
                entries.len() <= MAX_SCAN_PAGE
                    && (!more || !entries.is_empty())
                    && entries.keys().all(|path| valid_path(path)),
                "peer supplied an invalid workspace page"
            );
            if let Some(first) = entries.keys().next() {
                ensure!(
                    last_path.as_ref().is_none_or(|last| first > last),
                    "workspace pages are out of order"
                );
            }
            last_path = entries.keys().next_back().cloned();
            scan_entries += entries.len();
            for (path, entry) in entries {
                scan_bytes += manifest_entry_bytes(path.len(), entry.as_ref());
                if report {
                    changed.insert(path.clone());
                }
                self.remember(path, entry);
            }
            ensure!(
                scan_entries <= MAX_MANIFEST_ENTRIES && scan_bytes <= MAX_MANIFEST_BYTES,
                "peer workspace scan exceeds the manifest limit"
            );
            ensure!(
                self.manifest.len() <= MAX_MANIFEST_ENTRIES
                    && self.manifest_bytes <= MAX_MANIFEST_BYTES,
                "peer workspace exceeds the manifest limit"
            );
            if !more {
                return Ok(changed);
            }
        }
    }

    pub(crate) fn remember(&mut self, path: String, entry: Option<Entry>) {
        let path_bytes = path.len();
        let before = if let Some(entry) = entry {
            self.manifest_bytes += manifest_entry_bytes(path_bytes, Some(&entry));
            self.manifest.insert(path, entry)
        } else {
            self.manifest.remove(&path)
        };
        if let Some(before) = before {
            self.manifest_bytes -= manifest_entry_bytes(path_bytes, Some(&before));
        }
    }

    pub(crate) fn get(
        &mut self,
        path: &str,
        file: &Snapshot,
        before: Option<&Entry>,
        workspace: &Workspace,
        receipt: Option<RecoveryReceipt>,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let basis = file_basis(before);
        let signatures = match basis
            .filter(|before| before.size >= delta::THRESHOLD && file.size >= delta::THRESHOLD)
        {
            Some(basis) => delta::signatures(workspace.open_file(path, basis)?.take(basis.size))?,
            None => Vec::new(),
        };
        let reply = self.request(Request::Get {
            transfer: true,
            path: path.into(),
            file: file.clone(),
            before: basis.cloned(),
            signatures,
        })?;
        let Reply::Ready(content) = reply else {
            bail!("peer did not start download")
        };
        let incoming = receive_content(workspace, path, file, before, content, &mut self.reader)?;
        let installed = workspace.finish_incoming_after(
            path,
            file,
            before,
            incoming,
            receipt.clone(),
            authorize,
        )?;
        workspace.commit_install(installed, receipt.as_ref())
    }

    pub(crate) fn preview(&mut self, path: &str, file: &Snapshot) -> Result<Vec<u8>> {
        let reply = self.request(Request::Get {
            transfer: false,
            path: path.into(),
            file: file.clone(),
            before: None,
            signatures: Vec::new(),
        })?;
        let mut bytes = Vec::new();
        match reply {
            Reply::Ready(Content::Whole) => copy_file(&mut self.reader, &mut bytes, file.size)?,
            Reply::Ready(Content::Compressed) => {
                let mut decoder =
                    delta::Decode::new(&mut self.reader, io::Cursor::new([]), 0, file.size);
                copy_file(&mut decoder, &mut bytes, file.size)?;
            }
            _ => bail!("peer did not return a full file preview"),
        }
        Ok(bytes)
    }

    pub(crate) fn put(&mut self, operations: &[Operation], workspace: &Workspace) -> Result<()> {
        self.drain_download()?;
        #[cfg(feature = "fault-injection")]
        crate::pause_at("before_upload_sources")?;
        let mut files = uploads(operations);
        if files.len() == 1 {
            self.send_single_upload(files.pop().expect("single upload"), workspace, false)?;
        } else {
            self.send_batch_upload(files, workspace, false)?;
        }
        self.upload_ack()
    }

    pub(crate) fn stage_replacement(
        &mut self,
        operation: &Operation,
        workspace: &Workspace,
    ) -> Result<()> {
        self.drain_download()?;
        let upload = uploads(std::slice::from_ref(operation))
            .pop()
            .expect("single upload");
        self.send_single_upload(upload, workspace, true)?;
        ensure!(
            matches!(self.reply()?, Reply::Staged),
            "peer did not confirm private staging"
        );
        Ok(())
    }

    fn send_single_upload(
        &mut self,
        upload: Upload,
        workspace: &Workspace,
        staged: bool,
    ) -> Result<()> {
        let mut source = workspace
            .open_source(&upload.path, &upload.file)
            .context(UploadNotStarted)?;
        let before = file_basis(upload.before.as_ref());
        let mut content = workspace
            .choose_content(&upload.path, &mut source, &upload.file, before)
            .context(UploadNotStarted)?;
        if !staged && content == Content::Whole {
            return self.send_open_upload(Request::Put(vec![upload]), [source]);
        }
        let signatures = if content == Content::Delta {
            let file = before.expect("delta requires a basis").clone();
            let path = upload.path.clone();
            let sampled = staged
                && self.sampled_basis
                && file.size.min(upload.file.size) >= delta::REUSE_PROBE_THRESHOLD;
            let request = if sampled {
                Request::SampledBasis {
                    path,
                    file,
                    samples: delta::sample_basis(&mut source, upload.file.size)?,
                }
            } else {
                Request::Basis { path, file }
            };
            match self.request(request)? {
                Reply::Basis(signatures) => signatures,
                Reply::NoBasis => {
                    content = delta::whole_content(&mut source)?;
                    Vec::new()
                }
                _ => bail!("peer did not return differential signatures"),
            }
        } else {
            Vec::new()
        };
        let size = upload.file.size;
        let before_size = before.map_or(0, |snapshot| snapshot.size);
        let request = if staged {
            Request::StageReplacement { upload, content }
        } else {
            Request::Encoded { upload, content }
        };
        frame(&mut self.writer, &request)?;
        send_content(
            &mut source,
            &mut self.writer,
            size,
            before_size,
            content,
            &signatures,
        )
    }

    pub(crate) fn send_seed_pair(
        &mut self,
        first: &[Operation],
        next: &[Operation],
        workspace: &Workspace,
    ) -> Result<()> {
        self.drain_download()?;
        self.send_upload(Request::SeedPair(uploads(first)), workspace)?;
        self.send_upload(Request::Put(uploads(next)), workspace)
    }

    pub(crate) fn stage_put(
        &mut self,
        operations: &[Operation],
        workspace: &Workspace,
    ) -> Result<()> {
        self.drain_download()?;
        self.send_batch_upload(uploads(operations), workspace, true)
    }

    pub(crate) fn stage_seed_pair(
        &mut self,
        first: &[Operation],
        workspace: &Workspace,
    ) -> Result<()> {
        self.drain_download()?;
        self.send_upload(Request::StageSeedPair(uploads(first)), workspace)
    }

    pub(crate) fn install_seed_pair(
        &mut self,
        next: &[Operation],
        workspace: &Workspace,
    ) -> Result<()> {
        send(&mut self.writer, &Request::InstallPut)?;
        self.send_upload(Request::Put(uploads(next)), workspace)
    }

    pub(crate) fn install_put(&mut self) -> Result<()> {
        send(&mut self.writer, &Request::InstallPut)?;
        self.upload_ack()
    }

    pub(crate) fn upload_ack(&mut self) -> Result<()> {
        ensure!(self.applied()?, "peer did not acknowledge upload");
        Ok(())
    }

    fn send_batch_upload(
        &mut self,
        files: Vec<Upload>,
        workspace: &Workspace,
        staged: bool,
    ) -> Result<()> {
        // Open every source before framing. A stale source can then be
        // replanned without abandoning a partially transmitted batch.
        let mut parents = BTreeMap::new();
        let inputs = files
            .iter()
            .map(|upload| workspace.open_batch_file(&upload.path, &upload.file, &mut parents))
            .collect::<Result<Vec<_>>>()
            .context(UploadNotStarted)?;
        self.send_open_upload(
            if staged {
                Request::StagePut(files)
            } else {
                Request::Put(files)
            },
            inputs,
        )
    }

    fn send_open_upload(
        &mut self,
        request: Request,
        sources: impl IntoIterator<Item = cap_std::fs::File>,
    ) -> Result<()> {
        let mut writer = BufWriter::with_capacity(UPLOAD_BUFFER, &mut self.writer);
        frame(&mut writer, &request)?;
        let (Request::Put(files) | Request::StagePut(files)) = request else {
            unreachable!()
        };
        for (upload, mut source) in files.into_iter().zip(sources) {
            copy_file(&mut source, &mut writer, upload.file.size)?;
        }
        writer.flush()?;
        Ok(())
    }

    fn send_upload(&mut self, request: Request, workspace: &Workspace) -> Result<()> {
        let mut writer = BufWriter::with_capacity(UPLOAD_BUFFER, &mut self.writer);
        frame(&mut writer, &request)?;
        let (Request::Put(files) | Request::SeedPair(files) | Request::StageSeedPair(files)) =
            &request
        else {
            unreachable!("expected an upload request")
        };
        let mut parents = BTreeMap::new();
        for Upload { path, file, .. } in files {
            let mut body = workspace.open_batch_file(path, file, &mut parents)?;
            copy_file(&mut body, &mut writer, file.size)?;
        }
        writer.flush()?;
        Ok(())
    }

    pub(crate) fn get_batch(
        &mut self,
        operations: &[Operation],
        workspace: &Workspace,
        scope: Option<&Receipt>,
        cold_seed: bool,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let requests = operations
            .iter()
            .map(|operation| Download {
                path: operation.path.clone(),
                file: crate::operation_file(operation).clone(),
            })
            .collect();
        ensure!(
            matches!(self.request(Request::GetBatch(requests))?, Reply::Batch),
            "peer did not start download batch"
        );
        workspace.verify_root()?;
        let incoming = stage_uploads(
            workspace,
            uploads(operations),
            &mut self.reader,
            scope.is_some(),
            cold_seed,
        )?;
        install_upload_after(workspace, incoming, scope, authorize).map(|_| ())
    }

    pub(crate) fn reuse(
        &mut self,
        operation: &Operation,
        file: &Snapshot,
        basis: &str,
    ) -> Result<()> {
        let reply = self.request(Request::Reuse {
            upload: Upload {
                id: operation.id.clone(),
                path: operation.path.clone(),
                file: file.clone(),
                before: None,
            },
            basis: basis.to_owned(),
        })?;
        ensure!(
            self.record_application(reply),
            "peer did not acknowledge reused content"
        );
        Ok(())
    }

    pub(crate) fn begin_upload(&mut self, operation: &Operation, file: &Snapshot) -> Result<()> {
        let reply = self.request(Request::BeginUpload(Upload {
            id: operation.id.clone(),
            path: operation.path.clone(),
            file: file.clone(),
            before: None,
        }))?;
        ensure!(
            matches!(reply, Reply::Ready(Content::Whole)),
            "peer did not stage a bulk transfer"
        );
        Ok(())
    }

    pub(crate) fn upload_chunk(&mut self, id: &str, data: &[u8]) -> Result<()> {
        ensure!(
            !data.is_empty() && data.len() as u64 <= STREAM_CHUNK,
            "invalid stream chunk"
        );
        frame(
            &mut self.writer,
            &Request::UploadChunk {
                id: id.to_string(),
                size: data.len() as u64,
            },
        )?;
        self.writer.write_all(data)?;
        self.writer.flush()?;
        Ok(())
    }

    pub(crate) fn finish_upload(&mut self, id: &str) -> Result<()> {
        let reply = self.request(Request::FinishUpload { id: id.to_owned() })?;
        ensure!(
            self.record_application(reply),
            "bulk transfer was not acknowledged"
        );
        Ok(())
    }

    pub(crate) fn begin_download(
        &mut self,
        path: &str,
        file: &Snapshot,
        target: Incoming,
    ) -> Result<()> {
        ensure!(
            matches!(
                self.request(Request::BeginRead {
                    path: path.to_owned(),
                    file: file.clone(),
                })?,
                Reply::Ready(Content::Whole)
            ),
            "peer did not open the bulk source"
        );
        self.download = Some(BulkDownload {
            target,
            size: file.size,
            requested: 0,
            pending: VecDeque::new(),
            credits: DownloadCredits::new(),
            foreground_at: None,
            progressed_at: Instant::now(),
        });
        Ok(())
    }

    fn request_download_chunks(&mut self) -> Result<()> {
        let download = self.download.as_mut().context("no staged download")?;
        let interactive = download
            .foreground_at
            .is_some_and(|when| when.elapsed() < DOWNLOAD_INTERACTIVE_WINDOW);
        let (window, chunk) = if interactive {
            (1, DOWNLOAD_INTERACTIVE_CHUNK)
        } else {
            (download.credits.limit, DOWNLOAD_CHUNK)
        };
        while download.pending.len() < window && download.requested < download.size {
            let size = (download.size - download.requested).min(chunk);
            frame(&mut self.writer, &Request::ReadChunk { size })?;
            download.requested += size;
            download.pending.push_back(size);
        }
        self.writer.flush()?;
        Ok(())
    }

    fn receive_download_chunk(&mut self) -> Result<()> {
        let download = self.download.as_mut().context("unexpected bulk reply")?;
        let size = download
            .pending
            .pop_front()
            .context("unrequested bulk reply")?;
        download.target.receive(size, &mut self.reader)?;
        let now = Instant::now();
        if size == DOWNLOAD_CHUNK
            && download
                .foreground_at
                .is_none_or(|when| now.duration_since(when) >= DOWNLOAD_INTERACTIVE_WINDOW)
        {
            download.credits.receive(size, now);
        }
        download.progressed_at = now;
        Ok(())
    }

    fn drain_download(&mut self) -> Result<()> {
        // With a request pending, the peer may be blocked writing bulk data.
        // Clear that bounded window before sending an interactive payload.
        self.prefer_foreground();
        while self
            .download
            .as_ref()
            .is_some_and(|download| !download.pending.is_empty())
        {
            self.read_download_reply()?;
        }
        Ok(())
    }

    fn read_download_reply(&mut self) -> Result<()> {
        match receive(&mut self.reader)? {
            Reply::Chunk => self.receive_download_chunk(),
            Reply::Dirty => {
                self.dirty = true;
                Ok(())
            }
            Reply::FlushRequested if self.durable_receipt => {
                self.flush_requested = true;
                Ok(())
            }
            Reply::ConflictRequest(request) if self.durable_receipt => {
                self.queue_conflict_request(request)
            }
            Reply::Error(error) => bail!("peer: {error}"),
            _ => bail!("expected a bulk data chunk"),
        }
    }

    pub(crate) fn advance_download(&mut self, read_ready: bool) -> Result<Option<Incoming>> {
        if !read_ready && self.download_pause().is_some() {
            return Ok(None);
        }
        self.request_download_chunks()?;
        if read_ready && self.download_waiting() {
            self.read_download_reply()?;
        }
        if self
            .download
            .as_ref()
            .is_some_and(|download| download.target.bytes == download.size)
        {
            return Ok(self.download.take().map(|download| download.target));
        }
        if !self.dirty {
            self.request_download_chunks()?;
        }
        Ok(None)
    }

    pub(crate) fn download_waiting(&self) -> bool {
        self.download
            .as_ref()
            .is_some_and(|download| !download.pending.is_empty())
    }

    pub(crate) fn prefer_foreground(&mut self) {
        if let Some(download) = self.download.as_mut() {
            download.foreground_at = Some(Instant::now());
            download.credits = DownloadCredits::new();
        }
    }

    pub(crate) fn download_pause(&self) -> Option<Duration> {
        let download = self.download.as_ref()?;
        if !download.pending.is_empty() || download.requested == download.size {
            return None;
        }
        // Give the next edit a chance to arrive before opening another RTT,
        // but impose a separate deadline so continuous edits cannot stop bulk progress.
        let until = (download.foreground_at? + DOWNLOAD_FOREGROUND_PAUSE)
            .min(download.progressed_at + DOWNLOAD_PROGRESS_INTERVAL);
        until
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
    }

    pub(crate) fn apply(&mut self, operations: &[Operation]) -> Result<()> {
        let reply = self.request(Request::Apply(operations.to_vec()))?;
        ensure!(
            self.record_application(reply),
            "peer did not acknowledge filesystem update"
        );
        Ok(())
    }
}

/// A paired transport must expose both its socket and any already buffered
/// plaintext so the event loop never sleeps with a complete message pending.
pub trait PairedReader: BufRead {
    fn readable(&self) -> (BorrowedFd<'_>, bool);
}
impl<R: Read + AsFd> PairedReader for BufReader<R> {
    fn readable(&self) -> (BorrowedFd<'_>, bool) {
        (self.get_ref().as_fd(), !self.buffer().is_empty())
    }
}

impl<R: PairedReader, W: Write> Peer<R, W> {
    pub(crate) fn should_scan(&self, ready: bool) -> bool {
        self.dirty || (ready && self.download.is_none())
    }

    pub(crate) fn wakeup(&self) -> (std::os::fd::BorrowedFd<'_>, bool) {
        let (fd, buffered) = self.reader.readable();
        (
            fd,
            self.dirty || self.flush_requested || self.conflict_request.is_some() || buffered,
        )
    }

    pub(crate) fn finish_paired(&mut self, conflicts: bool) -> Result<()> {
        ensure!(
            matches!(
                self.request(Request::Finish { conflicts })?,
                Reply::Finished
            ),
            "invalid peer completion acknowledgment"
        );
        Ok(())
    }

    pub(crate) fn take_flush(&mut self) -> bool {
        std::mem::take(&mut self.flush_requested)
    }

    pub(crate) fn confirm_inbox_handoff(&mut self, stream: String) -> Result<()> {
        ensure!(
            matches!(
                self.request(Request::InboxHandoff(stream))?,
                Reply::Progress
            ),
            "missing inbox handoff acknowledgment"
        );
        Ok(())
    }

    pub(crate) fn report_progress(
        &mut self,
        pending: bool,
        conflicts: usize,
        flushed: bool,
        blocker: Option<crate::Blocker>,
        skipped: Option<crate::SkippedEntries>,
        inbox: Option<serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        match self.request(Request::Progress {
            pending,
            conflicts,
            flushed,
            blocker,
            skipped,
            inbox: inbox.map(PrivateValue),
        })? {
            Reply::Progress => Ok(None),
            Reply::InboxRenewed(grant) => Ok(Some(grant.take())),
            _ => bail!("invalid peer progress acknowledgment"),
        }
    }

    pub(crate) fn report_changes(&mut self, changes: &[Change]) -> Result<()> {
        if changes.is_empty() {
            return Ok(());
        }
        if self.download_waiting() {
            self.drain_download()?;
        }
        for page in changes.chunks(MAX_CHANGE_REPORT) {
            frame(&mut self.writer, &Request::Changes(page.to_vec()))?;
        }
        self.writer.flush()?;
        Ok(())
    }
}

/// Serve a single client with access to the specified workspace root.
pub fn serve(root: &Path, reader: impl BufRead, writer: impl Write) -> Result<()> {
    serve_loop(Some(root), reader, writer, None, |_, _, _, _| {
        Ok(Wakeup::Incoming)
    })
    .map(|_| ())
}

pub trait PairedControl {
    fn confirm_inbox_handoff(&mut self, _stream: &str) -> Result<()> {
        bail!("unexpected inbox handoff")
    }
    fn refresh_inbox(
        &mut self,
        grant: Option<serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        ensure!(grant.is_none(), "unexpected inbox grant");
        Ok(None)
    }
    fn wakeup(&self) -> BorrowedFd<'_>;
    fn take_flush(&mut self) -> bool;
    fn take_conflict_request(&mut self) -> Result<Option<serde_json::Value>>;
    fn deliver_conflict_result(&mut self, result: serde_json::Value) -> Result<()>;
    fn progress(&mut self, pending: bool, conflicts: usize, flushed: bool) -> Result<()>;
    fn blocker(&mut self, _blocker: Option<crate::Blocker>) {}
    fn skipped(&mut self, _skipped: Option<crate::SkippedEntries>) {}
    fn changes(&mut self, changes: Vec<Change>) -> Result<()>;
    /// Observe a durable checkpoint committed on this peer.
    fn checkpoint(&mut self, _transfers_pending: bool) {}
}

pub struct PairedScope<'a> {
    pub ignore: &'a [IgnoreRule],
    pub direction: Direction,
    pub once: bool,
    pub control: &'a mut dyn PairedControl,
}

/// Serve an already authenticated root with locally negotiated permissions.
pub fn serve_paired<R: PairedReader>(
    local: PairedWorkspace,
    reader: R,
    writer: impl Write,
    scope: PairedScope<'_>,
) -> Result<bool> {
    let once = scope.once;
    let finished = serve_loop(None, reader, writer, Some((local, scope)), wait_for_request)?;
    if once {
        finished.context("remote peer stopped before completing the sync")
    } else {
        Ok(false)
    }
}

fn wait_for_request<R: PairedReader>(
    reader: &R,
    workspace: &Workspace,
    notified: bool,
    control: Option<BorrowedFd<'_>>,
) -> Result<Wakeup> {
    let (fd, buffered) = reader.readable();
    if control.is_none() && notified || buffered {
        return Ok(Wakeup::Incoming);
    }
    let mut fds = vec![fd];
    fds.extend(control);
    if !notified {
        fds.extend(workspace.event_fds());
    }
    let ready = observer::wait(&fds, workspace.verification_interval())?;
    if ready[0] {
        Ok(Wakeup::Incoming)
    } else if control.is_some() && ready[1] || notified {
        Ok(Wakeup::Control)
    } else {
        Ok(Wakeup::Scan)
    }
}

enum Wakeup {
    Incoming,
    Control,
    Scan,
}

fn serve_loop<R: BufRead>(
    root: Option<&Path>,
    mut reader: R,
    mut writer: impl Write,
    paired: Option<(PairedWorkspace, PairedScope<'_>)>,
    wait: impl Fn(&R, &Workspace, bool, Option<BorrowedFd<'_>>) -> Result<Wakeup>,
) -> Result<Option<bool>> {
    let Request::Hello {
        version: VERSION,
        ignore,
        root: relative,
        origin,
    } = receive(&mut reader)?
    else {
        send(
            &mut writer,
            &Reply::Error("incompatible Fileroach peer protocol".into()),
        )?;
        bail!("incompatible Fileroach peer protocol");
    };
    let (mut workspace, mut paired, identity_binding) = if let Some((local, scope)) = paired {
        ensure!(
            relative.is_none() && ignore == scope.ignore,
            "session scope differs from the authorized root"
        );
        local.workspace.verify_root()?;
        (local.workspace, Some(scope), Some(local.identity_binding))
    } else {
        match Workspace::open_beneath(
            root.context("workspace root is missing")?,
            relative.as_deref(),
            &ignore,
        ) {
            Ok(workspace) => (workspace, None, None),
            Err(error) => {
                send(&mut writer, &Reply::Error(format!("{error:#}")))?;
                return Err(error);
            }
        }
    };
    let (mut mirror, receipt_scope) = if paired.is_some() {
        let origin = origin.context("paired session did not identify its workspace replica")?;
        ensure!(
            origin.replica != workspace.id,
            "both peers identify as the same replica"
        );
        let identity = identity_binding
            .as_deref()
            .context("paired workspace is not bound to peer keys")?;
        let scope: Receipt =
            Sha256::digest(serde_json::to_vec(&(identity, &origin.replica, &ignore))?).into();
        (
            Some(Journal::mirror(
                &workspace,
                &origin.replica,
                origin.generation,
                &ignore,
                identity,
            )?),
            Some(scope),
        )
    } else {
        (None, None)
    };
    send(
        &mut writer,
        &Reply::Hello {
            version: VERSION,
            id: workspace.id.clone(),
            generation: workspace.generation()?,
            staged_seed: true,
            large_seed_files: true,
            batch_file_limit: MAX_LIVE_FILE,
            staged_replacement: true,
            sampled_basis: true,
            durable_receipt: paired.is_some(),
            change_origins: true,
            needs_checkpoint: mirror.as_ref().is_some_and(Journal::needs_checkpoint),
            checkpoint_generation: mirror
                .as_ref()
                .map(|journal| journal.checkpoint_generation("generation"))
                .transpose()?
                .flatten(),
        },
    )?;
    let mut notified = false;
    let mut streams = Streams {
        upload: None,
        download: None,
        receipt_scope,
    };
    let mut pending = Patch::new();
    loop {
        workspace.check_active()?;
        if paired
            .as_mut()
            .is_some_and(|scope| scope.control.take_flush())
        {
            send(&mut writer, &Reply::FlushRequested)?;
        }
        if let Some(scope) = &mut paired
            && let Some(request) = scope.control.take_conflict_request()?
        {
            send(&mut writer, &Reply::ConflictRequest(request))?;
        }
        let wakeup = wait(
            &reader,
            &workspace,
            notified,
            paired.as_ref().map(|scope| scope.control.wakeup()),
        )?;
        if matches!(wakeup, Wakeup::Control) {
            continue;
        }
        if matches!(wakeup, Wakeup::Scan) {
            match workspace.refresh(false, true) {
                Ok(patch) => pending.extend(patch),
                Err(error) => {
                    send(&mut writer, &Reply::Error(format!("{error:#}")))?;
                    return Err(error);
                }
            }
            if !pending.is_empty() {
                send(&mut writer, &Reply::Dirty)?;
                notified = true;
            }
            continue;
        }
        if reader.fill_buf()?.is_empty() {
            break;
        }
        let request = receive(&mut reader)?;
        workspace.check_active()?;
        if let Request::ConflictResult(result) = request {
            let scope = paired.as_mut().context("unexpected peer conflict result")?;
            scope.control.deliver_conflict_result(result)?;
            send(&mut writer, &Reply::ConflictDelivered)?;
            continue;
        }
        if let Request::Checkpoint {
            generation,
            receiver_generation,
            count,
            full,
            transfers_pending,
            change_origins,
        } = request
        {
            let journal = mirror
                .as_mut()
                .context("checkpoint requires a paired session")?;
            ensure!(
                receiver_generation <= workspace.generation()?,
                "invalid receiver checkpoint"
            );
            let transfers_pending =
                transfers_pending || streams.upload.is_some() || streams.download.is_some();
            if !transfers_pending {
                workspace.report_activity("awaiting_checkpoint", 0);
            }
            receive_checkpoint(
                &workspace,
                &mut reader,
                journal,
                generation,
                count,
                full,
                change_origins,
            )?;
            workspace.compact_receipts(receiver_generation)?;
            paired
                .as_mut()
                .context("checkpoint requires a paired session")?
                .control
                .checkpoint(transfers_pending);
            send(&mut writer, &Reply::Checkpointed)?;
            continue;
        }
        if let Request::InboxHandoff(stream) = request {
            let scope = paired
                .as_mut()
                .context("handoff requires a paired session")?;
            scope.control.confirm_inbox_handoff(&stream)?;
            crate::crash_at("inbox.before_handoff_reply");
            send(&mut writer, &Reply::Progress)?;
            continue;
        }
        if let Request::Progress {
            inbox,
            pending,
            conflicts,
            flushed,
            mut blocker,
            skipped,
        } = request
        {
            let scope = paired.as_mut().context("unexpected paired progress")?;
            if let Some(item) = &mut blocker {
                workspace.check_path(&item.path)?;
                std::mem::swap(&mut item.local_unsupported, &mut item.remote_unsupported);
            }
            if let Some(skipped) = &skipped {
                workspace.check_path(&skipped.first_path)?;
                ensure!(
                    skipped.count > 0 && skipped.count <= MAX_MANIFEST_ENTRIES,
                    "invalid skipped entry count"
                );
            }
            scope.control.blocker(blocker);
            scope.control.skipped(skipped);
            scope.control.progress(pending, conflicts, flushed)?;
            let renewal = scope.control.refresh_inbox(inbox.map(PrivateValue::take))?;
            send(
                &mut writer,
                &renewal
                    .map(PrivateValue)
                    .map_or(Reply::Progress, Reply::InboxRenewed),
            )?;
            continue;
        }
        if let Request::Changes(mut changes) = request {
            let scope = paired
                .as_mut()
                .context("change reports require a paired session")?;
            ensure!(
                (1..=MAX_CHANGE_REPORT).contains(&changes.len()),
                "invalid change report size"
            );
            for change in &mut changes {
                workspace.check_path(&change.path)?;
                change.action = match change.action {
                    Action::Send => Action::Receive,
                    Action::Receive => Action::Send,
                    Action::Conflict => Action::Conflict,
                };
                if let Some(conflict) = &mut change.conflict {
                    std::mem::swap(&mut conflict.local, &mut conflict.peer);
                }
            }
            scope.control.changes(changes)?;
            continue;
        }
        if let Request::Receipts { after } = request {
            let scope = receipt_scope
                .as_ref()
                .context("durable receipts require a paired session")?;
            let (proofs, next) = workspace.receipt_page(scope, after)?;
            send(&mut writer, &Reply::Receipts { proofs, next })?;
            continue;
        }
        if let Request::Finish { conflicts } = request {
            ensure!(
                paired.as_ref().is_some_and(|scope| scope.once),
                "unexpected session completion"
            );
            send(&mut writer, &Reply::Finished)?;
            return Ok(Some(conflicts));
        }
        if let Some(scope) = &paired {
            match (&request, scope.direction) {
                (
                    Request::Get { .. }
                    | Request::GetBatch(_)
                    | Request::BeginRead { .. }
                    | Request::ReadChunk { .. },
                    Direction::Receive,
                ) => {
                    bail!("the local root does not send file contents");
                }
                (Request::Basis { .. } | Request::SampledBasis { .. }, Direction::Receive) => {
                    send(&mut writer, &Reply::NoBasis)?;
                    continue;
                }
                (
                    Request::Encoded { .. }
                    | Request::StageReplacement { .. }
                    | Request::Put(_)
                    | Request::StagePut(_)
                    | Request::InstallPut
                    | Request::SeedPair(_)
                    | Request::StageSeedPair(_)
                    | Request::Apply(_)
                    | Request::Reuse { .. }
                    | Request::BeginUpload(_)
                    | Request::UploadChunk { .. }
                    | Request::FinishUpload { .. },
                    Direction::Send,
                ) => {
                    bail!("the local root does not receive changes");
                }
                _ => {}
            }
        }
        if matches!(request, Request::Scan { .. }) {
            notified = false;
        }
        if let Err(error) = handle(
            &mut workspace,
            request,
            &mut streams,
            &mut pending,
            &mut reader,
            &mut writer,
        ) {
            let _ = send(&mut writer, &Reply::Error(format!("{error:#}")));
            return Err(error);
        }
    }
    Ok(None)
}

fn receive_checkpoint(
    workspace: &Workspace,
    reader: &mut impl Read,
    journal: &mut Journal,
    generation: u64,
    count: u64,
    full: bool,
    change_origins: bool,
) -> Result<()> {
    ensure!(
        count <= MAX_MANIFEST_ENTRIES as u64,
        "checkpoint has too many entries"
    );
    workspace.verify_root()?;
    let mut confirmed = Manifest::new();
    let mut deletions = std::collections::BTreeSet::new();
    let guarded = workspace.has_restore_guards();
    let mut remaining = count;
    let mut previous = None::<String>;
    let mut page = Vec::<CheckpointEntry>::new().into_iter();
    let entries = std::iter::from_fn(|| {
        if remaining == 0 {
            return None;
        }
        Some((|| -> Result<CheckpointEntry> {
            if page.len() == 0 {
                let next: Vec<_> = if change_origins {
                    receive(reader)?
                } else {
                    let rows: Vec<(String, Option<Entry>)> = receive(reader)?;
                    rows.into_iter()
                        .map(|(path, value)| (path, value, ChangeOrigin::Unknown))
                        .collect()
                };
                ensure!(
                    (1..=MAX_SCAN_PAGE).contains(&next.len()) && next.len() as u64 <= remaining,
                    "invalid checkpoint page size"
                );
                page = next.into_iter();
            }
            let (path, value, origin) = page.next().context("missing checkpoint entry")?;
            workspace.check_path(&path)?;
            if let Some(entry) = &value {
                entry.validate(&path)?;
            }
            ensure!(
                previous.as_ref().is_none_or(|last| last < &path),
                "unordered checkpoint entries"
            );
            previous = Some(path.clone());
            remaining -= 1;
            if guarded && workspace.protects_restore(&path) {
                if let Some(entry) = &value {
                    confirmed.insert(path.clone(), entry.clone());
                } else {
                    deletions.insert(path.clone());
                }
            }
            Ok((path, value, origin.reversed()))
        })())
    });
    journal.receive_checkpoint(full, generation, entries)?;
    if guarded {
        workspace.confirm_restored(&confirmed, (!full).then_some(&deletions))?;
    }
    Ok(())
}

struct Streams {
    upload: Option<(Upload, Incoming)>,
    download: Option<(cap_std::fs::File, u64)>,
    receipt_scope: Option<Receipt>,
}

fn handle(
    workspace: &mut Workspace,
    request: Request,
    streams: &mut Streams,
    pending: &mut Patch,
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> Result<()> {
    let Streams {
        upload: streaming,
        download: bulk_read,
        receipt_scope,
    } = streams;
    match request {
        Request::Scan { verify } => {
            pending.extend(workspace.refresh(verify, true)?);
            let mut pending = std::mem::take(pending).into_iter();
            loop {
                let entries = pending.by_ref().take(MAX_SCAN_PAGE).collect();
                let more = pending.len() != 0;
                frame(writer, &Reply::Patch { entries, more })?;
                if !more {
                    return Ok(writer.flush()?);
                }
            }
        }
        Request::Get {
            transfer,
            path,
            file,
            before,
            signatures,
        } => {
            file.validate()?;
            if let Some(basis) = &before {
                basis.validate()?;
            }
            let mut body = workspace.open_source(&path, &file)?;
            #[cfg(feature = "fault-injection")]
            crate::pause_at("download_sources_open")?;
            if transfer {
                workspace.report_activity("transferring", 0);
            }
            let content = workspace.choose_content(&path, &mut body, &file, before.as_ref())?;
            frame(writer, &Reply::Ready(content))?;
            send_content(
                &mut body,
                writer,
                file.size,
                before.as_ref().map_or(0, |b| b.size),
                content,
                &signatures,
            )?;
            if transfer {
                workspace.report_activity("transferring", 1);
            }
            Ok(())
        }
        Request::GetBatch(files) => {
            ensure!(
                (2..=MAX_SEED_FILES).contains(&files.len()),
                "invalid download batch size"
            );
            validate_batch_sizes(files.iter().map(|download| &download.file), MAX_LIVE_FILE)?;
            let mut paths = BTreeSet::new();
            let mut inputs = Vec::with_capacity(files.len());
            let mut parents = BTreeMap::new();
            for download in &files {
                ensure!(paths.insert(&download.path), "repeated download path");
                download.file.validate()?;
                inputs.push(workspace.open_batch_file(
                    &download.path,
                    &download.file,
                    &mut parents,
                )?);
            }
            #[cfg(feature = "fault-injection")]
            crate::pause_at("download_sources_open")?;
            workspace.report_activity("transferring", 0);
            frame(writer, &Reply::Batch)?;
            for (download, mut input) in files.iter().zip(inputs) {
                copy_file(&mut input, writer, download.file.size)?;
            }
            writer.flush()?;
            workspace.report_activity("transferring", files.len());
            Ok(())
        }
        Request::Basis { path, file } => {
            file.validate()?;
            send(
                writer,
                &Reply::Basis(delta::signatures(
                    workspace.open_file(&path, &file)?.take(file.size),
                )?),
            )
        }
        Request::SampledBasis {
            path,
            file,
            samples,
        } => {
            file.validate()?;
            ensure!(
                file.size >= delta::REUSE_PROBE_THRESHOLD,
                "invalid sampled differential basis"
            );
            let mut basis = workspace.open_file(&path, &file)?;
            if !delta::basis_matches(&mut basis, file.size, &samples)? {
                return send(writer, &Reply::NoBasis);
            }
            use std::io::{Seek, SeekFrom};
            basis.seek(SeekFrom::Start(0))?;
            send(
                writer,
                &Reply::Basis(delta::signatures(basis.take(file.size))?),
            )
        }
        request @ (Request::Encoded { .. } | Request::StageReplacement { .. }) => {
            let (upload, content, staged) = match request {
                Request::Encoded { upload, content } => (upload, content, false),
                Request::StageReplacement { upload, content } => (upload, content, true),
                _ => unreachable!(),
            };
            ensure!(valid_id(&upload.id), "invalid operation ID");
            if receipt_scope.is_some() {
                workspace.check_receipt_space(1)?;
            }
            upload.file.validate()?;
            if let Some(before) = &upload.before {
                before.validate(&upload.path)?;
            }
            if staged {
                ensure!(
                    upload.file.size > MAX_SMALL_FILE
                        && file_basis(upload.before.as_ref()).is_some(),
                    "staged upload requires a large file replacement"
                );
                crate::crash_at("receiver.before_transfer");
            }
            let incoming = receive_content(
                workspace,
                &upload.path,
                &upload.file,
                upload.before.as_ref(),
                content,
                reader,
            )?;
            let applied = Applied::upload(&upload, receipt_scope.is_some())?;
            let installed = workspace.finish_incoming_after(
                &upload.path,
                &upload.file,
                upload.before.as_ref(),
                incoming,
                applied.recovery(receipt_scope.as_ref()),
                || {
                    if staged {
                        send(writer, &Reply::Staged)?;
                        ensure!(
                            matches!(receive(reader)?, Request::InstallPut),
                            "expected staged replacement install frame"
                        );
                        workspace.verify_root()?;
                    }
                    Ok(())
                },
            )?;
            record_application(
                workspace,
                [applied],
                pending,
                writer,
                receipt_scope.as_ref(),
                installed,
            )
        }
        Request::Put(files) => {
            if receipt_scope.is_some() {
                workspace.check_receipt_space(1)?;
            }
            let incoming =
                receive_upload(workspace, files, reader, false, receipt_scope.is_some())?;
            let applied = install_upload(workspace, incoming, receipt_scope.as_ref())?;
            record_upload(workspace, applied, pending, writer)
        }
        Request::StagePut(files) => {
            ensure!(
                (2..=MAX_BATCH_FILES).contains(&files.len())
                    && files
                        .iter()
                        .all(|upload| matches!(upload.before, Some(Entry::File(_)))),
                "staged upload requires a batch of file replacements"
            );
            if receipt_scope.is_some() {
                workspace.check_receipt_space(1)?;
            }
            let incoming =
                receive_upload(workspace, files, reader, false, receipt_scope.is_some())?;
            let applied =
                install_upload_after(workspace, incoming, receipt_scope.as_ref(), || {
                    crate::crash_at("receiver.waiting_for_batch_install");
                    ensure!(
                        matches!(receive(reader)?, Request::InstallPut),
                        "expected staged upload install frame"
                    );
                    Ok(())
                })?;
            record_upload(workspace, applied, pending, writer)
        }
        Request::InstallPut => bail!("no staged upload waiting for install"),
        request @ (Request::SeedPair(_) | Request::StageSeedPair(_)) => {
            let (files, gated) = match request {
                Request::SeedPair(files) => (files, false),
                Request::StageSeedPair(files) => (files, true),
                _ => unreachable!(),
            };
            let paired = receipt_scope.is_some();
            if paired {
                workspace.check_receipt_space(2)?;
            }
            let first = receive_upload(workspace, files, reader, true, paired)?;
            if gated {
                crate::crash_at("receiver.waiting_for_seed_install");
                ensure!(
                    matches!(receive(reader)?, Request::InstallPut),
                    "expected staged seed install frame"
                );
            }
            let (applied, next) = std::thread::scope(|scope| {
                let target = &*workspace;
                let scope_key = receipt_scope.as_ref();
                let install = scope.spawn(move || install_upload(target, first, scope_key));
                let next = (|| {
                    let Request::Put(files) = receive(reader)? else {
                        bail!("expected the second seed upload");
                    };
                    receive_upload(target, files, reader, true, paired)
                })();
                let applied = install
                    .join()
                    .map_err(|_| anyhow::anyhow!("seed installation worker panicked"))??;
                Ok::<_, anyhow::Error>((applied, next))
            })?;
            record_upload(workspace, applied, pending, writer)?;
            let applied = install_upload(workspace, next?, receipt_scope.as_ref())?;
            record_upload(workspace, applied, pending, writer)
        }
        Request::Apply(operations) => {
            ensure!(
                (1..=MAX_METADATA_BATCH).contains(&operations.len()),
                "invalid metadata batch size"
            );
            if receipt_scope.is_some() {
                workspace.check_receipt_space(1)?;
            }
            let mut ids = BTreeSet::new();
            for operation in &operations {
                ensure!(
                    valid_id(&operation.id)
                        && valid_id(&operation.root)
                        && ids.insert(&operation.id),
                    "invalid or repeated operation identity"
                );
                workspace.check_path(&operation.path)?;
            }
            let mut applied = Vec::with_capacity(operations.len());
            let mut installed = Vec::new();
            for operation in operations {
                let entry = Applied::new(
                    &operation.id,
                    &operation.path,
                    &operation.before,
                    operation.after,
                    receipt_scope.is_some(),
                )?;
                match workspace.apply_recorded(
                    &operation.path,
                    operation.before.as_ref(),
                    entry.entry.as_ref(),
                    entry.recovery(receipt_scope.as_ref()),
                ) {
                    Ok(record) => installed.extend(record),
                    Err(error) => {
                        if !applied.is_empty() {
                            persist_application(
                                workspace,
                                applied,
                                pending,
                                receipt_scope.as_ref(),
                            )?;
                            workspace.cleanup_installs(installed)?;
                        }
                        return Err(error);
                    }
                }
                applied.push(entry);
            }
            record_application(
                workspace,
                applied,
                pending,
                writer,
                receipt_scope.as_ref(),
                installed,
            )
        }
        Request::Reuse { upload, basis } => {
            ensure!(
                valid_id(&upload.id) && upload.before.is_none(),
                "invalid reuse operation"
            );
            if receipt_scope.is_some() {
                workspace.check_receipt_space(1)?;
            }
            let mut source = workspace.open_file(&basis, &upload.file)?;
            let applied = Applied::upload(&upload, receipt_scope.is_some())?;
            let mut incoming = workspace.begin_incoming(&upload.path, &upload.file)?;
            incoming.receive(upload.file.size, &mut source)?;
            let installed = workspace.finish_incoming_after(
                &upload.path,
                &upload.file,
                None,
                incoming,
                applied.recovery(receipt_scope.as_ref()),
                || Ok(()),
            )?;
            record_application(
                workspace,
                [applied],
                pending,
                writer,
                receipt_scope.as_ref(),
                installed,
            )
        }
        Request::BeginUpload(upload) => {
            ensure!(
                streaming.is_none(),
                "only one upload may be staged per session"
            );
            ensure!(
                valid_id(&upload.id) && upload.before.is_none(),
                "invalid bulk upload"
            );
            let incoming = workspace.begin_incoming(&upload.path, &upload.file)?;
            *streaming = Some((upload, incoming));
            send(writer, &Reply::Ready(Content::Whole))
        }
        Request::UploadChunk { id, size } => {
            ensure!(
                (1..=STREAM_CHUNK).contains(&size),
                "invalid bulk upload length"
            );
            let Some((upload, incoming)) = streaming.as_mut() else {
                bail!("no matching bulk upload")
            };
            ensure!(upload.id == id, "bulk upload operation does not match");
            incoming.receive(size, reader)
        }
        Request::FinishUpload { id } => {
            let Some((upload, incoming)) = streaming.take() else {
                bail!("no matching bulk upload")
            };
            ensure!(upload.id == id, "bulk upload operation does not match");
            if receipt_scope.is_some() {
                workspace.check_receipt_space(1)?;
            }
            let applied = Applied::upload(&upload, receipt_scope.is_some())?;
            let installed = workspace.finish_incoming_after(
                &upload.path,
                &upload.file,
                None,
                incoming,
                applied.recovery(receipt_scope.as_ref()),
                || Ok(()),
            )?;
            record_application(
                workspace,
                [applied],
                pending,
                writer,
                receipt_scope.as_ref(),
                installed,
            )
        }
        Request::BeginRead { path, file } => {
            ensure!(bulk_read.is_none(), "a bulk source is already open");
            file.validate()?;
            *bulk_read = Some((workspace.open_source(&path, &file)?, file.size));
            workspace.report_activity("transferring", 0);
            send(writer, &Reply::Ready(Content::Whole))
        }
        Request::ReadChunk { size } => {
            let (source, remaining) = bulk_read.as_mut().context("no matching bulk source")?;
            ensure!(
                (1..=STREAM_CHUNK.min(*remaining)).contains(&size),
                "invalid bulk read range"
            );
            frame(writer, &Reply::Chunk)?;
            copy_file(source, writer, size)?;
            writer.flush()?;
            *remaining -= size;
            if *remaining == 0 {
                *bulk_read = None;
                workspace.report_activity("transferring", 1);
            }
            Ok(())
        }
        Request::Barrier => send(writer, &Reply::Barrier(workspace.advance()?)),
        Request::Finish { .. } => bail!("unexpected session completion"),
        Request::Receipts { .. } => bail!("unexpected receipt request"),
        Request::InboxHandoff(_) | Request::Progress { .. } => bail!("unexpected peer progress"),
        Request::Changes(_) => bail!("unexpected peer change report"),
        Request::ConflictResult(_) => bail!("unexpected peer conflict result"),
        Request::Checkpoint { .. } => bail!("unexpected peer checkpoint"),
        Request::Hello { .. } => bail!("unexpected Fileroach handshake"),
    }
}

struct Applied {
    path: String,
    entry: Option<Entry>,
    proof: Option<Receipt>,
}

impl Applied {
    fn recovery(&self, scope: Option<&Receipt>) -> Option<RecoveryReceipt> {
        scope.zip(self.proof).map(|(scope, proof)| RecoveryReceipt {
            scope: *scope,
            proof,
        })
    }

    fn upload(upload: &Upload, paired: bool) -> Result<Self> {
        Self::new(
            &upload.id,
            &upload.path,
            &upload.before,
            Some(Entry::File(upload.file.clone())),
            paired,
        )
    }

    fn new(
        id: &str,
        path: &str,
        before: &Option<Entry>,
        entry: Option<Entry>,
        paired: bool,
    ) -> Result<Self> {
        let proof = paired
            .then(|| operation_receipt(id, path, before, &entry))
            .transpose()?;
        Ok(Self {
            path: path.to_owned(),
            entry,
            proof,
        })
    }
}

fn persist_application(
    workspace: &mut Workspace,
    applied: impl IntoIterator<Item = Applied>,
    pending: &mut Patch,
    scope: Option<&Receipt>,
) -> Result<u64> {
    let mut proofs = Vec::new();
    for Applied { path, entry, proof } in applied {
        workspace.report_activity("transferring", 1);
        proofs.extend(proof);
        pending.remove(&path);
        workspace.remember(&path, entry)?;
    }
    match scope {
        Some(scope) => workspace.advance_receipts(scope, &proofs),
        None => workspace.advance(),
    }
}

fn record_application(
    workspace: &mut Workspace,
    applied: impl IntoIterator<Item = Applied>,
    pending: &mut Patch,
    writer: &mut impl Write,
    scope: Option<&Receipt>,
    installed: impl IntoIterator<Item = Installed>,
) -> Result<()> {
    let generation = persist_application(workspace, applied, pending, scope)?;
    workspace.cleanup_installs(installed)?;
    acknowledge_application(writer, generation)
}

fn acknowledge_application(writer: &mut impl Write, generation: u64) -> Result<()> {
    crate::crash_at("receiver.before_ack");
    send(writer, &Reply::Done { generation })?;
    crate::crash_at("receiver.after_ack");
    Ok(())
}

pub(crate) fn operation_receipt(
    id: &str,
    path: &str,
    before: &Option<Entry>,
    after: &Option<Entry>,
) -> Result<[u8; 32]> {
    let record = serde_json::to_vec(&(id, path, before, after))?;
    Ok(Sha256::digest(record).into())
}

fn validate_batch_sizes<'a>(
    files: impl IntoIterator<Item = &'a Snapshot>,
    file_limit: u64,
) -> Result<()> {
    let mut total = 0;
    for file in files {
        ensure!(file.size <= file_limit, "oversized file in batch");
        total += file.size;
    }
    ensure!(total <= MAX_BATCH_BYTES, "oversized file batch");
    Ok(())
}

fn uploads(operations: &[Operation]) -> Vec<Upload> {
    operations
        .iter()
        .map(|operation| Upload {
            id: operation.id.clone(),
            path: operation.path.clone(),
            file: match &operation.after {
                Some(Entry::File(file)) => file.clone(),
                _ => unreachable!("upload needs a file"),
            },
            before: operation.before.clone(),
        })
        .collect()
}

fn receive_upload(
    workspace: &Workspace,
    files: Vec<Upload>,
    reader: &mut impl Read,
    seed: bool,
    paired: bool,
) -> Result<IncomingBatch> {
    let fresh = files.iter().all(|file| file.before.is_none());
    ensure!(
        (1..=MAX_SEED_FILES).contains(&files.len())
            && ((!seed && files.len() <= MAX_BATCH_FILES) || fresh),
        "invalid upload batch size or seed destination"
    );
    if seed || files.len() > 1 {
        let file_limit = if fresh { MAX_SEED_FILE } else { MAX_LIVE_FILE };
        validate_batch_sizes(files.iter().map(|upload| &upload.file), file_limit)?;
    }
    let mut ids = BTreeSet::new();
    let mut paths = BTreeSet::new();
    workspace.verify_root()?;
    for draft in &files {
        ensure!(
            valid_id(&draft.id) && ids.insert(&draft.id),
            "invalid or repeated operation ID"
        );
        ensure!(paths.insert(&draft.path), "repeated upload destination");
        workspace.check_path(&draft.path)?;
        draft.file.validate()?;
        if let Some(before) = &draft.before {
            before.validate(&draft.path)?;
        }
    }
    crate::crash_at("receiver.before_transfer");
    stage_uploads(workspace, files, reader, paired, paired && seed)
}

struct IncomingBatch {
    key: Option<String>,
    files: Vec<(Upload, Incoming)>,
    cold_seed: bool,
}

fn stage_uploads(
    workspace: &Workspace,
    files: Vec<Upload>,
    reader: &mut impl Read,
    paired: bool,
    cold_seed: bool,
) -> Result<IncomingBatch> {
    stage_from(workspace, files, paired, cold_seed, |upload, staged| {
        staged.receive(upload.file.size, reader)
    })
}

// The verified spool is in sorted manifest order. Flush before skipping
// a body or applying a non-file so the read cursor always matches the batch.
#[derive(Default)]
pub(super) struct DeliveryFiles {
    uploads: Vec<Upload>,
    bytes: u64,
}
impl DeliveryFiles {
    pub(super) fn push(
        &mut self,
        ws: &Workspace,
        source: &mut std::fs::File,
        path: &str,
        file: &Snapshot,
        before: Option<&Entry>,
    ) -> Result<()> {
        if self.uploads.len() == MAX_BATCH_FILES || file.size > MAX_BATCH_BYTES - self.bytes {
            self.finish(ws, source)?;
        }
        if file.size > MAX_BATCH_BYTES || !matches!(before, None | Some(Entry::File(_))) {
            return ws.put(path, file, before, source);
        }
        self.bytes += file.size;
        self.uploads.push(Upload {
            id: String::new(),
            path: path.to_owned(),
            file: file.clone(),
            before: before.cloned(),
        });
        Ok(())
    }
    pub(super) fn finish(&mut self, ws: &Workspace, source: &mut std::fs::File) -> Result<()> {
        if self.uploads.is_empty() {
            return Ok(());
        }
        let batch = stage_uploads(ws, std::mem::take(&mut self.uploads), source, false, false)?;
        install_batch(ws, batch, None, || ws.check_active())?;
        self.bytes = 0;
        Ok(())
    }
}

fn stage_from(
    workspace: &Workspace,
    files: Vec<Upload>,
    paired: bool,
    cold_seed: bool,
    mut fill: impl FnMut(&Upload, &mut Incoming) -> Result<()>,
) -> Result<IncomingBatch> {
    let bytes = files.iter().try_fold(0u64, |total, upload| {
        total
            .checked_add(upload.file.size)
            .context("staging size overflow")
    })?;
    workspace.check_staging_budget(bytes, bytes)?;
    let key = (files.len() > 1
        && (paired || files.iter().any(|file| file.before.is_some()))
        && files
            .iter()
            .all(|file| matches!(file.before, None | Some(Entry::File(_)))))
    .then(|| crate::workspace::random_id().map(|id| format!("batch-direct-{id}")))
    .transpose()?;
    let mut incoming = Vec::with_capacity(files.len());
    for (index, upload) in files.into_iter().enumerate() {
        let name = key
            .as_ref()
            .filter(|_| paired || upload.before.is_some())
            .map(|key| format!("{key}-{index}.payload"));
        let mut staged = workspace.stage_incoming_as(&upload.file, name)?;
        fill(&upload, &mut staged)?;
        incoming.push((upload, staged));
    }
    Ok(IncomingBatch {
        key,
        files: incoming,
        cold_seed,
    })
}

fn install_upload(
    workspace: &Workspace,
    incoming: IncomingBatch,
    scope: Option<&Receipt>,
) -> Result<AppliedBatch> {
    install_upload_after(workspace, incoming, scope, || Ok(()))
}

struct AppliedBatch {
    entries: Vec<Applied>,
    generation: Option<u64>,
}

fn install_upload_after(
    workspace: &Workspace,
    incoming: IncomingBatch,
    scope: Option<&Receipt>,
    authorize: impl FnOnce() -> Result<()>,
) -> Result<AppliedBatch> {
    let entries = incoming
        .files
        .iter()
        .map(|(upload, _)| Applied::upload(upload, scope.is_some()))
        .collect::<Result<Vec<_>>>()?;
    let proofs: Vec<_> = entries.iter().filter_map(|entry| entry.proof).collect();
    let evidence = scope.map(|scope| BatchEvidence {
        scope,
        proofs: &proofs,
    });
    let generation = install_batch(workspace, incoming, evidence, authorize)?;
    Ok(AppliedBatch {
        entries,
        generation,
    })
}

fn record_upload(
    workspace: &mut Workspace,
    batch: AppliedBatch,
    pending: &mut Patch,
    writer: &mut impl Write,
) -> Result<()> {
    if let Some(generation) = batch.generation {
        workspace.report_activity("transferring", batch.entries.len());
        for entry in batch.entries {
            pending.remove(&entry.path);
            workspace.remember(&entry.path, entry.entry)?;
        }
        acknowledge_application(writer, generation)
    } else {
        record_application(workspace, batch.entries, pending, writer, None, [])
    }
}

fn install_batch(
    workspace: &Workspace,
    batch: IncomingBatch,
    evidence: Option<BatchEvidence<'_>>,
    authorize: impl FnOnce() -> Result<()>,
) -> Result<Option<u64>> {
    let IncomingBatch {
        key,
        files: mut incoming,
        cold_seed,
    } = batch;
    if incoming.len() == 1
        || incoming
            .iter()
            .any(|(file, _)| !matches!(file.before, None | Some(Entry::File(_))))
    {
        authorize()?;
        let mut installed = Vec::new();
        for (index, (file, staged)) in incoming.into_iter().enumerate() {
            let receipt = evidence.map(|evidence| RecoveryReceipt {
                scope: *evidence.scope,
                proof: evidence.proofs[index],
            });
            installed.extend(workspace.finish_incoming_after(
                &file.path,
                &file.file,
                file.before.as_ref(),
                staged,
                receipt,
                || Ok(()),
            )?);
        }
        let generation = evidence
            .map(|evidence| workspace.advance_receipts(evidence.scope, evidence.proofs))
            .transpose()?;
        workspace.cleanup_installs(installed)?;
        return Ok(generation);
    }
    let replacing = incoming.iter().any(|(upload, _)| upload.before.is_some());
    let sync = workspace.prepare_batch_sync(
        incoming.iter().map(|(_, staged)| staged),
        replacing,
        evidence.is_some(),
        cold_seed,
    )?;
    let workers = sync.file_workers;
    let group_size = incoming.len().div_ceil(workers);
    let jobs: Vec<_> = (0..workers)
        .map(|_| {
            let count = incoming.len().min(group_size);
            incoming.drain(..count).collect::<Vec<_>>()
        })
        .filter(|group| !group.is_empty())
        .collect();
    let prepared = std::thread::scope(|scope| -> Result<_> {
        let mut handles = Vec::new();
        for group in jobs {
            handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                group
                    .into_iter()
                    .map(|(file, staged)| {
                        staged.seal_file(
                            file.path,
                            file.file,
                            file.before,
                            evidence.is_some(),
                            !sync.group_seed_data,
                        )
                    })
                    .collect::<Result<Vec<_>>>()
            })?);
        }
        let mut prepared = Vec::new();
        for handle in handles {
            let job = handle
                .join()
                .map_err(|_| anyhow::anyhow!("file installation worker panicked"))??;
            prepared.extend(job);
        }
        Ok(prepared)
    })?;
    authorize()?;
    workspace.finish_batch(prepared, key.as_deref(), evidence, sync)
}

fn send_content(
    body: &mut impl Read,
    writer: &mut impl Write,
    size: u64,
    before_size: u64,
    content: Content,
    signatures: &[Signature],
) -> Result<()> {
    match content {
        Content::Whole => copy_file(body, writer, size)?,
        Content::Append => copy_file(body, writer, size - before_size)?,
        Content::Delta => delta::encode(body, writer, size, before_size, signatures)?,
        Content::Compressed => delta::encode_compressed(body, writer, size)?,
    }
    writer.flush()?;
    Ok(())
}

fn receive_content(
    workspace: &Workspace,
    path: &str,
    file: &Snapshot,
    before: Option<&Entry>,
    content: Content,
    reader: &mut impl Read,
) -> Result<Incoming> {
    let reserved = if content == Content::Append {
        0
    } else {
        file.size
    };
    let mut target = workspace.begin_incoming_with_space(path, file, reserved)?;
    match content {
        Content::Whole => target.receive(file.size, reader)?,
        Content::Compressed => {
            let mut data = delta::Decode::new(reader, io::Cursor::new([]), 0, file.size);
            target.receive(file.size, &mut data)?;
        }

        Content::Append | Content::Delta => {
            let before = before.context("differential transfer has no destination basis")?;
            let basis = file_basis(Some(before)).context("differential basis is not a file")?;
            let basis_file = workspace.open_file(path, basis)?;
            match content {
                Content::Append => {
                    target.receive_append(basis.size, basis_file, reader)?;
                }
                Content::Delta => {
                    let mut data = delta::Decode::new(reader, basis_file, basis.size, file.size);
                    target.receive(file.size, &mut data)?;
                }
                Content::Whole | Content::Compressed => unreachable!(),
            }
        }
    }
    Ok(target)
}

fn file_basis(entry: Option<&Entry>) -> Option<&Snapshot> {
    match entry {
        Some(Entry::File(file)) => Some(file),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Direction, SyncSession};
    use std::{fs, io::BufReader, os::unix::net::UnixStream, thread};

    #[test]
    fn manifest_memory_counts_replacements_and_deletions() {
        let mut peer = Peer::new(io::Cursor::new([]), io::sink());
        let path = "documents".to_owned();
        let base_bytes = manifest_entry_bytes(path.len(), Some(&Entry::Directory));
        peer.remember(path.clone(), Some(Entry::Directory));
        assert_eq!(peer.manifest_bytes, base_bytes);
        peer.remember(path.clone(), Some(Entry::Symlink("other".to_owned())));
        assert_eq!(peer.manifest_bytes, base_bytes + "other".len());
        peer.remember(path, None);
        assert_eq!(peer.manifest_bytes, 0);
    }

    #[test]
    fn a_scan_cannot_grow_the_cached_manifest_past_its_limit() {
        let mut replies = Vec::new();
        frame(
            &mut replies,
            &Reply::Patch {
                entries: BTreeMap::from([("documents".to_owned(), Some(Entry::Directory))]),
                more: false,
            },
        )
        .unwrap();
        let mut peer = Peer::new(io::Cursor::new(replies), io::sink());
        peer.manifest_bytes = MAX_MANIFEST_BYTES;
        let error = peer.scan(false, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("peer workspace exceeds the manifest limit")
        );
    }

    #[test]
    fn idle_download_credits_follow_receive_pacing() {
        let start = Instant::now();
        let mut credits = DownloadCredits::new();
        for chunk in 0..=2 {
            credits.receive(DOWNLOAD_CHUNK, start + Duration::from_millis(chunk * 5));
        }
        assert_eq!(credits.limit, 16);

        for chunk in 1..=8 {
            credits.receive(
                DOWNLOAD_CHUNK,
                start + Duration::from_millis(10 + chunk * 40),
            );
        }
        assert_eq!(credits.limit, DOWNLOAD_WINDOW);

        for chunk in 1..=2 {
            credits.receive(DOWNLOAD_CHUNK, start + Duration::from_millis(330 + chunk));
        }
        assert_eq!(credits.limit, MAX_DOWNLOAD_WINDOW);
    }

    struct DropAcknowledgement {
        stream: UnixStream,
        enabled: bool,
        disconnected: bool,
    }

    impl Write for DropAcknowledgement {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.enabled && bytes.starts_with(b"{\"Done\":") {
                self.disconnected = true;
                self.stream.shutdown(std::net::Shutdown::Both)?;
            }
            if self.disconnected {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.stream.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }

    fn session(
        local: &Path,
        remote: &Path,
        drop_ack: bool,
        run: impl FnOnce(&mut SyncSession<BufReader<UnixStream>, UnixStream>),
    ) {
        let (client, server) = UnixStream::pair().unwrap();
        thread::scope(|scope| {
            let agent = scope.spawn(move || {
                let reader = BufReader::new(server.try_clone().unwrap());
                let writer = DropAcknowledgement {
                    stream: server,
                    enabled: drop_ack,
                    disconnected: false,
                };
                serve(remote, reader, writer)
            });
            let peer = Peer::new(BufReader::new(client.try_clone().unwrap()), client);
            let mut session = SyncSession::new(local, peer, &[], Direction::Both).unwrap();
            run(&mut session);
            drop(session);
            assert_eq!(agent.join().unwrap().is_err(), drop_ack);
        });
    }

    #[test]
    fn live_batch_limit_is_negotiated_and_bounded() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = Workspace::open(root.path(), &[])?;
        for (advertised, expected) in [(None, MAX_SMALL_FILE), (Some(u64::MAX), MAX_LIVE_FILE)] {
            let mut hello = serde_json::json!({"version":VERSION,"id":"other","generation":0});
            if let Some(limit) = advertised {
                hello["batch_file_limit"] = limit.into();
            }
            let mut data = Vec::new();
            frame(&mut data, &serde_json::json!({"Hello":hello}))?;
            let mut peer = Peer::new(io::Cursor::new(data), io::sink());
            peer.hello(&workspace, &[], None)?;
            assert_eq!(peer.batch_file_limit, expected);
        }
        Ok(())
    }

    #[test]
    fn medium_replacements_batch_in_both_directions() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        session(local.path(), remote.path(), false, |sync| {
            for name in ["a", "b"] {
                fs::write(local.path().join(name), name).unwrap();
            }
            sync.sync(false).unwrap();
            let generation = sync.peer.generation;
            let contents = vec![42; MAX_SMALL_FILE as usize + 1];
            for name in ["a", "b"] {
                fs::write(local.path().join(name), &contents).unwrap();
            }
            assert_eq!(sync.sync(false).unwrap().len(), 2);
            assert_eq!(sync.peer.generation, generation + 1);
            let revised = vec![43; MAX_LIVE_FILE as usize];
            for name in ["a", "b"] {
                assert_eq!(fs::read(remote.path().join(name)).unwrap(), contents);
                fs::write(remote.path().join(name), &revised).unwrap();
            }
            assert_eq!(sync.sync(false).unwrap().len(), 2);
            for name in ["a", "b"] {
                assert_eq!(fs::read(local.path().join(name)).unwrap(), revised);
            }
        });
    }

    #[test]
    fn an_older_generation_cannot_propagate_a_deletion() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        fs::write(local.path().join("file"), "current").unwrap();
        session(local.path(), remote.path(), false, |sync| {
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Send);
        });
        fs::remove_file(remote.path().join("file")).unwrap();
        fs::write(
            remote.path().join(".fileroach/generation"),
            0u64.to_be_bytes(),
        )
        .unwrap();
        session(local.path(), remote.path(), false, |sync| {
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Send);
        });
        assert_eq!(
            fs::read_to_string(remote.path().join("file")).unwrap(),
            "current"
        );
    }

    #[test]
    fn frame_limits_are_checked_before_allocating_the_payload() {
        let oversize = ((MAX_FRAME as u32) + 1).to_be_bytes();
        assert!(receive::<_, Request>(&mut oversize.as_slice()).is_err());
        assert!(receive::<_, Request>(&mut [0, 0, 0, 1, 0xff].as_slice()).is_err());
        assert!(receive::<_, Request>(&mut [0, 0, 0, 9, b'"'].as_slice()).is_err());
    }

    #[test]
    fn a_lost_acknowledgement_cannot_overwrite_a_later_edit() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let left = local.path().join("file");
        let right = remote.path().join("file");
        fs::write(&left, "original").unwrap();
        session(local.path(), remote.path(), false, |sync| {
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Send);
        });

        fs::write(&left, "uploaded").unwrap();
        session(local.path(), remote.path(), true, |sync| {
            assert!(sync.sync(false).is_err());
        });
        assert_eq!(fs::read_to_string(&right).unwrap(), "uploaded");
        fs::write(&left, "original").unwrap();
        session(local.path(), remote.path(), false, |sync| {
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Conflict);
            assert_eq!(fs::read_to_string(&left).unwrap(), "original");
            fs::write(&right, "original").unwrap();
            assert!(sync.sync(false).unwrap().is_empty());
            fs::write(&left, "resolved").unwrap();
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Send);
        });
        assert_eq!(fs::read_to_string(&right).unwrap(), "resolved");
    }

    #[test]
    fn a_lost_seed_acknowledgment_keeps_the_lookahead_uncertain() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let names: Vec<_> = (0..=2 * MAX_SEED_FILES)
            .map(|index| format!("file-{index:04}"))
            .collect();
        for name in &names {
            fs::write(local.path().join(name), "seed").unwrap();
        }
        session(local.path(), remote.path(), true, |sync| {
            assert!(sync.sync(false).is_err());
        });
        assert!(remote.path().join(&names[MAX_SEED_FILES - 1]).exists());
        assert!(!remote.path().join(&names[MAX_SEED_FILES]).exists());
        fs::write(remote.path().join(&names[0]), "peer edit").unwrap();

        session(local.path(), remote.path(), false, |sync| {
            let changes = sync.sync(false).unwrap();
            assert_eq!(changes.len(), MAX_SEED_FILES + 2);
            assert_eq!(changes[0].path, names[0]);
            assert_eq!(changes[0].action, Action::Conflict);
            for (change, name) in changes[1..=MAX_SEED_FILES]
                .iter()
                .zip(&names[MAX_SEED_FILES..2 * MAX_SEED_FILES])
            {
                assert_eq!(&change.path, name);
                assert_eq!(change.action, Action::Conflict);
            }
            let last = changes.last().unwrap();
            assert_eq!(last.path, names[2 * MAX_SEED_FILES]);
            assert_eq!(last.action, Action::Send);
        });
        assert_eq!(
            fs::read_to_string(remote.path().join(&names[0])).unwrap(),
            "peer edit"
        );
    }
}
