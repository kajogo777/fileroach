use crate::Snapshot;
use anyhow::{Result, ensure};
use fastcdc::v2020::StreamCDC;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{self, Read, Seek, SeekFrom, Write},
};

pub const THRESHOLD: u64 = 256 * 1024;
pub const REUSE_PROBE_THRESHOLD: u64 = 8 * 1024 * 1024;
pub const BASIS_SAMPLES: usize = 7;
const MAX_REUSE_SEARCH_BYTES: u64 = 512 * 1024 * 1024;
const ANCHOR_BYTES: usize = 32;
const MIN_CHUNK: u32 = 16 * 1024;
const AVG_CHUNK: u32 = 64 * 1024;
const MAX_CHUNK: u32 = 256 * 1024;
const MAX_SIGNATURES: usize = 65_536;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Whole,
    Append,
    Delta,
    Compressed,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Signature {
    pub offset: u64,
    pub length: u32,
    pub digest: String,
}

#[derive(Deserialize, Serialize)]
pub struct BasisSample {
    offset: u64,
    bytes: [u8; ANCHOR_BYTES],
}

pub fn sample_basis(
    source: &mut (impl Read + Seek),
    size: u64,
) -> Result<[BasisSample; BASIS_SAMPLES]> {
    let mut samples = std::array::from_fn(|index| BasisSample {
        offset: size / (BASIS_SAMPLES as u64 + 1) * (index as u64 + 1),
        bytes: [0; ANCHOR_BYTES],
    });
    for sample in &mut samples {
        source.seek(SeekFrom::Start(sample.offset))?;
        source.read_exact(&mut sample.bytes)?;
    }
    source.seek(SeekFrom::Start(0))?;
    Ok(samples)
}

pub fn basis_matches(
    basis: &mut (impl Read + Seek),
    size: u64,
    samples: &[BasisSample; BASIS_SAMPLES],
) -> Result<bool> {
    // Check the common case of in-place changes before looking for shifted data.
    for sample in samples {
        if sample.offset <= size.saturating_sub(ANCHOR_BYTES as u64) {
            let mut bytes = [0; ANCHOR_BYTES];
            basis.seek(SeekFrom::Start(sample.offset))?;
            basis.read_exact(&mut bytes)?;
            if bytes == sample.bytes {
                return Ok(true);
            }
        }
    }

    // For large bases, avoid adding a full scan to the usual signature work.
    if size > MAX_REUSE_SEARCH_BYTES {
        return Ok(true);
    }
    let needles = [1, 3, 5].map(|index| memchr::memmem::Finder::new(&samples[index].bytes));
    basis.seek(SeekFrom::Start(0))?;
    let mut data = vec![0; MAX_CHUNK as usize + ANCHOR_BYTES - 1];
    let mut remaining = size;
    let mut overlap = 0;
    while remaining != 0 {
        let length = remaining.min(u64::from(MAX_CHUNK)) as usize;
        let end = overlap + length;
        basis.read_exact(&mut data[overlap..end])?;
        if needles
            .iter()
            .any(|needle| needle.find(&data[..end]).is_some())
        {
            return Ok(true);
        }
        overlap = end.min(ANCHOR_BYTES - 1);
        data.copy_within(end - overlap..end, 0);
        remaining -= length as u64;
    }
    Ok(false)
}

pub fn signatures(reader: impl Read) -> Result<Vec<Signature>> {
    let mut signatures = Vec::new();
    for chunk in StreamCDC::new(reader, MIN_CHUNK, AVG_CHUNK, MAX_CHUNK) {
        let chunk = chunk.map_err(anyhow::Error::msg)?;
        if signatures.len() == MAX_SIGNATURES {
            // A limited index can still reuse early chunks without unbounded RAM.
            break;
        }
        signatures.push(Signature {
            offset: chunk.offset,
            length: chunk.length as u32,
            digest: hex::encode(Sha256::digest(&chunk.data)),
        });
    }
    Ok(signatures)
}

pub fn choose(
    source: &mut (impl Read + Seek),
    size: u64,
    before: Option<&Snapshot>,
) -> Result<Content> {
    if size < THRESHOLD {
        return Ok(Content::Whole);
    }
    let Some(before) = before.filter(|before| before.size >= THRESHOLD) else {
        return whole_content(source);
    };
    if size > before.size {
        let mut hasher = Sha256::new();
        let mut prefix = source.take(before.size);
        let bytes = io::copy(&mut prefix, &mut hasher)?;
        if bytes == before.size && <[u8; 32]>::from(hasher.finalize()) == before.hash.0 {
            return Ok(Content::Append);
        }
        source.seek(SeekFrom::Start(0))?;
    }
    Ok(Content::Delta)
}

