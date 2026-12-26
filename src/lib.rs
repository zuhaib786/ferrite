//! ferrite: a crash-safe, embedded key-value storage engine. The plan is in `capstone.md`.
//!
//! The crate root is the API. The internal modules are public only so that the tests in
//! `tests/` can reach them by path (`ferrite::wal::Wal`); they're hidden from the docs, and
//! nothing outside ferrite should rely on them.

mod engine;
mod error;
mod options;
mod storage;

#[doc(hidden)]
pub mod crc;
#[doc(hidden)]
pub mod header;
#[doc(hidden)]
pub mod log;
#[doc(hidden)]
pub mod manifest;
#[doc(hidden)]
pub mod memtable;
#[doc(hidden)]
pub mod merge;
#[doc(hidden)]
pub mod record;
#[doc(hidden)]
pub mod rng;
#[doc(hidden)]
pub mod simulator;
#[doc(hidden)]
pub mod table;
#[doc(hidden)]
pub mod wal;

pub use engine::Engine;
pub use error::{Error, HeaderError};
pub use options::Options;
pub use record::{MAX_KEY_LEN, MAX_VALUE_LEN};
pub use storage::{Faults, RealStorage, SimulatedDisk, SimulatedStorage, Storage};
