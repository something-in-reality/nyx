//! Operations on file system trees in the store directory.

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::os::fd::AsFd as _;
use std::path::{Path, PathBuf};

use nix::sys::stat::Mode;
use rustix::fs::{
    Stat, Timespec, Timestamps, UTIME_OMIT, llistxattr, llistxattr_query, lremovexattr,
};
use rustix::io::Errno;
use rustix::process::{getegid, geteuid};
use tempfile::TempDir;

use crate::Result;
use crate::error::IoContext as _;
use crate::object::{Contents, Kind, Object, Step, Tree, kind, mode};

/// The modification time of all files in the store, in seconds.
const MTIME: i64 = 1;

/// The extended attributes that a system may not let anyone remove.
const FIXED_ATTRIBUTES: [&[u8]; 4] =
    [b"security.csm", b"security.selinux", b"system.nfs4_acl", b"com.apple.provenance"];

/// Gives the files of the object at `path` the metadata of files in the store.
///
/// They belong to the effective user, are read-only, are modified at second 1 and have no extended
/// attributes. A file that its owner may execute is executable for everyone.
///
/// Others may change the files meanwhile. No link is followed.
///
/// # Errors
///
/// If changing a file fails.
pub fn canonicalize(path: &Path) -> Result<()> {
    let mut tree = Tree::new(path)?;
    while let Some(step) = tree.next() {
        if step == Step::End {
            continue;
        }
        let object = tree.object();
        if canonicalize_one(&object)? == Kind::Directory {
            // Nobody else can add entries any more.
            let Contents { file, entries } = object.open_directory()?;
            tree.enter(file, entries.into_iter().map(|(name, _)| name).collect())?;
        }
    }
    Ok(())
}

/// Returns a file of the object at `path` that does not belong to `user`, if there is one.
///
/// No link is followed.
///
/// # Errors
///
/// If reading the metadata of a file or a directory fails.
pub fn find_foreign(path: &Path, user: u32) -> Result<Option<PathBuf>> {
    let mut tree = Tree::new(path)?;
    while let Some(step) = tree.next() {
        if step == Step::End {
            continue;
        }
        let object = tree.object();
        let stat = object.stat()?;
        if stat.st_uid != user {
            return Ok(Some(object.path.to_owned()));
        }
        if kind(&stat) == Kind::Directory {
            let Contents { file, entries } = object.open_directory()?;
            tree.enter(file, entries.into_iter().map(|(name, _)| name).collect())?;
        }
    }
    Ok(None)
}

fn canonicalize_one(object: &Object<'_>) -> Result<Kind> {
    let (user, group) = (geteuid(), getegid());
    let stat = object.stat()?;
    object.remove_flags(&stat)?;
    if stat.st_uid != user.as_raw() || stat.st_gid != group.as_raw() {
        object.set_owner(user, group)?;
    }
    let has_changed = remove_attributes(object, &stat)?;
    let kind = kind(&stat);
    if kind != Kind::Symlink {
        let is_executable = kind == Kind::Directory || mode(&stat).contains(Mode::S_IXUSR);
        let wanted = Mode::from_bits_truncate(if is_executable { 0o555 } else { 0o444 });
        if has_changed || mode(&stat) != wanted {
            object.set_mode(wanted)?;
        }
    }
    if stat.st_mtime != MTIME || stat.st_mtime_nsec != 0 {
        object.set_times(&Timestamps {
            last_access: Timespec { tv_sec: 0, tv_nsec: UTIME_OMIT },
            last_modification: Timespec { tv_sec: MTIME, tv_nsec: 0 },
        })?;
    }
    Ok(kind)
}

/// Removes the extended attributes of a file, access control lists among them. Returns whether there
/// were any, and then the file is writable.
fn remove_attributes(object: &Object<'_>, stat: &Stat) -> Result<bool> {
    let path = object.short_path();
    let at = |result: Result<_, Errno>| result.map_err(io::Error::from).at(object.path);
    let size = match llistxattr_query(&path) {
        Ok(0) | Err(Errno::NOTSUP) => return Ok(false),
        size => at(size)?,
    };
    let mut names = vec![0; size];
    let size = at(llistxattr(&path, &mut names))?;
    let mut has_changed = false;
    for name in names[..size].split(|byte| *byte == 0) {
        if name.is_empty() || FIXED_ATTRIBUTES.contains(&name) {
            continue;
        }
        if !has_changed && kind(stat) != Kind::Symlink {
            object.set_mode(Mode::S_IRWXU)?;
        }
        has_changed = true;
        lremovexattr(&path, name).map_err(io::Error::from).at(object.path)?;
    }
    Ok(has_changed)
}

/// Moves files that are complete, and have the metadata of files in the store, to `place`, in place of what is there.
pub(crate) fn install(files: &Path, place: &Path) -> Result<()> {
    remove(place)?;
    let tree = |path| -> Result<Tree> {
        let mut tree = Tree::new(path)?;
        tree.next();
        Ok(tree)
    };
    let source = tree(files)?;
    if kind(&source.object().stat()?) == Kind::Directory {
        // Only a directory that is writable can move to another one.
        source.object().set_mode(Mode::S_IRWXU)?;
    }
    fs::rename(files, place).at(place)?;
    canonicalize_one(&tree(place)?.object()).map(drop)
}

