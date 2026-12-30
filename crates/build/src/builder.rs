//! What has to be built, in which order, and building one derivation.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::{fmt, thread};

use rustix::process::geteuid;
use store::{
    BinaryCache, Build, Derivation, DerivingPath, Event, LocalStore, Outputs, Store, StorePath,
};

use crate::attributes::Attributes;
use crate::environment::{Environment, resolve_placeholders};
use crate::log::LogFile;
use crate::outputs::{self, Output};
use crate::sandbox::{Program, Sandbox};
use crate::users::User;
use crate::{Error, Result, builtins};

/// How a [`Builder`] builds.
#[derive(Clone, Debug)]
pub struct Options {
    /// The program `nix-sandbox`.
    pub sandbox: PathBuf,
    /// The binary caches from which outputs are copied instead of building them.
    pub caches: Vec<BinaryCache>,
    /// The number of builders that run at a time.
    pub jobs: usize,
    /// The number of cores that a builder is told to use.
    pub cores: usize,
    /// The systems whose programs this machine can run, such as `x86_64-linux`.
    pub systems: BTreeSet<String>,
    /// What derivations may require in `requiredSystemFeatures`.
    pub features: BTreeSet<String>,
    /// Files and directories of this machine that builders may use, by their path in the sandbox.
    /// If one is a valid store path, or in it, builders also see its closure.
    pub paths: BTreeMap<PathBuf, PathBuf>,
    /// The ids of the users and groups of builders if this process is root. Each builder has its
    /// own. Otherwise, builders run as the user of this process.
    ///
    /// A root process has to let others read what it creates, as the usual `umask` of 022 does.
    pub users: Range<u32>,
}

impl Options {
    /// The options with the defaults of Nix: one builder at a time, which uses all cores.
    #[must_use]
    pub fn new(sandbox: impl Into<PathBuf>) -> Self {
        let systems: &[&str] = match (std::env::consts::ARCH, std::env::consts::OS) {
            ("x86_64", "linux") => &["x86_64-linux", "i686-linux"],
            ("aarch64", "linux") => &["aarch64-linux"],
            ("x86_64", "macos") => &["x86_64-darwin"],
            ("aarch64", "macos") => &["aarch64-darwin"],
            _ => &[],
        };
        let mut features = vec!["benchmark", "big-parallel", "nixos-test"];
        if Path::new("/dev/kvm").exists() {
            features.push("kvm");
        }
        Self {
            sandbox: sandbox.into(),
            caches: Vec::new(),
            jobs: 1,
            cores: thread::available_parallelism().map_or(1, Into::into),
            systems: systems.iter().map(ToString::to_string).collect(),
            features: features.into_iter().map(ToOwned::to_owned).collect(),
            paths: BTreeMap::new(),
            users: 30001..30033,
        }
    }
}

/// Builds derivations in a local store.
///
/// If this process ends, so do the builders, and the store has no traces of their outputs.
pub struct Builder {
    store: Arc<LocalStore>,
    options: Options,
    log: store::Log,
}

/// The derivations that are to be built. Those that run are only in `unfinished`.
struct Progress {
    waiting: BTreeSet<StorePath>,
    unfinished: BTreeSet<StorePath>,
    failure: Option<Error>,
}

impl fmt::Debug for Builder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { store, options, log: _ } = self;
        f.debug_struct("Builder").field("store", store).field("options", options).finish()
    }
}

impl Build for Builder {
    fn store(&self) -> &dyn Store {
        &*self.store
    }

    /// Outputs that no binary cache has are built after everything that they need. The paths stay
    /// valid until the store is closed.
    ///
    /// Builders that run when an error occurs are completed, and the first error is returned.
    fn realise(&self, paths: &BTreeSet<DerivingPath>) -> store::Result<()> {
        let mut constants = Vec::new();
        let mut outputs: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        for path in paths {
            match path {
                DerivingPath::Constant(path) => constants.push(path.clone()),
                DerivingPath::Output { derivation, output } => {
                    outputs.entry(derivation.clone()).or_default().insert(output.clone());
                }
            }
        }
        let missing = self.store.substitute(&self.options.caches, constants, &self.log)?;
        if let Some(path) = missing.into_iter().next() {
            return Err(store::Error::NotValid(path));
        }
        self.build_outputs(&outputs).map_err(|error| match error {
            Error::Store(error) => error,
            error => store::Error::Other(Box::new(error)),
        })
    }
}

impl Builder {
    /// A builder for `store`, which reports to `log`.
    #[must_use]
    pub const fn new(store: Arc<LocalStore>, options: Options, log: store::Log) -> Self {
        Self { store, options, log }
    }

