//! C1-3: the WAL writer, and recovery with tail repair.
//!
//! Spec: `exercises/c1-3.md`. Run with `cargo test --test c1_3`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::wal`).

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrite::crc::crc32c;
use ferrite::header::HEADER_LEN;
use ferrite::log::fragment::{BLOCK_SIZE, FRAGMENT_HEADER_LEN, frame_payload};
use ferrite::record::{MAX_RECORD_LEN, Op, RECORD_HEADER_LEN, Record};
use ferrite::wal::Wal;
use ferrite::{Error, HeaderError, MAX_KEY_LEN, MAX_VALUE_LEN, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

const WAL: &str = "wal";

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c1-3-{}-{n}", std::process::id()));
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

    /// The WAL file's bytes, read straight from the file system.
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path().join(WAL)).unwrap()
    }

    /// Replaces the WAL file with `bytes`: a crash state, built by hand.
    fn write(&self, bytes: &[u8]) {
        fs::write(self.path().join(WAL), bytes).unwrap();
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

/// A `Storage` over `RealStorage` that records the calls taking `&mut self`, like C1-1's
/// `Recorder` (consecutive appends are recorded once), and fails the calls a test asks it to.
/// Each `fail_*` setting fires once, then clears.
///
/// `sync` and `sync_dir` are recorded but not performed: no test can observe durability
/// (that's C4's simulator), and `F_FULLFSYNC` takes milliseconds per call.
struct TestStorage {
    inner: RealStorage,
    log: Vec<&'static str>,
    /// Fail the next append after writing this many of its bytes.
    fail_append: Option<usize>,
    fail_sync: bool,
    fail_truncate: bool,
}

impl TestStorage {
    fn new(inner: RealStorage) -> Self {
        TestStorage {
            inner,
            log: Vec::new(),
            fail_append: None,
            fail_sync: false,
            fail_truncate: false,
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
        if std::mem::take(&mut self.fail_truncate) {
            return Err(injected());
        }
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

fn delete(sequence: u64, key: &[u8]) -> Record {
    Record {
        sequence,
        op: Op::Delete { key: key.to_vec() },
    }
}

/// A put whose encoding is exactly `len` bytes long (at least `RECORD_HEADER_LEN`).
fn sized(sequence: u64, len: usize) -> Record {
    let body = len - RECORD_HEADER_LEN;
    let key_len = body.min(8).max(body.saturating_sub(MAX_VALUE_LEN));
    let mut key = sequence.to_le_bytes().to_vec();
    key.resize(key_len, b'k');
    let value: Vec<u8> = (0..body - key_len).map(|i| (i % 251) as u8).collect();
    let record = put(sequence, &key, &value);
    assert_eq!(record.encode().unwrap().len(), len);
    record
}

/// Mostly small records, some that span blocks, and now and then the largest allowed.
fn random_record(rng: &mut Rng, sequence: u64) -> Record {
    match rng.below(10) {
        0 => {
            let len = 1 + rng.below(40);
            delete(sequence, &rng.bytes(len))
        }
        1 | 2 => sized(sequence, RECORD_HEADER_LEN + 8 + rng.below(2 * BLOCK_SIZE)),
        3 if rng.below(4) == 0 => sized(sequence, MAX_RECORD_LEN),
        _ => sized(sequence, RECORD_HEADER_LEN + 8 + rng.below(300)),
    }
}

fn wal_header() -> Vec<u8> {
    let mut header = b"FWAL".to_vec();
    header.extend_from_slice(&1u16.to_le_bytes());
    assert_eq!(header.len(), HEADER_LEN);
    header
}

/// Appends `record` to a WAL image the way the writer would: framed at the image's end.
fn push(image: &mut Vec<u8>, record: &Record) {
    let framed = frame_payload(image.len() as u64, &record.encode().unwrap());
    image.extend_from_slice(&framed);
}

/// The bytes a writer leaves after appending `records` to a new WAL, and where each ends.
fn image(records: &[Record]) -> (Vec<u8>, Vec<usize>) {
    let mut bytes = wal_header();
    let mut ends = Vec::new();
    for record in records {
        push(&mut bytes, record);
        ends.push(bytes.len());
    }
    (bytes, ends)
}

/// One fragment with a correct checksum: what some writer wrote, whether or not it should have.
fn raw_fragment(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut fragment = vec![0; 4];
    fragment.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_le_bytes());
    fragment.push(kind);
    fragment.extend_from_slice(payload);
    let crc = crc32c(&fragment[4..]);
    fragment[..4].copy_from_slice(&crc.to_le_bytes());
    fragment
}

const FIRST: u8 = 2;
const MIDDLE: u8 = 3;
const LAST: u8 = 4;
const FULL: u8 = 1;

fn create(dir: &TempDir) -> (Wal<TestStorage>, TestStorage) {
    let mut storage = dir.storage();
    let wal = Wal::create(&mut storage, WAL).unwrap();
    storage.take_log();
    (wal, storage)
}

fn open(dir: &TempDir) -> (Wal<TestStorage>, Vec<Record>, TestStorage) {
    let mut storage = dir.storage();
    match Wal::open(&mut storage, WAL) {
        Ok((wal, records)) => (wal, records, storage),
        Err(e) => panic!("open failed: {e:?}"),
    }
}

fn open_err(dir: &TempDir) -> (Error, TestStorage) {
    let mut storage = dir.storage();
    match Wal::open(&mut storage, WAL) {
        Ok((_, records)) => panic!(
            "expected open to fail; it recovered {} records",
            records.len()
        ),
        Err(e) => (e, storage),
    }
}

/// `assert_eq!` for long byte strings: reports the lengths and the first difference.
#[track_caller]
fn assert_same_bytes(actual: &[u8], expected: &[u8], context: &str) {
    if actual != expected {
        let first = actual.iter().zip(expected).position(|(a, b)| a != b);
        panic!(
            "{context}: {} bytes, expected {}; first difference at {}",
            actual.len(),
            expected.len(),
            first.map_or("the shorter one's end".to_string(), |i| i.to_string())
        );
    }
}

/// Logs with a torn record cut at every offset where something changes, plus random ones.
fn cut_points(start: usize, end: usize, rng: &mut Rng) -> Vec<usize> {
    let mut cuts = Vec::new();
    let mut boundary = start;
    while boundary < end {
        for d in 0..=FRAGMENT_HEADER_LEN + 2 {
            cuts.push(boundary + d);
            cuts.push(boundary.saturating_sub(d));
        }
        boundary = (boundary / BLOCK_SIZE + 1) * BLOCK_SIZE;
    }
    for d in 1..=FRAGMENT_HEADER_LEN + 2 {
        cuts.push(end - d);
    }
    for _ in 0..40 {
        cuts.push(start + rng.below(end - start));
    }
    cuts.retain(|&cut| start < cut && cut < end);
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

// ---------------------------------------------------------------------------
// R1: creating a WAL

#[test]
fn r1_create_writes_and_syncs_a_header() {
    let dir = TempDir::new();
    let mut storage = dir.storage();
    let _wal = Wal::create(&mut storage, WAL).unwrap();
    assert_eq!(storage.take_log(), ["create", "append", "sync", "sync_dir"]);
    assert_eq!(dir.bytes(), wal_header());
}

#[test]
fn r1_create_refuses_an_existing_file() {
    let dir = TempDir::new();
    dir.write(b"precious");
    let mut storage = dir.storage();
    match Wal::create(&mut storage, WAL) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
        Err(e) => panic!("expected Err(Error::Io(AlreadyExists)), got {e:?}"),
        Ok(_) => panic!("expected Err(Error::Io(AlreadyExists)), got Ok"),
    }
    assert_eq!(dir.bytes(), b"precious");
}

// ---------------------------------------------------------------------------
// R2: appending

#[test]
fn r2_append_writes_the_frame_then_syncs() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    let record = put(1, b"key", b"value");
    wal.append(&mut storage, &record).unwrap();
    assert_eq!(storage.take_log(), ["append", "sync"]);
    assert_eq!(dir.bytes(), image(&[record]).0);
}

#[test]
fn r2_each_append_lands_where_the_last_one_ended() {
    // Byte-for-byte what `frame_record` gives at each offset, so every trailer, empty
    // `First` and block crossing lands where C1-2 put it.
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    let mut rng = Rng(1);
    let records: Vec<Record> = (1..=300).map(|seq| random_record(&mut rng, seq)).collect();
    for record in &records {
        wal.append(&mut storage, record).unwrap();
    }
    assert_same_bytes(
        &dir.bytes(),
        &image(&records).0,
        "the WAL after 300 appends",
    );
}

#[test]
fn r2_a_rejected_record_touches_nothing() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    let a = put(1, b"a", b"1");
    wal.append(&mut storage, &a).unwrap();
    storage.take_log();

    match wal.append(&mut storage, &put(2, &[b'k'; MAX_KEY_LEN + 1], b"v")) {
        Err(Error::KeyTooLarge(len)) => assert_eq!(len, MAX_KEY_LEN + 1),
        other => panic!("expected Err(Error::KeyTooLarge(_)), got {other:?}"),
    }
    match wal.append(&mut storage, &put(2, b"k", &vec![b'v'; MAX_VALUE_LEN + 1])) {
        Err(Error::ValueTooLarge(len)) => assert_eq!(len, MAX_VALUE_LEN + 1),
        other => panic!("expected Err(Error::ValueTooLarge(_)), got {other:?}"),
    }
    assert_eq!(
        storage.take_log(),
        Vec::<&str>::new(),
        "a rejected record reached the storage"
    );

    // Nothing was written, so nothing is unknown: the WAL keeps going.
    let b = put(2, b"b", b"2");
    wal.append(&mut storage, &b).unwrap();
    assert_eq!(dir.bytes(), image(&[a, b]).0);
}

// ---------------------------------------------------------------------------
// R3: a failed append or sync

fn expect_unknown(result: Result<(), Error>) {
    match result {
        Err(Error::OutcomeUnknown(e)) => assert_eq!(e.to_string(), injected().to_string()),
        other => panic!("expected Err(Error::OutcomeUnknown(_)), got {other:?}"),
    }
}

fn expect_poisoned(result: Result<(), Error>) {
    match result {
        Err(Error::Poisoned) => {}
        other => panic!("expected Err(Error::Poisoned), got {other:?}"),
    }
}

#[test]
fn r3_a_failed_sync_cuts_the_record_and_reports_an_unknown_outcome() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    wal.append(&mut storage, &put(1, b"a", b"1")).unwrap();
    let before = dir.bytes();
    storage.take_log();

    storage.fail_sync = true;
    expect_unknown(wal.append(&mut storage, &sized(2, 2 * BLOCK_SIZE)));
    // One sync, never retried; then the record's bytes are cut back off.
    assert_eq!(storage.take_log(), ["append", "sync", "truncate"]);
    assert_same_bytes(&dir.bytes(), &before, "the WAL after a failed sync");
}

