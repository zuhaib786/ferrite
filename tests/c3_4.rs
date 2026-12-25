//! C3-4: compaction, and C3's demo.
//!
//! Spec: `exercises/c3-4.md`. Run with `cargo test --test c3_4`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::manifest`).

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ferrite::manifest::Change::{AddTable, AddWal, LastSequence, NextFileNumber};
use ferrite::manifest::{Edit, FileSet, Manifest, TableInfo};
use ferrite::memtable::Entry;
use ferrite::merge::{Item, merge};
use ferrite::record::{Op, Record};
use ferrite::table::{TARGET_BLOCK_LEN, Table, write_table};
use ferrite::wal::Wal;
use ferrite::{Engine, Error, Options, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

const MANIFEST: &str = "MANIFEST";
const LOCK: &str = "LOCK";

/// The memtable limit most tests use: two of `put_n`'s writes fill it.
const LIMIT: usize = 20;

fn wal(n: u64) -> String {
    format!("{n:06}.wal")
}

fn sst(n: u64) -> String {
    format!("{n:06}.sst")
}

/// Two of `put_n`'s writes fill the memtable, and `compact_at` tables start a compaction.
fn options(compact_at: usize) -> Options {
    Options {
        memtable_limit: LIMIT,
        compact_at,
    }
}

/// No automatic compaction: only `compact` compacts.
const NEVER: usize = usize::MAX;

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c3-4-{}-{n}", std::process::id()));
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
    fn open_logged(&self, compact_at: usize) -> (Engine<TestStorage>, Calls) {
        let (storage, calls) = self.test_storage();
        let engine = Engine::open_with(storage, options(compact_at)).unwrap();
        (engine, calls)
    }

    fn open(&self, compact_at: usize) -> Engine<TestStorage> {
        self.open_logged(compact_at).0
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

    /// Every entry of a table, read with R1's `Table::iter`.
    fn entries(&self, name: &str) -> Vec<(Vec<u8>, Entry)> {
        let mut storage = self.storage();
        let table = Table::open(&mut storage, name).unwrap();
        table.iter(&storage).map(|item| item.unwrap()).collect()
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
    /// Once a call has failed, fail every later one too, as if the process had died.
    crash: bool,
    /// Every read: the file's name and the offset.
    reads: Vec<(String, u64)>,
    fail_reads: bool,
}

impl Calls {
    /// The calls recorded since the last `take`.
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().log)
    }

    /// Fails the `n`th call from now, and only that one.
    fn fail_in(&self, n: usize) {
        self.0.borrow_mut().fail_in = Some(n);
    }

    /// Fails the `n`th call from now and every one after it: what the disk sees when the
    /// process dies there.
    fn crash_in(&self, n: usize) {
        self.fail_in(n);
        self.0.borrow_mut().crash = true;
    }

    fn take_reads(&self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.0.borrow_mut().reads)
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
                if !state.crash {
                    state.fail_in = None;
                }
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
        let mut state = self.calls.0.borrow_mut();
        state.reads.push((file.name.clone(), offset));
        if state.fail_reads {
            return Err(injected());
        }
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

fn value_at(sequence: u64, value: &[u8]) -> Entry {
    Entry::Value {
        sequence,
        value: value.to_vec(),
    }
}

fn tombstone(sequence: u64) -> Entry {
    Entry::Tombstone { sequence }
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

/// Writes `entries` as table `name`.
fn write_entries<S: Storage>(storage: &mut S, name: &str, entries: &[(Vec<u8>, Entry)]) {
    let entries = entries.iter().map(|(key, entry)| (key.as_slice(), entry));
    write_table(storage, name, entries).unwrap();
}

/// How many bytes an entry takes in a block: a record's 17-byte header, the key and the value.
fn encoded_len((key, entry): &(Vec<u8>, Entry)) -> usize {
    let value_len = match entry {
        Entry::Value { value, .. } => value.len(),
        Entry::Tombstone { .. } => 0,
    };
    17 + key.len() + value_len
}

/// Which block each entry is in: a block closes once it reaches `TARGET_BLOCK_LEN` (C3-1).
fn blocks_of(entries: &[(Vec<u8>, Entry)]) -> Vec<usize> {
    let (mut block, mut len) = (0, 0);
    let mut blocks = Vec::new();
    for entry in entries {
        blocks.push(block);
        len += encoded_len(entry);
        if len >= TARGET_BLOCK_LEN {
            (block, len) = (block + 1, 0);
        }
    }
    blocks
}

/// `n` entries in key order, a fifth of them tombstones, with sequences in no order.
fn random_entries(rng: &mut Rng, n: usize, max_value: usize) -> Vec<(Vec<u8>, Entry)> {
    let mut entries = BTreeMap::new();
    while entries.len() < n {
        let key = format!("{:x}", rng.below(1 << 24)).into_bytes();
        let sequence = 1 + rng.below(1_000_000) as u64;
        let entry = if rng.below(5) == 0 {
            tombstone(sequence)
        } else {
            value_at(sequence, &vec![b'v'; rng.below(max_value + 1)])
        };
        entries.insert(key, entry);
    }
    entries.into_iter().collect()
}

// ---------------------------------------------------------------------------
// R0. Unlocking

#[test]
fn r0_a_dropped_storage_is_unlocked_while_child_processes_start() {
    let dir = TempDir::new();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // `ferrite` without arguments prints its usage and exits.
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let mut command = Command::new(BIN);
                command.stdin(Stdio::null()).stderr(Stdio::null());
                command.status().unwrap();
            }
        });
        let start = Instant::now();
        let (mut locks, mut refused) = (0, 0);
        while start.elapsed() < Duration::from_millis(1_500) {
            // Dropped at the end of each round, so the next one must get the lock.
            locks += 1;
            refused += usize::from(dir.storage().lock().is_err());
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(
            refused, 0,
            "of {locks} locks, each after the last was dropped"
        );
    });
}

