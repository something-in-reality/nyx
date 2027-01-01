//! Garbage collection.

use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::ops::Range;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::{fmt, io};

use rustix::fs::{FallocateFlags, fallocate, statvfs};

use crate::database::Relation;
use crate::error::IoContext as _;
use crate::roots::{self, Requests};
use crate::{Error, Event, LocalStore, Log, Manage, Result, STORE_DIR, StorePath, lock, tree};

/// A file that only takes space, as in Nix, and its size.
const RESERVED: &str = "db/reserved";
const RESERVED_SIZE: u64 = 8 << 20;

/// What [`Manage::collect_garbage`] keeps apart from the closure of the roots.
#[derive(Clone, Copy, Debug)]
pub struct GarbageOptions {
    /// Keep the derivation that a kept path was built from.
    pub keep_derivations: bool,
    /// Keep the outputs of a kept derivation.
    pub keep_outputs: bool,
    /// Stop once this number of bytes is free.
    pub max_freed: u64,
}

impl Default for GarbageOptions {
    /// The defaults of Nix: derivations are kept, their outputs are not, and nothing stops the
    /// collection.
    fn default() -> Self {
        Self { keep_derivations: true, keep_outputs: false, max_freed: u64::MAX }
    }
}

/// The collections that a store starts by itself; see [`LocalStore::with_free_space`].
pub(crate) struct FreeSpace {
    limits: Range<u64>,
    options: GarbageOptions,
    log: Log,
    /// The number of bytes that were free after the last collection.
    last: Mutex<u64>,
}

impl fmt::Debug for FreeSpace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { limits, options, log: _, last } = self;
        f.debug_struct("FreeSpace")
            .field("limits", limits)
            .field("options", options)
            .field("last", last)
            .finish()
    }
}

/// What [`Manage::collect_garbage`] removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Garbage {
    /// The paths, in the order of their removal.
    pub paths: Vec<StorePath>,
    /// The number of bytes that are free now.
    pub freed: u64,
    /// Which files could not be removed, or not be read as roots, and why.
    pub failures: Vec<String>,
}

impl fmt::Display for Garbage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (count, freed) = (self.paths.len(), with_unit(self.freed));
        write!(f, "{count} store paths deleted, {freed} freed")
    }
}

/// What [`Manage::collect_garbage`] would remove.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Dead {
    /// The files in the store directory.
    pub paths: BTreeSet<PathBuf>,
    /// Which files could not be read as roots, and why.
    pub failures: Vec<String>,
}

impl Garbage {
    /// Adds the result of removing files.
    fn count(&mut self, removed: Result<u64>) {
        match removed {
            Ok(freed) => self.freed += freed,
            Err(error) => self.failures.push(error.to_string()),
        }
    }
}

impl GarbageOptions {
    /// What a path that is kept keeps, too. A path is kept because of those that have the inverse relation.
    pub fn kept(self) -> impl Iterator<Item = Relation> {
        [
            (true, Relation::Reference),
            (self.keep_derivations, Relation::Deriver),
            (self.keep_outputs, Relation::Output),
        ]
        .into_iter()
        .filter_map(|(is_kept, relation)| is_kept.then_some(relation))
    }
}

/// The hash parts of the paths to keep.
///
/// A file in the store directory belongs to the path with the same hash part, such as its lock.
pub(crate) struct Live<'a> {
    store: &'a LocalStore,
    options: GarbageOptions,
    hash_parts: HashSet<String>,
}

