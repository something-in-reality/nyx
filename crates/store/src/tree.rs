//! Operations on file system trees in the store directory.

use std::fs::{self, File, Metadata, Permissions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, lchown};
use std::path::Path;

use rustix::fs::{
    AtFlags, CWD, Timespec, Timestamps, UTIME_OMIT, llistxattr, llistxattr_query, lremovexattr,
    utimensat,
};
use rustix::io::Errno;
use rustix::process::{getegid, geteuid};
use tempfile::TempDir;

use crate::Result;
use crate::error::IoContext as _;

/// The modification time of all files in the store, in seconds.
const MTIME: i64 = 1;

/// The extended attributes that a system may not let anyone remove.
const FIXED_ATTRIBUTES: [&[u8]; 3] = [b"security.csm", b"security.selinux", b"system.nfs4_acl"];

/// Gives the files of the object at `path` the metadata of files in the store.
///
/// They belong to the effective user, are read-only, are modified at second 1 and have no extended
/// attributes. A file that its owner may execute is executable for everyone.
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
        let has_changed = remove_attributes(path, metadata)?;
        if !metadata.is_symlink() {
            let is_executable = metadata.is_dir() || metadata.mode() & 0o100 != 0;
            let mode = if is_executable { 0o555 } else { 0o444 };
            if has_changed || metadata.mode() & 0o7777 != mode {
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

/// Removes the extended attributes of a file, access control lists among them. Returns whether there
/// were any, and then the file is writable.
fn remove_attributes(path: &Path, metadata: &Metadata) -> Result<bool> {
    let size = match llistxattr_query(path) {
        Ok(0) | Err(Errno::NOTSUP) => return Ok(false),
        size => size.map_err(Into::into).at(path)?,
    };
    let mut names = vec![0; size];
    let size = llistxattr(path, &mut names).map_err(Into::into).at(path)?;
    let mut has_changed = false;
    for name in names[..size].split(|byte| *byte == 0) {
        if name.is_empty() || FIXED_ATTRIBUTES.contains(&name) {
            continue;
        }
        if !has_changed && !metadata.is_symlink() {
            fs::set_permissions(path, Permissions::from_mode(0o700)).at(path)?;
        }
        has_changed = true;
        lremovexattr(path, name).map_err(Into::into).at(path)?;
    }
    Ok(has_changed)
}

/// Removes the object at `path`, if there is one. Returns the number of bytes that this frees.
///
/// # Errors
///
/// If removing a file fails.
pub fn remove(path: &Path) -> Result<u64> {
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

/// Creates a directory in the store that the garbage collector leaves while the result exists, and
/// returns it with its lock.
pub(crate) fn temporary_directory(store: &Path) -> Result<(TempDir, File)> {
    loop {
        let directory = TempDir::with_prefix_in("tmp-", store).at(store)?;
        let path = directory.path();
        // The collector may have removed it before it was locked.
        let lock = match File::open(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            lock => lock.at(path)?,
        };
        lock.lock_shared().at(path)?;
        if path.exists() {
            return Ok((directory, lock));
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{XattrFlags, lsetxattr};

    #[test]
    fn extended_attributes_are_removed() {
        // The temporary directory may be in memory, where only some attributes exist.
        let directory = tempfile::tempdir_in(".").unwrap();
        for (name, mode) in [("a", 0o444), ("b", 0o744)] {
            let path = directory.path().join(name);
            fs::write(&path, "").unwrap();
            lsetxattr(&path, "user.a", b"1", XattrFlags::empty()).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            canonicalize(&path).unwrap();
            assert_eq!(llistxattr_query(&path).unwrap(), 0);
            let expected = if mode == 0o444 { 0o444 } else { 0o555 };
            assert_eq!(path.metadata().unwrap().mode() & 0o7777, expected);
        }
    }
}
