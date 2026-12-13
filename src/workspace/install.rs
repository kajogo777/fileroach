//! Durable install descriptors. The payload stays in the same directory so
//! publishing the descriptor also persists the staged name in one barrier.
use super::{
    Application, Receipt, RecoveryReceipt, Workspace, atomic_write, open_regular, valid_id,
    valid_path,
};
use crate::{
    protocol::MAX_SEED_FILES,
    record::{field, get_entry, put_entry, take},
};
use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

const MAGIC: &[u8; 4] = b"FRI1";
pub(super) const LIMIT: u64 = 4 * 1024 * 1024;

pub(super) struct InstallMember {
    pub index: usize,
    pub application: Application,
    pub receipt: Option<RecoveryReceipt>,
}

pub(super) fn payload_name(key: &str, index: usize) -> String {
    if key.starts_with("recovery-") {
        format!("{key}.payload")
    } else {
        format!("{key}-{index}.payload")
    }
}

fn validate_header(key: &str, count: usize) -> Result<()> {
    ensure!(
        (count == 1 && key.strip_prefix("recovery-").is_some_and(valid_id))
            || ((1..=MAX_SEED_FILES).contains(&count)
                && key.strip_prefix("batch-direct-").is_some_and(valid_id)),
        "invalid installation descriptor name or member count"
    );
    Ok(())
}

fn check_member(key: &str, index: usize, previous: Option<usize>, path: &str) -> Result<()> {
    ensure!(
        valid_path(path)
            && index < MAX_SEED_FILES
            && (index == 0 || key.starts_with("batch-direct-"))
            && previous.is_none_or(|prev| prev < index),
        "invalid installation member"
    );
    Ok(())
}

// Bind the checksum to both the replica and the descriptor name. A renamed,
// copied or truncated record must never authorize cleanup of unrelated files.
fn checksum(replica: &str, key: &str, bytes: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update(replica)
        .chain_update(key)
        .chain_update(bytes)
        .finalize()
        .into()
}

#[cfg(test)]
fn encode(replica: &str, key: &str, members: &[InstallMember]) -> Result<Vec<u8>> {
    encode_record(replica, key, members, None)
}

fn encode_record(
    replica: &str,
    key: &str,
    members: &[InstallMember],
    history: Option<&Stamp>,
) -> Result<Vec<u8>> {
    validate_header(key, members.len())?;
    let scope = members[0].receipt.as_ref().map(|r| r.scope);
    let mut bytes = Vec::with_capacity(40 + members.len() * 128);
    if let Some(Stamp {
        sequence,
        time,
        restore,
        ..
    }) = history
    {
        bytes.extend(b"FRI2");
        bytes.extend(sequence.to_be_bytes());
        bytes.extend(time.to_be_bytes());
        bytes.push(u8::from(*restore));
    } else {
        bytes.extend(MAGIC);
    }
    bytes.extend((members.len() as u16).to_be_bytes());
    bytes.push(u8::from(scope.is_some()));
    if let Some(scope) = scope {
        bytes.extend(scope);
    }
    let mut previous = None;
    for item in members {
        let app = &item.application;
        check_member(key, item.index, previous, &app.path)?;
        previous = Some(item.index);
        ensure!(
            item.receipt.as_ref().map(|r| r.scope) == scope,
            "mixed receipt scopes"
        );
        bytes.push(u8::try_from(item.index)?);
        bytes.extend(u16::try_from(app.path.len())?.to_be_bytes());
        bytes.extend(app.path.as_bytes());
        put_entry(&mut bytes, app.before.as_ref())?;
        put_entry(&mut bytes, app.after.as_ref())?;
        if let Some(receipt) = &item.receipt {
            bytes.extend(receipt.proof);
        }
    }
    // Small uncovered preimages can ride the existing descriptor barrier.
    if let Some(stamp) = history {
        for member in members {
            if let Some(value) = stamp.inline.get(&member.index) {
                bytes.push(u8::try_from(member.index)?);
                bytes.extend(u32::try_from(value.len())?.to_be_bytes());
                bytes.extend(value);
            }
        }
    }
    bytes.extend(checksum(replica, key, &bytes));
    ensure!(
        bytes.len() as u64 <= LIMIT,
        "installation descriptor too large"
    );
    Ok(bytes)
}

