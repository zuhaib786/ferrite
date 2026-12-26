//! The simulator: random work on a disk that fails, checked against what the caller was told.
//!
//! One run is a number of *lives*. In each, a process opens the database, checks it, reads and
//! writes for a while, and ends: it closes, or it dies during some call, or the power goes. Calls can
//! fail too. Everything random comes from one seed, so a seed that fails always fails the same way.

use std::any::Any;
use std::collections::BTreeMap;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::crc::crc32c;
use crate::rng::Rng;
use crate::storage::{Faults, SimulatedDisk, SimulatedStorage, Storage};
use crate::{Engine, Error, Options};

const KEYS: u64 = 12;

/// A bug to put into the engine on purpose, to see that the simulator finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bug {
    /// Writes are acknowledged before the log is synced.
    NoWalSync,
    /// The manifest names a table that was never synced.
    NoTableSync,
    /// Files are created, renamed and removed without a sync of the directory.
    NoDirSync,
}

impl Bug {
    pub const ALL: [(&'static str, Bug); 3] = [
        ("no-wal-sync", Bug::NoWalSync),
        ("no-table-sync", Bug::NoTableSync),
        ("no-dir-sync", Bug::NoDirSync),
    ];
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Config {
    pub bug: Option<Bug>,
    /// ferrite removes a record whose sync failed. If that fails too, or if the sync that failed was
    /// recovery's own, the record stays readable, and only the cache has it. ferrite can't survive a
    /// reopen then, and the README says so. So the power goes first, unless this is set.
    pub trust_the_cache: bool,
}

/// What a run did. The counters show that the runs reach what they're meant to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub lives: u64,
    /// Writes that returned `Ok`.
    pub acknowledged: u64,
    /// Writes that returned `OutcomeUnknown`, and what the next `open` found of them.
    pub unknown: u64,
    pub unknown_kept: u64,
    pub unknown_lost: u64,
    /// Calls that failed, or that the process died in.
    pub faults: u64,
    pub power_losses: u64,
    /// The trace's checksum. Two runs of one seed have the same one.
    pub digest: u32,
    pub trace: Vec<String>,
}

/// A run that broke the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub seed: u64,
    pub what: String,
    /// Every call up to the failure.
    pub trace: Vec<String>,
}

/// Runs one seed.
pub fn run(seed: u64, config: Config) -> Result<Report, Failure> {
    let mut rng = Rng::new(seed);
    let mut run = Run {
        disk: SimulatedDisk::new(rng.next_u64()),
        options: Options {
            memtable_limit: [100, 600, 5_000, 100_000][rng.below(4) as usize],
            compact_at: 2 + rng.below(3) as usize,
        },
        rng,
        config,
        model: Model::new(),
        in_flight: None,
        writes: 0,
        boot: 0,
        report: Report::default(),
    };
    // A panic is a finding too, and worth a trace. The run is over either way, so nothing sees what
    // the panic left half done.
    let result = catch_unwind(AssertUnwindSafe(|| run.lives()))
        .unwrap_or_else(|panic| Err(format!("panicked: {}", message(&*panic))));
    let trace = run.disk.take_trace();
    match result {
        Ok(()) => Ok(Report {
            faults: run.disk.faults_hit(),
            digest: crc32c(trace.join("\n").as_bytes()),
            trace,
            ..run.report
        }),
        Err(what) => Err(Failure { seed, what, trace }),
    }
}

fn message(panic: &(dyn Any + Send)) -> &str {
    let owned = panic.downcast_ref::<String>().map(String::as_str);
    owned
        .or(panic.downcast_ref::<&str>().copied())
        .unwrap_or("with something that isn't a string")
}

/// Every key's value, as far as the caller was told.
type Model = BTreeMap<u64, Vec<u8>>;

/// A key's new value, or `None` for a delete.
type Write = (u64, Option<Vec<u8>>);

struct Run {
    disk: SimulatedDisk,
    rng: Rng,
    options: Options,
    config: Config,
    model: Model,
    /// The write whose outcome nobody was told. There's never more than one: the engine refuses
    /// every write after it, until the next `open` settles it.
    in_flight: Option<Write>,
    /// How many values have been made, so that no two are equal.
    writes: u64,
    /// The disk's `boot` when this life began. Once they differ, the process is dead.
    boot: u64,
    report: Report,
}

