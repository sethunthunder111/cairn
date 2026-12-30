//! Kills a process while it saves, opens what it left, and checks that every
//! confirmed save is there, whole, again and again on the same folder.
//!
//! `SCREE_KILLS=1000 cargo test --release --test kill` runs it for longer.

mod common;

use std::{
    collections::BTreeMap,
    env, fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

use common::{Dir, Rng, trim};
use scree_engine::{Durability, Engine, Options, WriteBatch};

const THREADS: u64 = 8;
const KEEP: u64 = 10;

fn value(t: u64, n: u64, part: &str) -> Vec<u8> {
    let mut rng = Rng((t + 1) << 32 | (n + 1));
    let len = rng.below(300);
    let mut v = format!("{t}/{n}/{part}/").into_bytes();
    v.extend((0..len).map(|_| rng.next() as u8));
    v
}

const SLOTS: u64 = 40;

/// Save `n` of thread `t` in the clean-up test: almost everything is replaced or
/// deleted soon, and a few values stay for long.
fn churn(t: u64, n: u64) -> WriteBatch {
    let mut b = WriteBatch::new();
    b.put(format!("{t}/s{}", n % SLOTS), value(t, n, "s"));
    b.delete(format!("{t}/s{}", (n * 7 + 3) % SLOTS));
    if n.is_multiple_of(50) {
        b.put(format!("{t}/k{}", n / 50 % 100), value(t, n, "k"));
    }
    b.put(format!("{t}/last"), n.to_string());
    b
}

/// What thread `t` has after save `n`.
fn after_churn(t: u64, n: u64) -> BTreeMap<String, Vec<u8>> {
    let mut all = BTreeMap::new();
    for n in n.saturating_sub(50 * 100 + 50) + 1..=n {
        all.insert(format!("{t}/s{}", n % SLOTS), value(t, n, "s"));
        all.remove(&format!("{t}/s{}", (n * 7 + 3) % SLOTS));
        if n.is_multiple_of(50) {
            all.insert(format!("{t}/k{}", n / 50 % 100), value(t, n, "k"));
        }
    }
    if n > 0 {
        all.insert(format!("{t}/last"), n.to_string().into());
    }
    all
}

/// Save `n` of thread `t`: two new keys, one overwritten, one from earlier deleted.
fn save(t: u64, n: u64) -> WriteBatch {
    let mut b = WriteBatch::new();
    b.put(format!("{t}/{n}/a"), value(t, n, "a"));
    b.put(format!("{t}/{n}/b"), value(t, n, "b"));
    b.put(format!("{t}/last"), n.to_string());
    if n > KEEP {
        b.delete(format!("{t}/{}/b", n - KEEP));
    }
    b
}

fn last(db: &Engine, t: u64) -> u64 {
    match db.get(format!("{t}/last")).unwrap() {
        Some(v) => String::from_utf8(v).unwrap().parse().unwrap(),
        None => 0,
    }
}

fn options(mode: &str) -> Options {
    Options {
        durability: match mode {
            "strict" => Durability::Strict,
            "relaxed" | "relaxed churn" => Durability::Relaxed(Duration::from_millis(20)),
            _ => Durability::Batch,
        },
        // Small ones, so that there is always something to clean up.
        segment_bytes: if mode.ends_with("churn") {
            16 << 10
        } else {
            256 << 10
        },
        ..trim()
    }
}

/// The process that gets killed. Prints each save after it is confirmed.
#[test]
#[ignore = "started by the other tests"]
fn child() {
    let Ok(dir) = env::var("SCREE_KILL_DIR") else {
        return;
    };
    let mode = env::var("SCREE_KILL_MODE").unwrap();
    let save = if mode.ends_with("churn") { churn } else { save };
    let db = Engine::open(dir, options(&mode)).unwrap();
    thread::scope(|s| {
        for t in 0..THREADS {
            let db = &db;
            s.spawn(move || {
                let mut n = last(db, t);
                loop {
                    n += 1;
                    db.write(save(t, n)).unwrap();
                    let line = format!("saved {t} {n}\n");
                    std::io::stdout().write_all(line.as_bytes()).unwrap();
                }
            });
        }
    });
}

fn check_churn(dir: &Path, mode: &str, confirmed: &[u64]) -> (Vec<u64>, u64) {
    // Without cleaning, so that what is checked is what the crash left.
    let db = Engine::open(
        dir,
        Options {
            clean_up: false,
            ..options(mode)
        },
    )
    .unwrap();
    let mut found = vec![];
    let mut expected = BTreeMap::new();
    for t in 0..THREADS {
        let l = last(&db, t);
        let c = confirmed[t as usize];
        assert!(l >= c, "thread {t}: save {c} was confirmed, found {l}");
        expected.append(&mut after_churn(t, l));
        found.push(l);
    }
    for (key, value) in &expected {
        assert_eq!(db.get(key).unwrap().as_ref(), Some(value), "{key}");
    }
    assert_eq!(db.len(), expected.len(), "a deleted key came back");
    let live: usize = expected.iter().map(|(k, v)| 24 + k.len() + v.len()).sum();
    assert_eq!(db.usage().live, live as u64);
    (found, db.report().trimmed_bytes)
}

fn check(dir: &Path, mode: &str, confirmed: &[u64], started: &[u64]) -> (Vec<u64>, u64) {
    if mode.ends_with("churn") {
        return check_churn(dir, mode, confirmed);
    }
    let db = Engine::open(dir, options(mode)).unwrap();
    let mut found = vec![];
    let mut keys = 0;
    for t in 0..THREADS {
        let l = last(&db, t);
        let c = confirmed[t as usize];
        assert!(l >= c, "thread {t}: save {c} was confirmed, found {l}");
        // Earlier rounds checked the older saves; look at a window of those too.
        let from = started[t as usize].saturating_sub(200).max(1);
        for n in from..=l {
            let a = db.get(format!("{t}/{n}/a")).unwrap();
            assert_eq!(a.unwrap(), value(t, n, "a"));
            let b = db.get(format!("{t}/{n}/b")).unwrap();
            let kept = n + KEEP > l;
            assert_eq!(b, kept.then(|| value(t, n, "b")), "{t}/{n}/b of {l}");
        }
        for part in ["a", "b"] {
            assert!(!db.contains(format!("{t}/{}/{part}", l + 1)), "half a save");
        }
        keys += if l > 0 { l + l.min(KEEP) + 1 } else { 0 };
        found.push(l);
    }
    assert_eq!(db.len() as u64, keys);
    (found, db.report().trimmed_bytes)
}

/// Whether there is a pack without its final name, or one next to files it stands for.
fn halfway_through_a_clean_up(dir: &Path) -> bool {
    let names = fs::read_dir(dir).unwrap();
    let names: Vec<_> = names
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != "LOCK")
        .collect();
    let covered = |pack: &String| {
        let ids = pack.strip_suffix(".pack").and_then(|p| p.split_once('-'));
        ids.is_some_and(|(first, last)| {
            let inside = |n: &&String| *n != pack && n[..10] >= *first && n[..10] <= *last;
            names.iter().any(|n| inside(&n) && !n.ends_with(".trimmed"))
        })
    };
    names.iter().any(|n| n.ends_with(".pack.new") || covered(n))
}

