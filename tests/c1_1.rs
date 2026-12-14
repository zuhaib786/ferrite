//! C1-1: the `Storage` trait, `RealStorage`, and file headers.
//!
//! Spec: `exercises/c1-1.md`. Run with `cargo test --test c1_1`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::header`).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrite::header::{FileKind, HEADER_LEN, check_header, create_with_header, write_header};
use ferrite::{Error, HeaderError, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c1-1-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn storage(&self) -> RealStorage {
        RealStorage::new(self.path())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn read_all<S: Storage>(storage: &S, file: &S::File) -> Vec<u8> {
    let len = storage.size(file).unwrap() as usize;
    let mut buf = vec![0; len];
    storage.read_at(file, 0, &mut buf).unwrap();
    buf
}

fn kind_of<T: std::fmt::Debug>(result: io::Result<T>) -> io::ErrorKind {
    result.expect_err("expected an error").kind()
}

fn header_error<T: std::fmt::Debug>(result: Result<T, Error>) -> HeaderError {
    match result {
        Err(Error::Header(e)) => e,
        other => panic!("expected Err(Error::Header(_)), got {other:?}"),
    }
}

/// A `Storage` that forwards every call to another one and records the calls that take
/// `&mut self`. Reads take `&self`, so recording them would need a `RefCell`; nothing here
/// checks them, so they're forwarded unrecorded. Consecutive appends are recorded once, so
/// writing a header in one append or in several looks the same.
struct Recorder<S> {
    inner: S,
    log: Vec<&'static str>,
}

impl<S> Recorder<S> {
    fn new(inner: S) -> Self {
        Recorder {
            inner,
            log: Vec::new(),
        }
    }

    fn note(&mut self, op: &'static str) {
        if !(op == "append" && self.log.last() == Some(&"append")) {
            self.log.push(op);
        }
    }
}

impl<S: Storage> Storage for Recorder<S> {
    type File = S::File;

    fn create(&mut self, name: &str) -> io::Result<Self::File> {
        self.note("create");
        self.inner.create(name)
    }
    fn open(&mut self, name: &str) -> io::Result<Self::File> {
        self.note("open");
        self.inner.open(name)
    }
    fn read_at(&self, file: &Self::File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_at(file, offset, buf)
    }
    fn append(&mut self, file: &mut Self::File, data: &[u8]) -> io::Result<()> {
        self.note("append");
        self.inner.append(file, data)
    }
    fn size(&self, file: &Self::File) -> io::Result<u64> {
        self.inner.size(file)
    }
    fn truncate(&mut self, file: &mut Self::File, len: u64) -> io::Result<()> {
        self.note("truncate");
        self.inner.truncate(file, len)
    }
    fn sync(&mut self, file: &Self::File) -> io::Result<()> {
        self.note("sync");
        self.inner.sync(file)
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
        self.inner.sync_dir()
    }
    fn lock(&mut self) -> io::Result<()> {
        self.note("lock");
        self.inner.lock()
    }
}

// ---------------------------------------------------------------------------
// R1: files

#[test]
fn r1_create_append_and_read_back() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("a.log").unwrap();
    s.append(&mut f, b"hello").unwrap();
    s.append(&mut f, b" world").unwrap();

    assert_eq!(s.size(&f).unwrap(), 11);
    let mut word = [0u8; 5];
    s.read_at(&f, 6, &mut word).unwrap();
    assert_eq!(&word, b"world");
    assert_eq!(read_all(&s, &f), b"hello world");
    // It's a real file in the directory.
    assert_eq!(
        std::fs::read(dir.path().join("a.log")).unwrap(),
        b"hello world"
    );
}

#[test]
fn r1_create_refuses_an_existing_file_and_leaves_it_alone() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("a.log").unwrap();
    s.append(&mut f, b"keep me").unwrap();
    drop(f);

    assert_eq!(kind_of(s.create("a.log")), io::ErrorKind::AlreadyExists);
    let f = s.open("a.log").unwrap();
    assert_eq!(read_all(&s, &f), b"keep me");
}

#[test]
fn r1_open_a_missing_file_is_not_found() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    assert_eq!(kind_of(s.open("missing.log")), io::ErrorKind::NotFound);
}

#[test]
fn r1_open_appends_after_the_existing_bytes() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("a.log").unwrap();
    s.append(&mut f, b"one").unwrap();
    drop(f);

    let mut f = s.open("a.log").unwrap();
    s.append(&mut f, b"two").unwrap();
    assert_eq!(read_all(&s, &f), b"onetwo");
}

