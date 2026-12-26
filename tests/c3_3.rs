//! C3-3: flush, WAL generations, and the read path.
//!
//! Spec: `exercises/c3-3.md`. Run with `cargo test --test c3_3`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::manifest`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrite::header::HEADER_LEN;
use ferrite::manifest::Change::{AddTable, AddWal, LastSequence, NextFileNumber};
use ferrite::manifest::{Edit, FileSet, Manifest, TableInfo};
use ferrite::memtable::{Entry, Memtable};
use ferrite::record::{Op, Record};
use ferrite::table::{Table, write_table};
use ferrite::wal::Wal;
use ferrite::{Engine, Error, MAX_KEY_LEN, Options, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

const MANIFEST: &str = "MANIFEST";
const MANIFEST_TMP: &str = "MANIFEST.tmp";
const LOCK: &str = "LOCK";

/// The memtable limit most tests use: two of `put_n`'s writes fill it.
const LIMIT: usize = 20;

fn wal(n: u64) -> String {
    format!("{n:06}.wal")
}

fn sst(n: u64) -> String {
    format!("{n:06}.sst")
}

fn limit(memtable_limit: usize) -> Options {
    Options {
        memtable_limit,
        compact_at: usize::MAX, // C3-4's compaction stays out of these tests
    }
}

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c3-3-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn storage(&self) -> RealStorage {
        RealStorage::new(self.path())
    }

    fn test_storage(&self) -> (TestStorage, Calls) {
        let calls = Calls::default();
        let storage = TestStorage {
            inner: self.storage(),
            calls: calls.clone(),
        };
        (storage, calls)
    }

    /// Opens the engine over a `TestStorage`, and returns the handle to its calls.
    fn open_logged(&self, memtable_limit: usize) -> (Engine<TestStorage>, Calls) {
        let (storage, calls) = self.test_storage();
        let engine = Engine::open_with(storage, limit(memtable_limit)).unwrap();
        (engine, calls)
    }

    fn open(&self, memtable_limit: usize) -> Engine<TestStorage> {
        self.open_logged(memtable_limit).0
    }

    /// The error `open` returns. Panics if it succeeds.
    fn open_err(&self) -> Error {
        let (storage, _) = self.test_storage();
        match Engine::open_with(storage, limit(LIMIT)) {
            Ok(_) => panic!("expected an error, but open succeeded"),
            Err(e) => e,
        }
    }

    /// The directory's file names, sorted.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Every file's name and bytes, sorted by name.
    fn snapshot(&self) -> Vec<(String, Vec<u8>)> {
        self.files()
            .into_iter()
            .map(|name| {
                let bytes = fs::read(self.path().join(&name)).unwrap();
                (name, bytes)
            })
            .collect()
    }

    /// `snapshot` without the lock file, which `open` creates before it can refuse anything.
    fn snapshot_but_lock(&self) -> Vec<(String, Vec<u8>)> {
        let mut files = self.snapshot();
        files.retain(|(name, _)| name != LOCK);
        files
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        fs::write(self.path().join(name), bytes).unwrap();
    }

    fn remove(&self, name: &str) {
        fs::remove_file(self.path().join(name)).unwrap();
    }

    /// The file set the manifest defines, read with C3-2's `Manifest::open`. Only call it with
    /// no engine open.
    fn state(&self) -> FileSet {
        Manifest::open(&mut self.storage(), MANIFEST)
            .unwrap()
            .state()
            .clone()
    }

    /// The records in a WAL, read with `Wal::open`. Only call it with no engine open.
    fn records(&self, name: &str) -> Vec<Record> {
        Wal::open(&mut self.storage(), name).unwrap().1
    }

    /// The entry a table holds for `key`, read with C3-1's `Table`.
    fn table_entry(&self, name: &str, key: &[u8]) -> Option<Entry> {
        let mut storage = self.storage();
        let table = Table::open(&mut storage, name).unwrap();
        table.get(&storage, key).unwrap()
    }

    /// The files a directory should hold for the manifest's file set: the manifest, the lock,
    /// and the live WALs and tables, sorted.
    fn live_files(&self) -> Vec<String> {
        let state = self.state();
        let mut names: Vec<String> = state
            .wals
            .iter()
            .map(|&n| wal(n))
            .chain(state.tables.keys().map(|&n| sst(n)))
            .chain([LOCK.to_string(), MANIFEST.to_string()])
            .collect();
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn injected() -> io::Error {
    io::Error::other("injected by the test")
}

/// The calls a `TestStorage` records, shared with the test, and the one it's asked to fail.
#[derive(Clone, Default)]
struct Calls(Rc<RefCell<CallState>>);

#[derive(Default)]
struct CallState {
    log: Vec<String>,
    /// Fail the call this many recorded calls from now: 0 is the next one.
    fail_in: Option<usize>,
}

impl Calls {
    /// The calls recorded since the last `take`.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().log)
    }

    fn fail_in(&self, n: usize) {
        self.0.borrow_mut().fail_in = Some(n);
    }
}

/// A `Storage` over `RealStorage` that records every call that changes something, by file
/// name (`"append 000002.wal"`, `"sync_dir"`), and fails the one a test asks it to. A failed
/// call does nothing. `sync` and `sync_dir` are recorded but not performed: no test here can
/// observe durability (C4's simulator will).
struct TestStorage {
    inner: RealStorage,
    calls: Calls,
}

struct TestFile {
    file: File,
    name: String,
}

impl TestStorage {
    fn call(&mut self, call: String) -> io::Result<()> {
        let mut state = self.calls.0.borrow_mut();
        state.log.push(call);
        match state.fail_in {
            Some(0) => {
                state.fail_in = None;
                Err(injected())
            }
            Some(n) => {
                state.fail_in = Some(n - 1);
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl Storage for TestStorage {
    type File = TestFile;

    fn create(&mut self, name: &str) -> io::Result<TestFile> {
        self.call(format!("create {name}"))?;
        let file = self.inner.create(name)?;
        Ok(TestFile {
            file,
            name: name.to_string(),
        })
    }
    fn open(&mut self, name: &str) -> io::Result<TestFile> {
        let file = self.inner.open(name)?;
        Ok(TestFile {
            file,
            name: name.to_string(),
        })
    }
    fn read_at(&self, file: &TestFile, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_at(&file.file, offset, buf)
    }
    fn append(&mut self, file: &mut TestFile, data: &[u8]) -> io::Result<()> {
        self.call(format!("append {}", file.name))?;
        self.inner.append(&mut file.file, data)
    }
    fn size(&self, file: &TestFile) -> io::Result<u64> {
        self.inner.size(&file.file)
    }
    fn truncate(&mut self, file: &mut TestFile, len: u64) -> io::Result<()> {
        self.call(format!("truncate {}", file.name))?;
        self.inner.truncate(&mut file.file, len)
    }
    fn sync(&mut self, file: &TestFile) -> io::Result<()> {
        self.call(format!("sync {}", file.name))
    }
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.call(format!("rename {from} {to}"))?;
        self.inner.rename(from, to)
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.call(format!("remove {name}"))?;
        self.inner.remove(name)
    }
    fn list(&self) -> io::Result<Vec<String>> {
        self.inner.list()
    }
    fn sync_dir(&mut self) -> io::Result<()> {
        self.call("sync_dir".to_string())
    }
    fn lock(&mut self) -> io::Result<()> {
        self.inner.lock()
    }
}

/// The index of the first `call` in `log` at or after `from`. Panics if there's none.
fn find(log: &[String], call: &str, from: usize) -> usize {
    log[from..]
        .iter()
        .position(|c| c == call)
        .map(|i| from + i)
        .unwrap_or_else(|| panic!("no {call:?} at or after call {from} in {log:#?}"))
}

/// The index of the last `call` in `log` before `before`. Panics if there's none.
fn find_last(log: &[String], call: &str, before: usize) -> usize {
    log[..before]
        .iter()
        .rposition(|c| c == call)
        .unwrap_or_else(|| panic!("no {call:?} before call {before} in {log:#?}"))
}

/// Asserts that a `sync_dir` comes after call `after` and before call `before`.
fn assert_dir_synced_between(log: &[String], after: usize, before: usize, what: &str) {
    assert!(
        log[after..before].iter().any(|c| c == "sync_dir"),
        "{what}: no sync_dir between {:?} and {:?} in {log:#?}",
        log[after],
        log[before]
    );
}

/// A xorshift generator: deterministic, so a failure replays.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

fn put(sequence: u64, key: &[u8], value: &[u8]) -> Record {
    Record {
        sequence,
        op: Op::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        },
    }
}

fn del(sequence: u64, key: &[u8]) -> Record {
    Record {
        sequence,
        op: Op::Delete { key: key.to_vec() },
    }
}

/// Key `k{n}` (2 bytes) and an 8-byte value: 10 bytes of memtable, so two fill `LIMIT`.
fn key(n: usize) -> Vec<u8> {
    format!("k{n}").into_bytes()
}

fn value(n: usize) -> Vec<u8> {
    format!("value-{n:02}").into_bytes()
}

fn put_n<S: Storage>(engine: &mut Engine<S>, n: usize) {
    engine.put(&key(n), &value(n)).unwrap();
}

fn value_entry(sequence: u64, value: &[u8]) -> Option<Entry> {
    Some(Entry::Value {
        sequence,
        value: value.to_vec(),
    })
}

fn wal_header() -> Vec<u8> {
    let mut header = b"FWAL".to_vec();
    header.extend_from_slice(&1u16.to_le_bytes());
    assert_eq!(header.len(), HEADER_LEN);
    header
}

fn t(min_sequence: u64, max_sequence: u64) -> TableInfo {
    TableInfo {
        min_sequence,
        max_sequence,
    }
}

fn set(last: u64, next: u64, wals: &[u64], tables: &[(u64, TableInfo)]) -> FileSet {
    FileSet {
        last_sequence: last,
        next_file_number: next,
        wals: wals.iter().copied().collect(),
        tables: tables.iter().copied().collect(),
    }
}

fn names(names: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
    names.sort();
    names
}

/// Builds a database by hand: the WAL and tables are created with the crate's own writers, then
/// a manifest made of `edit`.
/// A table to build: its number, and its entries in key order.
type TableSpec<'a> = (u64, Vec<(&'a [u8], Entry)>);

fn build(dir: &TempDir, wals: &[u64], tables: &[TableSpec], edit: Edit) {
    let mut storage = dir.storage();
    for &n in wals {
        Wal::create(&mut storage, &wal(n)).unwrap();
    }
    for (n, entries) in tables {
        write_table(
            &mut storage,
            &sst(*n),
            entries.iter().map(|(key, entry)| (*key, entry)),
        )
        .unwrap();
    }
    let mut manifest = Manifest::create(&mut storage, MANIFEST).unwrap();
    manifest.append(&mut storage, &edit).unwrap();
}

/// The calls a clean run of `scenario` makes from the point it calls `mark` on: the same
/// calls, in the same order, as any other run, since the engine is deterministic.
fn calls_of(scenario: impl FnOnce(&TempDir, &mut Engine<TestStorage>, &Calls)) -> Vec<String> {
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(LIMIT);
    scenario(&dir, &mut engine, &calls);
    calls.take()
}

// ---------------------------------------------------------------------------
// R1. Creating a database

#[test]
fn r1_a_new_database_is_a_manifest_and_one_wal() {
    let dir = TempDir::new();
    dir.open(LIMIT).close().unwrap();
    assert_eq!(dir.files(), names(&["000001.wal", LOCK, MANIFEST]));
    assert_eq!(dir.state(), set(0, 2, &[1], &[]));
    assert_eq!(fs::read(dir.path().join(wal(1))).unwrap(), wal_header());
}

#[test]
fn r1_creating_a_database_commits_with_the_rename() {
    let dir = TempDir::new();
    let (engine, calls) = dir.open_logged(LIMIT);
    drop(engine);
    let log = calls.take();

    let wal_created = find(&log, "create 000001.wal", 0);
    let wal_synced = find(&log, "sync 000001.wal", wal_created);
    let manifest_created = find(&log, "create MANIFEST.tmp", 0);
    let renamed = find(&log, "rename MANIFEST.tmp MANIFEST", 0);
    assert!(
        wal_synced < manifest_created,
        "the first WAL must be durable before the manifest that names it is written: {log:#?}"
    );
    assert_dir_synced_between(&log, wal_created, renamed, "the first WAL's name");

    let edit_appended = find_last(&log, "append MANIFEST.tmp", renamed);
    let edit_synced = find_last(&log, "sync MANIFEST.tmp", renamed);
    assert!(
        manifest_created < edit_appended && edit_appended < edit_synced,
        "the first edit must be appended and synced before the rename: {log:#?}"
    );
    assert!(
        log[renamed..].iter().any(|c| c == "sync_dir"),
        "the rename isn't durable until the directory is synced: {log:#?}"
    );
}

#[test]
fn r1_a_crash_while_creating_leaves_debris_the_next_open_replaces() {
    let creation = {
        let dir = TempDir::new();
        let (engine, calls) = dir.open_logged(LIMIT);
        drop(engine);
        calls.take()
    };
    for (k, call) in creation.iter().enumerate() {
        let dir = TempDir::new();
        let (storage, calls) = dir.test_storage();
        calls.fail_in(k);
        assert!(
            Engine::open_with(storage, limit(LIMIT)).is_err(),
            "failing {:?} (call {k}) must fail open",
            call
        );

        let mut engine = dir.open(LIMIT);
        put_n(&mut engine, 1);
        engine.close().unwrap();
        assert_eq!(
            dir.files(),
            names(&["000001.wal", LOCK, MANIFEST]),
            "after failing {:?}",
            call
        );
        assert_eq!(
            dir.state(),
            set(0, 2, &[1], &[]),
            "after failing {:?}",
            call
        );
        assert_eq!(dir.records(&wal(1)), [put(1, &key(1), &value(1))]);
    }
}

#[test]
fn r1_ferrite_files_without_a_manifest_are_refused() {
    let with_a_record = {
        let dir = TempDir::new();
        let mut storage = dir.storage();
        let mut log = Wal::create(&mut storage, &wal(1)).unwrap();
        log.append(&mut storage, &put(1, b"a", b"1")).unwrap();
        fs::read(dir.path().join(wal(1))).unwrap()
    };
    type Files<'a> = &'a [(String, Vec<u8>)];
    let cases: [(&str, Files); 4] = [
        ("a table", &[(sst(3), b"anything".to_vec())]),
        ("a later WAL", &[(wal(2), wal_header())]),
        ("a first WAL holding a record", &[(wal(1), with_a_record)]),
        (
            "debris next to a table",
            &[
                (MANIFEST_TMP.to_string(), b"x".to_vec()),
                (sst(3), b"y".to_vec()),
            ],
        ),
    ];
    for (what, files) in cases {
        let dir = TempDir::new();
        for (name, bytes) in files {
            dir.write(name, bytes);
        }
        let before = dir.snapshot_but_lock();
        assert!(
            matches!(dir.open_err(), Error::Corruption(_)),
            "{what}: expected Error::Corruption(_)"
        );
        let after = dir.snapshot_but_lock();
        assert_eq!(after, before, "{what}: open must touch nothing");
    }
}

#[test]
fn r1_files_ferrite_doesnt_name_are_left_alone() {
    let dir = TempDir::new();
    let others = [
        "notes.txt",
        "7.wal",
        "0000001.wal",
        "+00001.wal",
        "000001.wal.bak",
        "MANIFEST.old",
        "1234567.sst~",
    ];
    for name in others {
        dir.write(name, name.as_bytes());
    }
    let mut engine = dir.open(LIMIT);
    for n in 1..=5 {
        put_n(&mut engine, n);
    }
    drop(engine);
    dir.open(LIMIT).close().unwrap();
    for name in others {
        assert_eq!(
            fs::read(dir.path().join(name)).unwrap(),
            name.as_bytes(),
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------
// R2. Opening a database

#[test]
fn r2_the_manifest_names_exactly_one_wal() {
    for (what, wals, edit) in [
        ("no WAL", &[][..], Edit(vec![NextFileNumber(3)])),
        (
            "two WALs",
            &[1, 2][..],
            Edit(vec![NextFileNumber(3), AddWal(1), AddWal(2)]),
        ),
    ] {
        let dir = TempDir::new();
        build(&dir, wals, &[], edit);
        let before = dir.snapshot_but_lock();
        assert!(
            matches!(dir.open_err(), Error::Corruption(_)),
            "{what}: expected Error::Corruption(_)"
        );
        let after = dir.snapshot_but_lock();
        assert_eq!(after, before, "{what}: open must touch nothing");
    }
}

#[test]
fn r2_a_missing_live_file_fails_open_and_removes_nothing() {
    for missing in [wal(2), sst(3)] {
        let dir = TempDir::new();
        let mut engine = dir.open(LIMIT);
        for n in 1..=3 {
            put_n(&mut engine, n); // the third flushes: WAL 2 and table 3 are live
        }
        drop(engine);
        dir.write(&sst(9), b"an orphan");
        dir.remove(&missing);
        if missing != wal(2) {
            // A torn tail, which `Wal::open` would cut: the missing table must be found first.
            let mut bytes = fs::read(dir.path().join(wal(2))).unwrap();
            bytes.extend_from_slice(&[0; 3]);
            dir.write(&wal(2), &bytes);
        }
        let before = dir.snapshot_but_lock();
        assert!(
            matches!(dir.open_err(), Error::Io(e) if e.kind() == io::ErrorKind::NotFound),
            "{missing} missing: expected Error::Io(_) with kind NotFound"
        );
        let after = dir.snapshot_but_lock();
        assert_eq!(after, before, "{missing} missing: open must touch nothing");
    }
}

#[test]
fn r2_orphans_are_removed_once_everything_has_opened() {
    let dir = TempDir::new();
    let mut engine = dir.open(LIMIT);
    for n in 1..=3 {
        put_n(&mut engine, n);
    }
    drop(engine);
    // What crashed flushes and creations leave: files the manifest doesn't name.
    for orphan in [wal(1), wal(9), sst(10), sst(4), MANIFEST_TMP.to_string()] {
        dir.write(&orphan, b"an orphan");
    }
    dir.write("notes.txt", b"mine");

    let (engine, calls) = dir.open_logged(LIMIT);
    drop(engine);
    let log = calls.take();
    let mut expected = dir.live_files();
    expected.push("notes.txt".to_string());
    expected.sort();
    assert_eq!(dir.files(), expected);

    let first_remove = log
        .iter()
        .position(|c| c.starts_with("remove "))
        .expect("no remove");
    let wal_synced = find_last(&log, "sync 000002.wal", log.len());
    assert!(
        wal_synced < first_remove,
        "orphans are removed only once the WAL has opened: {log:#?}"
    );
    assert_eq!(
        log.iter().filter(|c| c.starts_with("remove ")).count(),
        5,
        "{log:#?}"
    );
    assert_eq!(log.last().map(String::as_str), Some("sync_dir"), "{log:#?}");

    // With nothing to remove, open removes nothing. It still syncs the directory: whoever created
    // the database may have died before syncing the rename that commits it. This test used to
    // demand the opposite, and the simulator found out why that's wrong (C4-2).
    let (engine, calls) = dir.open_logged(LIMIT);
    drop(engine);
    let log = calls.take();
    assert!(!log.iter().any(|c| c.starts_with("remove ")), "{log:#?}");
    assert_eq!(log.last().map(String::as_str), Some("sync_dir"), "{log:#?}");
}

#[test]
fn r2_a_refused_open_removes_nothing() {
    let dir = TempDir::new();
    let mut engine = dir.open(usize::MAX);
    engine.put(b"a", b"1").unwrap();
    engine.put(b"b", &vec![b'x'; 40_000]).unwrap(); // crosses into block 1
    engine.put(b"c", b"3").unwrap();
    drop(engine);
    let mut bytes = fs::read(dir.path().join(wal(1))).unwrap();
    bytes[HEADER_LEN] ^= 0xFF; // `a`'s checksum: damage before whole records
    dir.write(&wal(1), &bytes);
    dir.write(&sst(7), b"an orphan");

    assert!(matches!(dir.open_err(), Error::Corruption(_)));
    assert!(dir.files().contains(&sst(7)));
    assert_eq!(fs::read(dir.path().join(wal(1))).unwrap(), bytes);
}

#[test]
fn r2_the_last_sequence_survives_an_empty_wal() {
    // The flushing put's own append, after a flush that succeeded.
    let flushing_put = calls_of(|_, engine, calls| {
        put_n(engine, 1);
        put_n(engine, 2);
        calls.take();
        put_n(engine, 3);
    });
    let own_append = find_last(&flushing_put, "append 000002.wal", flushing_put.len());

    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(LIMIT);
    put_n(&mut engine, 1);
    put_n(&mut engine, 2);
    calls.take();
    calls.fail_in(own_append);
    assert!(matches!(
        engine.put(&key(3), &value(3)),
        Err(Error::OutcomeUnknown(_))
    ));
    drop(engine);

    // WAL 2 is live and empty: only the manifest knows that 2 was the last sequence.
    assert_eq!(dir.records(&wal(2)), []);
    let mut engine = dir.open(LIMIT);
    put_n(&mut engine, 4);
    drop(engine);
    assert_eq!(dir.records(&wal(2)), [put(3, &key(4), &value(4))]);
}

// ---------------------------------------------------------------------------
// R3. The memtable's size

#[test]
fn r3_the_memtable_counts_keys_and_values() {
    let mut memtable = Memtable::new();
    assert_eq!((memtable.size(), memtable.is_empty()), (0, true));

    let steps = [
        (put(1, b"ab", b"xyz"), 5),
        (put(2, b"ab", b"q"), 3), // replaces the entry: counted once
        (del(3, b"ab"), 2),       // a tombstone counts its key
        (put(4, b"", b""), 2),    // an empty key and value: an entry of size 0
        (put(5, b"c", b"1234"), 7),
        (del(6, b"zz"), 9),
    ];
    let mut records = Vec::new();
    for (record, size) in steps {
        records.push(record.clone());
        memtable.apply(record.clone());
        assert_eq!(memtable.size(), size, "after {record:?}");
        assert!(!memtable.is_empty());
    }
    assert_eq!(Memtable::from_records(records).size(), 9);
}

// ---------------------------------------------------------------------------
// R4. Flush

#[test]
fn r4_a_full_memtable_is_flushed_before_the_next_write() {
    let dir = TempDir::new();
    let mut engine = dir.open(LIMIT);
    put_n(&mut engine, 1);
    put_n(&mut engine, 2); // 20 bytes: full, but nothing flushes until a write comes
    assert_eq!(dir.files(), names(&["000001.wal", LOCK, MANIFEST]));

    put_n(&mut engine, 3);
    assert_eq!(
        dir.files(),
        names(&["000002.wal", "000003.sst", LOCK, MANIFEST])
    );
    put_n(&mut engine, 4);
    put_n(&mut engine, 5);
    drop(engine);

    assert_eq!(
        dir.files(),
        names(&["000004.wal", "000003.sst", "000005.sst", LOCK, MANIFEST])
    );
    assert_eq!(dir.state(), set(4, 6, &[4], &[(3, t(1, 2)), (5, t(3, 4))]));
    assert_eq!(dir.table_entry(&sst(3), &key(1)), value_entry(1, &value(1)));
    assert_eq!(dir.table_entry(&sst(3), &key(2)), value_entry(2, &value(2)));
    assert_eq!(dir.table_entry(&sst(3), &key(3)), None);
    assert_eq!(dir.table_entry(&sst(5), &key(3)), value_entry(3, &value(3)));
    assert_eq!(dir.table_entry(&sst(5), &key(4)), value_entry(4, &value(4)));
    assert_eq!(dir.records(&wal(4)), [put(5, &key(5), &value(5))]);
}

#[test]
fn r4_a_table_holds_the_memtables_entries_tombstones_included() {
    let dir = TempDir::new();
    let mut engine = dir.open(LIMIT);
    engine.put(b"k3", b"value-01").unwrap(); // 10
    engine.put(b"k3", b"value-02").unwrap(); // replaced: still 10
    engine.delete(b"k2").unwrap(); //           12
    engine.put(b"k1", b"value-03").unwrap(); // 22: full
    engine.put(b"k4", b"value-04").unwrap(); // flushes first
    drop(engine);

    // The range runs from the oldest sequence still in the memtable (2, the last key's) to the
    // newest (4, the first key's): key order isn't sequence order.
    assert_eq!(dir.state().tables, BTreeMap::from([(3, t(2, 4))]));
    assert_eq!(dir.table_entry(&sst(3), b"k1"), value_entry(4, b"value-03"));
    assert_eq!(
        dir.table_entry(&sst(3), b"k2"),
        Some(Entry::Tombstone { sequence: 3 })
    );
    assert_eq!(dir.table_entry(&sst(3), b"k3"), value_entry(2, b"value-02"));
}

#[test]
fn r4_a_flush_commits_in_order() {
    let log = calls_of(|_, engine, calls| {
        put_n(engine, 1);
        put_n(engine, 2);
        calls.take();
        put_n(engine, 3);
    });
    let committing = find(&log, "append MANIFEST", 0);
    let committed = find(&log, "sync MANIFEST", committing);

    let wal_created = find(&log, "create 000002.wal", 0);
    let wal_synced = find(&log, "sync 000002.wal", wal_created);
    assert!(
        wal_synced < committing,
        "the new WAL is durable before the edit: {log:#?}"
    );
    assert_dir_synced_between(&log, wal_created, committing, "the new WAL's name");

    let table_created = find(&log, "create 000003.sst", 0);
    let table_synced = find(&log, "sync 000003.sst", table_created);
    assert!(
        table_synced < committing,
        "the table is durable before the edit: {log:#?}"
    );
    assert_dir_synced_between(&log, table_created, committing, "the table's name");

    let old_removed = find(&log, "remove 000001.wal", 0);
    assert!(
        committed < old_removed,
        "the old WAL is removed only once the edit is synced: {log:#?}"
    );
    let own_append = find_last(&log, "append 000002.wal", log.len());
    assert!(
        committed < own_append,
        "the write goes to the new WAL, after the flush: {log:#?}"
    );
    assert_eq!(
        log.iter().filter(|c| *c == "append MANIFEST").count(),
        1,
        "one flush is one edit: {log:#?}"
    );
}

#[test]
fn r4_a_refused_write_does_not_flush() {
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(LIMIT);
    put_n(&mut engine, 1);
    put_n(&mut engine, 2);
    calls.take();
    let too_long = vec![b'k'; MAX_KEY_LEN + 1];
    assert!(matches!(
        engine.put(&too_long, b"v"),
        Err(Error::KeyTooLarge(_))
    ));
    assert!(matches!(
        engine.delete(&too_long),
        Err(Error::KeyTooLarge(_))
    ));
    assert_eq!(
        calls.take(),
        Vec::<String>::new(),
        "a refused write touches nothing"
    );
    put_n(&mut engine, 3);
    drop(engine);
    assert_eq!(dir.state(), set(2, 4, &[2], &[(3, t(1, 2))]));
}

#[test]
fn r4_an_empty_memtable_is_never_flushed() {
    let dir = TempDir::new();
    let mut engine = dir.open(0);
    engine.put(b"", b"").unwrap(); // an empty memtable, even at limit 0: no flush
    assert_eq!(dir.files(), names(&["000001.wal", LOCK, MANIFEST]));
    engine.put(b"a", b"1").unwrap(); // holds an entry of size 0, which is at the limit
    engine.put(b"b", b"2").unwrap();
    drop(engine);
    // The manifest's last sequence is the last flushed one: `b` (3) is only in WAL 4.
    assert_eq!(dir.state(), set(2, 6, &[4], &[(3, t(1, 1)), (5, t(2, 2))]));
}

#[test]
fn r4_close_does_not_flush() {
    let dir = TempDir::new();
    let mut engine = dir.open(LIMIT);
    for n in 1..=2 {
        put_n(&mut engine, n);
    }
    engine.close().unwrap();
    assert_eq!(dir.files(), names(&["000001.wal", LOCK, MANIFEST]));
    let engine = dir.open(LIMIT);
    assert_eq!(engine.get(&key(2)).unwrap(), Some(value(2)));
}

#[test]
fn r4_a_failure_at_any_call_of_a_flush() {
    let flushing_put = calls_of(|_, engine, calls| {
        put_n(engine, 1);
        put_n(engine, 2);
        calls.take();
        put_n(engine, 3);
    });
    let committed = find(&flushing_put, "sync MANIFEST", 0);
    let own_append = find_last(&flushing_put, "append 000002.wal", flushing_put.len());

    for (k, call) in flushing_put[..own_append].iter().enumerate() {
        let what = format!("failing {call:?} (call {k})");
        let dir = TempDir::new();
        let (mut engine, calls) = dir.open_logged(LIMIT);
        put_n(&mut engine, 1);
        put_n(&mut engine, 2);
        calls.take();
        calls.fail_in(k);
        let result = engine.put(&key(3), &value(3));
        let flushed = k > committed;

        if flushed {
            // The edit is durable: the flush happened, and what failed after it is garbage
            // the next open removes.
            assert!(result.is_ok(), "{what}: got {result:?}");
            assert_eq!(engine.get(&key(3)).unwrap(), Some(value(3)), "{what}");
        } else {
            // The write was never made, whatever happened to the flush.
            assert!(
                matches!(result, Err(Error::Io(_))),
                "{what}: expected Err(Error::Io(_)), got {result:?}"
            );
            assert!(
                matches!(engine.put(&key(4), &value(4)), Err(Error::Poisoned)),
                "{what}: a failed flush poisons the engine"
            );
            assert!(
                matches!(engine.delete(&key(1)), Err(Error::Poisoned)),
                "{what}"
            );
            assert_eq!(engine.get(&key(3)).unwrap(), None, "{what}");
        }
        assert_eq!(engine.get(&key(1)).unwrap(), Some(value(1)), "{what}");
        assert_eq!(engine.get(&key(2)).unwrap(), Some(value(2)), "{what}");
        drop(engine);

        let mut engine = dir.open(LIMIT);
        assert_eq!(engine.get(&key(1)).unwrap(), Some(value(1)), "{what}");
        assert_eq!(engine.get(&key(2)).unwrap(), Some(value(2)), "{what}");
        assert_eq!(
            engine.get(&key(3)).unwrap(),
            flushed.then(|| value(3)),
            "{what}"
        );
        // Numbers a failed flush used are free again: later flushes work.
        for n in 5..=9 {
            engine
                .put(&key(n), &value(n))
                .unwrap_or_else(|e| panic!("{what}: a later put failed: {e:?}"));
        }
        drop(engine);
        assert_eq!(dir.files(), dir.live_files(), "{what}: orphans left behind");
    }
}

// ---------------------------------------------------------------------------
// R5. The read path

#[test]
fn r5_reads_check_the_memtable_then_tables_newest_first() {
    let dir = TempDir::new();
    let mut engine = dir.open(30);
    // Table 3: k1, k2 and k9.
    engine.put(b"k1", b"value-a1").unwrap();
    engine.put(b"k2", b"value-a2").unwrap();
    engine.put(b"k9", b"value-a9").unwrap();
    // Table 5: k1 again, k2 deleted, k3 and k4.
    engine.put(b"k1", b"value-b1").unwrap();
    engine.delete(b"k2").unwrap();
    engine.put(b"k3", b"value-b3").unwrap();
    engine.put(b"k4", b"value-b4").unwrap();
    // The memtable: k3 again, k4 deleted.
    engine.put(b"k3", b"value-c3").unwrap();
    engine.delete(b"k4").unwrap();

    let expected: [(&[u8], Option<&[u8]>); 6] = [
        (b"k1", Some(b"value-b1")), // the newer table hides the older
        (b"k2", None),              // a tombstone in a newer table hides a value in an older
        (b"k3", Some(b"value-c3")), // the memtable hides every table
        (b"k4", None),              // a tombstone in the memtable hides a table's value
        (b"k9", Some(b"value-a9")), // only in the oldest table
        (b"k5", None),              // nowhere
    ];
    let check = |engine: &Engine<TestStorage>, when: &str| {
        for (key, value) in expected {
            assert_eq!(
                engine.get(key).unwrap().as_deref(),
                value,
                "{when}: {}",
                String::from_utf8_lossy(key)
            );
        }
    };
    check(&engine, "before reopening");
    drop(engine);
    assert_eq!(dir.state().tables.len(), 2);
    check(&dir.open(30), "after reopening");
}

#[test]
fn r5_tables_are_searched_by_sequence_not_by_number() {
    // A compaction's output (C3-4) takes the next number but holds older sequences, so a
    // higher-numbered table can be the older one.
    let dir = TempDir::new();
    let old = Entry::Value {
        sequence: 1,
        value: b"old".to_vec(),
    };
    let new = Entry::Value {
        sequence: 5,
        value: b"new".to_vec(),
    };
    build(
        &dir,
        &[6],
        &[(5, vec![(&b"a"[..], new)]), (7, vec![(&b"a"[..], old)])],
        Edit(vec![
            NextFileNumber(8),
            AddWal(6),
            AddTable(5, t(5, 5)),
            AddTable(7, t(1, 1)),
            LastSequence(5),
        ]),
    );
    let mut engine = dir.open(LIMIT);
    assert_eq!(engine.get(b"a").unwrap(), Some(b"new".to_vec()));
    engine.put(b"b", b"2").unwrap();
    drop(engine);
    assert_eq!(dir.records(&wal(6)), [put(6, b"b", b"2")]);
}

#[test]
fn r5_a_model_survives_flushes_and_reopens() {
    for seed in 1..=4u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let memtable_limit = 30 + rng.below(170);
        let dir = TempDir::new();
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut engine = dir.open(memtable_limit);

        for step in 0..400 {
            let k = format!("key-{:02}", rng.below(14)).into_bytes();
            if rng.below(4) == 0 {
                engine.delete(&k).unwrap();
                model.remove(&k);
            } else {
                let v = vec![b'a' + rng.below(26) as u8; rng.below(24)];
                engine.put(&k, &v).unwrap();
                model.insert(k.clone(), v);
            }
            assert_eq!(
                engine.get(&k).unwrap().as_ref(),
                model.get(&k),
                "seed {seed}, step {step}"
            );
            if step % 97 == 96 {
                drop(engine);
                assert_eq!(dir.files(), dir.live_files(), "seed {seed}, step {step}");
                engine = dir.open(memtable_limit);
                for n in 0..14 {
                    let k = format!("key-{n:02}").into_bytes();
                    assert_eq!(
                        engine.get(&k).unwrap().as_ref(),
                        model.get(&k),
                        "seed {seed}, after reopening at step {step}"
                    );
                }
            }
        }
        drop(engine);
        // Each flush hands out two numbers, and creation one.
        assert!(
            dir.state().next_file_number >= 8,
            "seed {seed}: the test should have flushed at least three times"
        );
    }
}
