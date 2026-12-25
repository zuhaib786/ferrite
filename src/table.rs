use std::cmp::Ordering;

use crate::crc::crc32c;
use crate::error::Error;
use crate::header::{FileKind, HEADER_LEN, VERSION, check_header};
use crate::memtable::Entry;
use crate::record::{DELETE, MAX_KEY_LEN, MAX_RECORD_LEN, Op, PUT, RECORD_HEADER_LEN, Record};
use crate::storage::Storage;

pub const TARGET_BLOCK_LEN: usize = 4096;
pub const MAX_BLOCK_LEN: usize = TARGET_BLOCK_LEN - 1 + MAX_RECORD_LEN;
pub const INDEX_ENTRY_HEADER_LEN: usize = 16;
pub const FOOTER_LEN: usize = 24;
pub const FOOTER_MAGIC: &[u8; 4] = b"FEND";

/// Writes `entries`, in strictly increasing key order, as the new table `name` (R1).
///
/// The whole file is built in memory, then appended and synced once. There's no directory
/// sync and no rename: those belong to C3-3's commit protocol.
pub fn write_table<'a, S: Storage>(
    storage: &mut S,
    name: &str,
    entries: impl IntoIterator<Item = (&'a [u8], &'a Entry)>,
) -> Result<(), Error> {
    let mut file = storage.create(name)?;

    let mut out = Vec::new();
    out.extend_from_slice(FileKind::Table.magic());
    out.extend_from_slice(&VERSION.to_le_bytes());

    // The current block runs from `block_start` to the end of `out`.
    let mut index = Vec::new();
    let mut block_start = out.len();
    let mut last_key: Option<&[u8]> = None;
    let mut entries = entries.into_iter().peekable();
    while let Some((key, entry)) = entries.next() {
        assert!(
            last_key.is_none_or(|prev| prev < key),
            "write_table: keys out of order"
        );
        last_key = Some(key);
        encode_entry(&mut out, key, entry);

        // A block closes once it reaches the target, and the last one with the last entry.
        let block_len = out.len() - block_start;
        if block_len >= TARGET_BLOCK_LEN || entries.peek().is_none() {
            index.extend_from_slice(&(block_start as u64).to_le_bytes());
            index.extend_from_slice(&(block_len as u32).to_le_bytes());
            index.extend_from_slice(&(key.len() as u32).to_le_bytes());
            index.extend_from_slice(key);
            block_start = out.len();
        }
    }

    let index_offset = out.len() as u64;
    out.extend_from_slice(&index);

    let footer_start = out.len();
    out.extend_from_slice(&index_offset.to_le_bytes());
    out.extend_from_slice(&(index.len() as u32).to_le_bytes());
    out.extend_from_slice(&crc32c(&index).to_le_bytes());
    let footer_checksum = crc32c(&out[footer_start..]);
    out.extend_from_slice(&footer_checksum.to_le_bytes());
    out.extend_from_slice(FOOTER_MAGIC);

    storage.append(&mut file, &out)?;
    storage.sync(&file)?;
    Ok(())
}

