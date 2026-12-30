//! The bytes on disk. Everything is little-endian.
//!
//! A record is a 24-byte header, then the key, then the value:
//!
//! | bytes | field      | meaning                                             |
//! |-------|------------|-----------------------------------------------------|
//! | 0..4  | crc32c     | of every byte after this field                      |
//! | 4..8  | value len  |                                                     |
//! | 8..16 | lsn        | number of the batch, one higher for each batch      |
//! | 16..20| unsynced   | batches before this one not yet known to be on disk |
//! | 20..22| key len    |                                                     |
//! | 22    | op         | 1 put, 2 delete                                     |
//! | 23    | flags      | bit 0: last record of its batch                     |
//!
//! `unsynced` is what lets recovery tell a save that was cut short from damage
//! to a save that was already confirmed: a good record at batch L proves that
//! every batch up to `L - 1 - unsynced` had reached the disk.

use crate::crc32::crc32;

pub const HEADER: usize = 24;
pub const MAX_KEY: usize = u16::MAX as usize;
pub const MAX_VALUE: usize = 1 << 30;

pub const PUT: u8 = 1;
pub const DELETE: u8 = 2;
const LAST: u8 = 1;

pub const SEGMENT_HEADER: usize = 32;
pub const FORMAT_VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"SCREELOG";

pub const PACK_HEADER: usize = 64;
const PACK_MAGIC: &[u8; 8] = b"SCREEPAK";

pub struct Record<'a> {
    pub lsn: u64,
    pub unsynced: u32,
    pub delete: bool,
    pub last: bool,
    pub key: &'a [u8],
    pub value: &'a [u8],
}

impl Record<'_> {
    pub fn len(&self) -> usize {
        HEADER + self.key.len() + self.value.len()
    }

    /// Every batch up to this one was on disk before this record was written.
    pub fn synced_to(&self) -> u64 {
        self.lsn - 1 - self.unsynced as u64
    }
}

/// Appends a record that is the last of its batch, with the number and the
/// checksum left for [`finish`]. `None` deletes the key.
pub fn draft(out: &mut Vec<u8>, key: &[u8], value: Option<&[u8]>) {
    debug_assert!(key.len() <= MAX_KEY);
    let mut h = [0; HEADER];
    h[4..8].copy_from_slice(&(value.map_or(0, <[u8]>::len) as u32).to_le_bytes());
    h[20..22].copy_from_slice(&(key.len() as u16).to_le_bytes());
    h[22] = if value.is_some() { PUT } else { DELETE };
    h[23] = LAST;
    out.extend_from_slice(&h);
    out.extend_from_slice(key);
    out.extend_from_slice(value.unwrap_or_default());
}

pub fn set_last(record: &mut [u8], last: bool) {
    record[23] = if last { LAST } else { 0 };
}

/// The length of the record at the start of `buf`, and whether it ends its batch.
/// Only for records this process made: nothing is checked.
pub fn shape(buf: &[u8]) -> (usize, bool) {
    let value = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    let key = u16::from_le_bytes([buf[20], buf[21]]) as usize;
    (HEADER + key + value, buf[23] & LAST != 0)
}

/// Numbers and checksums a drafted record.
pub fn finish(record: &mut [u8], lsn: u64, unsynced: u32) {
    record[8..16].copy_from_slice(&lsn.to_le_bytes());
    record[16..20].copy_from_slice(&unsynced.to_le_bytes());
    let crc = crc32(&record[4..]);
    record[..4].copy_from_slice(&crc.to_le_bytes());
}

/// A record this process just made, without checking it again.
pub fn trusted(record: &[u8]) -> (&[u8], Option<u32>) {
    let key = u16::from_le_bytes([record[20], record[21]]) as usize;
    let value = (record.len() - HEADER - key) as u32;
    (
        &record[HEADER..HEADER + key],
        (record[22] == PUT).then_some(value),
    )
}

/// The number of a record this process just made.
pub fn lsn(record: &[u8]) -> u64 {
    record[8..16].iter().rfold(0, |n, &b| n << 8 | b as u64)
}