#[test]
fn r3_a_failed_append_cuts_what_it_wrote_and_never_syncs() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    wal.append(&mut storage, &put(1, b"a", b"1")).unwrap();
    let before = dir.bytes();
    storage.take_log();

    storage.fail_append = Some(10);
    expect_unknown(wal.append(&mut storage, &put(2, b"b", b"2")));
    assert_eq!(storage.take_log(), ["append", "truncate"]);
    assert_same_bytes(&dir.bytes(), &before, "the WAL after a failed append");
}

#[test]
fn r3_after_a_failure_every_append_is_poisoned() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    storage.fail_sync = true;
    expect_unknown(wal.append(&mut storage, &put(1, b"a", b"1")));
    let before = dir.bytes();
    storage.take_log();

    expect_poisoned(wal.append(&mut storage, &put(2, b"b", b"2")));
    // Poisoned comes first: a record that's also too large still gets `Poisoned`.
    expect_poisoned(wal.append(&mut storage, &put(3, &[b'k'; MAX_KEY_LEN + 1], b"")));
    expect_poisoned(wal.append(&mut storage, &put(4, b"d", b"4")));
    assert_eq!(
        storage.take_log(),
        Vec::<&str>::new(),
        "a poisoned WAL touched the storage"
    );
    assert_eq!(dir.bytes(), before);
}