fn kill_loop(mode: &str) {
    let kills: u32 = env::var("SCREE_KILLS").map_or(25, |v| v.parse().unwrap());
    let seed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    println!("seed {seed}");
    let mut rng = Rng(seed | 1);
    let dir = Dir::new();
    let mut found = vec![0; THREADS as usize];
    let mut torn = 0;
    let mut halfway = 0;
    let churns = mode.ends_with("churn");
    let mut n = 0;
    // On a slow disk it can take a while until a clean-up is cut off.
    while n < kills || (churns && halfway == 0 && n < kills * 20) {
        let longest = 120_000 * (1 + n / kills) as usize;
        n += 1;
        let mut child = Command::new(env::current_exe().unwrap())
            .args(["child", "--exact", "--ignored", "--nocapture"])
            .env("SCREE_KILL_DIR", dir.path())
            .env("SCREE_KILL_MODE", mode)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        // Reads until the pipe closes, so nothing the child confirmed is missed.
        let reader = thread::spawn(move || {
            let mut confirmed = vec![0u64; THREADS as usize];
            let mut lines = 0;
            for line in out.lines().map_while(Result::ok) {
                let mut words = line.split(' ');
                if words.next() == Some("saved")
                    && let (Some(t), Some(n)) = (words.next(), words.next())
                {
                    // A line cut short reads as an earlier save, which is harmless.
                    let (t, n) = (t.parse::<usize>().unwrap(), n.parse().unwrap_or(0));
                    confirmed[t] = confirmed[t].max(n);
                    lines += 1;
                }
            }
            (confirmed, lines)
        });
        let until = Instant::now() + Duration::from_micros(rng.below(longest) as u64);
        thread::sleep(until - Instant::now());
        child.kill().unwrap();
        child.wait().unwrap();
        let (confirmed, _) = reader.join().unwrap();
        halfway += halfway_through_a_clean_up(dir.path()) as u32;
        let (now, trimmed) = check(dir.path(), mode, &confirmed, &found);
        torn += (trimmed > 0) as u32;
        found = now;
    }
    let saves: u64 = found.iter().sum();
    println!(
        "{mode}: {n} kills, {saves} saves, {torn} unfinished tails trimmed, {halfway} clean-ups cut off"
    );
    if churns {
        assert!(
            halfway > 0,
            "no clean-up was cut off, so that wasn't tested"
        );
    }
    assert!(saves > 0, "nothing was saved, so nothing was tested");
}

#[test]
fn killed_while_saving_in_groups() {
    kill_loop("batch");
}

#[test]
fn killed_while_saving_one_flush_each() {
    kill_loop("strict");
}

#[test]
fn killed_with_flushes_on_a_timer() {
    kill_loop("relaxed");
}

#[test]
fn killed_while_cleaning_up() {
    kill_loop("churn");
}

#[test]
fn killed_while_cleaning_up_with_flushes_on_a_timer() {
    kill_loop("relaxed churn");
}
