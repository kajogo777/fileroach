//! Incremental offline checkpoints. Never advance the live peer's journal on an inbox receipt.
use super::*;
use anyhow::Context;
use protocol::{MAX_MANIFEST_BYTES, MAX_MANIFEST_ENTRIES, manifest_entry_bytes};
use serde::de::{Deserializer, Error, MapAccess, Visitor};
use std::io::{self, Seek};

pub const MAX_DELIVERY: usize = 32 * 1024 * 1024;
pub type DeliveryState = BTreeMap<String, Option<Entry>>;

// Account for tombstones as well as live entries. They remain in the cursor
// for the entire grant, even after a path disappears from the workspace.
#[derive(Default)]
struct Usage {
    entries: usize,
    bytes: usize,
}

impl Usage {
    fn add(&mut self, path: &str, entry: &Option<Entry>) -> Result<()> {
        self.entries += 1;
        self.bytes += manifest_entry_bytes(path.len(), entry.as_ref());
        ensure!(
            self.entries <= MAX_MANIFEST_ENTRIES && self.bytes <= MAX_MANIFEST_BYTES,
            "inbox state exceeds the manifest limit"
        );
        Ok(())
    }

    fn merged(mut self, previous: &DeliveryState, delta: &DeliveryState) -> Result<()> {
        for (path, entry) in delta {
            self.add(path, entry)?;
        }
        for (path, entry) in previous {
            if !delta.contains_key(path) {
                self.add(path, entry)?;
            }
        }
        Ok(())
    }
}

impl<'de> Visitor<'de> for Usage {
    type Value = DeliveryState;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an inbox manifest")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut state = DeliveryState::new();
        while let Some((path, entry)) = map.next_entry::<String, Option<Entry>>()? {
            self.add(&path, &entry).map_err(A::Error::custom)?;
            if state.insert(path, entry).is_some() {
                return Err(A::Error::custom("duplicate inbox manifest path"));
            }
        }
        Ok(state)
    }
}

/// Apply the same manifest bounds to persisted cursors and incoming checkpoints.
pub fn deserialize_delivery_state<'de, D: Deserializer<'de>>(
    de: D,
) -> Result<DeliveryState, D::Error> {
    de.deserialize_map(Usage::default())
}

fn fingerprint(base: &impl Serialize) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, base)?;
    Ok(hash.finalize().into())
}

impl Workspace {
    pub(super) fn verified_bytes(&self, path: &str, version: &Snapshot) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.append_verified(path, version, &mut bytes)?;
        Ok(bytes)
    }

    fn append_verified(&self, path: &str, version: &Snapshot, bytes: &mut Vec<u8>) -> Result<()> {
        let start = bytes.len();
        self.open_file(path, version)?
            .take(version.size + 1)
            .read_to_end(bytes)?;
        let bytes = &bytes[start..];
        ensure!(
            bytes.len() as u64 == version.size
                && ContentId(Sha256::digest(bytes).into()) == version.hash,
            "changed during capture: {path:?}"
        );
        Ok(())
    }
}

// Limit the serialized form too. JSON escaping can expand a valid in-memory
// manifest considerably. Leave room for the newline in the first part.
struct Header(Vec<u8>);

