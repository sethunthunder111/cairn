//! What JavaScript calls. Kept small: `packages/scree` gives it its shape.

use std::{cell::RefCell, mem::ManuallyDrop, sync::Arc, time::Duration};

use napi::{
    Env, JsString, Status, Task,
    bindgen_prelude::{AsyncTask, Error, FnArgs, Function, Result, Uint32Array},
    threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode},
};
use napi_derive::napi;
use scree_docs::{Built, Change, Condition, Docs, Found, List, Need, Query, Test};
use scree_engine::{Durability, Engine, Options, WriteBatch};

/// Called on the JavaScript thread once for each `submit`, in order. Weak, so
/// that an open database doesn't keep the process running; `store.ts` does that
/// while a save isn't confirmed.
type Done = ThreadsafeFunction<Option<String>, (), FnArgs<(Option<String>,)>, Status, false, true>;

pub struct Open {
    /// Work on other threads keeps it a little longer. `close` in JavaScript waits
    /// for that work, so that the folder is free once it returns.
    docs: Arc<Docs>,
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
        _ => Err(Error::from_reason("closed\x1Fthe database is closed")),
    })
}

fn docs(db: u32) -> Result<Arc<Docs>> {
    with(db, |open| Ok(open.docs.clone()))
}

/// The code that `ScreeError` gets, then what happened.
fn explain(e: &scree_engine::Error) -> String {
    use scree_engine::Error::*;
    let code = match e {
        Locked(_) => "locked",
        UnfinishedTail { .. } | Corrupt { .. } | Version { .. } => "corrupt",
        Invalid(_) => "invalid",
        Full => "full",
        Closed => "closed",
        Stopped(_) | Io(_) => "disk",
    };
    format!("{code}\x1F{e}")
}

fn error(e: scree_engine::Error) -> Error {
    Error::from_reason(explain(&e))
}

/// Work that takes longer the more there is runs on another thread, and
/// JavaScript gets a promise.
pub struct Work<T>(Option<Box<dyn FnOnce() -> Result<T> + Send>>);

