//! C4-1: a simulated disk that can lose power.
//!
//! Spec: `exercises/c4-1.md`. Run with `cargo test --test c4_1`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::rng`).
//!
//! What a power loss leaves is random, so most tests here run many seeds. They check that every
//! outcome the spec allows turns up, and that no other one ever does.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Debug;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrite::rng::Rng;
use ferrite::{Engine, Options, RealStorage, SimulatedDisk, SimulatedStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

/// Enough that an outcome with a 1% chance is all but certain to turn up: 0.99^2000 is 2 * 10^-9.
const SEEDS: u64 = 2_000;
const SECTOR: usize = 512;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c4-1-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// `n` bytes, none of them zero, so that a zero in a file is always a hole.
fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251 + 1) as u8).collect()
}

fn kind<T: Debug>(result: io::Result<T>) -> io::ErrorKind {
    result.expect_err("expected an error").kind()
}

/// Creates `name` holding `data`. Syncs nothing.
fn write(storage: &mut SimulatedStorage, name: &str, data: &[u8]) {
    let mut file = storage.create(name).unwrap();
    storage.append(&mut file, data).unwrap();
}

/// Creates `name` holding `data`, and syncs the file but not the directory.
fn write_synced(storage: &mut SimulatedStorage, name: &str, data: &[u8]) {
    write(storage, name, data);
    let file = storage.open(name).unwrap();
    storage.sync(&file).unwrap();
}

/// Creates `name` holding `data`, durably.
fn write_durable(storage: &mut SimulatedStorage, name: &str, data: &[u8]) {
    write_synced(storage, name, data);
    storage.sync_dir().unwrap();
}

/// The bytes of `name`, or `None` if there's no such file.
fn read(storage: &mut SimulatedStorage, name: &str) -> Option<Vec<u8>> {
    let file = match storage.open(name) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => panic!("open {name}: {e}"),
    };
    let mut buf = vec![0; storage.size(&file).unwrap() as usize];
    storage.read_at(&file, 0, &mut buf).unwrap();
    Some(buf)
}

/// Every file and its bytes.
fn contents(storage: &mut SimulatedStorage) -> BTreeMap<String, Vec<u8>> {
    let names = storage.list().unwrap();
    names
        .into_iter()
        .map(|name| {
            let bytes = read(storage, &name).expect("list names a file that open can't find");
            (name, bytes)
        })
        .collect()
}

/// Runs `calls` on a fresh disk, cuts the power, and returns the disk's next storage.
fn after_power_loss(seed: u64, calls: impl Fn(&mut SimulatedStorage)) -> SimulatedStorage {
    let disk = SimulatedDisk::new(seed);
    let mut storage = disk.storage();
    calls(&mut storage);
    disk.power_loss();
    disk.storage()
}

/// Every outcome `calls` can have across `SEEDS` seeds, as `look` describes them.
fn outcomes<T: Ord>(
    calls: impl Fn(&mut SimulatedStorage),
    look: impl Fn(&mut SimulatedStorage) -> T,
) -> BTreeSet<T> {
    (0..SEEDS)
        .map(|seed| look(&mut after_power_loss(seed, &calls)))
        .collect()
}

/// How many bytes of each sector of `data`, appended at `offset`, are in `file`. Panics if a
/// sector holds anything but a first part of its data and then zeros.
fn kept_per_sector(file: &[u8], offset: usize, data: &[u8]) -> Vec<(usize, usize)> {
    let mut kept = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let len = (SECTOR - (offset + at) % SECTOR).min(data.len() - at);
        let wrote = &data[at..at + len];
        let start = (offset + at).min(file.len());
        let found = &file[start..(offset + at + len).min(file.len())];
        let n = found.iter().zip(wrote).take_while(|(a, b)| a == b).count();
        assert!(
            found[n..].iter().all(|&b| b == 0),
            "the sector at {} holds {n} of its {len} bytes, then something other than zeros",
            offset + at
        );
        kept.push((n, len));
        at += len;
    }
    kept
}

// ---------------------------------------------------------------------------
// R1: the random numbers

