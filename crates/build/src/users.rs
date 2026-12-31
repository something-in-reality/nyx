//! The users that builders run as if the process that builds is root.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::thread;
use std::time::Duration;

use store::LocalStore;

use crate::Result;
use crate::error::IoContext as _;
use crate::sandbox::end_processes;

/// A user that no other build has, in this process or another one, while this value exists.
#[derive(Debug)]
pub(crate) struct User {
    pub(crate) id: u32,
    _lock: File,
}

impl User {
    /// Waits for one of `ids`. Nix locks the same files. What still runs as the user, from a build whose process was
    /// killed, ends; `helper` is the program for sandboxes.
    pub(crate) fn acquire(store: &LocalStore, ids: Range<u32>, helper: &Path) -> Result<Self> {
        let directory = store.state_dir().join("userpool");
        fs::create_dir_all(&directory).at(&directory)?;
        loop {
            for id in ids.clone() {
                let path = directory.join(id.to_string());
                let file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .open(&path)
                    .at(&path)?;
                match file.try_lock() {
                    Ok(()) => {
                        end_processes(helper, id)?;
                        return Ok(Self { id, _lock: file });
                    }
                    Err(TryLockError::WouldBlock) => {}
                    Err(TryLockError::Error(error)) => return Err(error).at(&path),
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}
