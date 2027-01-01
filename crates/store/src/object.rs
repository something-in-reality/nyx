//! Objects in the file system, which nobody can replace by a link while they are used.
//!
//! A tree may belong to a builder, or to one who has open directories of it. So an object is a name in an open directory
//! and not a path, and nothing here follows a link at that name.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::{io, vec};

use nix::sys::stat::{FchmodatFlags, Mode, fchmodat};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Gid, OFlags, Stat, Timestamps, Uid, chownat, openat, readlinkat,
    renameat, statat, unlinkat, utimensat,
};
use rustix::io::Errno;

use crate::error::IoContext as _;
use crate::{Error, Result};

/// The length of the longest path that the system accepts.
const PATH_MAX: usize = 4096;

/// The type of an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A directory.
    Directory,
    /// A regular file.
    File,
    /// A symbolic link.
    Symlink,
    /// Something that the store cannot have, such as a device.
    Other,
}

impl Kind {
    /// The name that `readFileType` has for the type.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Directory => "directory",
            Self::File => "regular",
            Self::Symlink => "symlink",
            Self::Other => "unknown",
        }
    }
}

impl From<fs::FileType> for Kind {
    fn from(kind: fs::FileType) -> Self {
        if kind.is_file() {
            Self::File
        } else if kind.is_dir() {
            Self::Directory
        } else if kind.is_symlink() {
            Self::Symlink
        } else {
            Self::Other
        }
    }
}

impl From<FileType> for Kind {
    fn from(kind: FileType) -> Self {
        match kind {
            FileType::Directory => Self::Directory,
            FileType::RegularFile => Self::File,
            FileType::Symlink => Self::Symlink,
            _ => Self::Other,
        }
    }
}

/// The type in what the system says about an object.
pub(crate) fn kind(stat: &Stat) -> Kind {
    FileType::from_raw_mode(stat.st_mode).into()
}

/// The permissions in what the system says about an object.
pub(crate) fn mode(stat: &Stat) -> Mode {
    Mode::from_bits_truncate(stat.st_mode)
}

/// An open directory with the names and the types of its entries.
#[derive(Debug)]
pub(crate) struct Contents {
    pub(crate) file: OwnedFd,
    pub(crate) entries: Vec<(OsString, Kind)>,
}

/// A name in an open directory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Object<'a> {
    pub(crate) directory: BorrowedFd<'a>,
    pub(crate) name: &'a OsStr,
    /// Where it is, for errors.
    pub(crate) path: &'a Path,
}

impl Object<'_> {
    fn at<T>(&self, result: Result<T, Errno>) -> Result<T> {
        result.map_err(io::Error::from).at(self.path)
    }

    pub(crate) fn stat(&self) -> Result<Stat> {
        self.at(statat(self.directory, self.name, AtFlags::SYMLINK_NOFOLLOW))
    }

    /// Opens a regular file.
    pub(crate) fn open_file(&self) -> Result<File> {
        // One that has become a pipe meanwhile does not wait for a writer.
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY;
        let file = File::from(self.open(flags)?);
        if file.metadata().at(self.path)?.is_file() {
            Ok(file)
        } else {
            Err(Error::FileType(self.path.to_owned()))
        }
    }

    pub(crate) fn open_directory(&self) -> Result<Contents> {
        let file = self.open(OFlags::RDONLY | OFlags::DIRECTORY)?;
        let mut entries = Vec::new();
        for entry in self.at(Dir::read_from(&file))? {
            let entry = self.at(entry)?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            let kind = match entry.file_type() {
                FileType::Unknown => {
                    let stat = statat(&file, name, AtFlags::SYMLINK_NOFOLLOW);
                    kind(&self.at(stat)?)
                }
                kind => kind.into(),
            };
            entries.push((name.to_owned(), kind));
        }
        Ok(Contents { file, entries })
    }

    fn open(&self, flags: OFlags) -> Result<OwnedFd> {
        let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        self.at(openat(self.directory, self.name, flags, rustix::fs::Mode::empty()))
    }

    pub(crate) fn read_link(&self) -> Result<OsString> {
        let target = self.at(readlinkat(self.directory, self.name, Vec::new()))?;
        Ok(OsString::from_vec(target.into_bytes()))
    }

    pub(crate) fn set_owner(&self, user: Uid, group: Gid) -> Result<()> {
        let flags = AtFlags::SYMLINK_NOFOLLOW;
        self.at(chownat(self.directory, self.name, Some(user), Some(group), flags))
    }

    pub(crate) fn set_mode(&self, mode: Mode) -> Result<()> {
        let flags = FchmodatFlags::NoFollowSymlink;
        fchmodat(self.directory, self.name, mode, flags).map_err(io::Error::from).at(self.path)
    }

    pub(crate) fn set_times(&self, times: &Timestamps) -> Result<()> {
        self.at(utimensat(self.directory, self.name, times, AtFlags::SYMLINK_NOFOLLOW))
    }

    /// Removes the flags that the owner of a file may set on macOS. With one such as `uchg`, nobody can change the file.
    #[cfg(target_os = "macos")]
    #[expect(unsafe_code, reason = "no crate has a call for a name in an open directory")]
    pub(crate) fn remove_flags(&self, stat: &Stat) -> Result<()> {
        use std::ffi::CString;
        use std::os::fd::AsRawFd as _;

        // The contents of a file that the system has compressed are in its attributes, and this flag says so.
        let mut flags = stat.st_flags & (!libc::UF_SETTABLE | libc::UF_COMPRESSED);
        if flags == stat.st_flags {
            return Ok(());
        }
        let name = CString::new(self.name.as_bytes()).map_err(io::Error::from).at(self.path)?;
        let mut attributes = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_FLAGS,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        // SAFETY: the name ends with a zero, `flags` has the size and the type of the one attribute in the list, and all
        // live until the call returns.
        let status = unsafe {
            libc::setattrlistat(
                self.directory.as_raw_fd(),
                name.as_ptr(),
                (&raw mut attributes).cast(),
                (&raw mut flags).cast(),
                size_of::<u32>(),
                libc::FSOPT_NOFOLLOW,
            )
        };
        if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()).at(self.path) }
    }

    /// Does nothing, as files have no flags here.
    #[cfg(not(target_os = "macos"))]
    #[expect(clippy::unnecessary_wraps, clippy::unused_self, reason = "macOS has them")]
    pub(crate) const fn remove_flags(&self, _: &Stat) -> Result<()> {
        Ok(())
    }

    /// A path that is short and leads to the object through the open directory, for calls that need one.
    #[cfg(target_os = "linux")]
    pub(crate) fn short_path(&self) -> PathBuf {
        use std::os::fd::AsRawFd as _;

        Path::new("/proc/self/fd").join(self.directory.as_raw_fd().to_string()).join(self.name)
    }

    /// The path. Nobody can replace a directory on it, as a sandbox of this system has no network.
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn short_path(&self) -> PathBuf {
        self.path.to_owned()
    }

    /// Removes the object, which is an empty directory if `is_directory`. It may be gone already.
    pub(crate) fn remove(&self, is_directory: bool) -> Result<()> {
        let flags = if is_directory { AtFlags::REMOVEDIR } else { AtFlags::empty() };
        match unlinkat(self.directory, self.name, flags) {
            Err(Errno::NOENT) => Ok(()),
            result => self.at(result),
        }
    }

    /// Moves the object to `name` in another directory. Returns whether it has, and not because something is there.
    pub(crate) fn rename(&self, directory: BorrowedFd<'_>, name: &str) -> Result<bool> {
        match renameat(self.directory, self.name, directory, name) {
            Err(Errno::EXIST | Errno::NOTEMPTY | Errno::NOTDIR) => Ok(false),
            result => self.at(result).map(|()| true),
        }
    }
}

