//! A store directory with its database.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::panic::resume_unwind;
use std::path::{self, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;

use crate::database::Database;
use crate::derivation::HashModulo;
use crate::error::IoContext as _;
use crate::lock::{self, LockFile};
use crate::roots::{self, TempRoots};
use crate::{
    Algorithm, ContentAddress, Error, Hash, Hasher, Method, Outputs, PathInfo, PublicKey, Result,
    STORE_DIR, Signatures, Store, StorePath, WriteArchive, nar, tree,
};

/// The version of the database that Nix 2.35 writes.
const SCHEMA: &str = "10";

/// A directory of store paths and a database of those that are valid.
///
/// Other processes, Nix among them, may use the same store at the same time.
#[derive(Debug)]
pub struct LocalStore {
    directory: PathBuf,
    state: PathBuf,
    database: Mutex<Database>,
    temp_roots: Mutex<Option<TempRoots>>,
    /// The hashes of the valid derivations that were added or read.
    modulo: Mutex<HashModulo>,
    keys: Vec<PublicKey>,
    /// Holds off a change of the database's schema.
    _big_lock: File,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LocalStore {
    /// Opens the store below `root`, which is `/` for that of the system, and creates it if it
    /// does not exist.
    ///
    /// Its store paths are the same for every root.
    ///
    /// # Errors
    ///
    /// If the store cannot be created or read, or has another version.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let (directory, state) = directories(root.as_ref())?;
        let links = directory.join(".links");
        let state_dirs = ["db", "gc-socket", "gcroots/auto", "profiles", "temproots"];
        for directory in state_dirs.map(|name| state.join(name)).iter().chain([&links]) {
            fs::create_dir_all(directory).at(directory)?;
        }
        let big_lock = lock::open(&state.join("db/big-lock"))?;
        let schema = state.join("db/schema");
        while !schema.try_exists().at(&schema)? {
            if big_lock.try_lock().is_err() {
                // Another process creates the store.
                big_lock.lock_shared().at(&schema)?;
                big_lock.unlock().at(&schema)?;
            } else if !schema.try_exists().at(&schema)? {
                Database::create(&state.join("db/db.sqlite"))?;
                fs::write(&schema, SCHEMA).at(&schema)?;
            }
        }
        Self::open_existing(directory, state, big_lock, false)
    }

    /// Opens the store below `root` to read it. Operations that change it fail.
    ///
    /// # Errors
    ///
    /// If the store cannot be read, or has another version.
    pub fn open_read_only(root: impl AsRef<Path>) -> Result<Self> {
        let (directory, state) = directories(root.as_ref())?;
        let path = state.join("db/big-lock");
        let big_lock = File::open(&path).at(&path)?;
        Self::open_existing(directory, state, big_lock, true)
    }

    fn open_existing(
        directory: PathBuf,
        state: PathBuf,
        big_lock: File,
        is_read_only: bool,
    ) -> Result<Self> {
        let schema = state.join("db/schema");
        big_lock.lock_shared().at(&schema)?;
        let version = fs::read_to_string(&schema).at(&schema)?;
        if version != SCHEMA {
            return Err(Error::Schema(version));
        }
        Ok(Self {
            database: Mutex::new(Database::open(&state.join("db/db.sqlite"), is_read_only)?),
            directory,
            state,
            temp_roots: Mutex::default(),
            modulo: Mutex::default(),
            keys: Vec::new(),
            _big_lock: big_lock,
        })
    }

    pub(crate) fn database(&self) -> MutexGuard<'_, Database> {
        lock(&self.database)
    }

    pub(crate) fn store_dir(&self) -> &Path {
        &self.directory
    }

    /// Adds `keys` to those whose signatures [`Signatures::Checked`] accepts, which are none after
    /// opening.
    #[must_use]
    pub fn with_keys(mut self, keys: impl IntoIterator<Item = PublicKey>) -> Self {
        self.keys.extend(keys);
        self
    }

    /// The directory of the database, the roots and the files with which processes agree:
    /// `nix/var/nix` below the root.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state
    }

    /// Where the files of `path` are. It differs from `path` if the root is not `/`.
    #[must_use]
    pub fn real_path(&self, path: &StorePath) -> PathBuf {
        self.directory.join(path.base_name())
    }

    /// The valid path with the given [`StorePath::hash_part`].
    ///
    /// # Errors
    ///
    /// If the database cannot be read.
    pub fn find(&self, hash_part: &str) -> Result<Option<StorePath>> {
        self.database().find(hash_part)
    }

    /// All valid paths.
    ///
    /// # Errors
    ///
    /// If the database cannot be read.
    pub fn paths(&self) -> Result<BTreeSet<StorePath>> {
        self.database().valid_paths()
    }

    /// Waits until no other process or thread creates the files of `path`, and keeps others from it
    /// while the result exists.
    ///
    /// # Errors
    ///
    /// If the lock file cannot be created.
    pub fn lock(&self, path: &StorePath) -> Result<LockFile> {
        LockFile::acquire(self.directory.join(format!("{}.lock", path.base_name())))
    }

    /// Adds an object with the given contents. Does nothing if its path is valid.
    ///
    /// Like every method that adds a path, it keeps the path as [`LocalStore::add_temp_root`] does.
    ///
    /// # Errors
    ///
    /// If `archive` does not have the hash, the size and the content address of `info`, a
    /// reference is not valid, or writing fails.
    pub fn add(&self, info: &PathInfo, archive: impl Read) -> Result<()> {
        self.add_temp_root(&info.path)?;
        if self.is_valid(&info.path)? {
            return Ok(());
        }
        let path = self.real_path(&info.path);
        let _lock = self.lock(&info.path)?;
        if self.is_valid(&info.path)? {
            return Ok(());
        }
        tree::remove(&path)?;
        let mut hasher = Hasher::new(Algorithm::Sha256);
        let archive =
            Tee { reader: archive.take(info.nar_size.saturating_add(1)), hasher: &mut hasher };
        nar::restore(archive, &path)?;
        if hasher.written() != info.nar_size || hasher.finish() != info.nar_hash {
            return Err(Error::Contents(info.path.clone()));
        }
        tree::canonicalize(&path)?;
        self.register(info)
    }

    /// Makes a path valid whose files are in the store with their final metadata; see
    /// [`canonicalize`](crate::canonicalize). Does nothing if it is valid.
    ///
    /// The caller has registered the path with [`LocalStore::add_temp_root`] and locked it with
    /// [`LocalStore::lock`] before the files existed, and `info` has the hash and the size of their
    /// archive.
    ///
    /// # Errors
    ///
    /// If the files do not have the content address of `info`, a reference is not valid, or the
    /// path is a derivation and an output does not have the right path.
    pub fn register(&self, info: &PathInfo) -> Result<()> {
        if let Some(address) = &info.content_address
            && !self.has_content_address(info, address)?
        {
            return Err(Error::Contents(info.path.clone()));
        }
        let mut outputs = Vec::new();
        if info.path.derivation_name().is_some() {
            let derivation = self.derivation(&info.path)?;
            let mut modulo = lock(&self.modulo);
            if let Outputs::InputAddressed(paths) = &derivation.outputs {
                let names = paths.keys().map(String::as_str);
                let expected =
                    modulo.output_paths(&derivation, names, |path| self.derivation(path))?;
                if *paths != expected {
                    return Err(Error::Contents(info.path.clone()));
                }
            }
            modulo.insert(&derivation, |path| self.derivation(path))?;
            let paths = derivation.output_paths()?;
            outputs = paths.into_iter().map(|(name, path)| (name.to_owned(), path)).collect();
        }
        self.database().register(info, &outputs)
    }

    fn has_content_address(&self, info: &PathInfo, address: &ContentAddress) -> Result<bool> {
        let path = StorePath::from_contents(info.path.name(), address, &info.references)?;
        let file = self.real_path(&info.path);
        let hash = match (address.method, address.hash.algorithm()) {
            (Method::Nar, Algorithm::Sha256) => info.nar_hash,
            (Method::Nar, algorithm) => {
                let mut hasher = Hasher::new(algorithm);
                nar::dump(&file, &mut hasher)?;
                hasher.finish()
            }
            (Method::Flat | Method::Text, algorithm) => Hash::of_file(algorithm, &file)?,
        };
        Ok(path == info.path && hash == address.hash)
    }

    /// Keeps `path` from garbage collection until this store is closed, whether it is valid or
    /// not.
    ///
    /// A path that is valid after the call stays valid.
    ///
    /// # Errors
    ///
    /// If the files with which processes agree on this cannot be written.
    pub fn add_temp_root(&self, path: &StorePath) -> Result<()> {
        let mut temp_roots = lock(&self.temp_roots);
        match &mut *temp_roots {
            Some(temp_roots) => temp_roots.add(path),
            None => temp_roots.insert(TempRoots::new(&self.state)?).add(path),
        }
    }

    /// The valid paths that something outside the store uses, each with a file that shows it.
    ///
    /// # Errors
    ///
    /// If the links, the files of the processes or the database cannot be read.
    pub fn roots(&self) -> Result<BTreeSet<(StorePath, PathBuf)>> {
        let mut roots = roots::find(&self.state)?;
        let valid = self.paths()?;
        roots.retain(|(path, _)| valid.contains(path));
        Ok(roots)
    }
}