#[test]
fn r1_the_reference_sequence() {
    // Computed with Sebastiano Vigna's splitmix64.c.
    for (seed, expected) in [
        (
            0,
            [
                0xE220_A839_7B1D_CDAF,
                0x6E78_9E6A_A1B9_65F4,
                0x06C4_5D18_8009_454F,
            ],
        ),
        (
            1_234_567,
            [
                0x599E_D017_FB08_FC85,
                0x2C73_F084_5854_0FA5,
                0x883E_BCE5_A3F2_7C77,
            ],
        ),
        (
            u64::MAX,
            [
                0xE4D9_7177_1B65_2C20,
                0xE99F_F867_DBF6_82C9,
                0x382F_F84C_B272_81E9,
            ],
        ),
    ] {
        let mut rng = Rng::new(seed);
        for n in expected {
            assert_eq!(rng.next_u64(), n, "seed {seed}");
        }
    }
}

#[test]
fn r1_below_stays_below_and_reaches_everything() {
    let mut rng = Rng::new(1);
    for n in [1, 2, 3, 7, 100] {
        let seen: BTreeSet<u64> = (0..10_000).map(|_| rng.below(n)).collect();
        assert_eq!(seen, (0..n).collect(), "below({n})");
    }
}

// ---------------------------------------------------------------------------
// R2: the same as a real directory, while the power is on

/// What a call returned, in a form two storages can be compared by.
fn outcome<T>(result: io::Result<T>) -> Result<T, io::ErrorKind> {
    result.map_err(|e| e.kind())
}

