//! Where each live key is on disk. Held in memory, rebuilt when the log is opened.
//!
//! Locks here are only ever held for memory work, never while touching the disk.

use std::{
    borrow::Borrow,
    collections::HashMap,
    hash::{BuildHasher, Hash, Hasher, RandomState},
    sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

const SHARDS: usize = 64;

/// Where a record is. In this order, records of one file are next to each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    /// Its number in the table of files, not the number of a segment.
    pub(crate) file: u32,
    pub(crate) offset: u32,
    pub(crate) value_len: u32,
}

impl Location {
    pub fn value_len(&self) -> usize {
        self.value_len as usize
    }
}

type Shard = HashMap<Key, Location, Seed>;

/// Up to 22 bytes sit in the table itself. That saves a trip to another part of
/// memory on every lookup, save and resize, which is most of what those cost.
enum Key {
    Short(u8, [u8; SHORT]),
    Long(Box<[u8]>),
}

const SHORT: usize = 22;

impl From<&[u8]> for Key {
    fn from(key: &[u8]) -> Self {
        let mut short = [0; SHORT];
        match short.get_mut(..key.len()) {
            Some(s) => {
                s.copy_from_slice(key);
                Key::Short(key.len() as u8, short)
            }
            None => Key::Long(key.into()),
        }
    }
}

impl Borrow<[u8]> for Key {
    fn borrow(&self) -> &[u8] {
        match self {
            Key::Short(len, bytes) => &bytes[..*len as usize],
            Key::Long(bytes) => bytes,
        }
    }
}

// Both have to match what `[u8]` does, because lookups use a plain slice.
impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let bytes: &[u8] = self.borrow();
        bytes.hash(state);
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        let (a, b): (&[u8], &[u8]) = (self.borrow(), other.borrow());
        a == b
    }
}

impl Eq for Key {}

pub struct Index {
    shards: Vec<RwLock<Shard>>,
    seed: Seed,
}

/// `None` removes the key.
pub type Change<'a> = (&'a [u8], Option<Location>);

impl Index {
    pub fn new() -> Self {
        let seed = Seed::random();
        Self {
            shards: (0..SHARDS)
                .map(|_| RwLock::new(HashMap::with_hasher(Seed::random())))
                .collect(),
            seed,
        }
    }

    fn shard_of(&self, key: &[u8]) -> usize {
        self.seed.hash(key) as usize % SHARDS
    }