#[test]
fn r1_a_read_past_the_end_is_unexpected_eof() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("a.log").unwrap();
    s.append(&mut f, b"abc").unwrap();

    let mut four = [0u8; 4];
    assert_eq!(
        kind_of(s.read_at(&f, 0, &mut four)),
        io::ErrorKind::UnexpectedEof
    );
    let mut one = [0u8; 1];
    assert_eq!(
        kind_of(s.read_at(&f, 3, &mut one)),
        io::ErrorKind::UnexpectedEof
    );
    assert_eq!(
        kind_of(s.read_at(&f, 100, &mut one)),
        io::ErrorKind::UnexpectedEof
    );
    // Reading exactly up to the end is fine.
    let mut two = [0u8; 2];
    s.read_at(&f, 1, &mut two).unwrap();
    assert_eq!(&two, b"bc");
}

#[test]
fn r1_truncate_then_append_continues_at_the_new_end() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("a.log").unwrap();
    s.append(&mut f, b"abcdef").unwrap();
    s.truncate(&mut f, 2).unwrap();
    assert_eq!(s.size(&f).unwrap(), 2);

    s.append(&mut f, b"XY").unwrap();
    assert_eq!(read_all(&s, &f), b"abXY");
}

#[test]
fn r1_sync_and_sync_dir_succeed() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("a.log").unwrap();
    s.append(&mut f, b"durable").unwrap();
    s.sync(&f).unwrap();
    s.sync_dir().unwrap();
}

// ---------------------------------------------------------------------------
// R2: the directory

#[test]
fn r2_rename_replaces_the_target() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut new = s.create("new.tmp").unwrap();
    s.append(&mut new, b"new").unwrap();
    let mut old = s.create("current").unwrap();
    s.append(&mut old, b"old").unwrap();
    drop((new, old));

    s.rename("new.tmp", "current").unwrap();
    assert_eq!(s.list().unwrap(), vec!["current".to_string()]);
    let f = s.open("current").unwrap();
    assert_eq!(read_all(&s, &f), b"new");
    assert_eq!(kind_of(s.open("new.tmp")), io::ErrorKind::NotFound);
}

#[test]
fn r2_remove_deletes_and_a_second_remove_is_not_found() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    drop(s.create("a.log").unwrap());

    s.remove("a.log").unwrap();
    assert!(s.list().unwrap().is_empty());
    assert_eq!(kind_of(s.remove("a.log")), io::ErrorKind::NotFound);
}

#[test]
fn r2_list_is_sorted() {
    // With only a few names, `read_dir` can return them in order by luck (four did, on APFS),
    // so create 202 of them in a scrambled order.
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut names: Vec<String> = (0..200u32)
        .map(|i| format!("{:06}.log", i * 7919 % 1000))
        .collect();
    names.extend(["MANIFEST".to_string(), "000001.sst".to_string()]);
    for name in &names {
        drop(s.create(name).unwrap());
    }
    names.sort();
    assert_eq!(s.list().unwrap(), names);
}

#[test]
fn r2_names_are_plain_file_names() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    for bad in ["", ".", "..", "a/b", "/etc/passwd", "../escape"] {
        assert_eq!(
            kind_of(s.create(bad)),
            io::ErrorKind::InvalidInput,
            "create({bad:?})"
        );
        assert_eq!(
            kind_of(s.open(bad)),
            io::ErrorKind::InvalidInput,
            "open({bad:?})"
        );
        assert_eq!(
            kind_of(s.remove(bad)),
            io::ErrorKind::InvalidInput,
            "remove({bad:?})"
        );
        assert_eq!(
            kind_of(s.rename(bad, "x")),
            io::ErrorKind::InvalidInput,
            "rename({bad:?}, _)"
        );
        assert_eq!(
            kind_of(s.rename("x", bad)),
            io::ErrorKind::InvalidInput,
            "rename(_, {bad:?})"
        );
    }
    // Nothing escaped into the parent directory.
    assert!(!dir.path().parent().unwrap().join("escape").exists());
}

// ---------------------------------------------------------------------------
// R3: the lock

#[test]
fn r3_the_lock_is_exclusive_until_the_holder_is_dropped() {
    let dir = TempDir::new();
    let mut first = dir.storage();
    first.lock().unwrap();

    let mut second = dir.storage();
    assert_eq!(kind_of(second.lock()), io::ErrorKind::WouldBlock);

    drop(first);
    second.lock().unwrap();
}

