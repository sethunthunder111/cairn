//! The one thread that writes. Saves that arrive together share a disk flush.

use std::{
    fs::File,
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    Durability, Error, Result, Shared,
    batch::WriteBatch,
    cleanup::Request,
    disk,
    files::{DataFile, Sizes, size},
    index::{Change, Location},
    record::{self, SEGMENT_HEADER},
    segment,
};

pub type Done = Box<dyn FnOnce(Result<u64>) + Send>;

pub enum Message {
    Write(Save),
    /// A batch that can't be saved. It waits its turn, so that callers hear about
    /// their batches in the order they made them.
    Refuse(Error, Done),
    Sync(Done),
}

pub struct Save {
    pub batch: WriteBatch,
    /// Runs once the batch is on disk, at the moment readers start to see it.
    pub applied: Box<dyn FnOnce() + Send>,
    pub done: Done,
}

/// One flush covers at most about this much, so a flood of saves can't make
/// the first of them wait for all the others.
const GROUP_BYTES: usize = 8 << 20;

/// Most segments are full of zeros before they are used (see `segment::prepare`).
/// One that was reopened isn't, so small saves write zeros ahead of themselves.
const AHEAD: u64 = 1 << 20;
/// Larger groups don't gain from that: writing the zeros costs more than it saves.
const SMALL: usize = 64 << 10;

/// Someone who saves one thing after another is back within this time. Waiting
/// for them awake saves putting this thread to sleep and waking it, which costs
/// about as much as a quarter of a disk flush.
const AWAKE: Duration = Duration::from_micros(60);

pub struct Writer {
    pub dir: PathBuf,
    pub shared: Arc<Shared>,
    pub durability: Durability,
    pub segment_bytes: u64,
    pub file: Arc<DataFile>,
    /// The number of `file` in the table, and of the segment it is.
    pub number: u32,
    pub segment: u32,
    pub end: u64,
    /// Where the zeros written ahead stop. Never less than `end`.
    pub file_len: u64,
    pub lsn: u64,
    pub synced: u64,
    /// A failed save was cut off again, and that isn't flushed yet.
    pub cut: bool,
    pub stopped: Option<Error>,
    pub next: Option<Preparing>,
    /// Told when a segment is full.
    pub cleaner: Option<Sender<Request>>,
}

/// The next segment, being filled with zeros on another thread.
pub struct Preparing {
    stop: Arc<AtomicBool>,
    file: Receiver<io::Result<File>>,
}

impl Preparing {
    fn new(dir: PathBuf, id: u32, bytes: u64) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, file) = channel();
        let stopped = stop.clone();
        // If the thread can't start, `tx` is dropped and `roll` makes the file itself.
        thread::Builder::new()
            .name("scree-prepare".into())
            .spawn(move || tx.send(segment::prepare(&dir, id, bytes, &stopped)).ok())
            .ok();
        Self { stop, file }
    }
}

impl Writer {
    pub fn run(mut self, rx: Receiver<Message>) {
        let stay_awake = thread::available_parallelism().is_ok_and(|n| n.get() > 1);
        let mut held: Option<Message> = None;
        let mut due: Option<Instant> = None;
        let mut awake_until = None;
        loop {
            let first = match held.take() {
                Some(m) => m,
                None => match next(&rx, due, awake_until.take()) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => {
                        self.sync().ok(); // A failure is kept in `stopped`.
                        due = None;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                },
            };
            let save = match first {
                Message::Write(save) => save,
                Message::Refuse(e, done) => {
                    done(Err(e));
                    continue;
                }
                Message::Sync(d) => {
                    let r = self.sync().map(|()| self.lsn);
                    due = None;
                    d(r);
                    continue;
                }
            };
            let mut size = save.batch.buf.len();
            let mut group = vec![save];
            while self.durability != Durability::Strict && size < GROUP_BYTES {
                match rx.try_recv() {
                    Ok(Message::Write(save)) => {
                        size += save.batch.buf.len();
                        group.push(save);
                    }
                    Ok(other) => {
                        held = Some(other);
                        break;
                    }
                    Err(_) => break,
                }
            }
            self.save(group);
            if stay_awake {
                awake_until = Some(Instant::now() + AWAKE);
            }
            if let Durability::Relaxed(every) = self.durability {
                let at = *due.get_or_insert_with(|| Instant::now() + every);
                if Instant::now() >= at {
                    self.sync().ok();
                    due = None;
                }
            }
        }
        self.close();
    }

