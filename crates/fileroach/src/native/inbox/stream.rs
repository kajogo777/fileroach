//! One stream per authenticated direction. A checkpoint ends with a small,
//! immutable commit. Each data part links to the preceding receipt and digest,
//! so a transfer needs constant working space for references on both peers.
use super::budget::Buffers;
use super::*;
use ring::{aead, hmac};
use std::io::{Seek, SeekFrom};
use zeroize::Zeroize;

pub(super) const PART: usize = 8 * 1024 * 1024;
pub(super) const MAX_COMMIT: usize = 128 * 1024;
const INLINE: u64 = 65536;
const FINAL: u64 = u64::MAX;
const HEADER: usize = 48;
const OVERHEAD: usize = HEADER + 16;
type Hash = [u8; 32];

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Chain(Hash);
impl Drop for Chain {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
impl Chain {
    pub(super) fn fresh() -> Result<Self> {
        let mut key = Self::default();
        getrandom::getrandom(&mut key.0)
            .map_err(|_| anyhow::anyhow!("stream entropy unavailable"))?;
        Ok(key)
    }
    fn derive(&self, label: &[u8]) -> Self {
        let tag = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &self.0), label);
        Self(tag.as_ref().try_into().unwrap())
    }
    // Symmetric chain step. Record keys descend only from the message branch.
    fn next(&self) -> Self {
        self.derive(&[2])
    }
}

#[derive(Serialize, Deserialize)]
pub(super) enum Stage {
    Parts { size: u64 },
    Commit,
}
#[derive(Serialize, Deserialize)]
struct Link {
    receipt: String,
    digest: Hash,
}

fn digest(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

impl Cursor {
    // A fresh 256-bit salt selects a single-use AEAD key even after an
    // interrupted capture. Retries read the sealed bytes from disk.
    fn cipher(&self, kind: u8, header: &[u8]) -> Result<(aead::LessSafeKey, aead::Aad<Hash>)> {
        let mut hash = Sha256::new();
        hash.update(b"fileroach/durable/v2");
        hash.update(self.binding);
        hash.update(self.prefix.as_bytes());
        hash.update(self.previous);
        hash.update([kind]);
        hash.update(header);
        let aad: Hash = hash.finalize().into();
        let key = self.chain.derive(&[1]).derive(&aad);
        let k = aead::UnboundKey::new(&aead::CHACHA20_POLY1305, &key.0)
            .map_err(|_| anyhow::anyhow!("invalid checkpoint key"))?;
        Ok((aead::LessSafeKey::new(k), aead::Aad::from(aad)))
    }
    fn seal(&self, kind: u8, index: u64, mut bytes: Vec<u8>) -> Result<Vec<u8>> {
        let mut header = [0; HEADER];
        header[..8].copy_from_slice(&self.next.to_be_bytes());
        header[8..16].copy_from_slice(&index.to_be_bytes());
        getrandom::getrandom(&mut header[16..])
            .map_err(|_| anyhow::anyhow!("record entropy unavailable"))?;
        let (key, aad) = self.cipher(kind, &header)?;
        key.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key([0; 12]), aad, &mut bytes)
            .map_err(|_| anyhow::anyhow!("checkpoint encryption failed"))?;
        bytes.extend(header);
        bytes.rotate_right(HEADER);
        Ok(bytes)
    }
    fn open<'a>(&self, kind: u8, index: u64, bytes: &'a mut [u8]) -> Result<&'a [u8]> {
        ensure!(
            position(bytes)? == (self.next, index),
            "wrong checkpoint position"
        );
        let (header, body) = bytes.split_at_mut(HEADER);
        let (key, aad) = self.cipher(kind, header)?;
        key.open_in_place(aead::Nonce::assume_unique_for_key([0; 12]), aad, body)
            .map(|b| &*b)
            .map_err(|_| anyhow::anyhow!("checkpoint authentication failed"))
    }
    fn advance(&mut self, digest: Hash) -> Result<()> {
        self.next = self
            .next
            .checked_add(1)
            .context("checkpoint sequence overflow")?;
        self.chain = self.chain.next();
        self.previous = digest;
        Ok(())
    }
}

