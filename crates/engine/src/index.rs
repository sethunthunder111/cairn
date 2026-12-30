//! Where each live key is on disk. Held in memory, rebuilt when the log is opened.
//!
//! Locks here are only ever held for memory work, never while touching the disk.

use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

const SHARDS: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct Location {
    pub segment: u32,
    pub offset: u32,
    pub value_len: u32,
}

type Shard = HashMap<Box<[u8]>, Location>;

pub struct Index {
    shards: Vec<RwLock<Shard>>,
    hasher: RandomState,
}

/// `None` removes the key.
pub type Change = (Box<[u8]>, Option<Location>);

impl Index {
    pub fn new() -> Self {
        Self {
            shards: (0..SHARDS).map(|_| RwLock::default()).collect(),
            hasher: RandomState::new(),
        }
    }

    fn shard_of(&self, key: &[u8]) -> usize {
        self.hasher.hash_one(key) as usize % SHARDS
    }

    fn read(&self, shard: usize) -> RwLockReadGuard<'_, Shard> {
        self.shards[shard]
            .read()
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

    /// Applies one batch so that no reader sees half of it.
    pub fn apply(&self, mut changes: Vec<Change>) {
        // Most batches are one change, and need one lock.
        if changes.len() == 1
            && let Some(change) = changes.pop()
        {
            let mut shard = self.shards[self.shard_of(&change.0)]
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            set(&mut shard, change);
            return;
        }
        let mut guards: [Option<RwLockWriteGuard<'_, Shard>>; SHARDS] = [const { None }; SHARDS];
        let shards: Vec<usize> = changes.iter().map(|(k, _)| self.shard_of(k)).collect();
        for s in in_order(&shards) {
            guards[s] = Some(
                self.shards[s]
                    .write()
                    .unwrap_or_else(PoisonError::into_inner),
            );
        }
        for (change, s) in changes.into_iter().zip(shards) {
            if let Some(shard) = guards[s].as_mut() {
                set(shard, change);
            }
        }
    }

    /// Like `apply` for one change, while nobody else can see the index yet.
    pub fn load(&mut self, change: Change) {
        let s = self.shard_of(&change.0);
        set(
            self.shards[s]
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
            change,
        );
    }

    pub fn len(&self) -> usize {
        (0..SHARDS).map(|s| self.read(s).len()).sum()
    }
}

fn set(shard: &mut Shard, (key, at): Change) {
    match at {
        Some(at) => shard.insert(key, at),
        None => shard.remove(&key),
    };
}

/// Everyone locks shards in ascending order, so two threads can't wait on each other.
fn in_order(shards: &[usize]) -> impl Iterator<Item = usize> + use<> {
    let used = shards.iter().fold(0u64, |set, &s| set | 1 << s);
    (0..SHARDS).filter(move |s| used >> s & 1 == 1)
}
