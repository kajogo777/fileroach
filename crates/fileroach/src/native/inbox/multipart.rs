//! Large checkpoints use consecutive create-only slots. Each encrypted part
//! repeats the transfer ID, starting slot and total byte length. The envelope
//! binds the exact slot, so no extra remote list or overwrite rights are needed.
use super::*;
use fileroach_core::MAX_DELIVERY;
use std::io::Seek;

const MAGIC: &[u8; 16] = b"FR-MULTIPART-V1!";
const HEADER: usize = 16 + 16 + 8 + 8;

pub(super) fn is_part(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

pub(super) fn send(
    mut file: fs::File,
    first: usize,
    mut upload: impl FnMut(usize, &[u8]) -> Result<()>,
) -> Result<(usize, [u8; 32])> {
    let size = file.stream_position()?;
    file.rewind()?;
    let mut buf = vec![0; HEADER + MAX_DELIVERY];
    buf[..16].copy_from_slice(MAGIC);
    getrandom::getrandom(&mut buf[16..32])
        .map_err(|_| anyhow::anyhow!("inbox entropy unavailable"))?;
    buf[32..40].copy_from_slice(&(first as u64).to_be_bytes());
    buf[40..HEADER].copy_from_slice(&size.to_be_bytes());
    let mut remaining = size;
    let mut slot = first;
    let mut baseline = [0; 32];
    while remaining > 0 {
        let n = remaining.min(MAX_DELIVERY as u64) as usize;
        let part = &mut buf[..HEADER + n];
        file.read_exact(&mut part[HEADER..])?;
        if slot == first {
            baseline.copy_from_slice(&part[HEADER..HEADER + 32]);
        }
        upload(slot, part)?;
        remaining -= n as u64;
        slot += 1;
    }
    Ok((slot, baseline))
}

pub(super) fn receive(
    first: usize,
    mut part: Vec<u8>,
    read: impl Fn(usize) -> Result<Option<Vec<u8>>>,
    ws: &PairedWorkspace,
) -> Result<(fs::File, usize, [u8; 32])> {
    let header: [u8; HEADER] = part
        .get(..HEADER)
        .context("short multipart header")?
        .try_into()?;
    let start = u64::from_be_bytes(header[32..40].try_into()?);
    let size = u64::from_be_bytes(header[40..].try_into()?);
    let count = usize::try_from(size.div_ceil(MAX_DELIVERY as u64))?;
    ensure!(
        start == first as u64 && count >= 2 && count <= COUNT - first,
        "invalid multipart range"
    );
    ws.check_delivery_space(size)?;
    let mut file = tempfile::tempfile_in(fileroach_core::state_directory()?)?;
    let mut remaining = size;
    let mut baseline = [0; 32];
    for slot in first..first + count {
        if slot != first {
            drop(part);
            part = read(slot)?.context(
                "incomplete multipart upload. Wait for the sender to finish or reconnect",
            )?;
        }
        let n = remaining.min(MAX_DELIVERY as u64) as usize;
        ensure!(
            part.len() == HEADER + n && part[..HEADER] == header,
            "inconsistent multipart checkpoint"
        );
        if slot == first {
            baseline.copy_from_slice(&part[HEADER..HEADER + 32]);
        }
        file.write_all(&part[HEADER..])?;
        remaining -= n as u64;
    }
    Ok((file, first + count, baseline))
}
