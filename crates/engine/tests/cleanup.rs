//! Clean-ups: what they give back, what they must never do, and every state that a
//! crash in the middle of one can leave.

mod common;

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use common::{Dir, Rng};
use scree_engine::{Durability, Engine, Error, Options, WriteBatch};

type State = BTreeMap<String, String>;

/// Nothing here cuts the power, so the saves needn't wait for the disk. That takes
/// a quarter of an hour on a slow one.
fn options() -> Options {
    Options {
        durability: Durability::Relaxed(Duration::from_secs(60)),
        segment_bytes: 4096,
        clean_up: false,
        ..Options::default()
    }
}

fn open(dir: &Path) -> Engine {
    Engine::open(dir, options()).unwrap()
}

/// Every key and value, read in the order of a scan.
fn state(db: &Engine) -> State {
    let (found, files) = db.at_one_moment(|| db.scan(b""));
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
    found
        .iter()
        .map(|(k, at)| (text(k), files.read(k, *at, text).unwrap()))
        .collect()
}

fn change(rng: &mut Rng, keys: usize, state: &mut State) -> WriteBatch {
    let mut b = WriteBatch::new();
    for _ in 0..1 + rng.below(3) {
        let key = format!("k{}", rng.below(keys));
        if rng.below(3) == 0 {
            b.delete(&key);
            state.remove(&key);
        } else {
            let value = "v".repeat(rng.below(60)) + &rng.next().to_string();
            b.put(&key, &value);
            state.insert(key, value);
        }
    }
    b
}

#[test]
fn nothing_changes_but_the_size() {
    for seed in 1..=60 {
        let mut rng = Rng(seed);
        let dir = Dir::new();
        let mut db = open(dir.path());
        let mut now = State::new();
        let keys = 1 + rng.below(80);
        for _ in 0..6 {
            for _ in 0..rng.below(300) {
                db.write(change(&mut rng, keys, &mut now)).unwrap();
            }
            db.clean_up().unwrap();
            assert_eq!(state(&db), now, "seed {seed}");
            let usage = db.usage();
            let live: usize = now.iter().map(|(k, v)| 24 + k.len() + v.len()).sum();
            assert_eq!(usage.live, live as u64, "seed {seed}");
            if rng.below(2) == 0 {
                drop(db);
                db = open(dir.path());
                assert_eq!(state(&db), now, "seed {seed}, after opening");
                assert_eq!(db.usage(), usage, "seed {seed}, after opening");
            }
        }
    }
}

#[test]
fn files_stay_small() {
    let dir = Dir::new();
    let db = open(dir.path());
    // Something that stays, with a few old values among it that hold deletes back.
    for i in 0..60 {
        db.put(format!("stays{i}"), "x".repeat(40)).unwrap();
    }
    for i in 0..5 {
        db.delete(format!("stays{i}")).unwrap();
    }
    for i in 0..20_000 {
        db.put(format!("job{i}"), "some work to do").unwrap();
        db.delete(format!("job{i}")).unwrap();
        if i % 1000 == 0 {
            db.clean_up().unwrap();
        }
    }
    db.clean_up().unwrap();
    assert_eq!(db.len(), 55);
    let usage = db.usage();
    // Twice what is live, and the segments that aren't finished or full yet.
    assert!(usage.total < 2 * usage.live + 3 * 4096, "{usage:?}");
    assert!(usage.files < 10, "{usage:?}");
}

/// An old value stays in a file that isn't worth rewriting. The delete that hides it
/// has to stay too, however often the files after it are packed.
#[test]
fn a_deleted_value_never_comes_back() {
    let dir = Dir::new();
    let mut db = open(dir.path());
    for i in 0..60 {
        db.put(format!("stays{i}"), "x".repeat(40)).unwrap();
    }
    let first = |dir: &Dir| fs::read(dir.path().join("0000000001.log")).unwrap();
    let before = first(&dir);
    db.delete("stays3").unwrap();
    for round in 0..4 {
        for i in 0..100 {
            db.put(format!("busy{}", i % 3), "y".repeat(200)).unwrap();
        }
        db.clean_up().unwrap();
        assert!(db.usage().files < 6, "{:?}", db.usage());
        drop(db);
        db = open(dir.path());
        assert_eq!(db.get("stays3").unwrap(), None, "round {round}");
        assert_eq!(db.len(), 62);
    }
    assert_eq!(first(&dir), before, "this test needs that file as it was");
}

/// The files of a folder, by name. Without the one that may just be being made for
/// the next saves.
fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name() != "LOCK")
        .filter(|e| !e.file_name().to_string_lossy().ends_with(".new"))
        .map(|e| {
            let name = e.file_name().into_string().unwrap();
            (name, fs::read(e.path()).unwrap())
        })
        .collect()
}