fn work<T>(f: impl FnOnce() -> Result<T> + Send + 'static) -> AsyncTask<Work<T>>
where
    Work<T>: Task,
{
    AsyncTask::new(Work(Some(Box::new(f))))
}

impl<T> Work<T> {
    fn run(&mut self) -> Result<T> {
        let f = self.0.take();
        f.map_or_else(|| Err(Error::from_reason("already done")), |f| f())
    }
}

/// For results that JavaScript gets as they are.
macro_rules! plain_result {
    ($($t:ty),*) => {$(
        impl Task for Work<$t> {
            type Output = $t;
            type JsValue = $t;

            fn compute(&mut self) -> Result<$t> {
                self.run()
            }

            fn resolve(&mut self, _: Env, done: $t) -> Result<$t> {
                Ok(done)
            }
        }
    )*};
}
plain_result!(String, Problem, FoundDocs, Listed, FilterOf);

/// The documents of a collection, by key and place on disk. JavaScript only holds it.
#[napi]
pub struct Listed(Arc<List>);

/// Opening reads the whole log.
#[napi(ts_return_type = "Promise<number>")]
pub fn open(
    path: String,
    durability: String,
    done: Function<FnArgs<(Option<String>,)>, ()>,
) -> Result<AsyncTask<Work<Open>>> {
    let durability = match durability.as_str() {
        "strict" => Durability::Strict,
        "batch" => Durability::Batch,
        "relaxed" => Durability::Relaxed(Duration::from_millis(200)),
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
    Ok(work(move || {
        Ok(Open {
            docs: Arc::new(Docs::new(Engine::open(path, options).map_err(error)?)),
            done: Arc::new(done),
        })
    }))
}

impl Task for Work<Open> {
    type Output = Open;
    type JsValue = u32;

    fn compute(&mut self) -> Result<Open> {
        self.run()
    }

    fn resolve(&mut self, env: Env, open: Open) -> Result<u32> {
        let db = OPEN.with(|all| {
            let mut all = all.borrow_mut();
            all.push(Some(open));
            all.len() as u32 - 1
        });
        // For an app or a worker that ends without closing it.
        env.add_env_cleanup_hook(db, close)?;
        Ok(db)
    }
}

#[napi(object)]
pub struct IndexOf {
    pub field: String,
    pub unique: bool,
}

/// Returns the collection's number. It can be used once `build` finds no problem.
#[napi]
pub fn add_collection(db: u32, name: String, indexes: Vec<IndexOf>) -> Result<u32> {
    let indexes = indexes.into_iter().map(|i| (i.field, i.unique)).collect();
    Ok(docs(db)?.add_collection(&name, indexes) as u32)
}

#[napi]
pub fn set_default(db: u32, collection: u32, field: String, value: Option<String>) -> Result<()> {
    docs(db)?.set_default(collection as usize, &field, value.as_deref());
    Ok(())
}

#[napi]
pub fn set_upgraded(db: u32, collection: u32, id: String, doc: String) -> Result<()> {
    docs(db)?.set_upgraded(collection as usize, &id, &doc);
    Ok(())
}

/// Every document of the collection, the one saved longest ago first.
#[napi(ts_return_type = "Promise<object>")]
pub fn list(db: u32, collection: u32) -> Result<AsyncTask<Work<Listed>>> {
    let docs = docs(db)?;
    Ok(work(move || {
        Ok(Listed(Arc::new(docs.oldest_first(collection as usize))))
    }))
}

/// Part of the list as JSON, as it is on disk. Empty past the end.
#[napi(ts_return_type = "Promise<string>")]
pub fn read_list(db: u32, list: &Listed, from: u32, count: u32) -> Result<AsyncTask<Work<String>>> {
    let (docs, list) = (docs(db)?, list.0.clone());
    Ok(work(move || {
        let from = (from as usize).min(list.len());
        let to = (from + count as usize).min(list.len());
        docs.read_list(&list, from..to).map_err(error)
    }))
}

/// What JavaScript has to sort out: the default of `field`, which `sample` doesn't
/// have, or two documents with the same value in a unique field.
#[napi(object)]
#[derive(Default)]
pub struct Problem {
    pub field: Option<String>,
    pub sample: Option<String>,
    pub ids: Option<Vec<String>>,
}

#[napi(ts_return_type = "Promise<Problem>")]
pub fn build(db: u32, collection: u32) -> Result<AsyncTask<Work<Problem>>> {
    let docs = docs(db)?;
    Ok(work(move || {
        Ok(match docs.build(collection as usize).map_err(error)? {
            Built::Done => Problem::default(),
            Built::Need(need) => Problem {
                field: Some(need.field),
                sample: Some(need.sample),
                ids: None,
            },
            Built::Twice { field, ids } => Problem {
                field: Some(field),
                sample: None,
                ids: Some(ids.into()),
            },
        })
    }))
}

#[napi(object)]
pub struct FilterOf {
    pub words: Uint32Array,
    pub room: u32,
}

/// What `build` came across, for `filter.ts`.
#[napi(ts_return_type = "Promise<FilterOf>")]
pub fn take_filter(db: u32) -> Result<AsyncTask<Work<FilterOf>>> {
    let docs = docs(db)?;
    Ok(work(move || {
        let (words, room) = docs.take_filter();
        Ok(FilterOf {
            words: words.into(),
            room: room as u32,
        })
    }))
}

/// The id of the first document with this value in an indexed field.
#[napi]
pub fn first(db: u32, collection: u32, index: u32, value: String) -> Result<Option<String>> {
    with(db, |open| {
        Ok(open.docs.first(collection as usize, index as usize, &value))
    })
}

#[napi(object)]
pub struct ConditionOf {
    pub field: String,
    pub test: String,
    /// JSON. Only `in` takes a number of them other than one.
    pub values: Vec<String>,
}

fn condition(c: ConditionOf) -> Result<Condition> {
    let wrong = || Error::from_reason("invalid\x1Fthere is no such test");
    let one = |values: Vec<String>| values.into_iter().next().ok_or_else(wrong);
    Ok(Condition {
        field: c.field,
        test: match c.test.as_str() {
            "$in" => Test::In(c.values),
            "$ne" => Test::Not(one(c.values)?),
            "$gt" => Test::More(one(c.values)?),
            "$gte" => Test::AtLeast(one(c.values)?),
            "$lt" => Test::Less(one(c.values)?),
            "$lte" => Test::AtMost(one(c.values)?),
            "$exists" => Test::Exists(one(c.values)? == "true"),
            _ => return Err(wrong()),
        },
    })
}

#[napi(object)]
pub struct QueryOf {
    pub collection: u32,
    pub conditions: Vec<ConditionOf>,
    pub sort: Option<String>,
    pub down: bool,
    pub limit: Option<u32>,
    pub count: bool,
}

#[napi(object)]
#[derive(Default)]
pub struct FoundDocs {
    /// Set if a default is needed first (see `Problem`).
    pub problem: Option<Problem>,
    pub pages: Vec<String>,
    pub count: u32,
    pub index: Option<u32>,
    pub read: u32,
}

impl TryFrom<QueryOf> for Query {
    type Error = Error;

    fn try_from(q: QueryOf) -> Result<Self> {
        Ok(Self {
            collection: q.collection as usize,
            conditions: q
                .conditions
                .into_iter()
                .map(condition)
                .collect::<Result<_>>()?,
            sort: q.sort.map(|field| (field, q.down)),
            limit: q.limit.map(|n| n as usize),
            count: q.count,
        })
    }
}

impl From<std::result::Result<Found, Need>> for FoundDocs {
    fn from(found: std::result::Result<Found, Need>) -> Self {
        match found {
            Ok(found) => Self {
                problem: None,
                pages: found.pages,
                count: found.count as u32,
                index: found.index.map(|i| i as u32),
                read: found.read as u32,
            },
            Err(need) => Self {
                problem: Some(Problem {
                    field: Some(need.field),
                    sample: Some(need.sample),
                    ids: None,
                }),
                ..Self::default()
            },
        }
    }
}

#[napi(ts_return_type = "Promise<FoundDocs>")]
pub fn find(db: u32, query: QueryOf) -> Result<AsyncTask<Work<FoundDocs>>> {
    let (docs, query) = (docs(db)?, Query::try_from(query)?);
    Ok(work(move || Ok(docs.find(&query).map_err(error)?.into())))
}

/// The answer at once, or nothing if `find` should work it out on another thread.
/// Going there and back takes longer than reading a few documents.
#[napi]
pub fn find_now(db: u32, query: QueryOf) -> Result<Option<FoundDocs>> {
    let query = query.try_into()?;
    with(db, |open| {
        let found = open.docs.find_now(&query).map_err(error)?;
        Ok(found.map(FoundDocs::from))
    })
}

/// Whether one document passes all of the conditions.
#[napi]
pub fn matches(doc: String, conditions: Vec<ConditionOf>) -> Result<bool> {
    let conditions = conditions
        .into_iter()
        .map(condition)
        .collect::<Result<Vec<_>>>()?;
    Ok(Docs::matches(&doc, &conditions))
}

/// Queues saves packed in one string, because one large call is far cheaper
/// than many small ones. JSON has no bare control characters, so they can
/// separate its parts:
///
/// - put: `+` key 0x1F value 0x1E
/// - delete: `-` key 0x1E
/// - end of a save: 0x1D
///
/// `changes` is what the saves do to the indexes:
///
/// - add: `+` collection 0x1F index 0x1F id 0x1F value 0x1E
/// - remove: the same with `-`
/// - an old document was saved in its new form: `~` collection 0x1F id 0x1E
#[napi]
pub fn submit(db: u32, packed: String, changes: String) -> Result<()> {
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
        open.docs.save(
            batch,
            move |apply| {
                for change in changes.split_terminator('\x1E') {
                    let _ = index_change(change, apply);
                }
            },
            move |r| {
                done.call(
                    r.err().map(|e| explain(&e)),
                    ThreadsafeFunctionCallMode::Blocking,
                );
            },
        );
        Ok(())
    })
}

