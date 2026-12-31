//! Flakes: references, fetching sources, the lock file, and the builtin functions that use them.
//!
//! [`Flakes`] implements [`eval::Sources`], so an evaluator that has it in its settings knows `fetchTree`, `getFlake`
//! and the like. The behaviour is that of Nix 2.35.
//!
//! ```no_run
//! use eval::{Arena, Evaluator, Settings};
//! use flake::{Flakes, LockOptions, Reference};
//! use std::{rc::Rc, sync::Arc};
//! use store::LocalStore;
//!
//! let store = Arc::new(LocalStore::open("/tmp/root")?);
//! let flakes = Rc::new(Flakes::new(store.clone(), "/tmp/cache".into())?);
//! let arena = Arena::new();
//! let settings =
//!     Settings { store: Some(store), sources: Some(flakes.clone()), ..Settings::default() };
//! let mut evaluator = Evaluator::new(&arena, settings)?;
//! let reference = Reference::parse("github:NixOS/nixpkgs")?;
//! let flake = flakes.get(&mut evaluator, &reference, &LockOptions::default())?;
//! println!("{}", flake.lock);
//! println!("{}", evaluator.json(flake.outputs)?);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [`LocalFlake`] does this for the flake in a directory.
//!
//! # Structure
//!
//! | Module | Contents |
//! | --- | --- |
//! | `url`, `reference` | URLs, and flake references as URLs and attributes |
//! | `fetch` | Fetching a reference to the store |
//! | `git`, `http`, `archive` | Git repositories, requests and archives |
//! | `flake` | Reading `flake.nix` |
//! | `local` | Flakes in directories that a user works on |
//! | `lock`, `update` | The lock file, and computing it |
//! | `registry` | Names of flakes |
//! | `builtins` | The builtin functions |
//!
//! # Sources
//!
//! A [`Reference`] is a set of attributes. Fetching it adds a source to the store and gives a reference with the
//! attributes `narHash`, `rev`, `lastModified` and others, which leads to this source only. The hash determines the
//! store path, so a source in a lock file is not fetched if the store has it, and nothing else has to remember what was
//! fetched. With [`Flakes::with_builder`], a source that the store lacks comes from a binary cache if one has it, such as
//! that of nixpkgs, and from its origin otherwise.
//!
//! The program `git` reads repositories. Those of other machines are copied to bare repositories in the cache
//! directory. Commits are read as objects, so that the attribute `export-subst` has no effect, and the files of a
//! working tree are those that git tracks. For a repository at GitHub, `git` finds the commit of a branch or tag, and
//! the source is the archive of the commit.
//!
//! # Lock files
//!
//! A lock file is a graph whose nodes are sources and whose edges are inputs. It is computed from the root: an input
//! keeps its node if `flake.nix` still says the same about it, and is fetched otherwise. The `flake.nix` of a kept
//! input is read only if one of its own inputs may differ. The inputs of a new input come from its own lock file.
//!
//! # Evaluation
//!
//! `call.nix` computes the outputs of a flake from the graph. An input is fetched when a value of it is needed.
//!
//! # Differences from Nix
//!
//! - References such as `nixpkgs` need a [`Registry`], of which there is none on the network.
//! - Submodules, files in LFS, signatures of commits, Mercurial, and sources of the types `gitlab` and `sourcehut` are
//!   an error.
//! - A reference to GitHub needs the name of a branch or tag or a whole hash, and not the start of a hash.
//! - Archives compressed with bzip2 and zip archives are an error.
//! - Updating or replacing an input that does not exist is an error and not a warning.
//! - If [`LockOptions::overrides`] replaces an input of an input, what the flake between them says about the inputs of
//!   the replaced one still applies. `nix flake lock --override-input` ignores it.

mod archive;
mod builtins;
mod error;
mod fetch;
mod flake;
mod git;
mod http;
mod local;
mod lock;
mod reference;
mod registry;
mod update;
mod url;

pub use error::{Error, Result};
pub use local::LocalFlake;
pub use lock::{InputPath, LockFile};
pub use reference::{Attribute, Reference};
pub use registry::Registry;
pub use update::LockOptions;

use std::{collections::BTreeMap, env, path::PathBuf, sync::Arc, time::Duration};

use eval::{Data, Evaluator, Thunk, home_directory};
use store::{Build, Store, StorePath};

use crate::{
    fetch::{Fetcher, Source},
    flake::Location,
    lock::{Edge, LockedSource},
};

/// Fetches sources and evaluates flakes.
#[derive(Debug)]
pub struct Flakes {
    fetcher: Fetcher,
}

