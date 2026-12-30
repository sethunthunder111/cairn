//! Finding documents by what is in them.
//!
//! What to look at is decided at one moment, in memory. Then the documents are read
//! as they were at that moment, while saves go on.

use std::{
    collections::HashMap,
    ops::Bound,
    sync::Arc,
    time::{Duration, Instant},
};

use scree_engine::{Location, Result};

use crate::{Bytes, Collection, Docs, Need, json, text};

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub collection: usize,
    /// All of them have to hold.
    pub conditions: Vec<Condition>,
    /// The field, and whether the largest comes first. Without it, by id.
    pub sort: Option<(String, bool)>,
    pub limit: Option<usize>,
    /// Only the number of documents is wanted.
    pub count: bool,
}

/// Names and values are written as in JSON.
#[derive(Debug, Clone)]
pub struct Condition {
    pub field: String,
    pub test: Test,
}

#[derive(Debug, Clone)]
pub enum Test {
    In(Vec<String>),
    Not(String),
    More(String),
    AtLeast(String),
    Less(String),
    AtMost(String),
    Exists(bool),
}

#[derive(Debug, Default)]
pub struct Found {
    /// JSON lists of documents, each short enough to parse quickly.
    pub pages: Vec<String>,
    pub count: usize,
    /// The index that was used, by its number.
    pub index: Option<usize>,
    /// How many documents were read.
    pub read: usize,
}

const PAGE_BYTES: usize = 64 << 10;
const PAGE_DOCS: usize = 200;

// What `find_now` may do, because everything else in the app waits for it: look at
// so many documents, of so many bytes, and start no other read after this time. The
// last one is for a slow disk, where a single read can take longer than all that.
const NOW_DOCS: usize = 100;
const NOW_BYTES: usize = 128 << 10;
const NOW_TIME: Duration = Duration::from_micros(500);

type Defaults = HashMap<Bytes, Vec<u8>>;

/// The sortable value of a field, with the schema's default if it isn't there.
pub fn value(doc: &[u8], field: &[u8], defaults: &Defaults) -> std::result::Result<Vec<u8>, Need> {
    match json::field(doc, field) {
        Some(v) => Ok(json::sortable(v)),
        None => defaults.get(field).cloned().ok_or_else(|| Need {
            field: text(field),
            sample: text(doc),
        }),
    }
}

/// From the first up to, but not including, the second.
type Range = (Vec<u8>, Vec<u8>);

/// A condition, said in sortable values.
struct Rule {
    field: Bytes,
    /// In order, and apart from each other.
    ranges: Vec<Range>,
    /// The value has to be in none of them instead of in one.
    outside: bool,
}

impl Rule {
    fn new(c: &Condition) -> Self {
        let point = |v: &[u8]| (v.to_vec(), json::after(v));
        let sortable = |v: &String| json::sortable(v.as_bytes());
        let (mut ranges, outside) = match &c.test {
            Test::In(vs) => (vs.iter().map(|v| point(&sortable(v))).collect(), false),
            Test::Not(v) => (vec![point(&sortable(v))], true),
            Test::Exists(yes) => (vec![point(json::ABSENT)], *yes),
            Test::More(v) | Test::AtLeast(v) | Test::Less(v) | Test::AtMost(v) => {
                let v = sortable(v);
                // Only values of one kind compare: no text is more than a number.
                let (first, end) = json::kind(&v);
                let range = match &c.test {
                    Test::More(_) => (json::after(&v), end),
                    Test::AtLeast(_) => (v, end),
                    Test::Less(_) => (first, v),
                    _ => (first, json::after(&v)),
                };
                (vec![range], false)
            }
        };
        ranges.retain(|(from, to)| from < to);
        ranges.sort_unstable();
        ranges.dedup();
        Self {
            field: c.field.as_bytes().into(),
            ranges,
            outside,
        }
    }

    fn holds(&self, value: &[u8]) -> bool {
        let inside = |(from, to): &Range| from[..] <= *value && *value < to[..];
        self.ranges.iter().any(inside) != self.outside
    }
}

struct Candidate {
    id: Bytes,
    at: Location,
    upgraded: Option<Arc<[u8]>>,
}

/// Which entries of an index to walk through.
struct Walk {
    index: usize,
    ranges: Vec<Range>,
    /// The entries come in the order that was asked for.
    ordered: bool,
    /// Every entry is an answer: there is nothing left to test in the document.
    exact: bool,
}

