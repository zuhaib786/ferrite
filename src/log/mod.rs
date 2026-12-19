pub mod fragment;
use crate::{
    Error, Storage,
    header::{FileKind, HEADER_LEN, check_header, create_with_header},
    record::MAX_RECORD_LEN,
};
use fragment::{BLOCK_SIZE, FRAGMENT_HEADER_LEN, Fragment, frame_payload, parse_fragment};
pub const MAX_PAYLOAD_LEN: usize = MAX_RECORD_LEN;

pub struct Log<S: Storage> {
    file: S::File,
    /// The log's end: the file offset where the next append's frame starts.
    end: u64,
    poisoned: bool,
}

impl<S: Storage> Log<S> {
    pub fn create(storage: &mut S, name: &str, kind: FileKind) -> Result<Log<S>, Error> {
        let file = create_with_header(storage, name, kind)?;
        Ok(Log {
            file,
            end: HEADER_LEN as u64,
            poisoned: false,
        })
    }

    pub fn open<T>(
        storage: &mut S,
        name: &str,
        kind: FileKind,
        decode: impl FnMut(&[u8]) -> Result<Option<T>, Error>,
    ) -> Result<(Log<S>, Vec<T>), Error> {
        let mut file = storage.open(name)?;
        check_header(storage, &file, kind)?;
        let (records, end) = recover(storage, &file, decode)?;
        if storage.size(&file)? > end {
            storage.truncate(&mut file, end)?;
        }
        storage.sync(&file)?;
        Ok((
            Log {
                file,
                end,
                poisoned: false,
            },
            records,
        ))
    }
    pub fn append(&mut self, storage: &mut S, payload: &[u8]) -> Result<(), Error> {
        assert!(
            payload.len() <= MAX_PAYLOAD_LEN,
            "Log::append: payload over MAX_PAYLOAD_LEN",
        );
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let frames = frame_payload(self.end, payload);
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
    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }
}

fn recover<S: Storage, T>(
    storage: &S,
    file: &S::File,
    decode: impl FnMut(&[u8]) -> Result<Option<T>, Error>,
) -> Result<(Vec<T>, u64), Error> {
    let size = storage.size(file)?;
    let mut buf = [0u8; BLOCK_SIZE];
    let mut scan = Scan::new(decode);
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
struct Scan<T, D> {
    /// The records before the first damage, in order.
    records: Vec<T>,
    /// The end of the last of them: the log's end.
    end: u64,
    /// The record being joined from `First`, `Middle`, ... fragments, if one is open.
    chain: Option<Vec<u8>>,
    /// Whether any damage has been seen. Once set, it stays set.
    damaged: bool,
    // the decoding function
    decode: D,
}

impl<T, D> Scan<T, D>
where
    D: FnMut(&[u8]) -> Result<Option<T>, Error>,
{
    fn new(decode: D) -> Self {
        Scan {
            records: Vec::new(),
            end: HEADER_LEN as u64,
            chain: None,
            damaged: false,
            decode,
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
        use fragment::FragmentKind::{First, Full, Last, Middle};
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
        match ((self.decode)(bytes)?, self.damaged) {
            // The checksums passed, but no `encode` wrote it.
            (None, _) => self.damage(),
            (Some(record), false) => {
                self.records.push(record);
                self.end = end;
            }
            // Only a synced write leaves a complete record, so the damage is mid-log.
            (Some(_), true) => return Err(Error::Corruption("a complete record after damage")),
        }
        Ok(())
    }
    fn damage(&mut self) {
        self.chain = None;
        self.damaged = true;
    }
}