/// `None` if it is packed wrong, which only a mistake in `scree.ts` could do.
fn index_change(change: &str, apply: &mut dyn FnMut(usize, usize, &str, Change)) -> Option<()> {
    let (kind, rest) = change.split_at_checked(1)?;
    let mut parts = rest.splitn(4, '\x1F');
    let collection = parts.next()?.parse().ok()?;
    if kind == "~" {
        apply(collection, 0, parts.next()?, Change::Saved);
        return Some(());
    }
    let (index, id, value) = (parts.next()?.parse().ok()?, parts.next()?, parts.next()?);
    let change = match kind {
        "+" => Change::Add(value),
        _ => Change::Remove(value),
    };
    apply(collection, index, id, change);
    Some(())
}

#[napi]
pub fn get(env: &Env, db: u32, key: String) -> Result<Option<JsString<'_>>> {
    with(db, |open| {
        // JavaScript's copy is made straight from the record. Only strings go in,
        // but the file could have been written by other code.
        let text = |v: &[u8]| env.create_string(String::from_utf8_lossy(v));
        open.docs
            .engine
            .get_with(key, text)
            .map_err(error)?
            .transpose()
    })
}

#[napi]
pub fn count(db: u32) -> Result<u32> {
    with(db, |open| Ok(open.docs.engine.len() as u32))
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
