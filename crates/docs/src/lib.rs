//! Collections of JSON documents, with indexes that live in memory.
//!
//! The indexes are rebuilt when a database opens. That costs a little time then,
//! and in return they take no disk, slow no save down on it, and can't be wrong
//! after a crash.
//!
//! JavaScript owns the schemas, so it tells this side what a schema adds to old
//! documents: the value of a field they don't have ([`Docs::set_default`]), or a
//! whole new text ([`Docs::set_upgraded`]).

mod filter;
mod json;
mod query;

use std::{
    collections::{BTreeSet, HashMap},
    ops::{Bound, Range},
    sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

pub use query::{Condition, Found, Query, Test};
use scree_engine::{Engine, Files, Location, Result, WriteBatch};

type Bytes = Box<[u8]>;

/// Documents of one moment.
pub struct List {
    docs: Vec<(Bytes, Location)>,
    files: Files,
}

impl List {
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }
}

pub struct Docs {
    pub engine: Engine,
    // Shared with saves on their way, which must not keep the engine itself alive.
    state: Arc<RwLock<State>>,
    /// Of all keys and unique values that `build` came across.
    hashes: Mutex<Vec<u32>>,
}

type State = Vec<Collection>;

struct Collection {
    /// Keys are the collection's name, a slash and the document's id.
    prefix: Vec<u8>,
    indexes: Vec<Index>,
    /// What a document without the field has in it, sortable.
    defaults: HashMap<Bytes, Vec<u8>>,
    /// Old documents as they read now, by id, until they are saved again.
    upgraded: HashMap<Bytes, Arc<[u8]>>,
}

struct Index {
    field: Bytes,
    unique: bool,
    /// The sortable value, then the id.
    entries: BTreeSet<Bytes>,
}

/// A document without a field whose default isn't known yet.
#[derive(Debug, PartialEq)]
pub struct Need {
    pub field: String,
    pub sample: String,
}

#[derive(Debug, PartialEq)]
pub enum Built {
    Done,
    Need(Need),
    /// Two documents have the same value in a unique field.
    Twice {
        field: String,
        ids: [String; 2],
    },
}

