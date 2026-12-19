//! C3-2: the manifest, and the log it shares with the WAL.
//!
//! Spec: `exercises/c3-2.md`. Run with `cargo test --test c3_2`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::manifest`).

use std::fmt::Debug;
use std::fs::{self, File};
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrite::header::{FileKind, HEADER_LEN, VERSION};
use ferrite::log::fragment::{BLOCK_SIZE, FRAGMENT_HEADER_LEN, frame_payload};
use ferrite::log::{Log, MAX_PAYLOAD_LEN};
use ferrite::manifest::Change::{
    AddTable, AddWal, LastSequence, NextFileNumber, RemoveTable, RemoveWal,
};
use ferrite::manifest::{Change, Edit, FileSet, Manifest, TableInfo};
use ferrite::record::{Op, Record};
use ferrite::wal::Wal;
use ferrite::{Error, HeaderError, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

const NAME: &str = "MANIFEST";

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c3-2-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn storage(&self) -> TestStorage {
        TestStorage::new(RealStorage::new(self.path()))
    }

    /// The file's bytes, read straight from the file system.
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path().join(NAME)).unwrap()
    }

    /// Replaces the file with `bytes`: a crash state, built by hand.
    fn write(&self, bytes: &[u8]) {
        fs::write(self.path().join(NAME), bytes).unwrap();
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

/// C1-3's test storage: a `Storage` over `RealStorage` that records the calls taking
/// `&mut self` (consecutive appends are recorded once), and fails the calls a test asks it to.
/// Each `fail_*` setting fires once, then clears. `sync` and `sync_dir` are recorded but not
/// performed: no test can observe durability (that's C4's simulator).
struct TestStorage {
    inner: RealStorage,
    log: Vec<&'static str>,
    /// Fail the next append after writing this many of its bytes.
    fail_append: Option<usize>,
    fail_sync: bool,
}

impl TestStorage {
    fn new(inner: RealStorage) -> Self {
        TestStorage {
            inner,
            log: Vec::new(),
            fail_append: None,
            fail_sync: false,
        }
    }

    fn note(&mut self, op: &'static str) {
        if !(op == "append" && self.log.last() == Some(&"append")) {
            self.log.push(op);
        }
    }

    /// The calls recorded since the last `take_log`.
    fn take_log(&mut self) -> Vec<&'static str> {
        std::mem::take(&mut self.log)
    }
}

impl Storage for TestStorage {
    type File = File;

    fn create(&mut self, name: &str) -> io::Result<File> {
        self.note("create");
        self.inner.create(name)
    }
    fn open(&mut self, name: &str) -> io::Result<File> {
        self.note("open");
        self.inner.open(name)
    }
    fn read_at(&self, file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_at(file, offset, buf)
    }
    fn append(&mut self, file: &mut File, data: &[u8]) -> io::Result<()> {
        self.note("append");
        if let Some(n) = self.fail_append.take() {
            self.inner.append(file, &data[..n.min(data.len())])?;
            return Err(injected());
        }
        self.inner.append(file, data)
    }
    fn size(&self, file: &File) -> io::Result<u64> {
        self.inner.size(file)
    }
    fn truncate(&mut self, file: &mut File, len: u64) -> io::Result<()> {
        self.note("truncate");
        self.inner.truncate(file, len)
    }
    fn sync(&mut self, _file: &File) -> io::Result<()> {
        self.note("sync");
        if std::mem::take(&mut self.fail_sync) {
            return Err(injected());
        }
        Ok(())
    }
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.note("rename");
        self.inner.rename(from, to)
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.note("remove");
        self.inner.remove(name)
    }
    fn list(&self) -> io::Result<Vec<String>> {
        self.inner.list()
    }
    fn sync_dir(&mut self) -> io::Result<()> {
        self.note("sync_dir");
        Ok(())
    }
    fn lock(&mut self) -> io::Result<()> {
        self.note("lock");
        self.inner.lock()
    }
}

/// xorshift64*: a small deterministic generator, so a failing case can be rerun.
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

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
    }
}

fn header(kind: FileKind) -> Vec<u8> {
    let mut bytes = kind.magic().to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes
}

/// A log of `kind` holding `payloads`, byte for byte as a writer leaves it, and the offset
/// where each payload's frame ends.
fn image(kind: FileKind, payloads: &[Vec<u8>]) -> (Vec<u8>, Vec<usize>) {
    let mut bytes = header(kind);
    let mut ends = Vec::new();
    for payload in payloads {
        let frames = frame_payload(bytes.len() as u64, payload);
        bytes.extend_from_slice(&frames);
        ends.push(bytes.len());
    }
    (bytes, ends)
}

/// A manifest holding `edits`, and where each edit's frame ends.
fn manifest_image(edits: &[Edit]) -> (Vec<u8>, Vec<usize>) {
    let payloads: Vec<Vec<u8>> = edits.iter().map(Edit::encode).collect();
    image(FileKind::Manifest, &payloads)
}

/// Appends `payload`'s frames to a log image, wherever it ends.
fn push(bytes: &mut Vec<u8>, payload: &[u8]) {
    let frames = frame_payload(bytes.len() as u64, payload);
    bytes.extend_from_slice(&frames);
}

/// The decoder for a log of raw payloads: every payload is one.
fn keep(bytes: &[u8]) -> Result<Option<Vec<u8>>, Error> {
    Ok(Some(bytes.to_vec()))
}

fn open_log(dir: &TempDir) -> Result<Vec<Vec<u8>>, Error> {
    Log::open(&mut dir.storage(), NAME, FileKind::Manifest, keep).map(|(_, items)| items)
}

fn open_manifest(dir: &TempDir) -> Result<FileSet, Error> {
    Manifest::open(&mut dir.storage(), NAME).map(|m| m.state().clone())
}

