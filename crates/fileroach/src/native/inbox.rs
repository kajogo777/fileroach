//! Receiver-owned, append-only streams negotiated on the confirmed live channel.
use super::*;
use fileroach_core::DeliveryState;
use sha2::{Digest, Sha256};
mod budget;
mod provider;
mod stream;
use std::os::unix::fs::MetadataExt;
use stream::{Chain, Stage};
use zeroize::{Zeroize, Zeroizing};

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
fn object(prefix: &str, kind: usize) -> String {
    format!("fr2-{prefix}-{}", if kind == 0 { "data" } else { "commit" })
}
fn random() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow::anyhow!("inbox entropy unavailable"))?;
    Ok(hex::encode(bytes))
}

#[derive(Serialize, Deserialize)]
pub(super) struct Replica {
    #[serde(flatten)]
    pub state: ReplicaState,
    #[serde(default)]
    pub inbox_v2: bool,
    #[serde(default)]
    pub offer: bool,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    prefix: String,
    issued: u64,
    until: u64,
    urls: Vec<String>,
    blob: Option<String>,
}
impl Drop for Grant {
    fn drop(&mut self) {
        self.urls.zeroize();
    }
}
impl Grant {
    // Clock offsets must not lengthen the provider's advertised lifetime,
    // nor prevent reloading a frozen upload after a local clock adjustment.
    fn received(mut self, prefix: &str, local_now: u64) -> Result<Self> {
        self.validate(prefix)?;
        if self.until != 0 {
            let lifetime = self.until - self.issued;
            self.until = self.until.min(local_now.saturating_add(lifetime));
            self.issued = self.issued.min(local_now);
        }
        Ok(self)
    }

    fn active(&self, prefix: &str) -> Result<()> {
        self.validate(prefix)?;
        ensure!(
            self.urls.len() == 2 && self.until > now()?,
            "inbox grant unavailable or expired"
        );
        Ok(())
    }

    fn validate(&self, prefix: &str) -> Result<()> {
        ensure!(
            prefix.len() == 32
                && prefix.bytes().all(|b| b.is_ascii_hexdigit())
                && self.prefix == prefix
                && ((self
                    .until
                    .checked_sub(self.issued)
                    .is_some_and(|ttl| (1..=86400).contains(&ttl))
                    && self.urls.len() == 2
                    && self.urls.iter().all(|s| (1..=8192).contains(&s.len())))
                    || (self.until == 0 && self.urls.is_empty())),
            "invalid inbox grant"
        );
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Cursor {
    prefix: String,
    replica: String,
    ignore: Vec<IgnoreRule>,
    binding: [u8; 32],
    local_policy: [u8; 32],
    confirmed: bool,
    chain: Chain,
    previous: [u8; 32],
    next: u64,
    #[serde(deserialize_with = "fileroach_core::deserialize_delivery_state")]
    applied: DeliveryState,
    installing: Option<[u8; 32]>,
    original: Option<[u8; 32]>,
    grant: Option<Grant>,
    stage: Option<Stage>,
    last_receipt: Option<String>,
    until: u64,
}
// Buffered cursor I/O must also clear scratch copies on early returns.
struct PrivateReader {
    file: fs::File,
    buf: Zeroizing<[u8; 8192]>,
    start: usize,
    end: usize,
}
impl Read for PrivateReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.start == self.end {
            self.end = self.file.read(&mut self.buf[..])?;
            self.start = 0;
        }
        let n = out.len().min(self.end - self.start);
        out[..n].copy_from_slice(&self.buf[self.start..self.start + n]);
        self.start += n;
        Ok(n)
    }
}
struct PrivateWriter<'a> {
    file: &'a fs::File,
    bytes: Zeroizing<Vec<u8>>,
}
impl Write for PrivateWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.bytes.capacity() - self.bytes.len() {
            self.flush()?;
        }
        if buf.len() >= self.bytes.capacity() {
            fileroach_core::check_staging_space(self.file, buf.len() as u64)
                .map_err(io::Error::other)?;
            return self.file.write(buf);
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        fileroach_core::check_staging_space(self.file, self.bytes.len() as u64)
            .map_err(io::Error::other)?;
        self.file.write_all(&self.bytes)?;
        self.bytes.zeroize();
        self.file.flush()
    }
}

