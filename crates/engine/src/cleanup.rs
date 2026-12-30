//! Getting back the space of records that were replaced or deleted.
//!
//! Some neighbouring files are rewritten into one pack that leaves those records
//! out. The pack is on disk, whole, before a rename gives it its name, and from that
//! moment it stands for all of them. So a crash at any point leaves either the old
//! files, or the pack with some old files that opening the folder removes.
//!
//! Saves and reads go on meanwhile. A file that is still being saved to is left alone.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{Receiver, Sender, channel},
    },
    thread,
    time::Instant,
};

use crate::{
    Error, Result, Shared, disk,
    files::{DataFile, Sizes, size},
    index::Location,
    record::{self, PACK_HEADER, Pack},
    segment,
    writer::Message,
};

/// Asks for a clean-up. The sender hears when there is nothing left to do.
pub type Request = Option<Sender<Result<()>>>;

/// It rests as long as it works after this many bytes, so that saves get their
/// share of the disk.
const STRETCH: usize = 1 << 20;

pub struct Cleaner {
    pub dir: PathBuf,
    pub shared: Arc<Shared>,
    pub writer: Sender<Message>,
    pub stop: Arc<AtomicBool>,
    pub segment_bytes: u64,
    /// Set when it isn't certain which files a crash would leave. Another clean-up
    /// could then make a pack that overlaps with one that is there already.
    pub stuck: Option<Error>,
}

impl Cleaner {
    pub fn run(mut self, requests: Receiver<Request>) {
        for request in requests {
            if self.stop.load(Relaxed) {
                break;
            }
            let mut result = self.stuck.clone().map_or(Ok(()), Err);
            while result.is_ok()
                && !self.stop.load(Relaxed)
                && let Some(files) = self.shared.finished()
                && let Some((from, to)) = pick(&files[..files.len() - 1], self.segment_bytes)
            {
                result = self.pack(&files, from, to);
            }
            if let Some(tell) = request {
                tell.send(result).ok();
            }
            // Otherwise it is tried again after the next segment. Nothing is lost:
            // the old files are only removed once the pack is in place.
        }
    }

    /// Puts what is needed of `files[from..to]` into one file.
    fn pack(&mut self, files: &[Arc<DataFile>], from: usize, to: usize) -> Result<()> {
        let old = &files[from..to];
        let mut pack = Pack {
            ids: (old[0].ids.0, old[old.len() - 1].ids.1),
            first_lsn: old[0].first_lsn,
            last_lsn: files[to].first_lsn - 1,
            // Read before the first record is looked at.
            clean_to: self.shared.lsn.load(Relaxed),
            bytes: 0,
        };
        let path = segment::pack_path(&self.dir, pack.ids);
        let unfinished = segment::unfinished(&path);
        let made = self.fill(
            &unfinished,
            old,
            &mut pack,
            deletes_needed_after(&files[..from]),
        );
        let (sizes, moved) = made.inspect_err(|_| {
            disk::remove(&unfinished).ok(); // Give the space back.
        })?;
        // What replaced the records we left out may still be only in the system's
        // memory, in the `Relaxed` mode. It has to be on disk before they go.
        let (tx, rx) = channel();
        let done = Box::new(move |r| {
            tx.send(r).ok();
        });
        self.writer.send(Message::Sync(done)).ok();
        rx.recv().unwrap_or(Err(Error::Closed))?;

        disk::rename(&unfinished, &path)?;
        self.take_over(old, path, pack, sizes, moved)
            .inspect_err(|e| self.stuck = Some(e.clone()))
    }

    /// The pack has its name now. If anything fails from here on, both it and the old
    /// files stay until the folder is opened again.
    fn take_over(
        &self,
        old: &[Arc<DataFile>],
        path: PathBuf,
        pack: Pack,
        sizes: Sizes,
        moved: Vec<Moved>,
    ) -> Result<()> {
        disk::sync_dir(&self.dir)?;
        let new = DataFile {
            file: segment::open(&path)?,
            path: path.clone(),
            ids: pack.ids,
            first_lsn: pack.first_lsn,
            start: PACK_HEADER as u64,
            clean_to: pack.clean_to,
            sizes,
        };
        self.shared.replace(old, new, moved);
        // A pack that was packed again by itself keeps its name, and is gone already.
        for f in old.iter().filter(|f| f.path != path) {
            // If this fails, opening the folder does it.
            disk::remove(&f.path).ok();
        }
        Ok(())
    }