    /// Builds the derivation at `path` again and compares the outputs with those in the store, which
    /// stay as they are.
    ///
    /// # Errors
    ///
    /// If a derivation is not valid or cannot be built here, a builder fails, an operation on the
    /// store fails, or an output differs, which is [`Error::NotReproducible`].
    pub fn check(&self, path: &StorePath) -> Result<()> {
        self.store.add_temp_root(path)?;
        let mut derivation = self.store.derivation(path)?;
        let mut expected = BTreeMap::new();
        for output in derivation.output_paths()?.into_values() {
            self.store.add_temp_root(&output)?;
            let info = self.store.info(&output)?;
            let info = info.ok_or_else(|| store::Error::NotValid(output.clone()))?;
            expected.insert(output, info.nar_hash);
        }
        self.build_outputs(&derivation.input_derivations)?;
        let _locks = self.lock(&derivation)?;
        self.run(path, &mut derivation, |mut outputs| {
            outputs.retain(|path, output| output.info.nar_hash != expected[path]);
            if outputs.is_empty() {
                Ok(())
            } else {
                Err(Error::NotReproducible(outputs.into_keys().collect()))
            }
        })
    }

    /// Makes outputs valid: their names by the path of the derivation.
    fn build_outputs(&self, wanted: &BTreeMap<StorePath, BTreeSet<String>>) -> Result<()> {
        self.build_all(&self.plan(wanted)?)
    }

    /// Copies what the binary caches have, and returns the derivations to build.
    fn plan(
        &self,
        wanted: &BTreeMap<StorePath, BTreeSet<String>>,
    ) -> Result<BTreeMap<StorePath, Derivation>> {
        let mut builds = BTreeMap::new();
        let mut next = wanted.clone();
        while !next.is_empty() {
            // The derivations with outputs that are not valid, each with these outputs.
            let mut incomplete = Vec::new();
            let mut substitutable = Vec::new();
            for (path, names) in std::mem::take(&mut next) {
                if builds.contains_key(&path) {
                    continue;
                }
                self.store.add_temp_root(&path)?;
                if !self.store.is_valid(&path)? {
                    return Err(store::Error::NotValid(path).into());
                }
                let derivation = self.store.derivation(&path)?;
                let mut missing = Vec::new();
                for output in select_outputs(&path, &derivation, &names)? {
                    self.store.add_temp_root(&output)?;
                    if !self.store.is_valid(&output)? {
                        missing.push(output);
                    }
                }
                if missing.is_empty() {
                    continue;
                }
                let attributes = Attributes::new(&path, &derivation)?;
                if attributes.flag("allowSubstitutes")?.unwrap_or(true) {
                    substitutable.extend(missing.iter().cloned());
                }
                drop(attributes);
                incomplete.push((path, derivation, missing));
            }
            self.store.substitute(&self.options.caches, substitutable, &self.log)?;
            for (path, derivation, missing) in incomplete {
                let mut is_complete = true;
                for output in &missing {
                    is_complete &= self.store.is_valid(output)?;
                }
                if !is_complete {
                    for (input, names) in &derivation.input_derivations {
                        next.entry(input.clone()).or_default().extend(names.iter().cloned());
                    }
                    builds.insert(path, derivation);
                }
            }
        }
        Ok(builds)
    }

