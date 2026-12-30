//! Reading the log back when a folder is opened.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::atomic::Ordering::Relaxed,
};

use crate::{
    Error, Recovery, Result, disk,
    files::{DataFile, Sizes, size},
    index::{Index, Location},
    record::{self, HEADER, HeaderError, PACK_HEADER, Record, SEGMENT_HEADER},
    segment::{self, Listed},
};

/// What opening the folder found.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub files: usize,
    /// Batches saved so far, counting those that a clean-up has left out.
    pub batches: u64,
    /// Bytes of unfinished saves cut from the end of the log.
    pub trimmed_bytes: u64,
    /// Where those bytes were copied before they were cut.
    pub trimmed_to: Option<PathBuf>,
}

pub struct Recovered {
    pub index: Index,
    pub files: Vec<DataFile>,
    pub end: u64,
    /// More than `end` when zeros were written ahead.
    pub file_len: u64,
    pub lsn: u64,
    pub report: Report,
}

pub fn recover(dir: &Path, mode: Recovery) -> Result<Recovered> {
    segment::remove_unfinished(dir)?;
    // The last process may have ended between a rename and the flush after it. From
    // here on the names count: files are removed and saved to because of them.
    disk::sync_dir(dir)?;
    let mut out = Recovered {
        index: Index::new(),
        files: vec![],
        end: SEGMENT_HEADER as u64,
        file_len: SEGMENT_HEADER as u64,
        lsn: 0,
        report: Report::default(),
    };
    let mut listed = segment::list(dir)?.into_iter().peekable();
    let mut covered = 0; // The last segment whose saves were read.
    while let Some(Listed { path, ids, pack }) = listed.next() {
        if ids.1 <= covered {
            // A pack stands for it, and was read whole. The process ended before
            // it could remove this one.
            disk::remove(&path)?;
            continue;
        }
        let corrupt = |offset: usize, reason| Error::Corrupt {
            file: path.clone(),
            offset: offset as u64,
            reason,
        };
        if ids.0 != covered + 1 {
            return Err(corrupt(0, "an earlier file is missing"));
        }
        covered = ids.1;
        let is_last = listed.peek().is_none();
        let buf = fs::read(&path)?;
        let header = |e| match e {
            HeaderError::Damaged => corrupt(0, "the file header is damaged"),
            HeaderError::Version(found) => Error::Version {
                file: path.clone(),
                found,
            },
        };
        if pack {
            let p = record::decode_pack_header(&buf).map_err(header)?;
            if p.ids != ids || p.first_lsn != out.lsn + 1 || p.last_lsn < out.lsn {
                return Err(corrupt(0, "the file doesn't follow the one before it"));
            }
            if is_last {
                return Err(corrupt(0, "the file after this one is missing"));
            }
            let file = segment::open(&path)?;
            add_file(&mut out, file, path.clone(), ids, PACK_HEADER, p.clean_to);
            let end = replay_pack(&buf, &mut out);
            if end != buf.len() || end as u64 != PACK_HEADER as u64 + p.bytes {
                return Err(corrupt(end, "damage inside a pack"));
            }
            out.lsn = p.last_lsn;
            continue;
        }

        let (found, first) = record::decode_segment_header(&buf).map_err(header)?;
        if found != ids.0 || first != out.lsn + 1 {
            return Err(corrupt(0, "the file doesn't follow the one before it"));
        }
        let file = segment::open(&path)?;
        add_file(&mut out, file, path.clone(), ids, SEGMENT_HEADER, 0);
        let good = replay(&buf, &mut out);
        let file = &out.files[out.files.len() - 1].file;
        let mut file_len = buf.len();
        // Files are made full of zeros and then written over. If zeros replaced a
        // confirmed save, the next segment's first number won't follow.
        let zeros = buf[good..].iter().rev().take_while(|&&b| b == 0).count();
        let tail = &buf[good..buf.len() - zeros];
        if !tail.is_empty() {
            if !is_last {
                return Err(corrupt(good, "damage inside a finished segment"));
            }
            if was_saved(tail, out.lsn) {
                return Err(corrupt(good, "a confirmed save is damaged"));
            }
            if mode == Recovery::Strict {
                return Err(Error::UnfinishedTail {
                    file: path,
                    offset: good as u64,
                    bytes: tail.len() as u64,
                });
            }
            let copy = dir.join(format!("{:010}-{good}.trimmed", ids.0));
            let kept = disk::create(&copy)?;
            disk::write_at(&kept, tail, 0)?;
            disk::sync(&kept)?;
            disk::sync_dir(dir)?;
            disk::set_len(file, good as u64)?;
            file_len = good;
            out.report.trimmed_bytes = tail.len() as u64;
            out.report.trimmed_to = Some(copy);
        }
        if is_last {
            // After a crash of the process alone, the last saves may still be only
            // in the system's memory. New records will claim they are on disk.
            // They are written again, because if a flush of them failed, the system
            // may have forgotten that they aren't there and just say yes to this one.
            let from = unsure(&buf[..good]);
            disk::write_at(file, &buf[from..good], from as u64)?;
            disk::sync(file)?;
            out.end = good as u64;
            out.file_len = file_len as u64;
        }
    }
    out.report.files = out.files.len();
    out.report.batches = out.lsn;
    Ok(out)
}