#[track_caller]
fn assert_corruption<T: Debug>(result: Result<T, Error>, context: &str) {
    match result {
        Err(Error::Corruption(_)) => {}
        other => panic!("{context}: expected Error::Corruption(_), got {other:?}"),
    }
}

/// Opens `bytes` as a manifest and expects `Corruption`, with the file left exactly as it was:
/// no truncate, no sync, no write of any kind.
#[track_caller]
fn assert_refused(bytes: &[u8], context: &str) {
    let dir = TempDir::new();
    dir.write(bytes);
    let mut storage = dir.storage();
    let result = Manifest::open(&mut storage, NAME).map(|m| m.state().clone());
    assert_corruption(result, context);
    assert_eq!(
        storage.take_log(),
        ["open"],
        "{context}: open wrote to a manifest it refused"
    );
    assert!(dir.bytes() == bytes, "{context}: the file changed");
}

fn t(min_sequence: u64, max_sequence: u64) -> TableInfo {
    TableInfo {
        min_sequence,
        max_sequence,
    }
}

fn edit(changes: &[Change]) -> Edit {
    Edit(changes.to_vec())
}

/// A file set built field by field, not by `apply`.
fn set(last: u64, next: u64, wals: &[u64], tables: &[(u64, TableInfo)]) -> FileSet {
    FileSet {
        last_sequence: last,
        next_file_number: next,
        wals: wals.iter().copied().collect(),
        tables: tables.iter().copied().collect(),
    }
}

/// `changes` applied to `state` as one edit.
fn applied(state: &FileSet, changes: &[Change]) -> Result<FileSet, Error> {
    let mut next = state.clone();
    next.apply(&edit(changes)).map(|()| next)
}

/// Expects `changes` to be refused with `Corruption`, leaving `state` exactly as it was.
#[track_caller]
fn assert_rejects(state: &FileSet, changes: &[Change], context: &str) {
    let mut next = state.clone();
    let result = next.apply(&edit(changes));
    assert_corruption(result, context);
    assert_eq!(
        &next, state,
        "{context}: a refused edit changed the file set"
    );
}

/// Two tables (1..=10 and 11..=20, numbers 2 and 3), one WAL (4), next number 10, last 25.
fn base() -> FileSet {
    set(25, 10, &[4], &[(2, t(1, 10)), (3, t(11, 20))])
}

/// A stand-in for the engine C3-3 will be. It makes the edits a real engine would make
/// (WAL rotations, flushes, full compactions, checkpoints of the last sequence), and keeps
/// the file set they should leave, built field by field rather than by `FileSet::apply`.
/// The changes inside each edit come in a random order.
struct Model {
    set: FileSet,
    /// The last sequence number written.
    written: u64,
    /// The last sequence number in a table.
    flushed: u64,
    /// The last sequence number in the frozen WAL, while two WALs are live.
    frozen: u64,
}

impl Model {
    /// The model, and the edit that starts every manifest: the first WAL.
    fn new() -> (Model, Edit) {
        let model = Model {
            set: set(0, 1, &[0], &[]),
            written: 0,
            flushed: 0,
            frozen: 0,
        };
        (model, edit(&[NextFileNumber(1), AddWal(0)]))
    }

    fn next_edit(&mut self, rng: &mut Rng) -> Edit {
        self.written += 1 + rng.below(50) as u64;
        let s = &mut self.set;
        let mut changes = match rng.below(4) {
            // Rotate: freeze the WAL, start a new one.
            0 if s.wals.len() == 1 => {
                let wal = s.next_file_number;
                s.next_file_number += 1;
                s.wals.insert(wal);
                self.frozen = self.written - 1;
                vec![NextFileNumber(s.next_file_number), AddWal(wal)]
            }
            // Flush the frozen WAL to a table, and drop the WAL.
            0 | 1 if s.wals.len() == 2 => {
                let old = *s.wals.first().unwrap();
                s.wals.remove(&old);
                let table = s.next_file_number;
                s.next_file_number += 1;
                let info = t(self.flushed + 1, self.frozen);
                s.tables.insert(table, info);
                self.flushed = self.frozen;
                s.last_sequence = self.written;
                vec![
                    NextFileNumber(s.next_file_number),
                    AddTable(table, info),
                    RemoveWal(old),
                    LastSequence(self.written),
                ]
            }
            // Compact every table into one.
            2 if s.tables.len() >= 2 => {
                let out = s.next_file_number;
                s.next_file_number += 1;
                let min = s.tables.values().map(|i| i.min_sequence).min().unwrap();
                let max = s.tables.values().map(|i| i.max_sequence).max().unwrap();
                let mut changes: Vec<Change> = s.tables.keys().map(|&n| RemoveTable(n)).collect();
                changes.push(AddTable(out, t(min, max)));
                changes.push(NextFileNumber(s.next_file_number));
                s.tables.clear();
                s.tables.insert(out, t(min, max));
                changes
            }
            // A checkpoint: the last sequence only.
            _ => {
                s.last_sequence = self.written;
                vec![LastSequence(self.written)]
            }
        };
        rng.shuffle(&mut changes);
        Edit(changes)
    }
}

/// `n` edits from a fresh model, and the file set after each: `states[k]` is the set after the
/// first `k` edits, so `states[0]` is empty.
fn history(rng: &mut Rng, n: usize) -> (Vec<Edit>, Vec<FileSet>) {
    let (mut model, first) = Model::new();
    let mut edits = vec![first];
    let mut states = vec![FileSet::default(), model.set.clone()];
    while edits.len() < n {
        edits.push(model.next_edit(rng));
        states.push(model.set.clone());
    }
    (edits, states)
}

