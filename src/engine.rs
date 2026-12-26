use std::cmp::Reverse;
use std::collections::BTreeSet;

use crate::error::Error;
use crate::header::HEADER_LEN;
use crate::manifest::{Change, Edit, Manifest, TableInfo};
use crate::memtable::{Entry, Memtable};
use crate::merge::merge;
use crate::options::Options;
use crate::record::{Op, Record};
use crate::storage::Storage;
use crate::table::{Table, write_table};
use crate::wal::Wal;

const MANIFEST_TMP: &str = "MANIFEST.tmp";
const MANIFEST: &str = "MANIFEST";

pub struct Engine<S: Storage> {
    storage: S,
    manifest: Manifest<S>,
    wal: Wal<S>,
    memtable: Memtable,
    /// The sequence number of the last write, or 0 if there has been none. The log can be empty
    /// while this isn't 0: a flush starts a new one.
    last_sequence: u64,
    options: Options,
    tables: Vec<(TableInfo, Table<S>)>,
    poisoned: bool,
}

impl<S: Storage> Engine<S> {
    pub fn open(storage: S) -> Result<Engine<S>, Error> {
        Self::open_with(storage, Options::default())
    }

    pub fn open_with(mut storage: S, options: Options) -> Result<Engine<S>, Error> {
        storage.lock()?;
        let mut files = storage.list()?;
        if !files.iter().any(|file| file == MANIFEST) {
            Self::create(&mut storage, &files)?;
            // The old listing may name debris that `create` removed.
            files = storage.list()?;
        }
        // Load the manifest file
        let manifest = Manifest::open(&mut storage, MANIFEST)?;
        // Load the tables and sort them.
        let mut tables = vec![];
        for (table_num, table_info) in &manifest.state().tables {
            tables.push((
                *table_info,
                Table::open(&mut storage, &table_name(*table_num))?,
            ));
        }
        tables.sort_by_key(|(info, _)| Reverse(info.max_sequence));

        let wals = &manifest.state().wals;
        // assert only one active wal
        if wals.len() != 1 {
            return Err(Error::Corruption("Number of active wals != 1"));
        }
        let Some(wal_num) = wals.iter().next() else {
            unreachable!("already checked that wals.len == 1");
        };
        // Load the wal
        let (wal, records) = Wal::open(&mut storage, &wal_name(*wal_num))?;
        let last_sequence = u64::max(
            manifest.state().last_sequence,
            records.last().map_or(0, |record| record.sequence),
        );
        let memtable = Memtable::from_records(records);
        // clear the files the manifest does not name, and make the names durable
        clear_files(&mut storage, &manifest, &files)?;

        Ok(Self {
            storage,
            manifest,
            wal,
            last_sequence,
            memtable,
            options,
            tables,
            poisoned: false,
        })
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        Ok(match self.memtable.get(key) {
            Some(Entry::Value { value, .. }) => Some(value.clone()),
            Some(Entry::Tombstone { .. }) => None,
            None => return self.search_in_tables(key),
        })
    }

    fn search_in_tables(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        for (_, table) in &self.tables {
            match table.get(&self.storage, key)? {
                None => continue,
                Some(Entry::Value { value, .. }) => return Ok(Some(value)),
                Some(Entry::Tombstone { .. }) => return Ok(None),
            }
        }
        Ok(None)
    }