    fn read(&self, shard: usize) -> RwLockReadGuard<'_, Shard> {
        self.shards[shard]
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, shard: usize) -> RwLockWriteGuard<'_, Shard> {
        self.shards[shard]
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, key: &[u8]) -> Option<Location> {
        self.read(self.shard_of(key)).get(key).copied()
    }

    /// Looks every key up at one moment, so a batch is seen whole or not at all.
    pub fn get_many(&self, keys: &[&[u8]]) -> Vec<Option<Location>> {
        let mut guards: [Option<RwLockReadGuard<'_, Shard>>; SHARDS] = [const { None }; SHARDS];
        let shards: Vec<usize> = keys.iter().map(|k| self.shard_of(k)).collect();
        for s in in_order(&shards) {
            guards[s] = Some(self.read(s));
        }
        keys.iter()
            .zip(&shards)
            .map(|(k, &s)| guards[s].as_ref()?.get(*k).copied())
            .collect()
    }

    /// Points the key to the same record in another file, if it still is at `from`.
    pub fn swap(&self, key: &[u8], from: Location, to: Location) -> bool {
        match self.write(self.shard_of(key)).get_mut(key) {
            Some(at) if *at == from => {
                *at = to;
                true
            }
            _ => false,
        }
    }

    /// Applies one batch so that no reader sees half of it. Calls `replaced` with
    /// each key that was there before.
    pub fn apply(&self, changes: &[Change], mut replaced: impl FnMut(&[u8], Location)) {
        // Most batches are one change, and need one lock.
        if let [change] = changes {
            let old = set(&mut self.write(self.shard_of(change.0)), change);
            if let Some(old) = old {
                replaced(change.0, old);
            }
            return;
        }
        let mut guards: [Option<RwLockWriteGuard<'_, Shard>>; SHARDS] = [const { None }; SHARDS];
        let shards: Vec<usize> = changes.iter().map(|(k, _)| self.shard_of(k)).collect();
        for s in in_order(&shards) {
            guards[s] = Some(self.write(s));
        }
        for (change, s) in changes.iter().zip(shards) {
            if let Some(shard) = guards[s].as_mut()
                && let Some(old) = set(shard, change)
            {
                replaced(change.0, old);
            }
        }
    }

    /// Like `apply` for one change, while nobody else can see the index yet.
    pub fn load(&mut self, change: &Change) -> Option<Location> {
        let s = self.shard_of(change.0);
        set(
            self.shards[s]
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
            change,
        )
    }

    pub fn scan(&self, prefix: &[u8]) -> Vec<(Box<[u8]>, Location)> {
        let mut found = vec![];
        for s in 0..SHARDS {
            for (key, at) in self.read(s).iter() {
                let key: &[u8] = key.borrow();
                if key.starts_with(prefix) {
                    found.push((key.into(), *at));
                }
            }
        }
        found
    }

    pub fn len(&self) -> usize {
        (0..SHARDS).map(|s| self.read(s).len()).sum()
    }
}

/// Returns where the key was.
fn set(shard: &mut Shard, (key, at): &Change) -> Option<Location> {
    match at {
        Some(at) => match shard.get_mut(*key) {
            Some(old) => Some(std::mem::replace(old, *at)),
            None => shard.insert((*key).into(), *at),
        },
        None => shard.remove(*key),
    }
}

/// Everyone locks shards in ascending order, so two threads can't wait on each other.
fn in_order(shards: &[usize]) -> impl Iterator<Item = usize> + use<> {
    let used = shards.iter().fold(0u64, |set, &s| set | 1 << s);
    (0..SHARDS).filter(move |s| used >> s & 1 == 1)
}

/// A short multiply-and-fold hash, several times faster than the standard one on
/// keys this size. The secret seeds make collisions hard to plan from outside.
#[derive(Clone)]
struct Seed([u64; 2]);

impl Seed {
    fn random() -> Self {
        let r = RandomState::new();
        // Odd, so that a multiply never throws bits away.
        Self([r.hash_one(1u8), r.hash_one(2u8)].map(|n| n | 1))
    }

    fn hash(&self, key: &[u8]) -> u64 {
        let mut h = self.build_hasher();
        h.write(key);
        h.finish()
    }
}

impl BuildHasher for Seed {
    type Hasher = Fold;

    fn build_hasher(&self) -> Fold {
        Fold {
            state: self.0[0],
            seed: self.0[1],
        }
    }
}

struct Fold {
    state: u64,
    seed: u64,
}

fn fold(a: u64, b: u64) -> u64 {
    let wide = a as u128 * b as u128;
    wide as u64 ^ (wide >> 64) as u64
}

impl Hasher for Fold {
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for c in chunks {
            self.state = fold(self.state ^ u64::from_le_bytes(*c), self.seed);
        }
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        // The length tells "a" from "a\0".
        let len = (bytes.len() as u64).rotate_left(32);
        self.state = fold(
            self.state ^ u64::from_le_bytes(last),
            self.seed.rotate_left(29) ^ len | 1,
        );
    }

    fn write_usize(&mut self, _: usize) {} // The length prefix: `write` covers it.

    fn finish(&self) -> u64 {
        fold(self.state, self.seed.rotate_left(17) | 1)
    }
}

#[cfg(test)]
mod tests {
    use super::{Index, Key, Location, Seed};
    use std::collections::HashSet;

    #[test]
    fn similar_keys_spread_out() {
        let seed = Seed::random();
        let mut seen = HashSet::new();
        let mut low = [0u32; 64];
        let mut high = [0u32; 128];
        for i in 0..200_000 {
            let h = seed.hash(format!("players/{i}").as_bytes());
            assert!(seen.insert(h));
            low[h as usize % 64] += 1;
            high[(h >> 57) as usize] += 1; // The bits the map compares first.
        }
        assert!(low.iter().all(|&n| (2_700..3_600).contains(&n)), "{low:?}");
        assert!(
            high.iter().all(|&n| (1_250..1_900).contains(&n)),
            "{high:?}"
        );
        for n in 0..40 {
            assert!(seen.insert(seed.hash(&vec![0; n])), "{n} zeros");
        }
    }

    #[test]
    fn short_and_long_keys_are_told_apart() {
        assert_eq!(size_of::<Key>(), 24);
        let index = Index::new();
        let keys: Vec<Vec<u8>> = (0..60)
            .flat_map(|n| [vec![0; n], vec![b'x'; n]])
            .skip(1) // Both are empty.
            .collect();
        let at = |i: usize| Location {
            file: 1,
            offset: i as u32,
            value_len: 0,
        };
        for (i, k) in keys.iter().enumerate() {
            index.apply(&[(k, Some(at(i)))], |_, _| panic!("it is new"));
        }
        assert_eq!(index.len(), keys.len());
        for (i, k) in keys.iter().enumerate() {
            assert_eq!(index.get(k).unwrap().offset, i as u32);
            index.apply(&[(k, None)], |_, old| assert_eq!(old, at(i)));
            assert!(index.get(k).is_none());
        }
        assert_eq!(index.len(), 0);
    }
}
