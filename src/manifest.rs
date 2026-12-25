use crate::{Storage, error::Error, header::FileKind, log::Log};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct TableInfo {
    pub min_sequence: u64,
    pub max_sequence: u64,
}
const LAST_SEQ_TAG: u8 = 1;
const NEXT_FILE_NUMBER_TAG: u8 = 2;
const ADD_WAL_TAG: u8 = 3;
const REMOVE_WAL_TAG: u8 = 4;
const ADD_TABLE_TAG: u8 = 5;
const REMOVE_TABLE_TAG: u8 = 6;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Change {
    LastSequence(u64),
    NextFileNumber(u64),
    AddWal(u64),
    RemoveWal(u64),
    AddTable(u64, TableInfo),
    RemoveTable(u64),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edit(pub Vec<Change>);

impl Edit {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 * self.0.len());
        for change in &self.0 {
            match *change {
                Change::LastSequence(n) => put(&mut out, LAST_SEQ_TAG, &[n]),
                Change::NextFileNumber(n) => put(&mut out, NEXT_FILE_NUMBER_TAG, &[n]),
                Change::AddWal(n) => put(&mut out, ADD_WAL_TAG, &[n]),
                Change::RemoveWal(n) => put(&mut out, REMOVE_WAL_TAG, &[n]),
                Change::AddTable(
                    n,
                    TableInfo {
                        min_sequence,
                        max_sequence,
                    },
                ) => put(&mut out, ADD_TABLE_TAG, &[n, min_sequence, max_sequence]),
                Change::RemoveTable(n) => put(&mut out, REMOVE_TABLE_TAG, &[n]),
            }
        }
        out
    }

    pub fn decode(mut bytes: &[u8]) -> Option<Self> {
        let mut changes = Vec::with_capacity(bytes.len() / 9);
        while let Some((&tag, rest)) = bytes.split_first() {
            bytes = rest;
            changes.push(match tag {
                LAST_SEQ_TAG => Change::LastSequence(take_u64(&mut bytes)?),
                NEXT_FILE_NUMBER_TAG => Change::NextFileNumber(take_u64(&mut bytes)?),
                ADD_WAL_TAG => Change::AddWal(take_u64(&mut bytes)?),
                REMOVE_WAL_TAG => Change::RemoveWal(take_u64(&mut bytes)?),
                // Struct fields are evaluated in the order written: the number, then min, then max.
                ADD_TABLE_TAG => Change::AddTable(
                    take_u64(&mut bytes)?,
                    TableInfo {
                        min_sequence: take_u64(&mut bytes)?,
                        max_sequence: take_u64(&mut bytes)?,
                    },
                ),
                REMOVE_TABLE_TAG => Change::RemoveTable(take_u64(&mut bytes)?),
                // 0, or 7 and up: a tag `encode` never writes.
                _ => return None,
            });
        }
        Some(Edit(changes))
    }
}

/// A change's bytes: its tag, then each field as a little-endian u64.
fn put(out: &mut Vec<u8>, tag: u8, fields: &[u64]) {
    out.push(tag);
    for field in fields {
        out.extend_from_slice(&field.to_le_bytes());
    }
}

/// Takes one little-endian u64 off the front of `bytes`, or `None` if fewer than 8 are left.
fn take_u64(bytes: &mut &[u8]) -> Option<u64> {
    let (n, rest) = bytes.split_first_chunk::<8>()?;
    *bytes = rest;
    Some(u64::from_le_bytes(*n))
}

