//! Garbage collection.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;

use crate::database::Relation;
use crate::error::IoContext as _;
use crate::roots::{self, Requests};
use crate::{LocalStore, Result, Store as _, StorePath, lock, tree};

/// What [`LocalStore::collect_garbage`] keeps apart from the closure of the roots.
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

/// What [`LocalStore::collect_garbage`] removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Garbage {
    /// The paths, in the order of their removal.
    pub paths: Vec<StorePath>,
    /// The number of bytes that are free now.
    pub freed: u64,
}

/// The hash parts of the paths to keep.
///
/// A file in the store directory belongs to the path with the same hash part, such as its lock.
struct Live<'a> {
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
                paths.extend(database.related(&path, Relation::Reference)?);
                if self.options.keep_derivations {
                    paths.extend(database.related(&path, Relation::Deriver)?);
                }
                if self.options.keep_outputs {
                    paths.extend(database.related(&path, Relation::Output)?);
                }
            }
        }
        Ok(())
    }

    fn contains(&self, path: &StorePath) -> bool {
        self.hash_parts.contains(path.hash_part())
    }
}

impl LocalStore {
    /// The valid paths that [`LocalStore::collect_garbage`] would remove.
    ///
    /// # Errors
    ///
    /// If the roots or the database cannot be read.
    pub fn dead_paths(&self, options: GarbageOptions) -> Result<Vec<StorePath>> {
        let live = self.live(options)?;
        let mut paths = self.paths()?;
        paths.retain(|path| !live.contains(path));
        Ok(paths.into_iter().collect())
    }

    fn live(&self, options: GarbageOptions) -> Result<Live<'_>> {
        let mut live = Live { store: self, options, hash_parts: HashSet::new() };
        for (root, _) in roots::find(self.state_dir())? {
            live.keep(root)?;
        }
        Ok(live)
    }

    /// Removes the paths that no root needs, and the files that belong to no valid path.
    ///
    /// Other processes may use the store meanwhile. A path stays once a process has registered it
    /// with [`LocalStore::add_temp_root`].
    ///
    /// # Errors
    ///
    /// If the roots cannot be read, or removing a path fails. The paths that remain are valid.
    pub fn collect_garbage(&self, options: GarbageOptions) -> Result<Garbage> {
        let state = self.state_dir();
        let gc_lock = lock::open(&state.join("gc.lock"))?;
        gc_lock.lock().at(state)?;
        let mut requests = Requests::listen(state)?;
        roots::remove_stale(state)?;

        let mut live = self.live(options)?;
        let mut garbage = Garbage::default();
        // A path is removed after its referrers, so every valid path keeps its references.
        let mut paths: Vec<_> = self.paths()?.into_iter().collect();
        while let Some(path) = paths.pop() {
            if garbage.freed >= options.max_freed {
                return Ok(garbage);
            }
            requests.serve(|path| live.keep(path))?;
            if live.contains(&path) || !self.is_valid(&path)? {
                continue;
            }
            let mut referrers = self.database().related(&path, Relation::Referrer)?;
            referrers.retain(|referrer| *referrer != path);
            if referrers.iter().any(|referrer| live.contains(referrer)) {
                // The referrer became valid after a process had asked to keep it.
                live.keep(path)?;
                continue;
            }
            if !referrers.is_empty() {
                paths.push(path);
                paths.append(&mut referrers);
                continue;
            }
            self.database().invalidate(&path)?;
            garbage.freed += tree::remove(&self.real_path(&path))?;
            garbage.paths.push(path);
        }

        let directory = self.store_dir();
        for entry in fs::read_dir(directory).at(directory)? {
            if garbage.freed >= options.max_freed {
                return Ok(garbage);
            }
            requests.serve(|path| live.keep(path))?;
            let entry = entry.at(directory)?;
            let name = entry.file_name();
            if name != ".links" && !self.is_used(&name, &live)? {
                garbage.freed += tree::remove(&entry.path())?;
            }
        }
        garbage.freed += self.remove_unused_links()?;
        Ok(garbage)
    }

    /// Whether a file in the store directory belongs to a path that is valid or kept, or a process
    /// holds a lock on it.
    fn is_used(&self, name: &OsStr, live: &Live<'_>) -> Result<bool> {
        let Some(text) = name.to_str() else { return Ok(false) };
        if text.get(..32).is_some_and(|hash| live.hash_parts.contains(hash)) {
            return Ok(true);
        }
        if name.as_bytes().starts_with(b"tmp-") {
            let path = self.store_dir().join(name);
            // The process that made it may remove it meanwhile.
            return Ok(
                path.is_dir() && File::open(&path).is_ok_and(|file| file.try_lock().is_err())
            );
        }
        match StorePath::from_base_name(text) {
            Ok(path) => self.is_valid(&path),
            Err(_) => Ok(false),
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
