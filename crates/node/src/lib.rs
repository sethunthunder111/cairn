//! What JavaScript calls. Kept small: `packages/scree` gives it its shape.

use std::{cell::RefCell, mem::ManuallyDrop, sync::Arc, time::Duration};

use napi::{
    Env, JsString, Status,
    bindgen_prelude::{Error, FnArgs, Function, Result},
    threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode},
};
use napi_derive::napi;
use scree_engine::{Durability, Engine, Options, WriteBatch};

/// Called on the JavaScript thread once for each `submit`, in order. Weak, so
/// that an open database doesn't keep the process running; `store.ts` does that
/// while a save isn't confirmed.
type Done = ThreadsafeFunction<Option<String>, (), FnArgs<(Option<String>,)>, Status, false, true>;

struct Open {
    engine: Engine,
    done: Arc<Done>,
}

thread_local! {
    /// JavaScript names a database by its place in here. A class would be the
    /// usual way, but unwrapping its object makes every read about 4% slower.
    /// Places aren't used again, so an old number can't reach a newer database.
    ///
    /// Never dropped with the thread: Windows has already killed the writers by
    /// then, and waiting for them would crash the exit. `open` has it closed earlier.
    static OPEN: ManuallyDrop<RefCell<Vec<Option<Open>>>> =
        const { ManuallyDrop::new(RefCell::new(vec![])) };
}

fn with<R>(db: u32, f: impl FnOnce(&Open) -> Result<R>) -> Result<R> {
    OPEN.with(|all| match all.borrow().get(db as usize) {
        Some(Some(open)) => f(open),
        _ => Err(Error::from_reason("the database is closed")),
    })
}

fn error(e: scree_engine::Error) -> Error {
    Error::from_reason(e.to_string())
}

#[napi]
pub fn open(
    env: &Env,
    path: String,
    durability: String,
    done: Function<FnArgs<(Option<String>,)>, ()>,
) -> Result<u32> {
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
    let open = Open {
        engine: Engine::open(path, options).map_err(error)?,
        done: Arc::new(done),
    };
    let db = OPEN.with(|all| {
        let mut all = all.borrow_mut();
        all.push(Some(open));
        all.len() as u32 - 1
    });
    // For an app or a worker that ends without closing it.
    env.add_env_cleanup_hook(db, close)?;
    Ok(db)
}

/// Queues saves packed in one string, because one large call is far cheaper
/// than many small ones. JSON has no bare control characters, so they can
/// separate its parts:
///
/// - put: `+` key 0x1F value 0x1E
/// - delete: `-` key 0x1E
/// - end of a save: 0x1D
#[napi]
pub fn submit(db: u32, packed: String) -> Result<()> {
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
    with(db, |open| {
        let done = open.done.clone();
        open.engine.write_with(batch, move |r| {
            done.call(
                r.err().map(|e| e.to_string()),
                ThreadsafeFunctionCallMode::Blocking,
            );
        });
        Ok(())
    })
}

#[napi]
pub fn get(env: &Env, db: u32, key: String) -> Result<Option<JsString<'_>>> {
    with(db, |open| {
        // JavaScript's copy is made straight from the record. Only strings go in,
        // but the file could have been written by other code.
        let text = |v: &[u8]| env.create_string(String::from_utf8_lossy(v));
        open.engine.get_with(key, text).map_err(error)?.transpose()
    })
}

#[napi]
pub fn count(db: u32) -> Result<u32> {
    with(db, |open| Ok(open.engine.len() as u32))
}

#[napi]
pub fn close(db: u32) {
    let open = OPEN.with(|all| all.borrow_mut().get_mut(db as usize)?.take());
    drop(open); // Waits for the last saves, so not while the list is borrowed.
}

/// For the benchmark: the cost of a key going in and a document coming out.
#[napi]
pub fn echo(env: &Env, _db: u32, _key: String, value: String) -> Result<JsString<'_>> {
    env.create_string(value)
}
