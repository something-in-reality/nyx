//! Operations on file system trees in the store directory.

use std::fs::{self, Metadata, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, lchown};
use std::path::Path;

use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, utimensat};
use rustix::process::{getegid, geteuid};

use crate::Result;
use crate::error::IoContext as _;

/// The modification time of all files in the store, in seconds.
const MTIME: i64 = 1;

/// Gives the files of the object at `path` the metadata of files in the store.
///
/// They belong to the effective user, are read-only, and are modified at second 1. A file that its
/// owner may execute is executable for everyone.
///
/// # Errors
///
/// If changing a file fails.
pub fn canonicalize(path: &Path) -> Result<()> {
    let (user, group) = (geteuid().as_raw(), getegid().as_raw());
    walk(path, |path, metadata| {
        if metadata.uid() != user || metadata.gid() != group {
            lchown(path, Some(user), Some(group)).at(path)?;
        }
        if !metadata.is_symlink() {
            let is_executable = metadata.is_dir() || metadata.mode() & 0o100 != 0;
            let mode = if is_executable { 0o555 } else { 0o444 };
            if metadata.mode() & 0o7777 != mode {
                fs::set_permissions(path, Permissions::from_mode(mode)).at(path)?;
            }
        }
        if metadata.mtime() != MTIME || metadata.mtime_nsec() != 0 {
            let times = Timestamps {
                last_access: Timespec { tv_sec: 0, tv_nsec: UTIME_OMIT },
                last_modification: Timespec { tv_sec: MTIME, tv_nsec: 0 },
            };
            utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW).map_err(Into::into).at(path)?;
        }
        Ok(())
    })
}

/// Removes the object at `path`, if there is one. Returns the number of bytes that this frees.
pub(crate) fn remove(path: &Path) -> Result<u64> {
    let mut freed = 0;
    match path.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        result => result.at(path)?,
    };
    walk(path, |path, metadata| {
        if metadata.is_dir() {
            // Only the owner of a directory with this permission may remove its entries.
            fs::set_permissions(path, Permissions::from_mode(0o700)).at(path)?;
        }
        if metadata.is_dir() || metadata.nlink() == 1 {
            freed += metadata.blocks() * 512;
        }
        Ok(())
    })?;
    if path.symlink_metadata().at(path)?.is_dir() {
        fs::remove_dir_all(path).at(path)?;
    } else {
        fs::remove_file(path).at(path)?;
    }
    Ok(freed)
}

/// Calls `visit` for `path` and everything in it, for each directory before its entries.
fn walk(path: &Path, mut visit: impl FnMut(&Path, &Metadata) -> Result<()>) -> Result<()> {
    let mut paths = vec![path.to_owned()];
    while let Some(path) = paths.pop() {
        let metadata = path.symlink_metadata().at(&path)?;
        visit(&path, &metadata)?;
        if metadata.is_dir() {
            for entry in fs::read_dir(&path).at(&path)? {
                paths.push(entry.at(&path)?.path());
            }
        }
    }
    Ok(())
}