/// Waits until all files of the file system with `directory` are on the disk. This takes less time than to do so for each
/// file of a large tree, and builds and copies that end at the same time share it.
pub(crate) fn sync(directory: &Path) -> Result<()> {
    let file = File::open(directory).at(directory)?;
    #[cfg(target_os = "linux")]
    rustix::fs::syncfs(file).map_err(io::Error::from).at(directory)?;
    #[cfg(not(target_os = "linux"))]
    {
        drop(file);
        rustix::fs::sync();
    }
    Ok(())
}

/// Removes the object at `path`, if there is one. Returns the number of bytes that this frees.
///
/// Others may change the files meanwhile. No link is followed, and directories may be nested as often as they like.
///
/// # Errors
///
/// If removing a file fails.
pub fn remove(path: &Path) -> Result<u64> {
    let mut tree = match Tree::new(path) {
        Err(crate::Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(0);
        }
        tree => tree?,
    };
    tree.next();
    let object = tree.object();
    let mut freed = 0;
    let Some(Contents { file: top, mut entries }) = open_or_remove(&object, &mut freed)? else {
        return Ok(freed);
    };
    // What is in a directory of `top` moves to `top`, so that there is nothing that is nested deeper.
    let mut count = 0_u64;
    while !entries.is_empty() {
        for (name, _) in entries {
            let inner = Object { directory: top.as_fd(), name: &name, path };
            let Some(directory) = open_or_remove(&inner, &mut freed)? else { continue };
            for (name, _) in directory.entries {
                let object = Object { directory: directory.file.as_fd(), name: &name, path };
                if !remove_file(&object, &mut freed)? {
                    continue;
                }
                // Only its owner may move it, and only with this permission.
                object.set_mode(Mode::S_IRWXU)?;
                let mut has_moved = false;
                while !has_moved {
                    count += 1;
                    has_moved = object.rename(top.as_fd(), &count.to_string())?;
                }
            }
            inner.remove(true)?;
        }
        entries = object.open_directory()?.entries;
    }
    object.remove(true)?;
    Ok(freed)
}

/// Removes an object that is not a directory, and the flags of one that is. Returns whether it is one.
fn remove_file(object: &Object<'_>, freed: &mut u64) -> Result<bool> {
    let stat = match object.stat() {
        Err(crate::Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
            return Ok(false);
        }
        stat => stat?,
    };
    object.remove_flags(&stat)?;
    if kind(&stat) == Kind::Directory {
        return Ok(true);
    }
    if stat.st_nlink == 1 {
        *freed += size(&stat);
    }
    object.remove(false)?;
    Ok(false)
}

/// Removes an object that is not a directory. Opens a directory, which then nobody else can change, and returns it with
/// its entries.
fn open_or_remove(object: &Object<'_>, freed: &mut u64) -> Result<Option<Contents>> {
    if !remove_file(object, freed)? {
        return Ok(None);
    }
    // Only the owner of a directory with this permission may remove its entries.
    object.set_mode(Mode::S_IRWXU)?;
    *freed += size(&object.stat()?);
    object.open_directory().map(Some)
}

/// The space that an object takes on the disk.
fn size(stat: &Stat) -> u64 {
    u64::try_from(stat.st_blocks).unwrap_or_default() * 512
}

/// A directory in the store that the garbage collector leaves while this value exists. It is removed with it.
#[derive(Debug)]
pub(crate) struct Temporary {
    path: PathBuf,
    _lock: File,
}

impl Temporary {
    pub(crate) fn new(store: &Path) -> Result<Self> {
        loop {
            let path = TempDir::with_prefix_in("tmp-", store).at(store)?.keep();
            // The collector may have removed it before it was locked.
            let lock = match File::open(&path) {
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                lock => lock.at(&path)?,
            };
            lock.lock_shared().at(&path)?;
            if path.exists() {
                return Ok(Self { path, _lock: lock });
            }
        }
    }

    /// A place for an object in the directory.
    pub(crate) fn object(&self) -> PathBuf {
        self.path.join("x")
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        // The garbage collector removes what remains.
        let _ = remove(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::{XattrFlags, lsetxattr};
    use std::fs::Permissions;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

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

    #[test]
    fn what_is_freed_is_counted_once() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let tree = directory.path().join("tree");
        let mut path = tree.clone();
        let mut size = 0;
        for name in ["a", "b", "c", "d"] {
            fs::create_dir(&path).unwrap();
            // Not all file systems have small files in the directory.
            fs::write(path.join("file"), vec![1; 10_000]).unwrap();
            path.push(name);
        }
        fs::hard_link(tree.join("file"), directory.path().join("other")).unwrap();
        File::open(&tree).unwrap().sync_all().unwrap();
        rustix::fs::sync();
        let mut paths = vec![tree.clone()];
        while let Some(path) = paths.pop() {
            let metadata = path.symlink_metadata().unwrap();
            if metadata.is_dir() {
                paths.extend(fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().path()));
            }
            if metadata.is_dir() || metadata.nlink() == 1 {
                size += metadata.blocks() * 512;
            }
        }
        assert_eq!(remove(&tree).unwrap(), size);
    }
}