impl Live<'_> {
    /// Keeps `path` and what it needs.
    fn keep(&mut self, path: StorePath) -> Result<()> {
        let mut paths = vec![path];
        while let Some(path) = paths.pop() {
            if self.hash_parts.insert(path.hash_part().to_owned()) {
                let database = self.store.database();
                for relation in self.options.kept() {
                    paths.extend(database.related(&path, relation)?);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn contains(&self, path: &StorePath) -> bool {
        self.hash_parts.contains(path.hash_part())
    }

    /// Whether a kept path needs `path`. One that was not valid when a process asked to keep it did
    /// not show what it needs then.
    fn need(&self, path: &StorePath) -> Result<bool> {
        let database = self.store.database();
        for relation in self.options.kept() {
            let paths = database.related(path, relation.inverse())?;
            if paths.iter().any(|path| self.contains(path)) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A file in the store directory that belongs to no path that is valid or kept.
struct Unused {
    path: PathBuf,
    /// The lock of a directory that a process may unpack into. One that waits for it gets it once
    /// this is dropped.
    lock: Option<File>,
}

/// The size with a unit so that the number is less than 1024, such as `47.6 MiB`.
#[must_use]
pub fn with_unit(size: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "one decimal place is printed")]
    let mut number = size as f64 / 1024.0;
    let mut units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"].into_iter();
    let mut unit = units.next().unwrap_or_default();
    while number >= 1024.0
        && let Some(next) = units.next()
    {
        number /= 1024.0;
        unit = next;
    }
    format!("{number:.1} {unit}")
}

impl LocalStore {
    /// What [`Manage::collect_garbage`] would remove from the store directory.
    pub(crate) fn dead(&self, options: GarbageOptions) -> Result<Dead> {
        let mut failures = Vec::new();
        let live = self.live(options, |_| true, &mut failures)?;
        let mut names: BTreeSet<OsString> = BTreeSet::new();
        for path in self.paths()? {
            if !live.contains(&path) {
                names.insert(path.base_name().into());
            }
        }
        let directory = self.store_dir();
        for entry in fs::read_dir(directory).at(directory)? {
            let name = entry.at(directory)?.file_name();
            if self.unused(&name, &live)?.is_some() {
                names.insert(name);
            }
        }
        let paths = names.into_iter().map(|name| Path::new(STORE_DIR).join(name)).collect();
        Ok(Dead { paths, failures })
    }

    /// What the roots need of which `is_counted` accepts the file.
    pub(crate) fn live(
        &self,
        options: GarbageOptions,
        is_counted: impl Fn(&Path) -> bool,
        failures: &mut Vec<String>,
    ) -> Result<Live<'_>> {
        let mut live = Live { store: self, options, hash_parts: HashSet::new() };
        for (root, file) in roots::find(self.state_dir(), failures)? {
            if is_counted(&file) {
                live.keep(root)?;
            }
        }
        Ok(live)
    }

    /// See [`Manage::delete`].
    pub(crate) fn delete_unused(&self, paths: &BTreeSet<StorePath>) -> Result<Garbage> {
        // A thread that adds a root meanwhile waits for the collection with this in use.
        let own = self.temp_roots_file();
        let _lock = self.lock_collections()?;
        let mut requests = Requests::listen(self.state_dir())?;
        let options =
            GarbageOptions { keep_derivations: false, keep_outputs: false, max_freed: u64::MAX };
        let mut garbage = Garbage::default();
        let is_counted = |file: &Path| own.as_deref() != Some(file);
        let mut live = self.live(options, is_counted, &mut garbage.failures)?;
        let mut waiting: Vec<_> = paths.iter().cloned().collect();
        while let Some(path) = waiting.pop() {
            requests.serve(|path| live.keep(path))?;
            if live.contains(&path) {
                return Err(Error::InUse(path));
            }
            if !self.database().is_valid(&path)? {
                garbage.freed += self.remove_unused(path.base_name().as_ref(), &live)?;
                continue;
            }
            let referrers = self.related(&path, Relation::Referrer)?;
            let referrers = referrers.into_iter().filter(|other| *other != path);
            let referrers: Vec<_> = referrers.collect();
            if !referrers.iter().all(|referrer| paths.contains(referrer)) {
                return Err(Error::InUse(path));
            }
            if self.database().invalidate(&path)? {
                garbage.freed += tree::remove(&self.real_path(&path))?;
                garbage.paths.push(path);
            } else {
                waiting.push(path);
                waiting.extend(referrers);
            }
        }
        garbage.freed += self.remove_unused_links()?;
        Ok(garbage)
    }

    /// Collects garbage by itself from now on, before a path is added or built and fewer than
    /// `limits.start` bytes are free on the disk, until `limits.end` are. `log` is told about each
    /// collection.
    ///
    /// If a collection frees too little, the next one starts when more has been written.
    #[must_use]
    pub fn with_free_space(
        mut self,
        limits: Range<u64>,
        options: GarbageOptions,
        log: Log,
    ) -> Self {
        self.free_space = Some(FreeSpace { limits, options, log, last: Mutex::new(u64::MAX) });
        self
    }

    /// Collects garbage if there is too little space for `purpose`, such as `building a`; see
    /// [`LocalStore::with_free_space`].
    ///
    /// # Errors
    ///
    /// If the collection fails.
    pub fn make_space(&self, purpose: impl fmt::Display) -> Result<()> {
        let Some(FreeSpace { limits, options, log, last }) = &self.free_space else {
            return Ok(());
        };
        let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
        let is_needed = |free: u64| free < limits.start && free < *last / 100 * 97;
        if !is_needed(self.free_bytes()?) {
            return Ok(());
        }
        let lock = self.lock_collections()?;
        // Another process may have collected garbage meanwhile.
        let free = self.free_bytes()?;
        if !is_needed(free) {
            return Ok(());
        }
        log(Event::Message(&format!(
            "collecting garbage before {purpose}: {} are free, and min-free is {}",
            with_unit(free),
            with_unit(limits.start)
        )));
        let max_freed = limits.end.saturating_sub(free);
        let garbage = self.collect(&lock, GarbageOptions { max_freed, ..*options })?;
        *last = self.free_bytes()?;
        log(Event::Message(&garbage.to_string()));
        for failure in &garbage.failures {
            log(Event::Message(&format!("warning: {failure}")));
        }
        Ok(())
    }

    /// The number of bytes that are free on the disk of the store.
    fn free_bytes(&self) -> Result<u64> {
        let directory = self.store_dir();
        let status = statvfs(directory).map_err(io::Error::from).at(directory)?;
        Ok(status.f_bavail * status.f_frsize)
    }

    /// Waits until no other process collects garbage, and keeps others from it. Frees the space that
    /// a collection needs on a full disk.
    pub(crate) fn lock_collections(&self) -> Result<File> {
        let path = self.state_dir().join("gc.lock");
        let lock = lock::open(&path)?;
        lock.lock().at(&path)?;
        let reserved = self.state_dir().join(RESERVED);
        match fs::remove_file(&reserved) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error).at(&reserved)?,
            _ => {}
        }
        Ok(lock)
    }

    /// Reserves space for a collection, unless that is done or there is none.
    pub(crate) fn reserve_space(&self) {
        let path = self.state_dir().join(RESERVED);
        let is_reserved = path.metadata().is_ok_and(|metadata| metadata.len() == RESERVED_SIZE);
        if !is_reserved
            && let Ok(file) = lock::open(&path)
            && fallocate(&file, FallocateFlags::empty(), 0, RESERVED_SIZE).is_err()
        {
            let _ = fs::remove_file(&path);
        }
    }

    pub(crate) fn collect(&self, _lock: &File, options: GarbageOptions) -> Result<Garbage> {
        let state = self.state_dir();
        let mut requests = Requests::listen(state)?;
        roots::remove_stale(state)?;

        let mut garbage = Garbage::default();
        let mut live = self.live(options, |_| true, &mut garbage.failures)?;
        // A path is removed after its referrers, so every valid path keeps its references.
        let mut paths: Vec<_> = self.paths()?.into_iter().collect();
        while let Some(path) = paths.pop() {
            if garbage.freed >= options.max_freed {
                return Ok(garbage);
            }
            requests.serve(|path| live.keep(path))?;
            if live.contains(&path) || !self.database().is_valid(&path)? {
                continue;
            }
            if live.need(&path)? {
                live.keep(path)?;
                continue;
            }
            if !self.database().invalidate(&path)? {
                let referrers =
                    self.related(&path, Relation::Referrer)?.into_iter().filter(|it| *it != path);
                let referrers: Vec<_> = referrers.collect();
                paths.push(path);
                paths.extend(referrers);
                continue;
            }
            garbage.count(tree::remove(&self.real_path(&path)));
            garbage.paths.push(path);
        }

        let directory = self.store_dir();
        for entry in fs::read_dir(directory).at(directory)? {
            if garbage.freed >= options.max_freed {
                return Ok(garbage);
            }
            requests.serve(|path| live.keep(path))?;
            garbage.count(self.remove_unused(&entry.at(directory)?.file_name(), &live));
        }
        garbage.freed += self.remove_unused_links()?;
        Ok(garbage)
    }

    /// The file `name` in the store directory, unless it belongs to a path that is valid or kept,
    /// or a process holds a lock on it.
    fn unused(&self, name: &OsStr, live: &Live<'_>) -> Result<Option<Unused>> {
        let text = name.to_str().unwrap_or_default();
        let is_kept = text.get(..32).is_some_and(|hash| live.hash_parts.contains(hash));
        if name == ".links" || is_kept {
            return Ok(None);
        }
        if let Ok(path) = StorePath::from_base_name(text)
            && self.database().is_valid(&path)?
        {
            return Ok(None);
        }
        let path = self.store_dir().join(name);
        let mut lock = None;
        if name.as_bytes().starts_with(b"tmp-") && path.is_dir() {
            let directory = match File::open(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                directory => directory.at(&path)?,
            };
            if directory.try_lock().is_err() {
                return Ok(None);
            }
            lock = Some(directory);
        }
        Ok(Some(Unused { path, lock }))
    }

    /// Removes the file `name` in the store directory if it is unused. Returns the number of bytes
    /// that this frees.
    fn remove_unused(&self, name: &OsStr, live: &Live<'_>) -> Result<u64> {
        let Some(Unused { path, lock }) = self.unused(name, live)? else { return Ok(0) };
        match tree::remove(&path) {
            // The process that made it has removed it before it was locked here.
            Err(Error::Io { source, .. })
                if lock.is_some() && source.kind() == io::ErrorKind::NotFound =>
            {
                Ok(0)
            }
            result => result,
        }
    }

    /// Removes the files in `.links`, through which Nix shares equal files, that no path has.
    fn remove_unused_links(&self) -> Result<u64> {
        let mut freed = 0;
        let directory = self.store_dir().join(".links");
        for entry in fs::read_dir(&directory).at(&directory)? {
            let path = entry.at(&directory)?.path();
            let metadata = path.symlink_metadata().at(&path)?;
            if metadata.nlink() == 1 {
                fs::remove_file(&path).at(&path)?;
                freed += metadata.blocks() * 512;
            }
        }
        Ok(freed)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::os::unix::fs::PermissionsExt as _;
    use std::thread;

    use super::*;
    use crate::{
        Algorithm, Derivation, Hash, HashModulo, Outputs, PathInfo, Signatures, Store as _, nar,
    };

    #[test]
    fn sizes_have_units() {
        assert_eq!(with_unit(0), "0.0 KiB");
        assert_eq!(with_unit(1023 * 1024 + 1023), "1024.0 KiB");
        assert_eq!(with_unit(49_894_824), "47.6 MiB");
        assert_eq!(with_unit(20_000_000_000), "18.6 GiB");
    }

    /// A process asks to keep a path, then adds it, and the collection goes on.
    #[test]
    fn a_path_that_becomes_valid_during_a_collection_keeps_what_it_needs() {
        let directory = tempfile::tempdir().unwrap();
        let process = LocalStore::open(directory.path()).unwrap();
        let reference = process.add_text("reference", b"garbage", BTreeSet::new()).unwrap();
        let mut derivation = Derivation {
            name: "output".to_owned(),
            outputs: Outputs::InputAddressed(BTreeMap::new()),
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            platform: "x86_64-linux".into(),
            builder: "/bin/sh".into(),
            arguments: Vec::new(),
            environment: BTreeMap::new(),
        };
        let outputs = HashModulo::default()
            .output_paths(&derivation, ["out"], |path| process.derivation(path))
            .unwrap();
        let output = outputs["out"].clone();
        derivation.set_outputs(Outputs::InputAddressed(outputs)).unwrap();
        let derivation = process.add_derivation(&derivation).unwrap();
        // The paths are valid, and no process uses them.
        drop(process);

        let store = LocalStore::open(directory.path()).unwrap();
        let mut live = store.live(GarbageOptions::default(), |_| true, &mut Vec::new()).unwrap();
        live.keep(output.clone()).unwrap();
        let options =
            GarbageOptions { keep_derivations: false, keep_outputs: true, max_freed: u64::MAX };
        let mut with_outputs = store.live(options, |_| true, &mut Vec::new()).unwrap();
        with_outputs.keep(derivation.clone()).unwrap();
        assert!(!live.need(&reference).unwrap() && !live.need(&derivation).unwrap());
        assert!(store.database().invalidate(&reference).unwrap());

        let process = LocalStore::open(directory.path()).unwrap();
        process.add_text("reference", b"garbage", BTreeSet::new()).unwrap();
        let archive = nar::of_file(b"");
        let info = PathInfo {
            path: output.clone(),
            nar_hash: Hash::of(Algorithm::Sha256, &archive),
            nar_size: archive.len() as u64,
            references: [reference.clone()].into(),
            deriver: Some(derivation.clone()),
            signatures: Vec::new(),
            content_address: None,
            is_built_here: true,
        };
        process.add(&info, Signatures::Ignored, archive.as_slice()).unwrap();
        assert!(live.need(&reference).unwrap() && live.need(&derivation).unwrap());
        assert!(with_outputs.need(&output).unwrap() && !live.need(&output).unwrap());
        assert!(!store.database().invalidate(&reference).unwrap());
        assert!(store.is_valid(&reference).unwrap());
    }

    /// Nix locks a new temporary directory, and uses it if it exists then.
    #[test]
    fn a_temporary_directory_is_locked_until_it_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let path = store.store_dir().join("tmp-1");
        let mut was_seen = false;
        while !was_seen {
            fs::create_dir(&path).unwrap();
            for i in 0..2000 {
                fs::write(path.join(i.to_string()), "").unwrap();
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            let file = File::open(&path).unwrap();
            thread::scope(|scope| {
                let collector = scope.spawn(|| store.collect_garbage(GarbageOptions::default()));
                // The collector changes the permissions, and then removes the files.
                while file.metadata().unwrap().mode() & 0o777 == 0o755 {}
                let is_locked = file.try_lock().is_err();
                if path.exists() {
                    assert!(is_locked, "the directory is removed without a lock");
                    was_seen = true;
                }
                collector.join().unwrap().unwrap();
            });
            assert!(!path.exists());
        }
    }
}