#[test]
fn r3_a_leftover_lock_file_does_not_block() {
    // A process that died holding the lock leaves the LOCK file behind, but not the lock.
    let dir = TempDir::new();
    std::fs::write(dir.path().join("LOCK"), b"").unwrap();

    let mut s = dir.storage();
    s.lock().unwrap();
    assert!(s.list().unwrap().contains(&"LOCK".to_string()));
}

// ---------------------------------------------------------------------------
// R4: writing headers

#[test]
fn r4_a_wal_header_is_its_magic_and_version_1_little_endian() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("000001.log").unwrap();
    write_header(&mut s, &mut f, FileKind::Wal).unwrap();

    assert_eq!(HEADER_LEN, 6);
    assert_eq!(read_all(&s, &f), b"FWAL\x01\x00");
}

#[test]
fn r4_each_kind_has_its_own_magic() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let kinds = [
        (FileKind::Wal, b"FWAL"),
        (FileKind::Manifest, b"FMAN"),
        (FileKind::Table, b"FSST"),
    ];
    for (i, (kind, magic)) in kinds.into_iter().enumerate() {
        let mut f = s.create(&format!("file{i}")).unwrap();
        write_header(&mut s, &mut f, kind).unwrap();
        let bytes = read_all(&s, &f);
        assert_eq!(&bytes[..4], magic, "{kind:?}");
        check_header(&s, &f, kind).unwrap();
    }
}

// ---------------------------------------------------------------------------
// R5: checking headers

#[test]
fn r5_every_truncated_length_is_truncated() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("000001.log").unwrap();
    for len in 0..HEADER_LEN as u64 {
        s.truncate(&mut f, 0).unwrap();
        write_header(&mut s, &mut f, FileKind::Wal).unwrap();
        s.truncate(&mut f, len).unwrap();
        assert_eq!(
            header_error(check_header(&s, &f, FileKind::Wal)),
            HeaderError::Truncated,
            "length {len}"
        );
    }
}

#[test]
fn r5_wrong_magic_is_bad_magic() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("000001.log").unwrap();
    s.append(&mut f, b"XWAL\x01\x00").unwrap();
    assert_eq!(
        header_error(check_header(&s, &f, FileKind::Wal)),
        HeaderError::BadMagic
    );
}

#[test]
fn r5_a_file_of_another_kind_is_bad_magic() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("MANIFEST").unwrap();
    write_header(&mut s, &mut f, FileKind::Manifest).unwrap();
    assert_eq!(
        header_error(check_header(&s, &f, FileKind::Wal)),
        HeaderError::BadMagic
    );
}

#[test]
fn r5_an_unknown_version_is_rejected_with_its_number() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    for (i, version) in [0u16, 2, 0x0100, u16::MAX].into_iter().enumerate() {
        let mut f = s.create(&format!("{i}.log")).unwrap();
        s.append(&mut f, b"FWAL").unwrap();
        s.append(&mut f, &version.to_le_bytes()).unwrap();
        assert_eq!(
            header_error(check_header(&s, &f, FileKind::Wal)),
            HeaderError::UnsupportedVersion(version)
        );
    }
}

#[test]
fn r5_bytes_after_the_header_are_fine() {
    let dir = TempDir::new();
    let mut s = dir.storage();
    let mut f = s.create("000001.log").unwrap();
    write_header(&mut s, &mut f, FileKind::Wal).unwrap();
    s.append(&mut f, b"records follow").unwrap();
    check_header(&s, &f, FileKind::Wal).unwrap();
}

// ---------------------------------------------------------------------------
// R6: creating a file durably

#[test]
fn r6_create_with_header_syncs_the_file_then_the_directory() {
    let dir = TempDir::new();
    let mut s = Recorder::new(dir.storage());
    let f = create_with_header(&mut s, "000001.log", FileKind::Wal).unwrap();

    assert_eq!(s.log, ["create", "append", "sync", "sync_dir"]);
    assert_eq!(read_all(&s.inner, &f), b"FWAL\x01\x00");
}

#[test]
fn r6_create_with_header_refuses_an_existing_name() {
    let dir = TempDir::new();
    let mut real = dir.storage();
    let mut f = real.create("000001.log").unwrap();
    real.append(&mut f, b"acknowledged data").unwrap();
    drop(f);

    let mut s = Recorder::new(real);
    match create_with_header(&mut s, "000001.log", FileKind::Wal) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
        other => panic!("expected Err(Error::Io(AlreadyExists)), got {other:?}"),
    }
    assert_eq!(s.log, ["create"]);
    let f = s.inner.open("000001.log").unwrap();
    assert_eq!(read_all(&s.inner, &f), b"acknowledged data");
}
