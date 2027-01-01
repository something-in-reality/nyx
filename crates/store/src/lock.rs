//! The locks with which processes agree on changes of a store, as Nix takes them.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;

use crate::Result;
use crate::error::IoContext as _;

/// Opens a file that is only locked, or creates it for the owner alone. A link in its place is an error, as a user could
/// lead root to another file with it.
pub(crate) fn open(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
        .open(path)
        .at(path)
}

/// Removes the file at `path`, if there is one.
pub(crate) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error).at(path),
        _ => Ok(()),
    }
}

/// A file that exists while its owner holds the lock on it.
///
/// Whoever removes the file then writes to it, so that a process that waits for the lock sees that
/// it is on a removed file.
#[derive(Debug)]
pub struct LockFile {
    pub(crate) path: PathBuf,
    pub(crate) file: File,
}

impl LockFile {
    /// Waits for the lock.
    pub(crate) fn acquire(path: PathBuf) -> Result<Self> {
        loop {
            let file = open(&path)?;
            file.lock().at(&path)?;
            let locked = file.metadata().at(&path)?;
            if locked.len() == 0 {
                return Ok(Self { path, file });
            }
            // It was removed, unless it is still there: then nobody would ever remove it.
            let is_there = path
                .symlink_metadata()
                .is_ok_and(|it| (it.dev(), it.ino()) == (locked.dev(), locked.ino()));
            if is_there {
                let error = io::Error::other("a lock file has no contents; remove it");
                return Err(error).at(&path);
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
