//! The files that an evaluation reads, and the store objects that it makes.
//!
//! Evaluation writes nothing. The objects are kept in memory, and a path into one of them is read from there or from
//! the file that it was copied from.

use crate::{
    Settings,
    error::{Error, ErrorKind, Result, bail},
    path::as_path,
    source::Pos,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fs::{self, FileType},
    io,
    path::{Path, PathBuf},
    rc::Rc,
};
use store::{Derivation, Store, StorePath};

/// The path of `<nix/fetchurl.nix>`, which no file can have.
pub(crate) const FETCHURL: &[u8] = b"/<nix>/fetchurl.nix";

/// A store object that an evaluation made.
#[derive(Debug)]
pub enum Object {
    /// The file of a derivation.
    Derivation(Box<Derivation>),
    /// A file of `toFile`.
    Text {
        /// The contents of the file.
        contents: Vec<u8>,
        /// The store paths that it refers to.
        references: BTreeSet<StorePath>,
    },
    /// A copy of a file or directory.
    Copy {
        /// What to copy, without a symbolic link in its path.
        source: PathBuf,
        /// The files in `source` that are left out.
        excluded: FxHashSet<PathBuf>,
    },
}

/// The type of a file, as `readFileType` returns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Regular,
    Directory,
    Symlink,
    Unknown,
}

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Regular => "regular",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::Unknown => "unknown",
        }
    }
}