impl Cursor {
    // The workspace lock protects installation. Serialize cursor reads and
    // retries as well, including across services using different config files.
    pub(super) fn lock(path: &Path) -> Result<fs::File> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600)
            .open(path.with_extension("lock"))?;
        file.try_lock()
            .context("durable sync stream already in use")?;
        Ok(file)
    }

    fn load(path: &Path) -> Result<Option<Self>> {
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                // SAFETY: geteuid has no preconditions.
                && metadata.uid() == unsafe { libc::geteuid() }
                && metadata.mode() & 0o077 == 0
                && metadata.len() <= 2 * 1024 * 1024 * 1024,
            "invalid inbox cursor file"
        );
        let cursor: Self = serde_json::from_reader(PrivateReader {
            file,
            buf: Zeroizing::new([0; 8192]),
            start: 0,
            end: 0,
        })?;
        ensure!(
            cursor.prefix.len() == 32 && cursor.prefix.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid stream prefix"
        );
        if let Some(grant) = &cursor.grant {
            grant.validate(&cursor.prefix)?;
            ensure!(
                cursor.next > 0 || !matches!(cursor.stage, Some(Stage::Commit)),
                "invalid pending sequence"
            );
        }
        Ok(Some(cursor))
    }

    fn save(&self, path: &Path) -> Result<()> {
        Self::replace(path, |writer| {
            serde_json::to_writer(writer, self)?;
            Ok(())
        })
    }

    fn replace(path: &Path, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
        // All writes for this stream hold the exclusive root lease. Reclaim
        // any interrupted staging file on the next attempt, including secrets.
        let tmp = path.with_added_extension("writing");
        match fs::remove_file(&tmp) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        // A failed write must leave the last durable cursor intact without
        // leaking a new partial manifest on every background retry.
        let result = (|| -> Result<()> {
            let mut writer = PrivateWriter {
                file: &file,
                bytes: Zeroizing::new(Vec::with_capacity(8192)),
            };
            write(&mut writer)?;
            writer.flush()?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(tmp);
            return Err(error);
        }
        fs::File::open(path.parent().unwrap())?.sync_all()?;
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
enum Renewal {
    Offer(Grant),
    Stored { prefix: String, until: u64 },
}

#[derive(Default)]
pub(super) struct Delivery {
    send: Option<Cursor>,
    sender_file: Option<PathBuf>,
    published: Option<u64>,
    applied: Option<u64>,
    outstanding: bool,
    checked: bool,
    offered_until: Option<u64>,
    prefix: Option<String>,
    pending: Option<(Cursor, PathBuf)>,
    established: bool,
    receiver_file: Option<PathBuf>,
    retire_receiver: Option<PathBuf>,
    awaiting: Option<u64>,
    unconfirmed: bool,
    renewal: Option<Renewal>,
    notified: bool,
    renew: u64,
    next_scan: u64,
    next_read: u64,
    error: Option<String>,
}

impl Delivery {
    pub(super) fn handoff(&self) -> Option<&str> {
        if self.established {
            return None;
        }
        self.pending
            .as_ref()
            .map(|(c, _)| c.prefix.as_str())
            .or_else(|| self.send.as_ref().map(|c| c.prefix.as_str()))
    }

    // Each side persists its receiving cursor before sending the first
    // settled Progress request (coordinator) or reply (follower).
    pub(super) fn persist_offer(&mut self) -> Result<()> {
        if let Some((cursor, path)) = &self.pending {
            let previous = Cursor::load(path)?.map(|old| old.prefix);
            cursor.save(path)?;
            if let Some(prefix) = previous
                && prefix != cursor.prefix
            {
                let _ = fs::remove_file(stream::history_path(path, &prefix));
            }
            self.pending = None;
        }
        Ok(())
    }

    // The inbound request or reply proves the peer persisted its cursor.
    pub(super) fn acknowledge_offer(&mut self) -> Result<()> {
        debug_assert!(self.pending.is_none());
        if !self.established
            && let Some(sender) = &self.send
        {
            fileroach_core::crash_at("inbox.before_sender_save");
            sender.save(
                self.sender_file
                    .as_ref()
                    .context("missing sender state path")?,
            )?;
            self.published = Some(0);
            if sender.until != 0 {
                self.renewal = Some(Renewal::Stored {
                    prefix: sender.prefix.clone(),
                    until: sender.until,
                });
            }
        }
        // A one-shot session or a change of roles may settle without
        // replacing the inbound offer. Never replay that stream afterwards.
        if let Some(path) = &self.retire_receiver {
            if let Some(old) = Cursor::load(path)? {
                fs::remove_file(path)?;
                fs::File::open(path.parent().unwrap())?.sync_all()?;
                let _ = fs::remove_file(stream::history_path(path, &old.prefix));
            }
            self.retire_receiver = None;
        }
        self.established = true;
        Ok(())
    }

    pub(super) fn request_round(&mut self) -> bool {
        if self.renewal.is_none() || self.notified {
            return false;
        }
        self.notified = true;
        true
    }

    pub(super) fn take_renewal(&mut self) -> Result<Option<serde_json::Value>> {
        self.notified = false;
        self.renewal
            .take()
            .map(serde_json::to_value)
            .transpose()
            .map_err(Into::into)
    }

    pub(super) fn accept(&mut self, value: Option<serde_json::Value>) -> Result<()> {
        let Some(value) = value else { return Ok(()) };
        let update: Renewal =
            serde_json::from_value(value).map_err(|_| anyhow::anyhow!("invalid inbox renewal"))?;
        ensure!(self.established, "premature inbox renewal");
        match update {
            Renewal::Offer(next) => {
                let sender = self.send.as_mut().context("unsolicited inbox renewal")?;
                let next = next.received(&sender.prefix, now()?)?;
                next.active(&sender.prefix)?;
                if next.until >= sender.until {
                    let old_until = sender.until;
                    sender.until = next.until;
                    let old = sender.grant.replace(next);
                    let path = self
                        .sender_file
                        .as_ref()
                        .context("missing sender state path")?;
                    if let Err(error) = sender.save(path) {
                        sender.until = old_until;
                        sender.grant = old;
                        return Err(error);
                    }
                    self.renewal = Some(Renewal::Stored {
                        prefix: sender.prefix.clone(),
                        until: sender.until,
                    });
                }
            }
            Renewal::Stored { prefix, until } => {
                ensure!(
                    self.prefix.as_ref() == Some(&prefix)
                        && until > 0
                        && self.awaiting.is_some_and(|offered| until <= offered),
                    "unexpected inbox renewal acknowledgment"
                );
                let path = self
                    .receiver_file
                    .as_ref()
                    .context("missing receiver state path")?;
                let mut cursor = Cursor::load(path)?.context("missing receiver cursor")?;
                ensure!(cursor.prefix == prefix, "receiver stream changed");
                cursor.until = until;
                cursor.confirmed = true;
                cursor.save(path)?;
                self.unconfirmed = false;
                self.offered_until = Some(until);
                self.awaiting = None;
                self.error = None;
            }
        }
        Ok(())
    }

    fn observe_sender(&mut self, cursor: &Cursor) {
        self.offered_until = Some(cursor.until);
        self.outstanding = cursor.stage.is_some();
        self.published = Some(cursor.next - u64::from(matches!(cursor.stage, Some(Stage::Commit))));
    }

    pub(super) fn report(&self) -> Option<serde_json::Value> {
        let expires = self.send.as_ref().map(|s| s.until).or(self.offered_until);
        if expires.is_none() && self.error.is_none() {
            return None;
        }
        let left = expires.map(|t| t.saturating_sub(unix_ms() / 1000));
        let status = if (!self.established || self.unconfirmed) && self.error.is_none() {
            "negotiating"
        } else if left == Some(0) {
            "expired"
        } else if self.error.is_some() {
            "degraded"
        } else {
            "ready"
        };
        Some(serde_json::json!({
            "protocol": 2,
            "state": status,
            "expires": expires.filter(|_| !self.unconfirmed),
            "remaining_seconds": left.filter(|_| !self.unconfirmed),
            "error": self.error,
            "published": self.published,
            "applied": self.applied,
            "pending": self.outstanding,
            "final_sequence_confirmed": false,
        }))
    }
}

fn quarantine(path: &Path, prefix: &str) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = path.with_extension(format!("{prefix}.blocked"));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    for ext in ["spool", "wire"] {
        let source = path.with_extension(ext);
        let dest = dir.join(ext);
        match fs::hard_link(&source, &dest) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let a = fs::metadata(source)?;
                let b = fs::symlink_metadata(dest)?;
                ensure!(
                    a.dev() == b.dev() && a.ino() == b.ino(),
                    "blocked stream changed"
                );
            }
            Err(error) => return Err(error.into()),
        }
    }
    fs::File::open(&dir)?.sync_all()?;
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    fs::rename(path, dir.join("sender"))?;
    fs::File::open(&dir)?.sync_all()?;
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    for ext in ["spool", "wire"] {
        fs::remove_file(path.with_extension(ext))?;
    }
    Ok(())
}

