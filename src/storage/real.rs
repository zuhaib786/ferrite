//! `RealStorage`: the `Storage` trait over `std::fs`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use super::{Storage, check_name};

/// A `Storage` rooted at one existing directory.
pub struct RealStorage {
    dir: PathBuf,
    /// The open `LOCK` file, once `lock` succeeds. The lock lasts as long as this handle (R3).
    lock: Option<File>,
}

impl RealStorage {
    /// Roots a storage at `dir`, which must already exist. Does no I/O.
    pub fn new(dir: impl Into<PathBuf>) -> RealStorage {
        RealStorage {
            dir: dir.into(),
            lock: None,
        }
    }
}

impl Storage for RealStorage {
    type File = File;

    fn create(&mut self, name: &str) -> io::Result<File> {
        check_name(name)?;
        OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(self.dir.join(name))
    }

    fn open(&mut self, name: &str) -> io::Result<File> {
        check_name(name)?;
        OpenOptions::new()
            .read(true)
            .append(true)
            .open(self.dir.join(name))
    }

    fn read_at(&self, file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        file.read_exact_at(buf, offset)
    }

    fn append(&mut self, file: &mut File, data: &[u8]) -> io::Result<()> {
        file.write_all(data)
    }

    fn size(&self, file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.len())
    }

    fn truncate(&mut self, file: &mut File, len: u64) -> io::Result<()> {
        file.set_len(len)
    }

    fn sync(&mut self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        check_name(from)?;
        check_name(to)?;
        let from_path = self.dir.join(from);
        let to_path = self.dir.join(to);
        fs::rename(from_path, to_path)
    }

    fn remove(&mut self, name: &str) -> io::Result<()> {
        check_name(name)?;
        let path = self.dir.join(name);
        fs::remove_file(path)
    }

    fn list(&self) -> io::Result<Vec<String>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid file name found in the directory",
                )
            })?;
            files.push(name);
        }
        files.sort();
        Ok(files)
    }

    fn sync_dir(&mut self) -> io::Result<()> {
        let dir_file = File::open(&self.dir)?;
        dir_file.sync_all()?;
        Ok(())
    }

    fn lock(&mut self) -> io::Result<()> {
        let path = self.dir.join("LOCK");
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock()?;
        self.lock = Some(file);
        Ok(())
    }
}
impl Drop for RealStorage {
    fn drop(&mut self) {
        if let Some(lock_file) = self.lock.take() {
            _ = lock_file.unlock();
        }
    }
}