fn read_some<S: Storage>(
    storage: &S,
    file: &S::File,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, io::ErrorKind> {
    let mut buf = vec![0; len];
    outcome(storage.read_at(file, offset, &mut buf)).map(|()| buf)
}

#[test]
fn r2_random_calls_return_what_a_real_directory_returns() {
    const NAMES: [&str; 7] = ["a", "b", "c", "d", "", "..", "x/y"];
    for seed in 0..60 {
        let mut rng = Rng::new(seed);
        let dir = TempDir::new();
        let mut real = RealStorage::new(&dir.0);
        let mut sim = SimulatedDisk::new(seed).storage();
        // The same file, open in both. Some of them are removed or replaced later on, and a real
        // file that's open can still be used then.
        let mut open: Vec<(fs::File, <SimulatedStorage as Storage>::File)> = Vec::new();
        for step in 0..150 {
            let name = NAMES[rng.below(7) as usize];
            let to = NAMES[rng.below(7) as usize];
            let len = rng.below(1_200) as usize;
            let what = format!("seed {seed}, step {step}");
            match rng.below(10) {
                call @ 0..=2 => {
                    let (a, b) = if call == 0 {
                        (real.create(name), sim.create(name))
                    } else {
                        (real.open(name), sim.open(name))
                    };
                    let call = if call == 0 { "create" } else { "open" };
                    match (a, b) {
                        (Ok(a), Ok(b)) => open.push((a, b)),
                        (a, b) => assert_eq!(
                            outcome(a.map(|_| ())),
                            outcome(b.map(|_| ())),
                            "{what}: {call} {name:?}"
                        ),
                    }
                }
                3 => assert_eq!(
                    outcome(real.rename(name, to)),
                    outcome(sim.rename(name, to)),
                    "{what}: rename {name:?} to {to:?}"
                ),
                4 => assert_eq!(
                    outcome(real.remove(name)),
                    outcome(sim.remove(name)),
                    "{what}: remove {name:?}"
                ),
                call if !open.is_empty() => {
                    let i = rng.below(open.len() as u64) as usize;
                    let (a, b) = &mut open[i];
                    match call {
                        5 | 6 => {
                            let data = bytes(len);
                            real.append(a, &data).unwrap();
                            sim.append(b, &data).unwrap();
                        }
                        7 => {
                            real.truncate(a, len as u64).unwrap();
                            sim.truncate(b, len as u64).unwrap();
                        }
                        8 => {
                            // Changes nothing that a call can see. The real one is slow.
                            sim.sync(b).unwrap();
                            sim.sync_dir().unwrap();
                        }
                        _ => {
                            let offset = rng.below(1_500);
                            assert_eq!(
                                read_some(&real, a, offset, len + 1),
                                read_some(&sim, b, offset, len + 1),
                                "{what}: read_at {offset}, {} bytes",
                                len + 1
                            );
                        }
                    }
                }
                _ => {}
            }
            assert_eq!(real.list().unwrap(), sim.list().unwrap(), "{what}: list");
            for (a, b) in &open {
                let size = real.size(a).unwrap();
                assert_eq!(size, sim.size(b).unwrap(), "{what}: size");
                assert_eq!(
                    read_some(&real, a, 0, size as usize),
                    read_some(&sim, b, 0, size as usize),
                    "{what}: a file's bytes"
                );
            }
        }
    }
}

#[test]
fn r2_one_lock_at_a_time() {
    let disk = SimulatedDisk::new(1);
    let mut first = disk.storage();
    let mut second = disk.storage();
    assert_eq!(first.list().unwrap(), Vec::<String>::new());
    first.lock().unwrap();
    assert_eq!(first.list().unwrap(), ["LOCK"], "`lock` creates LOCK");
    assert_eq!(kind(second.lock()), io::ErrorKind::WouldBlock);
    drop(second);
    assert_eq!(
        kind(disk.storage().lock()),
        io::ErrorKind::WouldBlock,
        "dropping a storage that never got the lock doesn't release it"
    );
    drop(first);
    disk.storage().lock().unwrap();
}

// ---------------------------------------------------------------------------
// R3: what a power loss does to a file's bytes

#[test]
fn r3_a_process_crash_loses_nothing_and_syncs_nothing() {
    let mut kept = BTreeSet::new();
    for seed in 0..SEEDS {
        let disk = SimulatedDisk::new(seed);
        let mut storage = disk.storage();
        write_durable(&mut storage, "a", b"");
        let mut file = storage.open("a").unwrap();
        storage.append(&mut file, b"unsynced").unwrap();
        // The process dies. The page cache doesn't.
        drop(storage);
        let mut storage = disk.storage();
        assert_eq!(read(&mut storage, "a").unwrap(), b"unsynced");
        // Now the power goes, and that write was never synced.
        disk.power_loss();
        kept.insert(read(&mut disk.storage(), "a").unwrap() == b"unsynced");
    }
    assert_eq!(kept, BTreeSet::from([false, true]));
}

#[test]
fn r3_synced_bytes_always_survive() {
    let data = bytes(3_000);
    for seed in 0..SEEDS {
        let mut storage = after_power_loss(seed, |storage| {
            write_durable(storage, "a", &data[..1_000]);
            let mut file = storage.open("a").unwrap();
            storage.append(&mut file, &data[1_000..2_000]).unwrap();
            storage.sync(&file).unwrap();
            storage.append(&mut file, &data[2_000..]).unwrap();
        });
        let file = read(&mut storage, "a").expect("a durable name");
        assert!(file.len() >= 2_000, "seed {seed}: {} bytes", file.len());
        assert!(file[..2_000] == data[..2_000], "seed {seed}");
    }
}

#[test]
fn r3_an_unsynced_append_is_lost_torn_or_holed() {
    // 500 bytes are durable. The 1,600 after them touch five sectors, the first and the last
    // only in part: 12, 512, 512, 512 and 52 bytes.
    let data = bytes(2_100);
    let (synced, unsynced) = data.split_at(500);
    let mut seen = BTreeSet::new();
    for seed in 0..SEEDS {
        let mut storage = after_power_loss(seed, |storage| {
            write_durable(storage, "a", synced);
            let mut file = storage.open("a").unwrap();
            storage.append(&mut file, unsynced).unwrap();
        });
        let file = read(&mut storage, "a").unwrap();
        assert!((500..=2_100).contains(&file.len()), "{}", file.len());
        assert!(file[..500] == *synced, "seed {seed}: synced bytes changed");
        let kept = kept_per_sector(&file, 500, unsynced);
        assert_eq!(kept.len(), 5);
        let last = kept.iter().rposition(|&(n, _)| n > 0);
        if kept.iter().all(|&(n, len)| n == len) {
            seen.insert("all of it");
        }
        if file.len() == 500 {
            seen.insert("none of it");
        }
        if kept.iter().any(|&(n, len)| 0 < n && n < len) {
            seen.insert("a torn sector");
        }
        if last.is_some_and(|last| kept[..last].iter().any(|&(n, _)| n == 0)) {
            seen.insert("a later sector without an earlier one");
        }
        if file.len() > 500 && file.last() == Some(&0) {
            seen.insert("the length without the bytes");
        }
    }
    assert_eq!(
        seen,
        BTreeSet::from([
            "all of it",
            "none of it",
            "a torn sector",
            "a later sector without an earlier one",
            "the length without the bytes",
        ])
    );
}

#[test]
fn r3_a_long_append_can_survive_whole_or_vanish() {
    // 200 sectors. If each one were kept or lost on its own coin, no run would ever keep them
    // all, and that's the outcome where an unacknowledged write is found after a crash.
    let data = bytes(200 * SECTOR);
    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", b"");
            let mut file = storage.open("a").unwrap();
            storage.append(&mut file, &data).unwrap();
        },
        |storage| {
            let file = read(storage, "a").unwrap();
            match file.len() {
                0 => "none",
                _ if file == data => "all",
                _ => "some",
            }
        },
    );
    assert_eq!(seen, BTreeSet::from(["all", "none", "some"]));
}

