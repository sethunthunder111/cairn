use crate::{
    Error, Result,
    record::{self, HEADER, MAX_KEY, MAX_VALUE},
};

/// One save, or several that are queued together.
///
/// Changes in one save are kept together: after a crash you have all of them or
/// none, and later changes to the same key win. [`end_save`](Self::end_save) starts
/// another save, which is whole or missing on its own.
///
/// The records are built here, in the form they have on disk, so the writer
/// only has to number and checksum them.
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    pub(crate) buf: Vec<u8>,
    /// Where the newest record starts, if it belongs to the current save.
    open: Option<usize>,
    pub(crate) saves: u64,
    invalid: Option<&'static str>,
}

/// Offsets inside a segment are 32-bit, so a batch has to stay well under 4 GB.
pub const MAX_BATCH: usize = MAX_VALUE + (1 << 20);

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Room for this many bytes of keys, values and 24 bytes for each change.
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            ..Self::default()
        }
    }

    pub fn put(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> &mut Self {
        self.add(key.as_ref(), Some(value.as_ref()))
    }

    pub fn delete(&mut self, key: impl AsRef<[u8]>) -> &mut Self {
        self.add(key.as_ref(), None)
    }

    /// Ends this save. What follows is a save of its own.
    pub fn end_save(&mut self) -> &mut Self {
        self.open = None;
        self
    }

    fn add(&mut self, key: &[u8], value: Option<&[u8]>) -> &mut Self {
        if key.len() > MAX_KEY {
            self.invalid = Some("the key is longer than 65,535 bytes");
        } else if value.is_some_and(|v| v.len() > MAX_VALUE) {
            self.invalid = Some("the value is larger than 1 GiB");
        } else if self.buf.len() + HEADER + key.len() + value.map_or(0, <[u8]>::len) > MAX_BATCH {
            self.invalid = Some("the batch is larger than 1 GiB");
        }
        if self.invalid.is_some() {
            return self;
        }
        match self.open {
            Some(at) => record::set_last(&mut self.buf[at..], false),
            None => self.saves += 1,
        }
        self.open = Some(self.buf.len());
        record::draft(&mut self.buf, key, value);
        self
    }

    pub(crate) fn check(&self) -> Result<()> {
        match self.invalid {
            Some(why) => Err(Error::Invalid(why)),
            None if self.saves == 0 => Err(Error::Invalid("the batch is empty")),
            None => Ok(()),
        }
    }
}