impl Store for LocalStore {
    fn directory(&self) -> Option<&Path> {
        Some(&self.directory)
    }

    fn valid(&self, paths: &BTreeSet<StorePath>) -> Result<BTreeSet<StorePath>> {
        let database = self.database();
        let mut valid = BTreeSet::new();
        for path in paths {
            if database.is_valid(path)? {
                valid.insert(path.clone());
            }
        }
        Ok(valid)
    }

    fn info(&self, path: &StorePath) -> Result<Option<PathInfo>> {
        self.database().info(path)
    }

    fn archive(&self, path: &StorePath, writer: &mut (dyn Write + Send)) -> Result<()> {
        nar::dump(&self.real_path(path), writer)
    }

    fn add_all(
        &self,
        objects: &[PathInfo],
        signatures: Signatures,
        write: &mut WriteArchive<'_>,
    ) -> Result<()> {
        for info in objects {
            self.add_temp_root(&info.path)?;
            if self.is_valid(&info.path)? {
                continue;
            }
            if signatures == Signatures::Checked && !info.is_trusted(&self.keys) {
                return Err(Error::Untrusted(info.path.clone()));
            }
            let (reader, writer) = io::pipe().map_err(Error::Stream)?;
            let (written, added) = thread::scope(|scope| {
                let written = scope.spawn(|| write(info, &mut { writer }));
                let added = self.add(info, reader);
                (written.join().unwrap_or_else(|panic| resume_unwind(panic)), added)
            });
            match written {
                // The archive ends early because of this error.
                Err(error) if added.is_err() && !is_broken_pipe(&error) => return Err(error),
                _ => added?,
            }
        }
        Ok(())
    }

    fn add_root(&self, link: &Path, path: &StorePath) -> Result<()> {
        self.add_temp_root(path)?;
        if !self.is_valid(path)? {
            return Err(Error::NotValid(path.clone()));
        }
        roots::add(&self.state, link, path)
    }
}

/// Whether nobody reads what is written.
fn is_broken_pipe(error: &Error) -> bool {
    matches!(error, Error::Stream(error) | Error::Io { source: error, .. }
        if error.kind() == io::ErrorKind::BrokenPipe)
}

/// The directories of the store paths and of the state.
fn directories(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = path::absolute(root).at(root)?;
    Ok((root.join(STORE_DIR.trim_start_matches('/')), root.join("nix/var/nix")))
}

/// Hashes what is read.
struct Tee<'a, R> {
    reader: R,
    hasher: &'a mut Hasher,
}

impl<R: Read> Read for Tee<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let length = self.reader.read(buffer)?;
        self.hasher.update(&buffer[..length]);
        Ok(length)
    }
}
