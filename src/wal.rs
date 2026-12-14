use crate::error::Error;
use crate::fragment::{
    BLOCK_SIZE, FRAGMENT_HEADER_LEN, Fragment, FragmentKind, frame_record, parse_fragment,
};
use crate::header::{FileKind, HEADER_LEN, check_header, create_with_header};
use crate::record::{MAX_RECORD_LEN, Record};
use crate::storage::Storage;

pub struct Wal<S: Storage> {
    file: S::File,
    /// The log's end: the file offset where the next append's frame starts.
    end: u64,
    poisoned: bool,
}

impl<S: Storage> Wal<S> {
    pub fn create(storage: &mut S, name: &str) -> Result<Wal<S>, Error> {
        let file = create_with_header(storage, name, FileKind::Wal)?;
        Ok(Wal {
            file,
            end: HEADER_LEN as u64,
            poisoned: false,
        })
    }

    pub fn open(storage: &mut S, name: &str) -> Result<(Wal<S>, Vec<Record>), Error> {
        let mut file = storage.open(name)?;
        check_header(storage, &file, FileKind::Wal)?;
        let (records, end) = recover(storage, &file)?;
        // Replay lets the last record win, which is right only if log order is sequence order.
        // The engine appends `last + 1` every time, so only a log ferrite didn't write fails
        // this. It runs before the cut, so a refused log is left untouched.
        let mut last_sequence = 0;
        for record in &records {
            if record.sequence <= last_sequence {
                return Err(Error::Corruption(
                    "sequence numbers of records found out of order in the log",
                ));
            }
            last_sequence = record.sequence;
        }
        if storage.size(&file)? > end {
            storage.truncate(&mut file, end)?;
        }
        storage.sync(&file)?;
        Ok((
            Wal {
                file,
                end,
                poisoned: false,
            },
            records,
        ))
    }

    pub fn append(&mut self, storage: &mut S, record: &Record) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let record_bytes = record.encode()?;
        let frames = frame_record(self.end, &record_bytes);
        let written = storage
            .append(&mut self.file, &frames)
            .and_then(|()| storage.sync(&self.file));
        if let Err(e) = written {
            // The record may or may not be in the log now. Cut it back (unsynced, and its error
            // ignored: R3) and refuse every later append.
            self.poisoned = true;
            let _ = storage.truncate(&mut self.file, self.end);
            return Err(Error::OutcomeUnknown(e));
        }
        self.end += frames.len() as u64;
        Ok(())
    }
}

/// Reads the log block by block, and returns its records and its end.
///
/// It only reads (`&S`), so on `Corruption` the file is left exactly as it is.
fn recover<S: Storage>(storage: &S, file: &S::File) -> Result<(Vec<Record>, u64), Error> {
    let size = storage.size(file)?;
    let mut buf = [0u8; BLOCK_SIZE];
    let mut scan = Scan::new();
    let mut start = 0;
    while start < size {
        let block = &mut buf[..(size - start).min(BLOCK_SIZE as u64) as usize];
        storage.read_at(file, start, block)?;
        let pos = if start == 0 { HEADER_LEN } else { 0 };
        scan.block(block, start, pos)?;
        start += BLOCK_SIZE as u64;
    }
    Ok((scan.records, scan.end))
}

/// What recovery has found so far.
struct Scan {
    /// The records before the first damage, in order.
    records: Vec<Record>,
    /// The end of the last of them: the log's end.
    end: u64,
    /// The record being joined from `First`, `Middle`, ... fragments, if one is open.
    chain: Option<Vec<u8>>,
    /// Whether any damage has been seen. Once set, it stays set.
    damaged: bool,
}

impl Scan {
    fn new() -> Scan {
        Scan {
            records: Vec::new(),
            end: HEADER_LEN as u64,
            chain: None,
            damaged: false,
        }
    }

    /// Reads one block's fragments from `pos` on. `start` is the block's file offset.
    fn block(&mut self, block: &[u8], start: u64, mut pos: usize) -> Result<(), Error> {
        loop {
            match parse_fragment(block, pos) {
                // The end of the block, or its trailer.
                Ok(None) => return Ok(()),
                // The length may be the damaged part, so the rest of the block can't be trusted.
                Err(_) => {
                    self.damage();
                    return Ok(());
                }
                Ok(Some(fragment)) => {
                    pos += FRAGMENT_HEADER_LEN + fragment.payload.len();
                    self.fragment(fragment, start + pos as u64)?;
                }
            }
        }
    }

    /// Applies the chain rules to one fragment, which ends at file offset `end`.
    fn fragment(&mut self, fragment: Fragment, end: u64) -> Result<(), Error> {
        use FragmentKind::{First, Full, Last, Middle};
        let payload = fragment.payload;
        let complete = match (self.chain.take(), fragment.kind) {
            (None, Full) => Some(payload.to_vec()),
            (None, First) => {
                self.chain = Some(payload.to_vec());
                None
            }
            // An orphan: its `First` is missing.
            (None, Middle | Last) => {
                self.damage();
                None
            }
            // The open chain never finished, but this fragment is fine: it starts afresh.
            (Some(_), Full) => {
                self.damage();
                Some(payload.to_vec())
            }
            (Some(_), First) => {
                self.damage();
                self.chain = Some(payload.to_vec());
                None
            }
            // No record is that long.
            (Some(bytes), Middle | Last) if bytes.len() + payload.len() > MAX_RECORD_LEN => {
                self.damage();
                None
            }
            (Some(mut bytes), Middle) => {
                bytes.extend_from_slice(payload);
                self.chain = Some(bytes);
                None
            }
            (Some(mut bytes), Last) => {
                bytes.extend_from_slice(payload);
                Some(bytes)
            }
        };
        match complete {
            Some(bytes) => self.record(&bytes, end),
            None => Ok(()),
        }
    }

    /// A record's bytes are complete, and its last fragment ends at file offset `end`.
    fn record(&mut self, bytes: &[u8], end: u64) -> Result<(), Error> {
        match (Record::decode(bytes), self.damaged) {
            // The checksums passed, but no `encode` wrote it.
            (Err(_), _) => self.damage(),
            (Ok(record), false) => {
                self.records.push(record);
                self.end = end;
            }
            // Only a synced write leaves a complete record, so the damage is mid-log.
            (Ok(_), true) => return Err(Error::Corruption("a complete record after damage")),
        }
        Ok(())
    }

    /// Damage ends any open chain: its pieces on either side would be an operation nobody wrote.
    fn damage(&mut self) {
        self.chain = None;
        self.damaged = true;
    }
}
