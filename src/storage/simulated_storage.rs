//! `SimulatedStorage`: the `Storage` trait over a disk in memory that can lose power.
//!
//! Files and names are kept apart, as on a real disk: `names` maps a name to an inode number, and
//! `inodes` maps the number to the bytes. Both exist twice, as calls see them now and as a power
//! loss would find them, with the list of changes in between. A sync applies that whole list to
//! the durable copy. A power loss applies part of it, chosen by the disk's `Rng`.
//!
//! Calls can also fail, and the process can die in the middle of one: see [`Faults`]. Every call goes
//! through [`SimulatedStorage::call_with_fate`], which decides that, and writes the trace.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::rc::Rc;

use super::{Storage, check_name};
use crate::rng::Rng;

/// What a disk writes in one go. Counted from the start of the file.
const SECTOR: u64 = 512;
const LOCK: &str = "LOCK";

/// The hardware: it outlives every process that uses it. A clone is the same disk, not a copy.
#[derive(Clone)]
pub struct SimulatedDisk(Rc<RefCell<Disk>>);

/// What goes wrong, besides power losses. The default is nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Faults {
    /// One call in this many returns an error. 0: none does.
    pub fail_one_in: u64,
    /// The process dies during this call, counted from 1. The call may have happened or not, and
    /// every later one fails. The disk keeps its power: what was written is still readable.
    pub die_at: Option<u64>,
}

/// How a call ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fate {
    Done,
    Failed,
    Died,
}

/// One process using the disk, from when it's made until the next power loss.
pub struct SimulatedStorage {
    disk: SimulatedDisk,
    /// The disk's `boot` when this was made. Once they differ, every call fails.
    boot: u64,
    holds_lock: bool,
}

/// An open file. It holds the inode number and not the name, so it still works after the name is
/// removed or given to another file.
pub struct SimulatedFile {
    inode: u64,
}

struct Disk {
    rng: Rng,
    /// Raised whenever the process ends: by a power loss, or by dying during a call.
    boot: u64,
    locked: bool,
    /// Never used twice, so a name used again is another file.
    next_inode: u64,
    // `BTreeMap`s, because their order decides which file gets which random number (R6).
    inodes: BTreeMap<u64, Inode>,
    names: BTreeMap<String, u64>,
    durable_names: BTreeMap<String, u64>,
    unsynced_names: Vec<NameChange>,
    faults: Faults,
    /// How many calls have failed or died so far.
    faults_hit: u64,
    /// What `faults_hit` was when a sync last failed.
    last_failed_sync: u64,
    trace: Vec<String>,
}

#[derive(Default)]
struct Inode {
    /// What reads see.
    cached: Vec<u8>,
    /// What the last sync left.
    durable: Vec<u8>,
    /// The writes between the two, in order.
    unsynced: Vec<Write>,
    /// Where the bytes start that a failed sync gave up on: reads still see them, and no later sync
    /// writes them. A truncate that cuts them off clears this.
    unwritten: Option<u64>,
    /// The file's last name, for the trace.
    name: String,
}

enum Write {
    /// `offset` was the file's length at the time. The data lands there even if a truncate before it
    /// was lost.
    Append {
        offset: u64,
        data: Vec<u8>,
    },
    Truncate(u64),
}

enum NameChange {
    Create {
        name: String,
        inode: u64,
    },
    Rename {
        from: String,
        to: String,
        inode: u64,
    },
    Remove {
        name: String,
    },
}

impl NameChange {
    fn apply(&self, names: &mut BTreeMap<String, u64>) {
        match self {
            NameChange::Create { name, inode } => {
                names.insert(name.clone(), *inode);
            }
            NameChange::Rename { from, to, inode } => {
                names.remove(from);
                names.insert(to.clone(), *inode);
            }
            NameChange::Remove { name } => {
                names.remove(name);
            }
        }
    }
}

/// Writes `data` at `offset`, filling any gap before it with zeros.
fn write_at(bytes: &mut Vec<u8>, offset: u64, data: &[u8]) {
    let start = offset as usize;
    let end = start + data.len();
    if bytes.len() < end {
        bytes.resize(end, 0);
    }
    bytes[start..end].copy_from_slice(data);
}

impl Write {
    fn apply(&self, bytes: &mut Vec<u8>) {
        match self {
            Write::Append { offset, data } => write_at(bytes, *offset, data),
            Write::Truncate(len) => bytes.resize(*len as usize, 0),
        }
    }

