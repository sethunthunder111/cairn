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
mod cleanup;
mod crc32;
mod disk;
mod error;
mod files;
mod index;
mod record;
mod recovery;
mod segment;
#[cfg(feature = "simulate")]
pub mod simulate;
mod writer;

use std::{
    fs::{self, File, TryLockError},
    io,
    path::Path,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::{Sender, channel},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub use batch::WriteBatch;
pub use error::{Error, Result};
pub use recovery::Report;

use cleanup::{Cleaner, Request};
use files::{DataFile, Sizes, Table};
pub use files::{Files, Reader};
use index::Index;
pub use index::Location;
use record::SEGMENT_HEADER;
use writer::{Message, Save, Writer};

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
    /// How large a segment file gets. The first three are smaller: 1, 4 and 16 MiB.
    pub segment_bytes: u64,
    /// Rewrite files that are mostly records nobody can read anymore, on a thread of
    /// its own. Without it, only [`Engine::clean_up`] does that.
    pub clean_up: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            durability: Durability::Batch,
            recovery: Recovery::Strict,
            segment_bytes: 64 << 20,
            clean_up: true,
        }
    }
}

struct Shared {
    index: Index,
    files: RwLock<Files>,
    /// Held by the writer while a group of saves becomes visible, and by `at_one_moment`.
    moment: RwLock<()>,
    /// The last save that is visible.
    lsn: AtomicU64,
}

impl Shared {
    fn files(&self) -> Files {
        self.files
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn file(&self, number: u32) -> Option<Arc<DataFile>> {
        let files = self.files.read().unwrap_or_else(PoisonError::into_inner);
        files.0.get(number as usize)?.clone()
    }

    fn change_files<R>(&self, f: impl FnOnce(&mut Table) -> R) -> R {
        let mut files = self.files.write().unwrap_or_else(PoisonError::into_inner);
        f(Arc::make_mut(&mut files.0))
    }

    /// Returns the file's number.
    fn add_file(&self, f: Arc<DataFile>) -> u32 {
        self.change_files(|table| {
            table.push(Some(f));
            table.len() as u32 - 1
        })
    }
}

/// What the files hold, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub files: usize,
    /// All records.
    pub total: u64,
    /// The records that a read can ask for.
    pub live: u64,
}

pub struct Engine {
    shared: Arc<Shared>,
    tx: Option<Sender<Message>>,
    writer: Option<JoinHandle<()>>,
    cleaner: Option<(Sender<Request>, Arc<AtomicBool>, JoinHandle<()>)>,
    report: Report,
    lock: File,
}