impl Walk {
    fn plan(c: &Collection, rules: &[Rule], q: &Query) -> Option<Self> {
        let sort = q.sort.as_ref().map(|(field, _)| field.as_bytes());
        let indexes = || c.indexes.iter().enumerate();
        fn on<'a>(rules: &'a [Rule], field: &'a [u8]) -> impl Iterator<Item = &'a Rule> {
            rules
                .iter()
                .filter(move |r| *r.field == *field && !r.outside)
        }
        let narrow = |field: &[u8], few: bool| {
            on(rules, field)
                .any(|r| !few || r.ranges.iter().all(|(from, to)| json::after(from) == *to))
        };
        // Exact values leave the fewest documents. After that, not having to sort
        // is worth more than a range, if only the first few are wanted.
        let (index, by) = indexes()
            .find(|(_, i)| narrow(&i.field, true))
            .or_else(|| indexes().find(|(_, i)| q.limit.is_some() && Some(&*i.field) == sort))
            .or_else(|| indexes().find(|(_, i)| narrow(&i.field, false)))?;
        let mut ranges = vec![(vec![], vec![255])];
        for r in on(rules, &by.field) {
            ranges = overlap(&ranges, &r.ranges);
        }
        let one_value = matches!(&ranges[..], [(from, to)] if json::after(from) == *to);
        Some(Self {
            index,
            ordered: match sort {
                Some(field) => *field == *by.field,
                None => one_value, // The ids follow the value.
            },
            exact: rules.iter().all(|r| r.field == by.field && !r.outside),
            ranges,
        })
    }

    fn ids<'a>(&'a self, c: &'a Collection, down: bool) -> Box<dyn Iterator<Item = &'a [u8]> + 'a> {
        let entries = &c.indexes[self.index].entries;
        let ids = self.ranges.iter().flat_map(|(from, to)| {
            entries.range::<[u8], _>((Bound::Included(&from[..]), Bound::Excluded(&to[..])))
        });
        let id = |entry: &'a Bytes| json::split(entry).1;
        if down {
            Box::new(ids.rev().map(id))
        } else {
            Box::new(ids.map(id))
        }
    }
}

/// What is in both. Each is in order and has no ranges that touch.
fn overlap(a: &[Range], b: &[Range]) -> Vec<Range> {
    let both = |a: &Range, b: &Range| (a.0.clone().max(b.0.clone()), a.1.clone().min(b.1.clone()));
    a.iter()
        .flat_map(|a| b.iter().map(move |b| both(a, b)))
        .filter(|(from, to)| from < to)
        .collect()
}

impl Docs {
    /// `Err(Need)` asks for a default. Set it and ask again.
    pub fn find(&self, q: &Query) -> Result<std::result::Result<Found, Need>> {
        self.search(q, None)
            .map(|found| found.expect("it may take as long as it needs"))
    }

    /// Like [`find`](Self::find) if that is certain to be quick, and otherwise `None`.
    /// It never waits for a save or for another search.
    pub fn find_now(&self, q: &Query) -> Result<Option<std::result::Result<Found, Need>>> {
        self.search(q, Some(Instant::now()))
    }

