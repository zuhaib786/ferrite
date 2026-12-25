//! C2-1: the memtable, `get`, `delete`, and replaying the log.
//!
//! Spec: `exercises/c2-1.md`. Run with `cargo test --test c2_1`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::memtable`).

use std::cell::Cell;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrite::header::HEADER_LEN;
use ferrite::log::fragment::frame_payload;
use ferrite::manifest::Change::{AddWal, NextFileNumber};
use ferrite::manifest::{Edit, Manifest};
use ferrite::memtable::{Entry, Memtable};
use ferrite::record::{Op, Record};
use ferrite::wal::Wal;
use ferrite::{Engine, Error, MAX_KEY_LEN, MAX_VALUE_LEN, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

/// The log's file name.
/// The first WAL generation (C3-3), and the manifest that names it.
const WAL: &str = "000001.wal";
const MANIFEST: &str = "MANIFEST";

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c2-1-{}-{n}", std::process::id()));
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

    /// The WAL file's bytes, read straight from the file system.
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path().join(WAL)).unwrap()
    }

    /// Replaces the WAL file with `bytes`: a log built by hand. Since C3-3, a database is its
    /// manifest, so this writes one naming the WAL if there isn't one.
    fn write(&self, bytes: &[u8]) {
        fs::write(self.path().join(WAL), bytes).unwrap();
        self.ensure_manifest();
    }

    /// Writes a manifest naming WAL 1, as a new database's, unless there's one already (C3-3).
    fn ensure_manifest(&self) {
        if !self.path().join(MANIFEST).exists() {
            let mut storage = self.storage();
            let mut manifest = Manifest::create(&mut storage, MANIFEST).unwrap();
            manifest
                .append(&mut storage, &Edit(vec![NextFileNumber(2), AddWal(1)]))
                .unwrap();
        }
    }

    /// The records in the WAL, read with C1-3's `Wal::open`. Only call it with no engine open.
    fn records(&self) -> Vec<Record> {
        Wal::open(&mut self.storage(), WAL).unwrap().1
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &TempDir) -> Engine<RealStorage> {
    Engine::open(dir.storage()).unwrap()
}

/// The error `open` returns. Panics if it succeeds.
fn open_err(dir: &TempDir) -> Error {
    match Engine::open(dir.storage()) {
        Ok(_) => panic!("expected an error, but open succeeded"),
        Err(e) => e,
    }
}

fn get<S: Storage>(engine: &Engine<S>, key: &[u8]) -> Option<Vec<u8>> {
    engine.get(key).unwrap()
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

fn value(sequence: u64, value: &[u8]) -> Entry {
    Entry::Value {
        sequence,
        value: value.to_vec(),
    }
}

fn tombstone(sequence: u64) -> Entry {
    Entry::Tombstone { sequence }
}

/// A memtable with `records` applied in order.
fn memtable(records: &[Record]) -> Memtable {
    let mut memtable = Memtable::new();
    for record in records {
        memtable.apply(record.clone());
    }
    memtable
}

fn wal_header() -> Vec<u8> {
    let mut header = b"FWAL".to_vec();
    header.extend_from_slice(&1u16.to_le_bytes());
    assert_eq!(header.len(), HEADER_LEN);
    header
}

/// The bytes one writer leaves after appending `records` to a new WAL, in order.
fn image(records: &[Record]) -> Vec<u8> {
    let mut bytes = wal_header();
    for record in records {
        let framed = frame_payload(bytes.len() as u64, &record.encode().unwrap());
        bytes.extend_from_slice(&framed);
    }
    bytes
}

fn injected() -> io::Error {
    io::Error::other("injected by the test")
}

/// The switches a test shares with a `FailingStorage` the engine owns.
#[derive(Clone, Default)]
struct Faults {
    /// Fail the next `sync`.
    sync: Rc<Cell<bool>>,
    /// Fail the next `truncate`.
    truncate: Rc<Cell<bool>>,
}

/// `RealStorage`, except that a test can make the next `sync` or `truncate` fail, even after
/// the engine owns the storage.
struct FailingStorage {
    inner: RealStorage,
    faults: Faults,
}

impl FailingStorage {
    fn new(dir: &TempDir) -> (FailingStorage, Faults) {
        let faults = Faults::default();
        let storage = FailingStorage {
            inner: dir.storage(),
            faults: faults.clone(),
        };
        (storage, faults)
    }
}

impl Storage for FailingStorage {
    type File = File;

    fn create(&mut self, name: &str) -> io::Result<File> {
        self.inner.create(name)
    }
    fn open(&mut self, name: &str) -> io::Result<File> {
        self.inner.open(name)
    }
    fn read_at(&self, file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_at(file, offset, buf)
    }
    fn append(&mut self, file: &mut File, data: &[u8]) -> io::Result<()> {
        self.inner.append(file, data)
    }
    fn size(&self, file: &File) -> io::Result<u64> {
        self.inner.size(file)
    }
    fn truncate(&mut self, file: &mut File, len: u64) -> io::Result<()> {
        if self.faults.truncate.replace(false) {
            return Err(injected());
        }
        self.inner.truncate(file, len)
    }
    fn sync(&mut self, file: &File) -> io::Result<()> {
        if self.faults.sync.replace(false) {
            return Err(injected());
        }
        self.inner.sync(file)
    }
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.inner.remove(name)
    }
    fn list(&self) -> io::Result<Vec<String>> {
        self.inner.list()
    }
    fn sync_dir(&mut self) -> io::Result<()> {
        self.inner.sync_dir()
    }
    fn lock(&mut self) -> io::Result<()> {
        self.inner.lock()
    }
}