#[test]
fn r3_appends_are_lost_independently() {
    let (a, b) = (bytes(SECTOR), bytes(2 * SECTOR)[SECTOR..].to_vec());
    let seen = outcomes(
        |storage| {
            write_durable(storage, "f", b"");
            let mut file = storage.open("f").unwrap();
            storage.append(&mut file, &a).unwrap();
            storage.append(&mut file, &b).unwrap();
        },
        |storage| {
            let file = read(storage, "f").unwrap();
            let first = file.get(..SECTOR) == Some(&a[..]);
            let second = file.get(SECTOR..) == Some(&b[..]);
            (first, second)
        },
    );
    assert_eq!(
        seen,
        BTreeSet::from([(false, false), (false, true), (true, false), (true, true)])
    );
}

#[test]
fn r3_an_unsynced_truncate_is_kept_or_lost() {
    let data = bytes(1_000);
    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", &data);
            let mut file = storage.open("a").unwrap();
            storage.truncate(&mut file, 300).unwrap();
        },
        |storage| {
            let file = read(storage, "a").unwrap();
            assert!(file == data[..file.len()]);
            file.len()
        },
    );
    assert_eq!(seen, BTreeSet::from([300, 1_000]));
}

#[test]
fn r3_an_append_can_survive_without_the_truncate_before_it() {
    // The append was made at 300. If the truncate is lost, it lands at 300 all the same, in the
    // middle of the old bytes. This is why recovery syncs after it cuts a log's tail.
    let old = bytes(1_000);
    let new = [0xFF; 100];
    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", &old);
            let mut file = storage.open("a").unwrap();
            storage.truncate(&mut file, 300).unwrap();
            storage.append(&mut file, &new).unwrap();
        },
        |storage| {
            let file = read(storage, "a").unwrap();
            assert!(file[..300] == old[..300], "the bytes before the cut");
            if file.len() > 400 {
                assert_eq!(file.len(), 1_000);
                assert!(file[400..] == old[400..], "the bytes after the append");
            }
            (file.len() > 400, file[300..].starts_with(&new))
        },
    );
    assert_eq!(
        seen,
        BTreeSet::from([(false, false), (false, true), (true, false), (true, true)]),
        "(the truncate was lost, the append survived)"
    );
}

#[test]
fn r3_sync_covers_one_file() {
    let data = bytes(100);
    let seen = outcomes(
        |storage| {
            write(storage, "a", &data);
            write(storage, "b", &data);
            storage.sync_dir().unwrap();
            let file = storage.open("a").unwrap();
            storage.sync(&file).unwrap();
        },
        |storage| {
            assert!(read(storage, "a").unwrap() == data, "a was synced");
            read(storage, "b").unwrap() == data
        },
    );
    assert_eq!(seen, BTreeSet::from([false, true]), "b wasn't");
}

// ---------------------------------------------------------------------------
// R4: what a power loss does to names

#[test]
fn r4_a_synced_file_can_vanish_until_the_directory_is_synced() {
    let data = bytes(100);
    let look = |storage: &mut SimulatedStorage| {
        let file = read(storage, "a");
        assert!(file.as_ref().is_none_or(|file| *file == data));
        file.is_some()
    };
    let seen = outcomes(|storage| write_synced(storage, "a", &data), look);
    assert_eq!(seen, BTreeSet::from([false, true]), "without `sync_dir`");
    let seen = outcomes(|storage| write_durable(storage, "a", &data), look);
    assert_eq!(seen, BTreeSet::from([true]), "with `sync_dir`");
}