#[cfg(test)]
fn decode(replica: &str, key: &str, bytes: &[u8]) -> Result<Vec<InstallMember>> {
    Ok(decode_record(replica, key, bytes)?.members)
}

pub(super) struct Stamp {
    pub sequence: u64,
    pub time: u64,
    pub restore: bool,
    pub inline: std::collections::BTreeMap<usize, Vec<u8>>,
}

pub(super) struct Record {
    pub stamp: Option<Stamp>,
    pub members: Vec<InstallMember>,
}

pub(super) fn decode_record(replica: &str, key: &str, mut bytes: &[u8]) -> Result<Record> {
    ensure!(
        bytes.len() >= 32 && bytes.len() as u64 <= LIMIT,
        "invalid installation descriptor length"
    );
    let digest = bytes.split_off(bytes.len() - 32..).unwrap();
    ensure!(
        checksum(replica, key, bytes) == digest,
        "damaged or misplaced installation descriptor"
    );
    let mut stamp = match &take::<4>(&mut bytes)? {
        b"FRI1" => None,
        b"FRI2" => Some(Stamp {
            sequence: u64::from_be_bytes(take(&mut bytes)?),
            time: u64::from_be_bytes(take(&mut bytes)?),
            restore: take::<1>(&mut bytes)? == [1],
            inline: Default::default(),
        }),
        _ => anyhow::bail!("unknown installation format"),
    };
    let count = u16::from_be_bytes(take(&mut bytes)?) as usize;
    validate_header(key, count)?;
    let scope: Option<Receipt> = match take(&mut bytes)? {
        [0] => None,
        [1] => Some(take(&mut bytes)?),
        _ => anyhow::bail!("invalid receipt flag"),
    };
    let mut members = Vec::with_capacity(count);
    let mut previous = None;
    for _ in 0..count {
        let index = take::<1>(&mut bytes)?[0] as usize;
        let path = std::str::from_utf8(field(&mut bytes)?)?.to_owned();
        check_member(key, index, previous, &path)?;
        previous = Some(index);
        let before = get_entry(&path, &mut bytes)?;
        let after = get_entry(&path, &mut bytes)?;
        let receipt = if let Some(scope) = scope {
            Some(RecoveryReceipt {
                scope,
                proof: take(&mut bytes)?,
            })
        } else {
            None
        };
        members.push(InstallMember {
            index,
            application: Application {
                path,
                before,
                after,
            },
            receipt,
        });
    }
    if let Some(stamp) = &mut stamp {
        while !bytes.is_empty() {
            let index = take::<1>(&mut bytes)?[0] as usize;
            let n = u32::from_be_bytes(take(&mut bytes)?) as usize;
            ensure!(
                n <= 65536 && members.iter().any(|m| m.index == index),
                "invalid preimage"
            );
            let value = bytes
                .split_off(..n)
                .ok_or_else(|| anyhow::anyhow!("truncated preimage"))?;
            ensure!(
                stamp.inline.insert(index, value.to_vec()).is_none(),
                "duplicate preimage"
            );
        }
    }
    ensure!(bytes.is_empty(), "trailing install data");
    Ok(Record { members, stamp })
}

impl Workspace {
    pub(super) fn write_install(&self, key: &str, members: &[InstallMember]) -> Result<String> {
        let name = format!("{key}.pending");
        let stamp = self.protect_install(key, members)?;
        let bytes = encode_record(&self.id, key, members, stamp.as_ref())?;
        atomic_write(&self.state, &name, |file| Ok(file.write_all(&bytes)?))?;
        Ok(name)
    }