fn add_file(
    out: &mut Recovered,
    file: File,
    path: PathBuf,
    ids: (u32, u32),
    start: usize,
    clean_to: u64,
) {
    out.files.push(DataFile {
        file,
        path,
        ids,
        first_lsn: out.lsn + 1,
        start: start as u64,
        clean_to,
        sizes: Sizes::default(),
    });
}

/// Applies a record of the newest file.
fn load(out: &mut Recovered, r: &Record, at: usize) {
    let number = out.files.len() - 1;
    out.files[number].sizes.add(r.len() as u64, r.delete, r.lsn);
    let place = Location {
        file: number as u32,
        offset: at as u32,
        value_len: r.value.len() as u32,
    };
    if let Some(old) = out.index.load(&(r.key, (!r.delete).then_some(place))) {
        let sizes = &out.files[old.file as usize].sizes;
        sizes.live.fetch_sub(size(r.key, old), Relaxed);
    }
}

/// Applies every whole batch and returns the offset where the good data ends.
fn replay(buf: &[u8], out: &mut Recovered) -> usize {
    let mut good = SEGMENT_HEADER;
    let mut at = good;
    let mut batch: Vec<(Record, usize)> = vec![];
    while let Some(r) = record::decode(&buf[at..]) {
        if r.lsn != out.lsn + 1 {
            break;
        }
        let (start, last, lsn) = (at, r.last, r.lsn);
        at += r.len();
        batch.push((r, start));
        if last {
            out.lsn = lsn;
            for (r, at) in batch.drain(..) {
                load(out, &r, at);
            }
            good = at;
        }
    }
    good
}

/// Where the records start that no later one says are on disk.
fn unsure(buf: &[u8]) -> usize {
    let mut starts = vec![];
    let (mut at, mut synced_to) = (SEGMENT_HEADER, 0);
    while let Some(r) = record::decode(&buf[at..]) {
        starts.push((r.lsn, at));
        synced_to = r.synced_to();
        at += r.len();
    }
    let sure = starts.partition_point(|&(lsn, _)| lsn <= synced_to);
    starts.get(sure).map_or(at, |&(_, at)| at)
}

/// Applies every record, and returns where the good data ends.
fn replay_pack(buf: &[u8], out: &mut Recovered) -> usize {
    let mut at = PACK_HEADER;
    while let Some(r) = record::decode(&buf[at..]) {
        load(out, &r, at);
        at += r.len();
    }
    at
}

/// Whether the damaged `tail`, which starts at batch `lsn + 1`, had reached the disk.
///
/// Records that follow the damage say how much was on disk when they were written.
/// If any of them vouches for the batch that is damaged, a confirmed save was lost.
fn was_saved(tail: &[u8], lsn: u64) -> bool {
    let mut at = 0;
    while at + HEADER <= tail.len() {
        match record::decode(&tail[at..]) {
            Some(r) => {
                if r.synced_to() > lsn {
                    return true;
                }
                at += r.len();
            }
            None => at += 1,
        }
    }
    false
}
