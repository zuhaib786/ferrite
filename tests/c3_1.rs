//! C3-1: the SSTable format: writing a table, opening it, and reading a key.
//!
//! Spec: `exercises/c3-1.md`. Run with `cargo test --test c3_1`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::table`).

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrite::crc::crc32c;
use ferrite::header::HEADER_LEN;
use ferrite::memtable::{Entry, Memtable};
use ferrite::record::{MAX_KEY_LEN, MAX_RECORD_LEN, MAX_VALUE_LEN, Op, RECORD_HEADER_LEN, Record};
use ferrite::table::{
    FOOTER_LEN, FOOTER_MAGIC, INDEX_ENTRY_HEADER_LEN, MAX_BLOCK_LEN, TARGET_BLOCK_LEN, Table,
    write_table,
};
use ferrite::{Error, HeaderError, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c3-1-{}-{n}", std::process::id()));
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

    /// A file's bytes, read straight from the file system.
    fn bytes(&self, name: &str) -> Vec<u8> {
        fs::read(self.path().join(name)).unwrap()
    }

    /// Replaces a file with `bytes`: a table built by hand.
    fn write(&self, name: &str, bytes: &[u8]) {
        fs::write(self.path().join(name), bytes).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next_u64() as u8).collect()
    }
}

fn val(sequence: u64, value: &[u8]) -> Entry {
    Entry::Value {
        sequence,
        value: value.to_vec(),
    }
}

fn tomb(sequence: u64) -> Entry {
    Entry::Tombstone { sequence }
}

type Entries = Vec<(Vec<u8>, Entry)>;

fn refs(entries: &Entries) -> impl Iterator<Item = (&[u8], &Entry)> {
    entries.iter().map(|(key, entry)| (key.as_slice(), entry))
}

/// `n` entries with random, distinct keys in order: one value in twenty is big enough to fill
/// several blocks, and one entry in five is a tombstone.
fn random_entries(rng: &mut Rng, n: usize) -> Entries {
    let mut keys = BTreeSet::new();
    while keys.len() < n {
        let len = 1 + rng.below(24);
        keys.insert(rng.bytes(len));
    }
    keys.into_iter()
        .map(|key| {
            let sequence = rng.next_u64() >> 1;
            let entry = if rng.below(5) == 0 {
                tomb(sequence)
            } else {
                let len = if rng.below(20) == 0 {
                    40_000
                } else {
                    rng.below(200)
                };
                val(sequence, &rng.bytes(len))
            };
            (key, entry)
        })
        .collect()
}

fn write(dir: &TempDir, name: &str, entries: &Entries) {
    write_table(&mut dir.storage(), name, refs(entries)).unwrap();
}

/// Opens a table, and returns it with the storage its reads go through.
fn open(dir: &TempDir, name: &str) -> (Table<RealStorage>, RealStorage) {
    let mut storage = dir.storage();
    let table = Table::open(&mut storage, name).unwrap();
    (table, storage)
}

/// The error `Table::open` returns. Panics if it succeeds.
fn open_err(dir: &TempDir, name: &str) -> Error {
    match Table::open(&mut dir.storage(), name) {
        Ok(_) => panic!("expected an error, but Table::open succeeded"),
        Err(e) => e,
    }
}

fn assert_corruption(e: Error, what: &str) {
    assert!(
        matches!(e, Error::Corruption(_)),
        "{what}: expected Corruption, got {e:?}"
    );
}

// The format, written out independently of the code under test.

/// An entry's bytes: exactly a WAL record's (C1-2), a value as a put and a tombstone as a delete.
fn entry_bytes(key: &[u8], entry: &Entry) -> Vec<u8> {
    let (sequence, op) = match entry {
        Entry::Value { sequence, value } => (
            *sequence,
            Op::Put {
                key: key.to_vec(),
                value: value.clone(),
            },
        ),
        Entry::Tombstone { sequence } => (*sequence, Op::Delete { key: key.to_vec() }),
    };
    Record { sequence, op }.encode().unwrap()
}

fn table_header() -> Vec<u8> {
    let mut header = b"FSST".to_vec();
    header.extend_from_slice(&1u16.to_le_bytes());
    assert_eq!(header.len(), HEADER_LEN);
    header
}

