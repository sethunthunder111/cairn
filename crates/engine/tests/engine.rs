mod common;

use std::{
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::channel,
    },
    thread,
    time::Duration,
};

use common::Dir;
use scree_engine::{Durability, Engine, Error, Options, WriteBatch};

#[test]
fn saves_reads_replaces_and_deletes() {
    let dir = Dir::new();
    let db = dir.open();
    assert_eq!(db.put("a", "1").unwrap(), 1);
    assert_eq!(db.put("a", "2").unwrap(), 2);
    db.put("empty", "").unwrap();
    db.put("gone", "x").unwrap();
    db.delete("gone").unwrap();
    db.delete("never there").unwrap();

    let check = |db: &Engine| {
        assert_eq!(db.get("a").unwrap().unwrap(), b"2");
        assert_eq!(db.get("empty").unwrap().unwrap(), b"");
        assert_eq!(db.get("gone").unwrap(), None);
        assert!(!db.contains("gone"));
        assert_eq!(db.len(), 2);
    };
    check(&db);
    drop(db);
    let db = dir.open();
    check(&db);
    assert_eq!(db.report().batches, 6);
    assert_eq!(db.put("b", "3").unwrap(), 7);
}

#[test]
fn every_durability_mode_survives_a_reopen() {
    for durability in [
        Durability::Strict,
        Durability::Batch,
        Durability::Relaxed(Duration::from_millis(5)),
    ] {
        let dir = Dir::new();
        let options = Options {
            durability,
            segment_bytes: 4096,
            ..Options::default()
        };
        let db = Engine::open(dir.path(), options.clone()).unwrap();
        for i in 0..500 {
            db.put(format!("k{i}"), format!("value {i}")).unwrap();
        }
        db.sync().unwrap();
        drop(db);
        let db = Engine::open(dir.path(), options).unwrap();
        assert!(db.report().files > 3);
        for i in 0..500 {
            assert_eq!(
                db.get(format!("k{i}")).unwrap().unwrap(),
                format!("value {i}").as_bytes()
            );
        }
    }
}

#[test]
fn the_folder_opens_once() {
    let dir = Dir::new();
    let db = dir.open();
    assert!(matches!(
        Engine::open(dir.path(), Options::default()),
        Err(Error::Locked(_))
    ));
    drop(db);
    dir.open();
}

#[test]
fn refuses_what_it_cannot_store() {
    let dir = Dir::new();
    let db = dir.open();
    assert!(matches!(
        db.write(WriteBatch::new()),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        db.put(vec![0; 65_536], "x"),
        Err(Error::Invalid(_))
    ));
    db.put(vec![0; 65_535], vec![7; 3 << 20]).unwrap();
    assert_eq!(db.get(vec![0; 65_535]).unwrap().unwrap(), vec![7; 3 << 20]);
}

#[test]
fn readers_never_see_half_a_batch() {
    let dir = Dir::new();
    let db = dir.open();
    let keys: Vec<String> = (0..20).map(|i| format!("k{i}")).collect();
    let save = |n: u32| {
        let mut b = WriteBatch::new();
        for k in &keys {
            b.put(k.as_bytes(), n.to_string());
        }
        db.write(b).unwrap();
    };
    save(0);
    let done = AtomicBool::new(false);
    thread::scope(|s| {
        for _ in 0..3 {
            s.spawn(|| {
                let keys: Vec<&[u8]> = keys.iter().map(|k| k.as_bytes()).collect();
                while !done.load(Ordering::Relaxed) {
                    let got = db.get_many(&keys).unwrap();
                    assert!(got.iter().all(|v| *v == got[0]), "{got:?}");
                }
            });
        }
        (1..500).for_each(save);
        done.store(true, Ordering::Relaxed);
    });
}

#[test]
fn saves_from_many_threads_all_arrive() {
    let dir = Dir::new();
    let db = dir.open();
    thread::scope(|s| {
        for t in 0..8 {
            let db = &db;
            s.spawn(move || {
                for i in 0..200 {
                    db.put(format!("{t}/{i}"), format!("{t}{i}")).unwrap();
                }
            });
        }
    });
    drop(db);
    let db = dir.open();
    assert_eq!(db.len(), 1600);
    assert_eq!(db.report().batches, 1600);
}

#[test]
fn a_file_from_a_later_version_is_refused() {
    let dir = Dir::new();
    dir.open().put("a", "1").unwrap();
    let file = dir.path().join("0000000001.log");
    let mut bytes = fs::read(&file).unwrap();
    bytes[8] = 9;
    fs::write(&file, bytes).unwrap();
    assert!(matches!(
        Engine::open(dir.path(), common::trim()),
        Err(Error::Version { found: 9, .. })
    ));
}

#[test]
fn a_missing_segment_is_an_error() {
    let dir = Dir::new();
    let options = Options {
        segment_bytes: 256,
        ..common::trim()
    };
    let db = Engine::open(dir.path(), options.clone()).unwrap();
    for i in 0..50 {
        db.put(format!("k{i}"), "value").unwrap();
    }
    drop(db);
    fs::remove_file(dir.path().join("0000000002.log")).unwrap();
    assert!(matches!(
        Engine::open(dir.path(), options),
        Err(Error::Corrupt { .. })
    ));
}

#[test]
fn an_index_kept_by_the_caller_is_never_out_of_step() {
    let dir = Dir::new();
    let db = dir.open();
    // The index says what the value is. Both change together or not at all.
    let index = Arc::new(Mutex::new(0u64));
    let stop = AtomicBool::new(false);
    db.put("n", "0").unwrap();
    thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let ((n, at), files) =
                        db.at_one_moment(|| (*index.lock().unwrap(), db.locate("n").unwrap()));
                    thread::yield_now(); // Newer saves don't change what `at` points to.
                    let value = files.read("n", at, <[u8]>::to_vec).unwrap();
                    assert_eq!(value, n.to_string().as_bytes());
                }
            });
        }
        let (tx, rx) = channel();
        for n in 1..=500u64 {
            let (index, tx) = (index.clone(), tx.clone());
            let mut b = WriteBatch::new();
            b.put("n", n.to_string());
            db.write_applied(
                b,
                move || *index.lock().unwrap() = n,
                move |r| {
                    r.unwrap();
                    tx.send(()).unwrap();
                },
            );
            if n % 5 == 0 {
                (0..5).for_each(|_| rx.recv().unwrap());
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    let mut found = db.scan(b"n");
    assert_eq!(found.len(), 1);
    assert_eq!(Some(found.remove(0).1), db.locate("n"));
    assert!(db.scan(b"nn").is_empty());
}

#[test]
fn a_refused_batch_is_answered_in_its_turn() {
    let dir = Dir::new();
    let db = dir.open();
    let (tx, rx) = channel();
    for n in 0..30 {
        let tx = tx.clone();
        let mut b = WriteBatch::new();
        if n % 3 != 1 {
            b.put(format!("k{n}"), "x");
        }
        db.write_with(b, move |r| tx.send((n, r.is_ok())).unwrap());
    }
    let heard: Vec<_> = rx.iter().take(30).collect();
    let expected: Vec<_> = (0..30).map(|n| (n, n % 3 != 1)).collect();
    assert_eq!(heard, expected);
}