    /// Applies what a power loss leaves of this write (R3). "All" and "nothing" have their own
    /// chance: with only a coin per sector, a long append would never be found whole.
    fn apply_some(&self, bytes: &mut Vec<u8>, rng: &mut Rng) {
        match (self, rng.below(4)) {
            (_, 0) => self.apply(bytes),
            (_, 1) => {}
            (Write::Truncate(_), n) => {
                if n == 2 {
                    self.apply(bytes);
                }
            }
            (Write::Append { offset, data }, _) => {
                let mut at = *offset;
                let mut rest = data.as_slice();
                while !rest.is_empty() {
                    let room = (SECTOR - at % SECTOR) as usize;
                    let (piece, after) = rest.split_at(room.min(rest.len()));
                    match rng.below(4) {
                        0 => write_at(bytes, at, piece),
                        1 => {
                            let kept = rng.below(piece.len() as u64) as usize;
                            if kept > 0 {
                                write_at(bytes, at, &piece[..kept]);
                            }
                        }
                        2 => {
                            // The file got longer, and the bytes never arrived.
                            let end = at as usize + piece.len();
                            bytes.resize(bytes.len().max(end), 0);
                        }
                        _ => {}
                    }
                    at += piece.len() as u64;
                    rest = after;
                }
            }
        }
    }
}

impl Disk {
    fn next_fate(&mut self) -> Fate {
        if let Some(calls) = &mut self.faults.die_at {
            *calls -= 1;
            if *calls == 0 {
                self.faults.die_at = None;
                self.faults_hit += 1;
                return Fate::Died;
            }
        }
        let one_in = self.faults.fail_one_in;
        if one_in > 0 && self.rng.below(one_in) == 0 {
            self.faults_hit += 1;
            return Fate::Failed;
        }
        Fate::Done
    }

    /// Every storage made before now is dead, and the lock is free.
    fn end_process(&mut self) {
        self.boot += 1;
        self.locked = false;
    }

    fn change_name(&mut self, change: NameChange) {
        if let NameChange::Create { name, inode }
        | NameChange::Rename {
            to: name, inode, ..
        } = &change
        {
            self.inodes
                .entry(*inode)
                .and_modify(|file| file.name.clone_from(name));
        }
        change.apply(&mut self.names);
        self.unsynced_names.push(change);
    }

    fn lookup(&self, name: &str) -> io::Result<u64> {
        self.names
            .get(name)
            .copied()
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn create(&mut self, name: &str) -> u64 {
        let inode = self.next_inode;
        self.next_inode += 1;
        self.inodes.insert(inode, Inode::default());
        self.change_name(NameChange::Create {
            name: name.to_string(),
            inode,
        });
        inode
    }

    fn inode(&mut self, file: &SimulatedFile) -> &mut Inode {
        self.inodes.get_mut(&file.inode).expect("an open file")
    }

    fn name_of(&self, file: &SimulatedFile) -> &str {
        &self.inodes[&file.inode].name
    }

    fn write(&mut self, file: &SimulatedFile, write: Write) {
        let inode = self.inode(file);
        write.apply(&mut inode.cached);
        if let Write::Truncate(len) = write {
            inode.unwritten = inode.unwritten.filter(|from| *from < len);
        }
        inode.unsynced.push(write);
    }

    fn append(&mut self, file: &SimulatedFile, data: &[u8]) {
        let offset = self.inode(file).cached.len() as u64;
        self.write(
            file,
            Write::Append {
                offset,
                data: data.to_vec(),
            },
        );
    }

    fn sync(&mut self, file: &SimulatedFile) {
        let inode = self.inode(file);
        for write in std::mem::take(&mut inode.unsynced) {
            write.apply(&mut inode.durable);
        }
    }

    /// A sync that fails the way ext4 and XFS fail it (Rebello et al.): some of the bytes may have
    /// reached the platter, and the cache marks all of them clean. Reads still see them, and no
    /// later sync writes them. A file's length goes through the journal, so truncates stay pending.
    fn sync_fails(&mut self, file: &SimulatedFile) {
        self.last_failed_sync = self.faults_hit;
        let inode = self.inodes.get_mut(&file.inode).expect("an open file");
        for write in std::mem::take(&mut inode.unsynced) {
            if let Write::Append { offset, .. } = write {
                write.apply_some(&mut inode.durable, &mut self.rng);
                inode.unwritten = Some(inode.unwritten.map_or(offset, |from| from.min(offset)));
            } else {
                inode.unsynced.push(write);
            }
        }
    }
}

impl SimulatedDisk {
    /// An empty disk. `seed` decides everything a power loss does.
    pub fn new(seed: u64) -> SimulatedDisk {
        SimulatedDisk(Rc::new(RefCell::new(Disk {
            rng: Rng::new(seed),
            boot: 0,
            locked: false,
            next_inode: 0,
            inodes: BTreeMap::new(),
            names: BTreeMap::new(),
            durable_names: BTreeMap::new(),
            unsynced_names: Vec::new(),
            faults: Faults::default(),
            faults_hit: 0,
            last_failed_sync: 0,
            trace: Vec::new(),
        })))
    }