    /// With a time it started, it gives up as soon as it may become slow.
    fn search(
        &self,
        q: &Query,
        started: Option<Instant>,
    ) -> Result<Option<std::result::Result<Found, Need>>> {
        let rules: Vec<Rule> = q.conditions.iter().map(Rule::new).collect();
        let down = q.sort.as_ref().is_some_and(|(_, down)| *down);
        let limit = q.limit.unwrap_or(usize::MAX);
        let mut found = Found::default();

        let most = if started.is_some() {
            NOW_DOCS
        } else {
            usize::MAX
        };
        let mut too_many = false;

        let look = || {
            let state = self.state();
            let c = &state[q.collection];
            let candidate = |id: &[u8], at| Candidate {
                id: id.into(),
                at,
                upgraded: c.upgraded.get(id).cloned(),
            };
            let walk = Walk::plan(c, &rules, q);
            let candidates: Vec<Candidate> = match &walk {
                Some(w) if w.exact && q.count => {
                    // Counting an entry is far quicker than reading a document.
                    let most = most.saturating_mul(20);
                    found.count = w.ids(c, down).take(limit).take(most).count();
                    too_many = found.count == most;
                    vec![]
                }
                Some(w) => {
                    let enough = if w.exact && w.ordered {
                        limit
                    } else {
                        usize::MAX
                    };
                    let mut key = c.prefix.clone();
                    let found: Vec<_> = w
                        .ids(c, down)
                        .take(enough)
                        .take(most)
                        .filter_map(|id| {
                            key.truncate(c.prefix.len());
                            key.extend_from_slice(id);
                            Some(candidate(id, self.engine.locate(&key)?))
                        })
                        .collect();
                    let bytes: usize = found.iter().map(|c| c.at.value_len()).sum();
                    too_many = found.len() == most || started.is_some() && bytes > NOW_BYTES;
                    found
                }
                None if started.is_some() => {
                    too_many = true;
                    vec![]
                }
                None => {
                    let all = self.engine.scan(&c.prefix);
                    if rules.is_empty() && q.count {
                        found.count = all.len().min(limit);
                        vec![]
                    } else {
                        let id =
                            |(key, at): &(Bytes, Location)| candidate(&key[c.prefix.len()..], *at);
                        all.iter().map(id).collect()
                    }
                }
            };
            (c.prefix.clone(), c.defaults.clone(), walk, candidates)
        };
        let ((prefix, defaults, walk, mut candidates), files) = if started.is_some() {
            match self.engine.at_this_moment(look) {
                Some(found) => found,
                None => return Ok(None),
            }
        } else {
            self.engine.at_one_moment(look)
        };
        if too_many {
            return Ok(None);
        }
        let late = || started.is_some_and(|t| t.elapsed() > NOW_TIME);
        found.index = walk.as_ref().map(|w| w.index);

        let mut key = prefix.clone();
        let mut reader = files.reader();
        let mut read = |c: &Candidate, next: Option<&Candidate>, f: &mut dyn FnMut(&[u8])| {
            key.truncate(prefix.len());
            key.extend_from_slice(&c.id);
            reader.read(&key, c.at, next.map(|n| n.at), |raw| {
                f(c.upgraded.as_deref().unwrap_or(raw))
            })
        };
        let exact = walk.as_ref().is_some_and(|w| w.exact);
        let passes = |doc: &[u8]| -> std::result::Result<bool, Need> {
            if exact {
                return Ok(true);
            }
            for r in &rules {
                if !r.holds(&value(doc, &r.field, &defaults)?) {
                    return Ok(false);
                }
            }
            Ok(true)
        };

        let ordered = walk.as_ref().is_some_and(|w| w.ordered);
        if let (Some((field, _)), false, false) = (&q.sort, ordered, q.count) {
            // All of them have to be seen before the first is known.
            candidates.sort_unstable_by_key(|c| c.at); // The disk likes this order.
            let mut kept: Vec<(Vec<u8>, Candidate)> = vec![];
            let mut candidates = candidates.into_iter().peekable();
            while let Some(c) = candidates.next() {
                if late() {
                    return Ok(None);
                }
                let mut sorts_by = Ok(None);
                read(&c, candidates.peek(), &mut |doc| {
                    sorts_by = passes(doc).and_then(|yes| {
                        yes.then(|| value(doc, field.as_bytes(), &defaults))
                            .transpose()
                    });
                })?;
                found.read += 1;
                match sorts_by {
                    Ok(Some(mut by)) => {
                        by.extend_from_slice(&c.id);
                        kept.push((by, c));
                    }
                    Ok(None) => {}
                    Err(need) => return Ok(Some(Err(need))),
                }
            }
            kept.sort_unstable_by(|(a, _), (b, _)| if down { b.cmp(a) } else { a.cmp(b) });
            let mut pages = Pages::default();
            kept.truncate(limit);
            for (i, (_, c)) in kept.iter().enumerate() {
                if late() {
                    return Ok(None);
                }
                read(c, kept.get(i + 1).map(|(_, c)| c), &mut |doc| {
                    pages.add(doc)
                })?;
            }
            (found.pages, found.count) = pages.finish();
            return Ok(Some(Ok(found)));
        }

        if !ordered {
            candidates.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        }
        let mut pages = Pages::default();
        for (i, c) in candidates.iter().enumerate() {
            if pages.count == limit {
                break;
            }
            if late() {
                return Ok(None);
            }
            let mut need = None;
            read(c, candidates.get(i + 1), &mut |doc| match passes(doc) {
                Ok(true) if q.count => pages.count += 1,
                Ok(true) => pages.add(doc),
                Ok(false) => {}
                Err(n) => need = Some(n),
            })?;
            found.read += 1;
            if let Some(need) = need {
                return Ok(Some(Err(need)));
            }
        }
        let (pages, count) = pages.finish();
        found.pages = pages;
        found.count += count;
        Ok(Some(Ok(found)))
    }

    /// Whether one document, as it is now, passes.
    pub fn matches(doc: &str, conditions: &[Condition]) -> bool {
        conditions.iter().map(Rule::new).all(|r| {
            let value = json::field(doc.as_bytes(), &r.field).map(json::sortable);
            r.holds(value.as_deref().unwrap_or(json::ABSENT))
        })
    }
}

#[derive(Default)]
struct Pages {
    done: Vec<String>,
    open: Vec<u8>,
    in_open: usize,
    count: usize,
}

impl Pages {
    fn add(&mut self, doc: &[u8]) {
        self.open.push(if self.in_open == 0 { b'[' } else { b',' });
        self.open.extend_from_slice(doc);
        self.count += 1;
        self.in_open += 1;
        if self.in_open == PAGE_DOCS || self.open.len() > PAGE_BYTES {
            self.close();
        }
    }

    fn close(&mut self) {
        if self.in_open > 0 {
            self.open.push(b']');
            self.done.push(text(&self.open));
            self.open.clear();
            self.in_open = 0;
        }
    }

    fn finish(mut self) -> (Vec<String>, usize) {
        self.close();
        (self.done, self.count)
    }
}
