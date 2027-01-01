//! A store directory with its database.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use crate::database::{Database, Relation};
use crate::derivation::HashModulo;
use crate::error::IoContext as _;
use crate::garbage::FreeSpace;
use crate::lock::{self, LockFile};
use crate::roots::{self, TempRoots};
use crate::tree::{self, Temporary};
use crate::{
    Algorithm, ContentAddress, Dead, Derivation, Error, Garbage, GarbageOptions, Hash, Hasher,
    Manage, Method, Outputs, PathInfo, PublicKey, Result, STATE_DIR, STORE_DIR, Signature,
    Signatures, Store, StorePath, WriteArchive, nar, with_archives,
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
    is_read_only: bool,
    temp_roots: Mutex<Option<TempRoots>>,
    /// The hashes of the valid derivations that were added or read.
    modulo: Mutex<HashModulo>,
    keys: Vec<PublicKey>,
    pub(crate) free_space: Option<FreeSpace>,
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
        fs::create_dir_all(&root).at(root.as_ref())?;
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
        let store = Self::open_existing(directory, state, big_lock, false)?;
        store.reserve_space();
        Ok(store)
    }

    /// Opens the store below `root` to read it. Operations that change it fail, and it keeps no path from garbage
    /// collection.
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
            is_read_only,
            directory,
            state,
            temp_roots: Mutex::default(),
            modulo: Mutex::default(),
            keys: Vec::new(),
            free_space: None,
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

    /// Whether an object has a signature by a key that this store trusts, or a content address.
    pub(crate) fn trusts(&self, info: &PathInfo) -> bool {
        info.is_trusted(&self.keys)
    }

    fn check_signatures(&self, info: &PathInfo, signatures: Signatures) -> Result<()> {
        if signatures == Signatures::Ignored || self.trusts(info) {
            Ok(())
        } else {
            Err(Error::Untrusted(info.path.clone()))
        }
    }

    /// The directory of the database, the roots and the files with which processes agree:
    /// [`STATE_DIR`] below the root.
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

    /// When `path` became valid, or `None` if it is not.
    ///
    /// # Errors
    ///
    /// If the database cannot be read.
    pub fn registration_time(&self, path: &StorePath) -> Result<Option<SystemTime>> {
        let time = self.database().time(path)?.and_then(|time| u64::try_from(time).ok());
        Ok(time.map(|time| SystemTime::UNIX_EPOCH + Duration::from_secs(time)))
    }

    /// Adds `signatures` to those of a valid path, whether or not a key of the store made them.
    ///
    /// # Errors
    ///
    /// If `path` is not valid, or the database cannot be written.
    pub fn add_signatures(&self, path: &StorePath, signatures: &[Signature]) -> Result<()> {
        self.database().sign(path, signatures)
    }

    /// Keeps the store path to which `link` leads, as long as it does so.
    ///
    /// # Errors
    ///
    /// If writing fails.
    pub fn add_indirect_root(&self, link: &Path) -> Result<()> {
        roots::add_indirect(&self.state, link)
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
    /// If the object has no signature that `signatures` requires, whether or not the path is valid,
    /// `archive` does not have the hash, the size and the content address of `info`, a reference is
    /// not valid, or writing fails.
    pub fn add(&self, info: &PathInfo, signatures: Signatures, archive: impl Read) -> Result<()> {
        self.check_signatures(info, signatures)?;
        if self.is_valid(&info.path)? {
            return Ok(());
        }
        for reference in &info.references {
            self.add_temp_root(reference)?;
        }
        self.make_space(format_args!("adding {}", info.path))?;
        let _lock = self.lock(&info.path)?;
        if self.is_valid(&info.path)? {
            return Ok(());
        }
        let aside = Temporary::new(&self.directory)?;
        let files = aside.object();
        let mut hasher = Hasher::new(Algorithm::Sha256);
        let archive =
            Tee { reader: archive.take(info.nar_size.saturating_add(1)), hasher: &mut hasher };
        nar::restore(archive, &files)?;
        if hasher.written() != info.nar_size || hasher.finish() != info.nar_hash {
            return Err(Error::Contents(info.path.clone()));
        }
        self.install(info, &files)
    }

    /// Adds an object whose path follows from its contents, and returns what is known about it.
    ///
    /// `contents` is an archive if `method` is [`Method::Nar`], and otherwise the contents of a
    /// regular file that is not executable.
    ///
    /// # Errors
    ///
    /// If `name` is not valid, the content address cannot have the references, `contents` is not
    /// an archive, or reading or writing fails.
    pub fn add_contents(
        &self,
        name: &str,
        (method, algorithm): (Method, Algorithm),
        references: BTreeSet<StorePath>,
        contents: impl Read,
    ) -> Result<PathInfo> {
        self.make_space(format_args!("adding {name}"))?;
        let aside = Temporary::new(&self.directory)?;
        let files = aside.object();
        let mut hasher = Hasher::new(algorithm);
        let mut contents = Tee { reader: contents, hasher: &mut hasher };
        if method == Method::Nar {
            nar::restore(contents, &files)?;
        } else {
            let mut file = File::create_new(&files).at(&files)?;
            io::copy(&mut contents, &mut file).map_err(Error::Stream)?;
        }
        let size = hasher.written();
        let hash = hasher.finish();
        let nar = if method == Method::Nar && algorithm == Algorithm::Sha256 {
            (hash, size)
        } else {
            nar::hash(&files)?
        };
        let info = PathInfo::from_contents(name, ContentAddress { method, hash }, references, nar)?;
        self.add_temp_root(&info.path)?;
        for reference in &info.references {
            self.add_temp_root(reference)?;
        }
        let _lock = self.lock(&info.path)?;
        if !self.is_valid(&info.path)? {
            self.install(&info, &files)?;
        }
        Ok(info)
    }

    /// Makes a path valid, and moves its files there from `files`, a place in the store that only the caller changes.
    /// The files are not at the path before they are complete and checked.
    ///
    /// They are on the disk before the path is valid, so that they are still there after a loss of power, unless they are
    /// a derivation or another text. An evaluation adds many of these, for each of which this would take 20 ms.
    ///
    /// Nothing asks for a signature here, unlike in [`LocalStore::add`]: the caller vouches for the path. It has
    /// registered the path with [`LocalStore::add_temp_root`] and locked it with [`LocalStore::lock`], it is not valid,
    /// and `info` has the hash and the size of the archive of the files.
    ///
    /// # Errors
    ///
    /// If the files do not have the content address of `info`, a reference is not valid, the path is a derivation and an
    /// output does not have the right path, or moving the files fails.
    pub fn install(&self, info: &PathInfo, files: &Path) -> Result<()> {
        tree::canonicalize(files)?;
        let outputs = self.check(info, files)?;
        let path = self.real_path(&info.path);
        tree::install(files, &path)?;
        let is_text = |address: &ContentAddress| address.method == Method::Text;
        if !info.content_address.as_ref().is_some_and(is_text) {
            tree::sync(&self.directory)?;
        }
        self.database().register(info, &outputs).inspect_err(|_| {
            // The garbage collector removes what remains.
            let _ = tree::remove(&path);
        })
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
    /// If there are no files, they do not have the content address of `info`, a reference is not valid, or the
    /// path is a derivation and an output does not have the right path.
    pub(crate) fn register(&self, info: &PathInfo) -> Result<()> {
        let files = self.real_path(&info.path);
        files.symlink_metadata().at(&files)?;
        let outputs = self.check(info, &files)?;
        self.database().register(info, &outputs)
    }

    /// Checks that `files` can be what `info` says, apart from the hash of their archive. Returns the outputs if they
    /// are a derivation.
    fn check(&self, info: &PathInfo, files: &Path) -> Result<Vec<(String, StorePath)>> {
        if let Some(address) = &info.content_address
            && !has_content_address(info, files, address)?
        {
            return Err(Error::Contents(info.path.clone()));
        }
        let Some(name) = info.path.derivation_name() else { return Ok(Vec::new()) };
        let mut archive = Vec::new();
        nar::dump(files, &mut archive)?;
        let derivation = Derivation::parse(name, nar::contents(&archive)?)?;
        // The files of a path that is not valid may be anything.
        let input = |path: &StorePath| {
            if self.is_valid(path)? {
                self.derivation(path)
            } else {
                Err(Error::NotValid(path.clone()))
            }
        };
        let mut modulo = lock(&self.modulo);
        if let Outputs::InputAddressed(paths) = &derivation.outputs {
            let names = paths.keys().map(String::as_str);
            if *paths != modulo.output_paths(&derivation, names, input)? {
                return Err(Error::Contents(info.path.clone()));
            }
        }
        if derivation.path()? != info.path {
            return Err(Error::Contents(info.path.clone()));
        }
        modulo.insert(&derivation, input)?;
        let paths = derivation.output_paths()?;
        Ok(paths.into_iter().map(|(name, path)| (name.to_owned(), path)).collect())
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

    /// Keeps a path that is about to be read, unless this store is read only.
    fn keep(&self, path: &StorePath) -> Result<()> {
        if self.is_read_only { Ok(()) } else { self.add_temp_root(path) }
    }

    /// The file with the paths that this store has registered with [`Self::add_temp_root`].
    pub(crate) fn temp_roots_file(&self) -> Option<PathBuf> {
        lock(&self.temp_roots).as_ref().map(|roots| roots.path().to_owned())
    }
}

impl Manage for LocalStore {
    fn paths(&self) -> Result<BTreeSet<StorePath>> {
        self.database().valid_paths()
    }

    fn related(&self, path: &StorePath, relation: Relation) -> Result<BTreeSet<StorePath>> {
        Ok(self.database().related(path, relation)?.into_iter().collect())
    }

    fn roots(&self) -> Result<BTreeSet<(StorePath, PathBuf)>> {
        let mut roots = roots::find(&self.state, &mut Vec::new())?;
        let valid = self.paths()?;
        roots.retain(|(path, _)| valid.contains(path));
        Ok(roots)
    }

    fn dead_paths(&self, options: GarbageOptions) -> Result<Dead> {
        self.dead(options)
    }

    fn collect_garbage(&self, options: GarbageOptions) -> Result<Garbage> {
        self.collect(&self.lock_collections()?, options)
    }

    fn delete(&self, paths: &BTreeSet<StorePath>) -> Result<Garbage> {
        self.delete_unused(paths)
    }
}

impl Store for LocalStore {
    fn directory(&self) -> Option<&Path> {
        Some(&self.directory)
    }

    fn valid(&self, paths: &BTreeSet<StorePath>) -> Result<BTreeSet<StorePath>> {
        let mut valid = BTreeSet::new();
        for path in paths {
            self.keep(path)?;
            if self.database().is_valid(path)? {
                valid.insert(path.clone());
            }
        }
        Ok(valid)
    }

    fn info(&self, path: &StorePath) -> Result<Option<PathInfo>> {
        self.keep(path)?;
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
        let valid = self.valid(&objects.iter().map(|info| info.path.clone()).collect())?;
        let new: Vec<_> =
            objects.iter().filter(|info| !valid.contains(&info.path)).cloned().collect();
        // Nothing is added if one of them is refused.
        new.iter().try_for_each(|info| self.check_signatures(info, signatures))?;
        with_archives(&new, write, |archives| {
            let mut objects = new.iter().zip(archives);
            objects.try_for_each(|(info, archive)| self.add(info, signatures, archive))
        })
    }

    fn add_root(&self, link: &Path, path: &StorePath) -> Result<()> {
        if !self.is_valid(path)? {
            return Err(Error::NotValid(path.clone()));
        }
        roots::add(&self.state, link, path)
    }
}

fn has_content_address(info: &PathInfo, files: &Path, address: &ContentAddress) -> Result<bool> {
    let path = StorePath::from_contents(info.path.name(), address, &info.references)?;
    let hash = match (address.method, address.hash.algorithm()) {
        (Method::Nar, Algorithm::Sha256) => info.nar_hash,
        (Method::Nar, algorithm) => {
            let mut hasher = Hasher::new(algorithm);
            nar::dump(files, &mut hasher)?;
            hasher.finish()
        }
        (Method::Flat | Method::Text, algorithm) => Hash::of_file(algorithm, files)?,
    };
    Ok(path == info.path && hash == address.hash)
}

/// The directories of the store paths and of the state, without a symbolic link in `root`.
fn directories(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = fs::canonicalize(root).at(root)?;
    let below = |directory: &str| root.join(directory.trim_start_matches('/'));
    Ok((below(STORE_DIR), below(STATE_DIR)))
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
