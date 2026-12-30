//! Power cuts, crashes and failing disks, on a disk that is made up.
//!
//! The engine works in a real folder while every step is noted. Then the power goes
//! at some step: of everything that wasn't flushed by then, each sector and each name
//! is on disk or isn't, in any mix. The engine has to open what is left with every
//! confirmed save in it, and nothing by halves. Then it goes on from there, so the
//! next cut also meets what a repair left behind.
//!
//! Set `SCREE_RUNS` for more of them, and `SCREE_SEED` for others. A seed makes the
//! same decisions each time, but the engine's threads can still take turns
//! differently. A failure keeps the folder it is about and says where that is.

mod common;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    env, fs,
    io::ErrorKind,
    ops::Range,
    path::{Path, PathBuf},
    sync::mpsc::channel,
    time::Duration,
};

use common::{Dir, Rng};
use scree_engine::{
    Durability, Engine, Error, Options, Recovery, WriteBatch,
    simulate::{self, FileId, Kind, Step},
};

// ---------------------------------------------------------------- the disk

/// What a disk writes whole or not at all.
const SECTOR: usize = 512;

/// One file: what is certainly on disk, and what may be.
#[derive(Clone, Default)]
struct Data {
    /// As the system shows it.
    now: Vec<u8>,
    /// Per sector, what it held at each step since it was last certain, that first.
    sectors: BTreeMap<usize, Vec<Version>>,
    /// The same for the length. A new file is empty.
    lens: Vec<usize>,
}

#[derive(Clone)]
struct Version {
    bytes: [u8; SECTOR],
    /// Lengths from this one in `lens` on can't go with an older version, because
    /// the file was cut before this sector.
    cut: usize,
    /// A flush failed after this, so none that works later says anything about it.
    doubtful: bool,
}

impl Data {
    fn new() -> Self {
        Self {
            lens: vec![0],
            ..Self::default()
        }
    }

    fn sector(&self, n: usize) -> [u8; SECTOR] {
        let mut bytes = [0; SECTOR];
        let from = (n * SECTOR).min(self.now.len());
        let to = (from + SECTOR).min(self.now.len());
        bytes[..to - from].copy_from_slice(&self.now[from..to]);
        bytes
    }

    fn change(&mut self, from: usize, to: usize, cut: bool, change: impl FnOnce(&mut Vec<u8>)) {
        if from >= to && !cut {
            return;
        }
        let touched = from / SECTOR..to.div_ceil(SECTOR);
        for n in touched.clone() {
            let bytes = self.sector(n);
            self.sectors.entry(n).or_insert_with(|| {
                vec![Version {
                    bytes,
                    cut: 0,
                    doubtful: false,
                }]
            });
        }
        change(&mut self.now);
        self.lens.push(self.now.len());
        for n in touched {
            let version = Version {
                bytes: self.sector(n),
                cut: if cut { self.lens.len() - 1 } else { 0 },
                doubtful: false,
            };
            self.sectors.entry(n).or_default().push(version);
        }
    }

    fn write(&mut self, at: usize, bytes: &[u8]) {
        self.change(at, at + bytes.len(), false, |now| {
            now.resize(now.len().max(at + bytes.len()), 0);
            now[at..at + bytes.len()].copy_from_slice(bytes);
        });
    }

    fn set_len(&mut self, len: usize) {
        let old = self.now.len();
        self.change(len.min(old), old, len < old, |now| now.resize(len, 0));
    }

    fn sync(&mut self) {
        self.lens.drain(..self.lens.len() - 1);
        self.sectors.retain(|_, versions| {
            versions.iter_mut().for_each(|v| v.cut = 0);
            if versions.last().is_some_and(|v| !v.doubtful) {
                versions.drain(..versions.len() - 1);
            }
            versions.len() > 1
        });
    }

    fn sync_failed(&mut self) {
        for versions in self.sectors.values_mut() {
            versions.iter_mut().skip(1).for_each(|v| v.doubtful = true);
        }
    }

    /// `pick(n)` chooses one of `n`, from the oldest to the newest.
    fn after_cut(&self, pick: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
        let len_at = pick(self.lens.len());
        let mut out = self.now.clone();
        out.resize(self.lens[len_at], 0);
        for (&n, versions) in &self.sectors {
            let oldest = versions
                .iter()
                .rposition(|v| v.cut > 0 && v.cut <= len_at)
                .unwrap_or(0);
            let bytes = &versions[oldest + pick(versions.len() - oldest)].bytes;
            let from = (n * SECTOR).min(out.len());
            let to = (from + SECTOR).min(out.len());
            out[from..to].copy_from_slice(&bytes[..to - from]);
        }
        out
    }
}