/// One index entry: where a block is, and its last key.
type Handle = (u64, u32, Vec<u8>);

fn index_bytes(handles: &[Handle]) -> Vec<u8> {
    let mut out = Vec::new();
    for (offset, len, key) in handles {
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(key.len() as u32).to_le_bytes());
        out.extend_from_slice(key);
    }
    out
}

fn footer_bytes(index_offset: u64, index_len: u32, index_checksum: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&index_offset.to_le_bytes());
    out.extend_from_slice(&index_len.to_le_bytes());
    out.extend_from_slice(&index_checksum.to_le_bytes());
    let checksum = crc32c(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(FOOTER_MAGIC);
    assert_eq!(out.len(), FOOTER_LEN);
    out
}

/// A table with valid checksums around whatever `body` (the bytes after the header) and
/// `handles` say, so that only the structure can be wrong.
fn assemble(body: &[u8], handles: &[Handle]) -> Vec<u8> {
    let mut out = table_header();
    out.extend_from_slice(body);
    let index = index_bytes(handles);
    let index_offset = out.len() as u64;
    out.extend_from_slice(&index);
    out.extend_from_slice(&footer_bytes(
        index_offset,
        index.len() as u32,
        crc32c(&index),
    ));
    out
}

/// The bytes the writer must produce for `entries`.
fn encode_table(entries: &Entries) -> Vec<u8> {
    let mut body = Vec::new();
    let mut handles = Vec::new();
    let mut block = Vec::new();
    let mut last_key = Vec::new();
    for (key, entry) in entries {
        block.extend_from_slice(&entry_bytes(key, entry));
        last_key = key.clone();
        if block.len() >= TARGET_BLOCK_LEN {
            handles.push((
                (HEADER_LEN + body.len()) as u64,
                block.len() as u32,
                key.clone(),
            ));
            body.append(&mut block);
        }
    }
    if !block.is_empty() {
        handles.push((
            (HEADER_LEN + body.len()) as u64,
            block.len() as u32,
            last_key,
        ));
        body.append(&mut block);
    }
    assemble(&body, &handles)
}

/// A table file's index, parsed by the test: each block's offset, length and last key.
fn parse_index(bytes: &[u8]) -> Vec<Handle> {
    let footer = &bytes[bytes.len() - FOOTER_LEN..];
    let index_offset = u64::from_le_bytes(footer[..8].try_into().unwrap()) as usize;
    let index_len = u32::from_le_bytes(footer[8..12].try_into().unwrap()) as usize;
    let index = &bytes[index_offset..index_offset + index_len];
    let mut handles = Vec::new();
    let mut pos = 0;
    while pos < index.len() {
        let offset = u64::from_le_bytes(index[pos..pos + 8].try_into().unwrap());
        let len = u32::from_le_bytes(index[pos + 8..pos + 12].try_into().unwrap());
        let key_len = u32::from_le_bytes(index[pos + 12..pos + 16].try_into().unwrap()) as usize;
        pos += INDEX_ENTRY_HEADER_LEN;
        handles.push((offset, len, index[pos..pos + key_len].to_vec()));
        pos += key_len;
    }
    handles
}

fn injected() -> io::Error {
    io::Error::other("injected by the test")
}

/// `RealStorage`, recording every call (and every read's offset and length), and failing the
/// next `append` or `sync` when asked.
struct RecordingStorage {
    inner: RealStorage,
    calls: RefCell<Vec<&'static str>>,
    reads: RefCell<Vec<(u64, usize)>>,
    fail_append: bool,
    fail_sync: bool,
}

impl RecordingStorage {
    fn new(dir: &TempDir) -> RecordingStorage {
        RecordingStorage {
            inner: dir.storage(),
            calls: RefCell::new(Vec::new()),
            reads: RefCell::new(Vec::new()),
            fail_append: false,
            fail_sync: false,
        }
    }

    fn take_calls(&self) -> Vec<&'static str> {
        self.calls.take()
    }

    fn take_reads(&self) -> Vec<(u64, usize)> {
        self.reads.take()
    }

    fn record(&self, call: &'static str) {
        self.calls.borrow_mut().push(call);
    }
}

