//! C4-2: calls that fail, a process that dies in the middle of one, and the simulator.
//!
//! Spec: `exercises/c4-2.md`. Run with `cargo test --test c4_2`.

use std::io;

use ferrite::simulator::{Bug, Config, Report, run};
use ferrite::{Engine, Faults, SimulatedDisk, SimulatedStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

const EVERY_CALL_FAILS: Faults = Faults {
    fail_one_in: 1,
    die_at: None,
};

fn die_at(call: u64) -> Faults {
    Faults {
        fail_one_in: 0,
        die_at: Some(call),
    }
}

/// Creates `name` holding `data`, durably.
fn write_durable(storage: &mut SimulatedStorage, name: &str, data: &[u8]) {
    let mut file = storage.create(name).unwrap();
    storage.append(&mut file, data).unwrap();
    storage.sync(&file).unwrap();
    storage.sync_dir().unwrap();
}

fn read(storage: &mut SimulatedStorage, name: &str) -> Option<Vec<u8>> {
    let file = match storage.open(name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        file => file.unwrap(),
    };
    let mut bytes = vec![0; storage.size(&file).unwrap() as usize];
    storage.read_at(&file, 0, &mut bytes).unwrap();
    Some(bytes)
}

// ---------------------------------------------------------------------------
// R1: calls that fail

#[test]
fn r1_a_failed_call_changes_nothing() {
    let disk = SimulatedDisk::new(1);
    let mut storage = disk.storage();
    write_durable(&mut storage, "a", b"hello");
    let mut file = storage.open("a").unwrap();

    assert_eq!(disk.set_faults(EVERY_CALL_FAILS), Faults::default());
    assert!(storage.create("b").is_err());
    assert!(storage.open("a").is_err());
    assert!(storage.rename("a", "c").is_err());
    assert!(storage.remove("a").is_err());
    assert!(storage.truncate(&mut file, 1).is_err());
    assert!(storage.size(&file).is_err());
    assert!(storage.read_at(&file, 0, &mut [0; 5]).is_err());
    assert!(storage.list().is_err());
    assert!(storage.lock().is_err());
    assert_eq!(disk.faults_hit(), 9);

    assert_eq!(disk.set_faults(Faults::default()), EVERY_CALL_FAILS);
    assert_eq!(storage.list().unwrap(), ["a"]);
    assert_eq!(read(&mut storage, "a").unwrap(), b"hello");
    storage.lock().unwrap();
}

#[test]
fn r1_a_failed_append_leaves_a_first_part() {
    let mut lengths = [0; 6];
    for seed in 0..300 {
        let disk = SimulatedDisk::new(seed);
        let mut storage = disk.storage();
        let mut file = storage.create("a").unwrap();
        disk.set_faults(EVERY_CALL_FAILS);
        assert!(storage.append(&mut file, b"hello").is_err());
        disk.set_faults(Faults::default());
        let found = read(&mut storage, "a").unwrap();
        assert!(b"hello".starts_with(&found), "seed {seed}: {found:?}");
        lengths[found.len()] += 1;
    }
    assert!(lengths.iter().all(|n| *n > 0), "{lengths:?}");
}

#[test]
fn r1_no_later_sync_makes_up_for_a_failed_one() {
    let mut lost = 0;
    for seed in 0..200 {
        let disk = SimulatedDisk::new(seed);
        let mut storage = disk.storage();
        write_durable(&mut storage, "a", b"old");
        let mut file = storage.open("a").unwrap();
        storage.append(&mut file, b"new").unwrap();
        disk.set_faults(EVERY_CALL_FAILS);
        assert!(storage.sync(&file).is_err());
        disk.set_faults(Faults::default());

        // Reads still see the bytes, and a second sync says it worked.
        assert_eq!(read(&mut storage, "a").unwrap(), b"oldnew");
        storage.sync(&file).unwrap();
        assert_eq!(disk.unwritten(), ["a"]);

        disk.power_loss();
        let found = read(&mut disk.storage(), "a").unwrap();
        assert!(found.starts_with(b"old"), "seed {seed}: synced bytes");
        lost += u32::from(found != b"oldnew");
        assert_eq!(disk.unwritten(), Vec::<String>::new());
    }
    assert!((50..200).contains(&lost), "{lost} of 200");
}

#[test]
fn r1_a_truncate_after_a_failed_sync_is_still_a_truncate() {
    // What `Log::append` does. Whatever the failed sync left behind, the next good one removes.
    for seed in 0..200 {
        let disk = SimulatedDisk::new(seed);
        let mut storage = disk.storage();
        write_durable(&mut storage, "a", b"old");
        let mut file = storage.open("a").unwrap();
        storage.append(&mut file, b"new").unwrap();
        disk.set_faults(EVERY_CALL_FAILS);
        assert!(storage.sync(&file).is_err());
        disk.set_faults(Faults::default());
        storage.truncate(&mut file, 3).unwrap();
        assert_eq!(disk.unwritten(), Vec::<String>::new());
        storage.sync(&file).unwrap();
        disk.power_loss();
        assert_eq!(read(&mut disk.storage(), "a").unwrap(), b"old");
    }
}

#[test]
fn r1_a_later_directory_sync_does_make_up_for_a_failed_one() {
    for seed in 0..50 {
        let disk = SimulatedDisk::new(seed);
        let mut storage = disk.storage();
        write_durable(&mut storage, "a", b"hello");
        storage.rename("a", "b").unwrap();
        disk.set_faults(EVERY_CALL_FAILS);
        assert!(storage.sync_dir().is_err());
        disk.set_faults(Faults::default());
        storage.sync_dir().unwrap();
        disk.power_loss();
        assert_eq!(disk.storage().list().unwrap(), ["b"]);
    }
}

// ---------------------------------------------------------------------------
// R2: a process that dies during a call

#[test]
fn r2_the_process_dies_during_the_call_and_the_disk_goes_on() {
    let mut renamed = 0;
    for seed in 0..100 {
        let disk = SimulatedDisk::new(seed);
        let mut storage = disk.storage();
        storage.lock().unwrap();
        let mut file = storage.create("a").unwrap();
        storage.append(&mut file, b"unsynced").unwrap();
        disk.set_faults(die_at(2));
        storage.size(&file).unwrap();
        assert!(storage.rename("a", "b").is_err());
        assert!(storage.size(&file).is_err(), "a dead process does nothing");
        assert!(storage.list().is_err());
        assert_eq!(disk.faults_hit(), 1);

        // The next process gets the lock, and finds every byte: the power never went.
        let mut next = disk.storage();
        next.lock().unwrap();
        drop(storage);
        assert!(disk.storage().lock().is_err(), "the dead one held no lock");
        let (a, b) = (read(&mut next, "a"), read(&mut next, "b"));
        assert_ne!(a.is_some(), b.is_some());
        renamed += u32::from(b.is_some());
        assert_eq!(a.or(b).unwrap(), b"unsynced");
    }
    assert!(
        (20..80).contains(&renamed),
        "the call happened, or it didn't"
    );
}

#[test]
fn r2_a_sync_the_process_died_in_can_still_be_made() {
    // Unlike a sync that failed: the kernel is still there, and so are the dirty pages.
    let mut durable = 0;
    for seed in 0..200 {
        for sync_again in [false, true] {
            let disk = SimulatedDisk::new(seed);
            let mut storage = disk.storage();
            write_durable(&mut storage, "a", b"");
            let mut file = storage.open("a").unwrap();
            storage.append(&mut file, b"hello").unwrap();
            disk.set_faults(die_at(1));
            assert!(storage.sync(&file).is_err());
            assert_eq!(disk.unwritten(), Vec::<String>::new());
            if sync_again {
                let mut next = disk.storage();
                let file = next.open("a").unwrap();
                next.sync(&file).unwrap();
            }
            disk.power_loss();
            let whole = read(&mut disk.storage(), "a").unwrap() == b"hello";
            assert!(whole || !sync_again);
            durable += u32::from(whole && !sync_again);
        }
    }
    assert!((100..200).contains(&durable), "{durable} of 200");
}

// ---------------------------------------------------------------------------
// R3: the simulator

fn fine(seed: u64) -> Report {
    run(seed, Config::default()).unwrap_or_else(|failure| {
        let from = failure.trace.len().saturating_sub(40);
        panic!(
            "seed {seed}: {}\n{}",
            failure.what,
            failure.trace[from..].join("\n")
        )
    })
}

#[test]
fn r3_every_run_keeps_the_contract() {
    let mut total = Report::default();
    for seed in 0..500 {
        let report = fine(seed);
        total.lives += report.lives;
        total.acknowledged += report.acknowledged;
        total.unknown_kept += report.unknown_kept;
        total.unknown_lost += report.unknown_lost;
        total.faults += report.faults;
        total.power_losses += report.power_losses;
    }
    // A simulator that does nothing passes too. This one doesn't do nothing.
    assert!(total.lives > 2_000, "{total:?}");
    assert!(total.acknowledged > 20_000, "{total:?}");
    assert!(total.unknown_kept > 50, "{total:?}");
    assert!(total.unknown_lost > 100, "{total:?}");
    assert!(total.faults > 1_000, "{total:?}");
    assert!(total.power_losses > 1_000, "{total:?}");
}

#[test]
fn r3_one_seed_is_one_run() {
    let mut digests = Vec::new();
    for seed in 0..20 {
        let report = fine(seed);
        assert_eq!(report, fine(seed));
        digests.push(report.digest);
    }
    digests.sort_unstable();
    digests.dedup();
    assert_eq!(digests.len(), 20, "and another seed is another run");
}

#[test]
fn r3_the_trace_shows_every_call_and_what_the_caller_was_told() {
    let trace = fine(3).trace;
    for part in [
        "== life 1",
        "sync 000001.wal",
        "rename MANIFEST.tmp",
        ": ok",
    ] {
        assert!(trace.iter().any(|line| line.contains(part)), "{part}");
    }
}

// ---------------------------------------------------------------------------
// R4: bugs

#[test]
fn r4_every_planted_bug_is_caught_and_replayed() {
    for (name, bug) in Bug::ALL {
        let config = Config {
            bug: Some(bug),
            ..Config::default()
        };
        let failure = (0..20)
            .find_map(|seed| run(seed, config).err())
            .unwrap_or_else(|| panic!("{name} wasn't caught in 20 seeds"));
        assert_eq!(run(failure.seed, config), Err(failure), "{name}");
    }
}

#[test]
fn r4_a_database_survives_a_death_anywhere_in_its_creation() {
    // The bug the simulator found. The process that creates the database dies between the rename
    // that commits it and the sync of the directory. The next one finds the manifest, and
    // acknowledges a write. Then the power goes, and takes the rename with it.
    for seed in 0..40 {
        for call in 1..=20 {
            let disk = SimulatedDisk::new(seed);
            disk.set_faults(die_at(call));
            _ = Engine::open(disk.storage());
            disk.set_faults(Faults::default());

            let mut engine = Engine::open(disk.storage()).unwrap();
            engine.put(b"k", b"v").unwrap();
            drop(engine);
            disk.power_loss();

            let engine = Engine::open(disk.storage())
                .unwrap_or_else(|e| panic!("seed {seed}, died in call {call}: {e}"));
            assert_eq!(engine.get(b"k").unwrap().unwrap(), b"v");
        }
    }
}

#[test]
fn r4_the_known_gap_is_still_there() {
    // A sync of the log fails, and the truncate that should remove the record fails too, or the
    // process dies first. The next `open` finds the record in the cache, takes it as written, and
    // appends after it. A power loss then leaves a hole in the middle of the log. The README says
    // so. If this test fails because every seed passes, the gap is closed: delete the test, the
    // sentence, and `trust_the_cache`.
    let config = Config {
        trust_the_cache: true,
        ..Config::default()
    };
    let gap = [2162, 2287, 2371, 2844];
    assert!(gap.iter().any(|seed| run(*seed, config).is_err()));
    assert!(gap.iter().all(|seed| run(*seed, Config::default()).is_ok()));
}
