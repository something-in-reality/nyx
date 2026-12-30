//! The store directory with its database.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, FileType};
use std::io::{self, Read};
use std::path::{self, Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;

use crate::database::{Database, Relation};
use crate::derivation::HashModulo;
use crate::error::IoContext as _;
use crate::lock::{self, LockFile};
use crate::roots::{self, TempRoots};
use crate::{
    Algorithm, ContentAddress, Derivation, Error, Hash, Hasher, Method, Outputs, PathInfo, Result,
    STORE_DIR, StorePath, nar, tree,
};

/// The version of the database that Nix 2.35 writes.
const SCHEMA: &str = "10";

/// A store: a directory of store paths and a database of those that are valid.
///
/// Other processes, Nix among them, may use the same store at the same time.
#[derive(Debug)]
pub struct Store {
    directory: PathBuf,
    state: PathBuf,
    database: Mutex<Database>,
    temp_roots: Mutex<Option<TempRoots>>,
    /// The hashes of the valid derivations that were added or read.
    modulo: Mutex<HashModulo>,
    /// Holds off a change of the database's schema.
    _big_lock: File,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Store {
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
            _big_lock: big_lock,
        })
    }

    pub(crate) fn database(&self) -> MutexGuard<'_, Database> {
        lock(&self.database)
    }

    pub(crate) fn store_dir(&self) -> &Path {
        &self.directory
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

    /// Whether `path` is complete and has its references.
    ///
    /// # Errors
    ///
    /// If the database cannot be read.
    pub fn is_valid(&self, path: &StorePath) -> Result<bool> {
        self.database().is_valid(path)
    }

    /// What is known about `path`, or `None` if it is not valid.
    ///
    /// # Errors
    ///
    /// If the database cannot be read.
    pub fn info(&self, path: &StorePath) -> Result<Option<PathInfo>> {
        self.database().info(path)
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

    /// The paths, those that they refer to, those that these refer to, and so on.
    ///
    /// # Errors
    ///
    /// If one of the paths is not valid, or the database cannot be read.
    pub fn closure(
        &self,
        paths: impl IntoIterator<Item = StorePath>,
    ) -> Result<BTreeSet<StorePath>> {
        let database = self.database();
        let mut remaining = Vec::new();
        for path in paths {
            if !database.is_valid(&path)? {
                return Err(Error::NotValid(path));
            }
            remaining.push(path);
        }
        let mut closure = BTreeSet::new();
        while let Some(path) = remaining.pop() {
            if !closure.contains(&path) {
                remaining.extend(database.related(&path, Relation::Reference)?);
                closure.insert(path);
            }
        }
        Ok(closure)
    }

    /// The derivation at `path`.
    ///
    /// # Errors
    ///
    /// If `path` is not a derivation, or cannot be read.
    pub fn derivation(&self, path: &StorePath) -> Result<Derivation> {
        let name = path.derivation_name().ok_or_else(|| Error::Path(path.to_string()))?;
        let file = self.real_path(path);
        Derivation::parse(name, &fs::read(&file).at(&file)?)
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
    /// Like every method that adds a path, it keeps the path as [`Store::add_temp_root`] does.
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

    /// Adds a regular file that is not executable, and returns its path.
    ///
    /// # Errors
    ///
    /// If `name` is not valid, a reference is not valid, or writing fails.
    pub fn add_text(
        &self,
        name: &str,
        contents: &[u8],
        references: BTreeSet<StorePath>,
    ) -> Result<StorePath> {
        let archive = nar::of_file(contents);
        let nar = (Hash::of(Algorithm::Sha256, &archive), archive.len() as u64);
        let hash = Hash::of(Algorithm::Sha256, contents);
        let address = ContentAddress { method: Method::Text, hash };
        let info = PathInfo::from_contents(name, address, references, nar)?;
        self.add(&info, archive.as_slice())?;
        Ok(info.path)
    }

    /// Adds the `.drv` file of a derivation, and returns its path.
    ///
    /// # Errors
    ///
    /// If an input is not valid, an output does not have the right path, or writing fails.
    pub fn add_derivation(&self, derivation: &Derivation) -> Result<StorePath> {
        let inputs = derivation.input_derivations.keys().chain(&derivation.input_sources);
        let name = format!("{}.drv", derivation.name);
        self.add_text(&name, &derivation.to_bytes()?, inputs.cloned().collect())
    }

    /// Adds a copy of the files at `source`, without those inside it for which `filter` returns
    /// `false`, and returns its path, which has no references.
    ///
    /// The path follows from the SHA-256 hash of what `method` says. The files do not change
    /// meanwhile, and `filter` is called once for each.
    ///
    /// # Errors
    ///
    /// If `name` is not valid, `filter` fails, or reading or writing fails.
    pub fn add_files<E: From<Error>>(
        &self,
        name: &str,
        source: &Path,
        method: Method,
        mut filter: impl FnMut(&Path, FileType) -> Result<bool, E>,
    ) -> Result<StorePath, E> {
        let mut excluded = HashSet::new();
        let mut hasher = Hasher::new(Algorithm::Sha256);
        let recorded = |path: &Path, kind| {
            let is_included = filter(path, kind)?;
            if !is_included {
                excluded.insert(path.to_owned());
            }
            Ok::<_, E>(is_included)
        };
        nar::dump_filtered(source, recorded, &mut hasher)?;
        let size = hasher.written();
        let nar_hash = hasher.finish();
        let hash = match method {
            Method::Nar => nar_hash,
            Method::Flat | Method::Text => hash_file(source, Algorithm::Sha256)?,
        };
        let address = ContentAddress { method, hash };
        let info = PathInfo::from_contents(name, address, BTreeSet::new(), (nar_hash, size))?;

        let (reader, writer) = io::pipe().map_err(Error::Stream)?;
        thread::scope(|scope| {
            // It ends early if the path is valid, and then nobody needs the archive.
            scope.spawn(|| {
                nar::dump_filtered(
                    source,
                    |path, _| Ok::<_, Error>(!excluded.contains(path)),
                    writer,
                )
            });
            self.add(&info, reader)
        })?;
        Ok(info.path)
    }

    /// Makes a path valid whose files are in the store with their final metadata; see
    /// [`canonicalize`](crate::canonicalize). Does nothing if it is valid.
    ///
    /// The caller has registered the path with [`Store::add_temp_root`] and locked it with
    /// [`Store::lock`] before the files existed, and `info` has the hash and the size of their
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
            (Method::Flat | Method::Text, algorithm) => hash_file(&file, algorithm)?,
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

    /// Makes `link` a link to `path`, which stays valid while the link exists.
    ///
    /// # Errors
    ///
    /// If `path` is not valid, something other than a link is at `link`, or writing fails.
    pub fn add_root(&self, link: &Path, path: &StorePath) -> Result<()> {
        self.add_temp_root(path)?;
        if !self.is_valid(path)? {
            return Err(Error::NotValid(path.clone()));
        }
        roots::add(&self.state, link, path)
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

/// The directories of the store paths and of the state.
fn directories(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = path::absolute(root).at(root)?;
    Ok((root.join(STORE_DIR.trim_start_matches('/')), root.join("nix/var/nix")))
}

/// The hash of a file, which is regular.
fn hash_file(path: &Path, algorithm: Algorithm) -> Result<Hash> {
    if !path.symlink_metadata().at(path)?.is_file() {
        return Err(Error::FileType(path.to_owned()));
    }
    let mut hasher = Hasher::new(algorithm);
    io::copy(&mut File::open(path).at(path)?, &mut hasher).at(path)?;
    Ok(hasher.finish())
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