// ---------------------------------------------------------------------------
// R1. Reading a table in order

#[test]
fn r1_iter_yields_every_entry_in_key_order() {
    let mut rng = Rng(0x5EED_1101);
    let mut cases = vec![
        Vec::new(),
        vec![(Vec::new(), value_at(7, b""))], // an empty key with an empty value
        vec![(b"gone".to_vec(), tombstone(3))],
    ];
    for (n, max_value) in [(1, 10), (50, 40), (400, 60), (60, 9_000)] {
        cases.push(random_entries(&mut rng, n, max_value));
    }
    for (i, entries) in cases.iter().enumerate() {
        let dir = TempDir::new();
        write_entries(&mut dir.storage(), &sst(1), entries);
        assert!(dir.entries(&sst(1)) == *entries, "case {i}");
    }
}

#[test]
fn r1_iter_reads_one_block_at_a_time() {
    let entries = random_entries(&mut Rng(0x5EED_1102), 400, 60);
    let blocks = blocks_of(&entries);
    assert!(*blocks.last().unwrap() >= 3, "the table should have blocks");

    let dir = TempDir::new();
    let (mut storage, calls) = dir.test_storage();
    write_entries(&mut storage, &sst(1), &entries);
    let table = Table::open(&mut storage, &sst(1)).unwrap();
    calls.take_reads();

    let mut iter = table.iter(&storage);
    assert_eq!(calls.take_reads(), [], "`iter` itself reads nothing");
    let mut offsets = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        iter.next().unwrap().unwrap();
        offsets.extend(calls.take_reads().into_iter().map(|(_, offset)| offset));
        assert_eq!(
            offsets.len(),
            block + 1,
            "entry {i} is in block {block}: that many blocks and one should have been read"
        );
    }
    assert!(iter.next().is_none());
    assert_eq!(calls.take_reads(), [], "the end takes no read");
    assert!(
        offsets.windows(2).all(|w| w[0] < w[1]),
        "each block once, in order: {offsets:?}"
    );
}

#[test]
fn r1_a_damaged_block_is_an_error_then_the_end() {
    // Keys `k000` to `k299`, all the same size, so each entry's place in the file is known.
    let entries: Vec<_> = (0..300)
        .map(|n| {
            (
                format!("k{n:03}").into_bytes(),
                value_at(n + 1, &[b'v'; 40]),
            )
        })
        .collect();
    let len = encoded_len(&entries[0]);
    let blocks = blocks_of(&entries);
    let last_of_block_1 = blocks.iter().rposition(|&b| b == 1).unwrap();
    let inside_block_1 = last_of_block_1 - 5;
    let first_of_block_1 = blocks.iter().position(|&b| b == 1).unwrap();
    let at = |entry: usize| 6 + entry * len; // after the 6-byte file header

    // (what, the byte to change, its new value)
    let damage = [
        (
            "a value that runs past its block",
            at(inside_block_1) + 15,
            9,
        ),
        ("an op that doesn't exist", at(inside_block_1) + 8, 7),
        // `k0xx` becomes `k9xx`: the next key is smaller.
        ("keys out of order", at(inside_block_1) + 17 + 1, b'9'),
        // The last key goes up, so the order holds, but the index says otherwise.
        (
            "a last key the index doesn't have",
            at(last_of_block_1) + 17 + 3,
            b'~',
        ),
    ];
    for (what, offset, byte) in damage {
        let dir = TempDir::new();
        write_entries(&mut dir.storage(), &sst(1), &entries);
        let mut bytes = fs::read(dir.path().join(sst(1))).unwrap();
        assert_ne!(bytes[offset], byte);
        bytes[offset] = byte;
        fs::write(dir.path().join(sst(1)), bytes).unwrap();

        let mut storage = dir.storage();
        let table = Table::open(&mut storage, &sst(1)).unwrap();
        let mut iter = table.iter(&storage);
        for entry in &entries[..first_of_block_1] {
            assert!(iter.next().unwrap().unwrap() == *entry, "{what}: block 0");
        }
        let error = iter
            .by_ref()
            .take(last_of_block_1 - first_of_block_1 + 1)
            .find_map(Result::err);
        assert!(
            matches!(error, Some(Error::Corruption(_))),
            "{what}: expected Corruption within the block, got {error:?}"
        );
        assert!(iter.next().is_none(), "{what}: nothing follows an error");
        assert!(iter.next().is_none(), "{what}: nothing follows an error");
    }
}