#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct FileSet {
    pub last_sequence: u64,
    pub next_file_number: u64,
    pub wals: BTreeSet<u64>,
    pub tables: BTreeMap<u64, TableInfo>,
}
impl FileSet {
    pub fn apply(&mut self, changes: &Edit) -> Result<(), Error> {
        let mut next = self.clone();
        next.apply_in_place(changes)?;
        *self = next;
        Ok(())
    }
    fn apply_in_place(&mut self, Edit(changes): &Edit) -> Result<(), Error> {
        for change in changes {
            match change {
                Change::LastSequence(seq) => {
                    if *seq < self.last_sequence {
                        return Err(Error::Corruption("sequence numbers handed out again"));
                    }
                    self.last_sequence = *seq;
                }
                Change::NextFileNumber(file_num) => {
                    if *file_num < self.next_file_number {
                        return Err(Error::Corruption("file numbers handed out again"));
                    }
                    self.next_file_number = *file_num;
                }
                Change::AddWal(file_num) => {
                    if self.is_live(file_num) {
                        return Err(Error::Corruption(
                            "AddWal: the number already names a live file",
                        ));
                    }
                    self.wals.insert(*file_num);
                }
                Change::AddTable(file_num, info) => {
                    if self.is_live(file_num) {
                        return Err(Error::Corruption(
                            "AddTable: the number already names a live file",
                        ));
                    }
                    if info.min_sequence == 0 {
                        return Err(Error::Corruption("AddTable: a range holding sequence 0"));
                    }
                    if info.min_sequence > info.max_sequence {
                        return Err(Error::Corruption("AddTable: an empty range"));
                    }
                    self.tables.insert(*file_num, *info);
                }
                Change::RemoveWal(file_num) => {
                    if !self.wals.contains(file_num) {
                        return Err(Error::Corruption("RemoveWal: no live WAL has that number"));
                    }
                    self.wals.remove(file_num);
                }
                Change::RemoveTable(file_num) => {
                    if !self.tables.contains_key(file_num) {
                        return Err(Error::Corruption(
                            "RemoveTable: no live table has that number",
                        ));
                    }
                    self.tables.remove(file_num);
                }
            }
        }

        self.check_wals()?;
        self.check_tables()?;
        Ok(())
    }

    fn check_wals(&self) -> Result<(), Error> {
        for &number in &self.wals {
            if number >= self.next_file_number {
                return Err(Error::Corruption(
                    "a live WAL's number was never handed out",
                ));
            }
        }
        Ok(())
    }
    fn check_tables(&self) -> Result<(), Error> {
        for &number in self.tables.keys() {
            if number >= self.next_file_number {
                return Err(Error::Corruption(
                    "a live table's number was never handed out",
                ));
            }
        }
        for table_info in self.tables.values() {
            if table_info.max_sequence > self.last_sequence {
                return Err(Error::Corruption(
                    "a table holds a sequence past last_sequence",
                ));
            }
        }
        self.check_overlap()
    }
    /// Sorted by `min_sequence`, each range must end before the next one starts. The sort is
    /// needed: `tables` is in number order, and numbers don't follow sequences (a compaction's
    /// output takes the next number but holds the oldest sequences).
    fn check_overlap(&self) -> Result<(), Error> {
        let mut ranges: Vec<TableInfo> = self.tables.values().copied().collect();
        ranges.sort_by_key(|r| r.min_sequence);
        if ranges
            .windows(2)
            .any(|w| w[0].max_sequence >= w[1].min_sequence)
        {
            return Err(Error::Corruption("ranges overlap between tables"));
        }
        Ok(())
    }

    fn is_live(&self, n: &u64) -> bool {
        self.tables.contains_key(n) || self.wals.contains(n)
    }
}

pub struct Manifest<S: Storage> {
    log: Log<S>,
    file_set: FileSet,
}

impl<S: Storage> Manifest<S> {
    pub fn create(storage: &mut S, name: &str) -> Result<Manifest<S>, Error> {
        let log = Log::create(storage, name, FileKind::Manifest)?;
        Ok(Manifest {
            log,
            file_set: FileSet::default(),
        })
    }
    pub fn open(storage: &mut S, name: &str) -> Result<Manifest<S>, Error> {
        let mut file_set = FileSet::default();
        let decode = |payload: &[u8]| {
            Edit::decode(payload)
                .map(|edit| file_set.apply(&edit))
                .transpose()
        };
        let (log, _) = Log::open(storage, name, FileKind::Manifest, decode)?;
        Ok(Self { log, file_set })
    }
    pub fn append(&mut self, storage: &mut S, edit: &Edit) -> Result<(), Error> {
        if self.log.is_poisoned() {
            return Err(Error::Poisoned);
        }
        let mut next = self.file_set.clone();
        next.apply(edit)
            .unwrap_or_else(|e| panic!("an edit that doesn't apply: {e}"));
        self.log.append(storage, &edit.encode())?;
        self.file_set = next;
        Ok(())
    }
    pub fn state(&self) -> &FileSet {
        &self.file_set
    }
}