/// Edits from a fresh model until their manifest is longer than `min_len` bytes, and the file
/// set after each, as `history` returns them.
fn history_longer_than(rng: &mut Rng, min_len: usize) -> (Vec<Edit>, Vec<FileSet>) {
    let (mut model, first) = Model::new();
    let mut len = HEADER_LEN + FRAGMENT_HEADER_LEN + first.encode().len();
    let mut edits = vec![first];
    let mut states = vec![FileSet::default(), model.set.clone()];
    while len <= min_len {
        let e = model.next_edit(rng);
        len += FRAGMENT_HEADER_LEN + e.encode().len();
        edits.push(e);
        states.push(model.set.clone());
    }
    (edits, states)
}

/// Cut points from just past the header to just before `end`: every offset near a block
/// boundary or a frame end, plus random ones.
fn cut_points(ends: &[usize], end: usize, rng: &mut Rng) -> Vec<usize> {
    let mut cuts = Vec::new();
    let mut marks: Vec<usize> = (1..=end / BLOCK_SIZE).map(|b| b * BLOCK_SIZE).collect();
    marks.extend(ends.iter().rev().take(3));
    for _ in 0..40 {
        marks.push(ends[rng.below(ends.len())]);
    }
    for mark in marks {
        for d in 0..=FRAGMENT_HEADER_LEN + 1 {
            cuts.push(mark + d);
            cuts.push(mark.saturating_sub(d));
        }
    }
    for _ in 0..150 {
        cuts.push(HEADER_LEN + rng.below(end - HEADER_LEN));
    }
    cuts.retain(|&cut| HEADER_LEN <= cut && cut < end);
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// R1: the shared log

#[test]
fn r1_a_log_round_trips_its_payloads() {
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut log = Log::create(&mut storage, NAME, FileKind::Manifest).unwrap();
    let payloads = vec![
        Vec::new(),
        b"x".to_vec(),
        Rng(1).bytes(BLOCK_SIZE + 100),
        Rng(2).bytes(MAX_PAYLOAD_LEN),
        b"the last".to_vec(),
    ];
    for payload in &payloads {
        log.append(&mut storage, payload).unwrap();
    }
    assert!(
        dir.bytes() == image(FileKind::Manifest, &payloads).0,
        "the log isn't C1-2's framing, byte for byte"
    );
    assert_eq!(open_log(&dir).unwrap(), payloads);
}

#[test]
fn r1_create_and_append_do_what_the_wals_did() {
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut log = Log::create(&mut storage, NAME, FileKind::Manifest).unwrap();
    assert_eq!(storage.take_log(), ["create", "append", "sync", "sync_dir"]);
    assert_eq!(dir.bytes(), header(FileKind::Manifest));

    log.append(&mut storage, b"payload").unwrap();
    assert_eq!(storage.take_log(), ["append", "sync"]);
    assert!(!log.is_poisoned());

    // An existing file is never overwritten.
    let before = dir.bytes();
    match Log::create(&mut dir.storage(), NAME, FileKind::Wal) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
        Err(e) => panic!("expected Io(AlreadyExists), got {e:?}"),
        Ok(_) => panic!("expected Io(AlreadyExists), but create succeeded"),
    }
    assert_eq!(dir.bytes(), before);
}

#[test]
fn r1_open_checks_the_header_of_its_kind() {
    let dir = TempDir::new();
    match open_log(&dir) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
        other => panic!("a missing file: expected Io(NotFound), got {other:?}"),
    }

    // A WAL is a log too, but not a manifest.
    dir.write(&image(FileKind::Wal, &[b"a".to_vec()]).0);
    assert!(
        matches!(open_log(&dir), Err(Error::Header(HeaderError::BadMagic))),
        "a WAL opened as a manifest"
    );

    dir.write(&header(FileKind::Manifest)[..3]);
    assert!(matches!(
        open_log(&dir),
        Err(Error::Header(HeaderError::Truncated))
    ));

    // A header alone is an empty log: nothing to cut, one sync.
    dir.write(&header(FileKind::Manifest));
    let mut storage = dir.storage();
    let (_, items) = Log::open(&mut storage, NAME, FileKind::Manifest, keep).unwrap();
    assert!(items.is_empty());
    assert_eq!(storage.take_log(), ["open", "sync"]);
}

#[test]
fn r1_open_cuts_a_torn_tail_then_appends_after_it() {
    let payloads = vec![b"one".to_vec(), b"two".to_vec(), Rng(3).bytes(500)];
    let (bytes, ends) = image(FileKind::Manifest, &payloads);
    let dir = TempDir::new();
    dir.write(&bytes[..ends[2] - 10]);

    let mut storage = dir.storage();
    let (mut log, items) = Log::open(&mut storage, NAME, FileKind::Manifest, keep).unwrap();
    assert_eq!(items, payloads[..2]);
    assert_eq!(storage.take_log(), ["open", "truncate", "sync"]);
    assert_eq!(dir.bytes(), bytes[..ends[1]]);

    log.append(&mut storage, b"three").unwrap();
    let expected = [payloads[0].clone(), payloads[1].clone(), b"three".to_vec()];
    assert_eq!(dir.bytes(), image(FileKind::Manifest, &expected).0);
}