#[test]
fn r1_a_failed_read_is_an_error_then_the_end() {
    let entries = random_entries(&mut Rng(0x5EED_1103), 400, 60);
    let in_block_0 = blocks_of(&entries).iter().filter(|&&b| b == 0).count();
    let dir = TempDir::new();
    let (mut storage, calls) = dir.test_storage();
    write_entries(&mut storage, &sst(1), &entries);
    let table = Table::open(&mut storage, &sst(1)).unwrap();

    let mut iter = table.iter(&storage);
    for _ in 0..in_block_0 {
        iter.next().unwrap().unwrap();
    }
    calls.0.borrow_mut().fail_reads = true;
    assert!(matches!(iter.next(), Some(Err(Error::Io(_)))));
    calls.0.borrow_mut().fail_reads = false;
    assert!(iter.next().is_none(), "nothing follows an error");
}

// ---------------------------------------------------------------------------
// R2. Merging

fn ok(entries: Vec<(Vec<u8>, Entry)>) -> std::vec::IntoIter<Item> {
    entries.into_iter().map(Ok).collect::<Vec<_>>().into_iter()
}

#[test]
fn r2_the_newest_entry_of_each_key_wins() {
    let (a, b, c, d) = (b"a".to_vec(), b"b".to_vec(), b"c".to_vec(), b"d".to_vec());
    let oldest = vec![
        (a.clone(), value_at(1, b"a1")),
        (b.clone(), value_at(2, b"b2")),
        (c.clone(), value_at(3, b"c3")),
    ];
    let middle = vec![(b.clone(), tombstone(5)), (d.clone(), value_at(4, b"d4"))];
    let newest = vec![(b.clone(), value_at(8, b"b8")), (c.clone(), tombstone(9))];
    let expected = vec![
        (a, value_at(1, b"a1")),
        (b, value_at(8, b"b8")),
        (c, tombstone(9)), // kept: `merge` can't know whether it's safe to drop
        (d, value_at(4, b"d4")),
    ];
    let sources = [oldest, middle, newest];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let merged: Result<Vec<_>, _> =
            merge(order.map(|i| ok(sources[i].clone())).into()).collect();
        assert_eq!(merged.unwrap(), expected, "sources in the order {order:?}");
    }
}

#[test]
fn r2_merge_matches_a_model() {
    let mut rng = Rng(0x5EED_1201);
    for round in 0..300 {
        let mut sequence = 0;
        let mut model = BTreeMap::new();
        let mut sources = Vec::new();
        for _ in 0..rng.below(7) {
            let mut source = BTreeMap::new();
            for _ in 0..rng.below(25) {
                sequence += 1;
                let key = vec![b'a' + rng.below(12) as u8; rng.below(3)];
                let entry = if rng.below(3) == 0 {
                    tombstone(sequence)
                } else {
                    value_at(sequence, &sequence.to_le_bytes())
                };
                source.insert(key.clone(), entry.clone());
                model.insert(key, entry);
            }
            let at = rng.below(sources.len() + 1);
            sources.insert(at, ok(source.into_iter().collect()));
        }
        let merged: Result<Vec<_>, _> = merge(sources).collect();
        let expected: Vec<_> = model.into_iter().collect();
        assert_eq!(merged.unwrap(), expected, "round {round}");
    }
}

#[test]
fn r2_merge_holds_one_entry_of_each_source() {
    // Source `s` has the keys `s`, `s + 3`, `s + 6`, ..., so no key is in two of them.
    let pulled: Vec<Rc<Cell<usize>>> = (0..3).map(|_| Rc::default()).collect();
    let sources = (0..3)
        .map(|s| {
            let pulled = pulled[s].clone();
            (0..100).map(move |i| {
                pulled.set(pulled.get() + 1);
                Ok((
                    vec![(s + 3 * i) as u8],
                    value_at(1 + (s * 100 + i) as u64, b""),
                ))
            })
        })
        .collect();
    let mut merged = merge(sources);
    for n in 0..85 {
        let (key, _) = merged.next().unwrap().unwrap();
        assert_eq!(key, [n as u8]);
        for (s, pulled) in pulled.iter().enumerate() {
            let yielded = (n + 3 - s) / 3;
            assert!(
                pulled.get() <= yielded + 1,
                "after {} entries, source {s} was asked for {}, but {yielded} of its entries \
                 have been yielded",
                n + 1,
                pulled.get()
            );
        }
    }
}

