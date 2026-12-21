//! Each new encrypted object ends with the initial journal digest, a digest
//! of all touched paths and a bitmap identifying their most recent writers.
//! At most 96 extra bytes regardless of tree size or number of changes.
use super::*;
use fileroach_core::MAX_DELIVERY;

const MASK: usize = COUNT / 8;
const TRAILER: usize = 64 + MASK;
pub(super) const MAX_PLAIN: usize = MAX_DELIVERY + TRAILER;

#[derive(Default)]
pub(super) struct Builder {
    baseline: Option<[u8; 32]>,
    writers: BTreeMap<String, usize>,
}

impl Builder {
    pub(super) fn append(
        &self,
        slot: usize,
        previous: &DeliveryState,
        patch: &DeliveryState,
        bytes: &mut Vec<u8>,
    ) -> Result<()> {
        let mut mask = [0u8; MASK];
        for (path, &index) in &self.writers {
            if !patch.contains_key(path) {
                mask[index / 8] |= 1 << (index % 8);
            }
        }
        mask[slot / 8] |= 1 << (slot % 8);
        let baseline = self.baseline.unwrap_or(bytes[..32].try_into()?);
        let mut target = previous.clone();
        target.extend(patch.clone());
        bytes.extend(baseline);
        bytes.extend(PairedWorkspace::delivery_digest(&target)?);
        bytes.extend(mask);
        Ok(())
    }

    // Advance only after storage accepted the object.
    pub(super) fn commit(
        &mut self,
        slot: usize,
        patch: &DeliveryState,
        bytes: &[u8],
    ) -> Result<()> {
        if self.baseline.is_none() {
            self.baseline = Some(bytes[..32].try_into()?);
        }
        for path in patch.keys() {
            self.writers.insert(path.clone(), slot);
        }
        Ok(())
    }
}

pub(super) struct Group {
    pub baseline: [u8; 32],
    pub target: [u8; 32],
    pub parts: Vec<Vec<u8>>,
}

pub(super) fn split(bytes: &mut Vec<u8>) -> Result<[u8; TRAILER]> {
    ensure!(bytes.len() >= TRAILER + 32, "short indexed checkpoint");
    let start = bytes.len() - TRAILER;
    let trailer = bytes[start..].try_into()?;
    bytes.truncate(start);
    Ok(trailer)
}

/// Return None to use sequential recovery when a group exceeds the budget.
pub(super) fn fetch(
    first: usize,
    last: usize,
    read: impl Fn(usize) -> Result<Vec<u8>> + Sync,
) -> Result<Option<Group>> {
    let mut head = read(last)?;
    // A multipart checkpoint needs all its consecutive slots. Replay from
    // the cursor if the head or any surviving writer belongs to one.
    if multipart::is_part(&head) {
        return Ok(None);
    }
    let trailer = split(&mut head)?;
    let needed = |i: usize| trailer[64 + i / 8] & (1 << (i % 8)) != 0;
    ensure!(
        needed(last) && !(last + 1..COUNT).any(needed),
        "invalid inbox index"
    );
    let mut used = head.len();
    let mut parts = Vec::new();
    // Fetch independent objects concurrently, then fold in sequence order.
    // A wave never starts until the preceding wave passes validation.
    let slots: Vec<_> = (first..last).filter(|&i| needed(i)).collect();
    let mut slots = slots.into_iter();
    while let Some(slot) = slots.next() {
        let extra = budget::TRANSFERS.try_extra();
        #[cfg(test)]
        let extra = extra.filter(|_| std::env::var_os("FR_INBOX_BENCH_SERIAL").is_none());
        let keep = thread::scope(|scope| -> Result<bool> {
            let worker = if extra.is_some()
                && let Some(i) = slots.next()
            {
                let read = &read;
                Some(thread::Builder::new().spawn_scoped(scope, move || read(i))?)
            } else {
                None
            };
            let mut add = |mut data: Vec<u8>| -> Result<bool> {
                if multipart::is_part(&data) {
                    return Ok(false);
                }
                let prior = split(&mut data)?;
                ensure!(prior[..32] == trailer[..32], "mixed inbox baselines");
                used += data.len();
                if used > MAX_DELIVERY {
                    return Ok(false);
                }
                parts.push(data);
                Ok(true)
            };
            if !add(read(slot)?)? {
                return Ok(false);
            }
            if let Some(worker) = worker
                && !add(worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("inbox download worker failed"))??)?
            {
                return Ok(false);
            }
            Ok(true)
        })?;
        if !keep {
            return Ok(None);
        }
    }
    parts.push(head);
    Ok(Some(Group {
        baseline: trailer[..32].try_into()?,
        target: trailer[32..64].try_into()?,
        parts,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_reads_are_bounded_and_ordered() -> Result<()> {
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let _transfer = budget::TRANSFERS.acquire();
        let group = fetch(0, 12, |slot| {
            let count = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(count, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(if slot % 4 == 0 { 20 } else { 5 }));
            active.fetch_sub(1, Ordering::SeqCst);
            let mut data = vec![slot as u8; 32];
            data.extend([0; 64]);
            let mut mask = [0; MASK];
            mask[..2].copy_from_slice(&[255, 31]);
            data.extend(mask);
            Ok(data)
        })?
        .unwrap();
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(
            group.parts.iter().map(|part| part[0]).collect::<Vec<_>>(),
            (0..=12).collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn selects_surviving_versions_across_the_entire_grant() -> Result<()> {
        let mut writer = Builder::default();
        let mut state = DeliveryState::new();
        let mut objects = Vec::new();
        for i in 0..COUNT {
            let mut bytes = vec![i as u8; 32];
            let path = match i {
                0 => "first",
                128 => "middle",
                _ => "last",
            };
            let patch = DeliveryState::from([(path.into(), None)]);
            writer.append(i, &state, &patch, &mut bytes)?;
            writer.commit(i, &patch, &bytes)?;
            objects.push(bytes);
            state.extend(patch);
        }
        let reads = Mutex::new(vec![]);
        let group = fetch(0, COUNT - 1, |i| {
            reads.lock().unwrap().push(i);
            Ok(objects[i].clone())
        })?
        .unwrap();
        let mut reads = reads.into_inner().unwrap();
        assert_eq!(reads[0], 255);
        reads.sort();
        assert_eq!(reads, [0, 128, 255]);
        assert_eq!(group.parts, [vec![0; 32], vec![128; 32], vec![255; 32]]);
        assert_eq!(group.parts.len(), 3);
        assert_eq!(group.baseline, [0; 32]);
        assert_eq!(group.target, PairedWorkspace::delivery_digest(&state)?);
        let resumed = fetch(129, COUNT - 1, |i| Ok(objects[i].clone()))?.unwrap();
        assert_eq!(resumed.parts, vec![vec![255; 32]]);
        assert!(
            fetch(0, COUNT - 1, |i| {
                ensure!(i != 128, "missing required object");
                Ok(objects[i].clone())
            })
            .is_err()
        );
        Ok(())
    }
}