impl From<FileType> for Kind {
    fn from(file_type: FileType) -> Self {
        if file_type.is_file() {
            Self::Regular
        } else if file_type.is_dir() {
            Self::Directory
        } else if file_type.is_symlink() {
            Self::Symlink
        } else {
            Self::Unknown
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Files {
    pub(crate) objects: BTreeMap<StorePath, Object>,
    /// The copies of whole files and directories by their source.
    pub(crate) copies: FxHashMap<Vec<u8>, StorePath>,
    stores: Vec<Rc<Store>>,
    is_pure: bool,
}

/// Where the contents of a path are.
pub(crate) enum Place<'f> {
    Disk(Cow<'f, Path>),
    Memory(Cow<'f, [u8]>),
    Nowhere,
    /// Where a pure evaluation cannot read.
    Forbidden,
}

impl Files {
    pub(crate) fn new(settings: &Settings) -> Self {
        Self { stores: settings.stores.clone(), is_pure: settings.is_pure, ..Self::default() }
    }

    /// Whether the evaluation has made `path`, or a store has it.
    pub(crate) fn is_valid(&self, path: &StorePath) -> Result<bool> {
        if self.objects.contains_key(path) {
            return Ok(true);
        }
        for store in &self.stores {
            if store.is_valid(path)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The store paths that `path` refers to.
    fn references(&self, path: &StorePath) -> Result<BTreeSet<StorePath>> {
        match self.objects.get(path) {
            Some(Object::Derivation(derivation)) => {
                let inputs = derivation.input_derivations.keys().chain(&derivation.input_sources);
                return Ok(inputs.cloned().collect());
            }
            Some(Object::Text { references, .. }) => return Ok(references.clone()),
            Some(Object::Copy { .. }) => return Ok(BTreeSet::new()),
            None => {}
        }
        for store in &self.stores {
            if let Some(info) = store.info(path)? {
                return Ok(info.references);
            }
        }
        Ok(BTreeSet::new())
    }

    /// The references of the store object with the file `path` that occur in its `contents`.
    pub(crate) fn references_in(&self, path: &[u8], contents: &[u8]) -> Result<Vec<StorePath>> {
        let Ok((object, _)) = store_path(path) else { return Ok(Vec::new()) };
        let mut references: Vec<_> = self.references(&object)?.into_iter().collect();
        references.retain(|reference| {
            memchr::memmem::find(contents, reference.hash_part().as_bytes()).is_some()
        });
        Ok(references)
    }

    pub(crate) fn place<'f>(&'f self, path: &'f [u8]) -> Result<Place<'f>> {
        if path == FETCHURL {
            return Ok(Place::Memory(Cow::Borrowed(include_bytes!("builtins/fetchurl.nix"))));
        }
        let disk =
            if self.is_pure { Place::Forbidden } else { Place::Disk(Cow::Borrowed(as_path(path))) };
        if self.objects.is_empty() || !path.starts_with(store::STORE_DIR.as_bytes()) {
            return Ok(disk);
        }
        let Some((object, rest)) =
            str::from_utf8(path).ok().and_then(|path| StorePath::split(path).ok())
        else {
            return Ok(disk);
        };
        Ok(match self.objects.get(&object) {
            None => disk,
            Some(Object::Copy { source, .. }) if rest.is_empty() => {
                Place::Disk(Cow::Borrowed(source))
            }
            Some(Object::Copy { source, excluded }) => {
                let file = source.join(rest.trim_start_matches('/'));
                if file.ancestors().any(|file| excluded.contains(file)) {
                    Place::Nowhere
                } else {
                    Place::Disk(Cow::Owned(file))
                }
            }
            Some(_) if !rest.is_empty() => Place::Nowhere,
            Some(Object::Text { contents, .. }) => Place::Memory(Cow::Borrowed(contents)),
            Some(Object::Derivation(derivation)) => {
                Place::Memory(Cow::Owned(derivation.to_bytes()?))
            }
        })
    }

    /// Whether a pure evaluation cannot read `path`.
    pub(crate) fn is_forbidden(&self, path: &[u8]) -> Result<bool> {
        Ok(matches!(self.place(path)?, Place::Forbidden))
    }

    pub(crate) fn read(&self, path: &[u8]) -> Result<Vec<u8>> {
        match self.place(path)? {
            Place::Memory(contents) => Ok(contents.into_owned()),
            Place::Disk(file) => fs::read(&file).map_err(|error| failure(path, &error)),
            Place::Nowhere => Err(failure(path, &io::ErrorKind::NotFound.into())),
            Place::Forbidden => Err(forbidden(path)),
        }
    }

    /// The type of the file at `path`, without following a symbolic link there.
    pub(crate) fn kind(&self, path: &[u8]) -> Result<Option<Kind>> {
        match self.place(path)? {
            Place::Memory(_) => Ok(Some(Kind::Regular)),
            Place::Disk(file) => match fs::symlink_metadata(&file) {
                Ok(metadata) => Ok(Some(metadata.file_type().into())),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(failure(path, &error)),
            },
            Place::Nowhere => Ok(None),
            Place::Forbidden => Err(forbidden(path)),
        }
    }

    pub(crate) fn is_directory(&self, path: &[u8]) -> Result<bool> {
        Ok(matches!(self.place(path)?, Place::Disk(file) if file.is_dir()))
    }

    /// The names and types of the files in a directory, in no order.
    pub(crate) fn entries(&self, path: &[u8]) -> Result<Vec<(Vec<u8>, Kind)>> {
        let directory = match self.place(path)? {
            Place::Disk(directory) => directory,
            Place::Forbidden => return Err(forbidden(path)),
            _ => return Err(failure(path, &io::ErrorKind::NotADirectory.into())),
        };
        let entries = fs::read_dir(&directory).and_then(|entries| {
            let entry = |entry: io::Result<fs::DirEntry>| {
                let entry = entry?;
                Ok((entry.file_name().into_encoded_bytes(), entry.file_type()?.into()))
            };
            entries.map(entry).collect::<io::Result<Vec<_>>>()
        });
        let mut entries = entries.map_err(|error| failure(path, &error))?;
        if self.objects.is_empty()
            || matches!(directory, Cow::Borrowed(file) if file == as_path(path))
        {
            return Ok(entries);
        }
        entries.retain(|(name, _)| {
            let entry = [path, b"/", name].concat();
            matches!(self.place(&entry), Ok(Place::Disk(_)))
        });
        Ok(entries)
    }

    /// The path without symbolic links.
    pub(crate) fn canonicalize(&self, path: &[u8]) -> Result<Vec<u8>> {
        match self.place(path)? {
            Place::Memory(_) => Ok(path.to_vec()),
            Place::Disk(file) => {
                let found = fs::canonicalize(&file).map_err(|error| failure(path, &error))?;
                Ok(self.in_store(path, &found).into_os_string().into_encoded_bytes())
            }
            Place::Nowhere => Err(failure(path, &io::ErrorKind::NotFound.into())),
            Place::Forbidden => Err(forbidden(path)),
        }
    }

    /// The store path of `found`, if `path` is in a copy and `found` in its source.
    fn in_store(&self, path: &[u8], found: &Path) -> PathBuf {
        if !self.objects.is_empty()
            && let Ok((object, _)) = store_path(path)
            && let Some(Object::Copy { source, .. }) = self.objects.get(&object)
            && let Ok(rest) = found.strip_prefix(source)
        {
            return Path::new(&object.to_string()).components().chain(rest.components()).collect();
        }
        found.to_owned()
    }

    /// The file that `import path` evaluates.
    pub(crate) fn resolve_expression(&self, path: &[u8]) -> Result<Vec<u8>> {
        let resolved = self.canonicalize(path)?;
        if self.is_directory(&resolved)? {
            return self.canonicalize(&[&*resolved, b"/default.nix"].concat());
        }
        Ok(resolved)
    }
}

#[cold]
fn failure(path: &[u8], error: &io::Error) -> Error {
    let error = store::Error::Io {
        path: as_path(path).to_owned(),
        source: io::Error::other(error.to_string()),
    };
    error.into()
}

#[cold]
fn forbidden(path: &[u8]) -> Error {
    let message = format!("a pure evaluation cannot read '{}'", String::from_utf8_lossy(path));
    Error::new(ErrorKind::Evaluation, Pos::NONE, message)
}

impl From<store::Error> for Error {
    fn from(error: store::Error) -> Self {
        Self::new(ErrorKind::Evaluation, Pos::NONE, error.to_string())
    }
}

/// The store path as a string of the language.
pub(crate) fn store_path(path: &[u8]) -> Result<(StorePath, &str)> {
    let Ok(text) = str::from_utf8(path) else {
        bail!(Pos::NONE, "'{}' is not in the store", String::from_utf8_lossy(path));
    };
    Ok(StorePath::split(text)?)
}
