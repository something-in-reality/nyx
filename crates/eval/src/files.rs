//! The files that an evaluation reads, and the store objects that it makes.
//!
//! The objects are kept in memory until they are written to the store, and a path into one of them is read from there or
//! from the file that it was copied from.

use crate::{
    Settings,
    error::{Error, ErrorKind, Result, bail},
    path::as_path,
    source::Pos,
};
use indexmap::IndexMap;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use std::{
    borrow::Cow,
    collections::BTreeSet,
    fs::{self, FileType},
    io::{self, Write},
    path::{Path, PathBuf},
    ptr,
    sync::Arc,
};
use store::{Derivation, PathInfo, STORE_DIR, Signatures, Store, StorePath, nar};

/// The path of `<nix/fetchurl.nix>`, which no file can have.
pub(crate) const FETCHURL: &[u8] = b"/<nix>/fetchurl.nix";

/// A store object that the evaluation can read.
#[derive(Debug)]
pub(crate) enum Object {
    /// The file of a derivation that the evaluation made.
    Derivation(Box<Derivation>),
    /// A file with these contents.
    File { info: PathInfo, contents: Vec<u8> },
    /// A copy of a file or directory.
    Copy {
        info: PathInfo,
        /// What to copy, without a symbolic link in its path.
        source: PathBuf,
        /// The files in `source` that are left out.
        excluded: FxHashSet<PathBuf>,
    },
    /// An object that is in the store.
    Stored,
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

impl From<store::Kind> for Kind {
    fn from(kind: store::Kind) -> Self {
        match kind {
            store::Kind::File => Self::Regular,
            store::Kind::Directory => Self::Directory,
            store::Kind::Symlink => Self::Symlink,
            store::Kind::Other => Self::Unknown,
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

#[derive(Debug)]
pub(crate) struct Files {
    /// The objects by their paths, each after those that it refers to.
    objects: IndexMap<StorePath, Object, FxBuildHasher>,
    /// The copies of whole files and directories by their source.
    pub(crate) copies: FxHashMap<Vec<u8>, StorePath>,
    store: Option<Arc<dyn Store>>,
    /// Where the files of the store are.
    directory: PathBuf,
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

impl Object {
    /// What the store has to know about the object at `path`.
    fn info(&self, path: &StorePath) -> store::Result<PathInfo> {
        match self {
            Self::Derivation(derivation) => {
                PathInfo::of_text(path.name(), &derivation.to_bytes()?, derivation.references())
            }
            Self::File { info, .. } | Self::Copy { info, .. } => Ok(info.clone()),
            Self::Stored => Err(store::Error::NotValid(path.clone())),
        }
    }

    /// Writes the archive of an object that is not stored.
    fn write(&self, writer: &mut dyn Write) -> store::Result<()> {
        let contents = match self {
            Self::Derivation(derivation) => &derivation.to_bytes()?,
            Self::File { contents, .. } => contents,
            Self::Copy { source, excluded, .. } => {
                return nar::dump_filtered(source, |path, _| Ok(!excluded.contains(path)), writer);
            }
            Self::Stored => return Ok(()),
        };
        writer.write_all(&nar::of_file(contents)).map_err(store::Error::Stream)
    }
}

impl Files {
    pub(crate) fn new(settings: &Settings) -> Result<Self> {
        let store = settings.store.clone();
        let directory = match &store {
            None => Path::new(STORE_DIR),
            Some(store) => {
                let Some(directory) = store.directory() else {
                    bail!(Pos::NONE, "the store of an evaluation is not on another machine");
                };
                directory
            }
        };
        if let Some(builder) = &settings.builder
            && !store
                .as_ref()
                .is_some_and(|store| ptr::addr_eq(&raw const **store, builder.store()))
        {
            bail!(Pos::NONE, "the store of an evaluation is that of its builder");
        }
        Ok(Self {
            objects: IndexMap::default(),
            copies: FxHashMap::default(),
            directory: directory.to_owned(),
            store,
            is_pure: settings.is_pure,
        })
    }

    /// Adds an object that refers to nothing but earlier ones and valid paths.
    pub(crate) fn add(&mut self, path: StorePath, object: Object) {
        self.objects.entry(path).or_insert(object);
    }

    /// Lets a pure evaluation read a path of the store and what it refers to.
    pub(crate) fn add_stored(&mut self, path: StorePath) -> Result<()> {
        if let Some(store) = &self.store {
            for info in store.closure(&BTreeSet::from([path]))? {
                self.objects.entry(info.path).or_insert(Object::Stored);
            }
        }
        Ok(())
    }

    pub(crate) fn is_known(&self, path: &StorePath) -> bool {
        self.objects.contains_key(path)
    }

    /// Whether the evaluation has made `path`, or the store has it.
    pub(crate) fn is_valid(&self, path: &StorePath) -> Result<bool> {
        Ok(self.is_known(path)
            || self.store.as_ref().map_or(Ok(false), |store| store.is_valid(path))?)
    }

    /// The store paths that `path` refers to.
    fn references(&self, path: &StorePath) -> Result<BTreeSet<StorePath>> {
        Ok(match self.objects.get(path) {
            Some(Object::Derivation(derivation)) => derivation.references(),
            Some(Object::File { info, .. } | Object::Copy { info, .. }) => info.references.clone(),
            Some(Object::Stored) | None => {
                let info = self.store.as_ref().map_or(Ok(None), |store| store.info(path))?;
                info.map_or_default(|info| info.references)
            }
        })
    }

    /// The derivation at `path`, which the evaluation made or the store has.
    pub(crate) fn derivation(&self, path: &StorePath) -> store::Result<Derivation> {
        match (self.objects.get(path), &self.store) {
            (Some(Object::Derivation(derivation)), _) => Ok((**derivation).clone()),
            (_, Some(store)) => store.derivation(path),
            (_, None) => Err(store::Error::NotValid(path.clone())),
        }
    }

    /// Adds the objects to the store.
    pub(crate) fn write(&mut self) -> store::Result<()> {
        let Some(store) = &self.store else { return Ok(()) };
        // The objects that are not known to be stored, with those of them that each refers to.
        let mut new = FxHashMap::default();
        for (path, object) in &self.objects {
            let references = match object {
                Object::Derivation(derivation) => derivation.references(),
                Object::File { info, .. } | Object::Copy { info, .. } => info.references.clone(),
                Object::Stored => continue,
            };
            new.insert(path, references);
        }
        // What a valid path refers to is valid, too, so the store is asked about it only below an invalid one.
        let referenced: FxHashSet<_> = new.values().flatten().collect();
        let mut asked: BTreeSet<_> = new
            .keys()
            .filter(|path| !referenced.contains(**path))
            .map(|path| (*path).clone())
            .collect();
        let mut missing = FxHashSet::default();
        while !asked.is_empty() {
            let valid = store.valid(&asked)?;
            let invalid: Vec<_> = asked.difference(&valid).cloned().collect();
            missing.extend(invalid.iter().cloned());
            let below = invalid.iter().flat_map(|path| &new[path]);
            asked = below
                .filter(|path| new.contains_key(path) && !missing.contains(*path))
                .cloned()
                .collect();
        }
        let mut infos = Vec::new();
        for (path, object) in &self.objects {
            if missing.contains(path) {
                infos.push(object.info(path)?);
            }
        }
        store.add_all(&infos, Signatures::Checked, &mut |info, writer| {
            self.objects[&info.path].write(writer)
        })?;
        self.objects.values_mut().for_each(|object| *object = Object::Stored);
        Ok(())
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
        let is_in_store = path.starts_with(STORE_DIR.as_bytes());
        let Some((object, rest)) = (if is_in_store { store_path(path).ok() } else { None }) else {
            return Ok(if self.is_pure {
                Place::Forbidden
            } else {
                Place::Disk(Cow::Borrowed(as_path(path)))
            });
        };
        Ok(match self.objects.get(&object) {
            None if self.is_pure => Place::Forbidden,
            None | Some(Object::Stored) => Place::Disk(self.in_directory(path)),
            Some(Object::Copy { source, .. }) if rest.is_empty() => {
                Place::Disk(Cow::Borrowed(source))
            }
            Some(Object::Copy { source, excluded, .. }) => {
                let file = source.join(rest.trim_start_matches('/'));
                if file.ancestors().any(|file| excluded.contains(file)) {
                    Place::Nowhere
                } else {
                    Place::Disk(Cow::Owned(file))
                }
            }
            Some(_) if !rest.is_empty() => Place::Nowhere,
            Some(Object::File { contents, .. }) => Place::Memory(Cow::Borrowed(contents)),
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

    /// Where the store has the file with the store path `path`.
    fn in_directory<'f>(&self, path: &'f [u8]) -> Cow<'f, Path> {
        let path = as_path(path);
        match path.strip_prefix(STORE_DIR) {
            Ok(rest) if self.directory != Path::new(STORE_DIR) => {
                Cow::Owned(self.directory.join(rest))
            }
            _ => Cow::Borrowed(path),
        }
    }

    /// The path in the evaluation of the file `found`, to which a symbolic link leads from `path`.
    fn in_store(&self, path: &[u8], found: &Path) -> PathBuf {
        if let Ok((object, _)) = store_path(path)
            && let Some(Object::Copy { source, .. }) = self.objects.get(&object)
            && let Ok(rest) = found.strip_prefix(source)
        {
            return Path::new(&object.to_string()).components().chain(rest.components()).collect();
        }
        match found.strip_prefix(&self.directory) {
            Ok(rest) => Path::new(STORE_DIR).join(rest),
            Err(_) => found.to_owned(),
        }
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
