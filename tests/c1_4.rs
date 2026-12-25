//! C1-4: the engine skeleton, the REPL, and the `kill -9` crash harness.
//!
//! Spec: `exercises/c1-4.md`. Run with `cargo test --test c1_4`.
//! The API comes from the crate root, and the internals from their modules (`ferrite::wal`).
//! The REPL is the `ferrite` binary, `src/main.rs`.

use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ferrite::header::HEADER_LEN;
use ferrite::log::fragment::frame_payload;
use ferrite::manifest::Change::{AddWal, NextFileNumber};
use ferrite::manifest::{Edit, Manifest};
use ferrite::record::{Op, Record};
use ferrite::wal::Wal;
use ferrite::{Engine, Error, HeaderError, MAX_KEY_LEN, MAX_VALUE_LEN, RealStorage, Storage};

// ---------------------------------------------------------------------------
// Helpers

/// The log's file name (the first WAL generation, since C3-3), the manifest's, and the lock's.
const WAL: &str = "000001.wal";
const MANIFEST: &str = "MANIFEST";
const LOCK: &str = "LOCK";

/// The REPL, built by Cargo from `src/main.rs`.
const BIN: &str = env!("CARGO_BIN_EXE_ferrite");

/// How long to wait for the REPL's next line before failing.
const LINE_TIMEOUT: Duration = Duration::from_secs(20);

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c1-4-{}-{n}", std::process::id()));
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

    /// The directory's file names, sorted.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// The WAL file's bytes, read straight from the file system.
    fn bytes(&self) -> Vec<u8> {
        fs::read(self.path().join(WAL)).unwrap()
    }

    /// Replaces the WAL file with `bytes`: a crash state, built by hand. Since C3-3, a
    /// database is its manifest, so this writes one naming the WAL if there isn't one.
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

    /// The records in the WAL, read with C1-3's `Wal::open`.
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

