//! What has to be built, in which order, and building one derivation.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
use std::{env, fmt, thread};

use rustix::process::geteuid;
use store::{
    BinaryCache, Build, Derivation, DerivingPath, Event, LocalStore, Missing, Outputs, Store,
    StorePath, Substitutes,
};

use crate::attributes::Attributes;
use crate::environment::{Environment, resolve_placeholders};
use crate::log::LogFile;
use crate::outputs::{self, Output};
use crate::sandbox::{Limits, Program, Sandbox, Stop};
use crate::users::User;
use crate::{Error, Result, builtins};

/// How a [`Builder`] builds.
#[derive(Clone, Debug)]
pub struct Options {
    /// The program `nyx-sandbox`.
    pub sandbox: PathBuf,
    /// The binary caches from which outputs are copied instead of building them.
    pub caches: Vec<BinaryCache>,
    /// The number of builders that run at a time. With 0, what has to be built is an error.
    pub jobs: usize,
    /// Whether builds that do not need a failed one go on. Otherwise, a failure ends all of them.
    pub keep_going: bool,
    /// The number of lines of the output of a failed builder that its error has.
    pub log_lines: usize,
    /// How long a builder may run.
    pub timeout: Option<Duration>,
    /// How long a builder may run without any output.
    pub max_silent_time: Option<Duration>,
    /// The number of cores that a builder is told to use.
    pub cores: usize,
    /// The systems whose programs this machine can run, such as `x86_64-linux`.
    pub systems: BTreeSet<String>,
    /// What derivations may require in `requiredSystemFeatures`.
    pub features: BTreeSet<String>,
    /// Files and directories of this machine that builders may use, by their path in the sandbox.
    /// If one is a valid store path, or in it, builders also see its closure.
    pub paths: BTreeMap<PathBuf, PathBuf>,
    /// The variables that the attribute `impureEnvVars` of a derivation with a fixed output can name. Whoever may build
    /// can read them.
    pub environment: BTreeMap<OsString, OsString>,
    /// The ids of the users and groups of builders if this process is root. Each builder has its
    /// own. Otherwise, builders run as the user of this process.
    ///
    /// A root process has to let others read what it creates, as the usual `umask` of 022 does.
    pub users: Range<u32>,
}