impl Storage for RecordingStorage {
    type File = File;

    fn create(&mut self, name: &str) -> io::Result<File> {
        self.record("create");
        self.inner.create(name)
    }
    fn open(&mut self, name: &str) -> io::Result<File> {
        self.record("open");
        self.inner.open(name)
    }
    fn read_at(&self, file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.record("read_at");
        self.reads.borrow_mut().push((offset, buf.len()));
        self.inner.read_at(file, offset, buf)
    }
    fn append(&mut self, file: &mut File, data: &[u8]) -> io::Result<()> {
        self.record("append");
        if std::mem::take(&mut self.fail_append) {
            return Err(injected());
        }
        self.inner.append(file, data)
    }
    fn size(&self, file: &File) -> io::Result<u64> {
        self.record("size");
        self.inner.size(file)
    }
    fn truncate(&mut self, file: &mut File, len: u64) -> io::Result<()> {
        self.record("truncate");
        self.inner.truncate(file, len)
    }
    fn sync(&mut self, file: &File) -> io::Result<()> {
        self.record("sync");
        if std::mem::take(&mut self.fail_sync) {
            return Err(injected());
        }
        self.inner.sync(file)
    }
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        self.record("rename");
        self.inner.rename(from, to)
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.record("remove");
        self.inner.remove(name)
    }
    fn list(&self) -> io::Result<Vec<String>> {
        self.record("list");
        self.inner.list()
    }
    fn sync_dir(&mut self) -> io::Result<()> {
        self.record("sync_dir");
        self.inner.sync_dir()
    }
    fn lock(&mut self) -> io::Result<()> {
        self.record("lock");
        self.inner.lock()
    }
}

// ---------------------------------------------------------------------------
// R1. Writing a table

#[test]
fn r1_a_small_table_is_byte_for_byte_the_format() {
    let dir = TempDir::new();
    let entries = vec![(b"a".to_vec(), val(1, b"x")), (b"b".to_vec(), tomb(2))];
    write(&dir, "t", &entries);

    let mut want = Vec::new();
    want.extend_from_slice(b"FSST");
    want.extend_from_slice(&1u16.to_le_bytes());
    // Block 0, at offset 6: two entries, 19 + 18 = 37 bytes.
    want.extend_from_slice(&1u64.to_le_bytes());
    want.push(1); // a value
    want.extend_from_slice(&1u32.to_le_bytes());
    want.extend_from_slice(&1u32.to_le_bytes());
    want.extend_from_slice(b"ax");
    want.extend_from_slice(&2u64.to_le_bytes());
    want.push(2); // a tombstone
    want.extend_from_slice(&1u32.to_le_bytes());
    want.extend_from_slice(&0u32.to_le_bytes());
    want.extend_from_slice(b"b");
    // The index, at offset 43: one entry, 17 bytes.
    let index_offset = want.len();
    want.extend_from_slice(&6u64.to_le_bytes());
    want.extend_from_slice(&37u32.to_le_bytes());
    want.extend_from_slice(&1u32.to_le_bytes());
    want.extend_from_slice(b"b");
    let index_checksum = crc32c(&want[index_offset..]);
    // The footer: 24 bytes.
    let footer_start = want.len();
    want.extend_from_slice(&43u64.to_le_bytes());
    want.extend_from_slice(&17u32.to_le_bytes());
    want.extend_from_slice(&index_checksum.to_le_bytes());
    let footer_checksum = crc32c(&want[footer_start..]);
    want.extend_from_slice(&footer_checksum.to_le_bytes());
    want.extend_from_slice(b"FEND");

    assert_eq!(want.len(), 84);
    assert_eq!(dir.bytes("t"), want);
}

#[test]
fn r1_the_writer_matches_the_format_for_random_tables() {
    let dir = TempDir::new();
    let mut rng = Rng(0x00C3_1F0A_4A7E);
    for (i, n) in [1, 2, 10, 300, 2000].into_iter().enumerate() {
        let entries = random_entries(&mut rng, n);
        let name = format!("t{i}");
        write(&dir, &name, &entries);
        assert!(
            dir.bytes(&name) == encode_table(&entries),
            "a table of {n} entries"
        );
    }
}