#[test]
fn r4_sync_dir_covers_names_and_not_bytes() {
    let data = bytes(100);
    let seen = outcomes(
        |storage| {
            write(storage, "a", &data);
            storage.sync_dir().unwrap();
        },
        |storage| read(storage, "a").expect("a durable name") == data,
    );
    assert_eq!(seen, BTreeSet::from([false, true]));
}

#[test]
fn r4_name_changes_are_lost_independently() {
    let seen = outcomes(
        |storage| {
            write_synced(storage, "a", b"");
            write_synced(storage, "b", b"");
        },
        |storage| storage.list().unwrap(),
    );
    let all = [vec![], vec!["a"], vec!["b"], vec!["a", "b"]];
    let all = all.map(|names| names.into_iter().map(String::from).collect::<Vec<_>>());
    assert_eq!(seen, BTreeSet::from(all));
}

#[test]
fn r4_a_rename_happens_or_doesnt() {
    // The way to replace a file: write the new one under another name, sync, rename over.
    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", b"old");
            write_durable(storage, "a.tmp", b"new");
            storage.rename("a.tmp", "a").unwrap();
        },
        contents,
    );
    let file = |name: &str, bytes: &[u8]| (name.to_string(), bytes.to_vec());
    assert_eq!(
        seen,
        BTreeSet::from([
            BTreeMap::from([file("a", b"old"), file("a.tmp", b"new")]),
            BTreeMap::from([file("a", b"new")]),
        ]),
        "never neither, never both names for one file, never a mix"
    );
}

#[test]
fn r4_a_rename_can_survive_without_the_bytes_or_the_create() {
    // The same, without either sync before the rename.
    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", b"old");
            write(storage, "a.tmp", b"new");
            storage.rename("a.tmp", "a").unwrap();
        },
        contents,
    );
    let has = |a: &[u8], tmp: Option<&[u8]>| {
        seen.iter().any(|files| {
            files["a"] == a && files.get("a.tmp").map(Vec::as_slice) == tmp && files.len() <= 2
        })
    };
    assert!(has(b"", None), "the rename without the bytes: a is empty");
    assert!(has(b"new", None), "the rename and the bytes");
    assert!(has(b"old", None), "neither the create nor the rename");
    assert!(has(b"old", Some(b"new")), "the create without the rename");
}

#[test]
fn r4_a_remove_can_be_undone() {
    let data = bytes(1_000);
    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", &data);
            storage.remove("a").unwrap();
        },
        |storage| {
            let file = read(storage, "a");
            assert!(file.as_ref().is_none_or(|file| *file == data));
            file.is_some()
        },
    );
    assert_eq!(seen, BTreeSet::from([false, true]), "without `sync_dir`");

    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", &data);
            storage.remove("a").unwrap();
            storage.sync_dir().unwrap();
        },
        |storage| storage.list().unwrap().len(),
    );
    assert_eq!(seen, BTreeSet::from([0]), "with `sync_dir`");
}

#[test]
fn r4_a_name_used_again_is_another_file() {
    let seen = outcomes(
        |storage| {
            write_durable(storage, "a", b"first");
            storage.remove("a").unwrap();
            write_synced(storage, "a", b"second");
        },
        |storage| read(storage, "a"),
    );
    assert_eq!(
        seen,
        BTreeSet::from([None, Some(b"first".to_vec()), Some(b"second".to_vec())])
    );
}

// ---------------------------------------------------------------------------
// R5: a power loss ends the process

#[test]
fn r5_every_call_from_before_the_power_loss_fails() {
    let disk = SimulatedDisk::new(1);
    let mut old = disk.storage();
    write_durable(&mut old, "a", b"1");
    let mut file = old.open("a").unwrap();
    disk.power_loss();

    let mut buf = [0; 1];
    assert!(old.read_at(&file, 0, &mut buf).is_err(), "read_at");
    assert!(old.size(&file).is_err(), "size");
    assert!(old.list().is_err(), "list");
    assert!(old.append(&mut file, b"2").is_err(), "append");
    assert!(old.truncate(&mut file, 0).is_err(), "truncate");
    assert!(old.sync(&file).is_err(), "sync");
    assert!(old.create("b").is_err(), "create");
    assert!(old.open("a").is_err(), "open");
    assert!(old.rename("a", "b").is_err(), "rename");
    assert!(old.remove("a").is_err(), "remove");
    assert!(old.sync_dir().is_err(), "sync_dir");
    assert!(old.lock().is_err(), "lock");

    let mut new = disk.storage();
    assert_eq!(
        contents(&mut new),
        BTreeMap::from([("a".to_string(), b"1".to_vec())]),
        "and none of them did anything"
    );
}