// ---------------------------------------------------------------------------
// R1. The memtable

#[test]
fn r1_a_new_memtable_is_empty() {
    let memtable = Memtable::new();
    assert_eq!(memtable.get(b"a"), None);
    assert_eq!(memtable.get(b""), None);
    assert_eq!(memtable, Memtable::default());
}

#[test]
fn r1_a_put_becomes_a_value_with_its_sequence() {
    let mut memtable = Memtable::new();
    memtable.apply(put(7, b"a", b"1"));
    assert_eq!(memtable.get(b"a"), Some(&value(7, b"1")));
    assert_eq!(memtable.get(b"b"), None);
}

#[test]
fn r1_each_record_replaces_the_keys_entry() {
    let mut memtable = Memtable::new();
    memtable.apply(put(1, b"a", b"1"));
    memtable.apply(put(2, b"a", b"2"));
    assert_eq!(
        memtable.get(b"a"),
        Some(&value(2, b"2")),
        "a put replaces a put"
    );

    memtable.apply(del(3, b"a"));
    assert_eq!(
        memtable.get(b"a"),
        Some(&tombstone(3)),
        "a delete replaces a put"
    );

    memtable.apply(put(4, b"a", b"4"));
    assert_eq!(
        memtable.get(b"a"),
        Some(&value(4, b"4")),
        "a put replaces a tombstone"
    );

    memtable.apply(del(5, b"a"));
    memtable.apply(del(6, b"a"));
    assert_eq!(
        memtable.get(b"a"),
        Some(&tombstone(6)),
        "a delete replaces a tombstone"
    );
}

#[test]
fn r1_a_delete_of_an_unknown_key_is_a_tombstone() {
    // Absent and deleted are different answers: in C3, "absent" means "look in the SSTables",
    // and a tombstone means "stop: it was deleted".
    let mut memtable = Memtable::new();
    memtable.apply(del(1, b"ghost"));
    assert_eq!(memtable.get(b"ghost"), Some(&tombstone(1)));
}

#[test]
fn r1_keys_are_compared_byte_for_byte() {
    let keys: [&[u8]; 6] = [b"", b"a", b"a\0", b"A", b"ab", b"\xff"];
    let mut memtable = Memtable::new();
    for (i, key) in keys.iter().enumerate() {
        memtable.apply(put(i as u64 + 1, key, &[i as u8]));
    }
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(
            memtable.get(key),
            Some(&value(i as u64 + 1, &[i as u8])),
            "key {key:?}"
        );
    }
}

#[test]
fn r1_equal_memtables_hold_equal_entries() {
    // The same entries, reached by different histories, are the same state.
    let long = memtable(&[
        put(1, b"a", b"x"),
        del(2, b"a"),
        put(3, b"a", b"1"),
        put(4, b"b", b"2"),
    ]);
    let short = memtable(&[put(3, b"a", b"1"), put(4, b"b", b"2")]);
    assert_eq!(long, short);

    // Every difference counts: a sequence, a value, a tombstone against nothing, an empty
    // value against a tombstone.
    let base = memtable(&[put(1, b"a", b"1")]);
    assert_ne!(base, memtable(&[put(2, b"a", b"1")]));
    assert_ne!(base, memtable(&[put(1, b"a", b"2")]));
    assert_ne!(base, memtable(&[put(1, b"a", b"1"), del(2, b"b")]));
    assert_ne!(memtable(&[put(1, b"a", b"")]), memtable(&[del(1, b"a")]));
}