/// What a save does to an index, or to what is known about an old document.
pub enum Change<'a> {
    Add(&'a str),
    Remove(&'a str),
    /// The document was saved in its new form.
    Saved,
}

impl Docs {
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            state: Arc::default(),
            hashes: Mutex::default(),
        }
    }

    fn state(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn state_mut(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the collection's number. `indexes` are field names as written in
    /// JSON, and whether no two documents may have the same value.
    pub fn add_collection(&self, name: &str, indexes: Vec<(String, bool)>) -> usize {
        let mut state = self.state_mut();
        state.push(Collection {
            prefix: format!("{name}/").into(),
            indexes: indexes
                .into_iter()
                .map(|(field, unique)| Index {
                    field: field.into_bytes().into(),
                    unique,
                    entries: BTreeSet::new(),
                })
                .collect(),
            defaults: HashMap::new(),
            upgraded: HashMap::new(),
        });
        state.len() - 1
    }

    /// `None` if the schema leaves the field out as well.
    pub fn set_default(&self, collection: usize, field: &str, value: Option<&str>) {
        let value = value.map_or(json::ABSENT.into(), |v| json::sortable(v.as_bytes()));
        let defaults = &mut self.state_mut()[collection].defaults;
        defaults.insert(field.as_bytes().into(), value);
    }

    pub fn set_upgraded(&self, collection: usize, id: &str, doc: &str) {
        let upgraded = &mut self.state_mut()[collection].upgraded;
        upgraded.insert(id.as_bytes().into(), doc.as_bytes().into());
    }

    /// The collection's documents as they are now, the one saved longest ago first.
    pub fn oldest_first(&self, collection: usize) -> List {
        let prefix = self.state()[collection].prefix.clone();
        let (mut docs, files) = self.engine.at_one_moment(|| self.engine.scan(&prefix));
        docs.sort_by_cached_key(|&(_, at)| files.age(at));
        List { docs, files }
    }

    /// Some of these documents, as a JSON list of what is on disk.
    pub fn read_list(&self, list: &List, range: Range<usize>) -> Result<String> {
        let files = &list.files;
        let mut json = vec![b'['];
        for (key, at) in &list.docs[range] {
            if json.len() > 1 {
                json.push(b',');
            }
            files.read(key, *at, |doc| json.extend_from_slice(doc))?;
        }
        json.push(b']');
        Ok(text(&json))
    }

    /// Fills the collection's indexes. Nothing may be saved meanwhile.
    pub fn build(&self, collection: usize) -> Result<Built> {
        let List { docs, files } = self.oldest_first(collection);
        let mut state = self.state_mut();
        let c = &mut state[collection];
        let mut reader = files.reader();
        let mut hashes: Vec<u32> = docs.iter().map(|(key, _)| filter::hash(&[key])).collect();
        if c.indexes.is_empty() {
            self.keep(hashes);
            return Ok(Built::Done);
        }
        // As `uniqueKey` in `scree.ts` writes them.
        let names: Vec<String> = (0..c.indexes.len())
            .map(|i| format!("{collection}\x1F{i}\x1F"))
            .collect();
        let mut entries: Vec<Vec<Bytes>> = c.indexes.iter().map(|_| vec![]).collect();
        let mut docs = docs.into_iter().peekable();
        while let Some((key, at)) = docs.next() {
            let next = docs.peek().map(|&(_, at)| at);
            let id = &key[c.prefix.len()..];
            let upgraded = c.upgraded.get(id);
            let need = reader.read(&key, at, next, |raw| {
                let doc = upgraded.map_or(raw, |d| d);
                for ((index, entries), name) in c.indexes.iter().zip(&mut entries).zip(&names) {
                    if index.unique
                        && let Some(value) = json::field(doc, &index.field)
                    {
                        hashes.push(filter::hash(&[name.as_bytes(), value]));
                    }
                    match query::value(doc, &index.field, &c.defaults) {
                        Ok(value) => entries.push([&value[..], id].concat().into()),
                        Err(need) => return Some(need),
                    }
                }
                None
            })?;
            if let Some(need) = need {
                return Ok(Built::Need(need));
            }
        }
        for (index, mut entries) in c.indexes.iter_mut().zip(entries) {
            entries.sort_unstable();
            index.entries = entries.into_iter().collect();
            if index.unique
                && let Some(ids) = index.first_twice()
            {
                return Ok(Built::Twice {
                    field: text(&index.field),
                    ids,
                });
            }
        }
        self.keep(hashes);
        Ok(Built::Done)
    }

    fn keep(&self, mut hashes: Vec<u32>) {
        let mut all = self.hashes.lock().unwrap_or_else(PoisonError::into_inner);
        all.append(&mut hashes);
    }

    /// Which names `build` came across, for `filter.ts`, and how many more fit in.
    pub fn take_filter(&self) -> (Vec<u32>, usize) {
        let mut all = self.hashes.lock().unwrap_or_else(PoisonError::into_inner);
        filter::fill(&std::mem::take(&mut *all))
    }

    /// The first document with this value in an indexed field.
    pub fn first(&self, collection: usize, index: usize, value: &str) -> Option<String> {
        let value = json::sortable(value.as_bytes());
        let state = self.state();
        let entries = &state[collection].indexes[index].entries;
        let entry = entries
            .range::<[u8], _>((Bound::Included(&value[..]), Bound::Unbounded))
            .next()?;
        entry.strip_prefix(&value[..]).map(text)
    }

    /// Saves documents and their index entries together. `changes` runs on the
    /// writer thread, and calls what it is given for each change.
    pub fn save(
        &self,
        batch: WriteBatch,
        changes: impl FnOnce(&mut dyn FnMut(usize, usize, &str, Change)) + Send + 'static,
        done: impl FnOnce(Result<u64>) + Send + 'static,
    ) {
        let state = self.state.clone();
        let applied = move || {
            let mut state = state.write().unwrap_or_else(PoisonError::into_inner);
            changes(&mut |collection, index, id, change| {
                let Some(c) = state.get_mut(collection) else {
                    return;
                };
                let entry = |value: &str| -> Bytes {
                    let mut entry = json::sortable(value.as_bytes());
                    entry.extend_from_slice(id.as_bytes());
                    entry.into()
                };
                match change {
                    Change::Add(value) => c.indexes[index].entries.insert(entry(value)),
                    Change::Remove(value) => c.indexes[index].entries.remove(&entry(value)),
                    Change::Saved => c.upgraded.remove(id.as_bytes()).is_some(),
                };
            });
        };
        self.engine.write_applied(batch, applied, done);
    }
}

impl Index {
    /// Entries for the same value are next to each other.
    fn first_twice(&self) -> Option<[String; 2]> {
        let mut last: Option<(&[u8], &[u8])> = None;
        for entry in &self.entries {
            let (value, id) = json::split(entry);
            if value > json::NULL {
                if let Some((v, other)) = last
                    && v == value
                {
                    return Some([text(other), text(id)]);
                }
                last = Some((value, id));
            }
        }
        None
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
