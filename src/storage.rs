//! The `Storage` trait. Every file operation ferrite makes goes through it.

use std::io;

mod real;
mod simulated_storage;

pub use real::RealStorage;
pub use simulated_storage::{Faults, SimulatedDisk, SimulatedStorage};

pub trait Storage {
    type File;

    fn create(&mut self, name: &str) -> io::Result<Self::File>;
    fn open(&mut self, name: &str) -> io::Result<Self::File>;
    fn read_at(&self, file: &Self::File, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn append(&mut self, file: &mut Self::File, data: &[u8]) -> io::Result<()>;
    fn size(&self, file: &Self::File) -> io::Result<u64>;
    fn truncate(&mut self, file: &mut Self::File, len: u64) -> io::Result<()>;
    fn sync(&mut self, file: &Self::File) -> io::Result<()>;
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>;
    fn remove(&mut self, name: &str) -> io::Result<()>;
    fn list(&self) -> io::Result<Vec<String>>;
    fn sync_dir(&mut self) -> io::Result<()>;
    fn lock(&mut self) -> io::Result<()>;
}

/// Refuses a name that isn't a plain file name (R2), with `InvalidInput`.
/// Every `Storage` implementation calls this before touching anything, so they all agree.
pub(crate) fn check_name(name: &str) -> io::Result<()> {
    if matches!(name, "" | "." | "..") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid name"));
    }
    if name.contains("/") || name.contains("\0") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid name"));
    }
    Ok(())
}