    fn fill(
        &self,
        path: &Path,
        old: &[Arc<DataFile>],
        pack: &mut Pack,
        deletes_after: u64,
    ) -> Result<(Sizes, Vec<Moved>)> {
        let out = disk::create(path)?;
        let sizes = Sizes::default();
        let mut moved = vec![];
        let mut buf = Vec::with_capacity(STRETCH + (64 << 10));
        let mut at = PACK_HEADER as u64;
        for f in old {
            let mut data = vec![0; f.sizes.total.load(Relaxed) as usize];
            segment::read_at(&f.file, &mut data, f.start)?;
            let number = self.shared.number_of(f).ok_or(Error::Closed)?;
            let mut started = Instant::now();
            let (mut offset, mut rested) = (0, 0);
            while offset < data.len() {
                let Some(r) = record::decode(&data[offset..]) else {
                    return Err(Error::Corrupt {
                        file: f.path.clone(),
                        offset: f.start + offset as u64,
                        reason: "the record changed after it was saved",
                    });
                };
                let here = Location {
                    file: number,
                    offset: (f.start + offset as u64) as u32,
                    value_len: r.value.len() as u32,
                };
                let now = self.shared.index.get(r.key);
                let keep = if r.delete {
                    now.is_none() && r.lsn > deletes_after
                } else {
                    now == Some(here)
                };
                if keep {
                    buf.extend_from_slice(&data[offset..offset + r.len()]);
                    sizes.add(r.len() as u64, r.delete, r.lsn);
                    if !r.delete {
                        moved.push(Moved {
                            key: r.key.into(),
                            from: here,
                            offset: at as u32,
                        });
                    }
                    at += r.len() as u64;
                }
                offset += r.len();
                if buf.len() >= STRETCH {
                    disk::write_at(&out, &buf, at - buf.len() as u64)?;
                    disk::sync_data(&out)?;
                    buf.clear();
                }
                if offset - rested >= STRETCH {
                    if self.stop.load(Relaxed) {
                        return Err(Error::Closed);
                    }
                    thread::sleep(started.elapsed());
                    started = Instant::now();
                    rested = offset;
                }
            }
        }
        disk::write_at(&out, &buf, at - buf.len() as u64)?;
        pack.bytes = at - PACK_HEADER as u64;
        disk::write_at(&out, &record::encode_pack_header(pack), 0)?;
        disk::sync(&out)?;
        Ok((sizes, moved))
    }
}

/// A record that is in the pack too.
pub struct Moved {
    key: Box<[u8]>,
    from: Location,
    offset: u32,
}

impl Shared {
    /// All files in the order of the log, or `None` if there is only the one that
    /// is being saved to.
    fn finished(&self) -> Option<Vec<Arc<DataFile>>> {
        let mut files: Vec<_> = self.files().0.iter().flatten().cloned().collect();
        files.sort_unstable_by_key(|f| f.ids.0);
        (files.len() > 1).then_some(files)
    }

    fn number_of(&self, file: &Arc<DataFile>) -> Option<u32> {
        let is_it = |f: &Option<Arc<DataFile>>| f.as_ref().is_some_and(|f| Arc::ptr_eq(f, file));
        self.files().0.iter().position(is_it).map(|n| n as u32)
    }

    /// Lets reads find the records in the pack, and then lets go of the old files.
    /// Whoever located something at one moment has the files of that moment.
    fn replace(&self, old: &[Arc<DataFile>], new: DataFile, moved: Vec<Moved>) {
        let new = Arc::new(new);
        let file = {
            let _moment = self.moment.write();
            self.add_file(new.clone())
        };
        for m in moved {
            let to = Location {
                file,
                offset: m.offset,
                ..m.from
            };
            if !self.index.swap(&m.key, m.from, to) {
                // It was replaced while we worked.
                new.sizes.live.fetch_sub(size(&m.key, to), Relaxed);
            }
        }
        let _moment = self.moment.write();
        self.change_files(|table| {
            for f in table.iter_mut() {
                if f.as_ref()
                    .is_some_and(|f| old.iter().any(|o| Arc::ptr_eq(f, o)))
                {
                    *f = None;
                }
            }
        });
    }
}

/// A delete has to stay while an older file may still have a value for its key, or
/// that value would come back. Returns the save after which that can be so.
fn deletes_needed_after(older: &[Arc<DataFile>]) -> u64 {
    let unclean = older.iter().filter(|f| f.sizes.replaced() > 0);
    unclean.map(|f| f.clean_to).min().unwrap_or(u64::MAX)
}

/// Which files to pack next. At least half of what is read has to go away, so
/// writing everything again costs at most as much as the saves did.
fn pick(files: &[Arc<DataFile>], most: u64) -> Option<(usize, usize)> {
    let mut best = None;
    let mut best_gain = (0, 0);
    for from in 0..files.len() {
        let deletes_go = deletes_needed_after(&files[..from]);
        let (mut total, mut gone) = (0, 0);
        for (n, f) in files[from..].iter().enumerate() {
            let s = &f.sizes;
            total += s.total.load(Relaxed);
            gone += s.replaced();
            if s.last_delete.load(Relaxed) <= deletes_go {
                gone += s.deletes.load(Relaxed);
            }
            if total - gone > most {
                break;
            }
            // Of two that free as much, the one that leaves fewer files.
            if gone * 2 >= total && (gone, n) > best_gain {
                best_gain = (gone, n);
                best = Some((from, from + n + 1));
            }
        }
    }
    best.or_else(|| {
        // Deletes can pile up because of a few old values in a file that is mostly
        // in use. Then that file is worth rewriting for them.
        let sum = |of: fn(&Sizes) -> u64| files.iter().map(|f| of(&f.sizes)).sum::<u64>();
        let deletes = sum(|s| s.deletes.load(Relaxed));
        if deletes * 4 < sum(|s| s.total.load(Relaxed)) {
            return None;
        }
        let holds_back = |n: usize| {
            let f = &files[n];
            let later = files[n + 1..].iter();
            f.sizes.replaced() > 0
                && later.map(|l| l.sizes.last_delete.load(Relaxed)).max() > Some(f.clean_to)
        };
        (0..files.len())
            .find(|&n| holds_back(n))
            .map(|n| (n, n + 1))
    })
}
