//! Shared on-disk entry layout for the sync journal and installation records.
use crate::workspace::{ContentId, Entry, Snapshot, valid_path};
use anyhow::{Context, Result, ensure};

// Disk-only encoding. Wire JSON and the bytes hashed into operation proofs stay independent.
fn append_entry(bytes: &mut Vec<u8>, entry: &Entry) -> Result<()> {
    match entry {
        Entry::Directory => bytes.push(0),
        Entry::File(file) => {
            bytes.extend([1, u8::from(file.executable)]);
            bytes.extend(file.size.to_be_bytes());
            bytes.extend(file.hash.0);
        }
        Entry::Symlink(target) => {
            bytes.push(2);
            bytes.extend(target.as_bytes());
        }
        Entry::Unsupported => anyhow::bail!("cannot journal unsupported entry"),
    }
    Ok(())
}

pub(crate) fn decode_entry(path: &str, bytes: &[u8]) -> Result<Entry> {
    ensure!(valid_path(path), "invalid journal baseline path");
    let entry = match bytes {
        [0] => Entry::Directory,
        [1, flag @ 0..=1, data @ ..] if data.len() == 40 => Entry::File(Snapshot {
            size: u64::from_be_bytes(data[..8].try_into()?),
            hash: ContentId(data[8..].try_into()?),
            executable: *flag == 1,
        }),
        [2, target @ ..] => Entry::Symlink(std::str::from_utf8(target)?.to_owned()),
        _ => anyhow::bail!("invalid baseline entry for {path:?}"),
    };
    entry.validate(path)?;
    Ok(entry)
}

pub(crate) fn encode_entry(entry: &Entry) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(42);
    append_entry(&mut bytes, entry)?;
    Ok(bytes)
}

// A zero length means absence. Present entries include at least a type byte.
pub(crate) fn put_entry(bytes: &mut Vec<u8>, entry: Option<&Entry>) -> Result<()> {
    let start = bytes.len();
    bytes.extend([0; 2]);
    if let Some(entry) = entry {
        append_entry(bytes, entry)?;
        let length = u16::try_from(bytes.len() - start - 2)?;
        bytes[start..start + 2].copy_from_slice(&length.to_be_bytes());
    }
    Ok(())
}

pub(crate) fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N]> {
    Ok(bytes
        .split_off(..N)
        .context("truncated disk record")?
        .try_into()?)
}

pub(crate) fn field<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = u16::from_be_bytes(take(bytes)?) as usize;
    bytes.split_off(..n).context("truncated disk field")
}

pub(crate) fn get_entry(path: &str, bytes: &mut &[u8]) -> Result<Option<Entry>> {
    let entry = field(bytes)?;
    (!entry.is_empty())
        .then(|| decode_entry(path, entry))
        .transpose()
}
