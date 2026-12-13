//! ferrite: a crash-safe, embedded key-value storage engine. The plan is in `capstone.md`.

mod crc;
mod error;
mod fragment;
mod header;
mod record;
mod storage;
mod wal;

pub use crc::crc32c;
pub use error::{Error, HeaderError};
pub use fragment::{
    BLOCK_SIZE, FRAGMENT_HEADER_LEN, Fragment, FragmentError, FragmentKind, frame_record,
    parse_fragment,
};
pub use header::{FileKind, HEADER_LEN, check_header, create_with_header, write_header};
pub use record::{MAX_KEY_LEN, MAX_RECORD_LEN, MAX_VALUE_LEN, Op, RECORD_HEADER_LEN, Record};
pub use storage::{RealStorage, Storage};
pub use wal::Wal;