impl Run {
    fn lives(&mut self) -> Result<(), String> {
        for life in 1..=3 + self.rng.below(8) {
            self.disk.note(format!("== life {life}"));
            self.report.lives += 1;
            let faults = Faults {
                fail_one_in: [0, 0, 20, 100, 400][self.rng.below(5) as usize],
                die_at: match self.rng.below(4) {
                    0 => None,
                    1 => Some(1 + self.rng.below(30)),
                    _ => Some(1 + self.rng.below(400)),
                },
            };
            self.disk.set_faults(faults);
            let engine = self.open()?;
            let opened = engine.is_some();
            if let Some(engine) = engine {
                self.work(engine)?;
            }
            self.end_life(opened);
        }
        // Whatever happened, a healthy disk opens, and holds what the caller was told.
        self.disk.note("== the last life, on a healthy disk");
        self.disk.set_faults(Faults::default());
        self.power_loss();
        match self.open()? {
            Some(engine) => engine.close().map_err(|e| format!("close failed: {e}")),
            None => unreachable!("an open that fails without a fault is a failure"),
        }
    }

    /// Opens the database and compares it with the model. `None` if a fault stopped it.
    fn open(&mut self) -> Result<Option<Engine<Buggy>>, String> {
        self.boot = self.disk.boot();
        let hit = self.disk.faults_hit();
        let storage = Buggy {
            inner: self.disk.storage(),
            bug: self.config.bug,
        };
        match Engine::open_with(storage, self.options) {
            Ok(engine) => {
                self.disk.note("open: ok");
                // The checks aren't part of the run: nothing goes wrong during them.
                let faults = self.disk.set_faults(Faults::default());
                self.check(&engine)?;
                self.disk.set_faults(faults);
                Ok(Some(engine))
            }
            Err(e) => {
                self.disk.note(format!("open: {e}"));
                self.excuse("open", &e, hit)?;
                Ok(None)
            }
        }
    }

    /// An error is only right if a call failed since `hit`, or if the process is dead: then every call
    /// fails. Corruption never is: every fault here is one ferrite promises to survive.
    fn excuse(&self, what: &str, e: &Error, hit: u64) -> Result<(), String> {
        match e {
            Error::Corruption(_) | Error::Header(_) => Err(format!("{what} found damage: {e}")),
            _ if self.disk.faults_hit() == hit && self.disk.boot() == self.boot => {
                Err(format!("{what} failed, and no call had: {e}"))
            }
            _ => Ok(()),
        }
    }

    /// The database holds what the caller was told, or that plus the write in flight. Whichever it is
    /// becomes what the caller was told: a later `open` can't change its mind.
    fn check(&mut self, engine: &Engine<Buggy>) -> Result<(), String> {
        let mut found = Model::new();
        for key in 0..KEYS {
            match engine.get(name(key).as_bytes()) {
                Ok(Some(value)) => _ = found.insert(key, value),
                Ok(None) => {}
                Err(e) => return Err(format!("get {} after open: {e}", name(key))),
            }
        }
        if let Some(write) = self.in_flight.take() {
            let mut with_it = self.model.clone();
            apply(&mut with_it, write);
            if found == with_it {
                self.report.unknown_kept += 1;
                self.model = with_it;
                return Ok(());
            }
            self.report.unknown_lost += 1;
        }
        for key in 0..KEYS {
            let (found, told) = (found.get(&key), self.model.get(&key));
            if found != told {
                return Err(format!(
                    "after open, {} is {}, and the caller was told {}",
                    name(key),
                    show(found),
                    show(told)
                ));
            }
        }
        Ok(())
    }

    fn work(&mut self, mut engine: Engine<Buggy>) -> Result<(), String> {
        let mut broken = false;
        for _ in 0..1 + self.rng.below(80) {
            let hit = self.disk.faults_hit();
            let key = self.rng.below(KEYS);
            match self.rng.below(20) {
                0..=4 => match engine.get(name(key).as_bytes()) {
                    Ok(value) if value.as_ref() == self.model.get(&key) => {}
                    Ok(value) => {
                        return Err(format!(
                            "get {} returned {}, and the caller was told {}",
                            name(key),
                            show(value.as_ref()),
                            show(self.model.get(&key))
                        ));
                    }
                    Err(e) => self.excuse("get", &e, hit)?,
                },
                5 => match (engine.compact(), broken) {
                    (Ok(()), false) | (Err(Error::Poisoned), true) => {}
                    (Err(e), false) => {
                        self.disk.note(format!("compact: {e}"));
                        self.excuse("compact", &e, hit)?;
                        broken = true;
                    }
                    (result, true) => return Err(format!("compact after an error: {result:?}")),
                },
                n => {
                    let value = (n > 8).then(|| self.value());
                    let what = match &value {
                        Some(value) => format!("put {} {}", name(key), show(Some(value))),
                        None => format!("delete {}", name(key)),
                    };
                    let result = match &value {
                        Some(value) => engine.put(name(key).as_bytes(), value),
                        None => engine.delete(name(key).as_bytes()),
                    };
                    let told = result
                        .as_ref()
                        .map_or_else(Error::to_string, |()| "ok".into());
                    self.disk.note(format!("{what}: {told}"));
                    match (result, broken) {
                        (Err(Error::Poisoned), true) => {}
                        (result, true) => {
                            return Err(format!("{what} after an error: {result:?}"));
                        }
                        (Ok(()), false) => {
                            apply(&mut self.model, (key, value));
                            self.report.acknowledged += 1;
                        }
                        (Err(e), false) => {
                            self.excuse(&what, &e, hit)?;
                            // Any other error means the write was never made.
                            if matches!(e, Error::OutcomeUnknown(_)) {
                                self.in_flight = Some((key, value));
                                self.report.unknown += 1;
                            }
                            broken = true;
                        }
                    }
                }
            }
            if broken && self.rng.below(3) == 0 {
                break;
            }
        }
        // `close` does nothing that dropping the engine doesn't.
        engine.close().map_err(|e| format!("close failed: {e}"))
    }