#[test]
fn r1_a_block_closes_once_it_reaches_the_target() {
    let dir = TempDir::new();
    // Entries of exactly 1,000 bytes each: a 17-byte header, a 3-byte key, 980 bytes of value.
    let sized = |i: usize, len: usize| {
        (
            format!("k{i:02}").into_bytes(),
            val(i as u64, &vec![b'v'; len]),
        )
    };
    let mut entries: Entries = (0..12).map(|i| sized(i, 980)).collect();
    entries.push(sized(12, 40_000)); // bigger than a block on its own
    entries.push(sized(13, 5));
    write(&dir, "t", &entries);

    let handles = parse_index(&dir.bytes("t"));
    let last_keys: Vec<&[u8]> = handles.iter().map(|(_, _, key)| key.as_slice()).collect();
    let lens: Vec<u32> = handles.iter().map(|(_, len, _)| *len).collect();
    // 4,000 bytes stay open; 5,000 close. The big entry closes its block at once.
    assert_eq!(last_keys, [b"k04".as_slice(), b"k09", b"k12", b"k13"]);
    assert_eq!(
        lens,
        [
            5000,
            5000,
            2000 + (RECORD_HEADER_LEN + 3 + 40_000) as u32,
            (RECORD_HEADER_LEN + 3 + 5) as u32
        ]
    );

    // Exactly at the target closes too: 4 entries of 1,024 bytes make a block.
    let entries: Entries = (0..8).map(|i| sized(i, 1004)).collect();
    write(&dir, "u", &entries);
    let lens: Vec<u32> = parse_index(&dir.bytes("u"))
        .iter()
        .map(|(_, len, _)| *len)
        .collect();
    assert_eq!(lens, [4096, 4096]);
}

#[test]
fn r1_an_empty_table_is_a_header_an_empty_index_and_a_footer() {
    let dir = TempDir::new();
    write(&dir, "t", &Vec::new());
    let mut want = table_header();
    want.extend_from_slice(&footer_bytes(HEADER_LEN as u64, 0, crc32c(&[])));
    assert_eq!(dir.bytes("t"), want);
}

#[test]
fn r1_the_writer_syncs_once_at_the_end_and_nothing_else() {
    let dir = TempDir::new();
    let mut storage = RecordingStorage::new(&dir);
    let entries = random_entries(&mut Rng(7), 300);
    write_table(&mut storage, "t", refs(&entries)).unwrap();

    let calls = storage.take_calls();
    assert_eq!(calls.first(), Some(&"create"), "{calls:?}");
    assert_eq!(calls.last(), Some(&"sync"), "{calls:?}");
    assert!(
        calls[1..calls.len() - 1]
            .iter()
            .all(|&call| call == "append"),
        "between the create and the sync, only appends: {calls:?}"
    );
    assert_eq!(dir.bytes("t"), encode_table(&entries));
}

#[test]
fn r1_the_writer_never_overwrites_a_file() {
    let dir = TempDir::new();
    dir.write("t", b"someone else's");
    let entries = vec![(b"a".to_vec(), val(1, b"1"))];
    match write_table(&mut dir.storage(), "t", refs(&entries)) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
        other => panic!("expected Io(AlreadyExists), got {other:?}"),
    }
    assert_eq!(dir.bytes("t"), b"someone else's");
}

#[test]
fn r1_write_errors_come_back_as_they_are() {
    let dir = TempDir::new();
    let entries = vec![(b"a".to_vec(), val(1, b"1"))];

    let mut storage = RecordingStorage::new(&dir);
    storage.fail_append = true;
    let result = write_table(&mut storage, "t1", refs(&entries));
    assert!(
        matches!(&result, Err(Error::Io(e)) if e.to_string() == "injected by the test"),
        "{result:?}"
    );

    let mut storage = RecordingStorage::new(&dir);
    storage.fail_sync = true;
    let result = write_table(&mut storage, "t2", refs(&entries));
    assert!(
        matches!(&result, Err(Error::Io(e)) if e.to_string() == "injected by the test"),
        "{result:?}"
    );
}

