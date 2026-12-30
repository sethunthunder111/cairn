//! What JavaScript calls. Kept small: `packages/scree` gives it its shape.

use std::{sync::Arc, time::Duration};

use napi::{
    Status,
    bindgen_prelude::{Error, FnArgs, Function, Result},
    threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode},
};
use napi_derive::napi;
use scree_engine::{Durability, Engine, Options, WriteBatch};

/// Called on the JavaScript thread once for each `submit`, in order. Weak, so
/// that an open database doesn't keep the process running; `store.ts` does that
/// while a save isn't confirmed.
type Done = ThreadsafeFunction<Option<String>, (), FnArgs<(Option<String>,)>, Status, false, true>;

#[napi]
pub struct Native {
    engine: Option<Engine>,
    done: Arc<Done>,
}

fn error(e: scree_engine::Error) -> Error {
    Error::from_reason(e.to_string())
}

#[napi]
impl Native {
    #[napi(constructor)]
    pub fn new(
        path: String,
        durability: String,
        done: Function<FnArgs<(Option<String>,)>, ()>,
    ) -> Result<Self> {
        let durability = match durability.as_str() {
            "strict" => Durability::Strict,
            "batch" => Durability::Batch,
            "relaxed" => Durability::Relaxed(Duration::from_secs(1)),
            _ => return Err(Error::from_reason("durability is strict, batch or relaxed")),
        };
        let options = Options {
            durability,
            ..Options::default()
        };
        let done = done
            .build_threadsafe_function::<Option<String>>()
            .weak::<true>()
            .build_callback(|c| Ok(FnArgs::from((c.value,))))?;
        Ok(Self {
            engine: Some(Engine::open(path, options).map_err(error)?),
            done: Arc::new(done),
        })
    }

    fn engine(&self) -> Result<&Engine> {
        self.engine
            .as_ref()
            .ok_or_else(|| Error::from_reason("the database is closed"))
    }

    /// Queues saves packed in one string, because one large call is far cheaper
    /// than many small ones. JSON has no bare control characters, so they can
    /// separate its parts:
    ///
    /// - put: `+` key 0x1F value 0x1E
    /// - delete: `-` key 0x1E
    /// - end of a save: 0x1D
    #[napi]
    pub fn submit(&self, packed: String) -> Result<()> {
        let mut batch = WriteBatch::with_capacity(packed.len() + packed.len() / 4);
        let mut rest = packed.as_str();
        let bad = || Error::from_reason("the saves are packed wrong");
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix('\x1D') {
                batch.end_save();
                rest = after;
                continue;
            }
            let (change, after) = rest.split_once('\x1E').ok_or_else(bad)?;
            if let Some(put) = change.strip_prefix('+') {
                let (key, value) = put.split_once('\x1F').ok_or_else(bad)?;
                batch.put(key, value);
            } else {
                batch.delete(change.strip_prefix('-').ok_or_else(bad)?);
            }
            rest = after;
        }
        let done = self.done.clone();
        self.engine()?.write_with(batch, move |r| {
            done.call(
                r.err().map(|e| e.to_string()),
                ThreadsafeFunctionCallMode::Blocking,
            );
        });
        Ok(())
    }

    #[napi]
    pub fn get(&self, key: String) -> Result<Option<String>> {
        self.engine()?
            // Only strings go in, but the file could have been written by other code.
            .get_with(key, |v| String::from_utf8_lossy(v).into_owned())
            .map_err(error)
    }

    #[napi]
    pub fn count(&self) -> Result<u32> {
        Ok(self.engine()?.len() as u32)
    }

    #[napi]
    pub fn close(&mut self) {
        self.engine = None;
    }

    /// For the benchmark: the cost of a call that does nothing.
    #[napi]
    pub fn nothing(&self) {}

    /// For the benchmark: the cost of a key going in and a document coming out.
    #[napi]
    pub fn echo(&self, _key: String, value: String) -> String {
        value
    }
}
