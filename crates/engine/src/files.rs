//! The files that hold records, and how much of each is still needed.

use std::{
    fs::File,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

use crate::{
    Error, Result,
    index::Location,
    record::{self, HEADER},
    segment,
};

/// One segment, or a pack that took the place of several.
pub struct DataFile {
    pub file: File,
    pub path: PathBuf,
    /// The segments it holds, both included.
    pub ids: (u32, u32),
    /// The number of the first save that these segments held.
    pub first_lsn: u64,
    /// Where the records start.
    pub start: u64,
    /// For a pack: no record in it had been replaced or deleted by this save or
    /// one before it. 0 for a segment.
    pub clean_to: u64,
    pub sizes: Sizes,
}

/// In bytes. What is neither live nor a delete is a record that was replaced.
#[derive(Default)]
pub struct Sizes {
    pub total: AtomicU64,
    /// Values that a read can still ask for.
    pub live: AtomicU64,
    /// Records that say a key is gone.
    pub deletes: AtomicU64,
    /// The number of the last save that has one of those.
    pub last_delete: AtomicU64,
}

impl Sizes {
    pub fn add(&self, bytes: u64, delete: bool, lsn: u64) {
        self.total.fetch_add(bytes, Relaxed);
        if delete {
            self.deletes.fetch_add(bytes, Relaxed);
            self.last_delete.store(lsn, Relaxed);
        } else {
            self.live.fetch_add(bytes, Relaxed);
        }
    }

    /// The bytes of records that were replaced or deleted since.
    pub fn replaced(&self) -> u64 {
        let kept = self.live.load(Relaxed) + self.deletes.load(Relaxed);
        self.total.load(Relaxed).saturating_sub(kept)
    }
}

/// By the number in [`Location`]. A number is never used for another file, and the
/// place is empty once a pack has taken over. The segment being written is last in
/// the log, but not always last in here.
pub type Table = Vec<Option<Arc<DataFile>>>;

/// The files as they were at one moment. While this is kept, what was located at
/// that moment can be read, even if a clean-up has replaced the files since.
#[derive(Clone)]
pub struct Files(pub(crate) Arc<Table>);

impl Files {
    /// Hands `f` the value at a place that was found at the same moment.
    pub fn read<R>(
        &self,
        key: impl AsRef<[u8]>,
        at: Location,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R> {
        match self.0.get(at.file as usize) {
            Some(Some(file)) => file.read(key.as_ref(), at, f),
            _ => Err(Error::Invalid("this place was found at another moment")),
        }
    }

    /// For reading many places, one after another.
    pub fn reader(&self) -> Reader<'_> {
        Reader {
            files: self,
            window: vec![],
            file: u32::MAX,
            from: 0,
        }
    }

    /// Sorts places by when their records were saved.
    pub fn age(&self, at: Location) -> impl Ord + use<> {
        let file = self.0.get(at.file as usize).and_then(Option::as_ref);
        (file.map(|f| f.ids.0), at.offset)
    }
}

/// Reads neighbours in a file together, because each trip to the system takes about
/// as long as copying thousands of bytes.
pub struct Reader<'a> {
    files: &'a Files,
    window: Vec<u8>,
    /// What `window` holds: this file, from here on.
    file: u32,
    from: u64,
}

/// How close the next place has to be, and how much is read then.
const NEAR: u64 = 4 << 10;
const WINDOW: u64 = 32 << 10;

impl Reader<'_> {
    /// Like [`Files::read`]. `next` is the place that will be read after this one.
    pub fn read<R>(
        &mut self,
        key: impl AsRef<[u8]>,
        at: Location,
        next: Option<Location>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R> {
        let key = key.as_ref();
        let (start, len) = (at.offset as u64, size(key, at));
        let inside = |r: &Self| {
            r.file == at.file && r.from <= start && start + len <= r.from + r.window.len() as u64
        };
        if !inside(self) {
            let near =
                next.filter(|n| n.file == at.file && n.offset.abs_diff(at.offset) < NEAR as u32);
            let (Some(next), Some(Some(file))) = (near, self.files.0.get(at.file as usize)) else {
                return self.files.read(key, at, f);
            };
            // Only what is saved already, which won't change anymore.
            let end = file.start + file.sizes.total.load(Relaxed);
            let (from, to) = if next.offset > at.offset {
                (start, (start + WINDOW).min(end))
            } else {
                (
                    (start + len).saturating_sub(WINDOW).max(file.start),
                    start + len,
                )
            };
            if to < start + len || from > start {
                return self.files.read(key, at, f); // A large one.
            }
            self.file = u32::MAX; // If the read fails, the window holds nothing.
            self.window.resize((to - from) as usize, 0);
            segment::read_at(&file.file, &mut self.window, from)?;
            (self.file, self.from) = (at.file, from);
        }
        let record = &self.window[(start - self.from) as usize..][..len as usize];
        match self.files.0.get(at.file as usize) {
            Some(Some(file)) => file.open(record, key, at, f),
            _ => self.files.read(key, at, f),
        }
    }
}

impl DataFile {
    pub fn read<R>(&self, key: &[u8], at: Location, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
        let len = size(key, at) as usize;
        let mut small = [0; 1024];
        let mut large = vec![];
        let buf = match small.get_mut(..len) {
            Some(b) => b,
            None => {
                large.resize(len, 0);
                &mut large[..]
            }
        };
        segment::read_at(&self.file, buf, at.offset as u64)?;
        self.open(buf, key, at, f)
    }

    /// Hands over the value of a record, after checking it.
    fn open<R>(
        &self,
        record: &[u8],
        key: &[u8],
        at: Location,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R> {
        match record::decode(record) {
            Some(r) if r.key == key && !r.delete => Ok(f(r.value)),
            _ => Err(Error::Corrupt {
                file: self.path.clone(),
                offset: at.offset as u64,
                reason: "the record changed after it was saved",
            }),
        }
    }
}

/// How long the record at this place is.
pub fn size(key: &[u8], at: Location) -> u64 {
    (HEADER + key.len()) as u64 + at.value_len as u64
}
