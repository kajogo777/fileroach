//! Receiver-owned inbox. Object names are random session identifiers plus sequence numbers.
//! Only the authenticated peer channel carries the short-lived PUT capabilities.
use super::*;
use fileroach_core::DeliveryState;
use sha2::{Digest, Sha256};
mod budget;
mod index;
mod multipart;
mod provider;

const COUNT: usize = 256;
const CHUNK: usize = 60_000;
fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
fn object(prefix: &str, index: usize) -> String {
    format!("fr1-{prefix}-{index:04}")
}
fn random() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow::anyhow!("inbox entropy unavailable"))?;
    Ok(hex::encode(bytes))
}

// Noise K is a one-way authenticated transport. Bind the envelope to its exact grant slot.
// The encrypted length in the handshake prevents accepting a truncated sequence of frames.
fn envelope(
    identity: &Identity,
    peer: &PublicKey,
    key: &str,
    input: &[u8],
    seal: bool,
) -> Result<Vec<u8>> {
    let domain = format!("fileroach/inbox/v1/{key}");
    let builder = snow::Builder::new("Noise_K_25519_ChaChaPoly_BLAKE2s".parse()?)
        .prologue(domain.as_bytes())?
        .local_private_key(identity.private())?
        .remote_public_key(peer)?;
    let mut frame = [0u8; 65535];
    let mut output = Vec::new();
    if seal {
        ensure!(input.len() <= index::MAX_PLAIN, "checkpoint too large");
        output.reserve_exact(56 + input.len() + input.len().div_ceil(CHUNK) * 16);
        let mut hs = builder.build_initiator()?;
        let n = hs.write_message(&(input.len() as u64).to_be_bytes(), &mut frame)?;
        output.extend(&frame[..n]);
        let mut tx = hs.into_transport_mode()?;
        for chunk in input.chunks(CHUNK) {
            let n = tx.write_message(chunk, &mut frame)?;
            output.extend(&frame[..n]);
        }
    } else {
        let (header, body) = input.split_at_checked(56).context("short inbox header")?;
        let mut hs = builder.build_responder()?;
        ensure!(
            hs.read_message(header, &mut frame)? == 8,
            "invalid inbox header"
        );
        let len = u64::from_be_bytes(frame[..8].try_into()?);
        ensure!(len <= index::MAX_PLAIN as u64, "oversized inbox delivery");
        let len = len as usize;
        ensure!(
            body.len() == len + len.div_ceil(CHUNK) * 16,
            "invalid encrypted length"
        );
        output.reserve_exact(len);
        let mut rx = hs.into_transport_mode()?;
        for chunk in body.chunks(CHUNK + 16) {
            let n = rx.read_message(chunk, &mut frame)?;
            output.extend(&frame[..n]);
        }
        ensure!(output.len() == len, "truncated inbox delivery");
    }
    Ok(output)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Replica {
    #[serde(flatten)]
    pub state: ReplicaState,
    #[serde(default)]
    pub inbox_v1: bool,
    #[serde(default)]
    pub indexed_inbox: bool,
    #[serde(default)]
    pub multipart_inbox: bool,
    #[serde(default)]
    pub offer: bool,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    prefix: String,
    until: u64,
    urls: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Header {
    prefix: String,
    until: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct Cursor {
    prefix: String,
    replica: String,
    ignore: Vec<IgnoreRule>,
    next: usize,
    #[serde(deserialize_with = "fileroach_core::deserialize_delivery_state")]
    applied: DeliveryState,
    #[serde(default)]
    installing: Option<usize>,
    #[serde(default)]
    original: Option<[u8; 32]>,
    #[serde(default)]
    adopting: bool,
    #[serde(default)]
    indexed: bool,
    #[serde(default)]
    multipart: bool,
    #[serde(skip)]
    index: index::Builder,
}
impl Cursor {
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
            metadata.is_file() && metadata.len() <= 2 * 1024 * 1024 * 1024,
            "invalid inbox cursor file"
        );
        Ok(Some(serde_json::from_reader(io::BufReader::new(file))?))
    }

    fn save(&self, path: &Path) -> Result<()> {
        Self::replace(path, |writer| {
            serde_json::to_writer(writer, self)?;
            Ok(())
        })
    }

    fn replace(path: &Path, write: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
        let tmp = path.with_extension(random()?);
        let file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        // A failed write must leave the last durable cursor intact without
        // leaking a new partial manifest on every background retry.
        let result = (|| -> Result<()> {
            let mut writer = io::BufWriter::new(&file);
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

#[derive(Default)]
pub(super) struct Delivery {
    send: Option<(Grant, Cursor)>,
    offered_until: Option<u64>,
    prefix: Option<String>,
    pending: Option<(Cursor, PathBuf)>,
    established: bool,
    renewal: Option<Grant>,
    notified: bool,
    renew: u64,
    next_scan: u64,
    next_read: u64,
    error: Option<String>,
    upload_uncertain: bool,
}

impl Delivery {
    // Each side persists its receiving cursor before sending the first
    // settled Progress request (coordinator) or reply (follower).
    pub(super) fn persist_offer(&mut self) -> Result<()> {
        if let Some((cursor, path)) = &self.pending {
            cursor.save(path)?;
            self.pending = None;
        }
        Ok(())
    }

    // The inbound request or reply proves the peer persisted its cursor.
    pub(super) fn acknowledge_offer(&mut self) {
        debug_assert!(self.pending.is_none());
        self.established = true;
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
        if let Some(value) = value {
            let next: Grant = serde_json::from_value(value)
                .map_err(|_| anyhow::anyhow!("invalid inbox renewal"))?;
            let (current, _) = self.send.as_mut().context("unsolicited inbox renewal")?;
            ensure!(
                current.prefix == next.prefix
                    && next.urls.len() == COUNT
                    && next.urls.iter().all(|s| s.len() <= 8192),
                "invalid inbox renewal"
            );
            if next.until >= current.until {
                *current = next;
            }
        }
        Ok(())
    }

    pub(super) fn report(&self) -> Option<serde_json::Value> {
        let expires = self
            .send
            .as_ref()
            .map(|(grant, _)| grant.until)
            .or(self.offered_until);
        if expires.is_none() && self.error.is_none() {
            return None;
        }
        let status = if self.upload_uncertain || self.error.is_some() {
            "degraded"
        } else if self.send.as_ref().is_some_and(|(_, c)| c.next >= COUNT) {
            "exhausted"
        } else if !self.established {
            "negotiating"
        } else if expires.is_some_and(|t| t <= unix_ms() / 1000) {
            "expired"
        } else if self.send.as_ref().is_some_and(|(_, c)| c.next == COUNT - 1) {
            "flush_only"
        } else {
            "ready"
        };
        Some(serde_json::json!({
            "state": status, "expires": expires, "error": self.error,
            "published": self.send.as_ref().map(|(_,cursor)|cursor.next),
            "remaining_slots": self.send.as_ref().map(|(_,cursor)|COUNT.saturating_sub(cursor.next)),
            "multipart": self.send.as_ref().map(|(_,cursor)|cursor.multipart),
        }))
    }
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
            root.direction,
            &root.ignore,
            self.config.store(root),
        ))?;
        Ok(fileroach_core::state_directory()?
            .join(format!("inbox-{}.json", hex::encode(Sha256::digest(scope)))))
    }

    pub(super) fn negotiate_inbox(
        &self,
        name: &str,
        channel: &mut Channel,
        direction: Direction,
        ignore: &[IgnoreRule],
        replica: &str,
        other: &Replica,
    ) -> Result<()> {
        let indexed = other.indexed_inbox;
        let multipart = indexed && other.multipart_inbox;
        let root = &self.config.roots[name];
        let mut delivery = self.roots[name].delivery.lock().unwrap();
        let now = now()?;
        *delivery = Delivery::default();
        let mut offered = None;
        if direction != Direction::Send
            && let Some(store) = self.config.store(root)
        {
            let prefix = random()?;
            delivery.pending = Some((
                Cursor {
                    prefix: prefix.clone(),
                    replica: replica.into(),
                    indexed,
                    multipart,
                    ignore: ignore.to_vec(),
                    ..Default::default()
                },
                self.cursor_file(name)?,
            ));
            delivery.prefix = Some(prefix.clone());
            match store.issue(&prefix) {
                Ok(grant) => {
                    delivery.offered_until = Some(grant.until);
                    delivery.renew = now + (grant.until.saturating_sub(now) / 2).max(60);
                    offered = Some(grant);
                }
                Err(e) => {
                    delivery.error = Some(e.to_string());
                    delivery.renew = now + 60;
                    eprintln!("{name}: inbox unavailable: {e}");
                }
            }
        }
        let header = delivery.prefix.as_ref().map(|p| Header {
            prefix: p.clone(),
            until: delivery.offered_until.unwrap_or(0),
        });
        let remote: Option<Header> = channel.exchange(&header)?;
        let mut urls = Vec::new();
        // Avoid two large simultaneous writes to a bounded socket.
        for send in [
            self.identity.public() < channel.remote,
            self.identity.public() > channel.remote,
        ] {
            if send && let Some(grant) = &offered {
                for chunk in grant.urls.chunks(16) {
                    channel.send(&chunk)?;
                }
            } else if !send && let Some(h) = &remote {
                ensure!(
                    direction != Direction::Receive
                        && h.prefix.len() == 32
                        && h.prefix.bytes().all(|b| b.is_ascii_hexdigit()),
                    "invalid inbox offer"
                );
                if h.until == 0 {
                    continue;
                }
                for _ in 0..COUNT / 16 {
                    let chunk: Vec<String> = channel.receive()?;
                    ensure!(
                        chunk.len() == 16 && chunk.iter().all(|s| s.len() <= 8192),
                        "invalid grant size"
                    );
                    urls.extend(chunk);
                }
            }
        }
        delivery.send = remote.map(|h| {
            (
                Grant {
                    prefix: h.prefix.clone(),
                    until: h.until,
                    urls,
                },
                Cursor {
                    prefix: h.prefix,
                    replica: replica.into(),
                    indexed,
                    multipart,
                    ignore: ignore.to_vec(),
                    ..Default::default()
                },
            )
        });
        delivery.next_scan = 0;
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
        let Some((grant, cursor)) = &mut delivery.send else {
            return Ok(false);
        };
        if !force && now < delivery.next_scan {
            return Ok(false);
        }
        // Keep frequent checkpoints through the first half of the grant.
        // Then pace the remaining automatic slots across the full lifetime.
        // A fixed two-minute cap would stop delivery after 8h28 of edits.
        let automatic = (COUNT - 1).saturating_sub(cursor.next);
        let interval = grant
            .until
            .saturating_sub(now)
            .div_ceil(automatic.max(1) as u64)
            .max(30);
        let interval = if cursor.next < COUNT / 2 {
            interval.min(120)
        } else {
            interval
        };
        delivery.next_scan = now.saturating_add(interval);
        ensure!(
            delivery.established,
            "inbox waiting for initial synchronization"
        );
        ensure!(
            !delivery.upload_uncertain,
            "inbox upload unconfirmed, reconnect before flushing"
        );
        ensure!(grant.until != 0, "peer has not issued an inbox grant");
        ensure!(now < grant.until, "inbox grant expired");
        ensure!(cursor.next < COUNT, "inbox grant exhausted");
        if !force && cursor.next == COUNT - 1 {
            return Ok(false);
        }
        let _transfer = budget::TRANSFERS.acquire();
        ensure!(
            !self.roots[name].stopped.load(Ordering::Acquire),
            "root retired"
        );
        ensure!(self::now()? < grant.until, "inbox grant expired");
        let mut ws = self.offline_workspace(name, cursor)?;
        let first = cursor.next;
        let available = if cursor.multipart {
            COUNT - first - usize::from(!force)
        } else {
            1
        };
        let mut spool = tempfile::spooled_tempfile_in(
            fileroach_core::MAX_DELIVERY,
            fileroach_core::state_directory()?,
        );
        let capacity = available as u64 * fileroach_core::MAX_DELIVERY as u64;
        let patch = ws.write_delivery(&cursor.ignore, &cursor.applied, &mut spool, capacity)
            .with_context(|| if cursor.multipart {
                format!("capture offline checkpoint ({available} upload slots available)")
            } else {
                "capture offline checkpoint (upgrade both peers for multipart uploads over 32 MiB)".to_owned()
            })?;
        if patch.is_empty() {
            return Ok(true);
        }
        let peer = self.config.peers[self.config.roots[name].peer()].key();
        let mut upload = |slot: usize, bytes: &[u8]| -> Result<()> {
            let key = object(&grant.prefix, slot);
            let encrypted = envelope(&self.identity, &peer, &key, bytes, true)?;
            ensure!(
                !self.roots[name].stopped.load(Ordering::Acquire),
                "root retired"
            );
            // A timed-out PUT may have committed. Never reuse that slot, even
            // if files revert before the next flush.
            delivery.upload_uncertain = true;
            provider::upload(&grant.urls[slot], &key, &encrypted)
        };
        let (next, baseline) = match spool.into_inner() {
            tempfile::SpooledData::InMemory(data) => {
                let mut bytes = data.into_inner();
                if cursor.indexed {
                    cursor
                        .index
                        .append(first, &cursor.applied, &patch, &mut bytes)?;
                }
                upload(first, &bytes)?;
                (first + 1, bytes[..32].try_into()?)
            }
            tempfile::SpooledData::OnDisk(file) => multipart::send(file, first, upload)?,
        };
        if cursor.indexed {
            cursor.index.commit(next - 1, &patch, &baseline)?;
        }
        cursor.applied.extend(patch);
        cursor.next = next;
        delivery.upload_uncertain = false;
        Ok(true)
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
        let Some(mut cursor) = Cursor::load(&path)? else {
            return Ok(());
        };
        if cursor.next == 0 || cursor.ignore != ignore {
            return Ok(());
        }
        ensure!(
            cursor.replica == workspace.state()?.identity && cursor.installing.is_none(),
            "inbox installation incomplete or workspace changed"
        );
        let original = cursor.original.context("missing original inbox baseline")?;
        // Freeze the cursor before touching redb. The transaction records the
        // prefix so a crash before unlink can safely repeat adoption.
        cursor.adopting = true;
        cursor.save(&path)?;
        workspace.adopt_delivery(peer, ignore, &cursor.prefix, &original, &cursor.applied)?;
        fs::remove_file(&path)?;
        fs::File::open(path.parent().unwrap())?.sync_all()?;
        Ok(())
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
        let transfer = budget::TRANSFERS.acquire();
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
        let Some(mut cursor) = Cursor::load(&path)? else {
            return Ok(false);
        };
        if cursor.adopting {
            ensure!(
                reconnect.is_some(),
                "inbox reconnect interrupted, reconnect to finish"
            );
            return Ok(false);
        }
        if let Some(current) = reconnect
            && (current != cursor.ignore || cursor.installing.is_none())
        {
            return Ok(false);
        }
        let recovering = cursor.installing.is_some();
        let peer = self.config.peers[root.peer()].key();
        // The cursor can outlive a handshake that revoked inbound delivery.
        // Check the persisted policy even after restarting the receiver.
        let policy =
            fileroach_core::last_peer_policy(&root.local, (name, root.remote(name)), peer)?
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
        let reader = provider::Reader::new(store);
        ensure!(cursor.next <= COUNT, "invalid inbox cursor");
        if cursor.next == COUNT {
            return Ok(true);
        }
        let read = |n: usize| -> Result<Option<Vec<u8>>> {
            ensure!(
                !self.roots[name].stopped.load(Ordering::Acquire),
                "root retired"
            );
            let key = object(&cursor.prefix, n);
            reader
                .read(&key)?
                .map(|data| envelope(&self.identity, &peer, &key, &data, false))
                .transpose()
        };
        let mut end = COUNT;
        if cursor.indexed {
            let last = match cursor.installing {
                Some(last) => {
                    ensure!(
                        (cursor.next..COUNT).contains(&last),
                        "invalid pending checkpoint"
                    );
                    last
                }
                None => match reader.latest(&cursor.prefix, cursor.next)? {
                    Some(last) => last,
                    None => return Ok(true),
                },
            };
            end = last + 1;
            let fetch = |n| read(n)?.context("missing indexed checkpoint");
            if let Some(group) = index::fetch(cursor.next, last, fetch)? {
                let mut ws = self.offline_workspace(name, &cursor)?;
                // Pin the exact head before any file can be installed. A later
                // head may revert an interrupted edit to the live baseline.
                if cursor.installing.is_none() {
                    if cursor.next == 0 {
                        cursor.original = Some(group.baseline);
                    }
                    cursor.installing = Some(last);
                }
                cursor.applied = ws.receive_indexed(
                    &cursor.ignore,
                    &cursor.applied,
                    &group.baseline,
                    &group.target,
                    &group.parts,
                    || cursor.save(&path),
                )?;
                cursor.next = last + 1;
                cursor.installing = None;
                cursor.save(&path)?;
                if recovering {
                    drop(ws);
                    drop(group);
                    drop(cursor);
                    drop(transfer);
                    return self.consume(name, delivery, true, None);
                }
                return Ok(true);
            }
        }
        // Legacy peers and large working sets keep the bounded sequential path.
        while cursor.next < end {
            let Some(mut bytes) = read(cursor.next)? else {
                ensure!(
                    !cursor.indexed && cursor.installing.is_none(),
                    "missing checkpoint during sequential recovery"
                );
                break;
            };
            let mut ws = self.offline_workspace(name, &cursor)?;
            let first = cursor.next;
            let (delta, next) = if multipart::is_part(&bytes) {
                ensure!(cursor.multipart, "multipart inbox was not negotiated");
                let (mut file, next, baseline) = multipart::receive(first, bytes, read, &ws)?;
                if first == 0 {
                    cursor.original = Some(baseline);
                }
                cursor.installing = Some(first);
                let delta =
                    ws.receive_spooled(&cursor.ignore, &cursor.applied, &mut file, || {
                        cursor.save(&path)
                    })?;
                (delta, next)
            } else {
                if cursor.indexed {
                    index::split(&mut bytes)?;
                }
                if cursor.installing.is_none() {
                    if first == 0 {
                        cursor.original =
                            Some(bytes.get(..32).context("short checkpoint")?.try_into()?);
                    }
                    cursor.installing = Some(first);
                }
                let delta = ws.receive_delivery(&cursor.ignore, &cursor.applied, &bytes, || {
                    cursor.save(&path)
                })?;
                (delta, first + 1)
            };
            cursor.applied.extend(delta);
            cursor.next = next;
            cursor.installing = None;
            cursor.save(&path)?;
        }
        // Replaying a pinned sequential or multipart install only covered
        // that checkpoint. A drain must also inspect subsequent uploads.
        if recovering && reconnect.is_none() {
            drop(cursor);
            drop(transfer);
            return self.consume(name, delivery, true, None);
        }
        Ok(true)
    }

    pub(super) fn offline(&self, name: &str, drain: bool, force: bool) -> Result<bool> {
        let slot = &self.roots[name];
        let mut state = slot.delivery.lock().unwrap();
        if slot.active() || slot.stopped.load(Ordering::Acquire) {
            return Ok(false);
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
            Ok(true) if !state.upload_uncertain => state.error = None,
            _ => (),
        }
        outcome
    }

    pub(super) fn inbox_due(&self, name: &str) -> bool {
        let slot = &self.roots[name];
        let Ok(state) = slot.delivery.try_lock() else {
            return false;
        };
        let now = unix_ms() / 1000;
        if slot.active() {
            return state.renew != 0 && state.renew <= now;
        }
        (state.send.is_some() && state.next_scan <= now)
            || (self.config.store(&self.config.roots[name]).is_some() && state.next_read <= now)
    }

    pub(super) fn inbox_tick(&self, name: &str) {
        let slot = &self.roots[name];
        if slot.active() {
            let Ok(mut state) = slot.delivery.try_lock() else {
                return;
            };
            if state.renew != 0 && now().is_ok_and(|n| n >= state.renew) {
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
                        state.offered_until = Some(grant.until);
                        state.renewal = Some(grant);
                        state.error = None;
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

    /// Test the same grant, create-only upload and private read used by offline sync.
    pub fn check_inbox(&self, name: &str) -> Result<()> {
        let root = self.roots.get(name).context("unknown root")?;
        let store = self.store(root).context("root has no inbox")?;
        let prefix = random()?;
        let grant = store.issue(&prefix)?;
        let reader = provider::Reader::new(store);
        ensure!(
            reader.read(&object(&prefix, 1))?.is_none(),
            "unexpected object in fresh inbox"
        );
        let key = object(&prefix, 0);
        let marker = random()?;
        provider::upload(&grant.urls[0], &key, marker.as_bytes())?;
        ensure!(
            reader.read(&key)?.as_deref() == Some(marker.as_bytes()),
            "inbox read-back failed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod activation_tests;