#[test]
fn r3_a_failed_truncate_still_poisons() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    storage.fail_sync = true;
    storage.fail_truncate = true;
    expect_unknown(wal.append(&mut storage, &put(1, b"a", b"1")));
    expect_poisoned(wal.append(&mut storage, &put(2, b"b", b"2")));
}

#[test]
fn r3_reopen_after_a_failed_sync_finds_the_record_gone() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    let a = put(1, b"a", b"1");
    wal.append(&mut storage, &a).unwrap();
    storage.fail_sync = true;
    expect_unknown(wal.append(&mut storage, &put(2, b"b", b"2")));
    drop(wal);

    // The truncate wasn't synced, so open's sync is what makes "gone" stick.
    let (mut wal, records, mut storage) = open(&dir);
    assert_eq!(records, std::slice::from_ref(&a));
    assert_eq!(storage.take_log(), ["open", "sync"]);

    let c = put(3, b"c", b"3");
    wal.append(&mut storage, &c).unwrap();
    drop(wal);
    assert_eq!(open(&dir).1, [a, c]);
}

#[test]
fn r3_if_the_truncate_fails_too_reopen_finds_the_whole_record() {
    // The record reached the file whole, and nothing cut it: recovery finds it, and its sync
    // makes that answer stick. Either answer is allowed for an unknown outcome; this one
    // follows from the bytes.
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    let a = put(1, b"a", b"1");
    let b = put(2, b"b", b"2");
    wal.append(&mut storage, &a).unwrap();
    storage.fail_sync = true;
    storage.fail_truncate = true;
    expect_unknown(wal.append(&mut storage, &b));
    drop(wal);

    let (_, records, mut storage) = open(&dir);
    assert_eq!(records, [a, b]);
    assert_eq!(storage.take_log(), ["open", "sync"]);
}

