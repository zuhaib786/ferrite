//! `SimulatedStorage`: the `Storage` trait over a disk in memory that can lose power.
//!
//! Files and names are kept apart, as on a real disk: `names` maps a name to an inode number, and
//! `inodes` maps the number to the bytes. Both exist twice, as calls see them now and as a power
//! loss would find them, with the list of changes in between. A sync applies that whole list to
//! the durable copy. A power loss applies part of it, chosen by the disk's `Rng`.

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
    /// Raised by every power loss.
    boot: u64,
    locked: bool,
    /// Never used twice, so a name used again is another file.
    next_inode: u64,
    // `BTreeMap`s, because their order decides which file gets which random number (R6).
    inodes: BTreeMap<u64, Inode>,
    names: BTreeMap<String, u64>,
    durable_names: BTreeMap<String, u64>,
    unsynced_names: Vec<NameChange>,
}

#[derive(Default)]
struct Inode {
    /// What reads see.
    cached: Vec<u8>,
    /// What the last sync left.
    durable: Vec<u8>,
    /// The writes between the two, in order.
    unsynced: Vec<Write>,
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
    fn change_name(&mut self, change: NameChange) {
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
        disk.boot += 1;
        disk.locked = false;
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
        }
    }
}

impl SimulatedStorage {
    /// Runs `f` on the disk, unless the power has gone since this storage was made.
    fn with<T>(&self, f: impl FnOnce(&mut Disk) -> io::Result<T>) -> io::Result<T> {
        let mut disk = self.disk.0.borrow_mut();
        if disk.boot != self.boot {
            return Err(io::Error::other("the power went out"));
        }
        f(&mut disk)
    }
}

impl Storage for SimulatedStorage {
    type File = SimulatedFile;

    fn create(&mut self, name: &str) -> io::Result<SimulatedFile> {
        check_name(name)?;
        self.with(|disk| {
            if disk.names.contains_key(name) {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            let inode = disk.create(name);
            Ok(SimulatedFile { inode })
        })
    }

    fn open(&mut self, name: &str) -> io::Result<SimulatedFile> {
        check_name(name)?;
        self.with(|disk| disk.lookup(name).map(|inode| SimulatedFile { inode }))
    }

    fn read_at(&self, file: &SimulatedFile, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.with(|disk| {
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
        })
    }

    fn append(&mut self, file: &mut SimulatedFile, data: &[u8]) -> io::Result<()> {
        self.with(|disk| {
            let inode = disk.inode(file);
            let write = Write::Append {
                offset: inode.cached.len() as u64,
                data: data.to_vec(),
            };
            write.apply(&mut inode.cached);
            inode.unsynced.push(write);
            Ok(())
        })
    }

    fn size(&self, file: &SimulatedFile) -> io::Result<u64> {
        self.with(|disk| Ok(disk.inode(file).cached.len() as u64))
    }

    fn truncate(&mut self, file: &mut SimulatedFile, len: u64) -> io::Result<()> {
        self.with(|disk| {
            let inode = disk.inode(file);
            let write = Write::Truncate(len);
            write.apply(&mut inode.cached);
            inode.unsynced.push(write);
            Ok(())
        })
    }

    fn sync(&mut self, file: &SimulatedFile) -> io::Result<()> {
        self.with(|disk| {
            let inode = disk.inode(file);
            for write in std::mem::take(&mut inode.unsynced) {
                write.apply(&mut inode.durable);
            }
            Ok(())
        })
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        check_name(from)?;
        check_name(to)?;
        self.with(|disk| {
            let inode = disk.lookup(from)?;
            disk.change_name(NameChange::Rename {
                from: from.to_string(),
                to: to.to_string(),
                inode,
            });
            Ok(())
        })
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        check_name(name)?;
        self.with(|disk| {
            disk.lookup(name)?;
            disk.change_name(NameChange::Remove {
                name: name.to_string(),
            });
            Ok(())
        })
    }

    fn list(&self) -> io::Result<Vec<String>> {
        self.with(|disk| Ok(disk.names.keys().cloned().collect()))
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        self.with(|disk| {
            disk.durable_names = disk.names.clone();
            disk.unsynced_names.clear();
            Ok(())
        })
    }

    fn lock(&mut self) -> io::Result<()> {
        self.with(|disk| {
            if !disk.names.contains_key(LOCK) {
                disk.create(LOCK);
            }
            if disk.locked {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            disk.locked = true;
            Ok(())
        })?;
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