type Names = BTreeMap<PathBuf, FileId>;
/// A name that is gone, and one that is there now.
type Move = (Option<PathBuf>, Option<(PathBuf, FileId)>);

/// A folder on that disk.
#[derive(Clone, Default)]
struct Disk {
    files: HashMap<FileId, Data>,
    /// As the system shows it.
    names: Names,
    sure: Names,
    /// What happened to the names since.
    moves: Vec<Move>,
}

fn change_names(names: &mut Names, (from, to): &Move) {
    if let Some(from) = from {
        names.remove(from);
    }
    if let Some((to, id)) = to {
        names.insert(to.clone(), *id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cut {
    /// Only the process ends. The system still writes what it was given.
    Process,
    /// Nothing that wasn't flushed is there.
    Clean,
    /// Any mix.
    Torn,
}

impl Disk {
    fn step(&mut self, step: &Step) {
        let name = |p: &Path| PathBuf::from(p.file_name().unwrap());
        let change = match step {
            Step::Create(path, id) => {
                self.files.insert(*id, Data::new());
                (None, Some((name(path), *id)))
            }
            Step::Rename(from, to) => {
                let id = self.names[&name(from)];
                (Some(name(from)), Some((name(to), id)))
            }
            Step::Remove(path) => (Some(name(path)), None),
            Step::SyncDir => {
                self.sure = self.names.clone();
                self.moves.clear();
                return;
            }
            Step::Write(id, at, bytes) => return self.file(*id).write(*at as usize, bytes),
            Step::SetLen(id, len) => return self.file(*id).set_len(*len as usize),
            Step::Sync(id) => return self.file(*id).sync(),
            Step::SyncFailed(id) => return self.file(*id).sync_failed(),
            Step::Note(_) => return,
        };
        change_names(&mut self.names, &change);
        self.moves.push(change);
    }

    fn file(&mut self, id: FileId) -> &mut Data {
        self.files.get_mut(&id).unwrap()
    }

    fn cut(&self, cut: Cut, rng: &mut Rng) -> Self {
        if cut == Cut::Process {
            return self.clone();
        }
        // Sometimes nearly everything is lost, sometimes nearly nothing.
        let luck = rng.below(101);
        let mut pick = |n: usize| match cut {
            Cut::Torn if rng.below(100) < luck => n - 1,
            Cut::Torn => rng.below(n),
            _ => 0,
        };
        let mut sure = self.sure.clone();
        for change in &self.moves {
            if pick(2) == 1 {
                change_names(&mut sure, change);
            }
        }
        let mut files = HashMap::new();
        for id in sure.values() {
            let now = self.files[id].after_cut(&mut pick);
            let data = Data {
                lens: vec![now.len()],
                now,
                sectors: BTreeMap::new(),
            };
            files.insert(*id, data);
        }
        Self {
            files,
            names: sure.clone(),
            sure,
            moves: vec![],
        }
    }

    /// Puts it into a real folder.
    fn make(&self, dir: &Path) -> Vec<(PathBuf, FileId)> {
        fs::remove_dir_all(dir).ok();
        fs::create_dir_all(dir).unwrap();
        let mut known = vec![];
        for (name, id) in &self.names {
            fs::write(dir.join(name), &self.files[id].now).unwrap();
            known.push((dir.join(name), *id));
        }
        known
    }
}

// ---------------------------------------------------------------- the saves

/// What the engine has said about a save, by the time of the cut.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
enum Fate {
    Refused,
    Unknown,
    /// Survives if only the process ends.
    Done,
    Flushed,
}

type State = BTreeMap<String, String>;
type Save = Vec<(String, Option<String>)>;

fn some_save(rng: &mut Rng, id: usize) -> Save {
    // The first one shows which saves are there. It is never replaced.
    let mut save = vec![(format!("save/{id:06}"), Some(String::new()))];
    for _ in 0..rng.below(4) {
        let value = (rng.below(4) > 0).then(|| {
            let most = [30, 300, 3000][rng.below(3)];
            format!("{id}:").repeat(rng.below(most) / 4 + 1)
        });
        save.push((format!("k{}", rng.below(12)), value));
    }
    save
}

/// All saves since the last time the folder was opened, and those from before.
#[derive(Clone, Default)]
struct Expect {
    fates: BTreeMap<usize, Fate>,
}

impl Expect {
    /// Panics if the folder doesn't hold what it has to. Returns the saves it holds.
    fn check(&self, db: &Engine, saves: &[Save], power: bool) -> BTreeSet<usize> {
        let (found, files) = db.at_one_moment(|| db.scan(b""));
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        let state: State = found
            .iter()
            .map(|(k, at)| (text(k), files.read(k, *at, text).unwrap()))
            .collect();
        let there: BTreeSet<usize> = state
            .keys()
            .filter_map(|k| k.strip_prefix("save/")?.parse().ok())
            .collect();
        let sure = if power { Fate::Flushed } else { Fate::Done };
        let last = there.last().copied();
        for (id, fate) in &self.fates {
            if there.contains(id) {
                continue;
            }
            assert!(*fate < sure, "save {id} was confirmed and is gone");
            let hole = *fate > Fate::Refused && Some(*id) < last;
            assert!(!hole, "save {id} is gone, but a later one isn't");
        }
        for id in &there {
            let fate = self.fates.get(id);
            assert!(fate.is_some(), "save {id} came back");
            // A save that failed may still be found, but not under a later one.
            let over = fate == Some(&Fate::Refused)
                && there.range(id + 1..).any(|id| self.fates[id] >= Fate::Done);
            assert!(!over, "save {id} failed, and is there with a later one");
        }
        assert_eq!(db.report().batches, there.len() as u64);

        let mut after = State::new();
        for (key, value) in there.iter().flat_map(|id| &saves[*id]) {
            match value {
                Some(v) => after.insert(key.clone(), v.clone()),
                None => after.remove(key),
            };
        }
        assert!(
            after == state,
            "the saves that are there give other documents: {there:?}, {:?}",
            self.fates
        );
        there
    }
}

const OPENED: u64 = u64::MAX;

fn options(rng: &mut Rng) -> Options {
    Options {
        durability: match rng.below(4) {
            0 => Durability::Strict,
            1 => Durability::Relaxed(Duration::from_secs(60)),
            _ => Durability::Batch,
        },
        recovery: Recovery::TrimTail,
        segment_bytes: 256 << rng.below(8),
        clean_up: rng.below(3) > 0,
    }
}

/// Opens the folder and saves for a while. Returns the saves that were there.
fn work(
    dir: &Path,
    rng: &mut Rng,
    saves: &mut Vec<Save>,
    expect: &Expect,
    power: bool,
    may_fail: bool,
) -> Option<BTreeSet<usize>> {
    let options = options(rng);
    let relaxed = matches!(options.durability, Durability::Relaxed(_));
    let db = match Engine::open(dir, options) {
        Ok(db) => db,
        Err(Error::Io(_) | Error::Full) if may_fail => return None,
        Err(e) => panic!("it doesn't open: {e}"),
    };
    simulate::note(OPENED);
    let before = expect.check(&db, saves, power);
    let (tx, rx) = channel();
    let mut waiting = 0;
    let mut done = 0;
    for _ in 0..rng.below(60) {
        for _ in 0..1 + rng.below(4) {
            let id = saves.len();
            let save = some_save(rng, id);
            let mut b = WriteBatch::new();
            for (key, value) in &save {
                match value {
                    Some(v) => b.put(key, v),
                    None => b.delete(key),
                };
            }
            saves.push(save);
            let tx = tx.clone();
            db.write_with(b, move |r| {
                let fate = match r {
                    Err(_) => Fate::Refused,
                    Ok(_) if relaxed => Fate::Done,
                    Ok(_) => Fate::Flushed,
                };
                simulate::note((id as u64) << 2 | fate as u64);
                tx.send(id).ok();
            });
            waiting += 1;
        }
        if rng.below(3) > 0 {
            for id in rx.iter().take(waiting) {
                done = id + 1;
            }
            waiting = 0;
            if relaxed && rng.below(4) == 0 && db.sync().is_ok() {
                // It says so for every save that was done by then.
                simulate::note((done as u64) << 32);
            }
        }
        if rng.below(12) == 0 {
            db.clean_up().ok();
        }
    }
    Some(before)
}

/// What the notes up to a cut say about each save.
fn fates(steps: &[Step], before: &Option<BTreeSet<usize>>, saves: Range<usize>) -> Option<Expect> {
    let mut notes = steps.iter().filter_map(|s| match s {
        Step::Note(n) => Some(*n),
        _ => None,
    });
    notes.next().filter(|n| *n == OPENED)?;
    let mut fates: BTreeMap<usize, Fate> = BTreeMap::new();
    // Opening a folder flushes what it finds.
    for id in before.as_ref()? {
        fates.insert(*id, Fate::Flushed);
    }
    for id in saves {
        fates.insert(id, Fate::Unknown);
    }
    for n in notes {
        if n >> 32 > 0 {
            for (_, fate) in fates.range_mut(..(n >> 32) as usize) {
                if *fate == Fate::Done {
                    *fate = Fate::Flushed;
                }
            }
            continue;
        }
        let fate = [Fate::Refused, Fate::Unknown, Fate::Done, Fate::Flushed][n as usize & 3];
        fates.insert(n as usize >> 2, fate);
    }
    Some(Expect { fates })
}

/// Fails now and then: once, or from some step on.
fn failing(mut rng: Rng) -> simulate::Fails {
    let rarely = 10 << rng.below(5);
    let forever = rng.below(3) == 0;
    let mut failing = None;
    Box::new(move |kind| {
        if failing.is_none() && rng.below(rarely) == 0 {
            failing = Some([ErrorKind::StorageFull, ErrorKind::Other][rng.below(2)]);
        }
        let error = if forever { failing } else { failing.take() };
        // A full disk still flushes, renames and removes.
        let takes_room = matches!(kind, Kind::Create | Kind::Write);
        error.filter(|e| *e != ErrorKind::StorageFull || takes_room)
    })
}

#[test]
fn nothing_confirmed_is_lost() {
    let number = |name: &str, or: u64| env::var(name).map_or(or, |v| v.parse().unwrap());
    let (runs, seed) = (number("SCREE_RUNS", 300), number("SCREE_SEED", 1));
    let (mut cuts, mut trims) = (0, 0);
    for seed in seed..seed + runs {
        let folder = Dir::new();
        let (dir, copy) = (folder.path().join("live"), folder.path().join("copy"));
        let mut rng = Rng(seed);
        let mut disk = Disk::default();
        let mut files = 0;
        let mut saves: Vec<Save> = vec![];
        let mut expect = Expect::default();
        let mut power = true;
        let tell = Tell(seed, folder.path().into());
        for _ in 0..1 + rng.below(5) {
            let may_fail = rng.below(3) == 0;
            let known = disk.make(&dir);
            let fails = may_fail.then(|| failing(Rng(rng.next())));
            simulate::start(&known, files, fails).unwrap();
            let first = saves.len();
            let before = work(&dir, &mut rng, &mut saves, &expect, power, may_fail);
            let (steps, count) = simulate::stop();
            files = count;

            // Many cuts of the same work, and then on from the last one.
            let tries = 8;
            let mut points: Vec<usize> = (0..tries).map(|_| rng.below(steps.len() + 1)).collect();
            points.sort_unstable();
            let next = rng.below(tries);
            let mut at = 0;
            let mut go_on = None;
            for (n, point) in points.into_iter().enumerate() {
                steps[at..point].iter().for_each(|s| disk.step(s));
                at = point;
                let cut = [Cut::Process, Cut::Clean, Cut::Torn, Cut::Torn][rng.below(4)];
                let left = disk.cut(cut, &mut rng);
                let known = fates(&steps[..point], &before, first..saves.len());
                // If it was still being opened, the cut before this one counts too.
                let cut_power = cut != Cut::Process || (known.is_none() && power);
                let known = known.unwrap_or_else(|| expect.clone());
                left.make(&copy);
                if env::var("SCREE_SHOW").is_ok() {
                    println!(
                        "{cut:?} cut at {point} of {}: {:?}",
                        steps.len(),
                        known.fates
                    );
                    for s in &steps[..point] {
                        match s {
                            Step::Write(f, at, b) => println!("  Write({f}, {at}, {})", b.len()),
                            Step::Note(n) if *n == OPENED => println!("  opened"),
                            Step::Note(n) if n >> 32 > 0 => println!("  flushed to {}", n >> 32),
                            Step::Note(n) => println!("  save {} {}", n >> 2, n & 3),
                            s => println!("  {s:?}"),
                        }
                    }
                }
                let options = Options {
                    clean_up: false,
                    recovery: Recovery::TrimTail,
                    ..Options::default()
                };
                let db = Engine::open(&copy, options);
                let db = db.unwrap_or_else(|e| panic!("after a {cut:?} cut, it doesn't open: {e}"));
                known.check(&db, &saves, cut_power);
                cuts += 1;
                trims += (db.report().trimmed_bytes > 0) as u64;
                if n == next {
                    go_on = Some((left, known, cut_power));
                }
            }
            (disk, expect, power) = go_on.unwrap();
        }
        std::mem::forget(tell);
    }
    println!("{cuts} cuts, {trims} with an unfinished save at the end");
}

/// Says which run failed.
struct Tell(u64, PathBuf);

impl Drop for Tell {
    fn drop(&mut self) {
        let kept = env::temp_dir().join(format!("scree-power-{}", self.0));
        fs::remove_dir_all(&kept).ok();
        fs::rename(&self.1, &kept).ok();
        eprintln!(
            "SCREE_SEED={} SCREE_RUNS=1, folder in {}",
            self.0,
            kept.display()
        );
    }
}