#[test]
fn r1_a_payload_decode_doesnt_recognize_is_damage() {
    // The checksums pass, so a writer wrote these bytes, but not this log's writer.
    let refuse_bad = |bytes: &[u8]| -> Result<Option<Vec<u8>>, Error> {
        Ok((bytes != b"bad").then(|| bytes.to_vec()))
    };
    let (bytes, ends) = image(FileKind::Manifest, &[b"a".to_vec(), b"bad".to_vec()]);

    // At the end, it's a torn tail: cut.
    let dir = TempDir::new();
    dir.write(&bytes);
    let (_, items) = Log::open(&mut dir.storage(), NAME, FileKind::Manifest, refuse_bad).unwrap();
    assert_eq!(items, [b"a".to_vec()]);
    assert_eq!(dir.bytes(), bytes[..ends[0]]);

    // Before a payload it does recognize, it's mid-log damage: refused, and left alone.
    let mut fatal = bytes.clone();
    push(&mut fatal, b"b");
    dir.write(&fatal);
    let mut storage = dir.storage();
    let result = Log::open(&mut storage, NAME, FileKind::Manifest, refuse_bad).map(|(_, i)| i);
    assert_corruption(result, "an unrecognized payload, then a recognized one");
    assert_eq!(storage.take_log(), ["open"]);
    assert_eq!(dir.bytes(), fatal);
}

#[test]
fn r1_an_error_from_decode_refuses_the_log_as_it_is() {
    let refuse = |bytes: &[u8]| -> Result<Option<Vec<u8>>, Error> {
        if bytes == b"refuse" {
            return Err(Error::Corruption("refused by the test"));
        }
        Ok(Some(bytes.to_vec()))
    };
    let (mut bytes, _) = image(FileKind::Manifest, &[b"a".to_vec(), b"refuse".to_vec()]);
    let whole = bytes.clone();
    // A torn tail after it, which open would cut if it got that far.
    bytes.extend_from_slice(&Rng(4).bytes(40));

    for (what, bytes) in [("at the end", whole), ("before a torn tail", bytes)] {
        let dir = TempDir::new();
        dir.write(&bytes);
        let mut storage = dir.storage();
        match Log::open(&mut storage, NAME, FileKind::Manifest, refuse) {
            Err(Error::Corruption("refused by the test")) => {}
            Err(e) => panic!("{what}: expected decode's own error back, got {e:?}"),
            Ok(_) => panic!("{what}: expected decode's own error back, but open succeeded"),
        }
        assert_eq!(storage.take_log(), ["open"], "{what}: the log was touched");
        assert_eq!(dir.bytes(), bytes, "{what}: the log changed");
    }
}

#[test]
fn r1_a_failed_append_poisons_the_log() {
    for fail_sync in [true, false] {
        let what = if fail_sync {
            "a failed sync"
        } else {
            "a failed append"
        };
        let dir = TempDir::new();
        let mut storage = dir.storage();
        let mut log = Log::create(&mut storage, NAME, FileKind::Manifest).unwrap();
        log.append(&mut storage, b"kept").unwrap();
        if fail_sync {
            storage.fail_sync = true;
        } else {
            storage.fail_append = Some(3);
        }
        assert!(
            matches!(
                log.append(&mut storage, b"lost"),
                Err(Error::OutcomeUnknown(_))
            ),
            "{what}: expected OutcomeUnknown"
        );
        assert!(log.is_poisoned(), "{what}: not poisoned");
        storage.take_log();
        assert!(matches!(
            log.append(&mut storage, b"later"),
            Err(Error::Poisoned)
        ));
        assert!(
            storage.take_log().is_empty(),
            "{what}: a poisoned log touched the storage"
        );
        assert_eq!(open_log(&dir).unwrap(), [b"kept".to_vec()], "{what}");
    }
}

#[test]
fn r1_a_payload_over_the_limit_is_a_bug() {
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut log = Log::create(&mut storage, NAME, FileKind::Manifest).unwrap();
    storage.take_log();
    let too_long = vec![0u8; MAX_PAYLOAD_LEN + 1];
    let result = panic::catch_unwind(AssertUnwindSafe(|| log.append(&mut storage, &too_long)));
    assert!(result.is_err(), "a payload over MAX_PAYLOAD_LEN must panic");
    assert!(
        storage.take_log().is_empty(),
        "it touched the storage first"
    );
    assert_eq!(dir.bytes(), header(FileKind::Manifest));
}

#[test]
fn r1_the_wal_is_a_log_of_encoded_records() {
    let records = vec![
        Record {
            sequence: 1,
            op: Op::Put {
                key: b"a".to_vec(),
                value: Rng(5).bytes(BLOCK_SIZE),
            },
        },
        Record {
            sequence: 2,
            op: Op::Delete { key: b"a".to_vec() },
        },
    ];
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut wal = Wal::create(&mut storage, NAME).unwrap();
    for record in &records {
        wal.append(&mut storage, record).unwrap();
    }
    let encoded: Vec<Vec<u8>> = records.iter().map(|r| r.encode().unwrap()).collect();
    assert!(dir.bytes() == image(FileKind::Wal, &encoded).0);
    let (_, items) = Log::open(&mut dir.storage(), NAME, FileKind::Wal, keep).unwrap();
    assert_eq!(items, encoded);
}

// ---------------------------------------------------------------------------
// R2: an edit's bytes

#[test]
fn r2_an_edit_is_byte_for_byte_the_format() {
    let e = edit(&[
        NextFileNumber(3),
        AddWal(2),
        AddTable(1, t(1, 5)),
        LastSequence(5),
    ]);
    let mut expected = vec![2];
    expected.extend_from_slice(&3u64.to_le_bytes());
    expected.push(3);
    expected.extend_from_slice(&2u64.to_le_bytes());
    expected.push(5);
    for field in [1u64, 1, 5] {
        expected.extend_from_slice(&field.to_le_bytes());
    }
    expected.push(1);
    expected.extend_from_slice(&5u64.to_le_bytes());
    assert_eq!(expected.len(), 52);
    assert_eq!(e.encode(), expected);
    assert_eq!(Edit::decode(&expected), Some(e));

    let e = edit(&[RemoveWal(7), RemoveTable(9)]);
    let mut expected = vec![4];
    expected.extend_from_slice(&7u64.to_le_bytes());
    expected.push(6);
    expected.extend_from_slice(&9u64.to_le_bytes());
    assert_eq!(e.encode(), expected);
    assert_eq!(Edit::decode(&expected), Some(e));
}