impl Runtime {
    fn cursor_file(&self, name: &str) -> Result<PathBuf> {
        let root = &self.config.roots[name];
        let scope = serde_json::to_vec(&(
            name,
            root.remote(name),
            &root.local,
            self.identity.public(),
            self.config.peers[root.peer()].key(),
        ))?;
        Ok(fileroach_core::state_directory()?.join(format!(
            "inbox-v2-{}.json",
            hex::encode(Sha256::digest(scope))
        )))
    }

    // Mutable settings cannot select a different lock or bring an old
    // generation back to life when the user reverts a config edit.
    fn local_policy(&self, name: &str) -> Result<[u8; 32]> {
        let root = &self.config.roots[name];
        Ok(Sha256::digest(serde_json::to_vec(&(
            root.direction,
            &root.ignore,
            self.config.store(root),
        ))?)
        .into())
    }

    pub(super) fn retire_unreplaced_receiver(&self, name: &str) -> Result<()> {
        let mut state = self.roots[name].delivery.lock().unwrap();
        if state.pending.is_none() {
            let path = self.cursor_file(name)?;
            if path.try_exists()? {
                state.retire_receiver = Some(path);
            }
        }
        Ok(())
    }

    pub(super) fn live_inbox_lock(&self, name: &str, offered: bool) -> Result<Option<fs::File>> {
        if self.journal_directory.is_some() {
            return Ok(None);
        }
        let path = self.cursor_file(name)?;
        if offered || path.try_exists()? || path.with_extension("sender").try_exists()? {
            return Cursor::lock(&path).map(Some);
        }
        Ok(None)
    }

