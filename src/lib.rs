//! ferrite: a crash-safe, embedded key-value storage engine. The plan is in `capstone.md`.

mod error;
mod header;
mod storage;

pub use error::{Error, HeaderError};
pub use header::{FileKind, HEADER_LEN, check_header, create_with_header, write_header};
pub use storage::{RealStorage, Storage};