#[test]
#[should_panic(expected = "out of order")]
fn r1_a_repeated_key_is_a_bug() {
    let dir = TempDir::new();
    let entries = vec![(b"a".to_vec(), val(1, b"1")), (b"a".to_vec(), val(2, b"2"))];
    write(&dir, "t", &entries);
}

#[test]
#[should_panic(expected = "out of order")]
fn r1_keys_out_of_order_are_a_bug() {
    let dir = TempDir::new();
    let entries = vec![(b"b".to_vec(), val(1, b"1")), (b"a".to_vec(), val(2, b"2"))];
    write(&dir, "t", &entries);
}

// ---------------------------------------------------------------------------
// R2. Reading a table

#[test]
fn r2_every_entry_reads_back() {
    let dir = TempDir::new();
    let entries = random_entries(&mut Rng(0x5EED_0001), 2000);
    write(&dir, "t", &entries);
    let (table, storage) = open(&dir, "t");
    for (key, entry) in &entries {
        assert_eq!(
            table.get(&storage, key).unwrap().as_ref(),
            Some(entry),
            "key {key:?}"
        );
    }
}

#[test]
fn r2_a_missing_key_is_not_found() {
    let dir = TempDir::new();
    let entries = random_entries(&mut Rng(0x5EED_0002), 2000);
    write(&dir, "t", &entries);
    let (table, storage) = open(&dir, "t");
    let present: BTreeSet<&[u8]> = entries.iter().map(|(key, _)| key.as_slice()).collect();

    // Before the first key, after the last, and just after every key: inside blocks and
    // across their boundaries.
    let mut probes: Vec<Vec<u8>> = vec![Vec::new(), vec![0xFF; 25]];
    for (key, _) in &entries {
        probes.push([key.as_slice(), &[0]].concat());
        probes.push(key[..key.len() - 1].to_vec());
    }
    for probe in probes
        .iter()
        .filter(|probe| !present.contains(probe.as_slice()))
    {
        assert_eq!(table.get(&storage, probe).unwrap(), None, "key {probe:?}");
    }
}

#[test]
fn r2_the_empty_key_and_empty_values_are_ordinary() {
    let dir = TempDir::new();
    let entries = vec![
        (Vec::new(), val(1, b"")),
        (b"a".to_vec(), val(2, b"")),
        (b"b".to_vec(), tomb(3)),
    ];
    write(&dir, "t", &entries);
    let (table, storage) = open(&dir, "t");
    assert_eq!(table.get(&storage, b"").unwrap(), Some(val(1, b"")));
    assert_eq!(table.get(&storage, b"a").unwrap(), Some(val(2, b"")));
    assert_eq!(
        table.get(&storage, b"b").unwrap(),
        Some(tomb(3)),
        "a tombstone is an answer"
    );
    assert_eq!(table.get(&storage, b"c").unwrap(), None);
}

#[test]
fn r2_an_empty_table_finds_nothing() {
    let dir = TempDir::new();
    write(&dir, "t", &Vec::new());
    let (table, storage) = open(&dir, "t");
    assert_eq!(table.get(&storage, b"").unwrap(), None);
    assert_eq!(table.get(&storage, b"a").unwrap(), None);
}

#[test]
fn r2_a_memtable_round_trips() {
    let dir = TempDir::new();
    let mut rng = Rng(0x5EED_0003);
    let mut memtable = Memtable::new();
    for sequence in 1..=2000 {
        let key = format!("key{}", rng.below(300)).into_bytes();
        let op = if rng.below(4) == 0 {
            Op::Delete { key }
        } else {
            let len = rng.below(100);
            Op::Put {
                key,
                value: rng.bytes(len),
            }
        };
        memtable.apply(Record { sequence, op });
    }

    let entries: Entries = memtable
        .iter()
        .map(|(key, entry)| (key.to_vec(), entry.clone()))
        .collect();
    assert!(
        entries.windows(2).all(|w| w[0].0 < w[1].0),
        "Memtable::iter goes in key order"
    );

    write_table(&mut dir.storage(), "t", memtable.iter()).unwrap();
    assert!(dir.bytes("t") == encode_table(&entries));
    let (table, storage) = open(&dir, "t");
    for (key, entry) in memtable.iter() {
        assert_eq!(table.get(&storage, key).unwrap().as_ref(), Some(entry));
    }
}