/// Appends `key`'s entry to `out`: a WAL record, byte for byte (C1-2).
fn encode_entry(out: &mut Vec<u8>, key: &[u8], entry: &Entry) {
    let (sequence, kind, value): (u64, u8, &[u8]) = match entry {
        Entry::Value { sequence, value } => (*sequence, PUT, value),
        Entry::Tombstone { sequence } => (*sequence, DELETE, &[]),
    };
    out.extend_from_slice(&sequence.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(value);
}

/// Scans a data block for `key`'s entry (R2).
///
/// An entry is a WAL record byte for byte, so `Record::decode` checks each one the scan passes:
/// a damaged entry is `Corruption`, never a panic. Keys in a block are sorted, so the scan
/// stops at the first key past `key`.
fn scan_block(mut block: &[u8], key: &[u8]) -> Result<Option<Entry>, Error> {
    while !block.is_empty() {
        // The header's key_len (bytes 9..13) and value_len (13..17) say where the entry ends.
        let (entry_key, entry) = take_entry(&mut block)?;
        match entry_key.as_slice().cmp(key) {
            Ordering::Less => {}
            Ordering::Equal => return Ok(Some(entry)),
            Ordering::Greater => return Ok(None),
        }
    }
    Ok(None)
}

fn take_entry(block: &mut &[u8]) -> Result<(Vec<u8>, Entry), Error> {
    let (header, _) = block
        .split_first_chunk::<RECORD_HEADER_LEN>()
        .ok_or(Error::Corruption("an entry cut short in its header"))?;
    let key_len = u32::from_le_bytes([header[9], header[10], header[11], header[12]]);
    let value_len = u32::from_le_bytes([header[13], header[14], header[15], header[16]]);
    let entry_len = RECORD_HEADER_LEN + key_len as usize + value_len as usize;
    let (bytes, rest) = block
        .split_at_checked(entry_len)
        .ok_or(Error::Corruption("an entry runs past its block"))?;
    *block = rest;

    let Record { sequence, op } = Record::decode(bytes)?;
    let (entry_key, entry) = match op {
        Op::Put { key, value } => (key, Entry::Value { sequence, value }),
        Op::Delete { key } => (key, Entry::Tombstone { sequence }),
    };
    Ok((entry_key, entry))
}
/// The footer's fields, as they are on disk.
struct Footer {
    index_offset: u64,
    index_len: u32,
    index_checksum: u32,
    footer_checksum: u32,
    magic: [u8; 4],
}

impl Footer {
    /// Splits a footer's bytes into its fields, or `None` if `bytes` is too short.
    /// Checks nothing: whether the fields make sense is `validate_footer`'s job.
    fn parse(bytes: &[u8]) -> Option<Footer> {
        let (index_offset, rest) = bytes.split_first_chunk::<8>()?;
        let (index_len, rest) = rest.split_first_chunk::<4>()?;
        let (index_checksum, rest) = rest.split_first_chunk::<4>()?;
        let (footer_checksum, rest) = rest.split_first_chunk::<4>()?;
        let (magic, _) = rest.split_first_chunk::<4>()?;
        Some(Footer {
            index_offset: u64::from_le_bytes(*index_offset),
            index_len: u32::from_le_bytes(*index_len),
            index_checksum: u32::from_le_bytes(*index_checksum),
            footer_checksum: u32::from_le_bytes(*footer_checksum),
            magic: *magic,
        })
    }
}

/// Where one block is, and the last key in it.
struct IndexEntry {
    offset: u64,
    len: u32,
    last_key: Vec<u8>,
}

impl IndexEntry {
    /// Splits the index entry at the front of `bytes` off, and returns it with the bytes after
    /// it, or `None` if `bytes` ends partway through an entry.
    /// Checks nothing: whether the entry makes sense is `read_index`'s job.
    fn parse(bytes: &[u8]) -> Option<(IndexEntry, &[u8])> {
        let (offset, rest) = bytes.split_first_chunk::<8>()?;
        let (len, rest) = rest.split_first_chunk::<4>()?;
        let (key_len, rest) = rest.split_first_chunk::<4>()?;
        let (last_key, rest) = rest.split_at_checked(u32::from_le_bytes(*key_len) as usize)?;
        let entry = IndexEntry {
            offset: u64::from_le_bytes(*offset),
            len: u32::from_le_bytes(*len),
            last_key: last_key.to_vec(),
        };
        Some((entry, rest))
    }
    fn next_offset(&self) -> u64 {
        self.offset + self.len as u64
    }
}

pub struct Table<S: Storage> {
    file: S::File,
    /// One entry per block, in file order, kept in memory from `open` on.
    index: Vec<IndexEntry>,
}

impl<S: Storage> Table<S> {
    pub fn open(storage: &mut S, name: &str) -> Result<Table<S>, Error> {
        let file = storage.open(name)?;
        check_header(storage, &file, FileKind::Table)?;
        let footer = Self::validate_footer(storage, &file)?;
        let index = Self::read_index(storage, &file, &footer)?;
        Ok(Self { file, index })
    }

    pub fn get(&self, storage: &S, key: &[u8]) -> Result<Option<Entry>, Error> {
        // first find if the key exists or not
        let (mut l, mut r): (usize, usize) = (0, self.index.len());
        while l < r {
            let mid = l + (r - l) / 2;
            if self.index[mid].last_key.as_slice() < key {
                l = mid + 1;
            } else {
                r = mid;
            }
        }
        if l == self.index.len() {
            return Ok(None);
        }
        let index = l;

        // `open` checked that no block is longer than MAX_BLOCK_LEN, so this can't over-allocate.
        let handle = &self.index[index];
        let mut block = vec![0; handle.len as usize];
        storage.read_at(&self.file, handle.offset, &mut block)?;
        scan_block(&block, key)
    }

    /// Reads the footer from the end of the file, and checks it.
    fn validate_footer(storage: &S, file: &S::File) -> Result<Footer, Error> {
        let size = storage.size(file)?;
        if size < FOOTER_LEN as u64 + HEADER_LEN as u64 {
            return Err(Error::Corruption("file size too small to be a table"));
        }
        let mut bytes = [0u8; FOOTER_LEN];
        storage.read_at(file, size - FOOTER_LEN as u64, &mut bytes)?;
        let footer = Footer::parse(&bytes).ok_or(Error::Corruption("a footer cut short"))?;

        if footer
            .index_offset
            .checked_add(footer.index_len as u64 + FOOTER_LEN as u64)
            .ok_or(Error::Corruption("The index lengths are incorrect"))?
            != size
        {
            return Err(Error::Corruption("the index isn't right before the footer"));
        }
        if footer.footer_checksum != crc32c(&bytes[..16]) {
            return Err(Error::Corruption("the footer's checksum doesn't match"));
        }
        if footer.magic != *FOOTER_MAGIC {
            return Err(Error::Corruption("the footer magic does not match"));
        }
        Ok(footer)
    }

    /// Reads the index the footer points to, and checks each entry.
    fn read_index(storage: &S, file: &S::File, footer: &Footer) -> Result<Vec<IndexEntry>, Error> {
        let mut bytes = vec![0; footer.index_len as usize];
        storage.read_at(file, footer.index_offset, &mut bytes)?;
        if crc32c(&bytes) != footer.index_checksum {
            return Err(Error::Corruption("index checksum does not match"));
        }

        let mut index: Vec<IndexEntry> = Vec::new();
        let mut rest = bytes.as_slice();
        let mut offset = HEADER_LEN as u64;
        while !rest.is_empty() {
            let (entry, after) =
                IndexEntry::parse(rest).ok_or(Error::Corruption("an index entry cut short"))?;
            rest = after;

            if offset != entry.offset {
                return Err(Error::Corruption("entries dont tile"));
            }

            if entry.offset >= footer.index_offset {
                return Err(Error::Corruption("a block starts at or after the index"));
            }
            if entry.len == 0 {
                return Err(Error::Corruption("empty blocks"));
            }
            if entry.len > MAX_BLOCK_LEN as u32 {
                return Err(Error::Corruption("a block longer than any block can be"));
            }
            if entry.last_key.len() > MAX_KEY_LEN {
                return Err(Error::Corruption("a last key longer than any key can be"));
            }
            if index
                .last()
                .is_some_and(|prev| prev.last_key >= entry.last_key)
            {
                return Err(Error::Corruption("last keys that don't strictly increase"));
            }
            offset = entry.next_offset();
            index.push(entry);
        }
        if offset != footer.index_offset {
            return Err(Error::Corruption("the index entries dont tile"));
        }
        Ok(index)
    }
    pub fn iter<'a>(
        &'a self,
        storage: &'a S,
    ) -> impl Iterator<Item = Result<(Vec<u8>, Entry), Error>> + 'a {
        TableIterator::<'a, S> {
            storage,
            table: self,
            decoded_entries: Vec::new().into_iter(),
            next_block_num: 0,
            last_key: None,
            failed: false,
        }
    }
}