#[test]
fn every_state_a_crash_can_leave() {
    let dir = Dir::new();
    let mut rng = Rng(5);
    let mut now = State::new();
    let db = open(dir.path());
    let mut rounds = vec![];
    // The second round packs a pack again.
    for _ in 0..3 {
        for _ in 0..400 {
            db.write(change(&mut rng, 30, &mut now)).unwrap();
        }
        let before = files(dir.path());
        db.clean_up().unwrap();
        let after = files(dir.path());
        assert!(after.len() < before.len());
        rounds.push((before, after, now.clone()));
    }
    drop(db);
    let check = |files: &BTreeMap<String, Vec<u8>>, now: &State, what: &str| {
        let dir = Dir::new();
        for (name, bytes) in files {
            fs::write(dir.path().join(name), bytes).unwrap();
        }
        let db = open(dir.path());
        assert_eq!(state(&db), *now, "{what}");
        db.put("more", "x").unwrap();
        db.clean_up().unwrap();
        drop(db);
        let mut now = now.clone();
        now.insert("more".into(), "x".into());
        assert_eq!(state(&open(dir.path())), now, "{what}, later");
        let left = |e: fs::DirEntry| e.file_name().to_string_lossy().ends_with(".new");
        assert!(!fs::read_dir(dir.path()).unwrap().any(|e| left(e.unwrap())));
    };
    for (before, after, now) in &rounds {
        let gone: Vec<&String> = before.keys().filter(|n| !after.contains_key(*n)).collect();
        let packs: Vec<&String> = after.keys().filter(|n| !before.contains_key(*n)).collect();
        assert!(!gone.is_empty() && !packs.is_empty());
        // The pack is partly written.
        for pack in &packs {
            let bytes = &after[*pack];
            for part in [0, 10, 64, bytes.len() / 2, bytes.len()] {
                let mut files = before.clone();
                files.insert(format!("{pack}.new"), bytes[..part].to_vec());
                check(&files, now, "unfinished pack");
            }
        }
        // It has its name, and any of the old files are still there.
        for _ in 0..30 {
            let mut files = after.clone();
            for name in &gone {
                if rng.below(2) == 0 {
                    files.insert((*name).clone(), before[*name].clone());
                }
            }
            check(&files, now, "old files left");
        }
    }
}

#[test]
fn damage_to_a_pack_is_an_error() {
    let dir = Dir::new();
    let mut rng = Rng(9);
    let mut now = State::new();
    let db = open(dir.path());
    for _ in 0..300 {
        db.write(change(&mut rng, 6, &mut now)).unwrap();
    }
    db.clean_up().unwrap();
    drop(db);
    let all = files(dir.path());
    let (name, bytes) = all.iter().find(|(n, _)| n.ends_with(".pack")).unwrap();
    let path = dir.path().join(name);
    let refused = |what: &str| {
        for options in [options(), common::trim()] {
            let e = Engine::open(dir.path(), options).err();
            assert!(
                matches!(e, Some(Error::Corrupt { .. } | Error::Version { .. })),
                "{what}: {e:?}"
            );
        }
    };
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 1 << rng.below(8);
        fs::write(&path, bad).unwrap();
        refused(&format!("a flip at {at}"));
        fs::write(&path, &bytes[..at]).unwrap();
        refused(&format!("cut at {at}"));
    }
    fs::write(&path, [&bytes[..], &[0]].concat()).unwrap();
    refused("a byte too many");
    fs::remove_file(&path).unwrap();
    refused("it is gone");
}

#[test]
fn damage_is_not_copied_into_a_pack() {
    let dir = Dir::new();
    let db = open(dir.path());
    for i in 0..300 {
        db.put(format!("k{}", i % 5), format!("{i}")).unwrap();
    }
    let path = dir.path().join("0000000001.log");
    let mut bytes = fs::read(&path).unwrap();
    bytes[40] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(db.clean_up(), Err(Error::Corrupt { .. })));
    assert_eq!(fs::read(&path).unwrap(), bytes, "the file stays as it is");
    db.put("k0", "still works").unwrap();
}

#[test]
fn reads_and_saves_go_on_meanwhile() {
    let dir = Dir::new();
    let db = Engine::open(
        dir.path(),
        Options {
            clean_up: true,
            ..options()
        },
    )
    .unwrap();
    const KEYS: u64 = 50;
    let save = |n: u64| {
        let mut b = WriteBatch::new();
        for k in 0..KEYS {
            b.put(format!("k{k}"), n.to_string());
        }
        b
    };
    db.write(save(0)).unwrap();
    let stop = AtomicBool::new(false);
    thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                // Located first and read much later, all from one save.
                let (found, files) = db.at_one_moment(|| db.scan(b"k"));
                thread::yield_now();
                let read = |(k, at): &(Box<[u8]>, _)| files.read(k, *at, <[u8]>::to_vec).unwrap();
                let values: Vec<_> = found.iter().map(read).collect();
                assert_eq!(values.len() as u64, KEYS);
                assert!(values.iter().all(|v| *v == values[0]));
            }
        });
        s.spawn(|| {
            let mut last = 0;
            while !stop.load(Ordering::Relaxed) {
                let v = String::from_utf8(db.get("k7").unwrap().unwrap()).unwrap();
                let v: u64 = v.parse().unwrap();
                assert!(v >= last);
                last = v;
            }
        });
        for n in 1..=3000 {
            db.write(save(n)).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
    });
    db.clean_up().unwrap();
    assert!(db.usage().files < 10, "{:?}", db.usage());
    assert!(state(&db).values().all(|v| v == "3000"));
}