/// A flake whose inputs are locked.
#[derive(Debug)]
pub struct LockedFlake<'e> {
    /// What the reference stands for, if it is a name in the registry, and otherwise the reference itself.
    pub resolved: Reference,
    /// The source in the store.
    pub path: StorePath,
    /// The reference of its source, with the revision and the hash.
    pub locked: Reference,
    /// The locked inputs.
    pub lock: LockFile,
    /// The file `flake.lock` in the source, if there is one. [`Flakes::lock`] replaces it.
    pub previous: Option<LockFile>,
    /// What `getFlake` returns.
    pub outputs: Thunk<'e>,
}

/// The sources of a flake and of its inputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceTree {
    /// The store path, unless the source is a directory of the flake that has the input.
    pub path: Option<StorePath>,
    /// Those of the inputs, by their names.
    pub inputs: BTreeMap<String, SourceTree>,
}

impl LockedFlake<'_> {
    /// Writes the lock file of the flake at `reference` if it differs from the one in the source, and returns what has
    /// changed. A lock file with an input that has uncommitted changes is not written.
    fn write_lock(&self, reference: &Reference) -> Result<Option<String>> {
        let previous = self.previous.clone().unwrap_or_default();
        if self.lock.to_string() == previous.to_string() {
            return Ok(None);
        }
        if let Some(input) = self.lock.uncommitted() {
            return Ok(Some(format!(
                "not writing lock file of flake '{reference}' because the input '{input}' has uncommitted changes"
            )));
        }
        let path = reference.write_lock(&self.lock)?;
        let verb = if self.previous.is_some() { "updating" } else { "creating" };
        let changes = self.lock.changes(&previous);
        Ok(Some(format!("{verb} lock file \"{}\":\n{}", path.display(), changes.trim_end())))
    }
}

/// The directory in which the programs of this user keep what [`Flakes`] fetch, unless the user has no home directory.
#[must_use]
pub fn cache_directory() -> Option<PathBuf> {
    let cache = env::var_os("XDG_CACHE_HOME").map(PathBuf::from).filter(|path| path.is_absolute());
    let cache = cache.or_else(|| Some(home_directory()?.join(".cache")));
    Some(cache?.join("nyx"))
}

impl Flakes {
    /// Fetches sources to `store`, unless it has them. Git repositories are kept in the directory `cache`.
    ///
    /// # Errors
    ///
    /// If the store is on another machine.
    pub fn new(store: Arc<dyn Store>, cache: PathBuf) -> Result<Self> {
        Ok(Self { fetcher: Fetcher::new(store, cache)? })
    }

    /// Lets `git` connect to other machines with `command` in place of `ssh`. A shell runs the command.
    #[must_use]
    pub fn with_ssh(mut self, command: &str) -> Self {
        self.fetcher.network.ssh = Some(command.to_owned());
        self
    }

    /// Uses what a reference without a commit or a hash has led to, such as the last commit of a branch, for this time.
    /// Without it, each one is looked up again.
    #[must_use]
    pub const fn with_max_age(mut self, age: Duration) -> Self {
        self.fetcher.max_age = age;
        self
    }

    /// Uses nothing from the network, but what was fetched before, whatever its age. Another source is
    /// [`Error::Offline`].
    #[must_use]
    pub const fn offline(mut self) -> Self {
        self.fetcher.network.is_offline = true;
        self
    }

    /// Lets `builder` copy the sources in a lock file from binary caches, before they are fetched from their origin.
    #[must_use]
    pub fn with_builder(mut self, builder: Arc<dyn Build>) -> Self {
        self.fetcher.builder = Some(builder);
        self
    }

    /// Lets names such as `nixpkgs` stand for what `registry` says. Without it, they are errors.
    #[must_use]
    pub fn with_registry(mut self, registry: Registry) -> Self {
        self.fetcher.registry = registry.into();
        self
    }

    /// Lets the names of the inputs of a flake stand for what `lock`, its lock file, says.
    pub fn add_inputs(&self, lock: &LockFile) {
        self.fetcher.registry.borrow_mut().add_inputs(lock);
    }

    /// Sends access tokens to GitHub. The key of each is a host, a host and an owner, or these and a repository, such as
    /// `github.com/NixOS/nixpkgs`.
    #[must_use]
    pub fn with_tokens(mut self, tokens: BTreeMap<String, String>) -> Self {
        self.fetcher.tokens = tokens;
        self
    }