fn assert_locked(e: Error) {
    assert!(
        matches!(&e, Error::Io(io) if io.kind() == io::ErrorKind::WouldBlock),
        "expected Err(Error::Io(_)) with kind WouldBlock, got {e:?}"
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

/// `record`'s frames as they'd be appended to `image`, cut after `keep` bytes: a torn append.
fn torn(image: &[u8], record: &Record, keep: usize) -> Vec<u8> {
    let framed = frame_payload(image.len() as u64, &record.encode().unwrap());
    assert!(keep < framed.len());
    [image, &framed[..keep]].concat()
}

/// A value of `len` letters, so it fits on a REPL line.
fn letters(seed: usize, len: usize) -> Vec<u8> {
    (0..len).map(|j| b'a' + ((seed + j) % 26) as u8).collect()
}

fn injected() -> io::Error {
    io::Error::other("injected by the test")
}

/// `RealStorage`, except that a test can make the next `sync` fail, even after the engine
/// owns the storage: the switch is shared.
struct FailingStorage {
    inner: RealStorage,
    fail_sync: Rc<Cell<bool>>,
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
        self.inner.truncate(file, len)
    }
    fn sync(&mut self, file: &File) -> io::Result<()> {
        if self.fail_sync.replace(false) {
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

/// Runs the REPL on `dir` with `input` as its whole stdin, and waits for it to exit.
fn repl(dir: &Path, input: &[u8]) -> Output {
    let mut child = Command::new(BIN)
        .arg(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A write error only means the REPL exited early; its output shows why.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

fn stdout_lines(output: &Output) -> Vec<String> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

/// A REPL running as a child process, to be killed. A thread feeds it `input` and then keeps
/// its stdin open, so it never sees the end of its input; another thread collects its lines.
struct Session {
    child: Child,
    lines: mpsc::Receiver<String>,
    writer: JoinHandle<ChildStdin>,
}

impl Session {
    fn start(dir: &Path, input: Vec<u8>) -> Session {
        let mut child = Command::new(BIN)
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let writer = thread::spawn(move || {
            // A write error only means the child is gone: it was killed.
            let _ = stdin.write_all(&input);
            let _ = stdin.flush();
            stdin
        });
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Session {
            child,
            lines,
            writer,
        }
    }

    /// The REPL's next line.
    fn next_line(&self) -> String {
        self.lines.recv_timeout(LINE_TIMEOUT).unwrap_or_else(|_| {
            panic!(
                "no line from the REPL within {LINE_TIMEOUT:?}: does it flush each line as soon \
                 as it prints it?"
            )
        })
    }

    /// Kills the child with SIGKILL, and returns the lines it printed that weren't read yet.
    fn kill(mut self) -> Vec<String> {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        // The reader thread stops at the end of the child's stdout, so this ends.
        let rest = self.lines.iter().collect();
        drop(self.writer.join().unwrap());
        rest
    }
}

// ---------------------------------------------------------------------------
// R1. The lock

#[test]
fn r1_a_second_open_of_the_same_directory_fails() {
    let dir = TempDir::new();
    let first = open(&dir);
    assert_locked(open_err(&dir));
    drop(first);
}

#[test]
fn r1_a_locked_directory_is_not_touched() {
    let dir = TempDir::new();
    let mut holder = dir.storage();
    holder.lock().unwrap();

    // An empty directory: open must not create the WAL.
    assert_locked(open_err(&dir));
    assert_eq!(dir.files(), [LOCK]);

    // A torn tail: open must not cut it.
    let a = put(1, b"a", b"1");
    let bytes = torn(&image(std::slice::from_ref(&a)), &put(2, b"b", b"2"), 10);
    dir.write(&bytes);
    assert_locked(open_err(&dir));
    assert_eq!(dir.bytes(), bytes);
}

#[test]
fn r1_close_releases_the_lock() {
    let dir = TempDir::new();
    open(&dir).close().unwrap();
    open(&dir).close().unwrap();
}

#[test]
fn r1_dropping_the_engine_releases_the_lock_too() {
    // Dropping without `close` is a crash, as far as the log is concerned, and the OS frees the
    // lock with the file handle.
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    drop(engine);
    let engine = open(&dir);
    engine.close().unwrap();
    assert_eq!(dir.records(), [put(1, b"a", b"1")]);
}

// ---------------------------------------------------------------------------
// R2. The log

#[test]
fn r2_open_creates_a_missing_wal() {
    let dir = TempDir::new();
    open(&dir).close().unwrap();
    assert_eq!(dir.files(), [WAL, LOCK, MANIFEST]);
    assert_eq!(dir.bytes(), wal_header());
}

#[test]
fn r2_open_keeps_an_existing_wal() {
    let dir = TempDir::new();
    let records = [put(1, b"a", b"1"), put(2, b"b", b"2"), put(3, b"c", b"3")];
    dir.write(&image(&records));
    open(&dir).close().unwrap();
    assert_eq!(dir.bytes(), image(&records));
}

#[test]
fn r2_a_torn_header_is_replaced() {
    // A crash during `create` can leave fewer than 6 bytes. No record can be behind them:
    // `create` syncs the header before it returns, and nothing is appended before that.
    // Since C3-3 this can only be the first WAL of a database whose creation crashed, before
    // its manifest was renamed into place: so there's no manifest here.
    for start in [&b""[..], b"F", b"FWA", b"FWAL", b"FWAL\x01"] {
        let dir = TempDir::new();
        fs::write(dir.path().join(WAL), start).unwrap();
        let mut engine = open(&dir);
        assert_eq!(
            dir.bytes(),
            wal_header(),
            "after open, starting from {start:?}"
        );
        engine.put(b"a", b"1").unwrap();
        engine.close().unwrap();
        assert_eq!(
            dir.records(),
            [put(1, b"a", b"1")],
            "starting from {start:?}"
        );
    }
}

#[test]
fn r2_other_header_errors_leave_the_file_alone() {
    let rest = &image(&[put(1, b"a", b"1")])[HEADER_LEN..];
    let cases = [
        (b"FMAN\x01\x00", HeaderError::BadMagic),
        (b"junk!!", HeaderError::BadMagic),
        (b"FWAL\x02\x00", HeaderError::UnsupportedVersion(2)),
    ];
    for (header, expected) in cases {
        let dir = TempDir::new();
        let bytes = [&header[..], rest].concat();
        dir.write(&bytes);
        match open_err(&dir) {
            Error::Header(e) => assert_eq!(e, expected),
            other => panic!("expected Err(Error::Header({expected:?})), got {other:?}"),
        }
        assert_eq!(dir.bytes(), bytes, "header {header:?}");
    }
}

#[test]
fn r2_mid_log_corruption_leaves_the_file_alone() {
    // Damage hides the rest of its block (C1-3), so the valid record after it sits in block 1:
    // `b` crosses into block 1, and `c` follows it there.
    let dir = TempDir::new();
    let records = [
        put(1, b"a", b"1"),
        put(2, b"b", &letters(0, 40_000)),
        put(3, b"c", b"3"),
    ];
    let mut bytes = image(&records);
    bytes[HEADER_LEN] ^= 0xFF; // `a`'s checksum
    dir.write(&bytes);
    assert!(matches!(open_err(&dir), Error::Corruption(_)));
    assert_eq!(dir.bytes(), bytes);
}

#[test]
fn r2_a_torn_tail_is_cut_on_open() {
    let dir = TempDir::new();
    let kept = [put(1, b"a", b"1"), put(2, b"b", b"2")];
    dir.write(&torn(&image(&kept), &put(3, b"c", b"3"), 12));
    let mut engine = open(&dir);
    assert_eq!(dir.bytes(), image(&kept));
    engine.put(b"d", b"4").unwrap();
    engine.close().unwrap();
    assert_eq!(
        dir.records(),
        [kept[0].clone(), kept[1].clone(), put(3, b"d", b"4")]
    );
}

// ---------------------------------------------------------------------------
// R3. Sequence numbers

#[test]
fn r3_the_first_put_is_sequence_1() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    engine.put(b"b", b"2").unwrap();
    engine.put(b"a", b"3").unwrap();
    engine.close().unwrap();
    assert_eq!(
        dir.records(),
        [put(1, b"a", b"1"), put(2, b"b", b"2"), put(3, b"a", b"3")]
    );
}

#[test]
fn r3_the_sequence_continues_after_the_last_recovered_record() {
    // Gaps are allowed, so the next number comes from the last record, not from a count.
    let dir = TempDir::new();
    let records = [put(7, b"a", b"1"), put(9, b"b", b"2"), put(41, b"c", b"3")];
    dir.write(&image(&records));
    let mut engine = open(&dir);
    engine.put(b"d", b"4").unwrap();
    engine.close().unwrap();
    assert_eq!(dir.records().last(), Some(&put(42, b"d", b"4")));
}

#[test]
fn r3_a_rejected_put_uses_no_sequence_number() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    engine.put(b"a", b"1").unwrap();
    assert!(engine.put(&vec![b'k'; MAX_KEY_LEN + 1], b"v").is_err());
    assert!(engine.put(b"k", &vec![b'v'; MAX_VALUE_LEN + 1]).is_err());
    engine.put(b"b", b"2").unwrap();
    engine.close().unwrap();
    assert_eq!(dir.records(), [put(1, b"a", b"1"), put(2, b"b", b"2")]);
}

#[test]
fn r3_after_an_unknown_outcome_the_sequence_follows_what_recovery_kept() {
    let dir = TempDir::new();
    let fail_sync = Rc::new(Cell::new(false));
    let storage = FailingStorage {
        inner: dir.storage(),
        fail_sync: Rc::clone(&fail_sync),
    };
    let mut engine = Engine::open(storage).unwrap();
    engine.put(b"a", b"1").unwrap();
    fail_sync.set(true);
    assert!(matches!(
        engine.put(b"b", b"2"),
        Err(Error::OutcomeUnknown(_))
    ));
    assert!(matches!(engine.put(b"c", b"3"), Err(Error::Poisoned)));
    drop(engine);

    // `b` was cut back, so recovery doesn't find it, and its number is free again.
    let mut engine = open(&dir);
    engine.put(b"d", b"4").unwrap();
    engine.close().unwrap();
    assert_eq!(dir.records(), [put(1, b"a", b"1"), put(2, b"d", b"4")]);
}

// ---------------------------------------------------------------------------
// R4. Putting

#[test]
fn r4_each_put_is_one_record_at_the_logs_end() {
    let dir = TempDir::new();
    let values = [
        letters(0, 10),
        letters(1, 40_000),
        letters(2, 1),
        letters(3, MAX_VALUE_LEN),
        letters(4, 5),
    ];
    let mut engine = open(&dir);
    for (i, value) in values.iter().enumerate() {
        engine.put(format!("key{i}").as_bytes(), value).unwrap();
    }
    engine.close().unwrap();
    let expected: Vec<Record> = values
        .iter()
        .enumerate()
        .map(|(i, value)| put(i as u64 + 1, format!("key{i}").as_bytes(), value))
        .collect();
    assert_eq!(dir.bytes(), image(&expected));
}

#[test]
fn r4_put_errors_come_back_as_they_are_and_write_nothing() {
    let dir = TempDir::new();
    let mut engine = open(&dir);
    match engine.put(&vec![b'k'; MAX_KEY_LEN + 1], b"v") {
        Err(Error::KeyTooLarge(n)) => assert_eq!(n, MAX_KEY_LEN + 1),
        other => panic!("expected Err(Error::KeyTooLarge(_)), got {other:?}"),
    }
    match engine.put(b"k", &vec![b'v'; MAX_VALUE_LEN + 1]) {
        Err(Error::ValueTooLarge(n)) => assert_eq!(n, MAX_VALUE_LEN + 1),
        other => panic!("expected Err(Error::ValueTooLarge(_)), got {other:?}"),
    }
    engine.close().unwrap();
    assert_eq!(dir.bytes(), wal_header());
}

// ---------------------------------------------------------------------------
// R5. The REPL

#[test]
fn r5_the_repl_acknowledges_each_put() {
    let dir = TempDir::new();
    let output = repl(dir.path(), b"put a 1\nput b 2\nput a 3\nquit\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout_lines(&output), ["ok", "ok", "ok"]);
    assert_eq!(
        dir.records(),
        [put(1, b"a", b"1"), put(2, b"b", b"2"), put(3, b"a", b"3")]
    );
}

#[test]
fn r5_quit_or_the_end_of_input_ends_the_session() {
    let dir = TempDir::new();
    let output = repl(dir.path(), b"put a 1\nquit\nput b 2\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout_lines(&output), ["ok"]);

    // No `quit`: the end of the input ends it too. The lock was released, or this couldn't open.
    let output = repl(dir.path(), b"put c 3\n");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(stdout_lines(&output), ["ok"]);
    assert_eq!(dir.records(), [put(1, b"a", b"1"), put(2, b"c", b"3")]);
}

#[test]
fn r5_a_bad_line_gets_an_error_and_the_session_goes_on() {
    let dir = TempDir::new();
    let output = repl(
        dir.path(),
        b"hello\nput onlykey\nput a b c\nPUT a 1\nput a 1\n",
    );
    assert!(output.status.success(), "{output:?}");
    let lines = stdout_lines(&output);
    assert_eq!(lines.len(), 5, "one line per command: {lines:?}");
    for line in &lines[..4] {
        assert!(line.starts_with("error: "), "{lines:?}");
    }
    assert_eq!(lines[4], "ok");
    assert_eq!(dir.records(), [put(1, b"a", b"1")]);
}

#[test]
fn r5_a_rejected_put_is_reported_and_the_session_goes_on() {
    let dir = TempDir::new();
    let key = "k".repeat(MAX_KEY_LEN + 1);
    let input = format!("put {key} v\nput a 1\n");
    let output = repl(dir.path(), input.as_bytes());
    assert!(output.status.success(), "{output:?}");
    let lines = stdout_lines(&output);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("error: "), "{lines:?}");
    assert_eq!(lines[1], "ok");
    assert_eq!(dir.records(), [put(1, b"a", b"1")]);
}

#[test]
fn r5_the_repl_refuses_to_start_without_a_usable_directory() {
    // No argument.
    let output = Command::new(BIN).stdin(Stdio::null()).output().unwrap();
    assert!(!output.status.success(), "no argument: {output:?}");
    assert!(output.stdout.is_empty(), "no argument: {output:?}");

    // A directory that doesn't exist is an error, and isn't created.
    let dir = TempDir::new();
    let missing = dir.path().join("missing");
    let output = repl(&missing, b"put a 1\n");
    assert!(!output.status.success(), "missing directory: {output:?}");
    assert!(output.stdout.is_empty(), "missing directory: {output:?}");
    assert!(!output.stderr.is_empty(), "say why on stderr: {output:?}");
    assert!(!missing.exists());

    // A directory locked by another engine.
    let engine = open(&dir);
    let output = repl(dir.path(), b"put a 1\n");
    assert!(!output.status.success(), "locked directory: {output:?}");
    assert!(output.stdout.is_empty(), "locked directory: {output:?}");
    assert!(!output.stderr.is_empty(), "say why on stderr: {output:?}");
    engine.close().unwrap();
    assert_eq!(dir.bytes(), wal_header());
}

// ---------------------------------------------------------------------------
// R6. The crash harness

#[test]
fn r6_the_lock_dies_with_the_process() {
    let dir = TempDir::new();
    let session = Session::start(dir.path(), b"put a 1\n".to_vec());
    assert_eq!(session.next_line(), "ok");

    // The REPL is alive, waiting for more input, and holds the lock.
    assert_locked(open_err(&dir));

    assert_eq!(session.kill(), Vec::<String>::new());
    open(&dir).close().unwrap();
    assert_eq!(dir.records(), [put(1, b"a", b"1")]);
}

#[test]
fn r6_kill_9_never_loses_an_acknowledged_put() {
    // Each round starts the REPL on the same directory and streams puts into it. After a random
    // number of acknowledgments, the test kills it with SIGKILL, collects every `ok` it printed
    // before it died, and reopens the directory.
    const ROUNDS: usize = 6;
    const PUTS: usize = 1000;

    let dir = TempDir::new();
    let mut rng = Rng(0x00C1_4C0F_FEE5);
    let mut log: Vec<Record> = Vec::new();
    for round in 0..ROUNDS {
        let puts: Vec<(Vec<u8>, Vec<u8>)> = (0..PUTS)
            .map(|i| {
                // Mostly small, sometimes large enough to cross a block boundary.
                let len = match rng.below(8) {
                    0 => 1 + rng.below(40_000),
                    _ => 1 + rng.below(100),
                };
                (format!("r{round}k{i}").into_bytes(), letters(i, len))
            })
            .collect();
        let input: Vec<u8> = puts
            .iter()
            .flat_map(|(key, value)| [&b"put "[..], key, b" ", value, b"\n"].concat())
            .collect();

        let session = Session::start(dir.path(), input);
        let target = 1 + rng.below(20);
        for _ in 0..target {
            assert_eq!(session.next_line(), "ok", "round {round}");
        }
        let rest = session.kill();
        assert!(
            rest.iter().all(|line| line == "ok"),
            "round {round}: {rest:?}"
        );
        let acknowledged = target + rest.len();

        // Reopening through the engine is what cuts a torn tail.
        open(&dir).close().unwrap();
        let records = dir.records();
        let kept = &records[log.len()..];
        // Every acknowledged put is there. At most one more: the put that was in flight, which a
        // process crash may leave whole (its bytes were in the kernel's page cache).
        assert!(
            kept.len() == acknowledged || kept.len() == acknowledged + 1,
            "round {round}: {acknowledged} puts acknowledged, but {} in the log",
            kept.len()
        );
        for (i, record) in kept.iter().enumerate() {
            let (key, value) = &puts[i];
            let sequence = (log.len() + i + 1) as u64;
            assert_eq!(*record, put(sequence, key, value), "round {round}, put {i}");
        }
        log = records;
        assert_eq!(
            dir.bytes(),
            image(&log),
            "round {round}: the log isn't byte for byte what one clean writer would leave"
        );
    }
}
