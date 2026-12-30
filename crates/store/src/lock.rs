//! The locks with which processes agree on changes of a store, as Nix takes them.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::Result;
use crate::error::IoContext as _;

/// Opens a file that is only locked, or creates it for the owner alone.
pub(crate) fn open(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .at(path)
}

/// A file that exists while its owner holds the lock on it.
///
/// Whoever removes the file then writes to it, so that a process that waits for the lock sees that
/// it is on a removed file.
#[derive(Debug)]
pub(crate) struct LockFile {
    pub(crate) path: PathBuf,
    pub(crate) file: File,
}

impl LockFile {
    /// Waits for the lock.
    pub(crate) fn acquire(path: PathBuf) -> Result<Self> {
        loop {
            let file = open(&path)?;
            file.lock().at(&path)?;
            if file.metadata().at(&path)?.len() == 0 {
                return Ok(Self { path, file });
            }
        }
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        // A file that remains is not locked, and the garbage collector removes it.
        if fs::remove_file(&self.path).is_ok() {
            let _ = self.file.write_all(b"d");
        }
    }
}