impl Options {
    /// The options with the defaults of Nix: one builder at a time, which uses all cores, and the environment of this
    /// process.
    #[must_use]
    pub fn new(sandbox: impl Into<PathBuf>) -> Self {
        let systems: &[&str] = match (env::consts::ARCH, env::consts::OS) {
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
            keep_going: false,
            log_lines: 25,
            timeout: None,
            max_silent_time: None,
            cores: thread::available_parallelism().map_or(1, Into::into),
            systems: systems.iter().map(ToString::to_string).collect(),
            features: features.into_iter().map(ToOwned::to_owned).collect(),
            paths: BTreeMap::new(),
            environment: env::vars_os().collect(),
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

/// What [`Builder::realise`] would do.
#[derive(Clone, Debug, Default)]
pub struct Plan {
    /// The derivations to build.
    pub builds: BTreeMap<StorePath, Derivation>,
    /// The paths to copy from binary caches.
    pub copies: Substitutes,
}

/// What [`Builder::realise_each`] has done for a path.
#[derive(Clone, Debug)]
pub enum Outcome {
    /// The path was valid already.
    Valid,
    /// The path was copied from a binary cache.
    Copied,
    /// The derivation was built during this time.
    Built(Range<SystemTime>),
    /// Building the derivation failed, or that of one that it needs.
    Failed(Arc<Error>),
    /// The derivation was not built completely, because another build failed and
    /// [`Options::keep_going`] is off.
    Stopped,
}

/// The derivations that are to be built. Those that run are only in `unfinished`.
struct Progress {
    waiting: BTreeSet<StorePath>,
    unfinished: BTreeSet<StorePath>,
    times: BTreeMap<StorePath, Range<SystemTime>>,
    /// The derivations that failed, or need one that failed. Each comes after those that it needs.
    failures: Vec<(StorePath, Arc<Error>)>,
}

impl Progress {
    /// Adds the derivations to the failures that need one of them, once it is known for all that
    /// they need whether it failed.
    fn fail_dependents(&mut self, builds: &BTreeMap<StorePath, Derivation>) {
        while !self.failures.is_empty() {
            let failed: BTreeSet<_> = self.failures.iter().map(|(path, _)| path).collect();
            let failed_inputs = |path: &StorePath| {
                let inputs = builds[path].input_derivations.keys();
                let (failed, others): (Vec<_>, Vec<_>) =
                    inputs.partition(|input| failed.contains(input));
                let is_known = !others.iter().any(|input| self.unfinished.contains(*input));
                is_known.then_some(failed.len()).filter(|count| *count > 0)
            };
            let Some((path, count)) =
                self.waiting.iter().find_map(|path| Some((path.clone(), failed_inputs(path)?)))
            else {
                return;
            };
            self.waiting.remove(&path);
            self.fail(path, count);
        }
    }

    /// Adds the first of the `requested` derivations that needs the one that has ended all builds,
    /// unless that is requested itself.
    fn fail_request(
        &mut self,
        builds: &BTreeMap<StorePath, Derivation>,
        requested: &BTreeSet<StorePath>,
    ) {
        let Some((failed, _)) = self.failures.first() else { return };
        let mut needing = BTreeSet::from([failed.clone()]);
        let mut next = vec![failed.clone()];
        while let Some(path) = next.pop() {
            for (other, derivation) in builds {
                if derivation.input_derivations.contains_key(&path) && needing.insert(other.clone())
                {
                    next.push(other.clone());
                }
            }
        }
        let request = needing.intersection(requested).min_by_key(|path| path.name()).cloned();
        if let Some(request) = request.filter(|_| !requested.contains(failed)) {
            self.fail(request, 1);
        }
    }

    fn fail(&mut self, path: StorePath, count: usize) {
        let error = Error::Dependencies { derivation: path.clone(), count };
        self.failures.push((path, Arc::new(error)));
    }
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
    /// The error of a derivation that the others need is reported as a message, and that of one of
    /// `paths` is returned.
    fn realise(&self, paths: &BTreeSet<DerivingPath>) -> store::Result<()> {
        let result = self.realise_each(paths).and_then(|outcomes| {
            let failure = outcomes.into_values().find_map(|outcome| match outcome {
                Outcome::Failed(error) => Some(error),
                _ => None,
            });
            failure.map_or(Ok(()), |error| Err(Error::Shared(error)))
        });
        result.map_err(|error| match error {
            Error::Store(error) => error,
            error => store::Error::Other(Box::new(error)),
        })
    }

    fn missing(&self, paths: &BTreeSet<DerivingPath>) -> store::Result<Missing> {
        let plan = self.plan(paths).map_err(|error| match error {
            Error::Store(error) => error,
            error => store::Error::Other(Box::new(error)),
        })?;
        let copies = || plan.copies.copies();
        Ok(Missing {
            builds: plan.builds.keys().cloned().collect(),
            copies: copies().map(|info| info.info.path.clone()).collect(),
            unknown: plan.copies.missing.clone(),
            download_size: copies().filter_map(|info| info.file_size).sum(),
            nar_size: copies().map(|info| info.info.nar_size).sum(),
        })
    }
}

impl Builder {
    /// A builder for `store`, which reports to `log`.
    #[must_use]
    pub const fn new(store: Arc<LocalStore>, options: Options, log: store::Log) -> Self {
        Self { store, options, log }
    }

    /// Copies those of `paths` that a binary cache has with their closures.
    ///
    /// # Errors
    ///
    /// As those of [`LocalStore::substitute`].
    pub fn copy(&self, paths: &BTreeSet<StorePath>) -> store::Result<()> {
        self.store.substitute(&self.options.caches, paths.iter().cloned(), &self.log).map(drop)
    }

    /// Those of `paths` that a binary cache has.
    ///
    /// # Errors
    ///
    /// If a cache does not answer.
    pub fn substitutable(&self, paths: &BTreeSet<StorePath>) -> store::Result<BTreeSet<StorePath>> {
        let mut found = BTreeSet::new();
        for cache in &self.options.caches {
            found.extend(cache.valid(paths)?);
        }
        Ok(found)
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
        self.run(path, &mut derivation, &Stop::default(), |mut outputs| {
            outputs.retain(|path, output| output.info.nar_hash != expected[path]);
            if outputs.is_empty() {
                Ok(())
            } else {
                Err(Error::NotReproducible(outputs.into_keys().collect()))
            }
        })
    }

    /// Does what [`Build::realise`] does, and returns what has become of each path.
    ///
    /// # Errors
    ///
    /// If something other than a build fails, or a path is not available.
    pub fn realise_each(
        &self,
        paths: &BTreeSet<DerivingPath>,
    ) -> Result<BTreeMap<DerivingPath, Outcome>> {
        let mut valid = BTreeSet::new();
        for path in paths {
            if self.is_valid(path)? {
                valid.insert(path);
            }
        }
        let requested = paths.iter().filter_map(|path| match path {
            DerivingPath::Output { derivation, .. } => Some(derivation.clone()),
            DerivingPath::Constant(_) => None,
        });
        let progress = self.build_all(&self.prepare(paths)?.builds, &requested.collect());
        let outcome = |path: &DerivingPath| {
            if valid.contains(path) {
                return Outcome::Valid;
            }
            let DerivingPath::Output { derivation, .. } = path else { return Outcome::Copied };
            if let Some(time) = progress.times.get(derivation) {
                return Outcome::Built(time.clone());
            }
            let failure = progress.failures.iter().find(|(path, _)| path == derivation);
            match failure {
                Some((_, error)) => Outcome::Failed(error.clone()),
                None if progress.unfinished.contains(derivation) => Outcome::Stopped,
                None => Outcome::Copied,
            }
        };
        Ok(paths.iter().map(|path| (path.clone(), outcome(path))).collect())
    }

    fn is_valid(&self, path: &DerivingPath) -> Result<bool> {
        Ok(match path {
            DerivingPath::Constant(path) => self.store.is_valid(path)?,
            DerivingPath::Output { derivation, output } => {
                self.store.is_valid(derivation)? && {
                    let names = [output.clone()].into();
                    let contents = self.store.derivation(derivation)?;
                    let paths = select_outputs(derivation, &contents, &names)?;
                    self.store.valid(&paths.iter().cloned().collect())?.len() == paths.len()
                }
            }
        })
    }

    /// Makes outputs valid: their names by the path of the derivation.
    fn build_outputs(&self, wanted: &BTreeMap<StorePath, BTreeSet<String>>) -> Result<()> {
        let output = |(derivation, names): (&StorePath, &BTreeSet<String>)| {
            let derivation = derivation.clone();
            let output = |output| DerivingPath::Output { derivation: derivation.clone(), output };
            names.iter().cloned().map(output).collect::<Vec<_>>()
        };
        Ok(self.realise(&wanted.iter().flat_map(output).collect())?)
    }

    /// Copies what the binary caches have, and returns what is left to build.
    fn prepare(&self, paths: &BTreeSet<DerivingPath>) -> Result<Plan> {
        loop {
            let plan = self.plan(paths)?;
            if let Some(path) = plan.copies.missing.iter().next() {
                return Err(store::Error::NotValid(path.clone()).into());
            }
            if plan.copies.copies().next().is_none() {
                return Ok(plan);
            }
            self.store.copy(&self.options.caches, &plan.copies, &self.log)?;
        }
    }

    /// What has to be built and copied to make `paths` valid. The `missing` paths of its
    /// [`copies`](Plan::copies) are those of `paths` that are not available.
    ///
    /// The paths of the plan stay valid from then on, as after [`LocalStore::add_temp_root`].
    ///
    /// # Errors
    ///
    /// If a derivation is not valid, or a cache does not answer.
    pub fn plan(&self, paths: &BTreeSet<DerivingPath>) -> Result<Plan> {
        let mut constants = BTreeSet::new();
        let mut next: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        for path in paths {
            match path {
                DerivingPath::Constant(path) => _ = constants.insert(path.clone()),
                DerivingPath::Output { derivation, output } => {
                    next.entry(derivation.clone()).or_default().insert(output.clone());
                }
            }
        }
        let mut builds = BTreeMap::new();
        let mut copyable = constants.clone();
        while !next.is_empty() {
            // The derivations with outputs that are not valid, each with these outputs.
            let mut incomplete = Vec::new();
            let mut substitutable = BTreeSet::new();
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
            let found =
                self.store.find_substitutes(&self.options.caches, &substitutable, &self.log)?;
            for (path, derivation, missing) in incomplete {
                let is_complete = |output: &StorePath| {
                    substitutable.contains(output) && !found.missing.contains(output)
                };
                if missing.iter().all(is_complete) {
                    copyable.extend(missing);
                } else {
                    for (input, names) in &derivation.input_derivations {
                        next.entry(input.clone()).or_default().extend(names.iter().cloned());
                    }
                    builds.insert(path, derivation);
                }
            }
        }
        let mut copies = self.store.find_substitutes(&self.options.caches, &copyable, &self.log)?;
        copies.missing.retain(|path| constants.contains(path));
        Ok(Plan { builds, copies })
    }

    /// Builds the derivations, each after its inputs, several at a time.
    ///
    /// The error of a derivation that others need is also reported as a message.
    fn build_all(
        &self,
        builds: &BTreeMap<StorePath, Derivation>,
        requested: &BTreeSet<StorePath>,
    ) -> Progress {
        let all: BTreeSet<_> = builds.keys().cloned().collect();
        let progress = Mutex::new(Progress {
            waiting: all.clone(),
            unfinished: all,
            times: BTreeMap::new(),
            failures: Vec::new(),
        });
        let changed = Condvar::new();
        let stop = Stop::default();
        let work = || {
            let mut state = progress.lock().unwrap_or_else(PoisonError::into_inner);
            while !state.waiting.is_empty() && !stop.is_stopped() {
                let is_ready = |path: &&StorePath| {
                    let inputs = &builds[*path].input_derivations;
                    inputs.keys().all(|input| !state.unfinished.contains(input))
                };
                // The order does not depend on hashes, as in Nix.
                let ready = state.waiting.iter().filter(is_ready);
                let Some(path) = ready.min_by_key(|path| path.name()).cloned() else {
                    state = changed.wait(state).unwrap_or_else(PoisonError::into_inner);
                    continue;
                };
                state.waiting.remove(&path);
                drop(state);
                let start = SystemTime::now();
                let result = self.build(&path, builds[&path].clone(), &stop);
                state = progress.lock().unwrap_or_else(PoisonError::into_inner);
                match result {
                    Ok(()) => {
                        state.unfinished.remove(&path);
                        state.times.insert(path, start..SystemTime::now());
                    }
                    // The end of the builder is not a failure of its own.
                    Err(_) if stop.is_stopped() => {}
                    Err(error) => {
                        if !self.options.keep_going {
                            stop.stop();
                        }
                        if builds.values().any(|other| other.input_derivations.contains_key(&path))
                        {
                            (self.log)(Event::Message(&format!("error: {error}")));
                        }
                        state.failures.push((path, Arc::new(error)));
                    }
                }
                if self.options.keep_going {
                    state.fail_dependents(builds);
                }
                changed.notify_all();
            }
        };
        thread::scope(|scope| {
            for _ in 0..self.options.jobs.clamp(1, builds.len().max(1)) {
                scope.spawn(work);
            }
        });
        let mut progress = progress.into_inner().unwrap_or_else(PoisonError::into_inner);
        if !self.options.keep_going {
            progress.fail_request(builds, requested);
        }
        progress
    }

    /// Makes the outputs of a derivation valid, whose inputs are valid.
    fn build(&self, path: &StorePath, mut derivation: Derivation, stop: &Stop) -> Result<()> {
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
        if self.options.jobs == 0 {
            return Err(Error::Disabled(path.clone()));
        }
        self.store.make_space(format_args!("building {path}"))?;
        (self.log)(Event::Building(path));
        let result = self
            .run(path, &mut derivation, stop, |outputs| outputs::register(&self.store, outputs));
        (self.log)(Event::Done(path));
        result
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
        stop: &Stop,
        take: impl FnOnce(BTreeMap<StorePath, Output>) -> Result<()>,
    ) -> Result<()> {
        resolve_placeholders(derivation)?;
        let attributes = Attributes::new(path, derivation)?;
        self.check_support(path, derivation, &attributes)?;
        let inputs = self.inputs(derivation)?;
        let user = if geteuid().is_root() {
            Some(User::acquire(&self.store, self.options.users.clone(), &self.options.sandbox)?)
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
        let environment = Environment::new(
            &self.store,
            derivation,
            &attributes,
            &inputs,
            &self.options,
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
        let limits = Limits { total: self.options.timeout, silence: self.options.max_silent_time };
        let status = sandbox.run(&self.options.sandbox, program, stop, limits, |output| {
            (self.log)(Event::Output(path, output));
            file.write(output)
        });
        let end = file.finish(self.options.log_lines)?;
        let status = status?;
        if !status.success() {
            return Err(Error::Builder { derivation: path.clone(), status, end });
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
