//! What a power cut can leave behind, made by hand: files cut at every byte,
//! every byte flipped, and disk sectors that never arrived.

mod common;

use std::{collections::BTreeMap, fs, path::PathBuf, sync::mpsc::channel};

use common::{Dir, Rng, trim};
use scree_engine::{Engine, Error, Options, WriteBatch};

type State = BTreeMap<String, String>;

/// A log, and the state after each save together with where that save ends in the file.
struct Log {
    dir: Dir,
    file: PathBuf,
    bytes: Vec<u8>,
    saves: Vec<(usize, State)>,
}

const KEYS: usize = 6;

/// The batch, and how many bytes it takes in the file.
fn change(rng: &mut Rng, state: &mut State) -> (WriteBatch, usize) {
    let mut b = WriteBatch::new();
    let mut size = 0;
    for _ in 0..1 + rng.below(3) {
        let key = format!("k{}", rng.below(KEYS));
        size += 24 + key.len();
        if rng.below(4) == 0 {
            b.delete(key.as_bytes());
            state.remove(&key);
        } else {
            let value = "v".repeat(rng.below(20)) + &rng.next().to_string();
            size += value.len();
            b.put(key.as_bytes(), value.as_bytes());
            state.insert(key, value);
        }
    }
    (b, size)
}

/// Every save has its own flush, so all but the last are vouched for by the next.
fn log(saves: usize) -> Log {
    let dir = Dir::new();
    let file = dir.path().join("0000000001.log");
    let db = dir.open();
    let mut rng = Rng(42);
    let mut state = State::new();
    let mut ends = vec![(32, state.clone())];
    for _ in 0..saves {
        let (batch, size) = change(&mut rng, &mut state);
        db.write(batch).unwrap();
        ends.push((ends[ends.len() - 1].0 + size, state.clone()));
    }
    drop(db);
    let bytes = fs::read(&file).unwrap();
    assert_eq!(bytes.len(), ends[saves].0, "closing cuts the zeros");
    Log {
        dir,
        file,
        bytes,
        saves: ends,
    }
}

fn state(db: &Engine) -> State {
    let s: State = (0..KEYS)
        .filter_map(|k| {
            let k = format!("k{k}");
            let v = db.get(&k).unwrap()?;
            Some((k, String::from_utf8(v).unwrap()))
        })
        .collect();
    assert_eq!(s.len(), db.len());
    s
}

#[test]
fn cut_at_every_byte() {
    let log = log(25);
    for cut in 32..log.bytes.len() {
        fs::write(&log.file, &log.bytes[..cut]).unwrap();
        let (end, expected) = log.saves.iter().rfind(|(end, _)| *end <= cut).unwrap();

        let strict = Engine::open(log.dir.path(), Options::default());
        // Zeros at the end can't be told from the ones written ahead, and don't matter.
        let tail = &log.bytes[*end..cut];
        let tail = &tail[..tail.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1)];
        if tail.is_empty() {
            assert_eq!(state(&strict.unwrap()), *expected);
            continue;
        }
        assert!(
            matches!(strict, Err(Error::UnfinishedTail { offset, .. }) if offset == *end as u64)
        );
        assert_eq!(fs::read(&log.file).unwrap(), &log.bytes[..cut], "untouched");

        let db = Engine::open(log.dir.path(), trim()).unwrap();
        assert_eq!(state(&db), *expected, "cut at {cut}");
        assert_eq!(db.report().trimmed_bytes, tail.len() as u64);
        let copy = db.report().trimmed_to.clone().unwrap();
        assert_eq!(fs::read(copy).unwrap(), tail);

        // The log has to be usable afterwards, in both modes.
        db.put("k0", "after").unwrap();
        drop(db);
        let db = log.dir.open();
        assert_eq!(db.get("k0").unwrap().unwrap(), b"after");
    }
}