    /// Fetches a flake and the inputs that its lock file does not have. No lock file is written.
    ///
    /// # Errors
    ///
    /// If a source cannot be fetched, or a file `flake.nix` or `flake.lock` is malformed.
    pub fn get<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        reference: &Reference,
        options: &LockOptions,
    ) -> Result<LockedFlake<'e>> {
        let source = self.fetcher.fetch(reference)?;
        let location = Location::new(&source.locked);
        let (lock, previous) = update::update(&self.fetcher, evaluator, location.clone(), options)?;
        let outputs = Self::outputs(evaluator, &source, &location, &lock)?;
        let resolved = self.fetcher.registry.borrow().resolve(reference)?;
        let Source { path, locked } = source;
        Ok(LockedFlake { resolved, path, locked, lock, previous, outputs })
    }

    /// Fetches a flake and its inputs as [`Self::get`] does, and writes its lock file if it has changed. The result is
    /// the flake with this file. `log` is told what has changed.
    ///
    /// # Errors
    ///
    /// If [`Self::get`] fails, or writing fails as in [`Reference::write_lock`].
    pub fn lock<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        reference: &Reference,
        options: &LockOptions,
        log: &dyn Fn(&str),
    ) -> Result<LockedFlake<'e>> {
        let flake = self.get(evaluator, reference, options)?;
        let Some(change) = flake.write_lock(reference)? else { return Ok(flake) };
        log(&change);
        // The file belongs to the source.
        self.fetcher.forget(reference);
        self.get(evaluator, reference, &LockOptions::default())
    }

    /// Fetches a source, and returns its store path and the reference that leads to this source only.
    ///
    /// # Errors
    ///
    /// If the source cannot be fetched.
    pub fn fetch(&self, reference: &Reference) -> Result<(StorePath, Reference)> {
        let source = self.fetcher.fetch(reference)?;
        Ok((source.path, source.locked))
    }

    /// Fetches the direct and indirect inputs of a flake.
    ///
    /// # Errors
    ///
    /// If one of them cannot be fetched.
    pub fn sources(&self, flake: &LockedFlake<'_>) -> Result<SourceTree> {
        Ok(SourceTree { path: Some(flake.path.clone()), inputs: self.inputs(&flake.lock, 0)? })
    }

    fn inputs(&self, lock: &LockFile, number: usize) -> Result<BTreeMap<String, SourceTree>> {
        let mut inputs = BTreeMap::new();
        for (name, edge) in &lock.nodes[number].inputs {
            // What an input follows is another one.
            let Edge::Node(number) = edge else { continue };
            let source = lock.nodes[*number].source.as_ref();
            let source = source.filter(|source| !source.locked.is_relative());
            let fetch = |source: &LockedSource| {
                // The store may have it.
                self.fetcher.fetch(&Location::new(&source.locked).source)
            };
            let path = source.map(fetch).transpose()?;
            let path = path.map(|source| source.path);
            inputs.insert(name.clone(), SourceTree { path, inputs: self.inputs(lock, *number)? });
        }
        Ok(inputs)
    }

    fn outputs<'e>(
        evaluator: &mut Evaluator<'e>,
        source: &Source,
        root: &Location,
        lock: &LockFile,
    ) -> Result<Thunk<'e>> {
        let names = lock.names();
        let mut nodes = Vec::new();
        for (number, node) in lock.nodes.iter().enumerate() {
            let (owner, location) = Self::locate(lock, number, root)?;
            let mut inputs = Vec::new();
            for (input, edge) in &node.inputs {
                let number = match edge {
                    Edge::Node(number) => *number,
                    // An input that is left out.
                    Edge::Follows(path) => lock.find(path)?,
                };
                inputs.push((input.clone(), evaluator.thunk(Data::String(names[number].clone()))));
            }
            let directory = match &*location.directory {
                "" => String::new(),
                directory => format!("/{directory}"),
            };
            let is_flake = node.source.as_ref().is_none_or(|source| source.is_flake);
            let mut attributes = vec![
                ("directory".to_owned(), evaluator.thunk(Data::String(directory))),
                ("inputs".to_owned(), evaluator.thunk(Data::Attributes(inputs))),
                ("isFlake".to_owned(), evaluator.thunk(Data::Bool(is_flake))),
            ];
            attributes.push(if owner == number {
                ("locked".to_owned(), builtins::attributes(evaluator, &location.source))
            } else {
                ("owner".to_owned(), evaluator.thunk(Data::String(names[owner].clone())))
            });
            nodes.push((names[number].clone(), evaluator.thunk(Data::Attributes(attributes))));
        }
        let argument = Data::Attributes(vec![
            ("nodes".to_owned(), evaluator.thunk(Data::Attributes(nodes))),
            ("root".to_owned(), evaluator.thunk(Data::String(names[0].clone()))),
            ("source".to_owned(), builtins::source_info(evaluator, source)),
        ]);
        let argument = evaluator.thunk(argument);
        let call = evaluator.expression(include_str!("call.nix"), "/".as_ref())?;
        Ok(evaluator.call_later(call, argument))
    }

    /// The node that a node has its source from, and where the node is in it.
    fn locate(lock: &LockFile, number: usize, root: &Location) -> Result<(usize, Location)> {
        let Some(source) = &lock.nodes[number].source else { return Ok((number, root.clone())) };
        match &source.parent {
            Some(parent) if source.locked.is_relative() => {
                let parent = lock.find(parent)?;
                let (owner, location) = Self::locate(lock, parent, root)?;
                Ok((owner, location.relative(&source.locked)))
            }
            _ => Ok((number, Location::new(&source.locked))),
        }
    }
}