// ---------------------------------------------------------------------------
// R2. Writing

#[test]
fn r2_get_returns_the_newest_put() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    assert_eq!(get(&engine, b"a"), Some(b"1".to_vec()));
    engine.put(b"a", b"2").unwrap();
    engine.put(b"b", b"3").unwrap();
    assert_eq!(get(&engine, b"a"), Some(b"2".to_vec()));
    assert_eq!(get(&engine, b"b"), Some(b"3".to_vec()));
}

#[test]
fn r2_a_delete_hides_the_key_until_the_next_put() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    engine.put(b"b", b"2").unwrap();
    engine.delete(b"a").unwrap();
    assert_eq!(get(&engine, b"a"), None);
    assert_eq!(
        get(&engine, b"b"),
        Some(b"2".to_vec()),
        "a delete touches only its key"
    );
    engine.put(b"a", b"3").unwrap();
    assert_eq!(get(&engine, b"a"), Some(b"3".to_vec()));
}

#[test]
fn r2_puts_and_deletes_share_one_sequence() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    engine.delete(b"a").unwrap();
    engine.put(b"b", b"2").unwrap();
    engine.delete(b"b").unwrap();
    engine.put(b"a", b"3").unwrap();
    engine.close().unwrap();
    assert_eq!(
        dir.records(),
        [
            put(1, b"a", b"1"),
            del(2, b"a"),
            put(3, b"b", b"2"),
            del(4, b"b"),
            put(5, b"a", b"3")
        ]
    );
}

#[test]
fn r2_a_delete_of_an_unknown_key_is_still_written() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.delete(b"ghost").unwrap();
    engine.put(b"a", b"1").unwrap();
    engine.delete(b"ghost").unwrap();
    assert_eq!(get(&engine, b"ghost"), None);
    engine.close().unwrap();
    assert_eq!(
        dir.records(),
        [del(1, b"ghost"), put(2, b"a", b"1"), del(3, b"ghost")]
    );
}

#[test]
fn r2_rejected_writes_change_nothing() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    let before = dir.bytes();

    let long_key = vec![b'k'; MAX_KEY_LEN + 1];
    let long_value = vec![b'v'; MAX_VALUE_LEN + 1];
    assert!(matches!(
        engine.put(&long_key, b"1"),
        Err(Error::KeyTooLarge(n)) if n == MAX_KEY_LEN + 1
    ));
    assert!(matches!(
        engine.put(b"a", &long_value),
        Err(Error::ValueTooLarge(n)) if n == MAX_VALUE_LEN + 1
    ));
    assert!(matches!(
        engine.delete(&long_key),
        Err(Error::KeyTooLarge(n)) if n == MAX_KEY_LEN + 1
    ));

    assert_eq!(dir.bytes(), before, "a rejected write must write nothing");
    assert_eq!(
        get(&engine, b"a"),
        Some(b"1".to_vec()),
        "a rejected put must not reach the memtable"
    );

    // No sequence number was used, and the engine still writes.
    engine.delete(b"a").unwrap();
    engine.close().unwrap();
    assert_eq!(dir.records(), [put(1, b"a", b"1"), del(2, b"a")]);
}

#[test]
fn r2_a_failed_put_leaves_the_memtable_alone() {
    let dir = TempDir::new();
    let (storage, faults) = FailingStorage::new(&dir);
    let mut engine = Engine::open(storage).unwrap();
    engine.put(b"a", b"1").unwrap();

    faults.sync.set(true);
    assert!(matches!(
        engine.put(b"a", b"2"),
        Err(Error::OutcomeUnknown(_))
    ));
    assert_eq!(
        get(&engine, b"a"),
        Some(b"1".to_vec()),
        "the memtable is updated only after the sync"
    );

    // Poisoned: every write is refused, and reads go on.
    assert!(matches!(engine.put(b"b", b"3"), Err(Error::Poisoned)));
    assert!(matches!(engine.delete(b"a"), Err(Error::Poisoned)));
    assert_eq!(get(&engine, b"a"), Some(b"1".to_vec()));
    assert_eq!(get(&engine, b"b"), None);
}

