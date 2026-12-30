//! Everything that changes the disk goes through here, so that a test can put a
//! made-up disk in between (see `simulate.rs`).

#[cfg(not(feature = "simulate"))]
pub use real::*;

#[cfg(feature = "simulate")]
pub use crate::simulate::{create, remove, rename, set_len, sync, sync_data, sync_dir, write_at};

#[cfg_attr(feature = "simulate", allow(dead_code))]
pub mod real {
    use std::{
        fs::{self, File},
        io,
        path::Path,
    };

    /// Makes an empty file, in place of one that has this name.
    pub fn create(path: &Path) -> io::Result<File> {
        File::create(path)
    }

    pub fn set_len(f: &File, len: u64) -> io::Result<()> {
        f.set_len(len)
    }

    /// Returns once what was written to the file survives a power cut.
    pub fn sync_data(f: &File) -> io::Result<()> {
        f.sync_data()
    }

    /// The same, and everything the system knows about the file.
    pub fn sync(f: &File) -> io::Result<()> {
        f.sync_all()
    }

    pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    pub fn remove(path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    /// Makes creations, renames and removals in `dir` survive a power cut.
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
    pub fn write_at(f: &File, buf: &[u8], offset: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(f, buf, offset)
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
}
