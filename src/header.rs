//! File headers: 4 bytes of magic, then the format version as a little-endian `u16`.

use crate::error::{Error, HeaderError};
use crate::storage::Storage;

pub const HEADER_LEN: usize = 6;
pub const VERSION: u16 = 1;
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum FileKind {
    Wal,
    Manifest,
    Table,
}

impl FileKind {
    pub fn magic(&self) -> &'static [u8; 4] {
        match self {
            Self::Wal => b"FWAL",
            Self::Manifest => b"FMAN",
            Self::Table => b"FSST",
        }
    }
}

/// Appends `kind`'s header to `file` (R4).
pub fn write_header<S: Storage>(
    storage: &mut S,
    file: &mut S::File,
    kind: FileKind,
) -> Result<(), Error> {
    storage.append(file, kind.magic())?;
    storage.append(file, &VERSION.to_le_bytes())?;
    storage.sync(file)?;
    storage.sync_dir()?;
    Ok(())
}

/// Checks that `file` starts with `kind`'s header (R5).
pub fn check_header<S: Storage>(storage: &S, file: &S::File, kind: FileKind) -> Result<(), Error> {
    let mut buf = [0u8; HEADER_LEN];

    match storage.read_at(file, 0, &mut buf) {
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(HeaderError::Truncated.into());
        }
        Err(e) => {
            return Err(e.into());
        }
        Ok(()) => {}
    }
    if kind.magic() != &buf[0..4] {
        return Err(HeaderError::BadMagic.into());
    }
    let version: u16 = u16::from_le_bytes([buf[4], buf[5]]);
    if version != VERSION {
        return Err(HeaderError::UnsupportedVersion(version).into());
    }
    Ok(())
}

/// Creates `name` with `kind`'s header, durably: create, header, sync the file, sync the directory (R6).
pub fn create_with_header<S: Storage>(
    storage: &mut S,
    name: &str,
    kind: FileKind,
) -> Result<S::File, Error> {
    let mut file = storage.create(name)?;
    write_header(storage, &mut file, kind)?;
    Ok(file)
}
