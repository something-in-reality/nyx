//! The users that builders run as if the process that builds is root.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use nix::unistd::Group;
use store::LocalStore;

use crate::error::IoContext as _;
use crate::sandbox::end_processes;
use crate::{Error, Result};

/// The ids with which a builder and its files are made.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ids {
    pub(crate) user: u32,
    pub(crate) group: u32,
}

impl Ids {
    /// Has the process that `command` starts run with these ids, and without other groups.
    pub(crate) fn apply(self, command: &mut Command) {
        command.uid(self.user).gid(self.group);
    }
}

/// A user that no other build has, in this process or another one, while this value exists.
#[derive(Debug)]
pub(crate) struct User {
    pub(crate) ids: Ids,
    _lock: File,
}

impl User {
    /// Waits for one of the members of `group`. Nix locks the same files. What still runs as the
    /// user, from a build whose process was killed, ends; `helper` is the program for sandboxes.
    pub(crate) fn acquire(store: &LocalStore, group: &str, helper: &Path) -> Result<Self> {
        let directory = store.state_dir().join("userpool");
        fs::create_dir_all(&directory).at(&directory)?;
        let users = members(group)?;
        loop {
            for ids in &users {
                let path = directory.join(ids.user.to_string());
                let file = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .open(&path)
                    .at(&path)?;
                match file.try_lock() {
                    Ok(()) => {
                        end_processes(helper, *ids)?;
                        return Ok(Self { ids: *ids, _lock: file });
                    }
                    Err(TryLockError::WouldBlock) => {}
                    Err(TryLockError::Error(error)) => return Err(error).at(&path),
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The ids of the members of `group`.
fn members(group: &str) -> Result<Vec<Ids>> {
    let error = |reason| Error::Sandbox(format!("the group '{group}' of builders {reason}"));
    let found = Group::from_name(group).map_err(io::Error::from).at(group)?;
    let found = found.ok_or_else(|| error("does not exist"))?;
    let mut ids = Vec::new();
    for name in &found.mem {
        let user = nix::unistd::User::from_name(name).map_err(io::Error::from).at(name)?;
        let user = user.ok_or_else(|| error("has a member that is no user"))?.uid.as_raw();
        // On Linux, no other builder has the group. On macOS, a builder creates its outputs in the
        // store directory, for which it needs the common one.
        let group = if cfg!(target_os = "macos") { found.gid.as_raw() } else { user };
        ids.push(Ids { user, group });
    }
    if ids.is_empty() { Err(error("has no members")) } else { Ok(ids) }
}
