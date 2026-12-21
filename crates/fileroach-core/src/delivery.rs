//! Incremental offline checkpoints. Never advance the live peer's journal on an inbox receipt.
use super::*;
use anyhow::Context;
use protocol::{MAX_MANIFEST_BYTES, MAX_MANIFEST_ENTRIES, manifest_entry_bytes};
use serde::de::{Deserializer, Error, MapAccess, Visitor};
use std::io::{self, Seek};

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

pub(super) fn fingerprint(base: &impl Serialize) -> Result<[u8; 32]> {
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

// Count before streaming so a receiver can delimit JSON without collecting a
// manifest-sized line. The same accounting limits apply across all parts.
#[derive(Default)]
struct Length(u64);
impl Write for Length {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("manifest length overflow"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// serde_json materializes each string before calling a map visitor. Stop
// reading oversized strings before that allocation, including escaped JSON.
// Paths and link targets allow 4096 bytes, each escaped byte needs at most six.
struct FieldLimit<R> {
    input: R,
    length: Option<usize>,
    escaped: bool,
}
impl<R: Read> Read for FieldLimit<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        for &byte in &buf[..n] {
            if let Some(length) = &mut self.length {
                if !self.escaped && byte == b'"' {
                    self.length = None;
                    continue;
                }
                self.escaped = !self.escaped && byte == b'\\';
                *length += 1;
                if *length > 4096 * 6 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "oversized manifest field",
                    ));
                }
            } else if byte == b'"' {
                self.length = Some(0);
            }
        }
        Ok(n)
    }
}

fn read_manifest(reader: &mut impl Read) -> Result<DeliveryState> {
    let mut length = [0; 8];
    reader.read_exact(&mut length)?;
    let length = u64::from_be_bytes(length);
    // Even maximal JSON escaping must be bounded before decoding any single value.
    ensure!(
        length <= 8 * MAX_MANIFEST_BYTES as u64,
        "invalid encoded manifest size"
    );
    let mut manifest = reader.take(length);
    let limited = FieldLimit {
        input: &mut manifest,
        length: None,
        escaped: false,
    };
    let mut de = serde_json::Deserializer::from_reader(limited);
    let delta = deserialize_delivery_state(&mut de)?;
    de.end()?;
    ensure!(manifest.limit() == 0, "short checkpoint manifest");

    Ok(delta)
}

impl PairedWorkspace {
    // Only an exact settled baseline can authorize offline removals.
    fn delivery_base(
        &self,
        stream: Option<&str>,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
    ) -> Result<Manifest> {
        let (mut base, policy) = Journal::preview_matching(&self.workspace.id, stream, |keys| {
            keys == self.identity_binding
        })?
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
        next: u64,
        original: Option<&[u8; 32]>,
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
        journal.adopt_delivery(prefix, next, applied, original, baseline.files)
    }

    /// Stream the baseline, length-prefixed manifest and verified file bodies.
    pub fn write_delivery(
        &mut self,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
        output: &mut impl Write,
    ) -> Result<DeliveryState> {
        let base = self.delivery_base(None, ignore, previous)?;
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
        let mut header = Length::default();
        serde_json::to_writer(&mut header, &delta)?;
        let size = delta.values().try_fold(header.0 + 40, |total, entry| {
            if let Some(Entry::File(file)) = entry {
                total
                    .checked_add(file.size)
                    .context("checkpoint size overflow")
            } else {
                Ok(total)
            }
        })?;
        ws.check_staging_budget(size, 0)?;
        check_staging_space(&std::fs::File::open(state_directory()?)?, size)?;
        output.write_all(&fingerprint(&base)?)?;
        output.write_all(&header.0.to_be_bytes())?;
        serde_json::to_writer(&mut *output, &delta)?;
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
        self.workspace.check_staging_budget(size, size)?;
        check_staging_space(&std::fs::File::open(state_directory()?)?, size)
    }

    /// Verify the complete temporary file before the first visible installation.
    /// File bodies are read a second time during normal, hash-checked staging.
    pub fn receive_spooled(
        &mut self,
        stream: &str,
        ignore: &[IgnoreRule],
        previous: &DeliveryState,
        file: &mut std::fs::File,
        before_install: impl FnOnce() -> Result<()>,
    ) -> Result<DeliveryState> {
        let base = self.delivery_base(Some(stream), ignore, previous)?;
        file.rewind()?;
        let mut reader = BufReader::new(&mut *file);
        let mut expected = [0; 32];
        reader.read_exact(&mut expected)?;
        ensure!(
            expected == fingerprint(&base)?,
            "inbox baseline changed, preserving local files"
        );
        let delta = read_manifest(&mut reader)?;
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
                if let Some(Entry::File(version)) = after {
                    pending.finish(ws, file)?;
                    file.seek_relative(i64::try_from(version.size)?)?;
                }
                continue;
            }
            if let Some(Entry::File(version)) = after {
                pending.push(ws, file, path, version, before)?;
            } else {
                pending.finish(ws, file)?;
                let installed = ws.apply_recorded(path, before, after.as_ref(), None)?;
                ws.cleanup_installs(installed)?;
            }
        }
        pending.finish(ws, file)?;
        crate::crash_at("inbox.after_install");
        Ok(delta)
    }
}

pub(super) fn overlay(base: &mut Manifest, previous: &DeliveryState) {
    for (path, entry) in previous {
        if let Some(entry) = entry {
            base.insert(path.clone(), entry.clone());
        } else {
            base.remove(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "large manifest streaming stress test"]
    fn manifest_spans_many_parts() -> Result<()> {
        let mut state = DeliveryState::new();
        let base = "a/".repeat(510);
        for i in 0..34000 {
            state.insert(format!("{base}{i}"), None);
        }
        let mut count = Length::default();
        serde_json::to_writer(&mut count, &state)?;
        assert!(count.0 > 32 * 1024 * 1024);
        let mut file = tempfile::tempfile()?;
        file.write_all(&count.0.to_be_bytes())?;
        serde_json::to_writer(io::BufWriter::new(&file), &state)?;
        file.write_all(b"body")?;
        file.rewind()?;
        let mut reader = BufReader::new(file);
        assert_eq!(read_manifest(&mut reader)?, state);
        let mut body = [0; 4];
        reader.read_exact(&mut body)?;
        assert_eq!(&body, b"body");
        Ok(())
    }

    #[test]
    fn rejects_large_path_and_target_before_reading_the_whole_field() {
        for start in [r#"{"a\""#, r#"{"path":{"Symlink":""#] {
            let mut encoded = 1_000_000u64.to_be_bytes().to_vec();
            encoded.extend(start.as_bytes());
            let mut input = io::Cursor::new(encoded).chain(io::repeat(b'x'));
            assert!(
                read_manifest(&mut input)
                    .unwrap_err()
                    .to_string()
                    .contains("oversized manifest field")
            );
            let (prefix, _) = input.into_inner();
            assert!(prefix.position() > 8);
        }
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