pub fn whole_content(source: &mut (impl Read + Seek)) -> Result<Content> {
    let mut sample = vec![0; AVG_CHUNK as usize];
    source.read_exact(&mut sample)?;
    source.seek(SeekFrom::Start(0))?;
    Ok(if compress(&sample)?.is_some() {
        Content::Compressed
    } else {
        Content::Whole
    })
}

pub fn encode(
    source: &mut impl Read,
    output: &mut impl Write,
    size: u64,
    before_size: u64,
    signatures: &[Signature],
) -> Result<()> {
    ensure!(
        signatures.len() <= MAX_SIGNATURES,
        "too many differential signatures"
    );
    let mut chunks = HashMap::with_capacity(signatures.len());
    for signature in signatures {
        ensure!(
            signature.length >= 1
                && signature.length <= MAX_CHUNK
                && signature
                    .offset
                    .checked_add(u64::from(signature.length))
                    .is_some_and(|end| end <= before_size)
                && signature.digest.len() == 64
                && signature
                    .digest
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit()),
            "invalid differential signature"
        );
        chunks
            .entry((signature.digest.as_str(), signature.length))
            .or_insert(signature.offset);
    }
    let mut written = 0;
    for chunk in StreamCDC::new(source.take(size), MIN_CHUNK, AVG_CHUNK, MAX_CHUNK) {
        let chunk = chunk.map_err(anyhow::Error::msg)?;
        let length = chunk.length as u32;
        let hash = hex::encode(Sha256::digest(&chunk.data));
        if let Some(&offset) = chunks.get(&(hash.as_str(), length)) {
            output.write_all(&[1])?;
            output.write_all(&length.to_be_bytes())?;
            output.write_all(&offset.to_be_bytes())?;
        } else {
            write_literal(output, &chunk.data)?;
        }
        written += u64::from(length);
    }
    ensure!(
        written == size,
        "source shrank while generating differential transfer"
    );
    Ok(())
}

pub fn encode_compressed(source: &mut impl Read, output: &mut impl Write, size: u64) -> Result<()> {
    let mut remaining = size;
    let mut block = vec![0; MAX_CHUNK as usize];
    while remaining > 0 {
        let length = remaining.min(u64::from(MAX_CHUNK)) as usize;
        source.read_exact(&mut block[..length])?;
        write_literal(output, &block[..length])?;
        remaining -= length as u64;
    }
    Ok(())
}

fn compress(data: &[u8]) -> Result<Option<Vec<u8>>> {
    if data.len() < 4096 {
        return Ok(None);
    }
    let compressed = zstd::bulk::compress(data, 1)?;
    Ok((compressed.len() + 4 < data.len() * 7 / 8).then_some(compressed))
}

fn write_literal(output: &mut impl Write, data: &[u8]) -> Result<()> {
    let compressed = compress(data)?;
    output.write_all(&[if compressed.is_some() { 2 } else { 0 }])?;
    output.write_all(&(data.len() as u32).to_be_bytes())?;
    if let Some(compressed) = compressed {
        output.write_all(&(compressed.len() as u32).to_be_bytes())?;
        output.write_all(&compressed)?;
    } else {
        output.write_all(data)?;
    }
    Ok(())
}

pub struct Decode<'a, R, B> {
    input: &'a mut R,
    basis: B,
    basis_size: u64,
    remaining: u64,
    chunk: u64,
    reusable: bool,
    decoded: Vec<u8>,
}

impl<'a, R: Read, B: Read + Seek> Decode<'a, R, B> {
    pub fn new(input: &'a mut R, basis: B, basis_size: u64, size: u64) -> Self {
        Self {
            input,
            basis,
            basis_size,
            remaining: size,
            chunk: 0,
            reusable: false,
            decoded: Vec::new(),
        }
    }
}

