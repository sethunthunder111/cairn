//! The one thread that writes. Saves that arrive together share a disk flush.

use std::{
    fs::File,
    io,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::Instant,
};

use crate::{
    Durability, Error, Result, Shared,
    batch::WriteBatch,
    index::{Change, Location},
    record::{self, Record, SEGMENT_HEADER},
    segment,
};

pub type Done = Box<dyn FnOnce(Result<u64>) + Send>;

pub enum Message {
    Write(WriteBatch, Done),
    Sync(Done),
}

/// One flush covers at most about this much, so a flood of saves can't make
/// the first of them wait for all the others.
const GROUP_BYTES: usize = 8 << 20;

/// Flushing is about twice as fast when a save overwrites bytes the file already
/// has, because the disk's records about the file don't change. So small saves
/// write zeros ahead of themselves, this many bytes at a time.
const AHEAD: u64 = 1 << 20;
/// Larger groups don't gain from it: the flush is a small part of their time.
const SMALL: usize = 64 << 10;

pub struct Writer {
    pub dir: PathBuf,
    pub shared: Arc<Shared>,
    pub durability: Durability,
    pub segment_bytes: u64,
    pub file: Arc<File>,
    pub segment: u32,
    pub end: u64,
    /// Where the zeros written ahead stop. Never less than `end`.
    pub file_len: u64,
    pub lsn: u64,
    pub synced: u64,
    pub stopped: Option<Error>,
}

struct Encoded {
    lsn: u64,
    changes: Vec<Change>,
    done: Done,
}

impl Writer {
    pub fn run(mut self, rx: Receiver<Message>) {
        let mut held: Option<Message> = None;
        let mut due: Option<Instant> = None;
        loop {
            let first = match held.take() {
                Some(m) => m,
                None => match self.next(&rx, due) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => {
                        self.sync().ok(); // A failure is kept in `stopped`.
                        due = None;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                },
            };
            let (batch, done) = match first {
                Message::Write(b, d) => (b, d),
                Message::Sync(d) => {
                    let r = self.sync().map(|()| self.lsn);
                    due = None;
                    d(r);
                    continue;
                }
            };
            let mut size = batch.size();
            let mut group = vec![(batch, done)];
            while self.durability != Durability::Strict && size < GROUP_BYTES {
                match rx.try_recv() {
                    Ok(Message::Write(b, d)) => {
                        size += b.size();
                        group.push((b, d));
                    }
                    Ok(other) => {
                        held = Some(other);
                        break;
                    }
                    Err(_) => break,
                }
            }
            self.save(group);
            if let Durability::Relaxed(every) = self.durability {
                let at = *due.get_or_insert_with(|| Instant::now() + every);
                if Instant::now() >= at {
                    self.sync().ok();
                    due = None;
                }
            }
        }
        if self.sync().is_ok() {
            self.cut_zeros().ok(); // Harmless if left: recovery knows them.
        }
    }

    fn cut_zeros(&mut self) -> io::Result<()> {
        if self.file_len > self.end {
            self.file.set_len(self.end)?;
            self.file.sync_all()?;
            self.file_len = self.end;
        }
        Ok(())
    }

    fn next(
        &self,
        rx: &Receiver<Message>,
        due: Option<Instant>,
    ) -> std::result::Result<Message, RecvTimeoutError> {
        match due {
            Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        }
    }

    fn sync(&mut self) -> Result<()> {
        if let Some(e) = &self.stopped {
            return Err(e.clone());
        }
        if self.synced < self.lsn {
            if let Err(e) = self.file.sync_data() {
                return Err(self.stop(e));
            }
            self.synced = self.lsn;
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

    fn save(&mut self, group: Vec<(WriteBatch, Done)>) {
        if let Some(e) = &self.stopped {
            for (_, done) in group {
                done(Err(e.clone()));
            }
            return;
        }
        if self.end >= self.segment_bytes
            && let Err(e) = self.roll()
        {
            for (_, done) in group {
                done(Err(e.clone()));
            }
            return;
        }
        let mut buf = Vec::with_capacity(group.iter().map(|(b, _)| b.size()).sum());
        let mut lsn = self.lsn;
        let mut ready = Vec::with_capacity(group.len());
        for (batch, done) in group {
            lsn += 1;
            let changes = self.encode(&mut buf, batch, lsn);
            ready.push(Encoded { lsn, changes, done });
        }

        let len = buf.len();
        let new_end = self.end + len as u64;
        if new_end > self.file_len && len < SMALL {
            let ahead = (new_end + AHEAD).min(self.segment_bytes).max(new_end);
            buf.resize((ahead - self.end) as usize, 0);
        }
        let mut written = segment::write_at(&self.file, &buf, self.end);
        if written.as_ref().is_err_and(is_full) && buf.len() > len {
            // There may still be room for the save without the zeros.
            buf.truncate(len);
            written = self
                .file
                .set_len(self.end)
                .and_then(|()| segment::write_at(&self.file, &buf, self.end));
        }
        if let Err(e) = written {
            // Nothing here was confirmed. Put the file back as it was; if that
            // fails too, stop, because the next save would follow a torn one.
            self.file_len = self.end;
            let error = match self.file.set_len(self.end) {
                Ok(()) if is_full(&e) => Error::Full,
                Ok(()) => Error::from(e),
                Err(_) => self.stop(e),
            };
            for r in ready {
                (r.done)(Err(error.clone()));
            }
            return;
        }
        self.file_len = self.file_len.max(self.end + buf.len() as u64);
        self.end = new_end;
        self.lsn = lsn;
        if !matches!(self.durability, Durability::Relaxed(_))
            && let Err(e) = self.sync()
        {
            for r in ready {
                (r.done)(Err(e.clone()));
            }
            return;
        }
        for r in ready {
            self.shared.index.apply(r.changes);
            (r.done)(Ok(r.lsn));
        }
    }

    fn encode(&self, buf: &mut Vec<u8>, batch: WriteBatch, lsn: u64) -> Vec<Change> {
        // More than four billion batches since the last flush can't happen: `Relaxed`
        // flushes at least once a minute. Saturating would claim too much.
        let unsynced = u32::try_from(lsn - 1 - self.synced).expect("flushed too long ago");
        let count = batch.ops.len();
        let mut changes = Vec::with_capacity(count);
        for (i, (key, value)) in batch.ops.into_iter().enumerate() {
            let offset = self.end + buf.len() as u64;
            record::encode(
                buf,
                &Record {
                    lsn,
                    unsynced,
                    delete: value.is_none(),
                    last: i + 1 == count,
                    key: &key,
                    value: value.as_deref().unwrap_or_default(),
                },
            );
            changes.push((
                key,
                value.map(|v| Location {
                    segment: self.segment,
                    offset: offset as u32,
                    value_len: v.len() as u32,
                }),
            ));
        }
        changes
    }

    /// Finishes this segment and starts the next one.
    fn roll(&mut self) -> Result<()> {
        self.sync()?;
        if let Err(e) = self.cut_zeros() {
            return Err(self.stop(e));
        }
        let id = self.segment + 1;
        let file = match segment::create(&self.dir, id, self.lsn + 1) {
            Ok(f) => Arc::new(f),
            Err(e) if is_full(&e) => return Err(Error::Full),
            Err(e) => return Err(self.stop(e)),
        };
        self.shared.add_segment(file.clone());
        self.file = file;
        self.segment = id;
        self.end = SEGMENT_HEADER as u64;
        self.file_len = self.end;
        Ok(())
    }
}

fn is_full(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}