#[test]
fn r2_a_failed_delete_leaves_the_memtable_alone() {
    let dir = TempDir::new();
    let (storage, faults) = FailingStorage::new(&dir);
    let mut engine = Engine::open(storage).unwrap();
    engine.put(b"a", b"1").unwrap();

    faults.sync.set(true);
    assert!(matches!(engine.delete(b"a"), Err(Error::OutcomeUnknown(_))));
    assert_eq!(
        get(&engine, b"a"),
        Some(b"1".to_vec()),
        "the memtable is updated only after the sync"
    );
    assert!(matches!(engine.put(b"a", b"2"), Err(Error::Poisoned)));
    assert_eq!(get(&engine, b"a"), Some(b"1".to_vec()));
}

// ---------------------------------------------------------------------------
// R3. Reading

#[test]
fn r3_a_missing_key_is_not_found() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    assert_eq!(get(&engine, b"a"), None);
    engine.put(b"a", b"1").unwrap();
    assert_eq!(get(&engine, b"b"), None);
    assert_eq!(get(&engine, b"a\0"), None);
    assert_eq!(get(&engine, b""), None);
}

#[test]
fn r3_an_empty_value_is_found_not_deleted() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"k", b"").unwrap();
    assert_eq!(
        get(&engine, b"k"),
        Some(Vec::new()),
        "an empty value is a value"
    );

    engine.put(b"", b"v").unwrap();
    assert_eq!(
        get(&engine, b""),
        Some(b"v".to_vec()),
        "the empty key is a key"
    );
    engine.delete(b"").unwrap();
    assert_eq!(get(&engine, b""), None);
    assert_eq!(get(&engine, b"k"), Some(Vec::new()));

    engine.close().unwrap();
    let engine = open(&dir);
    assert_eq!(get(&engine, b"k"), Some(Vec::new()), "and after a reopen");
    assert_eq!(get(&engine, b""), None);
}

#[test]
fn r3_an_oversized_key_is_not_found() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    let longest = vec![b'k'; MAX_KEY_LEN];
    engine.put(&longest, b"1").unwrap();
    assert_eq!(get(&engine, &longest), Some(b"1".to_vec()));

    // No such key can have been written, so the answer is "not found", not an error.
    let too_long = vec![b'k'; MAX_KEY_LEN + 1];
    assert!(matches!(engine.get(&too_long), Ok(None)));
}

// ---------------------------------------------------------------------------
// R4. Recovery

#[test]
fn r4_reopen_restores_every_key() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    engine.put(b"b", b"2").unwrap();
    engine.put(b"a", b"3").unwrap();
    engine.delete(b"b").unwrap();
    engine.put(b"c", b"4").unwrap();
    engine.close().unwrap();

    let mut engine = open(&dir);
    assert_eq!(get(&engine, b"a"), Some(b"3".to_vec()));
    assert_eq!(get(&engine, b"b"), None);
    assert_eq!(get(&engine, b"c"), Some(b"4".to_vec()));

    // And the sequence goes on from the delete's and the puts' numbers alike.
    engine.delete(b"c").unwrap();
    engine.close().unwrap();
    assert_eq!(dir.records().last(), Some(&del(6, b"c")));
}

#[test]
fn r4_a_delete_survives_a_crash() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    engine.put(b"b", b"2").unwrap();
    engine.delete(b"a").unwrap();
    drop(engine); // no close: as far as the log is concerned, a crash

    let engine = open(&dir);
    assert_eq!(
        get(&engine, b"a"),
        None,
        "a forgotten delete is a resurrected key"
    );
    assert_eq!(get(&engine, b"b"), Some(b"2".to_vec()));
}