    pub(super) fn replay_install(&self, key: &str) -> Result<()> {
        let name = format!("{key}.pending");
        let file = open_regular(&self.state, &name)?;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        let Record { members, stamp } = decode_record(&self.id, key, &bytes)?;
        ensure!(
            stamp.is_none() || self.history.is_some(),
            "reopen with history enabled to finish recovery"
        );
        let mut applied = Vec::new();
        let scope = members[0].receipt.as_ref().map(|r| r.scope);
        let mut proofs = Vec::new();
        let mut payloads = Vec::new();
        for member in members {
            let payload = payload_name(key, member.index);
            let (remove, proof) =
                self.recover_install(&payload, &member.application, member.receipt.as_ref())?;
            if let Some(proof) = proof {
                proofs.push(proof);
            }
            if stamp.is_some()
                && member.application.before.is_some()
                && remove
                && super::optional_entry(&self.state, &payload, &member.application.path)?
                    == member.application.before
            {
                applied.push(member);
            }
            if remove {
                payloads.push(payload);
            }
        }
        if let Some(scope) = scope {
            self.retain_recovered_receipts(&scope, proofs)?;
        }
        if !applied.is_empty() {
            let bytes = encode_record(&self.id, key, &applied, stamp.as_ref())?;
            let ready = format!("{key}.ready");
            atomic_write(&self.state, &ready, |file| Ok(file.write_all(&bytes)?))?;
            self.queue_ready(&ready)?;
        }
        for payload in payloads {
            super::remove_entry(&self.state, payload)?;
        }
        self.state.remove_file(name)?;
        super::sync_dir(&self.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{ContentId, Entry, Snapshot};

    fn member(index: usize) -> InstallMember {
        InstallMember {
            index,
            application: Application {
                path: format!("file-{index:03}"),
                before: Some(Entry::File(Snapshot {
                    hash: ContentId([1; 32]),
                    size: 4096,
                    executable: false,
                })),
                after: Some(Entry::File(Snapshot {
                    hash: ContentId([2; 32]),
                    size: 4096,
                    executable: true,
                })),
            },
            receipt: Some(RecoveryReceipt {
                scope: [7; 32],
                proof: [index as u8; 32],
            }),
        }
    }

    #[test]
    fn compact_batch_has_one_scope_and_keeps_original_indices() -> Result<()> {
        let key = format!("batch-direct-{}", "a".repeat(32));
        let members: Vec<_> = (0..MAX_SEED_FILES).map(member).collect();
        let bytes = encode("root", &key, &members)?;
        assert_eq!(
            bytes.len(),
            7 + 32 + MAX_SEED_FILES * (1 + 2 + 8 + 2 * 44 + 32) + 32
        );
        let recovered = decode("root", &key, &bytes)?;
        for (item, original) in recovered.iter().zip(&members) {
            assert_eq!(item.index, original.index);
            assert_eq!(item.application.path, original.application.path);
            assert_eq!(item.application.before, original.application.before);
            assert_eq!(item.application.after, original.application.after);
            assert_eq!(item.receipt.as_ref().unwrap().proof, [item.index as u8; 32]);
        }
        let sparse = encode("root", &key, &[member(2), member(255)])?;
        assert_eq!(decode("root", &key, &sparse)?[1].index, 255);
        assert!(encode("root", &key, &[member(2), member(2)]).is_err());
        let mut other = member(1);
        other.receipt.as_mut().unwrap().scope = [6; 32];
        assert!(encode("root", &key, &[member(0), other]).is_err());
        Ok(())
    }

    #[test]
    fn damaged_or_unknown_descriptor_never_releases_payload() -> Result<()> {
        let root = tempfile::tempdir()?;
        let workspace = Workspace::open(root.path(), &[])?;
        let key = format!("recovery-{}", "b".repeat(32));
        let mut bytes = encode(&workspace.id, &key, &[member(0)])?;
        assert!(decode("wrong", &key, &bytes).is_err());
        assert!(decode(&workspace.id, &key.replace('b', "c"), &bytes).is_err());
        for n in 0..bytes.len() {
            assert!(decode(&workspace.id, &key, &bytes[..n]).is_err());
        }
        bytes[13] ^= 1;
        let dir = root.path().join(".fileroach");
        let payload = dir.join(payload_name(&key, 0));
        std::fs::write(&payload, b"preserve me")?;
        drop(workspace);
        for extension in ["pending", "json", "ready"] {
            let record = dir.join(format!("{key}.{extension}"));
            std::fs::write(&record, &bytes)?;
            assert!(Workspace::open(root.path(), &[]).is_err());
            assert_eq!(std::fs::read(&payload)?, b"preserve me");
            std::fs::remove_file(record)?;
        }
        Ok(())
    }
}