    fn sender_file(&self, name: &str) -> Result<PathBuf> {
        Ok(self.cursor_file(name)?.with_extension("sender"))
    }

    // Bind the same ordered peers, replica IDs, root names and negotiated
    // policy on either end. The baseline itself is inside each sealed payload.
    pub(super) fn negotiate_inbox(
        &self,
        name: &str,
        channel: &mut Channel,
        direction: Direction,
        ignore: &[IgnoreRule],
        replica: &str,
        other: &Replica,
    ) -> Result<()> {
        let root = &self.config.roots[name];
        let mut delivery = self.roots[name].delivery.lock().unwrap();
        *delivery = Delivery::default();
        let local = (self.identity.public(), name, replica);
        let remote = (
            channel.remote,
            root.remote(name),
            other.state.identity.as_str(),
        );
        let store = self
            .config
            .store(root)
            .filter(|_| direction != Direction::Send);
        let (sender, receiver) = if store.is_some() {
            (remote, local)
        } else {
            (local, remote)
        };
        let binding = Sha256::digest(serde_json::to_vec(&(
            sender,
            receiver,
            direction == Direction::Both,
            ignore,
        ))?)
        .into();
        let local_policy = self.local_policy(name)?;
        let cursor = |prefix: String, chain: Chain, until: u64| Cursor {
            prefix,
            replica: replica.into(),
            ignore: ignore.to_vec(),
            binding,
            local_policy,
            chain,
            until,
            ..Default::default()
        };
        if let Some(store) = store {
            let path = self.cursor_file(name)?;
            // Complete an interrupted upload under its original stream, even
            // after expiry, before a fresh live handoff can replace the keys.
            if let Some(prefix) = channel.receive::<Option<String>>()? {
                let grant = channel.setup_work(|| {
                    let permit = budget::TRANSFERS.acquire();
                    let authorized = Cursor::load(&path)?.is_some_and(|old| {
                        old.prefix == prefix
                            && old.binding == binding
                            && old.local_policy == local_policy
                    });
                    drop(permit);
                    if !authorized {
                        return Ok(None);
                    }
                    match store.issue(&prefix) {
                        Ok(g) => Ok(Some(g)),
                        Err(e) => {
                            eprintln!("{name}: pending inbox grant unavailable: {e}");
                            Ok(None)
                        }
                    }
                })?;
                channel.send(&grant)?;
                if grant.is_some() {
                    ensure!(channel.receive::<bool>()?, "pending upload incomplete");
                }
            }
            let prefix = random()?;
            let grant = channel.setup_work(|| {
                Ok(match store.issue(&prefix) {
                    Ok(g) => g,
                    Err(e) => {
                        delivery.error = Some(e.to_string());
                        eprintln!("{name}: inbox unavailable: {e}");
                        Grant {
                            prefix: prefix.clone(),
                            issued: 0,
                            until: 0,
                            urls: vec![],
                            blob: None,
                        }
                    }
                })
            })?;
            let chain = Chain::fresh()?;
            channel.send(&(&grant, &chain))?;
            delivery.offered_until = Some(grant.until);
            delivery.unconfirmed = grant.until != 0;
            delivery.awaiting = delivery.unconfirmed.then_some(grant.until);
            delivery.renew = now()? + (grant.until.saturating_sub(now()?) / 2).max(60);
            delivery.prefix = Some(prefix.clone());
            delivery.receiver_file = Some(path.clone());
            delivery.pending = Some((cursor(prefix, chain, grant.until), path));
            delivery.applied = Some(0);
        } else {
            ensure!(
                other.offer && direction != Direction::Receive,
                "invalid inbox offer"
            );
            let path = self.sender_file(name)?;
            // Never wait on the opposite peer while holding a transfer permit.
            // Simultaneous renewals in both directions must be able to proceed.
            let resume = channel.setup_work(|| {
                let _permit = budget::TRANSFERS.acquire();
                Ok(Cursor::load(&path)?
                    .filter(|c| {
                        c.stage.is_some() && c.binding == binding && c.local_policy == local_policy
                    })
                    .map(|c| c.prefix))
            })?;
            channel.send(&resume)?;
            if let Some(prefix) = resume
                && let Some(grant) = channel.receive::<Option<Grant>>()?
            {
                let grant = grant.received(&prefix, now()?)?;
                grant.active(&prefix)?;
                channel.setup_work(|| {
                    let mut permit = budget::TRANSFERS.acquire();
                    let mut pending = Cursor::load(&path)?.context("missing pending upload")?;
                    ensure!(
                        pending.binding == binding && pending.prefix == prefix,
                        "pending stream policy changed"
                    );
                    pending.until = grant.until;
                    pending.grant = Some(grant);
                    pending.save(&path)?;
                    stream::resume(
                        &mut permit.1,
                        &mut pending,
                        &path,
                        &self.roots[name].stopped,
                    )?;
                    Ok(())
                })?;
                channel.send(&true)?;
            }
            let (grant, chain): (Grant, Chain) = channel.receive()?;
            let prefix = grant.prefix.clone();
            let grant = grant.received(&prefix, now()?)?;
            let mut sender = cursor(grant.prefix.clone(), chain, grant.until);
            sender.grant = Some(grant);
            delivery.sender_file = Some(path);
            delivery.send = Some(sender);
        }
        Ok(())
    }