// ---------------------------------------------------------------------------
// R4: recovery

#[test]
fn r4_open_returns_every_record_in_order() {
    let dir = TempDir::new();
    let (mut wal, mut storage) = create(&dir);
    let mut rng = Rng(2);
    let mut records: Vec<Record> = (1..=200).map(|seq| random_record(&mut rng, seq)).collect();
    for record in &records {
        wal.append(&mut storage, record).unwrap();
    }
    drop(wal);

    let (mut wal, recovered, mut storage) = open(&dir);
    assert!(
        recovered == records,
        "open didn't return the 200 records appended"
    );
    for seq in 201..=220 {
        let record = random_record(&mut rng, seq);
        wal.append(&mut storage, &record).unwrap();
        records.push(record);
    }
    drop(wal);
    assert!(
        open(&dir).1 == records,
        "open didn't return all 220 records"
    );
}

#[test]
fn r4_open_an_empty_wal() {
    let dir = TempDir::new();
    drop(create(&dir));
    let (mut wal, records, mut storage) = open(&dir);
    assert_eq!(records, []);
    assert_eq!(storage.take_log(), ["open", "sync"]);
    let a = put(1, b"a", b"1");
    wal.append(&mut storage, &a).unwrap();
    assert_eq!(dir.bytes(), image(&[a]).0);
}