impl<R: Read, B: Read + Seek> Read for Decode<'_, R, B> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.remaining == 0 {
            return Ok(0);
        }
        if self.chunk == 0 {
            let mut header = [0; 5];
            self.input.read_exact(&mut header)?;
            let length = u32::from_be_bytes(header[1..].try_into().expect("fixed header"));
            if length == 0
                || length > MAX_CHUNK
                || u64::from(length) > self.remaining
                || header[0] > 2
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid differential command",
                ));
            }
            self.reusable = header[0] == 1;
            self.chunk = u64::from(length);
            if self.reusable {
                let mut bytes = [0; 8];
                self.input.read_exact(&mut bytes)?;
                let offset = u64::from_be_bytes(bytes);
                if offset
                    .checked_add(self.chunk)
                    .is_none_or(|end| end > self.basis_size)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "differential copy exceeds basis",
                    ));
                }
                self.basis.seek(SeekFrom::Start(offset))?;
            } else if header[0] == 2 {
                let mut bytes = [0; 4];
                self.input.read_exact(&mut bytes)?;
                let encoded = u32::from_be_bytes(bytes);
                if encoded == 0 || encoded >= length {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid compressed length",
                    ));
                }
                let mut data = vec![0; encoded as usize];
                self.input.read_exact(&mut data)?;
                self.decoded = zstd::bulk::decompress(&data, length as usize)?;
                if self.decoded.len() != length as usize {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "incorrect decompressed length",
                    ));
                }
            }
        }
        let n = buffer.len().min(self.chunk as usize);
        if self.reusable {
            self.basis.read_exact(&mut buffer[..n])?;
        } else if !self.decoded.is_empty() {
            let start = self.decoded.len() - self.chunk as usize;
            buffer[..n].copy_from_slice(&self.decoded[start..start + n]);
            if n as u64 == self.chunk {
                self.decoded.clear();
            }
        } else {
            self.input.read_exact(&mut buffer[..n])?;
        }
        self.chunk -= n as u64;
        self.remaining -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn fixture(size: usize) -> Vec<u8> {
        let mut state = 19937u64;
        (0..size)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    #[test]
    fn compressed_chunk_cannot_expand_past_the_announced_output() {
        let raw = vec![0; MAX_CHUNK as usize];
        let compressed = zstd::bulk::compress(&raw, 1).unwrap();
        let length = 128u32;
        assert!(compressed.len() < length as usize);
        let mut encoded = vec![2];
        encoded.extend_from_slice(&length.to_be_bytes());
        encoded.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
        encoded.extend_from_slice(&compressed);
        let mut input = encoded.as_slice();
        let mut decoded = Decode::new(&mut input, Cursor::new(&[]), 0, length.into());
        assert!(decoded.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn sampled_basis_detects_shifted_and_localized_reuse() {
        let basis = fixture(MAX_CHUNK as usize * 4);
        let mut patched = basis.clone();
        patched[0..4096].fill(0xff);
        let mut shifted = vec![0xff; 19];
        shifted.extend_from_slice(&basis);
        shifted.truncate(basis.len());
        let unrelated = vec![0x42; basis.len()];
        for (new, expected) in [(&patched, true), (&shifted, true), (&unrelated, false)] {
            let mut source = Cursor::new(new);
            let samples = sample_basis(&mut source, new.len() as u64).unwrap();
            assert_eq!(source.position(), 0);
            assert_eq!(
                basis_matches(&mut Cursor::new(&basis), basis.len() as u64, &samples).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn sampled_basis_keeps_matches_across_blocks() {
        let mut basis = vec![0; MAX_CHUNK as usize * 2];
        let start = MAX_CHUNK as usize - 9;
        basis[start..start + ANCHOR_BYTES].fill(0x63);
        let samples = std::array::from_fn(|_| BasisSample {
            offset: 0,
            bytes: [0x63; ANCHOR_BYTES],
        });
        assert!(basis_matches(&mut Cursor::new(&basis), basis.len() as u64, &samples).unwrap());
    }

    #[test]
    fn shifted_and_modified_files_reuse_the_basis() {
        let basis = fixture(8 * 1024 * 1024);
        let mut changed = basis.clone();
        changed.splice(65536..65536, fixture(4096));
        changed[4 * 1024 * 1024..4 * 1024 * 1024 + 4096].fill(0xfa);
        let signatures = signatures(basis.as_slice()).unwrap();
        let mut encoded = Vec::new();
        encode(
            &mut changed.as_slice(),
            &mut encoded,
            changed.len() as u64,
            basis.len() as u64,
            &signatures,
        )
        .unwrap();
        assert!(encoded.len() < changed.len() / 20);
        let mut input = encoded.as_slice();
        let basis_size = basis.len() as u64;
        let mut decoder = Decode::new(
            &mut input,
            Cursor::new(basis),
            basis_size,
            changed.len() as u64,
        );
        let mut reconstructed = Vec::new();
        decoder.read_to_end(&mut reconstructed).unwrap();
        assert_eq!(reconstructed, changed);
        assert!(input.is_empty());
    }

    #[test]
    fn append_requires_a_verified_prefix() {
        let basis = fixture(THRESHOLD as usize);
        let fingerprint = Snapshot {
            size: basis.len() as u64,
            hash: crate::ContentId(Sha256::digest(&basis).into()),
            executable: false,
        };
        let mut appended = basis.clone();
        appended.extend(b"tail");
        let size = appended.len() as u64;
        let mut source = Cursor::new(&appended);
        assert_eq!(
            choose(&mut source, size, Some(&fingerprint)).unwrap(),
            Content::Append
        );
        let mut remaining = Vec::new();
        source.read_to_end(&mut remaining).unwrap();
        assert_eq!(remaining, b"tail");
        appended[0] ^= 1;
        let mut source = Cursor::new(&appended);
        assert_eq!(
            choose(&mut source, size, Some(&fingerprint)).unwrap(),
            Content::Delta
        );
        assert_eq!(source.position(), 0);
    }
}
