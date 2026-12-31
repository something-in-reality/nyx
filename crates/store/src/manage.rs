//! What the one who manages a store does with it.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::{Dead, Garbage, GarbageOptions, Result, Store, StorePath};

/// A store that knows its roots, and which of its paths belong together.
pub trait Manage: Store {
    /// All valid paths.
    ///
    /// # Errors
    ///
    /// If the store cannot be read.
    fn paths(&self) -> Result<BTreeSet<StorePath>>;

    /// The valid paths that refer to `path`, which may include the path itself.
    ///
    /// # Errors
    ///
    /// If the store cannot be read.
    fn referrers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>>;

    /// The valid derivations with the output `path`.
    ///
    /// # Errors
    ///
    /// If the store cannot be read.
    fn derivers(&self, path: &StorePath) -> Result<BTreeSet<StorePath>>;

    /// The valid paths that something outside the store uses, each with a file that shows it.
    ///
    /// # Errors
    ///
    /// If the links, the files of the processes or the store cannot be read.
    fn roots(&self) -> Result<BTreeSet<(StorePath, PathBuf)>>;

    /// What [`Self::collect_garbage`] would remove from the store directory: the valid paths that no
    /// root needs, and the files that belong to no valid path.
    ///
    /// # Errors
    ///
    /// If the roots or the store cannot be read.
    fn dead_paths(&self, options: GarbageOptions) -> Result<Dead>;

    /// Removes the paths that no root needs, and the files that belong to no valid path.
    ///
    /// Other processes may use the store meanwhile. A path stays once a process has registered it
    /// as [`LocalStore::add_temp_root`](crate::LocalStore::add_temp_root) does.
    ///
    /// Nix 2.35 records a path that it registers during a collection only after the collection has
    /// confirmed it. If that collection ends and another one starts in between, the other one,
    /// whether it is of this crate or of Nix, may remove the path.
    ///
    /// # Errors
    ///
    /// If the roots cannot be read, or removing a path fails. The paths that remain are valid.
    fn collect_garbage(&self, options: GarbageOptions) -> Result<Garbage>;

    /// Removes `paths`, whether or not they are valid, and the unused files in `.links`.
    ///
    /// What this store itself has registered as temporary roots is not kept.
    ///
    /// # Errors
    ///
    /// If a path is a root, or a path that is not one of `paths` refers to it, which is
    /// [`Error::InUse`](crate::Error::InUse). The paths that were removed before are gone.
    fn delete(&self, paths: &BTreeSet<StorePath>) -> Result<Garbage>;
}