#[test]
fn r2_an_empty_edit_is_no_bytes() {
    assert_eq!(Edit(Vec::new()).encode(), Vec::<u8>::new());
    assert_eq!(Edit::decode(&[]), Some(Edit(Vec::new())));
}

fn random_change(rng: &mut Rng) -> Change {
    let mut n = || match rng.below(4) {
        0 => 0,
        1 => u64::MAX,
        _ => rng.next_u64() >> rng.below(64),
    };
    match n() % 6 {
        0 => LastSequence(n()),
        1 => NextFileNumber(n()),
        2 => AddWal(n()),
        3 => RemoveWal(n()),
        4 => AddTable(n(), t(n(), n())),
        _ => RemoveTable(n()),
    }
}

#[test]
fn r2_edits_round_trip() {
    let mut rng = Rng(0x5EED_0201);
    for _ in 0..300 {
        let len = rng.below(12);
        let e = Edit((0..len).map(|_| random_change(&mut rng)).collect());
        assert_eq!(Edit::decode(&e.encode()), Some(e.clone()), "{e:?}");
    }
}

#[test]
fn r2_decode_refuses_what_encode_never_writes() {
    for tag in [0u8, 7, 8, 0xFF] {
        let mut bytes = vec![tag];
        bytes.extend_from_slice(&[0; 24]);
        assert_eq!(Edit::decode(&bytes), None, "tag {tag}");
        let mut after = edit(&[AddWal(1)]).encode();
        after.extend_from_slice(&bytes);
        assert_eq!(Edit::decode(&after), None, "tag {tag} after a good change");
    }

    // Every prefix: one that ends between changes is the shorter edit; any other is cut short.
    let e = edit(&[
        AddWal(1),
        AddTable(2, t(3, 4)),
        RemoveTable(5),
        LastSequence(6),
    ]);
    let bytes = e.encode();
    let mut boundaries = vec![0];
    for (i, change) in e.0.iter().enumerate() {
        boundaries.push(boundaries[i] + edit(&[*change]).encode().len());
    }
    for len in 0..bytes.len() {
        let expected = boundaries
            .iter()
            .position(|&b| b == len)
            .map(|k| Edit(e.0[..k].to_vec()));
        assert_eq!(
            Edit::decode(&bytes[..len]),
            expected,
            "a prefix of {len} bytes"
        );
    }
}

// ---------------------------------------------------------------------------
// R3: applying an edit

#[test]
fn r3_each_change_does_what_it_says() {
    assert_eq!(FileSet::default(), set(0, 0, &[], &[]));

    let s = applied(&FileSet::default(), &[NextFileNumber(1), AddWal(0)]).unwrap();
    assert_eq!(s, set(0, 1, &[0], &[]));

    // A rotation: a second WAL.
    let s = applied(&s, &[NextFileNumber(2), AddWal(1)]).unwrap();
    assert_eq!(s, set(0, 2, &[0, 1], &[]));

    // A flush: the frozen WAL becomes table 2.
    let s = applied(
        &s,
        &[
            NextFileNumber(3),
            AddTable(2, t(1, 40)),
            RemoveWal(0),
            LastSequence(45),
        ],
    )
    .unwrap();
    assert_eq!(s, set(45, 3, &[1], &[(2, t(1, 40))]));

    // A second table, then a full compaction of both into table 5.
    let s = applied(&s, &[NextFileNumber(4), AddTable(3, t(41, 45))]).unwrap();
    let s = applied(
        &s,
        &[
            NextFileNumber(6),
            RemoveTable(2),
            RemoveTable(3),
            AddTable(5, t(1, 45)),
        ],
    )
    .unwrap();
    assert_eq!(s, set(45, 6, &[1], &[(5, t(1, 45))]));

    // An empty edit changes nothing.
    assert_eq!(applied(&s, &[]).unwrap(), s);
}

#[test]
fn r3_the_counters_never_go_back() {
    let s = base();
    assert_rejects(&s, &[LastSequence(24)], "the last sequence going back");
    assert_rejects(&s, &[NextFileNumber(9)], "the next file number going back");
    assert_rejects(
        &s,
        &[LastSequence(30), LastSequence(29)],
        "the last sequence going back within one edit",
    );
    assert_eq!(applied(&s, &[LastSequence(25)]).unwrap(), s);
    assert_eq!(applied(&s, &[NextFileNumber(10)]).unwrap(), s);
    let up = applied(&s, &[LastSequence(1000), NextFileNumber(500)]).unwrap();
    assert_eq!((up.last_sequence, up.next_file_number), (1000, 500));
}

#[test]
fn r3_a_number_names_one_live_file() {
    let s = base();
    assert_rejects(&s, &[AddWal(4)], "a WAL added twice");
    assert_rejects(&s, &[AddWal(2)], "a WAL with a live table's number");
    assert_rejects(
        &s,
        &[LastSequence(40), AddTable(4, t(30, 30))],
        "a table with a live WAL's number",
    );
    assert_rejects(
        &s,
        &[LastSequence(40), AddTable(3, t(30, 30))],
        "a table added twice",
    );
    assert_rejects(
        &s,
        &[AddWal(5), AddWal(5)],
        "one WAL added twice in one edit",
    );
    assert_rejects(
        &s,
        &[LastSequence(40), AddWal(5), AddTable(5, t(30, 30))],
        "one number added as a WAL and a table in one edit",
    );
}