/// The record at the start of `buf`, or `None` if there isn't a whole, undamaged one.
pub fn decode(buf: &[u8]) -> Option<Record<'_>> {
    let h: &[u8; HEADER] = buf.first_chunk()?;
    let value_len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
    let lsn = u64::from_le_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]]);
    let unsynced = u32::from_le_bytes([h[16], h[17], h[18], h[19]]);
    let key_len = u16::from_le_bytes([h[20], h[21]]) as usize;
    let (op, flags) = (h[22], h[23]);
    // Cheap checks first: recovery calls this at every offset of a damaged tail.
    if !matches!(op, PUT | DELETE)
        || flags & !LAST != 0
        || value_len > MAX_VALUE
        || (op == DELETE && value_len != 0)
        || lsn == 0
        || unsynced as u64 > lsn - 1
    {
        return None;
    }
    let end = HEADER + key_len + value_len;
    let body = buf.get(4..end)?;
    if crc32(body) != u32::from_le_bytes([h[0], h[1], h[2], h[3]]) {
        return None;
    }
    Some(Record {
        lsn,
        unsynced,
        delete: op == DELETE,
        last: flags & LAST != 0,
        key: &buf[HEADER..HEADER + key_len],
        value: &buf[HEADER + key_len..end],
    })
}

/// The first bytes of a segment file.
///
/// `SCREELOG` | version u32 | segment id u32 | first lsn u64 | reserved u32 | crc32c u32
pub fn encode_segment_header(id: u32, first_lsn: u64) -> [u8; SEGMENT_HEADER] {
    let mut h = [0u8; SEGMENT_HEADER];
    h[..8].copy_from_slice(MAGIC);
    h[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&id.to_le_bytes());
    h[16..24].copy_from_slice(&first_lsn.to_le_bytes());
    let crc = crc32(&h[..28]);
    h[28..].copy_from_slice(&crc.to_le_bytes());
    h
}

pub enum HeaderError {
    Damaged,
    Version(u32),
}

/// Returns the segment's id and the number of its first batch.
pub fn decode_segment_header(buf: &[u8]) -> Result<(u32, u64), HeaderError> {
    let h: &[u8; SEGMENT_HEADER] = buf.first_chunk().ok_or(HeaderError::Damaged)?;
    let u32_at = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
    if &h[..8] != MAGIC {
        return Err(HeaderError::Damaged);
    }
    // Before the checksum, because a later version may lay the rest out differently.
    if u32_at(8) != FORMAT_VERSION {
        return Err(HeaderError::Version(u32_at(8)));
    }
    if crc32(&h[..28]) != u32_at(28) {
        return Err(HeaderError::Damaged);
    }
    let first = u32_at(16) as u64 | (u32_at(20) as u64) << 32;
    Ok((u32_at(12), first))
}

/// What a pack says about itself. The records in it are as they were in the
/// segments, in the same order, but `last` and `unsynced` mean nothing anymore.
pub struct Pack {
    /// The segments it stands for, both included.
    pub ids: (u32, u32),
    /// The first and last save of those segments, whether or not they are in it.
    pub first_lsn: u64,
    pub last_lsn: u64,
    /// See `DataFile::clean_to`.
    pub clean_to: u64,
    /// The length of the records. A pack is whole when it gets its name, so there
    /// is never less.
    pub bytes: u64,
}

/// `SCREEPAK` | version u32 | first id u32 | last id u32 | reserved u32 | first lsn u64 |
/// last lsn u64 | clean to u64 | bytes u64 | reserved u32 | crc32c u32
pub fn encode_pack_header(p: &Pack) -> [u8; PACK_HEADER] {
    let mut h = [0u8; PACK_HEADER];
    h[..8].copy_from_slice(PACK_MAGIC);
    h[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    h[12..16].copy_from_slice(&p.ids.0.to_le_bytes());
    h[16..20].copy_from_slice(&p.ids.1.to_le_bytes());
    for (i, n) in [p.first_lsn, p.last_lsn, p.clean_to, p.bytes]
        .into_iter()
        .enumerate()
    {
        h[24 + 8 * i..32 + 8 * i].copy_from_slice(&n.to_le_bytes());
    }
    let crc = crc32(&h[..60]);
    h[60..].copy_from_slice(&crc.to_le_bytes());
    h
}

pub fn decode_pack_header(buf: &[u8]) -> Result<Pack, HeaderError> {
    let h: &[u8; PACK_HEADER] = buf.first_chunk().ok_or(HeaderError::Damaged)?;
    let u32_at = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
    let u64_at = |i: usize| u32_at(i) as u64 | (u32_at(i + 4) as u64) << 32;
    if &h[..8] != PACK_MAGIC {
        return Err(HeaderError::Damaged);
    }
    if u32_at(8) != FORMAT_VERSION {
        return Err(HeaderError::Version(u32_at(8)));
    }
    if crc32(&h[..60]) != u32_at(60) {
        return Err(HeaderError::Damaged);
    }
    Ok(Pack {
        ids: (u32_at(12), u32_at(16)),
        first_lsn: u64_at(24),
        last_lsn: u64_at(32),
        clean_to: u64_at(40),
        bytes: u64_at(48),
    })
}