    /// The process is gone. Half the time, so is the power, and always in the gap that
    /// `trust_the_cache` describes. One failed sync while the database is open isn't in it: that's
    /// what the truncate is for.
    fn end_life(&mut self, opened: bool) {
        let unwritten = self.disk.unwritten();
        let in_the_gap = unwritten.iter().any(|name| !name.ends_with(".sst"))
            && (!opened || self.disk.fault_since_failed_sync());
        if self.rng.below(2) == 0 || (in_the_gap && !self.config.trust_the_cache) {
            self.power_loss();
        }
    }

    fn power_loss(&mut self) {
        self.disk.power_loss();
        self.report.power_losses += 1;
    }

    /// Mostly small, some longer than a sector, and a few longer than a log block. Each one starts
    /// with its number, and none holds a zero, so a lost sector can't look like a value.
    fn value(&mut self) -> Vec<u8> {
        self.writes += 1;
        let len = match self.rng.below(60) {
            0 => 33_000 + self.rng.below(8_000),
            1..=8 => 400 + self.rng.below(1_600),
            _ => self.rng.below(60),
        };
        let mut value = format!("#{}.", self.writes).into_bytes();
        value.extend((0..len).map(|_| b'a' + self.rng.below(26) as u8));
        value
    }
}

fn apply(model: &mut Model, (key, value): Write) {
    match value {
        Some(value) => _ = model.insert(key, value),
        None => _ = model.remove(&key),
    }
}

fn name(key: u64) -> String {
    format!("k{key}")
}

/// A value's number and length: `#17 (64 bytes)`.
fn show(value: Option<&Vec<u8>>) -> String {
    let Some(value) = value else {
        return "nothing".to_string();
    };
    let number = value.split(|b| *b == b'.').next().unwrap_or_default();
    let number = String::from_utf8_lossy(&number[..number.len().min(12)]);
    format!("{number} ({} bytes)", value.len())
}

/// The simulated disk, used by an engine with one bug: some syncs are never made.
struct Buggy {
    inner: SimulatedStorage,
    bug: Option<Bug>,
}

struct BuggyFile {
    inner: <SimulatedStorage as Storage>::File,
    skips_sync: bool,
}

impl Buggy {
    fn wrap(&self, name: &str, inner: <SimulatedStorage as Storage>::File) -> BuggyFile {
        let skips_sync = match self.bug {
            Some(Bug::NoWalSync) => name.ends_with(".wal"),
            Some(Bug::NoTableSync) => name.ends_with(".sst"),
            Some(Bug::NoDirSync) | None => false,
        };
        BuggyFile { inner, skips_sync }
    }
}

impl Storage for Buggy {
    type File = BuggyFile;

    fn create(&mut self, name: &str) -> io::Result<BuggyFile> {
        let file = self.inner.create(name)?;
        Ok(self.wrap(name, file))
    }
    fn open(&mut self, name: &str) -> io::Result<BuggyFile> {
        let file = self.inner.open(name)?;
        Ok(self.wrap(name, file))
    }
    fn read_at(&self, file: &BuggyFile, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_at(&file.inner, offset, buf)
    }
    fn append(&mut self, file: &mut BuggyFile, data: &[u8]) -> io::Result<()> {
        self.inner.append(&mut file.inner, data)
    }
    fn size(&self, file: &BuggyFile) -> io::Result<u64> {
        self.inner.size(&file.inner)
    }
    fn truncate(&mut self, file: &mut BuggyFile, len: u64) -> io::Result<()> {
        self.inner.truncate(&mut file.inner, len)
    }
    fn sync(&mut self, file: &BuggyFile) -> io::Result<()> {
        if file.skips_sync {
            return Ok(());
        }
        self.inner.sync(&file.inner)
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
        if self.bug == Some(Bug::NoDirSync) {
            return Ok(());
        }
        self.inner.sync_dir()
    }
    fn lock(&mut self) -> io::Result<()> {
        self.inner.lock()
    }
}
