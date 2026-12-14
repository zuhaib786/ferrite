use std::io;

use crate::error::{Error, HeaderError};
use crate::record::{Op, Record};
use crate::storage::Storage;
use crate::wal::Wal;

const WAL: &str = "WAL";

pub struct Engine<S: Storage> {
    storage: S,
    wal: Wal<S>,
    /// The sequence number of the last record in the log, or 0 if it has none.
    last_sequence: u64,
}

impl<S: Storage> Engine<S> {
    pub fn open(mut storage: S) -> Result<Engine<S>, Error> {
        storage.lock()?;
        let (wal, last_sequence) = match Wal::open(&mut storage, WAL) {
            Ok((wal, records)) => (wal, records.last().map_or(0, |record| record.sequence)),
            Err(Error::Io(err)) if err.kind() == io::ErrorKind::NotFound => {
                let wal = Wal::create(&mut storage, WAL)?;
                (wal, 0)
            }
            Err(Error::Header(HeaderError::Truncated)) => {
                storage.remove(WAL)?;
                let wal = Wal::create(&mut storage, WAL)?;
                (wal, 0)
            }
            Err(e) => return Err(e),
        };

        Ok(Self {
            storage,
            wal,
            last_sequence,
        })
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error> {
        let record = Record {
            sequence: self.last_sequence + 1,
            op: Op::Put {
                key: key.to_vec(),
                value: value.to_vec(),
            },
        };
        self.wal.append(&mut self.storage, &record)?;
        self.last_sequence = record.sequence;
        Ok(())
    }

    pub fn close(self) -> Result<(), Error> {
        // Nothing to do in C1: every acknowledged put was synced before `put` returned.
        // Dropping `self` drops the storage, which releases the lock.
        Ok(())
    }
}