    /// Builds the derivations, each after its inputs, several at a time.
    fn build_all(&self, builds: &BTreeMap<StorePath, Derivation>) -> Result<()> {
        let all: BTreeSet<_> = builds.keys().cloned().collect();
        let progress =
            Mutex::new(Progress { waiting: all.clone(), unfinished: all, failure: None });
        let changed = Condvar::new();
        let work = || {
            let mut state = progress.lock().unwrap_or_else(PoisonError::into_inner);
            while state.failure.is_none() && !state.waiting.is_empty() {
                let is_ready = |path: &&StorePath| {
                    let inputs = &builds[*path].input_derivations;
                    inputs.keys().all(|input| !state.unfinished.contains(input))
                };
                let Some(path) = state.waiting.iter().find(is_ready).cloned() else {
                    state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                state.waiting.remove(&path);
                drop(state);
                let result = self.build(&path, builds[&path].clone());
                state = progress.lock().unwrap_or_else(PoisonError::into_inner);
                match result {
                    Ok(()) => _ = state.unfinished.remove(&path),
                    Err(error) => _ = state.failure.get_or_insert(error),
                }
                changed.notify_all();
            }
        };
        thread::scope(|scope| {
            for _ in 0..self.options.jobs.clamp(1, builds.len().max(1)) {
                scope.spawn(work);
            }
        });
        let progress = progress.into_inner().unwrap_or_else(PoisonError::into_inner);
        progress.failure.map_or(Ok(()), Err)
    }

    /// Makes the outputs of a derivation valid, whose inputs are valid.
    fn build(&self, path: &StorePath, mut derivation: Derivation) -> Result<()> {
        let mut is_complete = true;
        let _locks = self.lock(&derivation)?;
        for output in derivation.output_paths()?.values() {
            self.store.add_temp_root(output)?;
            is_complete &= self.store.is_valid(output)?;
        }
        if is_complete {
            // Another process has built it meanwhile.
            return Ok(());
        }
        (self.log)(Event::Building(path));
        self.run(path, &mut derivation, |outputs| outputs::register(&self.store, outputs))
    }

    /// Locks the outputs of a derivation, in the same order as every other process.
    fn lock(&self, derivation: &Derivation) -> Result<Vec<store::LockFile>> {
        let paths: BTreeSet<_> = derivation.output_paths()?.into_values().collect();
        Ok(paths.iter().map(|path| self.store.lock(path)).collect::<Result<_, _>>()?)
    }

    /// Runs the builder of a derivation, whose inputs are valid and whose outputs are locked, and
    /// calls `take` with the outputs.
    fn run(
        &self,
        path: &StorePath,
        derivation: &mut Derivation,
        take: impl FnOnce(BTreeMap<StorePath, Output>) -> Result<()>,
    ) -> Result<()> {
        resolve_placeholders(derivation)?;
        let attributes = Attributes::new(path, derivation)?;
        self.check_support(path, derivation, &attributes)?;
        let inputs = self.inputs(derivation)?;
        let user = if geteuid().is_root() {
            Some(User::acquire(&self.store, self.options.users.clone())?)
        } else {
            None
        };
        let mut paths = self.options.paths.clone();
        let kvm = PathBuf::from("/dev/kvm");
        if self.options.features.contains("kvm") && kvm.exists() {
            paths.insert(kvm.clone(), kvm);
        }
        let sandbox = Sandbox::new(
            &self.store,
            path,
            user.as_ref().map(|user| user.id),
            &inputs,
            &paths,
            matches!(derivation.outputs, Outputs::Fixed(_)),
            derivation.platform.starts_with(b"i686-") || derivation.platform.starts_with(b"armv"),
        )?;
        let cores = self.options.cores;
        let environment = Environment::new(
            &self.store,
            derivation,
            &attributes,
            &inputs,
            cores,
            sandbox.build_directory(),
        )?;
        for (name, contents) in &environment.files {
            sandbox.add_file(name, contents)?;
        }
        let program = Program {
            path: derivation.builder.clone(),
            arguments: derivation.arguments.clone(),
            environment: environment.variables.into_iter().collect(),
        };
        let mut file = LogFile::create(&self.store, path)?;
        let status = sandbox.run(&self.options.sandbox, program, |output| {
            (self.log)(Event::Output(path, output));
            file.write(output)
        });
        file.finish()?;
        let status = status?;
        if !status.success() {
            return Err(Error::Builder { derivation: path.clone(), status });
        }
        take(outputs::collect(&self.store, path, derivation, &attributes, &sandbox, &inputs)?)
    }

    /// Checks that this machine can run the builder.
    fn check_support(
        &self,
        path: &StorePath,
        derivation: &Derivation,
        attributes: &Attributes<'_>,
    ) -> Result<()> {
        let unsupported =
            |requirement| Err(Error::Unsupported { derivation: path.clone(), requirement });
        let builtin = derivation.builder.strip_prefix(b"builtin:");
        if let Some(name) = builtin {
            if !builtins::NAMES.iter().any(|known| known.as_bytes() == name) {
                return unsupported(format!("the builder `{}`", derivation.builder));
            }
        } else if !self.options.systems.iter().any(|system| derivation.platform == system.as_str())
        {
            return unsupported(format!("the system `{}`", derivation.platform));
        }
        for feature in attributes.list("requiredSystemFeatures")?.unwrap_or_default() {
            if !self.options.features.contains(&feature) {
                return unsupported(format!("the feature `{feature}`"));
            }
        }
        Ok(())
    }

    /// The paths that the builder may read: the closure of the inputs, and of the paths that all
    /// builders may use.
    fn inputs(&self, derivation: &Derivation) -> Result<BTreeSet<StorePath>> {
        let mut inputs = derivation.input_sources.clone();
        for (input, names) in &derivation.input_derivations {
            inputs.extend(select_outputs(input, &self.store.derivation(input)?, names)?);
        }
        for source in self.options.paths.values() {
            if let Some((path, _)) = source.to_str().and_then(|path| StorePath::split(path).ok())
                && self.store.is_valid(&path)?
            {
                inputs.insert(path);
            }
        }
        let closure = self.store.closure(&inputs)?;
        Ok(closure.into_iter().map(|info| info.path).collect())
    }
}

/// The paths of the outputs `names` of the derivation at `path`.
fn select_outputs(
    path: &StorePath,
    derivation: &Derivation,
    names: &BTreeSet<String>,
) -> Result<Vec<StorePath>> {
    let mut paths = derivation.output_paths()?;
    names
        .iter()
        .map(|name| {
            paths
                .remove(name.as_str())
                .ok_or_else(|| Error::UnknownOutput(path.clone(), name.clone()))
        })
        .collect()
}
