//! A disk for tests. It does the work, notes every step, and fails when it's told to.
//!
//! From the steps, `tests/power.rs` works out what a real disk could hold if the
//! power went at any of them. Only in builds with the `simulate` feature.

use std::{
    collections::HashMap,
    fs::File,
    io::{self, ErrorKind},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use crate::disk::real;

/// Numbers a file for as long as it exists, whatever its name is.
pub type FileId = usize;

#[derive(Debug, Clone)]
pub enum Step {
    Create(PathBuf, FileId),
    Write(FileId, u64, Vec<u8>),
    SetLen(FileId, u64),
    Sync(FileId),
    /// The system said that it failed. What was written before may or may not be on
    /// disk, and a later flush that works says nothing about it.
    SyncFailed(FileId),
    Rename(PathBuf, PathBuf),
    Remove(PathBuf),
    SyncDir,
    /// Whatever the test wants to know the place of.
    Note(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Create,
    Write,
    SetLen,
    Sync,
    Rename,
    Remove,
    SyncDir,
}

/// Decides whether a step fails, and how. A write that fails has done half its work.
pub type Fails = Box<dyn FnMut(Kind) -> Option<ErrorKind> + Send>;

#[derive(Default)]
struct Disk {
    steps: Vec<Step>,
    /// By inode, which is the same for every handle and after a rename.
    ids: HashMap<u64, FileId>,
    files: usize,
    fails: Option<Fails>,
}

static DISK: Mutex<Option<Disk>> = Mutex::new(None);

fn disk() -> MutexGuard<'static, Option<Disk>> {
    DISK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Starts noting the steps from here on. One test at a time, for the whole process.
/// The files that are there already get the numbers in `known`.
pub fn start(known: &[(PathBuf, FileId)], files: usize, fails: Option<Fails>) -> io::Result<()> {
    let mut ids = HashMap::new();
    for (path, id) in known {
        ids.insert(path.metadata()?.ino(), *id);
    }
    *disk() = Some(Disk {
        steps: vec![],
        ids,
        files,
        fails,
    });
    Ok(())
}

pub fn note(n: u64) {
    if let Some(d) = &mut *disk() {
        d.steps.push(Step::Note(n));
    }
}

/// The steps so far, and how many files there have been.
pub fn stop() -> (Vec<Step>, usize) {
    disk().take().map_or((vec![], 0), |d| (d.steps, d.files))
}

impl Disk {
    fn id(&self, f: &File) -> io::Result<FileId> {
        let id = self.ids.get(&f.metadata()?.ino());
        Ok(*id.expect("a file that the simulation doesn't know"))
    }
}

/// Does the step while nobody else can do one, so the notes are in the real order.
fn step<T>(
    kind: Kind,
    work: impl FnOnce() -> io::Result<T>,
    note: impl FnOnce(&mut Disk, &T) -> io::Result<Step>,
    failed: impl FnOnce(&mut Disk) -> io::Result<()>,
) -> io::Result<T> {
    let mut disk = disk();
    let Some(d) = &mut *disk else {
        return work();
    };
    if let Some(e) = d.fails.as_mut().and_then(|f| f(kind)) {
        failed(d)?;
        return Err(e.into());
    }
    let done = work()?;
    let step = note(d, &done)?;
    d.steps.push(step);
    Ok(done)
}

pub fn create(path: &Path) -> io::Result<File> {
    step(
        Kind::Create,
        || real::create(path),
        |d, f| {
            let id = d.files;
            d.files += 1;
            d.ids.insert(f.metadata()?.ino(), id);
            Ok(Step::Create(path.into(), id))
        },
        |_| Ok(()),
    )
}

pub fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    step(
        Kind::Write,
        || real::write_at(f, buf, offset),
        |d, ()| Ok(Step::Write(d.id(f)?, offset, buf.into())),
        |d| {
            let half = &buf[..buf.len() / 2];
            real::write_at(f, half, offset)?;
            d.steps.push(Step::Write(d.id(f)?, offset, half.into()));
            Ok(())
        },
    )
}

pub fn set_len(f: &File, len: u64) -> io::Result<()> {
    step(
        Kind::SetLen,
        || real::set_len(f, len),
        |d, ()| Ok(Step::SetLen(d.id(f)?, len)),
        |_| Ok(()),
    )
}

pub fn sync(f: &File) -> io::Result<()> {
    step(
        Kind::Sync,
        || Ok(()), // There is no power cut, so there is nothing to wait for.
        |d, ()| Ok(Step::Sync(d.id(f)?)),
        |d| {
            let id = d.id(f)?;
            d.steps.push(Step::SyncFailed(id));
            Ok(())
        },
    )
}

pub fn sync_data(f: &File) -> io::Result<()> {
    sync(f)
}

pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    step(
        Kind::Rename,
        || real::rename(from, to),
        |_, ()| Ok(Step::Rename(from.into(), to.into())),
        |_| Ok(()),
    )
}

pub fn remove(path: &Path) -> io::Result<()> {
    step(
        Kind::Remove,
        || real::remove(path),
        |_, ()| Ok(Step::Remove(path.into())),
        |_| Ok(()),
    )
}

pub fn sync_dir(_: &Path) -> io::Result<()> {
    step(
        Kind::SyncDir,
        || Ok(()),
        |_, ()| Ok(Step::SyncDir),
        |_| Ok(()),
    )
}