    fn close(mut self) {
        if let Some(next) = self.next.take() {
            next.stop.store(true, Relaxed);
            next.file.recv().ok(); // Opening the folder removes what it made.
        }
        if self.sync().is_ok() && self.file_len > self.end {
            // Harmless if left: recovery knows zeros.
            let file = &self.file.file;
            disk::set_len(file, self.end)
                .and_then(|()| disk::sync(file))
                .ok();
        }
        segment::remove_unfinished(&self.dir).ok();
    }

    fn sync(&mut self) -> Result<()> {
        if let Some(e) = &self.stopped {
            return Err(e.clone());
        }
        if self.synced < self.lsn || self.cut {
            if let Err(e) = disk::sync_data(&self.file.file) {
                return Err(self.stop(e));
            }
            self.synced = self.lsn;
            self.cut = false;
        }
        Ok(())
    }

    /// After a failed flush the system may have thrown the data away while
    /// reporting success next time, so nothing after it can be trusted.
    fn stop(&mut self, e: io::Error) -> Error {
        let e = Error::Stopped(Arc::new(e));
        self.stopped = Some(e.clone());
        e
    }

    fn save(&mut self, mut group: Vec<Save>) {
        let mut buf = match &mut group[..] {
            [only] => std::mem::take(&mut only.batch.buf),
            many => {
                let mut buf = Vec::with_capacity(many.iter().map(|s| s.batch.buf.len()).sum());
                many.iter()
                    .for_each(|s| buf.extend_from_slice(&s.batch.buf));
                buf
            }
        };
        let len = buf.len();
        if let Err(e) = self.write(&mut buf) {
            for save in group {
                (save.done)(Err(e.clone()));
            }
            return;
        }
        let mut lsn = self.lsn;
        let mut dones = Vec::with_capacity(group.len());
        {
            let _moment = self.shared.moment.write();
            self.apply(&buf[..len], self.end - len as u64);
            lsn -= group.iter().map(|s| s.batch.saves).sum::<u64>();
            for save in group {
                (save.applied)();
                lsn += save.batch.saves;
                dones.push((save.done, lsn));
            }
        }
        for (done, lsn) in dones {
            done(Ok(lsn));
        }
    }

    /// Numbers the records in `buf`, writes them and, unless `Relaxed`, flushes.
    fn write(&mut self, buf: &mut Vec<u8>) -> Result<()> {
        if let Some(e) = &self.stopped {
            return Err(e.clone());
        }
        if self.cut {
            // Otherwise a power cut could leave the start of this save with the end
            // of the failed one, and together they could look like a whole save.
            self.sync()?;
        }
        let len = buf.len();
        let target = segment::target(self.segment, self.segment_bytes);
        if self.end + len as u64 > target && self.end > SEGMENT_HEADER as u64 {
            self.roll()?;
        }

        let mut lsn = self.lsn + 1;
        let mut at = 0;
        while at < len {
            let (size, last) = record::shape(&buf[at..]);
            // More than four billion saves since the last flush can't happen:
            // `Relaxed` flushes at least once a minute. Saturating would claim too much.
            let unsynced = u32::try_from(lsn - 1 - self.synced).expect("flushed too long ago");
            record::finish(&mut buf[at..at + size], lsn, unsynced);
            lsn += last as u64;
            at += size;
        }

        let new_end = self.end + len as u64;
        if new_end > self.file_len && len < SMALL {
            let ahead = (new_end + AHEAD).min(target).max(new_end);
            buf.resize((ahead - self.end) as usize, 0);
        }
        let mut written = disk::write_at(&self.file.file, buf, self.end);
        if written.as_ref().is_err_and(is_full) && buf.len() > len {
            // There may still be room for the save without the zeros.
            buf.truncate(len);
            written = disk::set_len(&self.file.file, self.end)
                .and_then(|()| disk::write_at(&self.file.file, buf, self.end));
        }
        if let Err(e) = written {
            // Nothing here was confirmed. Put the file back as it was; if that
            // fails too, stop, because the next save would follow a torn one.
            self.file_len = self.end;
            self.cut = true;
            return Err(match disk::set_len(&self.file.file, self.end) {
                Ok(()) if is_full(&e) => Error::Full,
                Ok(()) => Error::from(e),
                Err(_) => self.stop(e),
            });
        }
        self.file_len = self.file_len.max(self.end + buf.len() as u64);
        self.end = new_end;
        self.lsn = lsn - 1;
        if !matches!(self.durability, Durability::Relaxed(_)) {
            self.sync()?;
        }
        if self.next.is_none() && self.end > target / 4 {
            let id = self.segment + 1;
            let bytes = segment::target(id, self.segment_bytes);
            self.next = Some(Preparing::new(self.dir.clone(), id, bytes));
        }
        Ok(())
    }