    /// What one process sees of the disk, from now until the next power loss.
    pub fn storage(&self) -> SimulatedStorage {
        SimulatedStorage {
            disk: self.clone(),
            boot: self.0.borrow().boot,
            holds_lock: false,
        }
    }

    /// Cuts the power: every storage made before now is dead, the lock is free, and only part of what
    /// wasn't synced is left (R3, R4, R5).
    pub fn power_loss(&self) {
        let disk = &mut *self.0.borrow_mut();
        disk.end_process();
        disk.trace.push("-- power loss".to_string());
        for change in std::mem::take(&mut disk.unsynced_names) {
            if disk.rng.below(2) == 0 {
                change.apply(&mut disk.durable_names);
            }
        }
        disk.names = disk.durable_names.clone();
        for inode in disk.inodes.values_mut() {
            for write in std::mem::take(&mut inode.unsynced) {
                write.apply_some(&mut inode.durable, &mut disk.rng);
            }
            inode.cached = inode.durable.clone();
            inode.unwritten = None;
        }
    }

    /// Sets what goes wrong from now on, and returns what was set before.
    pub fn set_faults(&self, faults: Faults) -> Faults {
        std::mem::replace(&mut self.0.borrow_mut().faults, faults)
    }

    /// How many calls have failed or died so far. An error without a fault is a bug.
    pub fn faults_hit(&self) -> u64 {
        self.0.borrow().faults_hit
    }

    /// Raised whenever the process ends, by a power loss or by dying during a call.
    pub fn boot(&self) -> u64 {
        self.0.borrow().boot
    }

    /// Whether anything else has gone wrong since a sync last failed.
    pub fn fault_since_failed_sync(&self) -> bool {
        let disk = self.0.borrow();
        disk.faults_hit > disk.last_failed_sync
    }

    /// The files that still have a name and hold bytes only the cache has, because the sync that
    /// should have written them failed. Whoever reads them now may not find them after a power loss.
    pub fn unwritten(&self) -> Vec<String> {
        let disk = self.0.borrow();
        let names = disk.names.iter();
        names
            .filter(|(_, inode)| disk.inodes[inode].unwritten.is_some())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Adds a line to the trace.
    pub fn note(&self, line: impl Into<String>) {
        self.0.borrow_mut().trace.push(line.into());
    }

    /// Every call since the disk was made, or since the last `take_trace`, and how it ended.
    pub fn take_trace(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().trace)
    }
}

impl SimulatedStorage {
    /// The one way in. Decides how this call ends, lets `run` change the disk accordingly, and adds a
    /// line to the trace. `run`'s result only counts if the call is `Done`.
    fn call_with_fate<T>(
        &self,
        what: impl FnOnce(&Disk) -> String,
        run: impl FnOnce(&mut Disk, Fate) -> io::Result<T>,
    ) -> io::Result<T> {
        let disk = &mut *self.disk.0.borrow_mut();
        if disk.boot != self.boot {
            return Err(io::Error::other("the process is gone"));
        }
        let mut line = what(disk);
        let fate = disk.next_fate();
        let mut result = run(disk, fate);
        match fate {
            Fate::Done => {}
            Fate::Failed => result = Err(io::Error::other("simulated I/O error")),
            Fate::Died => {
                disk.end_process();
                result = Err(io::Error::other("the process died"));
            }
        }
        if let Err(e) = &result {
            line.push_str(&format!(": {e}"));
        }
        disk.trace.push(line);
        result
    }

    /// A call that either happens or doesn't. If it fails, it changed nothing. If the process dies
    /// during it, it may have happened.
    fn call<T>(
        &self,
        what: impl FnOnce(&Disk) -> String,
        run: impl FnOnce(&mut Disk) -> io::Result<T>,
    ) -> io::Result<T> {
        self.call_with_fate(what, |disk, fate| match fate {
            Fate::Done => run(disk),
            Fate::Died if disk.rng.below(2) == 0 => run(disk),
            Fate::Died | Fate::Failed => Err(io::ErrorKind::Other.into()),
        })
    }
}

impl Storage for SimulatedStorage {
    type File = SimulatedFile;