#[test]
fn r4_open_checks_the_header() {
    let dir = TempDir::new();
    match open_err(&dir).0 {
        Error::Io(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
        e => panic!("expected Error::Io(NotFound), got {e:?}"),
    }
    let cases: [(&[u8], HeaderError); 3] = [
        (b"FWA", HeaderError::Truncated),
        (b"FMAN\x01\x00", HeaderError::BadMagic),
        (b"FWAL\x02\x00", HeaderError::UnsupportedVersion(2)),
    ];
    for (bytes, expected) in cases {
        dir.write(bytes);
        match open_err(&dir).0 {
            Error::Header(e) => assert_eq!(e, expected),
            e => panic!("expected Error::Header({expected:?}), got {e:?}"),
        }
        assert_eq!(dir.bytes(), bytes, "open changed a file it refused");
    }
}

#[test]
fn r4_the_largest_records_cross_blocks() {
    let dir = TempDir::new();
    let mut records = Vec::new();
    for (i, small) in [0, 1, 17, 500, BLOCK_SIZE - 40].into_iter().enumerate() {
        let seq = 2 * i as u64;
        if small > 0 {
            records.push(sized(seq + 1, RECORD_HEADER_LEN + 8 + small));
        }
        records.push(sized(seq + 2, MAX_RECORD_LEN));
    }
    dir.write(&image(&records).0);
    assert!(
        open(&dir).1 == records,
        "the largest records didn't survive"
    );
}

#[test]
fn r4_appends_after_open_continue_the_log() {
    // A WAL that ends 1 to 8 bytes before a block's end, reopened, then appended to: the bytes
    // must be what one writer would have left without the reopen (C1-2's R6 rules 1 and 3).
    for left in [1, 3, 6, 7, 8] {
        let dir = TempDir::new();
        let a = sized(1, BLOCK_SIZE - left - HEADER_LEN - FRAGMENT_HEADER_LEN);
        let (mut wal, mut storage) = create(&dir);
        wal.append(&mut storage, &a).unwrap();
        drop(wal);
        assert_eq!(dir.bytes().len(), BLOCK_SIZE - left);

        let (mut wal, _, mut storage) = open(&dir);
        let b = put(2, b"b", b"2");
        wal.append(&mut storage, &b).unwrap();
        let context = format!("{left} bytes left before the reopen");
        assert_same_bytes(&dir.bytes(), &image(&[a.clone(), b.clone()]).0, &context);

        // And the trailer, or the empty `First`, reads back as part of a clean log.
        drop(wal);
        assert_eq!(
            open(&dir).1,
            [a, b],
            "{context}, reopened after the next append"
        );
    }
}

// ---------------------------------------------------------------------------
// R5: a torn tail is cut

#[test]
fn r5_open_syncs_and_cuts_nothing_when_nothing_is_torn() {
    let dir = TempDir::new();
    let (bytes, _) = image(&[put(1, b"a", b"1"), sized(2, 2 * BLOCK_SIZE)]);
    dir.write(&bytes);
    let (_, records, mut storage) = open(&dir);
    assert_eq!(records.len(), 2);
    assert_eq!(storage.take_log(), ["open", "sync"]);
    assert_same_bytes(&dir.bytes(), &bytes, "a clean WAL after open");
}

#[test]
fn r5_a_torn_last_record_is_cut_then_synced() {
    // Wherever a `kill -9` stops the last append, recovery cuts it, and syncs the cut before
    // open returns. The last record is the largest allowed, and starts 161 bytes before the
    // end of block 0, so it spans four blocks.
    let records = [
        put(1, b"a", b"1"),
        sized(2, BLOCK_SIZE - 200),
        sized(3, MAX_RECORD_LEN),
    ];
    let (bytes, ends) = image(&records);
    let mut rng = Rng(3);
    for cut in cut_points(ends[1], ends[2], &mut rng) {
        let dir = TempDir::new();
        dir.write(&bytes[..cut]);
        let (_, recovered, mut storage) = open(&dir);
        assert_eq!(recovered, records[..2], "cut at {cut}");
        assert_eq!(
            storage.take_log(),
            ["open", "truncate", "sync"],
            "cut at {cut}"
        );
        assert_eq!(
            dir.bytes().len(),
            ends[1],
            "cut at {cut}: the WAL's length after open"
        );
    }
}

#[test]
fn r5_a_lost_earlier_block_of_the_last_record_is_a_torn_tail() {
    // Unsynced writes can be reordered, so the last record can lose one block's part and keep
    // a later one: a legal crash state, so open must succeed.
    let records = [put(1, b"a", b"1"), sized(2, MAX_RECORD_LEN)];
    let (bytes, ends) = image(&records);
    assert!(ends[1] > 2 * BLOCK_SIZE);
    for lost in 0..3 {
        let dir = TempDir::new();
        let mut torn = bytes.clone();
        let from = if lost == 0 {
            ends[0]
        } else {
            lost * BLOCK_SIZE
        };
        let to = ((lost + 1) * BLOCK_SIZE).min(torn.len());
        torn[from..to].fill(0);
        dir.write(&torn);
        let (_, recovered, _) = open(&dir);
        assert_eq!(recovered, records[..1], "block {lost} lost");
        assert_eq!(dir.bytes().len(), ends[0], "block {lost} lost");
    }
}

#[test]
fn r5_zeros_after_the_last_record_are_cut() {
    // A file's new length can reach the disk before its data does: the tail reads as zeros.
    let records = [put(1, b"a", b"1"), sized(2, 1000)];
    let (bytes, ends) = image(&records);
    for zeros in [1, 6, 7, 100, BLOCK_SIZE, 3 * BLOCK_SIZE + 5] {
        let dir = TempDir::new();
        let mut torn = bytes.clone();
        torn.resize(torn.len() + zeros, 0);
        dir.write(&torn);
        assert_eq!(open(&dir).1, records, "{zeros} zeros");
        assert_eq!(dir.bytes().len(), ends[1], "{zeros} zeros");
    }
}

#[test]
fn r5_junk_after_the_last_record_is_cut() {
    let records = [put(1, b"a", b"1"), sized(2, 1000)];
    let (bytes, ends) = image(&records);
    let mut rng = Rng(4);
    for junk in [1, 6, 7, 50, BLOCK_SIZE, 2 * BLOCK_SIZE + 9] {
        let dir = TempDir::new();
        let mut torn = bytes.clone();
        torn.extend(rng.bytes(junk));
        dir.write(&torn);
        assert_eq!(open(&dir).1, records, "{junk} bytes of junk");
        assert_eq!(dir.bytes().len(), ends[1], "{junk} bytes of junk");
    }
}

#[test]
fn r5_a_damaged_last_record_is_cut() {
    // Bit rot inside the last record looks like a torn tail, and is cut like one (capstone,
    // C1 step 7). Flip one bit at a time: in its headers and payloads, in each of its blocks.
    let records = [put(1, b"a", b"1"), sized(2, 2 * BLOCK_SIZE + 500)];
    let (bytes, ends) = image(&records);
    let spots = [
        ends[0],
        ends[0] + 4,
        ends[0] + 5,
        ends[0] + 6,
        ends[0] + 100,
        BLOCK_SIZE + 3,
        BLOCK_SIZE + 9_000,
        2 * BLOCK_SIZE + 6,
        ends[1] - 1,
    ];
    for at in spots {
        let dir = TempDir::new();
        let mut damaged = bytes.clone();
        damaged[at] ^= 0x10;
        dir.write(&damaged);
        assert_eq!(open(&dir).1, records[..1], "a bit flipped at {at}");
        assert_eq!(dir.bytes().len(), ends[0], "a bit flipped at {at}");
    }
}

#[test]
fn r5_a_trailer_alone_is_cut() {
    // The record ends 3 bytes before its block's end. The next append's padding reached the
    // file, and its fragment didn't.
    let a = sized(1, BLOCK_SIZE - 3 - HEADER_LEN - FRAGMENT_HEADER_LEN);
    let (mut bytes, _) = image(std::slice::from_ref(&a));
    bytes.extend_from_slice(&[0, 0, 0]);
    let dir = TempDir::new();
    dir.write(&bytes);
    let (mut wal, records, mut storage) = open(&dir);
    assert_eq!(records, std::slice::from_ref(&a));
    assert_eq!(dir.bytes().len(), BLOCK_SIZE - 3);

    let b = put(2, b"b", b"2");
    wal.append(&mut storage, &b).unwrap();
    assert_same_bytes(
        &dir.bytes(),
        &image(&[a, b]).0,
        "the WAL after the next append",
    );
}

#[test]
fn r5_a_torn_record_holding_wal_bytes_is_still_a_torn_tail() {
    // After damage, recovery looks for records only at block starts, where a fragment must
    // begin. A value can hold anything, including bytes that frame valid records. In a torn
    // last record they must not count as a valid record after the damage, or a crash during
    // that put would make the WAL refuse to open.
    let framed = frame_payload(0, &put(9, b"inner", b"looks valid").encode().unwrap());
    let value: Vec<u8> = framed.iter().copied().cycle().take(50_000).collect();
    let records = [put(1, b"a", b"1"), put(2, b"b", &value)];
    let (bytes, ends) = image(&records);
    assert!(ends[1] > BLOCK_SIZE, "the torn record should reach block 1");

    let mut damaged = bytes.clone();
    damaged[ends[0]] ^= 0x01; // the torn record's checksum
    let cut = bytes[..ends[0] + 20_000].to_vec(); // cut inside its first fragment
    for (case, torn) in [("a damaged checksum", damaged), ("a cut", cut)] {
        let dir = TempDir::new();
        dir.write(&torn);
        assert_eq!(open(&dir).1, records[..1], "{case}");
        assert_eq!(dir.bytes().len(), ends[0], "{case}");
    }
}

#[test]
fn r5_a_chain_never_continues_past_damage() {
    // A `First` in block 0, a lost block 1, then a `Last` in block 2. Joined, these two
    // payloads would decode, but they'd be an operation nobody wrote: the middle is missing.
    // Damage ends the chain, so the `Last` is an orphan, and this is a torn tail.
    let a = put(1, b"a", b"1");
    let mut bytes = image(std::slice::from_ref(&a)).0;
    let end = bytes.len();
    let room = BLOCK_SIZE - end - FRAGMENT_HEADER_LEN;
    let stitched = sized(2, room + 100).encode().unwrap();
    bytes.extend(raw_fragment(FIRST, &stitched[..room]));
    assert_eq!(bytes.len(), BLOCK_SIZE);
    bytes.resize(2 * BLOCK_SIZE, 0);
    bytes.extend(raw_fragment(LAST, &stitched[room..]));

    let dir = TempDir::new();
    dir.write(&bytes);
    assert_eq!(open(&dir).1, [a]);
    assert_eq!(dir.bytes().len(), end);
}

#[test]
fn r5_a_failed_sync_fails_open() {
    let records = [put(1, b"a", b"1"), put(2, b"b", b"2")];
    let (bytes, ends) = image(&records);
    let dir = TempDir::new();
    dir.write(&bytes[..ends[1] - 3]);
    let mut storage = dir.storage();
    storage.fail_sync = true;
    match Wal::open(&mut storage, WAL) {
        Err(Error::Io(e)) => assert_eq!(e.to_string(), injected().to_string()),
        Err(e) => panic!("expected Err(Error::Io(_)), got {e:?}"),
        Ok(_) => panic!("expected Err(Error::Io(_)), got Ok"),
    }
    // Nothing was promised, so a later open simply tries again.
    assert_eq!(open(&dir).1, records[..1]);
}

#[test]
fn r5_any_cut_keeps_exactly_the_records_before_it() {
    // A `kill -9` can stop the writer at any byte. Every record that ended before the cut
    // survives, and nothing after it does, whatever follows the cut: nothing, zeros or junk.
    let mut rng = Rng(5);
    for case in 0..150 {
        let n = 1 + rng.below(12);
        let records: Vec<Record> = (1..=n as u64)
            .map(|seq| random_record(&mut rng, seq))
            .collect();
        let (bytes, ends) = image(&records);
        let cut = HEADER_LEN + rng.below(bytes.len() - HEADER_LEN + 1);
        let mut torn = bytes[..cut].to_vec();
        match rng.below(3) {
            0 => {}
            1 => torn.resize(cut + rng.below(2 * BLOCK_SIZE), 0),
            _ => {
                let len = rng.below(2 * BLOCK_SIZE);
                torn.extend(rng.bytes(len));
            }
        }
        let kept = ends.iter().take_while(|&&end| end <= cut).count();

        let dir = TempDir::new();
        dir.write(&torn);
        let (_, recovered, _) = open(&dir);
        assert!(
            recovered == records[..kept],
            "case {case}: cut at {cut} of {}: recovered {} records, expected {kept}",
            bytes.len(),
            recovered.len()
        );
        let end = if kept == 0 {
            HEADER_LEN
        } else {
            ends[kept - 1]
        };
        assert_eq!(
            dir.bytes().len(),
            end,
            "case {case}: the WAL's length after open"
        );
    }
}

// ---------------------------------------------------------------------------
// R6: damage before a valid record is fatal

/// Opens `bytes` and expects mid-log corruption, with the file left exactly as it was.
#[track_caller]
fn assert_fatal(bytes: &[u8], context: &str) {
    let dir = TempDir::new();
    dir.write(bytes);
    let (error, mut storage) = open_err(&dir);
    assert!(
        matches!(error, Error::Corruption(_)),
        "{context}: expected Error::Corruption(_), got {error:?}"
    );
    assert_eq!(
        storage.take_log(),
        ["open"],
        "{context}: open wrote to a WAL it refused"
    );
    assert_same_bytes(&dir.bytes(), bytes, context);
}

#[test]
fn r6_damage_before_a_valid_record_is_fatal() {
    // Records 0 and 1 in block 0; record 2 crosses into block 1, where record 3 follows it.
    // Damage in 0 or 1 hides the rest of block 0, but record 3 is complete: fatal.
    let records = [
        put(1, b"a", b"1"),
        put(2, b"b", b"22"),
        sized(3, BLOCK_SIZE),
        put(4, b"d", b"4444"),
    ];
    let (bytes, ends) = image(&records);
    assert!(ends[1] < BLOCK_SIZE && ends[2] > BLOCK_SIZE);
    for (i, start) in [HEADER_LEN, ends[0]].into_iter().enumerate() {
        for offset in [0, 3, 4, 5, 6, 7, 10] {
            let mut damaged = bytes.clone();
            damaged[start + offset] ^= 0x01;
            assert_fatal(&damaged, &format!("record {i}, a bit flipped at {offset}"));
        }
    }
    // Junk is no different from a torn tail's: only the valid record after it makes it fatal.
    let mut junk = bytes[..ends[1]].to_vec();
    junk.extend(Rng(6).bytes(BLOCK_SIZE - ends[1]));
    push(&mut junk, &records[3]);
    assert_fatal(&junk, "junk to the end of block 0, then a valid record");
}

#[test]
fn r6_recovery_skips_to_the_next_block_to_look_past_damage() {
    // A damaged length can't be trusted to find the next fragment, so recovery resumes at the
    // next block, and still finds the record there.
    let mut records = vec![put(1, b"a", b"1")];
    for seq in 2..=5 {
        records.push(sized(seq, BLOCK_SIZE - 100));
    }
    records.push(put(6, b"f", b"6"));
    let (bytes, _) = image(&records);
    assert!(bytes.len() > 3 * BLOCK_SIZE);

    // Record 0's length now runs past the block: BadLength.
    let mut damaged = bytes.clone();
    damaged[HEADER_LEN + 5] = 0xFF;
    assert_fatal(&damaged, "a length past the block in block 0");

    // Blocks 0 to 2 lost entirely: a hole in the middle, then a valid record.
    let mut hole = bytes.clone();
    hole[HEADER_LEN..3 * BLOCK_SIZE].fill(0);
    assert_fatal(&hole, "three blocks of zeros, then the rest of the log");
}

#[test]
fn r6_a_record_after_an_orphan_is_fatal() {
    for kind in [MIDDLE, LAST] {
        let mut bytes = image(&[put(1, b"a", b"1")]).0;
        bytes.extend(raw_fragment(kind, b"no first before me"));
        push(&mut bytes, &put(2, b"b", b"2"));
        assert_fatal(&bytes, &format!("an orphan of kind {kind}, then a record"));
    }
}

#[test]
fn r6_a_record_after_an_unfinished_chain_is_fatal() {
    // A `First` whose record never finished, then a new record: what a power loss can bring
    // back if a torn tail is cut without a sync (capstone, C1 step 7). A `Full`, or a new
    // chain, after it means it isn't a tail.
    let mut bytes = image(&[put(1, b"a", b"1")]).0;
    bytes.extend(raw_fragment(FIRST, b"a stale first"));
    let mut full = bytes.clone();
    push(&mut full, &put(2, b"b", b"2"));
    assert_fatal(&full, "a stale First, then a Full");

    let mut chain = bytes;
    push(&mut chain, &sized(2, BLOCK_SIZE + 10));
    assert_fatal(&chain, "a stale First, then a new First..Last chain");

    // The same stale First at the end, with nothing after it, is a torn tail.
    let mut tail = image(&[put(1, b"a", b"1")]).0;
    let end = tail.len();
    tail.extend(raw_fragment(FIRST, b"a stale first"));
    let dir = TempDir::new();
    dir.write(&tail);
    assert_eq!(open(&dir).1.len(), 1);
    assert_eq!(dir.bytes().len(), end);
}

#[test]
fn r6_a_record_that_fails_to_decode_is_damage() {
    // Its checksum is right, so a writer wrote these bytes, but no `encode` did.
    let a = put(1, b"a", b"1");
    let mut bytes = image(std::slice::from_ref(&a)).0;
    let end = bytes.len();
    bytes.extend(raw_fragment(FULL, b"not a record"));

    let mut fatal = bytes.clone();
    push(&mut fatal, &put(2, b"b", b"2"));
    assert_fatal(&fatal, "an undecodable record, then a valid one");

    // At the end, it's the last record's bit rot: cut.
    let dir = TempDir::new();
    dir.write(&bytes);
    assert_eq!(open(&dir).1, [a]);
    assert_eq!(dir.bytes().len(), end);
}