    /// Lets readers see the records in `buf`, one save at a time.
    fn apply(&self, buf: &[u8], start: u64) {
        let files = self.shared.files();
        let mut changes: Vec<Change> = Vec::with_capacity(1);
        let mut at = 0;
        while at < buf.len() {
            let (size, last) = record::shape(&buf[at..]);
            let (key, value_len) = record::trusted(&buf[at..at + size]);
            changes.push((
                key,
                value_len.map(|value_len| Location {
                    file: self.number,
                    offset: (start + at as u64) as u32,
                    value_len,
                }),
            ));
            let lsn = record::lsn(&buf[at..]);
            self.file.sizes.add(size as u64, value_len.is_none(), lsn);
            at += size;
            if last {
                self.shared.index.apply(&changes, |key, old| {
                    if let Some(Some(f)) = files.0.get(old.file as usize) {
                        f.sizes.live.fetch_sub(self::size(key, old), Relaxed);
                    }
                });
                changes.clear();
            }
        }
        self.shared.lsn.store(self.lsn, Relaxed);
    }

    /// Finishes this segment and starts the next one.
    fn roll(&mut self) -> Result<()> {
        self.sync()?;
        let id = self.segment + 1;
        let bytes = segment::target(id, self.segment_bytes);
        let prepared = match self.next.take().and_then(|n| n.file.recv().ok()) {
            Some(Ok(f)) => Ok((f, bytes)),
            // Do without the zeros: this may be a full disk with a little room left.
            _ => segment::prepare(&self.dir, id, 0, &AtomicBool::new(false))
                .map(|f| (f, SEGMENT_HEADER as u64)),
        };
        let started = prepared
            .and_then(|(f, len)| segment::start(&self.dir, id, self.lsn + 1, f).map(|f| (f, len)));
        let (file, len) = match started {
            Ok(s) => s,
            Err(e) if is_full(&e) => return Err(Error::Full),
            Err(e) => return Err(self.stop(e)),
        };
        self.file = Arc::new(DataFile {
            file,
            path: segment::path(&self.dir, id),
            ids: (id, id),
            first_lsn: self.lsn + 1,
            start: SEGMENT_HEADER as u64,
            clean_to: 0,
            sizes: Sizes::default(),
        });
        self.number = self.shared.add_file(self.file.clone());
        self.segment = id;
        self.end = SEGMENT_HEADER as u64;
        self.file_len = len;
        if let Some(cleaner) = &self.cleaner {
            cleaner.send(None).ok();
        }
        Ok(())
    }
}

fn next(
    rx: &Receiver<Message>,
    due: Option<Instant>,
    awake_until: Option<Instant>,
) -> std::result::Result<Message, RecvTimeoutError> {
    if let Some(until) = awake_until {
        while Instant::now() < until {
            match rx.try_recv() {
                Ok(m) => return Ok(m),
                Err(TryRecvError::Empty) => std::hint::spin_loop(),
                Err(TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
            }
        }
    }
    match due {
        Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
    }
}

fn is_full(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}
