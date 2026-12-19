use crate::{error::Error, header::FileKind, log::Log, record::Record, storage::Storage};

pub struct Wal<S: Storage> {
    log: Log<S>,
}

impl<S: Storage> From<Log<S>> for Wal<S> {
    fn from(log: Log<S>) -> Self {
        Wal { log }
    }
}

impl<S: Storage> Wal<S> {
    pub fn create(storage: &mut S, name: &str) -> Result<Wal<S>, Error> {
        Log::create(storage, name, FileKind::Wal).map(|log| log.into())
    }

    pub fn open(storage: &mut S, name: &str) -> Result<(Wal<S>, Vec<Record>), Error> {
        let mut last_sequence_number = 0;
        let decode = |payload: &[u8]| {
            let Ok(record) = Record::decode(payload) else {
                return Ok(None);
            };
            if record.sequence <= last_sequence_number {
                return Err(Error::Corruption("sequence of records not in sorted order"));
            }
            last_sequence_number = record.sequence;
            Ok(Some(record))
        };
        let (log, records) = Log::open(storage, name, FileKind::Wal, decode)?;
        Ok((Wal { log }, records))
    }

    pub fn append(&mut self, storage: &mut S, record: &Record) -> Result<(), Error> {
        if self.log.is_poisoned() {
            return Err(Error::Poisoned);
        }
        self.log.append(storage, &record.encode()?)
    }
}