#[test]
fn r3_only_live_files_can_be_removed() {
    let s = base();
    assert_rejects(&s, &[RemoveWal(9)], "a WAL that was never added");
    assert_rejects(&s, &[RemoveWal(2)], "a table removed as a WAL");
    assert_rejects(&s, &[RemoveTable(4)], "a WAL removed as a table");
    assert_rejects(&s, &[RemoveTable(7)], "a table that was never added");
    assert_rejects(&s, &[RemoveWal(4), RemoveWal(4)], "a WAL removed twice");
    assert_rejects(
        &s,
        &[RemoveTable(2), RemoveTable(2)],
        "a table removed twice",
    );
    assert_eq!(
        applied(&s, &[RemoveWal(4), RemoveTable(2)]).unwrap(),
        set(25, 10, &[], &[(3, t(11, 20))])
    );
}

#[test]
fn r3_a_live_file_has_a_number_that_was_handed_out() {
    let s = base();
    assert_rejects(&s, &[AddWal(10)], "a WAL numbered next_file_number");
    assert_rejects(&s, &[AddWal(12)], "a WAL numbered past next_file_number");
    assert_rejects(
        &s,
        &[LastSequence(40), AddTable(11, t(30, 30))],
        "a table numbered past next_file_number",
    );
    assert_rejects(
        &FileSet::default(),
        &[AddWal(0)],
        "the first WAL, before any number",
    );

    // The check is on the edit's result, so the order of the changes inside it doesn't matter.
    let expected = set(25, 11, &[4, 10], &[(2, t(1, 10)), (3, t(11, 20))]);
    assert_eq!(
        applied(&s, &[AddWal(10), NextFileNumber(11)]).unwrap(),
        expected
    );
    assert_eq!(
        applied(&s, &[NextFileNumber(11), AddWal(10)]).unwrap(),
        expected
    );
    assert_eq!(
        applied(&FileSet::default(), &[AddWal(0), NextFileNumber(1)]).unwrap(),
        set(0, 1, &[0], &[])
    );
}

#[test]
fn r3_a_tables_range_is_a_real_range() {
    let s = base();
    // No other table, so the range itself is the only thing wrong.
    let no_tables = set(40, 10, &[4], &[]);
    assert_rejects(
        &no_tables,
        &[AddTable(5, t(0, 30))],
        "a range holding sequence 0",
    );
    assert_rejects(&no_tables, &[AddTable(5, t(0, 0))], "the range 0..=0");
    assert_rejects(
        &s,
        &[LastSequence(40), AddTable(5, t(31, 30))],
        "an empty range",
    );
    let one = applied(&s, &[LastSequence(40), AddTable(5, t(30, 30))]).unwrap();
    assert_eq!(one.tables.get(&5), Some(&t(30, 30)));
}

#[test]
fn r3_no_table_holds_a_sequence_past_the_last() {
    let s = base();
    assert_rejects(
        &s,
        &[AddTable(5, t(21, 26))],
        "a table past the last sequence",
    );
    assert!(applied(&s, &[AddTable(5, t(21, 25))]).is_ok());
    // Raised later in the same edit is fine: the check is on the result.
    let s2 = applied(&s, &[AddTable(5, t(21, 30)), LastSequence(30)]).unwrap();
    assert_eq!(s2.last_sequence, 30);
}

#[test]
fn r3_table_ranges_never_overlap() {
    let s = base(); // tables 1..=10 and 11..=20
    for (what, range) in [
        ("sharing the last sequence", t(20, 22)),
        ("sharing the first sequence", t(1, 1)),
        ("crossing a boundary", t(10, 11)),
        ("inside another", t(5, 6)),
        ("covering both", t(1, 20)),
        ("equal to one", t(11, 20)),
    ] {
        assert_rejects(&s, &[AddTable(5, range)], what);
    }
    assert!(applied(&s, &[AddTable(5, t(21, 25))]).is_ok());
    // A lower number can hold newer sequences: ranges are compared in sequence order.
    assert!(applied(&s, &[AddTable(1, t(21, 25))]).is_ok());

    // A full compaction replaces both, in any order: the check is on the result.
    let compacted = set(25, 10, &[4], &[(5, t(1, 20))]);
    assert_eq!(
        applied(&s, &[RemoveTable(2), RemoveTable(3), AddTable(5, t(1, 20))]).unwrap(),
        compacted
    );
    assert_eq!(
        applied(&s, &[AddTable(5, t(1, 20)), RemoveTable(3), RemoveTable(2)]).unwrap(),
        compacted
    );
    assert_rejects(
        &s,
        &[AddTable(5, t(1, 20)), RemoveTable(3)],
        "a compaction that leaves one input live",
    );
}

#[test]
fn r3_a_refused_edit_changes_nothing() {
    // Every change but the last is fine on its own.
    let s = base();
    assert_rejects(
        &s,
        &[
            NextFileNumber(50),
            LastSequence(60),
            AddWal(11),
            RemoveTable(2),
            RemoveTable(99),
        ],
        "an edit whose last change is refused",
    );
    assert_rejects(
        &s,
        &[NextFileNumber(50), AddWal(60)],
        "an edit refused by the check on its result",
    );
}

// ---------------------------------------------------------------------------
// R4: the manifest

#[test]
fn r4_create_starts_empty_and_durable() {
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let manifest = Manifest::create(&mut storage, NAME).unwrap();
    assert_eq!(manifest.state(), &FileSet::default());
    assert_eq!(storage.take_log(), ["create", "append", "sync", "sync_dir"]);
    assert_eq!(dir.bytes(), header(FileKind::Manifest));

    match Manifest::create(&mut dir.storage(), NAME) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
        Err(e) => panic!("expected Io(AlreadyExists), got {e:?}"),
        Ok(_) => panic!("expected Io(AlreadyExists), but create succeeded"),
    }
    assert_eq!(dir.bytes(), header(FileKind::Manifest));
}

