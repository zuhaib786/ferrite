use std::io;

use crate::error::{Error, HeaderError};
use crate::memtable::{Entry, Memtable};
use crate::record::{Op, Record};
use crate::storage::Storage;
use crate::wal::Wal;

const WAL: &str = "WAL";

pub struct Engine<S: Storage> {
    storage: S,
    wal: Wal<S>,
    memtable: Memtable,
    /// The sequence number of the last record in the log, or 0 if it has none.
    last_sequence: u64,
}

impl<S: Storage> Engine<S> {
    pub fn open(mut storage: S) -> Result<Engine<S>, Error> {
        storage.lock()?;
        let (wal, last_sequence, memtable) = match Wal::open(&mut storage, WAL) {
            Ok((wal, records)) => (
                wal,
                records.last().map_or(0, |record| record.sequence),
                Memtable::from_records(records),
            ),
            Err(Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                let wal = Wal::create(&mut storage, WAL)?;
                (wal, 0, Memtable::new())
            }
            Err(Error::Header(HeaderError::Truncated)) => {
                storage.remove(WAL)?;
                let wal = Wal::create(&mut storage, WAL)?;
                (wal, 0, Memtable::new())
            }
            Err(e) => return Err(e),
        };

        Ok(Self {
            storage,
            wal,
            last_sequence,
            memtable,
        })
    }

    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        Ok(match self.memtable.get(key) {
            Some(Entry::Value { value, .. }) => Some(value.clone()),
            Some(Entry::Tombstone { .. }) | None => None,
        })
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

    /// Appends `op` as the next record, then applies it to the memtable. Nothing after the
    /// append can fail.
    fn write(&mut self, op: Op) -> Result<(), Error> {
        let record = Record {
            sequence: self.last_sequence + 1,
            op,
        };
        self.wal.append(&mut self.storage, &record)?;
        self.last_sequence = record.sequence;
        self.memtable.apply(record);
        Ok(())
    }
}
