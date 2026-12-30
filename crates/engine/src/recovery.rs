//! Reading the log back when a folder is opened.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

use crate::{
    Error, Recovery, Result,
    index::{Change, Index, Location},
    record::{self, HEADER, HeaderError, SEGMENT_HEADER},
    segment,
};

/// What opening the folder found.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub segments: usize,
    /// Batches read back.
    pub batches: u64,
    /// Bytes of unfinished saves cut from the end of the log.
    pub trimmed_bytes: u64,
    /// Where those bytes were copied before they were cut.
    pub trimmed_to: Option<PathBuf>,
}

pub struct Recovered {
    pub index: Index,
    pub files: Vec<File>,
    pub end: u64,
    /// More than `end` when zeros were written ahead.
    pub file_len: u64,
    pub lsn: u64,
    pub report: Report,
}

pub fn recover(dir: &Path, mode: Recovery) -> Result<Recovered> {
    let ids = segment::list(dir)?;
    let mut out = Recovered {
        index: Index::new(),
        files: Vec::with_capacity(ids.len()),
        end: SEGMENT_HEADER as u64,
        file_len: SEGMENT_HEADER as u64,
        lsn: 0,
        report: Report {
            segments: ids.len(),
            ..Report::default()
        },
    };
    for (n, &id) in ids.iter().enumerate() {
        let path = segment::path(dir, id);
        let corrupt = |offset: usize, reason| Error::Corrupt {
            file: path.clone(),
            offset: offset as u64,
            reason,
        };
        if id as usize != n + 1 {
            return Err(corrupt(0, "an earlier segment file is missing"));
        }
        let buf = fs::read(&path)?;
        let (found, first) = record::decode_segment_header(&buf).map_err(|e| match e {
            HeaderError::Damaged => corrupt(0, "the file header is damaged"),
            HeaderError::Version(found) => Error::Version {
                file: path.clone(),
                found,
            },
        })?;
        if found != id || first != out.lsn + 1 {
            return Err(corrupt(0, "the file doesn't follow the one before it"));
        }
        let file = segment::open(&path)?;
        let good = replay(&buf, id, &mut out);
        let mut file_len = buf.len();
        // Files are made full of zeros and then written over. If zeros replaced a
        // confirmed save, the next segment's first number won't follow.
        let zeros = buf[good..].iter().rev().take_while(|&&b| b == 0).count();
        let tail = &buf[good..buf.len() - zeros];
        if !tail.is_empty() {
            if n + 1 < ids.len() {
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
            let copy = dir.join(format!("{id:010}-{good}.trimmed"));
            fs::write(&copy, tail)?;
            File::options().write(true).open(&copy)?.sync_all()?;
            segment::sync_dir(dir)?;
            file.set_len(good as u64)?;
            file_len = good;
            out.report.trimmed_bytes = tail.len() as u64;
            out.report.trimmed_to = Some(copy);
        }
        if n + 1 == ids.len() {
            // After a crash of the process alone, the last saves may still be only
            // in the system's memory. New records will claim they are on disk.
            file.sync_all()?;
            out.end = good as u64;
            out.file_len = file_len as u64;
        }
        out.files.push(file);
    }
    out.report.batches = out.lsn;
    Ok(out)
}

/// Applies every whole batch and returns the offset where the good data ends.
fn replay(buf: &[u8], segment: u32, out: &mut Recovered) -> usize {
    let mut good = SEGMENT_HEADER;
    let mut at = good;
    let mut batch: Vec<Change> = vec![];
    while let Some(r) = record::decode(&buf[at..]) {
        if r.lsn != out.lsn + 1 {
            break;
        }
        batch.push((
            r.key,
            (!r.delete).then_some(Location {
                segment,
                offset: at as u32,
                value_len: r.value.len() as u32,
            }),
        ));
        at += r.len();
        if r.last {
            out.lsn = r.lsn;
            batch.drain(..).for_each(|c| out.index.load(&c));
            good = at;
        }
    }
    good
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