#[test]
fn r2_an_error_ends_the_merge() {
    let source = |keys: std::ops::Range<u8>, first: u64| -> Vec<Item> {
        keys.zip(first..)
            .map(|(key, sequence)| Ok((vec![key], value_at(sequence, b""))))
            .collect()
    };
    let mut failing = source(0..5, 100);
    failing.push(Err(Error::Corruption("made up by the test")));
    let sources = vec![source(0..20, 1).into_iter(), failing.into_iter()];

    let mut merged = merge(sources);
    let mut yielded = Vec::new();
    let error = loop {
        match merged.next() {
            Some(Ok(item)) => yielded.push(item),
            Some(Err(e)) => break e,
            None => panic!("the merge ended without its source's error"),
        }
    };
    assert!(matches!(error, Error::Corruption("made up by the test")));
    // The failing source could have held a newer entry for any key past its last good one.
    for (key, entry) in &yielded {
        assert!(
            key[0] < 5,
            "{key:?} was yielded without knowing it's the newest"
        );
        assert_eq!(entry.sequence(), 100 + key[0] as u64);
    }
    assert!(merged.next().is_none(), "nothing follows an error");
}

// ---------------------------------------------------------------------------
// R3. Compacting

/// Three tables and a memtable. WAL 6 is live, and so are tables 3 (`k1`, `k2`), 5 (`k1`, `k3`)
/// and 7 (`k4`). The memtable holds `k2`'s tombstone and `k5`.
fn three_tables(engine: &mut Engine<TestStorage>) {
    engine.put(b"k1", b"old-old-1").unwrap(); // 1
    engine.put(b"k2", b"value-02").unwrap(); // 2
    engine.put(b"k1", b"value-01").unwrap(); // 3, after the first flush
    engine.put(b"k3", b"value-03").unwrap(); // 4
    engine.put(b"k4", b"value-and-a-bit-04").unwrap(); // 5, after the second
    engine.delete(b"k2").unwrap(); // 6, after the third
    engine.put(b"k5", b"value-05").unwrap(); // 7
}

fn assert_three_tables_read<S: Storage>(engine: &Engine<S>, what: &str) {
    let expected: [(&[u8], Option<&[u8]>); 6] = [
        (b"k1", Some(b"value-01")),
        (b"k2", None),
        (b"k3", Some(b"value-03")),
        (b"k4", Some(b"value-and-a-bit-04")),
        (b"k5", Some(b"value-05")),
        (b"k6", None),
    ];
    for (key, value) in expected {
        let name = String::from_utf8_lossy(key);
        assert_eq!(engine.get(key).unwrap().as_deref(), value, "{what}: {name}");
    }
}

/// The calls `compact` makes on `three_tables`.
fn compaction_calls() -> Vec<String> {
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(NEVER);
    three_tables(&mut engine);
    calls.take();
    engine.compact().unwrap();
    calls.take()
}

#[test]
fn r3_compact_merges_every_table_into_one() {
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(NEVER);
    three_tables(&mut engine);
    assert_three_tables_read(&engine, "before");
    engine.compact().unwrap();
    calls.take_reads();
    assert_three_tables_read(&engine, "after");
    let reads = calls.take_reads();
    assert!(
        !reads.is_empty() && reads.iter().all(|(name, _)| *name == sst(8)),
        "after a compaction, `get` reads only the new table: {reads:?}"
    );
    drop(engine);

    // The combined range, 1 to 5, though the entry with sequence 1 is gone.
    assert_eq!(dir.state(), set(5, 9, &[6], &[(8, t(1, 5))]));
    assert_eq!(dir.files(), dir.live_files());
    assert_eq!(
        dir.entries(&sst(8)),
        [
            (b"k1".to_vec(), value_at(3, b"value-01")),
            // Its tombstone is in the memtable, which a compaction doesn't look at.
            (b"k2".to_vec(), value_at(2, b"value-02")),
            (b"k3".to_vec(), value_at(4, b"value-03")),
            (b"k4".to_vec(), value_at(5, b"value-and-a-bit-04")),
        ]
    );
    // The memtable and its WAL are as they were.
    assert_eq!(dir.records(&wal(6)).len(), 2);
    assert_three_tables_read(&dir.open(NEVER), "after reopening");
}

