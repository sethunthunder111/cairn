//! The storage engine: keys and values as bytes, in an append-only log.
//!
//! One thread writes, in order. Readers look a key up in memory and read its
//! record from disk, and check its checksum every time.
//!
//! ```no_run
//! use scree_engine::{Engine, Options};
//!
//! let db = Engine::open("data", Options::default())?;
//! db.put("user/1", "Alice")?;
//! assert_eq!(db.get("user/1")?.as_deref(), Some(&b"Alice"[..]));
//! # Ok::<(), scree_engine::Error>(())
//! ```

mod batch;
mod crc32;
mod error;
mod index;
mod record;
mod recovery;
mod segment;
mod writer;

use std::{
    fs::{self, File, TryLockError},
    path::Path,
    sync::{
        Arc, PoisonError, RwLock,
        mpsc::{Sender, channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub use batch::WriteBatch;
pub use error::{Error, Result};
pub use recovery::Report;

use index::{Index, Location};
use record::{HEADER, SEGMENT_HEADER};
use writer::{Message, Writer};

/// When a save counts as done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// On disk, with a flush of its own.
    Strict,
    /// On disk. Saves that arrive together share a flush. As safe as `Strict`.
    Batch,
    /// Handed to the operating system, and flushed at this interval (at most a
    /// minute). Survives a crash of the app, but a power cut can lose the last ones.
    Relaxed(Duration),
}

/// What to do when the log ends in a save that was cut short, as after a crash.
///
/// Damage to a save that had been confirmed is an error in both modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// Refuse to open, and say where the unfinished save is.
    Strict,
    /// Copy the unfinished bytes to a `.trimmed` file, cut them off and open.
    TrimTail,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub durability: Durability,
    pub recovery: Recovery,
    /// A new segment file starts once the current one reaches this size.
    pub segment_bytes: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            durability: Durability::Batch,
            recovery: Recovery::Strict,
            segment_bytes: 64 << 20,
        }
    }
}

struct Shared {
    index: Index,
    segments: RwLock<Vec<Arc<File>>>,
}

impl Shared {
    fn add_segment(&self, f: Arc<File>) {
        self.segments
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(f);
    }

    fn file(&self, segment: u32) -> Arc<File> {
        self.segments.read().unwrap_or_else(PoisonError::into_inner)[segment as usize - 1].clone()
    }
}

pub struct Engine {
    shared: Arc<Shared>,
    tx: Option<Sender<Message>>,
    writer: Option<JoinHandle<()>>,
    report: Report,
    _lock: File,
}

impl Engine {
    /// Opens the folder, creating it if needed. Reads the whole log once.
    pub fn open(dir: impl AsRef<Path>, options: Options) -> Result<Self> {
        let dir = dir.as_ref();
        if !(SEGMENT_HEADER as u64..=2 << 30).contains(&options.segment_bytes) {
            return Err(Error::Invalid(
                "segment_bytes must be between 32 bytes and 2 GiB",
            ));
        }
        let durability = match options.durability {
            Durability::Relaxed(d) => Durability::Relaxed(d.min(Duration::from_secs(60))),
            d => d,
        };
        fs::create_dir_all(dir)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("LOCK"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Locked(dir.into())),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }

        let mut found = recovery::recover(dir, options.recovery)?;
        if found.files.is_empty() {
            found.files.push(segment::create(dir, 1, 1)?);
        }
        let files: Vec<Arc<File>> = found.files.into_iter().map(Arc::new).collect();
        let (file, segment) = (files[files.len() - 1].clone(), files.len() as u32);
        let shared = Arc::new(Shared {
            index: found.index,
            segments: RwLock::new(files),
        });
        let writer = Writer {
            dir: dir.into(),
            shared: shared.clone(),
            durability,
            segment_bytes: options.segment_bytes,
            file,
            segment,
            end: found.end,
            file_len: found.file_len,
            lsn: found.lsn,
            synced: found.lsn,
            stopped: None,
        };
        let (tx, rx) = channel();
        let writer = thread::Builder::new()
            .name("scree-writer".into())
            .spawn(move || writer.run(rx))?;
        Ok(Self {
            shared,
            tx: Some(tx),
            writer: Some(writer),
            report: found.report,
            _lock: lock,
        })
    }

    /// What opening the folder found.
    pub fn report(&self) -> &Report {
        &self.report
    }

    pub fn put(&self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Result<u64> {
        let mut b = WriteBatch::new();
        b.put(key, value);
        self.write(b)
    }

    pub fn delete(&self, key: impl Into<Vec<u8>>) -> Result<u64> {
        let mut b = WriteBatch::new();
        b.delete(key);
        self.write(b)
    }

    /// Saves the batch, waits until it is done, and returns its number in the log.
    pub fn write(&self, batch: WriteBatch) -> Result<u64> {
        self.wait(|done| self.write_with(batch, done))
    }

    /// Queues the batch and returns at once. `done` runs on the writer thread,
    /// so it must be quick and must not panic or save anything itself and wait.
    pub fn write_with(&self, batch: WriteBatch, done: impl FnOnce(Result<u64>) + Send + 'static) {
        match batch.check() {
            Ok(()) => self.send(Message::Write(batch, Box::new(done))),
            Err(e) => done(Err(e)),
        }
    }

    /// Flushes everything saved so far. Only useful with [`Durability::Relaxed`].
    pub fn sync(&self) -> Result<()> {
        self.wait(|done| self.send(Message::Sync(Box::new(done))))
            .map(drop)
    }

    /// If the writer is gone, the message is dropped with its callback, and
    /// `wait` turns that into `Closed`.
    fn send(&self, m: Message) {
        if let Some(tx) = &self.tx {
            tx.send(m).ok();
        }
    }

    fn wait(&self, start: impl FnOnce(Box<dyn FnOnce(Result<u64>) + Send>)) -> Result<u64> {
        let (tx, rx) = channel();
        start(Box::new(move |r| {
            tx.send(r).ok();
        }));
        rx.recv().unwrap_or(Err(Error::Closed))
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        let key = key.as_ref();
        self.shared
            .index
            .get(key)
            .map(|at| self.read(key, at))
            .transpose()
    }

    /// Reads several keys as they were at one moment.
    pub fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        let found = self.shared.index.get_many(keys);
        keys.iter()
            .zip(found)
            .map(|(k, at)| at.map(|at| self.read(k, at)).transpose())
            .collect()
    }

    pub fn contains(&self, key: impl AsRef<[u8]>) -> bool {
        self.shared.index.get(key.as_ref()).is_some()
    }

    /// How many keys there are.
    pub fn len(&self) -> usize {
        self.shared.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read(&self, key: &[u8], at: Location) -> Result<Vec<u8>> {
        let start = HEADER + key.len();
        let mut buf = vec![0; start + at.value_len as usize];
        segment::read_at(&self.shared.file(at.segment), &mut buf, at.offset as u64)?;
        match record::decode(&buf) {
            Some(r) if r.key == key && !r.delete => {}
            _ => {
                return Err(Error::Corrupt {
                    file: format!("{:010}.log", at.segment).into(),
                    offset: at.offset as u64,
                    reason: "the record changed after it was saved",
                });
            }
        }
        buf.drain(..start);
        Ok(buf)
    }
}

/// Finishes the saves already queued, flushes and lets go of the folder.
impl Drop for Engine {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(w) = self.writer.take() {
            w.join().ok();
        }
    }
}