#[test]
fn flip_every_byte() {
    let log = log(25);
    let last = log.saves[log.saves.len() - 2].0;
    for at in 0..log.bytes.len() {
        for mask in [0x01, 0x80, 0xFF] {
            let mut bytes = log.bytes.clone();
            bytes[at] ^= mask;
            fs::write(&log.file, &bytes).unwrap();
            match Engine::open(log.dir.path(), trim()) {
                // Only the very last save can be mistaken for an unfinished one.
                // Its bytes are kept in a file, and the report says so.
                Ok(db) => {
                    assert!(at >= last, "a flip at {at} went unnoticed");
                    assert_eq!(state(&db), log.saves[log.saves.len() - 2].1);
                    assert!(db.report().trimmed_bytes > 0);
                }
                Err(Error::Corrupt { .. } | Error::Version { .. }) => assert!(at < last),
                Err(e) => panic!("{e}"),
            }
            fs::write(&log.file, &bytes).unwrap();
            assert!(Engine::open(log.dir.path(), Options::default()).is_err());
        }
    }
}

#[test]
fn a_flip_while_open_is_caught_on_read() {
    let dir = Dir::new();
    let db = dir.open();
    db.put("a", "hello").unwrap();
    let file = dir.path().join("0000000001.log");
    let mut bytes = fs::read(&file).unwrap();
    bytes[32 + 24 + 1] ^= 1; // The first letter of "hello".
    fs::write(&file, bytes).unwrap();
    assert!(matches!(db.get("a"), Err(Error::Corrupt { .. })));
}

/// Saves that shared one flush, where the power went before the flush ended: any
/// of its sectors may be missing, in any order. Everything before it must survive.
#[test]
fn sectors_missing_from_the_last_flush() {
    const SECTOR: usize = 512;
    for seed in 1..=400 {
        let mut rng = Rng(seed);
        let dir = Dir::new();
        let file = dir.path().join("0000000001.log");
        let db = dir.open();
        let mut now = State::new();
        let mut confirmed = 32;
        for _ in 0..rng.below(20) {
            let (batch, size) = change(&mut rng, &mut now);
            db.write(batch).unwrap();
            confirmed += size;
        }
        let before = now.clone();

        // Hold the writer inside a callback, so that the rest queue up behind it
        // and go out as one group.
        let (open_gate, gate) = channel::<()>();
        let (tx, rx) = channel();
        let (inside, is_inside) = channel();
        let mut first = WriteBatch::new();
        first.put("k0", "gate");
        now.insert("k0".into(), "gate".into());
        db.write_with(first, move |_| {
            inside.send(()).unwrap();
            gate.recv().unwrap();
        });
        is_inside.recv().unwrap();
        let gate_state = now.clone();
        let mut group = vec![];
        for _ in 0..40 {
            let tx = tx.clone();
            db.write_with(change(&mut rng, &mut now).0, move |r| tx.send(r).unwrap());
            group.push(now.clone());
        }
        open_gate.send(()).unwrap();
        for _ in 0..40 {
            rx.recv().unwrap().unwrap();
        }
        drop(db);

        let mut bytes = fs::read(&file).unwrap();
        // The gate's own save is confirmed too: find where it ends.
        let start = confirmed + 24 + 2 + 4;
        for sector in start / SECTOR..=bytes.len() / SECTOR {
            if rng.below(3) == 0 {
                let from = (sector * SECTOR).max(start);
                let to = ((sector + 1) * SECTOR).min(bytes.len());
                bytes[from..to].fill(0);
            }
        }
        bytes.resize(bytes.len() + rng.below(3) * 700, 0); // written ahead, or not
        fs::write(&file, &bytes).unwrap();
        let db = Engine::open(dir.path(), trim()).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let found = state(&db);
        assert!(
            found == gate_state || group.contains(&found),
            "seed {seed}: lost a confirmed save or kept half of one\n{found:?}\n{before:?}"
        );
    }
}