#[test]
fn r3_compacting_again_and_flushing_after_it_work() {
    let dir = TempDir::new();
    let mut engine = dir.open(NEVER);
    three_tables(&mut engine);
    engine.compact().unwrap();
    engine.put(b"k3", b"newer-03").unwrap(); // 8: the memtable holds 22 bytes now
    engine.put(b"k6", b"value-06").unwrap(); // 9, after a flush
    assert_eq!(engine.get(b"k3").unwrap().unwrap(), b"newer-03");
    assert_eq!(engine.get(b"k2").unwrap(), None);
    engine.compact().unwrap();
    assert_eq!(engine.get(b"k3").unwrap().unwrap(), b"newer-03");
    assert_eq!(engine.get(b"k2").unwrap(), None);
    drop(engine);
    // The flush took 9 and 10, and the second compaction 11. `k2`'s tombstone reached a table
    // this time, so both it and the value under it are gone.
    assert_eq!(dir.state(), set(8, 12, &[9], &[(11, t(1, 8))]));
    let keys: Vec<_> = dir.entries(&sst(11)).into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, [b"k1", b"k3", b"k4", b"k5"]);
    assert_eq!(dir.files(), dir.live_files());
}

#[test]
fn r3_a_single_table_is_compacted_too() {
    let dir = TempDir::new();
    let mut engine = dir.open(NEVER);
    engine.put(b"a", b"0123456789").unwrap();
    engine.delete(b"a-key-that-was-never-put").unwrap();
    engine.put(b"b", b"1").unwrap(); // flushes the two before it
    engine.compact().unwrap();
    drop(engine);
    assert_eq!(dir.state(), set(2, 5, &[2], &[(4, t(1, 2))]));
    assert_eq!(
        dir.entries(&sst(4)),
        [(b"a".to_vec(), value_at(1, b"0123456789"))]
    );
}

#[test]
fn r3_a_compaction_that_leaves_nothing_writes_no_table() {
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(NEVER);
    engine.put(b"a-key", b"0123456789-12345").unwrap(); // 1: fills the memtable
    engine.delete(b"a-key").unwrap(); // 2, after a flush
    engine.delete(b"another-key-of-20-by").unwrap(); // 3: fills it again
    engine.delete(b"b").unwrap(); // 4, after a flush
    calls.take();
    engine.compact().unwrap();
    let log = calls.take();
    assert!(
        !log.iter().any(|c| c.starts_with("create ")),
        "every entry was dropped, so there's no table to write: {log:#?}"
    );
    assert_eq!(engine.get(b"a-key").unwrap(), None);
    drop(engine);

    assert_eq!(dir.state(), set(3, 6, &[4], &[]));
    assert_eq!(dir.files(), dir.live_files());
    // With no table left, only the manifest and the WAL know the last sequence.
    let mut engine = dir.open(NEVER);
    engine.put(b"c", b"1").unwrap();
    drop(engine);
    assert_eq!(dir.records(&wal(4))[1], put(5, b"c", b"1"));
}

#[test]
fn r3_compact_without_tables_does_nothing() {
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(NEVER);
    engine.put(b"a", b"1").unwrap();
    calls.take();
    engine.compact().unwrap();
    assert_eq!(calls.take(), Vec::<String>::new());
    assert_eq!(engine.get(b"a").unwrap().unwrap(), b"1");
    engine.put(b"b", b"2").unwrap();
}

#[test]
fn r3_a_compaction_commits_in_order() {
    let log = compaction_calls();
    let created = find(&log, "create 000008.sst", 0);
    let synced = find_last(&log, "sync 000008.sst", log.len());
    let committed = find(&log, "sync MANIFEST", 0);
    let appended = find(&log, "append MANIFEST", 0);
    assert!(
        created < synced && synced < appended,
        "the new table must be durable before the edit that names it: {log:#?}"
    );
    assert_dir_synced_between(&log, created, appended, "the new table's name");
    assert_eq!(
        log.iter().filter(|c| *c == "sync MANIFEST").count(),
        1,
        "one edit commits the whole compaction: {log:#?}"
    );
    for old in [3, 5, 7] {
        let removed = find(&log, &format!("remove {}", sst(old)), 0);
        assert!(
            committed < removed,
            "table {old} is live until the edit is synced: {log:#?}"
        );
    }
    assert_eq!(log.last().map(String::as_str), Some("sync_dir"), "{log:#?}");
}

