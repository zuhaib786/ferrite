//! C2-2: C2's demo. The REPL's `get` and `del`, and a `kill -9` harness with overwrites and
//! deletes.
//!
//! Spec: `exercises/c2-2.md`. Run with `cargo test --test c2_2`.
//! The REPL is the `ferrite` binary, `src/main.rs`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use ferrite::record::{Op, Record};
use ferrite::wal::Wal;
use ferrite::{Engine, MAX_KEY_LEN, RealStorage};

// ---------------------------------------------------------------------------
// Helpers

/// The log's file name: the first WAL generation (C3-3). Nothing here fills a memtable, so
/// it stays the only one.
const WAL: &str = "000001.wal";

/// The REPL, built by Cargo from `src/main.rs`.
const BIN: &str = env!("CARGO_BIN_EXE_ferrite");

/// How long to wait for the REPL's next line before failing.
const LINE_TIMEOUT: Duration = Duration::from_secs(20);

/// What `get` prints for a key with no value.
const NOT_FOUND: &str = "(not found)";

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

/// A fresh, empty directory, removed when dropped. Each test gets its own.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> TempDir {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ferrite-c2-2-{}-{n}", std::process::id()));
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

/// A value of `len` letters, so it fits on a REPL line.
fn letters(seed: usize, len: usize) -> String {
    (0..len)
        .map(|j| char::from(b'a' + ((seed + j) % 26) as u8))
        .collect()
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

/// The REPL's stdout as lines, after checking that it exited cleanly.
fn lines(output: &Output) -> Vec<String> {
    assert!(output.status.success(), "the REPL failed: {output:?}");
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

/// One REPL command, as the harness generates it.
#[derive(Clone, Debug)]
enum Cmd {
    Put(String, String),
    Get(String),
    Del(String),
}

impl Cmd {
    fn line(&self) -> String {
        match self {
            Cmd::Put(key, value) => format!("put {key} {value}\n"),
            Cmd::Get(key) => format!("get {key}\n"),
            Cmd::Del(key) => format!("del {key}\n"),
        }
    }
}

/// What the caller was told: every key's value, after the acknowledged writes. A deleted key
/// is simply absent.
type Model = BTreeMap<String, String>;

/// Applies a write to the model, and returns the operation the log should hold for it. A `get`
/// changes nothing.
fn apply(model: &mut Model, cmd: &Cmd) -> Option<Op> {
    match cmd {
        Cmd::Put(key, value) => {
            model.insert(key.clone(), value.clone());
            Some(Op::Put {
                key: key.clone().into_bytes(),
                value: value.clone().into_bytes(),
            })
        }
        Cmd::Del(key) => {
            model.remove(key);
            Some(Op::Delete {
                key: key.clone().into_bytes(),
            })
        }
        Cmd::Get(_) => None,
    }
}

/// What `get key` must print, given `model`.
fn expected_get(model: &Model, key: &str) -> String {
    model
        .get(key)
        .cloned()
        .unwrap_or_else(|| NOT_FOUND.to_string())
}

// ---------------------------------------------------------------------------
// R1. The REPL's `get` and `del`

#[test]
fn r1_get_prints_the_value_or_not_found() {
    let dir = TempDir::new();
    let output = repl(
        dir.path(),
        b"get a\nput a 1\nget a\nget b\nput a 2\nget a\nget A\n",
    );
    assert_eq!(
        lines(&output),
        [
            "(not found)",
            "ok",
            "1",
            "(not found)",
            "ok",
            "2",
            "(not found)"
        ]
    );
    assert_eq!(dir.records(), [put(1, b"a", b"1"), put(2, b"a", b"2")]);
}

#[test]
fn r1_del_prints_ok_and_hides_the_key() {
    let dir = TempDir::new();
    let output = repl(
        dir.path(),
        b"put a 1\nput b 2\ndel a\nget a\nget b\ndel ghost\nget ghost\nput a 3\nget a\n",
    );
    assert_eq!(
        lines(&output),
        [
            "ok",
            "ok",
            "ok",
            "(not found)",
            "2",
            "ok",
            "(not found)",
            "ok",
            "3"
        ]
    );
    // Every `del` is a record, also of a key that was never written.
    assert_eq!(
        dir.records(),
        [
            put(1, b"a", b"1"),
            put(2, b"b", b"2"),
            del(3, b"a"),
            del(4, b"ghost"),
            put(5, b"a", b"3")
        ]
    );
}

#[test]
fn r1_a_bad_get_or_del_gets_an_error_and_the_session_goes_on() {
    let dir = TempDir::new();
    let output = repl(
        dir.path(),
        b"get\nget a b\ndel\ndel a b\nGET a\nDel a\nput a 1\nget a\n",
    );
    let lines = lines(&output);
    assert_eq!(lines.len(), 8, "one line per command: {lines:?}");
    for line in &lines[..6] {
        assert!(line.starts_with("error: "), "{lines:?}");
    }
    assert_eq!(lines[6..], ["ok", "1"]);
    assert_eq!(dir.records(), [put(1, b"a", b"1")]);
}

#[test]
fn r1_an_oversized_key_is_not_found_and_cant_be_deleted() {
    let dir = TempDir::new();
    let long = "k".repeat(MAX_KEY_LEN + 1);
    let input = format!("get {long}\ndel {long}\nput a 1\n");
    let lines = lines(&repl(dir.path(), input.as_bytes()));
    assert_eq!(lines.len(), 3, "one line per command: {lines:?}");
    assert_eq!(
        lines[0], NOT_FOUND,
        "no such key can exist, so it isn't an error"
    );
    assert!(lines[1].starts_with("error: "), "{lines:?}");
    assert_eq!(lines[2], "ok", "the session goes on");
    assert_eq!(
        dir.records(),
        [put(1, b"a", b"1")],
        "a rejected del writes nothing"
    );
}

#[test]
fn r1_a_value_that_isnt_utf8_is_printed_lossily() {
    // The REPL can only write UTF-8, but another client of the engine can write any bytes.
    let dir = TempDir::new();
    let mut engine = Engine::open(dir.storage()).unwrap();
    engine.put(b"k", b"a\xffb").unwrap();
    engine.close().unwrap();
    assert_eq!(lines(&repl(dir.path(), b"get k\n")), ["a\u{FFFD}b"]);
}

#[test]
fn r1_a_session_reads_what_the_last_one_wrote() {
    let dir = TempDir::new();
    let first = repl(
        dir.path(),
        b"put a 1\nput b 2\nput c 3\ndel a\nput b 4\nquit\n",
    );
    assert_eq!(lines(&first), ["ok"; 5]);
    let second = repl(dir.path(), b"get a\nget b\nget c\n");
    assert_eq!(lines(&second), ["(not found)", "4", "3"]);
}

// ---------------------------------------------------------------------------
// R2. The crash demo

#[test]
fn r2_kill_9_keeps_every_acknowledged_put_and_delete() {
    const ROUNDS: usize = 6;
    const KEYS: usize = 16;
    let dir = TempDir::new();
    let mut rng = Rng(0x00C2_2DE1_E7E5);
    let key = |i: usize| format!("k{i}");

    // What the caller was told so far, and the operations the log must hold, in order.
    let mut model = Model::new();
    let mut ops: Vec<Op> = Vec::new();

    for round in 0..ROUNDS {
        // Puts, overwrites, deletes and reads over a few keys, so every kind hits every key.
        let cmds: Vec<Cmd> = (0..2000)
            .map(|i| {
                let k = key(rng.below(KEYS));
                match rng.below(20) {
                    0..9 => {
                        // One value in ten is big enough to cross a block boundary.
                        let len = if rng.below(10) == 0 {
                            40_000
                        } else {
                            1 + rng.below(50)
                        };
                        Cmd::Put(k, letters(round * 7919 + i, len))
                    }
                    9..15 => Cmd::Del(k),
                    _ => Cmd::Get(k),
                }
            })
            .collect();
        let input: Vec<u8> = cmds
            .iter()
            .flat_map(|cmd| cmd.line().into_bytes())
            .collect();

        // Read a random number of answers, kill the REPL, and collect what it printed before
        // it died.
        let session = Session::start(dir.path(), input);
        let target = 1 + rng.below(60);
        let mut answers: Vec<String> = (0..target).map(|_| session.next_line()).collect();
        answers.extend(session.kill());

        // Every answer is right for the commands acknowledged before it: a write says `ok`,
        // and a read sees every write before it.
        for (i, (cmd, answer)) in cmds.iter().zip(&answers).enumerate() {
            let want = match cmd {
                Cmd::Get(k) => expected_get(&model, k),
                Cmd::Put(..) | Cmd::Del(_) => "ok".to_string(),
            };
            assert!(
                *answer == want,
                "round {round}, command {i} ({cmd:?}): the REPL printed {:?}, expected {:?}",
                &answer[..answer.len().min(60)],
                &want[..want.len().min(60)],
            );
            ops.extend(apply(&mut model, cmd));
        }

        // The command after the last answer was in flight when the kill landed. If it's a
        // write, the log may or may not hold it; anything else is lost or invented data.
        let mut with_it = model.clone();
        let in_flight = apply(&mut with_it, &cmds[answers.len()]);

        let engine = Engine::open(dir.storage()).unwrap();
        let state = |m: &Model| {
            (0..KEYS + 1).all(|i| {
                engine.get(key(i).as_bytes()).unwrap()
                    == m.get(&key(i)).map(|v| v.clone().into_bytes())
            })
        };
        if state(&model) {
            // The in-flight write didn't make it, or there was none, or it changed nothing a read
            // can see: deleting a key that isn't there. Only the log can tell.
            if dir.records().len() > ops.len() {
                ops.extend(in_flight);
            }
        } else if in_flight.is_some() && state(&with_it) {
            model = with_it;
            ops.extend(in_flight);
        } else {
            for i in 0..KEYS {
                let got = engine.get(key(i).as_bytes()).unwrap();
                let got = got.map(|v| String::from_utf8_lossy(&v[..v.len().min(60)]).into_owned());
                eprintln!(
                    "k{i}: got {got:?}, told {:?}",
                    model.get(&key(i)).map(|v| &v[..v.len().min(60)])
                );
            }
            panic!(
                "round {round}: after the kill, the engine's state is neither what the caller was \
                 told nor that plus the in-flight write ({:?})",
                cmds[answers.len()]
            );
        }
        drop(engine);

        // The log holds exactly those operations, numbered 1, 2, 3, ... across every crash.
        let records = dir.records();
        let found: Vec<(u64, &Op)> = records.iter().map(|r| (r.sequence, &r.op)).collect();
        let wanted: Vec<(u64, &Op)> = ops
            .iter()
            .enumerate()
            .map(|(i, op)| (i as u64 + 1, op))
            .collect();
        assert!(
            found == wanted,
            "round {round}: the log isn't the acknowledged writes in order"
        );
    }

    // The demo's last step: a fresh REPL reads every key, and says what the caller was told.
    let input: String = (0..KEYS + 1).map(|i| format!("get {}\n", key(i))).collect();
    let answers = lines(&repl(dir.path(), input.as_bytes()));
    let wanted: Vec<String> = (0..KEYS + 1)
        .map(|i| expected_get(&model, &key(i)))
        .collect();
    assert!(
        answers == wanted,
        "after the crashes, the REPL's reads don't match what was acknowledged"
    );
}
