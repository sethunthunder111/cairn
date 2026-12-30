use std::{fmt, io, path::PathBuf, sync::Arc};

pub type Result<T> = std::result::Result<T, Error>;

/// Cloneable, because one failed disk flush can fail many saves at once.
#[derive(Debug, Clone)]
pub enum Error {
    /// Another process has the folder open.
    Locked(PathBuf),
    /// The log ends in a save that was cut short. No confirmed save is affected.
    /// Open with [`Recovery::TrimTail`](crate::Recovery::TrimTail) to drop it.
    UnfinishedTail {
        file: PathBuf,
        offset: u64,
        bytes: u64,
    },
    /// Data that had been saved is damaged. Never repaired automatically.
    Corrupt {
        file: PathBuf,
        offset: u64,
        reason: &'static str,
    },
    /// The files were written by a different version of the format.
    Version {
        file: PathBuf,
        found: u32,
    },
    /// The batch is empty, or a key or value is too large.
    Invalid(&'static str),
    /// The disk is full. Nothing from this save was kept, and later saves may work.
    Full,
    /// A disk write or flush failed, so the engine stopped accepting saves. Reopen it.
    Stopped(Arc<io::Error>),
    /// The engine is closed.
    Closed,
    Io(Arc<io::Error>),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(Arc::new(e))
    }
}

impl std::error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Locked(p) => write!(f, "{} is open in another process", p.display()),
            Error::UnfinishedTail {
                file,
                offset,
                bytes,
            } => write!(
                f,
                "{} ends in a save that was cut short ({bytes} bytes at offset {offset}). \
                 No confirmed save is affected. Open with Recovery::TrimTail to drop it",
                file.display()
            ),
            Error::Corrupt {
                file,
                offset,
                reason,
            } => write!(
                f,
                "{} is damaged at offset {offset}: {reason}",
                file.display()
            ),
            Error::Version { file, found } => write!(
                f,
                "{} uses format version {found}, this build reads version {}",
                file.display(),
                crate::record::FORMAT_VERSION
            ),
            Error::Invalid(why) => f.write_str(why),
            Error::Full => f.write_str("the disk is full, so this save was not kept"),
            Error::Stopped(e) => write!(f, "a disk write failed and saving has stopped: {e}"),
            Error::Closed => f.write_str("the engine is closed"),
            Error::Io(e) => e.fmt(f),
        }
    }
}