#[test]
fn r2_the_largest_possible_block_reads_back() {
    // 4,095 bytes keep a block open; then an entry of the largest size closes it.
    let dir = TempDir::new();
    let sized = |i: usize, len: usize| {
        (
            format!("k{i:02}").into_bytes(),
            val(i as u64, &vec![b'v'; len]),
        )
    };
    let mut entries: Entries = vec![sized(0, 980), sized(1, 980), sized(2, 980), sized(3, 1075)];
    let mut big_key = b"k04".to_vec();
    big_key.resize(MAX_KEY_LEN, b'x');
    entries.push((big_key.clone(), val(4, &vec![b'v'; MAX_VALUE_LEN])));
    write(&dir, "t", &entries);

    let handles = parse_index(&dir.bytes("t"));
    assert_eq!(handles.len(), 1);
    assert_eq!(handles[0].1 as usize, MAX_BLOCK_LEN);
    assert_eq!(MAX_BLOCK_LEN, TARGET_BLOCK_LEN - 1 + MAX_RECORD_LEN);
    let (table, storage) = open(&dir, "t");
    assert_eq!(
        table.get(&storage, &big_key).unwrap().as_ref(),
        Some(&entries[4].1)
    );
}

#[test]
fn r2_open_reads_no_data_and_a_get_reads_one_block() {
    let dir = TempDir::new();
    let entries = random_entries(&mut Rng(0x5EED_0004), 2000);
    write(&dir, "t", &entries);
    let handles = parse_index(&dir.bytes("t"));
    assert!(handles.len() > 10);
    let index_offset = handles
        .last()
        .map(|(offset, len, _)| offset + *len as u64)
        .unwrap();

    let mut storage = RecordingStorage::new(&dir);
    let table = Table::open(&mut storage, "t").unwrap();
    for (offset, len) in storage.take_reads() {
        let end = offset + len as u64;
        assert!(
            end <= HEADER_LEN as u64 || offset >= index_offset,
            "open read [{offset}, {end}), inside the data blocks: the index is all it needs"
        );
    }

    // In the middle block: its last key, and a missing key that sorts into it. One read
    // each, of exactly that block.
    let present: BTreeSet<&[u8]> = entries.iter().map(|(key, _)| key.as_slice()).collect();
    let mid = handles.len() / 2;
    let (offset, len, last_key) = &handles[mid];
    let missing = [handles[mid - 1].2.as_slice(), &[0]].concat();
    assert!(!present.contains(missing.as_slice()) && missing < *last_key);
    for key in [last_key.clone(), missing] {
        table.get(&storage, &key).unwrap();
        assert_eq!(
            storage.take_reads(),
            [(*offset, *len as usize)],
            "a get reads one block"
        );
    }
    // A key past the last block reads nothing.
    table.get(&storage, &[0xFF; 30]).unwrap();
    assert_eq!(storage.take_reads(), []);
}

// ---------------------------------------------------------------------------
// R3. Refusing what isn't a whole table

#[test]
fn r3_a_file_that_isnt_a_table_is_refused() {
    let dir = TempDir::new();
    let mut wal = b"FWAL".to_vec();
    wal.extend_from_slice(&1u16.to_le_bytes());
    dir.write("wal", &wal);
    assert!(matches!(
        open_err(&dir, "wal"),
        Error::Header(HeaderError::BadMagic)
    ));

    let mut table = encode_table(&vec![(b"a".to_vec(), val(1, b"1"))]);
    table[4] = 2;
    dir.write("v2", &table);
    assert!(matches!(
        open_err(&dir, "v2"),
        Error::Header(HeaderError::UnsupportedVersion(2))
    ));

    dir.write("short", b"FSS");
    assert!(matches!(
        open_err(&dir, "short"),
        Error::Header(HeaderError::Truncated)
    ));

    assert!(
        matches!(open_err(&dir, "missing"), Error::Io(e) if e.kind() == io::ErrorKind::NotFound)
    );
}