impl Write for Header {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() >= MAX_DELIVERY - self.0.len() {
            return Err(io::Error::other("checkpoint manifest too large"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl PairedWorkspace {
    // Only an exact settled baseline can authorize offline removals.
    fn delivery_base(&self, ignore: &[IgnoreRule], previous: &DeliveryState) -> Result<Manifest> {
        let (mut base, policy) =
            Journal::preview_matching(&self.workspace.id, |keys| keys == self.identity_binding)?
                .context("inbox requires a confirmed shared checkpoint")?;
        ensure!(policy == ignore, "inbox policy changed");
        overlay(&mut base, previous);
        Ok(base)
    }

    /// Reconnect after offline installation. Only use a previously verified
    /// cursor from this exact workspace, policy and peer.
    pub fn adopt_delivery(
        &self,
        peer: &ReplicaState,
        ignore: &[IgnoreRule],
        prefix: &str,
        original: &[u8; 32],
        applied: &DeliveryState,
    ) -> Result<()> {
        ensure!(
            prefix.len() == 32 && prefix.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid inbox prefix"
        );
        for (path, entry) in applied {
            self.workspace.check_path(path)?;
            if let Some(entry) = entry {
                entry.validate(path)?;
            }
        }
        let (journal, baseline) = Journal::open(
            &self.workspace,
            &peer.identity,
            peer.generation,
            ignore,
            Some(&self.identity_binding),
        )?;
        journal.adopt_delivery(prefix, applied, || {
            ensure!(
                fingerprint(&baseline.files)? == *original,
                "live journal changed since inbox delivery"
            );
            Ok(())
        })
    }

    pub fn capture_delivery(
        &mut self,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
    ) -> Result<(Vec<u8>, DeliveryState)> {
        let mut payload = Vec::new();
        let delta = self.write_delivery(ignore, previous, &mut payload, MAX_DELIVERY as u64)?;
        Ok((payload, delta))
    }

    /// Produce the sequential checkpoint format without buffering file bodies.
    /// Reject insufficient grant space before copying any file contents.
    pub fn write_delivery(
        &mut self,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
        output: &mut impl Write,
        capacity: u64,
    ) -> Result<DeliveryState> {
        let base = self.delivery_base(ignore, previous)?;
        let ws = &mut self.workspace;
        ws.refresh(true, false)?;
        let mut delta = DeliveryState::new();
        let mut usage = Usage::default();
        // Count changed paths only once, including removals.
        for path in base
            .keys()
            .chain(ws.manifest.keys().filter(|p| !base.contains_key(*p)))
        {
            if base.get(path) != ws.manifest.get(path) {
                ws.check_path(path)?;
                let after = ws.manifest.get(path);
                if let Some(entry) = after {
                    entry.validate(path)?;
                }
                let entry = after.cloned();
                usage.add(path, &entry)?;
                delta.insert(path.clone(), entry);
            }
        }
        if delta.is_empty() {
            return Ok(delta);
        }
        Usage::default().merged(previous, &delta)?;
        let mut header = Header(fingerprint(&base)?.to_vec());
        serde_json::to_writer(&mut header, &delta)?;
        let Header(mut payload) = header;
        payload.push(b'\n');
        let size = delta
            .values()
            .try_fold(payload.len() as u64, |total, entry| {
                if let Some(Entry::File(file)) = entry {
                    total
                        .checked_add(file.size)
                        .context("checkpoint size overflow")
                } else {
                    Ok(total)
                }
            })?;
        ensure!(
            size <= capacity,
            "checkpoint needs {size} bytes but only {capacity} bytes of upload grants are available. Keep the sender running and reconnect for direct sync"
        );
        if size > MAX_DELIVERY as u64 {
            ws.check_staging_budget(size, size)?;
        }
        output.write_all(&payload)?;
        drop(payload);
        let mut buf = [0u8; 65536];
        for (path, entry) in &delta {
            if let Some(Entry::File(version)) = entry {
                let mut file = ws.open_file(path, version)?;
                let mut remaining = version.size;
                let mut hash = Sha256::new();
                while remaining > 0 {
                    ws.check_active()?;
                    let n = remaining.min(buf.len() as u64) as usize;
                    file.read_exact(&mut buf[..n])?;
                    hash.update(&buf[..n]);
                    output.write_all(&buf[..n])?;
                    remaining -= n as u64;
                }
                ensure!(
                    file.read(&mut buf[..1])? == 0
                        && ContentId(hash.finalize().into()) == version.hash,
                    "changed during capture: {path:?}"
                );
            }
        }
        ws.verify_root()?;
        Ok(delta)
    }

    pub fn check_delivery_space(&self, size: u64) -> Result<()> {
        self.workspace.check_staging_budget(size, size)
    }

    /// Verify the complete temporary file before the first visible installation.
    /// File bodies are read a second time during normal, hash-checked staging.
    pub fn receive_spooled(
        &mut self,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
        file: &mut std::fs::File,
        before_install: impl FnOnce() -> Result<()>,
    ) -> Result<DeliveryState> {
        let base = self.delivery_base(ignore, previous)?;
        file.rewind()?;
        let mut reader = BufReader::new(&mut *file);
        let mut expected = [0; 32];
        reader.read_exact(&mut expected)?;
        ensure!(
            expected == fingerprint(&base)?,
            "inbox baseline changed, preserving local files"
        );
        let mut manifest = Vec::new();
        reader
            .by_ref()
            .take((MAX_DELIVERY - 32) as u64)
            .read_until(b'\n', &mut manifest)?;
        ensure!(
            manifest.pop() == Some(b'\n'),
            "missing or oversized checkpoint manifest"
        );
        let mut de = serde_json::Deserializer::from_slice(&manifest);
        let delta = deserialize_delivery_state(&mut de)?;
        de.end()?;
        drop(manifest);
        Usage::default().merged(previous, &delta)?;
        let start = reader.stream_position()?;
        for (path, after) in &delta {
            self.workspace.check_path(path)?;
            if let Some(entry) = after {
                entry.validate(path)?;
            }
            if let Some(Entry::File(version)) = after {
                self.workspace.check_active()?;
                let mut hash = Sha256::new();
                let n = io::copy(&mut reader.by_ref().take(version.size), &mut hash)?;
                ensure!(
                    n == version.size && ContentId(hash.finalize().into()) == version.hash,
                    "checkpoint content mismatch"
                );
            }
        }
        ensure!(
            reader.fill_buf()?.is_empty(),
            "unexpected checkpoint contents"
        );
        file.seek(io::SeekFrom::Start(start))?;
        self.install_batch(
            &base,
            Batch {
                delta,
                ..Default::default()
            },
            Some(file),
            before_install,
        )
    }

    pub fn receive_delivery(
        &mut self,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
        payload: &[u8],
        before_install: impl FnOnce() -> Result<()>,
    ) -> Result<DeliveryState> {
        let base = self.delivery_base(ignore, previous)?;
        self.apply_delivery(&base, previous, payload, before_install)
    }

    fn apply_delivery(
        &mut self,
        base: &Manifest,
        previous: &DeliveryState,
        payload: &[u8],
        before_install: impl FnOnce() -> Result<()>,
    ) -> Result<DeliveryState> {
        ensure!(payload.len() <= MAX_DELIVERY, "checkpoint too large");
        let (expected, payload) = payload
            .split_at_checked(32)
            .context("missing checkpoint baseline")?;
        ensure!(
            expected == fingerprint(base)?,
            "inbox baseline changed, preserving local files"
        );
        let mut changes = Batch::default();
        changes.add(&self.workspace, payload)?;
        Usage::default().merged(previous, &changes.delta)?;
        self.install_batch(base, changes, None, before_install)
    }

    /// A checkpoint index is authenticated alongside its content. The first digest
    /// binds it to the settled journal, the second covers every touched path,
    /// including explicit deletions and edits that later reverted to the baseline.
    pub fn delivery_digest(state: &DeliveryState) -> Result<[u8; 32]> {
        fingerprint(state)
    }

    pub fn receive_indexed(
        &mut self,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
        baseline: &[u8; 32],
        target: &[u8; 32],
        parts: &[Vec<u8>],
        before_install: impl FnOnce() -> Result<()>,
    ) -> Result<DeliveryState> {
        let mut base = self.delivery_base(ignore, &DeliveryState::new())?;
        ensure!(
            &fingerprint(&base)? == baseline,
            "inbox baseline changed, preserving local files"
        );
        overlay(&mut base, previous);
        let mut batch = Batch::default();
        let mut budget = MAX_DELIVERY;
        for part in parts {
            budget = budget
                .checked_sub(part.len())
                .context("checkpoint group too large")?;
            // The individual before-digest describes the preceding sequential
            // version. When skipping versions the cumulative digests replace it.
            batch.add(&self.workspace, part.get(32..).context("short checkpoint")?)?;
        }
        Usage::default().merged(previous, &batch.delta)?;
        let mut final_state = previous.clone();
        final_state.extend(batch.delta.clone());
        ensure!(
            &fingerprint(&final_state)? == target,
            "incomplete inbox checkpoint"
        );
        // Never displace an independent edit to a path with no net change.
        batch
            .delta
            .retain(|path, entry| base.get(path) != entry.as_ref());
        self.install_batch(&base, batch, None, before_install)?;
        Ok(final_state)
    }

    fn install_batch(
        &mut self,
        base: &Manifest,
        batch: Batch<'_>,
        mut spool: Option<&mut std::fs::File>,
        before_install: impl FnOnce() -> Result<()>,
    ) -> Result<DeliveryState> {
        let Batch { delta, files, .. } = batch;
        let ws = &mut self.workspace;
        ws.refresh(true, false)?;
        for (path, after) in &delta {
            let live = ws.manifest.get(path);
            ensure!(
                live == base.get(path) || live == after.as_ref(),
                "inbox conflict at {path:?}, preserving local edit"
            );
        }

        // Failed validation must leave the previous cursor available for
        // normal live conflict handling. Pin only before the first write.
        before_install()?;
        let mut pending = protocol::DeliveryFiles::default();
        for (path, after) in delta
            .iter()
            .rev()
            .filter(|(_, e)| e.is_none())
            .chain(delta.iter().filter(|(_, e)| e.is_some()))
        {
            let before = ws.manifest.get(path);
            if before == after.as_ref() {
                if let (Some(reader), Some(Entry::File(file))) = (&mut spool, after) {
                    reader.seek_relative(i64::try_from(file.size)?)?;
                }
                continue;
            }
            if let Some(Entry::File(file)) = after {
                if let Some(reader) = &mut spool {
                    ws.put(path, file, before, *reader)?;
                } else {
                    pending.push(ws, &files, path, file, before)?;
                }
            } else {
                pending.finish(ws, &files)?;
                let installed = ws.apply_recorded(path, before, after.as_ref(), None)?;
                ws.cleanup_installs(installed)?;
            }
        }
        pending.finish(ws, &files)?;
        crate::crash_at("inbox.after_install");
        Ok(delta)
    }
}

fn overlay(base: &mut Manifest, previous: &DeliveryState) {
    for (path, entry) in previous {
        if let Some(entry) = entry {
            base.insert(path.clone(), entry.clone());
        } else {
            base.remove(path);
        }
    }
}

#[derive(Default)]
struct Batch<'a> {
    usage: Usage,
    delta: DeliveryState,
    files: BTreeMap<String, &'a [u8]>,
}
impl<'a> Batch<'a> {
    fn add(&mut self, ws: &Workspace, payload: &'a [u8]) -> Result<()> {
        let end = payload
            .iter()
            .position(|&b| b == b'\n')
            .context("missing checkpoint manifest")?;
        let mut de = serde_json::Deserializer::from_slice(&payload[..end]);
        let delta = deserialize_delivery_state(&mut de)?;
        de.end()?;
        let mut contents = &payload[end + 1..];
        for (path, after) in delta {
            ws.check_path(&path)?;
            if let Some(entry) = &after {
                entry.validate(&path)?;
            }
            if let Some(Entry::File(file)) = &after {
                let (bytes, rest) = contents
                    .split_at_checked(usize::try_from(file.size)?)
                    .context("short checkpoint")?;
                ensure!(
                    ContentId(Sha256::digest(bytes).into()) == file.hash,
                    "checkpoint content mismatch"
                );
                self.files.insert(path.clone(), bytes);
                contents = rest;
            }
            if let Some(old) = self.delta.get(&path) {
                self.usage.entries -= 1;
                self.usage.bytes -= manifest_entry_bytes(path.len(), old.as_ref());
            }
            self.usage.add(&path, &after)?;
            self.delta.insert(path, after);
        }
        ensure!(contents.is_empty(), "unexpected checkpoint contents");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_never_grows_past_the_first_part() {
        let mut header = Header(vec![0; MAX_DELIVERY - 2]);
        header.write_all(b"x").unwrap();
        assert!(header.write_all(b"y").is_err());
        assert_eq!(header.0.len(), MAX_DELIVERY - 1);
    }

    #[test]
    fn rejects_duplicate_paths_and_counts_tombstones_while_decoding() {
        let mut duplicate = serde_json::Deserializer::from_str(r#"{"a":null,"a":"Directory"}"#);
        assert!(deserialize_delivery_state(&mut duplicate).is_err());
        let mut two = serde_json::Deserializer::from_str(r#"{"a":null,"b":null}"#);
        let usage = Usage {
            entries: MAX_MANIFEST_ENTRIES - 1,
            bytes: 0,
        };
        assert!(two.deserialize_map(usage).is_err());
    }

    #[test]
    fn cumulative_budget_replaces_existing_entries_and_charges_symlinks() {
        let near_limit = || Usage {
            entries: MAX_MANIFEST_ENTRIES - 1,
            bytes: MAX_MANIFEST_BYTES - manifest_entry_bytes(1, None),
        };
        let previous = DeliveryState::from([("a".into(), Some(Entry::Directory))]);
        assert!(
            near_limit()
                .merged(&previous, &DeliveryState::from([("a".into(), None)]))
                .is_ok()
        );
        assert!(
            near_limit()
                .merged(&previous, &DeliveryState::from([("b".into(), None)]))
                .is_err()
        );
        let link = Some(Entry::Symlink("target".into()));
        assert!(
            near_limit()
                .merged(&previous, &DeliveryState::from([("a".into(), link)]))
                .is_err()
        );
    }
}
