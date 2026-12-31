//! Flakes in directories of this machine that a user works on.

use std::{
    collections::BTreeMap,
    fmt::{self, Debug},
    fs,
    path::{self, Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use eval::{Arena, Evaluator, Settings, Thunk};
use store::{Build, Event, Log, Store};

use crate::{
    Error, Flakes, LockFile, LockOptions, Reference, Result, cache_directory,
    error::IoContext as _, git, url::Url,
};

/// The flake in a directory of this machine, whose lock file follows its `flake.nix`.
///
/// The evaluation is pure, and fetches to the [`cache_directory`].
pub struct LocalFlake {
    /// The store of this machine.
    pub store: Arc<dyn Store>,
    /// What builds in the store what the evaluation reads, and copies sources from binary caches.
    pub builder: Option<Arc<dyn Build>>,
    /// The directory of the flake.
    pub directory: PathBuf,
    /// The command with which `git` connects to other machines, in place of `ssh`.
    pub ssh: Option<String>,
    /// Receives a message if the lock file changes.
    pub log: Log,
}

impl LocalFlake {
    /// The flake in the current directory, with what builds in the store of this machine.
    #[must_use]
    pub fn new(store: Arc<impl Store + Build + 'static>) -> Self {
        let builder = Some(store.clone() as Arc<dyn Build>);
        Self { store, builder, directory: ".".into(), ssh: None, log: Box::new(|_| {}) }
    }

    /// Evaluates an output, such as `packages.x86_64-linux`, and returns it as JSON. The derivations and files of the
    /// evaluation are in the store then.
    ///
    /// # Errors
    ///
    /// If the evaluation fails, or the flake does not have the output.
    pub fn json(&self, output: &str) -> Result<String> {
        let names: Vec<_> = output.split('.').collect();
        self.read(&LockOptions::default(), |evaluator, outputs| {
            let Some(value) = evaluator.attribute(outputs, &names)? else {
                return Err(Error::MissingOutput(output.to_owned()));
            };
            let json = evaluator.json(value)?;
            evaluator.write()?;
            Ok(json)
        })
    }

    /// Locks an input, such as `a` or its input `a/b`, again, or all inputs.
    ///
    /// # Errors
    ///
    /// If there is no such input, or fetching one fails.
    pub fn update(&self, input: Option<&str>) -> Result<()> {
        let options = LockOptions {
            update_all: input.is_none(),
            updates: input
                .iter()
                .map(|input| input.split('/').map(str::to_owned).collect())
                .collect(),
            ..LockOptions::default()
        };
        self.read(&options, |_, _| Ok(()))
    }

    fn read<T>(
        &self,
        options: &LockOptions,
        read: impl for<'e> FnOnce(&mut Evaluator<'e>, Thunk<'e>) -> Result<T>,
    ) -> Result<T> {
        let directory = path::absolute(&self.directory).at(&self.directory)?;
        let mut flakes = Flakes::new(self.store.clone(), cache_directory().ok_or(Error::NoHome)?)?;
        if let Some(ssh) = &self.ssh {
            flakes = flakes.with_ssh(ssh);
        }
        if let Some(builder) = &self.builder {
            flakes = flakes.with_builder(builder.clone());
        }
        let flakes = Rc::new(flakes);
        let settings = Settings {
            store: Some(self.store.clone()),
            builder: self.builder.clone(),
            is_pure: true,
            sources: Some(flakes.clone()),
            ..Settings::default()
        };
        let arena = Arena::new();
        let mut evaluator = Evaluator::new(&arena, settings)?;
        let reference = Reference::resolve(".", &directory)?;
        let log = |change: &str| (self.log)(Event::Message(change));
        let flake = flakes.lock(&mut evaluator, &reference, options, &log)?;
        read(&mut evaluator, flake.outputs)
    }
}

impl Debug for LocalFlake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalFlake")
            .field("store", &self.store)
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl Reference {
    /// Parses a reference as [`Self::parse`] does, or as a path from `directory` that starts with `.` or `/`.
    ///
    /// The path leads to the directory of a flake, or to one inside it. If the directory is in a git repository, the
    /// source of the reference is its working tree.
    ///
    /// # Errors
    ///
    /// If the text is not a flake reference, or no flake is at the path.
    pub fn resolve(text: &str, directory: &Path) -> Result<Self> {
        if !text.starts_with(['.', '/']) {
            let mut reference = Self::parse(text)?;
            if reference.is_relative() {
                let path = directory.join(reference.text("path").unwrap_or_default());
                let path = path.canonicalize().at(path)?;
                let path = path.to_str().ok_or_else(|| Error::Reference(text.to_owned()))?;
                reference.set("path", path.into());
            }
            return Ok(reference);
        }
        let path = directory.join(text);
        let path = path.canonicalize().at(path)?;
        let flake = path
            .ancestors()
            .scan(false, |is_outside, directory| {
                let is_inside = !*is_outside;
                *is_outside = directory.join(".git").exists();
                is_inside.then_some(directory)
            })
            .find(|directory| directory.join("flake.nix").exists());
        let flake = flake.ok_or_else(|| {
            Error::Flake(format!(
                "neither '{}' nor a directory above it is a flake",
                path.display()
            ))
        })?;
        let repository = flake.ancestors().find(|directory| directory.join(".git").exists());
        let source = repository.unwrap_or(flake);
        let invalid = || Error::Reference(text.to_owned());
        let mut query = BTreeMap::new();
        if let Some(directory) =
            flake.strip_prefix(source).ok().filter(|path| !path.as_os_str().is_empty())
        {
            query.insert("dir".to_owned(), directory.to_str().ok_or_else(invalid)?.to_owned());
        }
        if repository.is_some_and(|repository| repository.join(".git/shallow").exists()) {
            query.insert("shallow".to_owned(), "1".to_owned());
        }
        let url = Url {
            scheme: if repository.is_some() { "git+file" } else { "path" }.to_owned(),
            authority: repository.is_some().then(String::new),
            path: source.to_str().ok_or_else(invalid)?.split('/').map(str::to_owned).collect(),
            query,
        };
        Self::parse(&url.to_string())
    }

    /// Writes the lock file of the flake that the reference leads to, and returns where it is. If the flake is in a git
    /// repository, git tracks the file from then on.
    ///
    /// # Errors
    ///
    /// If the source is not a directory of this machine, or writing fails.
    pub fn write_lock(&self, lock: &LockFile) -> Result<PathBuf> {
        let directory = self.local_directory()?;
        let path =
            directory.ok_or_else(|| Error::NotWritable(self.to_string()))?.join("flake.lock");
        fs::write(&path, lock.to_string()).at(&path)?;
        if self.kind() == "git"
            && let Some(repository) = git::working_directory(self)?
        {
            git::track(&repository, &path)?;
        }
        Ok(path)
    }

    /// The directory on this machine in which `flake.nix` is, if a user works on it.
    ///
    /// # Errors
    ///
    /// If the repository cannot be read.
    pub fn local_directory(&self) -> Result<Option<PathBuf>> {
        let source = match self.kind() {
            "git" => git::working_directory(self)?,
            "path" => self.text("path").map(PathBuf::from),
            _ => None,
        };
        Ok(source.map(|source| source.join(self.directory())))
    }
}
