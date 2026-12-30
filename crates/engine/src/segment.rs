//! Segment files: creating, listing and reading them at an offset.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::record;

pub fn path(dir: &Path, id: u32) -> PathBuf {
    dir.join(format!("{id:010}.log"))
}

pub fn pack_path(dir: &Path, (first, last): (u32, u32)) -> PathBuf {
    dir.join(format!("{first:010}-{last:010}.pack"))
}

/// The name a file has until it is whole.
pub fn unfinished(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".new");
    name.into()
}

/// The segments that each file stands for, in order. Of two that start with the
/// same segment, the one that holds more comes first.
pub fn list(dir: &Path) -> io::Result<Vec<Listed>> {
    let mut files = vec![];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some((ids, pack)) = entry.file_name().to_str().and_then(ids) {
            files.push(Listed {
                path: entry.path(),
                ids,
                pack,
            });
        }
    }
    files.sort_unstable_by_key(|f| (f.ids.0, std::cmp::Reverse(f.ids.1), !f.pack));
    Ok(files)
}

pub struct Listed {
    pub path: PathBuf,
    pub ids: (u32, u32),
    pub pack: bool,
}

/// Removes files left by a creation that never finished.
pub fn remove_unfinished(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && name.strip_suffix(".new").is_some_and(|n| ids(n).is_some())
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The segments in a file with this name, and whether it is a pack.
fn ids(name: &str) -> Option<((u32, u32), bool)> {
    let id = |s: &str| {
        let digits = s.len() == 10 && s.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| s.parse().ok()).flatten()
    };
    if let Some(stem) = name.strip_suffix(".log") {
        let id = id(stem)?;
        return Some(((id, id), false));
    }
    let (first, last) = name.strip_suffix(".pack")?.split_once('-')?;
    Some(((id(first)?, id(last)?), true))
}

/// How large segment `id` gets. The first ones are small, so a small database
/// doesn't reserve much disk.
pub fn target(id: u32, max: u64) -> u64 {
    let steps = 2 * (id - 1).min(16);
    (FIRST << steps).min(max)
}

const FIRST: u64 = 1 << 20;

/// Makes a file full of zeros that `start` can turn into a segment.
///
/// Flushing a save is about twice as fast when it overwrites bytes the file
/// already has, because the disk's own records about the file don't change.
pub fn prepare(dir: &Path, id: u32, bytes: u64, stop: &AtomicBool) -> io::Result<File> {
    let path = unfinished(&path(dir, id));
    let mut f = File::create(&path)?;
    let zeros = vec![0; 1 << 20];
    let mut left = bytes as usize;
    while left > 0 && !stop.load(Ordering::Relaxed) {
        let n = left.min(zeros.len());
        if let Err(e) = f.write_all(&zeros[..n]) {
            drop(f);
            fs::remove_file(&path).ok(); // Give the space back.
            return Err(e);
        }
        left -= n;
    }
    f.sync_all()?;
    Ok(f)
}

/// Writes the header while the file has another name and then renames it, so a
/// segment either exists with a whole header or not at all.
pub fn start(dir: &Path, id: u32, first_lsn: u64, prepared: File) -> io::Result<File> {
    write_at(&prepared, &record::encode_segment_header(id, first_lsn), 0)?;
    prepared.sync_all()?;
    drop(prepared); // Windows can't rename an open file in every setup.
    let done = path(dir, id);
    fs::rename(unfinished(&done), &done)?;
    sync_dir(dir)?;
    open(&done)
}

pub fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

/// Makes file creations and renames in `dir` survive a power cut.
#[cfg(unix)]
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Windows has no way to flush a folder; NTFS journals these changes itself.
#[cfg(not(unix))]
pub fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn read_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, offset)
}

#[cfg(unix)]
pub fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, offset)
}

#[cfg(windows)]
pub fn read_at(f: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn write_at(f: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_write(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