fn position(bytes: &[u8]) -> Result<(u64, u64)> {
    ensure!(bytes.len() >= OVERHEAD, "short encrypted checkpoint");
    Ok((
        u64::from_be_bytes(bytes[..8].try_into()?),
        u64::from_be_bytes(bytes[8..16].try_into()?),
    ))
}

// The sender spool contains no plaintext. Fixed strides permit a restart
// directly at the pending part without retaining a receipt vector.
struct Capture<'a> {
    cursor: &'a Cursor,
    out: &'a mut dyn Write,
    buf: Vec<u8>,
    index: u64,
    size: u64,
}
impl Capture<'_> {
    fn finish_part(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            let wire = self
                .cursor
                .seal(b'S', self.index, std::mem::take(&mut self.buf))?;
            self.out.write_all(&wire)?;
            self.buf = wire;
            self.buf.clear();
            self.index += 1;
        }
        Ok(())
    }
}
impl Write for Capture<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(PART - self.buf.len());
        self.buf.extend_from_slice(&bytes[..n]);
        self.size = self
            .size
            .checked_add(n as u64)
            .ok_or_else(|| io::Error::other("checkpoint overflow"))?;
        if self.buf.len() == PART {
            self.finish_part().map_err(io::Error::other)?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn data_len(size: u64, index: u64) -> Result<usize> {
    let offset = index
        .checked_mul(PART as u64)
        .context("invalid part index")?;
    ensure!(offset < size, "checkpoint part exceeds length");
    Ok((size - offset).min(PART as u64) as usize)
}

fn prepare(
    buffers: &mut Buffers,
    cursor: &Cursor,
    path: &Path,
    size: u64,
    index: u64,
    head: Option<Link>,
) -> Result<()> {
    let commit = size <= INLINE || index == size.div_ceil(PART as u64);
    let mut plain = std::mem::take(&mut buffers.wire);
    plain.clear();
    serde_json::to_writer(&mut plain, &(size, head))?;
    plain.push(b'\n');
    if !commit || size <= INLINE {
        let mut spool = fs::File::open(path.with_extension("spool"))?;
        spool.seek(SeekFrom::Start(
            index
                .checked_mul((PART + OVERHEAD) as u64)
                .context("checkpoint offset overflow")?,
        ))?;
        buffers.scratch.resize(data_len(size, index)? + OVERHEAD, 0);
        spool.read_exact(&mut buffers.scratch)?;
        plain.extend_from_slice(cursor.open(b'S', index, &mut buffers.scratch)?);
    }
    let wire = if commit {
        cursor.seal(b'C', FINAL, plain)?
    } else {
        cursor.seal(b'D', index, plain)?
    };
    buffers.wire = wire;
    Cursor::replace(&path.with_extension("wire"), |w| {
        Ok(w.write_all(&buffers.wire)?)
    })
}

pub(super) fn capture(
    buffers: &mut Buffers,
    ws: &mut PairedWorkspace,
    cursor: &mut Cursor,
    path: &Path,
) -> Result<bool> {
    let mut delta = DeliveryState::new();
    let mut size = 0;
    Cursor::replace(&path.with_extension("spool"), |out| {
        buffers.wire.clear();
        let mut sink = Capture {
            cursor,
            out,
            buf: std::mem::take(&mut buffers.wire),
            index: 0,
            size: 0,
        };
        delta = ws.write_delivery(&cursor.ignore, &cursor.applied, &mut sink)?;
        sink.finish_part()?;
        size = sink.size;
        buffers.wire = sink.buf;
        Ok(())
    })?;
    if delta.is_empty() {
        fs::remove_file(path.with_extension("spool"))?;
        return Ok(false);
    }
    prepare(buffers, cursor, path, size, 0, None)?;
    cursor.applied.extend(delta);
    cursor.stage = Some(Stage::Parts { size });
    cursor.save(path)?;
    fileroach_core::crash_at("inbox.after_capture");
    Ok(true)
}

pub(super) fn resume(
    buffers: &mut Buffers,
    cursor: &mut Cursor,
    path: &Path,
    stopped: &AtomicBool,
) -> Result<()> {
    while let Some(stage) = &cursor.stage {
        ensure!(!stopped.load(Ordering::Acquire), "root retired");
        let bytes = &mut buffers.wire;
        bytes.clear();
        let file = fs::File::open(path.with_extension("wire"))?;
        let n = usize::try_from(file.metadata()?.len())?;
        ensure!(n <= PART + 65536, "oversized staged upload");
        bytes.reserve_exact(n + 1);
        file.take((PART + 65537) as u64).read_to_end(bytes)?;
        let (seq, index) = position(bytes)?;
        let hash = digest(bytes);
        let grant = cursor.grant.as_ref().context("missing grant")?;
        match stage {
            Stage::Parts { size } => {
                ensure!(seq == cursor.next, "stale pending checkpoint");
                if index == FINAL {
                    cursor.open(b'C', FINAL, bytes)?;
                    cursor.advance(hash)?;
                    cursor.stage = Some(Stage::Commit);
                    cursor.save(path)?;
                    fileroach_core::crash_at("inbox.before_commit");
                    continue;
                }
                // Refuse to commit a locally damaged retry, even when the
                // provider would accept the corrupted bytes.
                buffers.scratch.clear();
                buffers.scratch.extend_from_slice(bytes);
                cursor.open(b'D', index, &mut buffers.scratch)?;
                let receipt = provider::upload(grant, 0, bytes)?;
                fileroach_core::crash_at("inbox.after_part_put");
                prepare(
                    buffers,
                    cursor,
                    path,
                    *size,
                    index + 1,
                    Some(Link {
                        receipt,
                        digest: hash,
                    }),
                )?;
            }
            Stage::Commit => {
                ensure!(
                    hash == cursor.previous && index == FINAL,
                    "damaged pending commit"
                );
                cursor.last_receipt = Some(provider::upload(grant, 1, bytes)?);
                fileroach_core::crash_at("inbox.after_commit_put");
                cursor.stage = None;
                cursor.save(path)?;
                for ext in ["spool", "wire"] {
                    let _ = fs::remove_file(path.with_extension(ext));
                }
            }
        }
    }
    Ok(())
}

fn parse(plain: &[u8]) -> Result<(u64, Option<Link>, &[u8])> {
    let end = plain
        .iter()
        .position(|&b| b == b'\n')
        .context("missing record header")?;
    ensure!(end < 65536, "oversized record header");
    let (size, head) = serde_json::from_slice(&plain[..end])?;
    Ok((size, head, &plain[end + 1..]))
}

fn reconstruct(
    buffers: &mut Buffers,
    reader: &provider::Reader,
    ws: &PairedWorkspace,
    cursor: &Cursor,
    commit: &mut [u8],
    stopped: &AtomicBool,
) -> Result<fs::File> {
    let (size, mut head, body) = parse(cursor.open(b'C', FINAL, commit)?)?;
    ws.check_delivery_space(size)?;
    let mut file = tempfile::tempfile_in(fileroach_core::state_directory()?)?;
    if size <= INLINE {
        ensure!(
            head.is_none() && body.len() as u64 == size,
            "invalid inline commit"
        );
        file.write_all(body)?;
    } else {
        ensure!(body.is_empty(), "unexpected commit contents");
        let key = object(&cursor.prefix, 0);
        for index in (0..size.div_ceil(PART as u64)).rev() {
            ensure!(!stopped.load(Ordering::Acquire), "root retired");
            let link = head.take().context("missing part reference")?;
            let bytes = &mut buffers.wire;
            reader.read_into(&key, &link.receipt, PART + 65536, bytes)?;
            ensure!(digest(bytes) == link.digest, "wrong checkpoint part");
            let (length, previous, body) = parse(cursor.open(b'D', index, bytes)?)?;
            ensure!(
                length == size && body.len() == data_len(size, index)?,
                "invalid part length"
            );
            fileroach_core::check_staging_space(&file, body.len() as u64)?;
            file.seek(SeekFrom::Start(index * PART as u64))?;
            file.write_all(body)?;
            head = previous;
        }
        ensure!(head.is_none(), "extra checkpoint part");
    }
    file.rewind()?;
    Ok(file)
}

// Only a bounded window of provisional records survives a single listing.
// Keep ciphertext on private scratch disk. Once full, retain a bounded
// receipt instead and re-read that immutable version just before use.
#[cfg(test)]
const WINDOW: u64 = 128;
#[cfg(not(test))]
const WINDOW: u64 = 16_384;
const DISCOVERY_BYTES: u64 = 64 * 1024 * 1024;
const HISTORY_RECORD: u64 = 72;

enum Body {
    Cached(u64, usize),
    Remote(String),
}
struct Candidate {
    body: Body,
    hash: Hash,
    receipt: Hash,
}

// Verified history stores the ciphertext hash, receipt hash and a backwards
// link to the previous receipt in its bucket. Only the heads live in RAM.
// A crash before cursor advancement leaves an ignored, replaceable last row.
struct Receipts {
    heads: Vec<u64>,
}
impl Receipts {
    fn bucket(hash: &Hash) -> usize {
        u16::from_be_bytes([hash[0], hash[1]]) as usize
    }
    fn load(file: &mut fs::File, next: u64) -> Result<Self> {
        let mut heads = vec![0; 65536];
        file.rewind()?;
        let mut input = io::BufReader::new(file);
        for seq in 0..next {
            let mut row = [0; HISTORY_RECORD as usize];
            input.read_exact(&mut row)?;
            let bucket = Self::bucket(row[32..64].try_into()?);
            ensure!(
                row[64..] == u64::to_be_bytes(heads[bucket]),
                "damaged receipt index"
            );
            heads[bucket] = seq + 1;
        }
        Ok(Self { heads })
    }
    fn contains(&self, file: &mut fs::File, hash: &Hash) -> Result<bool> {
        let mut head = self.heads[Self::bucket(hash)];
        while head != 0 {
            file.seek(SeekFrom::Start(offset(head - 1)? + 32))?;
            let mut row = [0; 40];
            file.read_exact(&mut row)?;
            if row[..32] == *hash {
                return Ok(true);
            }
            let previous = u64::from_be_bytes(row[32..].try_into()?);
            ensure!(previous < head, "damaged receipt index");
            head = previous;
        }
        Ok(false)
    }
    fn append(&mut self, file: &mut fs::File, seq: u64, hash: &Hash, receipt: &Hash) -> Result<()> {
        let head = &mut self.heads[Self::bucket(receipt)];
        file.seek(SeekFrom::Start(offset(seq)?))?;
        file.write_all(hash)?;
        file.write_all(receipt)?;
        file.write_all(&head.to_be_bytes())?;
        *head = seq + 1;
        Ok(())
    }
}

pub(super) fn history_path(path: &Path, prefix: &str) -> PathBuf {
    path.with_extension(format!("{prefix}.verified"))
}

fn offset(seq: u64) -> Result<u64> {
    seq.checked_mul(HISTORY_RECORD)
        .context("checkpoint index overflow")
}

pub(super) fn drain(
    buffers: &mut Buffers,
    reader: &provider::Reader,
    cursor: &mut Cursor,
    path: &Path,
    stopped: &AtomicBool,
    mut workspace: impl FnMut(&Cursor) -> Result<PairedWorkspace>,
) -> Result<()> {
    let directory = path.parent().context("missing cursor directory")?;
    let mut history = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .read(true)
        .write(true)
        .open(history_path(path, &cursor.prefix))?;
    ensure!(
        history.metadata()?.is_file() && history.metadata()?.len() >= offset(cursor.next)?,
        "missing verified checkpoint history"
    );
    let mut receipts = Receipts::load(&mut history, cursor.next)?;
    let key = object(&cursor.prefix, 1);
    let mut target = None;
    let mut active = None;
    let mut retries = 0;
    loop {
        let mut candidates = BTreeMap::<u64, Candidate>::new();
        let mut spool = tempfile::tempfile_in(directory)?;
        let mut cached = 0;
        let mut observed = cursor.next;
        let limit = cursor.next.saturating_add(WINDOW);
        reader.list(&key, stopped, |receipt| {
            ensure!(!stopped.load(Ordering::Acquire), "root retired");
            let receipt_hash = digest(receipt.as_bytes());
            if receipts.contains(&mut history, &receipt_hash)? {
                return Ok(());
            }
            let bytes = reader.read(&key, receipt, MAX_COMMIT)?;
            let (seq, kind) = position(&bytes)?;
            ensure!(kind == FINAL, "invalid commit");
            let count = seq.checked_add(1).context("invalid sequence")?;
            observed = observed.max(count);
            let hash = digest(&bytes);
            if seq < cursor.next {
                history.seek(SeekFrom::Start(offset(seq)?))?;
                let mut expected = [0; 32];
                history.read_exact(&mut expected)?;
                ensure!(expected == hash, "conflicting past checkpoint {}", count);
            } else if seq < limit {
                if let Some(old) = candidates.get(&seq) {
                    ensure!(old.hash == hash, "conflicting checkpoint {}", count);
                } else {
                    let body = if cached + bytes.len() as u64 <= DISCOVERY_BYTES {
                        fileroach_core::check_staging_space(&spool, bytes.len() as u64)?;
                        let body = Body::Cached(cached, bytes.len());
                        spool.write_all(&bytes)?;
                        cached += bytes.len() as u64;
                        body
                    } else {
                        Body::Remote(receipt.to_owned())
                    };
                    candidates.insert(
                        seq,
                        Candidate {
                            body,
                            hash,
                            receipt: receipt_hash,
                        },
                    );
                }
            }
            Ok(())
        })?;
        let end = *target.get_or_insert(observed);
        while cursor.next < end {
            ensure!(!stopped.load(Ordering::Acquire), "root retired");
            let Some(record) = candidates.remove(&cursor.next) else {
                break;
            };
            let mut bytes = match record.body {
                Body::Cached(at, size) => {
                    spool.seek(SeekFrom::Start(at))?;
                    let mut bytes = vec![0; size];
                    spool.read_exact(&mut bytes)?;
                    bytes
                }
                Body::Remote(receipt) => reader.read(&key, &receipt, MAX_COMMIT)?,
            };
            let hash = record.hash;
            ensure!(digest(&bytes) == hash, "damaged discovery spool");
            ensure!(
                cursor.installing.is_none_or(|p| p == hash),
                "interrupted checkpoint changed"
            );
            if active.is_none() {
                active = Some(workspace(cursor)?);
            }
            let ws = active.as_mut().unwrap();
            let mut file = reconstruct(buffers, reader, ws, cursor, &mut bytes, stopped)?;
            if cursor.next == 0 {
                let mut baseline = [0; 32];
                file.read_exact(&mut baseline)?;
                cursor.original = Some(baseline);
            }
            let prior_pin = cursor.installing.replace(hash);
            let mut pinned = false;
            let result = ws.receive_spooled(
                &cursor.prefix,
                &cursor.ignore,
                &cursor.applied,
                &mut file,
                || {
                    cursor.save(path)?;
                    pinned = true;
                    Ok(())
                },
            );
            if !pinned {
                cursor.installing = prior_pin;
            }
            let delta = result?;
            // Retire keys without losing the ability to recognize a conflicting
            // late copy. The digest is public ciphertext metadata only.
            fileroach_core::check_staging_space(&history, HISTORY_RECORD)?;
            receipts.append(&mut history, cursor.next, &hash, &record.receipt)?;
            history.sync_all()?;
            cursor.applied.extend(delta);
            cursor.installing = None;
            cursor.advance(hash)?;
            #[cfg(feature = "fault-injection")]
            if std::env::var_os("FILEROACH_TEST_FAIL_CURSOR_ADVANCE").is_some() {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC).into());
            }
            cursor.save(path)?;
        }
        if cursor.next >= end && cursor.installing.is_none() {
            return Ok(());
        }
        if cursor.next == limit && cursor.next < end {
            retries = 0;
            continue;
        }
        if retries == 2 {
            bail!(
                "incomplete drain, missing checkpoint {}",
                cursor.next.saturating_add(1)
            );
        }
        thread::sleep(Duration::from_millis(200 << retries));
        retries += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verified_receipts_survive_large_backlogs_and_interrupted_saves() -> Result<()> {
        let mut file = tempfile::tempfile()?;
        let mut index = Receipts::load(&mut file, 0)?;
        for seq in 0..10_001u64 {
            let key = digest(&seq.to_be_bytes());
            index.append(&mut file, seq, &[1; 32], &key)?;
        }
        let mut restored = Receipts::load(&mut file, 10_000)?;
        for seq in 0..10_000u64 {
            assert!(restored.contains(&mut file, &digest(&seq.to_be_bytes()))?);
        }
        let stale = digest(&10_000u64.to_be_bytes());
        assert!(!restored.contains(&mut file, &stale)?);
        let mut collision = stale;
        collision[31] ^= 1;
        restored.append(&mut file, 10_000, &[2; 32], &collision)?;
        assert!(restored.contains(&mut file, &collision)?);
        assert!(!restored.contains(&mut file, &stale)?);
        Ok(())
    }

    #[test]
    fn records_bind_stream_policy_position_type_and_previous_commit() -> Result<()> {
        let mut c = Cursor {
            chain: Chain::fresh()?,
            prefix: random()?,
            ..Default::default()
        };
        let wire = c.seal(b'D', 3, b"private".to_vec())?;
        assert_eq!(c.open(b'D', 3, &mut wire.clone())?, b"private");
        assert_ne!(wire, c.seal(b'D', 3, b"private".to_vec())?);
        assert!(c.open(b'C', 3, &mut wire.clone()).is_err());
        assert!(c.open(b'D', 2, &mut wire.clone()).is_err());
        assert!(
            c.open(b'D', 3, &mut wire[..wire.len() - 1].to_vec())
                .is_err()
        );
        for at in [0, 8, 16, HEADER, wire.len() - 1] {
            let mut other = wire.clone();
            other[at] ^= 1;
            assert!(c.open(b'D', 3, &mut other).is_err());
        }
        c.binding[0] ^= 1;
        assert!(c.open(b'D', 3, &mut wire.clone()).is_err());
        c.binding[0] ^= 1;
        c.previous[0] ^= 1;
        assert!(c.open(b'D', 3, &mut wire.clone()).is_err());
        c.previous[0] ^= 1;
        let old = c.chain.0;
        c.chain = c.chain.next();
        assert_ne!(old, c.chain.0);
        assert!(c.open(b'D', 3, &mut wire.clone()).is_err());
        c.chain = Chain(*Identity::generate()?.private());
        assert!(c.open(b'D', 3, &mut wire.clone()).is_err());
        c.chain = Chain(old);
        c.prefix = random()?;
        assert!(c.open(b'D', 3, &mut wire.clone()).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "streams over 8 GiB through the encrypted sender spool without retaining it"]
    fn beyond_eight_gib() -> Result<()> {
        struct Verify<'a>(&'a Cursor, u64);
        impl Write for Verify<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let mut wire = bytes.to_vec();
                let body = self
                    .0
                    .open(b'S', self.1, &mut wire)
                    .map_err(io::Error::other)?;
                assert_eq!(body.len(), if self.1 == 1024 { 17 } else { PART });
                assert!(body.iter().all(|v| *v == self.1 as u8));
                self.1 += 1;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let cursor = Cursor {
            chain: Chain::fresh()?,
            prefix: random()?,
            ..Default::default()
        };
        let mut verify = Verify(&cursor, 0);
        let mut sink = Capture {
            cursor: &cursor,
            out: &mut verify,
            buf: vec![],
            index: 0,
            size: 0,
        };
        for i in 0..1024 {
            sink.write_all(&vec![i as u8; PART])?;
        }
        sink.write_all(&[0; 17])?;
        sink.finish_part()?;
        assert_eq!(sink.size, (8u64 << 30) + 17);
        assert_eq!(verify.1, 1025);
        Ok(())
    }
}
