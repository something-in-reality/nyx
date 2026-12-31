//! The home directory of the user.

use std::env;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

use nix::unistd::{Uid, User};

/// The home directory of the user of this process: `$HOME`, unless it belongs to somebody else, as it does after a
/// `sudo` that keeps the variable, and then the one that the system knows.
#[must_use]
pub fn home_directory() -> Option<PathBuf> {
    let user = Uid::effective();
    let home = env::var_os("HOME").map(PathBuf::from).filter(|home| !home.as_os_str().is_empty());
    let is_own = |home: &PathBuf| home.metadata().map_or(true, |it| it.uid() == user.as_raw());
    home.filter(is_own).or_else(|| Some(User::from_uid(user).ok()??.dir))
}