#[test]
fn r3_every_prefix_of_a_table_is_refused() {
    // A crash while writing leaves a prefix. Each one must be refused, none may panic.
    let dir = TempDir::new();
    let entries = random_entries(&mut Rng(0x5EED_0005), 40);
    let entries: Entries = entries
        .into_iter()
        .filter(|(_, e)| !matches!(e, Entry::Value { value, .. } if value.len() > 1000))
        .collect();
    let whole = encode_table(&entries);
    for len in 0..whole.len() {
        dir.write("t", &whole[..len]);
        let e = open_err(&dir, "t");
        if len < HEADER_LEN {
            assert!(
                matches!(e, Error::Header(HeaderError::Truncated)),
                "prefix of {len}: {e:?}"
            );
        } else {
            assert_corruption(e, &format!("a prefix of {len} bytes"));
        }
    }
    dir.write("t", &whole);
    open(&dir, "t");
}

#[test]
fn r3_a_damaged_footer_or_index_is_refused() {
    let dir = TempDir::new();
    let whole = encode_table(&random_entries(&mut Rng(0x5EED_0006), 300));
    let index_offset = parse_index(&whole)
        .last()
        .map(|(o, l, _)| (o + *l as u64) as usize)
        .unwrap();
    for pos in index_offset..whole.len() {
        let mut bytes = whole.clone();
        bytes[pos] ^= 0x01;
        dir.write("t", &bytes);
        assert_corruption(open_err(&dir, "t"), &format!("a bit flipped at {pos}"));
    }
}

#[test]
fn r3_a_footer_that_points_outside_the_table_is_refused() {
    let dir = TempDir::new();
    let whole = encode_table(&vec![
        (b"a".to_vec(), val(1, b"1")),
        (b"b".to_vec(), val(2, b"2")),
    ]);
    let body_end = whole.len() - FOOTER_LEN;
    let index_offset = parse_index(&whole)
        .last()
        .map(|(o, l, _)| o + *l as u64)
        .unwrap();
    let index = &whole[index_offset as usize..body_end];
    let index_len = index.len() as u32;
    let checksum = crc32c(index);

    let cases: [(&str, u64, u32); 6] = [
        ("an index inside the header", 0, index_len),
        (
            "an index ending before the footer",
            index_offset - 1,
            index_len,
        ),
        (
            "an index overlapping the footer",
            index_offset + 1,
            index_len,
        ),
        ("an index longer than the file", index_offset, u32::MAX),
        ("an offset that overflows", u64::MAX - 2, index_len),
        ("an empty index that leaves blocks out", body_end as u64, 0),
    ];
    for (what, offset, len) in cases {
        let mut bytes = whole[..body_end].to_vec();
        bytes.extend_from_slice(&footer_bytes(offset, len, checksum));
        dir.write("t", &bytes);
        assert_corruption(open_err(&dir, "t"), what);
    }
}