    pub fn compact(&mut self) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.merge_tables().inspect_err(|_| self.poisoned = true)
    }
    fn merge_tables(&mut self) -> Result<(), Error> {
        let n = self.manifest.state().next_file_number;
        let (Some((newest, _)), Some((oldest, _))) = (self.tables.first(), self.tables.last())
        else {
            return Ok(()); // no tables, nothing to compact
        };
        let range = TableInfo {
            min_sequence: oldest.min_sequence,
            max_sequence: newest.max_sequence,
        };
        // Merge every table
        let old: Vec<u64> = self.manifest.state().tables.keys().copied().collect();
        let sources: Vec<_> = self
            .tables
            .iter()
            .map(|(_, table)| table.iter(&self.storage))
            .collect();
        // A tombstone may be dropped only when the compaction includes every older table that
        // could hold its key: otherwise the older value comes back. This one includes every
        // table, so all of them can go. A partial compaction couldn't do this.
        let entries = merge(sources)
            .filter(|entry| match entry {
                Err(_) => true,
                Ok((_, entry)) => {
                    matches!(entry, Entry::Value { .. })
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut tables = Vec::new();
        let mut changes = vec![];
        if !entries.is_empty() {
            let name = table_name(n);
            // write table
            write_table(
                &mut self.storage,
                &name,
                entries.iter().map(|(key, entry)| (key.as_slice(), entry)),
            )?;
            self.storage.sync_dir()?;
            // open the table
            tables.push((range, Table::open(&mut self.storage, &name)?));
            changes = vec![Change::NextFileNumber(n + 1), Change::AddTable(n, range)]
        }
        // Create the list of changes to be appended to the manifest
        changes.append(&mut old.iter().map(|n| Change::RemoveTable(*n)).collect());
        // append to manifest
        self.manifest
            .append(&mut self.storage, &Edit(changes))
            .map_err(unknown_as_io)?;
        for n in old {
            _ = self.storage.remove(&table_name(n));
        }
        _ = self.storage.sync_dir();
        self.tables = tables;
        Ok(())
    }
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        self.write(Op::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        })
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<(), Error> {
        self.write(Op::Delete { key: key.to_vec() })
    }

    pub fn close(self) -> Result<(), Error> {
        // Nothing to do yet: every acknowledged write was synced before it returned.
        // Dropping `self` drops the storage, which releases the lock.
        Ok(())
    }

    /// Flushes the memtable if it's full, and compacts if that flush left enough tables. Then
    /// appends `op` as the next record, and applies it to the memtable. Nothing after the append
    /// can fail.
    fn write(&mut self, op: Op) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let record = Record {
            sequence: self.last_sequence + 1,
            op,
        };
        // Refuses an oversized key or value here, before the flush, and before `append` could
        // return the same error and poison the engine.
        record.encode()?;
        if !self.memtable.is_empty() && self.memtable.size() >= self.options.memtable_limit {
            self.flush().inspect_err(|_| self.poisoned = true)?;
            if self.tables.len() >= self.options.compact_at {
                self.compact()?;
            }
        }
        self.wal
            .append(&mut self.storage, &record)
            .inspect_err(|_| self.poisoned = true)?;
        self.last_sequence = record.sequence;
        self.memtable.apply(record);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Error> {
        let storage = &mut self.storage;
        let n = self.manifest.state().next_file_number;
        // Step 1: Create the wal
        let wal = Wal::create(storage, &wal_name(n))?;
        // Step 2: Write the table
        let table_file = table_name(n + 1);
        write_table(storage, &table_file, self.memtable.iter())?;
        storage.sync_dir()?;
        // Step 3: Table::open: Surface the open errors before any changes to manifest are made
        let table = Table::open(storage, &table_file)?;
        // Step 4: Commit: [NextFileNumber(n + 2), AddWal(n), RemoveWal(old), AddTable(n + 1, range), LastSequence(last)]
        let Some(old) = self.manifest.state().wals.last().cloned() else {
            unreachable!("Exactly one wal in manifest");
        };
        let min_sequence = self
            .memtable
            .iter()
            .map(|(_, entry)| entry.sequence())
            .min()
            .expect("Empty memtable cannot be flushed");
        let max_sequence: u64 = self.last_sequence;
        let range = TableInfo {
            min_sequence,
            max_sequence,
        };
        self.manifest
            .append(
                storage,
                &Edit(vec![
                    Change::NextFileNumber(n + 2),
                    Change::AddWal(n),
                    Change::RemoveWal(old),
                    Change::AddTable(n + 1, range),
                    Change::LastSequence(self.last_sequence),
                ]),
            )
            .map_err(unknown_as_io)?;
        // Step 5: Remove the wal and sync_dir. Ignore the results of boths operations
        let _ = storage.remove(&wal_name(old));
        let _ = storage.sync_dir();
        // Step 6: Set the new wal and empty memtable and insert table at the head
        self.wal = wal;
        self.memtable = Memtable::new();
        self.tables.insert(0, (range, table));
        Ok(())
    }
    fn create(storage: &mut S, files: &[String]) -> Result<(), Error> {
        let first_wal = wal_name(1);
        let mut files_to_remove = vec![];
        for file in files {
            if is_ferrite_file(file) {
                if file != MANIFEST_TMP && *file != first_wal {
                    return Err(Error::Corruption("ferrite files without a manifest"));
                }
                if *file == first_wal {
                    let wal = storage.open(file)?;
                    if storage.size(&wal)? > HEADER_LEN as u64 {
                        return Err(Error::Corruption("ferrite files without a manifest"));
                    }
                }
                files_to_remove.push(file);
            }
        }
        for file in files_to_remove {
            storage.remove(file)?;
        }
        // wal create
        Wal::create(storage, &first_wal)?;
        let mut manifest = Manifest::create(storage, MANIFEST_TMP)?;
        manifest
            .append(
                storage,
                &Edit(vec![Change::NextFileNumber(2), Change::AddWal(1)]),
            )
            .map_err(unknown_as_io)?;
        storage.rename(MANIFEST_TMP, MANIFEST)?;
        storage.sync_dir()?;
        Ok(())
    }
}

/// The one place a WAL's file name is made.
fn wal_name(number: u64) -> String {
    format!("{number:06}.wal")
}

/// The one place a table's file name is made.
fn table_name(number: u64) -> String {
    format!("{number:06}.sst")
}

/// Whether `name` is one ferrite makes that can be left over: a WAL, a table, or a manifest
/// being created.
fn is_ferrite_file(name: &str) -> bool {
    name == MANIFEST_TMP
        || is_numbered(name, ".wal", wal_name)
        || is_numbered(name, ".sst", table_name)
}

/// Whether `name` is exactly what `name_of` makes for the number it parses to. The comparison
/// rejects `7.wal` and `+00007.wal`, which parse to 7 too.
fn is_numbered(name: &str, suffix: &str, name_of: fn(u64) -> String) -> bool {
    name.strip_suffix(suffix)
        .and_then(|stem| stem.parse().ok())
        .is_some_and(|number| name == name_of(number))
}

/// A failed manifest append leaves the edit's outcome unknown, but not the caller's: no write
/// was made, and no database was opened. So the caller gets `Io`.
fn unknown_as_io(error: Error) -> Error {
    match error {
        Error::OutcomeUnknown(e) => Error::Io(e),
        e => e,
    }
}

fn clear_files<S: Storage>(
    storage: &mut S,
    manifest: &Manifest<S>,
    files: &[String],
) -> Result<(), Error> {
    let mut manifest_files = BTreeSet::<String>::new();
    for num in &manifest.state().wals {
        manifest_files.insert(wal_name(*num));
    }
    for num in manifest.state().tables.keys() {
        manifest_files.insert(table_name(*num));
    }
    for file in files {
        if is_ferrite_file(file) && !manifest_files.contains(file) {
            storage.remove(file)?;
        }
    }
    // Even if nothing was removed. The process that created this database may have died between the
    // rename that commits it and the sync that makes the rename durable. This open found the manifest
    // all the same, and is about to acknowledge writes to a log that only the manifest names.
    // Found by the simulator (exercises/c4-2.md): the sync used to depend on having removed something.
    storage.sync_dir()?;
    Ok(())
}