#[test]
fn r5_the_lock_goes_with_the_process() {
    let disk = SimulatedDisk::new(1);
    let mut old = disk.storage();
    old.lock().unwrap();
    disk.power_loss();
    let mut new = disk.storage();
    new.lock().expect("a power loss releases the lock");
    drop(old);
    assert_eq!(
        kind(disk.storage().lock()),
        io::ErrorKind::WouldBlock,
        "dropping a storage from before the power loss doesn't release the new one's lock"
    );
}

#[test]
fn r5_what_a_power_loss_leaves_is_durable() {
    let data = bytes(3_000);
    for seed in 0..SEEDS {
        let disk = SimulatedDisk::new(seed);
        let mut storage = disk.storage();
        write_durable(&mut storage, "a", &data);
        write(&mut storage, "b", &data);
        storage.remove("a").unwrap();
        disk.power_loss();
        let first = contents(&mut disk.storage());
        disk.power_loss();
        assert!(first == contents(&mut disk.storage()), "seed {seed}");
    }
}

// ---------------------------------------------------------------------------
// R6: one seed, one run

/// Random calls with a power loss now and then. Returns what each power loss left.
fn random_run(calls: u64, faults: u64) -> Vec<BTreeMap<String, Vec<u8>>> {
    let mut rng = Rng::new(calls);
    let disk = SimulatedDisk::new(faults);
    let mut storage = disk.storage();
    let mut left = Vec::new();
    for _ in 0..200 {
        let name = ["a", "b", "c", "d", "e", "f"][rng.below(6) as usize];
        match rng.below(8) {
            0..=3 => {
                let mut file = match storage.open(name) {
                    Ok(file) => file,
                    Err(_) => storage.create(name).unwrap(),
                };
                let data = bytes(rng.below(2_000) as usize);
                storage.append(&mut file, &data).unwrap();
                if rng.below(4) == 0 {
                    storage.sync(&file).unwrap();
                }
            }
            4 => {
                let _ = storage.remove(name);
            }
            5 => {
                let _ = storage.rename(name, "a");
            }
            6 => storage.sync_dir().unwrap(),
            _ => {
                disk.power_loss();
                storage = disk.storage();
                left.push(contents(&mut storage));
            }
        }
    }
    left
}

#[test]
fn r6_the_same_seed_gives_the_same_run() {
    for seed in 0..50 {
        let first = random_run(seed, seed);
        assert!(first == random_run(seed, seed), "seed {seed}");
    }
}

#[test]
fn r6_the_faults_follow_the_disks_seed() {
    let runs: Vec<_> = (0..20).map(|faults| random_run(1, faults)).collect();
    let same = runs.iter().filter(|run| **run == runs[0]).count();
    assert_eq!(same, 1, "the same calls, with other seeds for the disk");
}

// ---------------------------------------------------------------------------
// R7: ferrite on it

#[test]
fn r7_every_acknowledged_write_survives_a_power_loss() {
    let options = Options {
        memtable_limit: 200,
        compact_at: 3,
    };
    for seed in 0..100 {
        let mut rng = Rng::new(seed);
        let disk = SimulatedDisk::new(seed);
        let open = || Engine::open_with(disk.storage(), options);
        let mut engine = open().unwrap();
        let mut model = BTreeMap::new();
        for step in 0..150 {
            let key = format!("k{}", rng.below(12)).into_bytes();
            if rng.below(4) == 0 {
                engine.delete(&key).unwrap();
                model.remove(&key);
            } else {
                let value = format!("{step}").repeat(1 + rng.below(8) as usize);
                engine.put(&key, value.as_bytes()).unwrap();
                model.insert(key, value.into_bytes());
            }
            if rng.below(8) == 0 {
                // Between two writes, so nothing is in flight.
                disk.power_loss();
                engine =
                    open().unwrap_or_else(|e| panic!("seed {seed}, step {step}: can't open: {e}"));
                for n in 0..12 {
                    let key = format!("k{n}").into_bytes();
                    assert_eq!(
                        engine.get(&key).unwrap().as_ref(),
                        model.get(&key),
                        "seed {seed}, step {step}: k{n}"
                    );
                }
            }
        }
    }
}