#[test]
fn r4_append_writes_one_framed_edit_then_syncs() {
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut manifest = Manifest::create(&mut storage, NAME).unwrap();
    storage.take_log();

    let first = edit(&[NextFileNumber(1), AddWal(0)]);
    manifest.append(&mut storage, &first).unwrap();
    assert_eq!(storage.take_log(), ["append", "sync"]);
    assert_eq!(manifest.state(), &set(0, 1, &[0], &[]));
    assert_eq!(dir.bytes(), manifest_image(std::slice::from_ref(&first)).0);

    let second = edit(&[LastSequence(9)]);
    manifest.append(&mut storage, &second).unwrap();
    assert_eq!(manifest.state(), &set(9, 1, &[0], &[]));
    assert_eq!(dir.bytes(), manifest_image(&[first, second]).0);
}

#[test]
fn r4_reopen_replays_to_the_same_state() {
    let (edits, states) = history_longer_than(&mut Rng(0x5EED_0401), 2 * BLOCK_SIZE + 1000);
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut manifest = Manifest::create(&mut storage, NAME).unwrap();
    for (i, e) in edits.iter().enumerate() {
        manifest.append(&mut storage, e).unwrap();
        assert_eq!(manifest.state(), &states[i + 1], "after edit {i}: {e:?}");
    }
    let (bytes, _) = manifest_image(&edits);
    assert!(
        bytes.len() > 2 * BLOCK_SIZE,
        "the history should cross blocks"
    );
    assert!(dir.bytes() == bytes, "the manifest isn't the edits, framed");
    assert_eq!(&open_manifest(&dir).unwrap(), states.last().unwrap());
}

#[test]
fn r4_appends_after_open_continue_the_manifest() {
    let (edits, states) = history(&mut Rng(0x5EED_0402), 40);
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut manifest = Manifest::create(&mut storage, NAME).unwrap();
    for e in &edits[..25] {
        manifest.append(&mut storage, e).unwrap();
    }
    drop(manifest);

    let mut storage = dir.storage();
    let mut manifest = Manifest::open(&mut storage, NAME).unwrap();
    assert_eq!(manifest.state(), &states[25]);
    for e in &edits[25..] {
        manifest.append(&mut storage, e).unwrap();
    }
    assert!(dir.bytes() == manifest_image(&edits).0);
    assert_eq!(&open_manifest(&dir).unwrap(), states.last().unwrap());
}

#[test]
fn r4_an_edit_that_doesnt_apply_is_a_bug() {
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let mut manifest = Manifest::create(&mut storage, NAME).unwrap();
    manifest
        .append(&mut storage, &edit(&[NextFileNumber(1), AddWal(0)]))
        .unwrap();
    let before = dir.bytes();
    let state = manifest.state().clone();
    storage.take_log();

    for bad in [
        edit(&[RemoveTable(7)]),
        edit(&[AddWal(0)]),
        edit(&[LastSequence(5), AddTable(1, t(1, 5))]),
    ] {
        let result = panic::catch_unwind(AssertUnwindSafe(|| manifest.append(&mut storage, &bad)));
        match result {
            Ok(r) => panic!("{bad:?}: expected a panic, got {:?}", r.map(|()| "Ok")),
            Err(payload) => {
                let message = panic_message(payload.as_ref());
                assert!(
                    message.contains("doesn't apply"),
                    "{bad:?}: the panic should say the edit doesn't apply, said {message:?}"
                );
            }
        }
        assert!(
            storage.take_log().is_empty(),
            "{bad:?}: it touched the storage"
        );
        assert_eq!(dir.bytes(), before, "{bad:?}: it wrote to the manifest");
        assert_eq!(manifest.state(), &state, "{bad:?}: it changed the state");
    }

    // The manifest is still good.
    manifest
        .append(&mut storage, &edit(&[LastSequence(3)]))
        .unwrap();
    assert_eq!(open_manifest(&dir).unwrap(), set(3, 1, &[0], &[]));
}

#[test]
fn r4_a_failed_append_is_unknown_then_poisoned() {
    for fail_sync in [true, false] {
        let what = if fail_sync {
            "a failed sync"
        } else {
            "a failed append"
        };
        let dir = TempDir::new();
        let mut storage = dir.storage();
        let mut manifest = Manifest::create(&mut storage, NAME).unwrap();
        let first = edit(&[NextFileNumber(1), AddWal(0)]);
        manifest.append(&mut storage, &first).unwrap();
        let state = manifest.state().clone();
        if fail_sync {
            storage.fail_sync = true;
        } else {
            storage.fail_append = Some(5);
        }

        let result = manifest.append(&mut storage, &edit(&[LastSequence(7)]));
        assert!(
            matches!(result, Err(Error::OutcomeUnknown(_))),
            "{what}: expected OutcomeUnknown, got {result:?}"
        );
        assert_eq!(manifest.state(), &state, "{what}: the state took the edit");

        storage.take_log();
        let result = manifest.append(&mut storage, &edit(&[LastSequence(8)]));
        assert!(
            matches!(result, Err(Error::Poisoned)),
            "{what}: got {result:?}"
        );
        assert!(
            storage.take_log().is_empty(),
            "{what}: a poisoned manifest touched the storage"
        );
        assert_eq!(manifest.state(), &state);

        // The failed edit was cut back, so a reopen doesn't find it.
        assert_eq!(open_manifest(&dir).unwrap(), state, "{what}: after reopen");
        assert_eq!(dir.bytes(), manifest_image(&[first]).0, "{what}");
    }
}