struct TableIterator<'a, S: Storage> {
    storage: &'a S,
    table: &'a Table<S>,
    decoded_entries: std::vec::IntoIter<(Vec<u8>, Entry)>,
    next_block_num: usize,
    last_key: Option<Vec<u8>>,
    failed: bool,
}
impl<'a, S: Storage> Iterator for TableIterator<'a, S> {
    type Item = Result<(Vec<u8>, Entry), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        if let Some(entry) = self.decoded_entries.next() {
            return Some(Ok(entry));
        }
        if self.next_block_num == self.table.index.len() {
            return None;
        }
        if let Err(e) = self.read_next_block() {
            self.failed = true;
            return Some(Err(e));
        }
        self.next()
    }
}
impl<'a, S: Storage> TableIterator<'a, S> {
    fn read_next_block(&mut self) -> Result<(), Error> {
        let Some(index_entry) = self.table.index.get(self.next_block_num) else {
            //unreachable
            return Ok(());
        };
        let mut buffer = vec![0u8; index_entry.len as usize];
        self.next_block_num += 1;
        if self
            .last_key
            .as_ref()
            .is_some_and(|last_key| last_key >= &index_entry.last_key)
        {
            return Err(Error::Corruption(
                "index entry last keys not in sorted order",
            ));
        }
        if let Err(e) = self
            .storage
            .read_at(&self.table.file, index_entry.offset, &mut buffer)
        {
            return Err(Error::Io(e));
        }
        let mut block = buffer.as_slice();
        let mut entries = Vec::new();
        while !block.is_empty() {
            let (key, entry) = take_entry(&mut block)?;
            if self.last_key.as_ref().is_some_and(|last| *last >= key) {
                return Err(Error::Corruption("a tables keys dont strictly increase"));
            }
            self.last_key = Some(key.clone());
            entries.push((key, entry));
        }
        if self.last_key.as_ref() != Some(&index_entry.last_key) {
            return Err(Error::Corruption("a block does not end with its last_key"));
        }
        self.decoded_entries = entries.into_iter();
        Ok(())
    }
}