/// Compacts `three_tables` with call `k` failing, then checks everything a caller can see,
/// before and after a reopen.
fn fail_a_compaction(k: usize, call: &str, committed: usize, crash: bool) {
    let what = if crash {
        format!("crashing at {call:?} (call {k})")
    } else {
        format!("failing {call:?} (call {k})")
    };
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(NEVER);
    three_tables(&mut engine);
    calls.take();
    if crash {
        calls.crash_in(k);
    } else {
        calls.fail_in(k);
    }
    let result = engine.compact();
    if k > committed {
        // The edit is durable: the compaction happened, and what's left over is garbage.
        assert!(result.is_ok(), "{what}: got {result:?}");
    } else {
        assert!(
            matches!(result, Err(Error::Io(_))),
            "{what}: expected Err(Error::Io(_)), got {result:?}"
        );
        assert!(
            matches!(engine.put(b"k9", b"9"), Err(Error::Poisoned)),
            "{what}: a failed compaction poisons the engine"
        );
        assert!(matches!(engine.compact(), Err(Error::Poisoned)), "{what}");
    }
    assert_three_tables_read(&engine, &what);
    drop(engine);

    let mut engine = dir.open(NEVER);
    assert_three_tables_read(&engine, &format!("{what}, after reopening"));
    // Later flushes and compactions work, whatever numbers the failed one used.
    three_tables(&mut engine);
    engine
        .compact()
        .unwrap_or_else(|e| panic!("{what}: a later compaction failed: {e:?}"));
    assert_three_tables_read(&engine, &format!("{what}, after another compaction"));
    drop(engine);
    assert_eq!(dir.state().tables.len(), 1, "{what}");
    assert_eq!(dir.files(), dir.live_files(), "{what}: orphans left behind");
}

#[test]
fn r3_a_failure_at_any_call_of_a_compaction() {
    let log = compaction_calls();
    let committed = find(&log, "sync MANIFEST", 0);
    for (k, call) in log.iter().enumerate() {
        fail_a_compaction(k, call, committed, false);
    }
}

#[test]
fn r3_a_crash_at_any_call_of_a_compaction() {
    let log = compaction_calls();
    let committed = find(&log, "sync MANIFEST", 0);
    for (k, call) in log.iter().enumerate() {
        fail_a_compaction(k, call, committed, true);
    }
}

#[test]
fn r3_a_damaged_table_fails_the_compaction_and_nothing_else() {
    let dir = TempDir::new();
    let mut engine = dir.open(NEVER);
    three_tables(&mut engine);
    drop(engine);
    let mut bytes = fs::read(dir.path().join(sst(5))).unwrap();
    bytes[6 + 8] = 7; // the first entry's op: neither a put nor a delete
    fs::write(dir.path().join(sst(5)), &bytes).unwrap();

    let mut engine = dir.open(NEVER);
    assert!(matches!(engine.compact(), Err(Error::Corruption(_))));
    assert!(matches!(engine.put(b"k9", b"9"), Err(Error::Poisoned)));
    assert_eq!(engine.get(b"k5").unwrap().unwrap(), b"value-05");
    drop(engine);
    // Every table is still there, the damaged one too: someone may be able to repair it.
    drop(dir.open(NEVER));
    let tables: Vec<u64> = dir.state().tables.into_keys().collect();
    assert_eq!(tables, [3, 5, 7]);
    assert_eq!(dir.files(), dir.live_files());
    assert_eq!(fs::read(dir.path().join(sst(5))).unwrap(), bytes);
}

// ---------------------------------------------------------------------------
// R4. When to compact

#[test]
fn r4_the_default_is_four_tables() {
    assert_eq!(
        Options::default(),
        Options {
            memtable_limit: 4 * 1024 * 1024,
            compact_at: 4
        }
    );
}

#[test]
fn r4_the_flush_that_reaches_compact_at_compacts() {
    // Every write but the first flushes the one before it.
    let big = [b'v'; 30];
    for (compact_at, expected) in [
        (1, [0, 1, 1, 1, 1, 1, 1, 1]),
        (2, [0, 1, 1, 1, 1, 1, 1, 1]),
        (3, [0, 1, 2, 1, 2, 1, 2, 1]),
        (4, [0, 1, 2, 3, 1, 2, 3, 1]),
    ] {
        let dir = TempDir::new();
        for (n, expected) in expected.into_iter().enumerate() {
            let mut engine = dir.open(compact_at);
            engine.put(&key(n), &big).unwrap();
            for m in 0..=n {
                assert_eq!(engine.get(&key(m)).unwrap().unwrap(), big);
            }
            drop(engine);
            assert_eq!(
                dir.state().tables.len(),
                expected,
                "compact_at {compact_at}: tables after write {}",
                n + 1
            );
            assert_eq!(dir.files(), dir.live_files());
        }
    }
}

#[test]
fn r4_a_write_that_does_not_flush_does_not_compact() {
    let dir = TempDir::new();
    let (mut engine, calls) = dir.open_logged(1);
    for n in 1..=3 {
        put_n(&mut engine, n); // the third flushes, and compacts the one table there is
    }
    calls.take();
    put_n(&mut engine, 4);
    assert_eq!(
        calls.take(),
        ["append 000002.wal", "sync 000002.wal"],
        "one table is `compact_at` here, but only a flush starts a compaction"
    );
}

/// A write that flushes, compacts and appends: the calls it makes, from a clean run.
fn compacting_put(engine: &mut Engine<TestStorage>) -> Result<(), Error> {
    engine.put(&key(5), &value(5))
}