#[test]
fn r4_a_torn_last_edit_is_cut() {
    let (edits, states) = history(&mut Rng(0x5EED_0403), 6);
    let (bytes, ends) = manifest_image(&edits);
    let last = edits.len() - 1;
    for cut in ends[last - 1] + 1..ends[last] {
        let dir = TempDir::new();
        dir.write(&bytes[..cut]);
        let mut storage = dir.storage();
        let manifest = Manifest::open(&mut storage, NAME).unwrap();
        assert_eq!(manifest.state(), &states[last], "cut at {cut}");
        assert_eq!(
            storage.take_log(),
            ["open", "truncate", "sync"],
            "cut at {cut}"
        );
        assert_eq!(dir.bytes(), bytes[..ends[last - 1]], "cut at {cut}");
    }
}

#[test]
fn r4_a_crash_at_any_byte_keeps_whole_edits() {
    // A crash while appending leaves a prefix of the manifest. Each one opens to the state
    // after the edits whose frames it holds whole: an edit is all there, or not at all.
    let mut rng = Rng(0x5EED_0404);
    let (edits, states) = history_longer_than(&mut rng, BLOCK_SIZE + 2000);
    let (bytes, ends) = manifest_image(&edits);
    assert!(bytes.len() > BLOCK_SIZE, "the history should cross a block");
    let dir = TempDir::new();
    for cut in cut_points(&ends, bytes.len(), &mut rng) {
        dir.write(&bytes[..cut]);
        let whole = ends.iter().take_while(|&&end| end <= cut).count();
        assert_eq!(
            open_manifest(&dir).unwrap(),
            states[whole],
            "cut at {cut}: expected the state after {whole} edits"
        );
    }
}

#[test]
fn r4_an_edit_that_doesnt_apply_refuses_the_manifest() {
    // It decodes and its checksums pass, so ferrite's writer wrote it, and that writer never
    // appends an edit that doesn't apply. This isn't a torn tail.
    let good = [
        edit(&[NextFileNumber(3), AddWal(0)]),
        edit(&[LastSequence(5)]),
    ];
    let (bytes, _) = manifest_image(&good);
    for (what, bad) in [
        (
            "a remove of a table that isn't live",
            edit(&[RemoveTable(9)]),
        ),
        ("a last sequence going back", edit(&[LastSequence(4)])),
        (
            "overlapping tables",
            edit(&[AddTable(1, t(1, 3)), AddTable(2, t(3, 5))]),
        ),
    ] {
        let mut last = bytes.clone();
        push(&mut last, &bad.encode());
        assert_refused(&last, &format!("{what}, last"));

        let mut middle = last.clone();
        push(&mut middle, &edit(&[LastSequence(6)]).encode());
        assert_refused(&middle, &format!("{what}, before a good edit"));

        // It's refused before anything is cut, so a torn tail after it stays too.
        let mut torn = last.clone();
        torn.extend_from_slice(&frame_payload(torn.len() as u64, &[1; 30])[..20]);
        assert_refused(&torn, &format!("{what}, before a torn tail"));
    }
}

#[test]
fn r4_damage_before_a_whole_edit_is_corruption() {
    // Damage hides the rest of its block (C1-3), so the whole edit that makes it fatal has to
    // be in a later block: this manifest's edits run well into block 1.
    let (edits, _) = history_longer_than(&mut Rng(0x5EED_0405), BLOCK_SIZE + 1000);
    let (bytes, ends) = manifest_image(&edits);
    assert!(ends.iter().any(|&end| end > BLOCK_SIZE + 500));
    for (i, start) in [HEADER_LEN, ends[0], ends[1]].into_iter().enumerate() {
        for offset in [0, 4, 6, 7, 9] {
            let mut damaged = bytes.clone();
            damaged[start + offset] ^= 0x01;
            assert_refused(&damaged, &format!("edit {i}, a bit flipped at {offset}"));
        }
    }
}

#[test]
fn r4_an_undecodable_edit_is_damage() {
    let good = [edit(&[NextFileNumber(1), AddWal(0)])];
    let (bytes, ends) = manifest_image(&good);
    for (what, payload) in [
        ("an unknown tag", vec![7u8; 9]),
        ("a change cut short", vec![3u8, 1, 2]),
    ] {
        // At the end: a torn tail, cut.
        let mut tail = bytes.clone();
        push(&mut tail, &payload);
        let dir = TempDir::new();
        dir.write(&tail);
        assert_eq!(open_manifest(&dir).unwrap(), set(0, 1, &[0], &[]), "{what}");
        assert_eq!(dir.bytes(), bytes[..ends[0]], "{what}: not cut");

        // Before a good edit: mid-log damage.
        let mut fatal = tail.clone();
        push(&mut fatal, &edit(&[LastSequence(2)]).encode());
        assert_refused(&fatal, &format!("{what}, then a good edit"));
    }
}

#[test]
fn r4_open_checks_the_header() {
    let dir = TempDir::new();
    match Manifest::open(&mut dir.storage(), NAME).map(|m| m.state().clone()) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
        other => panic!("a missing manifest: expected Io(NotFound), got {other:?}"),
    }

    let mut storage = dir.storage();
    Wal::create(&mut storage, NAME).unwrap();
    assert!(matches!(
        open_manifest(&dir),
        Err(Error::Header(HeaderError::BadMagic))
    ));

    dir.write(&header(FileKind::Manifest)[..4]);
    assert!(matches!(
        open_manifest(&dir),
        Err(Error::Header(HeaderError::Truncated))
    ));

    dir.write(&header(FileKind::Manifest));
    let mut storage = dir.storage();
    let manifest = Manifest::open(&mut storage, NAME).unwrap();
    assert_eq!(manifest.state(), &FileSet::default());
    assert_eq!(storage.take_log(), ["open", "sync"]);
}