#[test]
fn r3_an_index_that_doesnt_tile_the_blocks_is_refused() {
    let dir = TempDir::new();
    let a = entry_bytes(b"a", &val(1, b"1"));
    let b = entry_bytes(b"b", &val(2, b"2"));
    let body = [a.as_slice(), &b].concat();
    let start = HEADER_LEN as u64;
    let (la, lb) = (a.len() as u32, b.len() as u32);
    let good: Vec<Handle> = vec![
        (start, la, b"a".to_vec()),
        (start + la as u64, lb, b"b".to_vec()),
    ];

    // The good one opens: the cases below each break one thing.
    dir.write("t", &assemble(&body, &good));
    open(&dir, "t");

    let huge = vec![b'x'; MAX_BLOCK_LEN + 1];
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "a first block after the header",
            assemble(
                &body,
                &[(start + 1, la - 1, b"a".to_vec()), good[1].clone()],
            ),
        ),
        (
            "a gap between blocks",
            assemble(&body, &[(start, la - 1, b"a".to_vec()), good[1].clone()]),
        ),
        (
            "overlapping blocks",
            assemble(&body, &[(start, la + 1, b"a".to_vec()), good[1].clone()]),
        ),
        (
            "blocks that stop short of the index",
            assemble(&body, &good[..1]),
        ),
        (
            "an empty block",
            assemble(
                &body,
                &[
                    good[0].clone(),
                    good[1].clone(),
                    (start + (la + lb) as u64, 0, b"c".to_vec()),
                ],
            ),
        ),
        (
            "a block longer than any block can be",
            assemble(&huge, &[(start, huge.len() as u32, b"a".to_vec())]),
        ),
        (
            "last keys that repeat",
            assemble(
                &body,
                &[good[0].clone(), (start + la as u64, lb, b"a".to_vec())],
            ),
        ),
        (
            "last keys that go back",
            assemble(
                &body,
                &[
                    (start, la, b"b".to_vec()),
                    (start + la as u64, lb, b"a".to_vec()),
                ],
            ),
        ),
    ];
    for (what, bytes) in cases {
        dir.write("t", &bytes);
        assert_corruption(open_err(&dir, "t"), what);
    }

    // Index entries that can't be parsed, with valid checksums around them.
    let index = index_bytes(&good);
    let long_key = index_bytes(&[(start, la + lb, vec![b'k'; MAX_KEY_LEN + 1])]);
    let mut runs_past = index_bytes(&good[..1]);
    runs_past[12..16].copy_from_slice(&100u32.to_le_bytes());
    let raw_cases: [(&str, Vec<u8>); 3] = [
        (
            "a truncated index entry",
            index[..INDEX_ENTRY_HEADER_LEN + 1 + 3].to_vec(), // one whole entry, then 3 bytes
        ),
        ("a key longer than any key", long_key),
        ("a key that runs past the index", runs_past),
    ];
    for (what, index) in raw_cases {
        let mut bytes = table_header();
        bytes.extend_from_slice(&body);
        let index_offset = bytes.len() as u64;
        bytes.extend_from_slice(&index);
        bytes.extend_from_slice(&footer_bytes(
            index_offset,
            index.len() as u32,
            crc32c(&index),
        ));
        dir.write("t", &bytes);
        assert_corruption(open_err(&dir, "t"), what);
    }
}

#[test]
fn r3_a_damaged_data_block_is_corruption_not_a_panic() {
    // Data blocks have no checksum (C5), so damage shows only when a read decodes it. It must
    // come back as Corruption: never a panic, never a huge allocation.
    let dir = TempDir::new();
    let good = entry_bytes(b"m", &val(1, b"value"));
    let patch = |at: usize, bytes: &[u8]| {
        let mut entry = good.clone();
        entry[at..at + bytes.len()].copy_from_slice(bytes);
        entry
    };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("a huge key length", patch(9, &u32::MAX.to_le_bytes())),
        ("a huge value length", patch(13, &u32::MAX.to_le_bytes())),
        (
            "a key longer than any key",
            patch(9, &(MAX_KEY_LEN as u32 + 1).to_le_bytes()),
        ),
        ("kind 0", patch(8, &[0])),
        ("kind 3", patch(8, &[3])),
        ("a tombstone with a value", patch(8, &[2])),
        (
            "an entry cut in its header",
            good[..RECORD_HEADER_LEN - 1].to_vec(),
        ),
        ("an entry cut in its value", good[..good.len() - 1].to_vec()),
        ("a key longer than any key, all of it there", {
            let mut entry = 1u64.to_le_bytes().to_vec();
            entry.push(1);
            entry.extend_from_slice(&(MAX_KEY_LEN as u32 + 1).to_le_bytes());
            entry.extend_from_slice(&0u32.to_le_bytes());
            entry.extend_from_slice(&vec![b'm'; MAX_KEY_LEN + 1]);
            entry
        }),
    ];
    for (what, block) in cases {
        let bytes = assemble(
            &block,
            &[(HEADER_LEN as u64, block.len() as u32, b"z".to_vec())],
        );
        dir.write("t", &bytes);
        let (table, storage) = open(&dir, "t");
        match table.get(&storage, b"m") {
            Err(Error::Corruption(_)) => {}
            other => panic!("{what}: expected Corruption, got {other:?}"),
        }
    }
}