fn ready_to_compact(dir: &TempDir) -> (Engine<TestStorage>, Calls) {
    let (mut engine, calls) = dir.open_logged(2);
    for n in 1..=4 {
        put_n(&mut engine, n);
    }
    calls.take();
    (engine, calls)
}

#[test]
fn r4_the_compaction_comes_after_the_flush_and_before_the_append() {
    let dir = TempDir::new();
    let (mut engine, calls) = ready_to_compact(&dir);
    compacting_put(&mut engine).unwrap();
    let log = calls.take();
    // Files: WAL 2 and table 3, then WAL 4 and table 5, then the compaction's table 6.
    let flushed = find(&log, "sync MANIFEST", 0);
    let created = find(&log, "create 000006.sst", 0);
    let compacted = find(&log, "sync MANIFEST", flushed + 1);
    let appended = find_last(&log, "append 000004.wal", log.len());
    assert!(
        flushed < created && created < compacted && compacted < appended,
        "{log:#?}"
    );
}

#[test]
fn r4_a_failed_compaction_fails_the_write_that_started_it() {
    let log = {
        let dir = TempDir::new();
        let (mut engine, calls) = ready_to_compact(&dir);
        compacting_put(&mut engine).unwrap();
        calls.take()
    };
    let flushed = find(&log, "sync MANIFEST", 0);
    let compacted = find(&log, "sync MANIFEST", flushed + 1);
    let own_append = find_last(&log, "append 000004.wal", log.len());
    let started = find(&log, "create 000006.sst", 0);

    for (k, call) in log.iter().enumerate().take(own_append).skip(started) {
        let what = format!("failing {call:?} (call {k})");
        let dir = TempDir::new();
        let (mut engine, calls) = ready_to_compact(&dir);
        calls.fail_in(k);
        let result = compacting_put(&mut engine);
        let written = k > compacted;
        if written {
            assert!(result.is_ok(), "{what}: got {result:?}");
        } else {
            assert!(
                matches!(result, Err(Error::Io(_))),
                "{what}: the write was never made, so expected Io, got {result:?}"
            );
            assert!(
                matches!(engine.put(&key(6), &value(6)), Err(Error::Poisoned)),
                "{what}"
            );
        }
        for reopened in [false, true] {
            if reopened {
                drop(engine);
                engine = dir.open(2);
            }
            for n in 1..=4 {
                assert_eq!(engine.get(&key(n)).unwrap(), Some(value(n)), "{what}: k{n}");
            }
            let own = written.then(|| value(5));
            assert_eq!(engine.get(&key(5)).unwrap(), own, "{what}: its own key");
        }
        drop(engine);
        assert_eq!(dir.files(), dir.live_files(), "{what}: orphans left behind");
    }
}

