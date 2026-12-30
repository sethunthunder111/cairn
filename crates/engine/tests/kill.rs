//! Kills a process while it saves, opens what it left, and checks that every
//! confirmed save is there, whole, again and again on the same folder.
//!
//! `SCREE_KILLS=1000 cargo test --release --test kill` runs it for longer.

mod common;

use std::{
    env,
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

/// Save `n` of thread `t`: two new keys, one overwritten, one from earlier deleted.
fn save(t: u64, n: u64) -> WriteBatch {
    let mut b = WriteBatch::new();
    b.put(format!("{t}/{n}/a").into_bytes(), value(t, n, "a"));
    b.put(format!("{t}/{n}/b").into_bytes(), value(t, n, "b"));
    b.put(format!("{t}/last").into_bytes(), n.to_string().into_bytes());
    if n > KEEP {
        b.delete(format!("{t}/{}/b", n - KEEP).into_bytes());
    }
    b
}

fn last(db: &Engine, t: u64) -> u64 {
    match db.get(format!("{t}/last")).unwrap() {
        Some(v) => String::from_utf8(v).unwrap().parse().unwrap(),
        None => 0,
    }
}

fn options(durability: Durability) -> Options {
    Options {
        durability,
        segment_bytes: 256 << 10,
        ..trim()
    }
}

fn durability(name: &str) -> Durability {
    match name {
        "strict" => Durability::Strict,
        "relaxed" => Durability::Relaxed(Duration::from_millis(20)),
        _ => Durability::Batch,
    }
}

/// The process that gets killed. Prints each save after it is confirmed.
#[test]
#[ignore = "started by the other tests"]
fn child() {
    let Ok(dir) = env::var("SCREE_KILL_DIR") else {
        return;
    };
    let mode = durability(&env::var("SCREE_KILL_MODE").unwrap());
    let db = Engine::open(dir, options(mode)).unwrap();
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

fn check(dir: &Path, mode: Durability, confirmed: &[u64], started: &[u64]) -> (Vec<u64>, u64) {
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
    for _ in 0..kills {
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
        let until = Instant::now() + Duration::from_micros(rng.below(120_000) as u64);
        thread::sleep(until - Instant::now());
        child.kill().unwrap();
        child.wait().unwrap();
        let (confirmed, _) = reader.join().unwrap();
        let (now, trimmed) = check(dir.path(), durability(mode), &confirmed, &found);
        torn += (trimmed > 0) as u32;
        found = now;
    }
    let saves: u64 = found.iter().sum();
    println!("{mode}: {kills} kills, {saves} saves, {torn} unfinished tails trimmed");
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