    fn create(&mut self, name: &str) -> io::Result<SimulatedFile> {
        check_name(name)?;
        self.call(
            |_| format!("create {name}"),
            |disk| {
                if disk.names.contains_key(name) {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                let inode = disk.create(name);
                Ok(SimulatedFile { inode })
            },
        )
    }

    fn open(&mut self, name: &str) -> io::Result<SimulatedFile> {
        check_name(name)?;
        self.call(
            |_| format!("open {name}"),
            |disk| disk.lookup(name).map(|inode| SimulatedFile { inode }),
        )
    }

    fn read_at(&self, file: &SimulatedFile, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let len = buf.len();
        self.call(
            |disk| format!("read {} at {offset}, {len} bytes", disk.name_of(file)),
            |disk| {
                if buf.is_empty() {
                    return Ok(());
                }
                let bytes = &disk.inode(file).cached;
                let found = bytes
                    .get(offset as usize..)
                    .and_then(|rest| rest.get(..buf.len()))
                    .ok_or(io::ErrorKind::UnexpectedEof)?;
                buf.copy_from_slice(found);
                Ok(())
            },
        )
    }

    /// If it fails, or the process dies during it, any first part of `data` can be in the file.
    fn append(&mut self, file: &mut SimulatedFile, data: &[u8]) -> io::Result<()> {
        self.call_with_fate(
            |disk| {
                let (name, end) = (disk.name_of(file), disk.inodes[&file.inode].cached.len());
                format!("append {name} at {end}, {} bytes", data.len())
            },
            |disk, fate| {
                let written = match fate {
                    Fate::Done => data.len(),
                    Fate::Failed | Fate::Died => disk.rng.below(data.len() as u64 + 1) as usize,
                };
                if written > 0 {
                    disk.append(file, &data[..written]);
                }
                Ok(())
            },
        )
    }

    fn size(&self, file: &SimulatedFile) -> io::Result<u64> {
        self.call(
            |disk| format!("size {}", disk.name_of(file)),
            |disk| Ok(disk.inode(file).cached.len() as u64),
        )
    }

    fn truncate(&mut self, file: &mut SimulatedFile, len: u64) -> io::Result<()> {
        self.call(
            |disk| format!("truncate {} to {len}", disk.name_of(file)),
            |disk| {
                disk.write(file, Write::Truncate(len));
                Ok(())
            },
        )
    }

    fn sync(&mut self, file: &SimulatedFile) -> io::Result<()> {
        self.call_with_fate(
            |disk| format!("sync {}", disk.name_of(file)),
            |disk, fate| {
                match fate {
                    Fate::Done => disk.sync(file),
                    Fate::Failed => disk.sync_fails(file),
                    // The kernel is still there: either it finished, or the writes stay pending.
                    Fate::Died if disk.rng.below(2) == 0 => disk.sync(file),
                    Fate::Died => {}
                }
                Ok(())
            },
        )
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        check_name(from)?;
        check_name(to)?;
        self.call(
            |_| format!("rename {from} to {to}"),
            |disk| {
                let inode = disk.lookup(from)?;
                disk.change_name(NameChange::Rename {
                    from: from.to_string(),
                    to: to.to_string(),
                    inode,
                });
                Ok(())
            },
        )
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        check_name(name)?;
        self.call(
            |_| format!("remove {name}"),
            |disk| {
                disk.lookup(name)?;
                disk.change_name(NameChange::Remove {
                    name: name.to_string(),
                });
                Ok(())
            },
        )
    }

    fn list(&self) -> io::Result<Vec<String>> {
        self.call(
            |_| "list".to_string(),
            |disk| Ok(disk.names.keys().cloned().collect()),
        )
    }

    /// If it fails, the changes stay pending, and a later one can still make them durable. A real
    /// journal that fails to commit takes the file system read-only, so no later sync succeeds
    /// without them.
    fn sync_dir(&mut self) -> io::Result<()> {
        self.call(
            |_| "sync the directory".to_string(),
            |disk| {
                disk.durable_names = disk.names.clone();
                disk.unsynced_names.clear();
                Ok(())
            },
        )
    }

    fn lock(&mut self) -> io::Result<()> {
        self.call(
            |_| "lock".to_string(),
            |disk| {
                if !disk.names.contains_key(LOCK) {
                    disk.create(LOCK);
                }
                if disk.locked {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                disk.locked = true;
                Ok(())
            },
        )?;
        self.holds_lock = true;
        Ok(())
    }
}

/// Releases the lock, but only this storage's own: after a power loss it may be somebody else's.
impl Drop for SimulatedStorage {
    fn drop(&mut self) {
        let mut disk = self.disk.0.borrow_mut();
        if self.holds_lock && disk.boot == self.boot {
            disk.locked = false;
        }
    }
}