#[test]
fn r4_the_memtable_is_a_replay_of_the_log() {
    const KEYS: usize = 12;
    let key = |i: usize| format!("key{i}").into_bytes();
    let dir = TempDir::new();
    let mut rng = Rng(0x00C2_1BAD_5EED);
    let mut acknowledged = Vec::new();
    let mut expected = Memtable::new();

    // Every key the engine was told about, plus two it never was.
    let check = |engine: &Engine<RealStorage>, expected: &Memtable, when: &str| {
        for i in 0..KEYS + 2 {
            let want = match expected.get(&key(i)) {
                Some(Entry::Value { value, .. }) => Some(value.clone()),
                Some(Entry::Tombstone { .. }) | None => None,
            };
            assert_eq!(get(engine, &key(i)), want, "key{i}, {when}");
        }
    };

    // Three sessions on one directory: the first two end with a close and a crash, so the
    // later ones start from a replay.
    for session in 0..3 {
        let mut engine = open(&dir);
        check(
            &engine,
            &expected,
            &format!("after reopening for session {session}"),
        );
        for _ in 0..200 {
            let sequence = acknowledged.len() as u64 + 1;
            let k = key(rng.below(KEYS));
            let record = if rng.below(4) == 0 {
                engine.delete(&k).unwrap();
                del(sequence, &k)
            } else {
                // One value in sixteen is big enough to cross a block boundary.
                let len = if rng.below(16) == 0 {
                    40_000
                } else {
                    rng.below(100)
                };
                let v: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
                engine.put(&k, &v).unwrap();
                put(sequence, &k, &v)
            };
            expected.apply(record.clone());
            acknowledged.push(record);
        }
        check(&engine, &expected, &format!("during session {session}"));
        match session {
            0 => engine.close().unwrap(),
            _ => drop(engine),
        }
    }

    // The log holds exactly what was acknowledged, and replaying it gives the same memtable.
    let records = dir.records();
    assert_eq!(records, acknowledged);
    let mut replayed = Memtable::new();
    for record in records {
        replayed.apply(record);
    }
    assert_eq!(replayed, expected);
    check(&open(&dir), &expected, "after the last reopen");
}

#[test]
fn r4_sequence_numbers_must_increase_through_the_log() {
    let cases: [(&str, Vec<Record>); 4] = [
        ("goes back", vec![put(5, b"a", b"1"), put(3, b"b", b"2")]),
        ("repeats", vec![put(5, b"a", b"1"), del(5, b"b")]),
        (
            "goes back later",
            vec![
                put(1, b"a", b"1"),
                put(2, b"b", b"2"),
                put(9, b"c", b"3"),
                del(4, b"a"),
            ],
        ),
        ("starts at 0", vec![put(0, b"a", b"1")]),
    ];
    for (name, records) in cases {
        let dir = TempDir::new();
        let bytes = image(&records);
        dir.write(&bytes);
        assert!(
            matches!(open_err(&dir), Error::Corruption(_)),
            "a log whose sequence {name} must not open"
        );
        assert_eq!(
            dir.bytes(),
            bytes,
            "a log whose sequence {name} must be left alone"
        );
    }
}

#[test]
fn r4_gaps_in_the_sequence_are_fine() {
    let dir = TempDir::new();
    dir.write(&image(&[
        put(7, b"a", b"1"),
        del(9, b"a"),
        put(41, b"b", b"2"),
    ]));
    let mut engine = open(&dir);
    assert_eq!(get(&engine, b"a"), None);
    assert_eq!(get(&engine, b"b"), Some(b"2".to_vec()));
    engine.delete(b"b").unwrap();
    engine.close().unwrap();
    assert_eq!(dir.records().last(), Some(&del(42, b"b")));
}

#[test]
fn r4_the_log_decides_an_unknown_outcome() {
    // The sync fails and so does the cut, so the put's bytes stay in the log. The memtable
    // said "1" while the engine was open; after a reopen the log says "2", and the log wins.
    let dir = TempDir::new();
    let (storage, faults) = FailingStorage::new(&dir);
    let mut engine = Engine::open(storage).unwrap();
    engine.put(b"a", b"1").unwrap();
    faults.sync.set(true);
    faults.truncate.set(true);
    assert!(matches!(
        engine.put(b"a", b"2"),
        Err(Error::OutcomeUnknown(_))
    ));
    assert_eq!(get(&engine, b"a"), Some(b"1".to_vec()));
    drop(engine);
    assert_eq!(
        get(&open(&dir), b"a"),
        Some(b"2".to_vec()),
        "recovery kept the put"
    );

    // The sync fails but the cut works, so the put is gone, and "1" it stays.
    let dir = TempDir::new();
    let (storage, faults) = FailingStorage::new(&dir);
    let mut engine = Engine::open(storage).unwrap();
    engine.put(b"a", b"1").unwrap();
    faults.sync.set(true);
    assert!(matches!(engine.delete(b"a"), Err(Error::OutcomeUnknown(_))));
    drop(engine);
    assert_eq!(
        get(&open(&dir), b"a"),
        Some(b"1".to_vec()),
        "recovery found no delete"
    );
}