    // A live journal may advance once negotiation completes. Invalidate the
    // prior sender authorization before any such change can take place.
    pub(super) fn retire_sender(&self, name: &str) -> Result<()> {
        let path = self.sender_file(name)?;
        if path.try_exists()? {
            let _permit = budget::TRANSFERS.acquire();
            if let Some(old) = Cursor::load(&path)?
                && old.stage.is_some()
            {
                // The original store or policy no longer authorizes resume.
                // Preserve the exact frozen bytes, but never publish them
                // through a replacement grant or block authorized live sync.
                quarantine(&path, &old.prefix)?;
                eprintln!(
                    "{name}: pending upload retained in private state for stream {}. Live sync will use the current policy.",
                    old.prefix
                );
            } else {
                fs::remove_file(&path)?;
            }
            fs::File::open(path.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }

    fn offline_workspace(&self, name: &str, cursor: &Cursor) -> Result<PairedWorkspace> {
        let root = &self.config.roots[name];
        let slot = &self.roots[name];
        let peer = self.config.peers[root.peer()].key();
        let local = self.identity.public();
        let mut ws = if root.history_enabled() {
            slot.with_history(root, |owner| owner.paired(&cursor.ignore, &local, &peer))?
        } else {
            PairedWorkspace::open(&root.local, &cursor.ignore, &local, &peer)?
        };
        ensure!(
            ws.state()?.identity == cursor.replica,
            "inbox replica changed"
        );
        ws.watch_revocation(slot.stopped.clone());
        Ok(ws)
    }

    fn publish(&self, name: &str, delivery: &mut Delivery, force: bool, now: u64) -> Result<bool> {
        if !force && now < delivery.next_scan {
            return Ok(false);
        }
        delivery.next_scan = now.saturating_add(30);
        delivery.checked = true;
        if self.journal_directory.is_some() {
            return Ok(false);
        }
        let path = self.sender_file(name)?;
        if !path.try_exists()? {
            return Ok(false);
        }
        let _lock = Cursor::lock(&path)?;
        let mut permit = budget::TRANSFERS.acquire();
        let Some(mut cursor) = Cursor::load(&path)? else {
            return Ok(false);
        };
        // Disk is authoritative after an ambiguous write or process loss.
        delivery.send = None;
        delivery.established = true;
        delivery.observe_sender(&cursor);
        ensure!(
            cursor.local_policy == self.local_policy(name)?,
            "inbox policy changed"
        );
        ensure!(cursor.until != 0, "peer has not issued an inbox grant");
        ensure!(now < cursor.until, "inbox grant expired");
        let root = &self.config.roots[name];
        let policy = fileroach_core::delivery_peer_policy(
            &root.local,
            (name, root.remote(name)),
            self.config.peers[root.peer()].key(),
        )?
        .context("inbox requires a confirmed peer policy")?;
        ensure!(
            matches!(
                root.direction.shared(policy.direction),
                Some(Direction::Both | Direction::Send)
            ),
            "inbox send blocked by peer policy"
        );
        let mut ignore = root.ignore.clone();
        ignore.extend(policy.ignore);
        ignore.sort_unstable();
        ignore.dedup();
        ensure!(ignore == cursor.ignore, "inbox policy changed");
        let stopped = &self.roots[name].stopped;
        ensure!(!stopped.load(Ordering::Acquire), "root retired");
        let mut ws = self.offline_workspace(name, &cursor)?;
        let result = (|| -> Result<()> {
            stream::resume(&mut permit.1, &mut cursor, &path, stopped)?;
            if stream::capture(&mut permit.1, &mut ws, &mut cursor, &path)? {
                stream::resume(&mut permit.1, &mut cursor, &path, stopped)?;
            }
            Ok(())
        })();
        if result.is_ok() {
            delivery.observe_sender(&cursor);
        } else {
            drop(cursor);
            if let Some(saved) = Cursor::load(&path)? {
                delivery.observe_sender(&saved);
            }
        }
        result.map(|_| true)
    }

    // Only an interrupted installation needs storage before live planning.
    // Later, unconsumed versions are superseded by the live sender's tree.
    pub(super) fn reconcile_inbox(&self, name: &str, ignore: &[IgnoreRule]) -> Result<()> {
        let mut delivery = self.roots[name].delivery.lock().unwrap();
        self.consume(name, &mut delivery, true, Some(ignore))?;
        Ok(())
    }

    pub(super) fn adopt_inbox(
        &self,
        name: &str,
        workspace: &PairedWorkspace,
        peer: &ReplicaState,
        ignore: &[IgnoreRule],
    ) -> Result<()> {
        let path = self.cursor_file(name)?;
        let _permit = budget::TRANSFERS.acquire();
        let Some(cursor) = Cursor::load(&path)? else {
            return Ok(());
        };
        if cursor.ignore != ignore || cursor.local_policy != self.local_policy(name)? {
            return Ok(());
        }
        ensure!(
            cursor.replica == workspace.state()?.identity && cursor.installing.is_none(),
            "inbox installation incomplete or workspace changed"
        );
        // Adoption updates the live ancestor, not the decryption lease.
        // Keep this cursor until a settled handoff durably replaces it.
        workspace.adopt_delivery(
            peer,
            ignore,
            &cursor.prefix,
            cursor.next,
            cursor.original.as_ref(),
            &cursor.applied,
        )
    }

    fn consume(
        &self,
        name: &str,
        delivery: &mut Delivery,
        force: bool,
        reconnect: Option<&[IgnoreRule]>,
    ) -> Result<bool> {
        let root = &self.config.roots[name];
        let Some(store) = self.config.store(root) else {
            return Ok(false);
        };
        let now = now()?;
        if !force && now < delivery.next_read {
            return Ok(false);
        }
        let mut transfer = budget::TRANSFERS.acquire();
        ensure!(
            !self.roots[name].stopped.load(Ordering::Acquire),
            "root retired"
        );
        delivery.next_read = now + 60;
        let path = self.cursor_file(name)?;
        ensure!(
            self.journal_directory.is_none(),
            "inbox requires the default journal"
        );
        if !path.try_exists()? {
            return Ok(false);
        }
        let _lock = Cursor::lock(&path)?;
        let Some(mut cursor) = Cursor::load(&path)? else {
            return Ok(false);
        };
        if let Some(current) = reconnect
            && (current != cursor.ignore || cursor.installing.is_none())
        {
            return Ok(false);
        }

        let peer = self.config.peers[root.peer()].key();
        ensure!(
            cursor.local_policy == self.local_policy(name)?,
            "inbox policy changed"
        );
        // The cursor can outlive a handshake that revoked inbound delivery.
        // Check the persisted policy even after restarting the receiver.
        let policy =
            fileroach_core::delivery_peer_policy(&root.local, (name, root.remote(name)), peer)?
                .context("inbox requires a confirmed peer policy")?;
        ensure!(
            matches!(
                root.direction.shared(policy.direction),
                Some(Direction::Both | Direction::Receive)
            ),
            "inbox receive blocked by peer policy"
        );
        let mut ignore = root.ignore.clone();
        ignore.extend(policy.ignore);
        ignore.sort_unstable();
        ignore.dedup();
        ensure!(ignore == cursor.ignore, "inbox policy changed");
        delivery.offered_until = Some(cursor.until);
        delivery.unconfirmed = !cursor.confirmed && cursor.until != 0;
        delivery.established = true;
        let reader = provider::Reader::new(store);
        let slot = &self.roots[name];
        // Yield automatic scans to an admitted live peer at the next
        // record boundary. An explicit drain retains its own barrier.
        let cancel = if force {
            &*slot.stopped
        } else {
            &slot.interrupt_poll
        };
        let result = stream::drain(&mut transfer.1, &reader, &mut cursor, &path, cancel, |c| {
            self.offline_workspace(name, c)
        });
        // Schedule from completion so a slow listing cannot immediately
        // monopolize the next poll and block an incoming live connection.
        delivery.next_read = now.max(unix_ms() / 1000).saturating_add(60);
        if result.is_err() {
            // An install may be visible while the durable cursor still pins
            // the preceding sequence. Report only what survived the save.
            drop(cursor);
            delivery.outstanding = true;
            delivery.applied = Cursor::load(&path)?.map(|saved| saved.next);
        } else {
            delivery.applied = Some(cursor.next);
            delivery.outstanding = cursor.installing.is_some();
        }
        result.map(|_| true)
    }

    fn offline(&self, name: &str, drain: bool, force: bool) -> Result<bool> {
        Ok(self.offline_checkpoint(name, drain, force)?.is_some())
    }

    pub(super) fn offline_checkpoint(
        &self,
        name: &str,
        drain: bool,
        force: bool,
    ) -> Result<Option<u64>> {
        let slot = &self.roots[name];
        let mut state = slot.delivery.lock().unwrap();
        slot.interrupt_poll.store(false, Ordering::Release);
        if slot.active() || slot.stopped.load(Ordering::Acquire) {
            return Ok(None);
        }
        ensure!(
            slot.status.lock().unwrap().conflicts == 0,
            "unresolved conflicts"
        );
        let outcome = if drain {
            self.consume(name, &mut state, force, None)
        } else {
            self.publish(name, &mut state, force, now()?)
        };
        match &outcome {
            Err(e) => state.error = Some(format!("{e:#}")),
            Ok(true) => state.error = None,
            _ => (),
        }
        Ok(if outcome? {
            if drain {
                state.applied
            } else {
                state.published
            }
        } else {
            None
        })
    }

    pub(super) fn inbox_due(&self, name: &str) -> bool {
        let slot = &self.roots[name];
        let Ok(state) = slot.delivery.try_lock() else {
            return false;
        };
        let now = unix_ms() / 1000;
        if slot.active() {
            return state.established && state.renew != 0 && state.renew <= now;
        }
        ((!state.checked || state.send.is_some() || state.published.is_some())
            && state.next_scan <= now)
            || (self.config.store(&self.config.roots[name]).is_some() && state.next_read <= now)
    }

    pub(super) fn inbox_tick(&self, name: &str) {
        let slot = &self.roots[name];
        if slot.active() {
            let Ok(mut state) = slot.delivery.try_lock() else {
                return;
            };
            if state.established && state.renew != 0 && now().is_ok_and(|n| n >= state.renew) {
                let Some(store) = self.config.store(&self.config.roots[name]) else {
                    return;
                };
                let Some(prefix) = state.prefix.clone() else {
                    return;
                };
                state.renew = unix_ms() / 1000 + 60;
                drop(state);
                let result = store.issue(&prefix);
                let mut state = slot.delivery.lock().unwrap();
                if state.prefix.as_ref() != Some(&prefix) || !slot.active() {
                    return;
                }
                match result {
                    Ok(grant) => {
                        let now = unix_ms() / 1000;
                        state.renew = now + (grant.until.saturating_sub(now) / 2).max(60);
                        // Only Stored, sent after the sender fsyncs its grant,
                        // can extend the receiver's reported offline deadline.
                        state.awaiting = Some(grant.until);
                        state.renewal = Some(Renewal::Offer(grant));
                        let _ = (&slot.notify).write_all(&[1]);
                    }
                    Err(e) => state.error = Some(e.to_string()),
                }
            }
        } else {
            for drain in [false, true] {
                let _ = self.offline(name, drain, false);
            }
        }
    }
}

#[cfg(feature = "cli")]
impl Config {
    /// Validate the store before loading a workspace or accessing credentials.
    pub fn validate_store(url: &str, region: Option<&str>) -> Result<()> {
        Store {
            url: url.into(),
            region: region.map(str::to_owned),
        }
        .validate()
    }

    /// Pick a receiving root without silently changing another root's policy.
    pub fn inbox_target(
        &self,
        selected: Option<&str>,
        url: &str,
        region: Option<&str>,
    ) -> Result<(&str, bool)> {
        let (name, root) = match selected {
            Some(name) => self
                .roots
                .get_key_value(name)
                .context("unknown root. Run fileroach config to list roots")?,
            None if self.roots.len() == 1 => self.roots.first_key_value().unwrap(),
            None => bail!(
                "select one receiving root with --root NAME. Available roots: {:?}",
                self.roots.keys().collect::<Vec<_>>()
            ),
        };
        ensure!(
            root.direction != Direction::Send,
            "root {name:?} is send-only. Enable the inbox on its receiver"
        );
        let requested = Store {
            url: url.into(),
            region: region.map(str::to_owned),
        };
        requested.validate()?;
        let current = self.store(root);
        ensure!(
            current.is_none_or(|store| store == &requested),
            "root {name:?} already uses a different inbox. Drain pending edits before changing its configuration manually"
        );
        Ok((name, current.is_some()))
    }

    /// Test reusable PUT, discovery and exact private reads used by offline sync.
    pub fn check_inbox(&self, name: &str) -> Result<()> {
        let root = self.roots.get(name).context("unknown root")?;
        let store = self.store(root).context("root has no inbox")?;
        let prefix = random()?;
        let grant = store.issue(&prefix)?;
        let reader = provider::Reader::new(store);
        let key = object(&prefix, 1);
        let a = random()?;
        let b = random()?;
        let first = provider::upload(&grant, 1, a.as_bytes())?;
        let second = provider::upload(&grant, 1, b.as_bytes())?;
        ensure!(first != second, "store did not retain distinct versions");
        let mut found = [false; 2];
        reader.list(&key, &AtomicBool::new(false), |id| {
            found[0] |= id == first;
            found[1] |= id == second;
            Ok(())
        })?;
        ensure!(
            found == [true, true]
                && reader.read(&key, &first, 32)? == a.as_bytes()
                && reader.read(&key, &second, 32)? == b.as_bytes(),
            "store must list and retain both private uploads"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod activation_tests;
