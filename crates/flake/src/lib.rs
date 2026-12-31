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
//! - There is no registry, so references such as `nixpkgs` are an error.
//! - Submodules, files in LFS, signatures of commits, Mercurial, and sources of the types `gitlab` and `sourcehut` are
//!   an error.
//! - A reference to GitHub needs the name of a branch or tag or a whole hash, and not the start of a hash. There are no
//!   access tokens for it.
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
mod update;
mod url;

pub use error::{Error, Result};
pub use local::LocalFlake;
pub use lock::{InputPath, LockFile};
pub use reference::{Attribute, Reference};
pub use update::LockOptions;

use std::{env, path::PathBuf, sync::Arc};

use eval::{Data, Evaluator, Thunk};
use store::{Build, Store};

use crate::{
    fetch::{Fetcher, Source},
    flake::Location,
    lock::Edge,
};

/// Fetches sources and evaluates flakes.
#[derive(Debug)]
pub struct Flakes {
    fetcher: Fetcher,
}

/// A flake whose inputs are locked.
#[derive(Debug)]
pub struct LockedFlake<'e> {
    /// The reference of its source, with the revision and the hash.
    pub locked: Reference,
    /// The locked inputs.
    pub lock: LockFile,
    /// The file `flake.lock` in the source, if there is one. [`Self::write_lock`] replaces it.
    pub previous: Option<LockFile>,
    /// What `getFlake` returns.
    pub outputs: Thunk<'e>,
}

impl LockedFlake<'_> {
    /// Writes the lock file of the flake at `reference` if it differs from the one in the source, and returns what has
    /// changed. A lock file with an input that has uncommitted changes is not written.
    ///
    /// # Errors
    ///
    /// If writing fails as in [`Reference::write_lock`].
    pub fn write_lock(&self, reference: &Reference) -> Result<Option<String>> {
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
    let cache = cache.or_else(|| Some(env::home_dir()?.join(".cache")));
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
        self.fetcher.ssh = Some(command.to_owned());
        self
    }

    /// Lets `builder` copy the sources in a lock file from binary caches, before they are fetched from their origin.
    #[must_use]
    pub fn with_builder(mut self, builder: Arc<dyn Build>) -> Self {
        self.fetcher.builder = Some(builder);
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
        Ok(LockedFlake { locked: source.locked, lock, previous, outputs })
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