impl Engine {
    /// Opens the folder, creating it if needed. Reads the whole log once.
    pub fn open(dir: impl AsRef<Path>, options: Options) -> Result<Self> {
        let dir = dir.as_ref();
        if !(256..=2 << 30).contains(&options.segment_bytes) {
            return Err(Error::Invalid(
                "segment_bytes must be between 256 bytes and 2 GiB",
            ));
        }
        let durability = match options.durability {
            Durability::Relaxed(d) => Durability::Relaxed(d.min(Duration::from_secs(60))),
            d => d,
        };
        create_folder(dir)?;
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
            let bytes = segment::target(1, options.segment_bytes);
            let zeros = segment::prepare(dir, 1, bytes, &AtomicBool::new(false))?;
            found.files.push(DataFile {
                file: segment::start(dir, 1, 1, zeros)?,
                path: segment::path(dir, 1),
                ids: (1, 1),
                first_lsn: 1,
                start: SEGMENT_HEADER as u64,
                clean_to: 0,
                sizes: Sizes::default(),
            });
            found.file_len = bytes;
        }
        let files: Vec<Arc<DataFile>> = found.files.into_iter().map(Arc::new).collect();
        let file = files[files.len() - 1].clone();
        let shared = Arc::new(Shared {
            index: found.index,
            files: RwLock::new(Files(Arc::new(files.into_iter().map(Some).collect()))),
            moment: RwLock::new(()),
            lsn: AtomicU64::new(found.lsn),
        });
        let (tx, rx) = channel();
        let (ask, asked) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let cleaner = Cleaner {
            dir: dir.into(),
            shared: shared.clone(),
            writer: tx.clone(),
            stop: stop.clone(),
            segment_bytes: options.segment_bytes,
            stuck: None,
        };
        let writer = Writer {
            dir: dir.into(),
            shared: shared.clone(),
            durability,
            segment_bytes: options.segment_bytes,
            number: shared.files().0.len() as u32 - 1,
            segment: file.ids.0,
            file,
            end: found.end,
            file_len: found.file_len,
            lsn: found.lsn,
            synced: found.lsn,
            cut: false,
            stopped: None,
            next: None,
            cleaner: options.clean_up.then(|| ask.clone()),
        };
        let writer = thread::Builder::new()
            .name("scree-writer".into())
            .spawn(move || writer.run(rx))?;
        let cleaner = thread::Builder::new()
            .name("scree-cleaner".into())
            .spawn(move || cleaner.run(asked))?;
        if options.clean_up {
            ask.send(None).ok(); // The last process may have left some work.
        }
        Ok(Self {
            shared,
            tx: Some(tx),
            writer: Some(writer),
            cleaner: Some((ask, stop, cleaner)),
            report: found.report,
            lock,
        })
    }

    /// What opening the folder found.
    pub fn report(&self) -> &Report {
        &self.report
    }

    pub fn put(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<u64> {
        let mut b = WriteBatch::new();
        b.put(key, value);
        self.write(b)
    }

    pub fn delete(&self, key: impl AsRef<[u8]>) -> Result<u64> {
        let mut b = WriteBatch::new();
        b.delete(key);
        self.write(b)
    }

    /// Saves the batch, waits until it is done, and returns the number of its last
    /// save in the log. If it fails, none of its saves was confirmed.
    pub fn write(&self, batch: WriteBatch) -> Result<u64> {
        self.wait(|done| self.write_with(batch, done))
    }

    /// Queues the batch and returns at once. Batches are answered in order. `done` runs on the writer thread,
    /// so it must be quick and must not panic or save anything itself and wait.
    pub fn write_with(&self, batch: WriteBatch, done: impl FnOnce(Result<u64>) + Send + 'static) {
        self.write_applied(batch, || {}, done);
    }

    /// Like [`write_with`](Self::write_with), with a second callback that runs only
    /// if the batch is saved, at the moment readers start to see it. It is where an
    /// index over the values is kept in step (see [`at_one_moment`](Self::at_one_moment)).
    pub fn write_applied(
        &self,
        batch: WriteBatch,
        applied: impl FnOnce() + Send + 'static,
        done: impl FnOnce(Result<u64>) + Send + 'static,
    ) {
        let done = Box::new(done);
        self.send(match batch.check() {
            Ok(()) => Message::Write(Save {
                batch,
                applied: Box::new(applied),
                done,
            }),
            Err(e) => Message::Refuse(e, done),
        });
    }

    /// Runs `f` while no save becomes visible, so everything it looks up belongs
    /// together. Saves wait for it, so it must only do quick work in memory.
    /// The files that come with it are for reading what it found.
    pub fn at_one_moment<R>(&self, f: impl FnOnce() -> R) -> (R, Files) {
        let _moment = self.shared.moment.read();
        (f(), self.shared.files())
    }

    /// Like [`at_one_moment`](Self::at_one_moment), or `None` if it would have to wait.
    pub fn at_this_moment<R>(&self, f: impl FnOnce() -> R) -> Option<(R, Files)> {
        let _moment = self.shared.moment.try_read().ok()?;
        Some((f(), self.shared.files()))
    }

    /// Where the key's value is on disk. A later save doesn't change what is there.
    pub fn locate(&self, key: impl AsRef<[u8]>) -> Option<Location> {
        self.shared.index.get(key.as_ref())
    }

    /// Every key that starts with `prefix`, in no order. Looks at all keys there are.
    pub fn scan(&self, prefix: &[u8]) -> Vec<(Box<[u8]>, Location)> {
        self.shared.index.scan(prefix)
    }

    /// Rewrites files that are mostly records nobody can read anymore, until there
    /// is nothing left to gain. That also happens by itself (see [`Options`]).
    pub fn clean_up(&self) -> Result<()> {
        let (tx, rx) = channel();
        if let Some((ask, ..)) = &self.cleaner {
            ask.send(Some(tx)).ok();
        }
        rx.recv().unwrap_or(Err(Error::Closed))
    }

    pub fn usage(&self) -> Usage {
        let files = self.shared.files();
        let mut usage = Usage::default();
        for f in files.0.iter().flatten() {
            usage.files += 1;
            usage.total += f.sizes.total.load(Relaxed);
            usage.live += f.sizes.live.load(Relaxed);
        }
        usage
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
        self.get_with(key, <[u8]>::to_vec)
    }

    /// Hands the value to `f` without copying it for you to keep.
    pub fn get_with<R>(
        &self,
        key: impl AsRef<[u8]>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<Option<R>> {
        let key = key.as_ref();
        while let Some(at) = self.shared.index.get(key) {
            if let Some(file) = self.shared.file(at.file) {
                return file.read(key, at, f).map(Some);
            }
            // A clean-up moved the record in between, so look again.
        }
        Ok(None)
    }

    /// Reads several keys as they were at one moment.
    pub fn get_many(&self, keys: &[&[u8]]) -> Result<Vec<Option<Vec<u8>>>> {
        let (found, files) = self.at_one_moment(|| self.shared.index.get_many(keys));
        keys.iter()
            .zip(found)
            .map(|(k, at)| at.map(|at| files.read(k, at, <[u8]>::to_vec)).transpose())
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
}

/// The folder has to survive a power cut too, and so do those around it if they are new.
fn create_folder(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let parent = match dir.parent() {
        Some(p) if p.as_os_str().is_empty() => Path::new("."),
        Some(p) => p,
        None => return fs::create_dir(dir),
    };
    create_folder(parent)?;
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    disk::sync_dir(parent)
}

/// Finishes the saves already queued, flushes and lets go of the folder.
impl Drop for Engine {
    fn drop(&mut self) {
        // The cleaner first, because it asks the writer for things.
        if let Some((ask, stop, thread)) = self.cleaner.take() {
            stop.store(true, Relaxed);
            ask.send(None).ok(); // Wakes it.
            thread.join().ok();
        }
        self.tx.take();
        if let Some(w) = self.writer.take() {
            w.join().ok();
        }
        // Closing the file isn't enough if the app is starting another program right
        // now, because that holds a copy of it for a moment.
        self.lock.unlock().ok();
    }
}