#[test]
fn r4_a_model_survives_flushes_compactions_and_reopens() {
    for seed in 1..=8u64 {
        let mut rng = Rng(0x5EED_1400 + seed);
        let compact_at = 1 + rng.below(5);
        let dir = TempDir::new();
        let mut engine = dir.open(compact_at);
        let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut writes = 0;
        for step in 0..500 {
            let key = key(rng.below(24));
            match rng.below(100) {
                0..50 => {
                    let value = vec![b'a' + rng.below(26) as u8; rng.below(20)];
                    engine.put(&key, &value).unwrap();
                    model.insert(key, value);
                    writes += 1;
                }
                50..95 => {
                    engine.delete(&key).unwrap();
                    model.remove(&key);
                    writes += 1;
                }
                95..98 => engine.compact().unwrap(),
                _ => {
                    drop(engine);
                    let state = dir.state();
                    assert_eq!(dir.files(), dir.live_files(), "seed {seed}, step {step}");
                    assert!(
                        state.tables.len() < compact_at.max(2),
                        "seed {seed}, step {step}: {} tables with compact_at {compact_at}",
                        state.tables.len()
                    );
                    engine = dir.open(compact_at);
                }
            }
            for n in 0..24 {
                let key = self::key(n);
                assert_eq!(
                    engine.get(&key).unwrap().as_ref(),
                    model.get(&key),
                    "seed {seed}, step {step}, k{n}"
                );
            }
        }
        // Compacted, each table entry is a live key's, or older than something in the WAL.
        engine.compact().unwrap();
        drop(engine);
        let state = dir.state();
        let [live] = state.wals.iter().copied().collect::<Vec<_>>()[..] else {
            panic!("not one WAL: {state:?}");
        };
        let records = dir.records(&wal(live));
        if let Some(last) = records.last() {
            assert_eq!(
                last.sequence, writes,
                "seed {seed}: every write has a number"
            );
        }
        for &number in state.tables.keys() {
            for (key, entry) in dir.entries(&sst(number)) {
                assert!(
                    matches!(entry, Entry::Value { .. }),
                    "seed {seed}: a full compaction left a tombstone for {key:?}"
                );
                let in_wal = records.iter().any(|r| match &r.op {
                    Op::Put { key: k, .. } | Op::Delete { key: k } => *k == key,
                });
                assert!(model.contains_key(&key) || in_wal, "seed {seed}: {key:?}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// R5. The demo: a crash in the middle of a compaction

const BIN: &str = env!("CARGO_BIN_EXE_ferrite");

#[test]
fn r5_the_repl_compacts() {
    let dir = TempDir::new();
    let mut child = Command::new(BIN)
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = b"compact\nput a 1\ncompact\nget a\ncompact now\nCOMPACT\nget a\n";
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 7, "one line per command: {lines:?}");
    assert_eq!(lines[..4], ["ok", "ok", "ok", "1"]);
    assert!(lines[4].starts_with("error: "), "{lines:?}");
    assert!(lines[5].starts_with("error: "), "{lines:?}");
    assert_eq!(lines[6], "1");
}

/// What `build_demo` leaves: every key ever written, with its value or `None` if it's deleted.
type Expected = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// Eight tables of 3,000 entries over 6,000 keys, a third of the entries tombstones, and an
/// empty WAL. Built with the crate's writers, because 24,000 synced puts would take minutes.
fn build_demo(dir: &TempDir) -> Expected {
    let mut rng = Rng(0x5EED_1500);
    let mut storage = dir.storage();
    let mut expected = Expected::new();
    let mut changes = vec![NextFileNumber(10), AddWal(1)];
    let mut sequence = 0;
    Wal::create(&mut storage, &wal(1)).unwrap();
    for number in 2..10 {
        let first = sequence + 1;
        let mut entries = BTreeMap::new();
        for _ in 0..3_000 {
            sequence += 1;
            let key = format!("key-{:05}", rng.below(6_000)).into_bytes();
            let (entry, value) = if rng.below(3) == 0 {
                (tombstone(sequence), None)
            } else {
                let value = format!("{sequence:0100}").into_bytes();
                (value_at(sequence, &value), Some(value))
            };
            entries.insert(key.clone(), entry);
            expected.insert(key, value);
        }
        write_entries(
            &mut storage,
            &sst(number),
            &entries.into_iter().collect::<Vec<_>>(),
        );
        changes.push(AddTable(number, t(first, sequence)));
    }
    changes.push(LastSequence(sequence));
    let mut manifest = Manifest::create(&mut storage, MANIFEST).unwrap();
    manifest.append(&mut storage, &Edit(changes)).unwrap();
    expected
}

/// Starts a REPL on `dir`, waits until it answers, sends `compact`, and kills it with SIGKILL
/// after `delay`, or lets it finish if there's none. Returns whether it said `ok`, and how long
/// that took.
fn compact_in_a_repl(dir: &TempDir, delay: Option<Duration>) -> (bool, Duration) {
    let mut child = Command::new(BIN)
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdin.write_all(b"get no-such-key\n").unwrap();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line, "(not found)\n");

    let start = Instant::now();
    stdin.write_all(b"compact\n").unwrap();
    if let Some(delay) = delay {
        std::thread::sleep(delay);
        child.kill().unwrap(); // SIGKILL
    }
    line.clear();
    stdout.read_line(&mut line).unwrap(); // the answer, or nothing if it died first
    let took = start.elapsed();
    drop(stdin);
    child.wait().unwrap();
    assert!(
        line == "ok\n" || (line.is_empty() && delay.is_some()),
        "{line:?}"
    );
    (line == "ok\n", took)
}

#[test]
fn r5_kill_9_during_a_compaction_loses_nothing() {
    const ROUNDS: u32 = 8;
    // Round 0 isn't killed: it says how long a compaction takes here.
    let mut whole = Duration::ZERO;
    for round in 0..=ROUNDS {
        let dir = TempDir::new();
        let expected = build_demo(&dir);
        let delay = (round > 0).then(|| whole * (2 * round - 1) / (2 * ROUNDS));
        let (said_ok, took) = compact_in_a_repl(&dir, delay);
        if round == 0 {
            whole = took;
        }

        let left = dir.files().len();
        let engine = Engine::open(dir.storage()).unwrap();
        for (key, value) in &expected {
            assert_eq!(
                engine.get(key).unwrap(),
                *value,
                "round {round}: {}",
                String::from_utf8_lossy(key)
            );
        }
        drop(engine);
        let tables: Vec<u64> = dir.state().tables.into_keys().collect();
        println!(
            "round {round}: killed after {delay:?} (a whole one takes {whole:?}), said ok: \
             {said_ok}, {left} files left, live tables {tables:?}"
        );
        // One edit is the commit, so it's all eight or the merged one, never a mix.
        assert!(
            tables == [10] || (!said_ok && tables == [2, 3, 4, 5, 6, 7, 8, 9]),
            "round {round}: said ok: {said_ok}, live tables: {tables:?}"
        );
        assert_eq!(dir.files(), dir.live_files(), "round {round}");
    }
}
