use crate::{
    Error, Result,
    record::{HEADER, MAX_KEY, MAX_VALUE},
};

type Op = (Box<[u8]>, Option<Box<[u8]>>);

/// Changes that are saved together: after a crash you have all of them or none.
/// Later changes to the same key win.
#[derive(Debug, Clone, Default)]
pub struct WriteBatch {
    pub(crate) ops: Vec<Op>,
    bytes: usize,
}

/// Offsets inside a segment are 32-bit, so a batch has to stay well under 4 GB.
pub const MAX_BATCH: usize = MAX_VALUE + (1 << 20);

impl WriteBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> &mut Self {
        let (key, value) = (
            key.into().into_boxed_slice(),
            value.into().into_boxed_slice(),
        );
        self.bytes += HEADER + key.len() + value.len();
        self.ops.push((key, Some(value)));
        self
    }

    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> &mut Self {
        let key = key.into().into_boxed_slice();
        self.bytes += HEADER + key.len();
        self.ops.push((key, None));
        self
    }

    /// Bytes this batch takes on disk.
    pub(crate) fn size(&self) -> usize {
        self.bytes
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.ops.is_empty() {
            return Err(Error::Invalid("the batch is empty"));
        }
        for (k, v) in &self.ops {
            if k.len() > MAX_KEY {
                return Err(Error::Invalid("the key is longer than 65,535 bytes"));
            }
            if v.as_ref().is_some_and(|v| v.len() > MAX_VALUE) {
                return Err(Error::Invalid("the value is larger than 1 GiB"));
            }
        }
        if self.bytes > MAX_BATCH {
            return Err(Error::Invalid("the batch is larger than 1 GiB"));
        }
        Ok(())
    }
}