/// An object and all in it, each directory before its entries.
#[derive(Debug)]
pub(crate) struct Tree {
    /// The directory with the object, and the directories inside it that lead to the current one, each with the names
    /// that follow.
    directories: Vec<(OwnedFd, vec::IntoIter<OsString>)>,
    /// The path of the current object, for errors.
    path: PathBuf,
    current: Option<OsString>,
}

/// What comes next in a [`Tree`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// [`Tree::object`] is the next one. If it is a directory, [`Tree::enter`] lets its entries follow.
    Object,
    /// All entries of a directory that was entered have been there.
    End,
}

impl Tree {
    pub(crate) fn new(path: &Path) -> Result<Self> {
        let (parent, name) = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => (parent, name),
            // The root, or a path that ends with `..`.
            _ => (path, OsStr::new(".")),
        };
        let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let directory = openat(CWD, parent, flags, rustix::fs::Mode::empty());
        let directory = directory.map_err(io::Error::from).at(parent)?;
        let names = vec![name.to_owned()].into_iter();
        Ok(Self { directories: vec![(directory, names)], path: parent.to_owned(), current: None })
    }

    pub(crate) fn next(&mut self) -> Option<Step> {
        if self.current.take().is_some() {
            self.path.pop();
        }
        if let Some(name) = self.directories.last_mut()?.1.next() {
            self.path.push(&name);
            self.current = Some(name);
            return Some(Step::Object);
        }
        self.directories.pop();
        if self.directories.is_empty() {
            return None;
        }
        self.path.pop();
        Some(Step::End)
    }

    /// The current object, after [`Step::Object`].
    pub(crate) fn object(&self) -> Object<'_> {
        Object {
            directory: self.directories.last().expect("the parent of an object").0.as_fd(),
            name: self.current.as_deref().expect("an object"),
            path: &self.path,
        }
    }

    /// Whether the current object, or the directory that has ended, is in another one of the tree.
    pub(crate) fn is_inside(&self) -> bool {
        self.directories.len() > 1
    }

    /// Lets the entries `names` of `directory`, the current object, follow.
    pub(crate) fn enter(&mut self, directory: OwnedFd, names: Vec<OsString>) -> Result<()> {
        if self.path.as_os_str().len() >= PATH_MAX {
            // Nobody could open its entries, and the number of open directories stays within bounds.
            return Err(io::Error::from(Errno::NAMETOOLONG)).at(&self.path);
        }
        self.current = None;
        self.directories.push((directory, names.into_iter()));
        Ok(())
    }
}
