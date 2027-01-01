//! The calls of the older programs of Nix that NixOS, nix-darwin and other machines make.

use std::collections::BTreeSet;
use std::io::{self, BufReader};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{env, fs};

use anstream::eprintln;
use anyhow::{Context as _, Result, bail};
use clap::{Args, Parser};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use store::{DerivingPath, Encoding, GarbageOptions, LocalStore, Relation, StorePath};

use crate::commands::{print, print_failures, print_garbage};
use crate::options::StoreOptions;
use crate::serve::serve;
use crate::stores::{Opened, store_path};

/// Reads and changes the store
#[derive(Debug, Parser)]
#[command(name = "nix-store")]
pub(crate) struct NixStore {
    #[command(flatten)]
    options: StoreOptions,
    #[command(flatten)]
    operation: Operation,
    #[command(flatten)]
    query: Query,
    #[command(flatten)]
    print: Print,
    /// What the operation is about, unless it is the whole store or the standard input
    #[arg(conflicts_with_all = ["gc", "import", "load_db"])]
    paths: Vec<PathBuf>,
}

#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
#[expect(clippy::struct_excessive_bools, reason = "each one is an option")]
struct Operation {
    /// Print what the store knows about paths
    #[arg(long, short)]
    query: bool,
    /// Build derivations, and make other paths valid
    #[arg(long, short)]
    realise: bool,
    /// Delete paths that nothing needs
    #[arg(long)]
    delete: bool,
    /// Delete all paths that nothing needs
    #[arg(long)]
    gc: bool,
    /// Write paths to the standard output
    #[arg(long)]
    export: bool,
    /// Add the paths at the standard input
    #[arg(long)]
    import: bool,
    /// Make the paths valid that the standard input describes
    #[arg(long)]
    load_db: bool,
    /// Fail if a path is not valid
    #[arg(long)]
    check_validity: bool,
}

/// What `--query` prints.
#[derive(Args, Debug)]
#[group(multiple = false, requires = "query")]
#[expect(clippy::struct_excessive_bools, reason = "each one is an option")]
struct Query {
    /// The paths that these refer to
    #[arg(long)]
    references: bool,
    /// The closures
    #[arg(long, short = 'R')]
    requisites: bool,
    /// The paths that refer to these
    #[arg(long)]
    referrers: bool,
    /// The derivations that the paths come from
    #[arg(long, short)]
    deriver: bool,
    /// The outputs of derivations
    #[arg(long)]
    outputs: bool,
    /// The roots that keep the paths
    #[arg(long)]
    roots: bool,
    /// The hashes of the archives
    #[arg(long)]
    hash: bool,
}

/// What `--gc` prints, without deleting anything.
#[derive(Args, Debug)]
#[group(multiple = false, requires = "gc")]
#[expect(clippy::struct_field_names, reason = "these are the names of the options")]
struct Print {
    #[arg(long)]
    print_roots: bool,
    #[arg(long)]
    print_live: bool,
    #[arg(long)]
    print_dead: bool,
}

/// Manages the generations of a profile
#[derive(Debug, Parser)]
#[command(name = "nix-env")]
pub(crate) struct NixEnv {
    #[command(flatten)]
    options: StoreOptions,
    #[arg(long, short, value_name = "PATH")]
    profile: PathBuf,
    #[command(flatten)]
    operation: ProfileOperation,
}

#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
struct ProfileOperation {
    /// Make a path the next generation
    #[arg(long, value_name = "PATH")]
    set: Option<PathBuf>,
    /// Print the generations
    #[arg(long)]
    list_generations: bool,
    /// Lead the profile to this generation
    #[arg(long, value_name = "NUMBER")]
    switch_generation: Option<u64>,
    /// Lead the profile to the last generation before the current one
    #[arg(long)]
    rollback: bool,
}

/// Deletes old generations of profiles, and all paths that nothing needs
#[derive(Debug, Parser)]
#[command(name = "nix-collect-garbage")]
pub(crate) struct NixCollectGarbage {
    #[command(flatten)]
    options: StoreOptions,
    /// Delete the generations that were not current in the last days, such as `30d`
    #[arg(long, value_name = "DAYS", value_parser = days)]
    delete_older_than: Option<Duration>,
}

/// Serves the store to the client at the standard input
#[derive(Debug, Parser)]
#[command(name = "nix-daemon")]
pub(crate) struct NixDaemon {
    #[command(flatten)]
    options: StoreOptions,
    #[arg(long, required = true)]
    stdio: bool,
}

fn days(text: &str) -> Result<Duration> {
    let days = text.strip_suffix('d').and_then(|days| days.parse::<u32>().ok());
    let days = days.filter(|days| *days > 0);
    let days = days.with_context(|| format!("'{text}' is not a number of days, such as 30d"))?;
    Ok(Duration::from_hours(u64::from(days) * 24))
}

fn print_paths(paths: impl IntoIterator<Item = StorePath>) -> Result<()> {
    paths.into_iter().try_for_each(|path| print(&path.to_string()))
}

fn print_files(files: &BTreeSet<PathBuf>) -> Result<()> {
    files.iter().try_for_each(|file| print(&file.to_string_lossy()))
}

/// The outputs of a derivation, and otherwise the path itself.
fn outputs(opened: &Opened, path: &StorePath) -> Result<Vec<StorePath>> {
    if path.derivation_name().is_none() {
        return Ok(vec![path.clone()]);
    }
    Ok(opened.store.derivation(path)?.output_paths()?.into_values().collect())
}

impl NixStore {
    pub(crate) fn run(&self) -> Result<()> {
        if self.operation.load_db {
            let store = LocalStore::open(self.options.root()?)?;
            return Ok(store.load(BufReader::new(io::stdin()))?);
        }
        let opened = self.options.open(&self.options.store)?;
        let paths: Vec<_> = self.paths.iter().map(|it| store_path(it)).collect::<Result<_>>()?;
        let set: BTreeSet<_> = paths.iter().cloned().collect();
        let operation = &self.operation;
        if operation.query {
            self.query.run(&opened, &paths)
        } else if operation.realise {
            realise(&opened, &paths)
        } else if operation.delete {
            print_garbage(&opened.store.delete(&set)?)
        } else if operation.gc {
            self.print.run(&opened)
        } else if operation.export {
            Ok(store::export(&*opened.store, &set, &mut io::stdout())?)
        } else if operation.import {
            print_paths(store::import(&*opened.store, &mut io::stdin().lock())?)
        } else {
            let valid = opened.store.valid(&set)?;
            match set.difference(&valid).next() {
                Some(path) => bail!("path '{path}' is not valid"),
                None => Ok(()),
            }
        }
    }
}

/// The status with which `nix-store` ends because of an error. It says why a build in a local store has failed.
pub(crate) fn status(error: &anyhow::Error) -> u8 {
    let Some(store::Error::Other(error)) = error.downcast_ref() else { return 1 };
    let mut error = error.downcast_ref::<build::Error>();
    while let Some(build::Error::Shared(inner)) = error {
        error = Some(&**inner);
    }
    match error {
        Some(build::Error::Builder { .. } | build::Error::Dependencies { .. }) => 100,
        Some(build::Error::TimedOut { .. }) => 101,
        Some(build::Error::HashMismatch { .. }) => 102,
        Some(build::Error::NotReproducible(_)) => 104,
        _ => 1,
    }
}

fn realise(opened: &Opened, paths: &[StorePath]) -> Result<()> {
    let mut wanted = BTreeSet::new();
    let mut results = Vec::new();
    for path in paths {
        if path.derivation_name().is_none() {
            wanted.insert(DerivingPath::Constant(path.clone()));
            results.push(path.clone());
            continue;
        }
        for (output, result) in opened.store.derivation(path)?.output_paths()? {
            let (derivation, output) = (path.clone(), output.to_owned());
            wanted.insert(DerivingPath::Output { derivation, output });
            results.push(result);
        }
    }
    opened.builder.realise(&wanted)?;
    print_paths(results)
}

impl Query {
    fn run(&self, opened: &Opened, paths: &[StorePath]) -> Result<()> {
        let store = &*opened.store;
        let info = |path: &StorePath| {
            store.info(path)?.with_context(|| format!("path '{path}' is not valid"))
        };
        if self.requisites {
            let closure = store.closure(&paths.iter().cloned().collect())?;
            return print_paths(closure.into_iter().map(|info| info.path));
        }
        if self.references || self.referrers {
            let mut found = BTreeSet::new();
            for path in paths {
                found.append(&mut if self.references {
                    info(path)?.references
                } else {
                    info(path)?;
                    store.related(path, Relation::Referrer)?
                });
            }
            return print_paths(store.sort(&found)?.into_iter().map(|info| info.path));
        }
        if self.roots {
            // Before the questions below, which make temporary roots.
            let mut roots = store.roots()?;
            let mut keeping = BTreeSet::new();
            let mut next = paths.to_vec();
            while let Some(path) = next.pop() {
                if keeping.insert(path.clone()) {
                    for relation in opened.garbage.kept() {
                        next.extend(store.related(&path, relation.inverse())?);
                    }
                }
            }
            roots.retain(|(path, _)| keeping.contains(path));
            return roots.iter().try_for_each(|(path, source)| print_root(path, source));
        }
        for path in paths {
            if self.deriver {
                let deriver = info(path)?.deriver.map(|path| path.to_string());
                print(&deriver.unwrap_or_else(|| "unknown-deriver".to_owned()))?;
            } else if self.hash {
                let hash = info(path)?.nar_hash;
                print(&format!("{}:{}", hash.algorithm(), hash.encode(Encoding::Nix32)))?;
            } else {
                // `--outputs`, which is the default.
                print_paths(outputs(opened, path)?)?;
            }
        }
        Ok(())
    }
}

fn print_root(path: &StorePath, source: &Path) -> Result<()> {
    print(&format!("{} -> {path}", source.display()))
}

impl Print {
    fn run(&self, opened: &Opened) -> Result<()> {
        let store = &*opened.store;
        if self.print_roots {
            let mut roots: Vec<_> = store.roots()?.into_iter().collect();
            roots.sort_unstable_by(|(_, source), (_, other)| source.cmp(other));
            return roots.iter().try_for_each(|(path, source)| print_root(path, source));
        }
        if self.print_dead || self.print_live {
            let dead = store.dead_paths(opened.garbage)?;
            print_failures(&dead.failures);
            if self.print_dead {
                return print_files(&dead.paths);
            }
            let paths = store.paths()?.iter().map(|path| path.to_string().into()).collect();
            return print_files(&(&paths - &dead.paths));
        }
        print_garbage(&store.collect_garbage(opened.garbage)?)
    }
}

impl NixEnv {
    pub(crate) fn run(&self) -> Result<()> {
        let profile = std::path::absolute(&self.profile)?;
        if let Some(path) = &self.operation.set {
            let opened = self.options.open(&self.options.store)?;
            let mut path = store_path(path)?;
            let mut wanted = DerivingPath::Constant(path.clone());
            if path.derivation_name().is_some() {
                let derivation = opened.store.derivation(&path)?;
                let output = derivation.output_paths()?.remove("out");
                let output = output.with_context(|| format!("'{path}' has no output 'out'"))?;
                wanted = DerivingPath::Output { derivation: path, output: "out".to_owned() };
                path = output;
            }
            opened.builder.realise(&[wanted].into())?;
            return Ok(store::set_profile(&*opened.store, &profile, &path)?);
        }
        let number = self.operation.switch_generation;
        if number.is_some() || self.operation.rollback {
            return Ok(store::switch_generation(&profile, number)?);
        }
        for generation in store::generations(&profile)? {
            let time = Timestamp::try_from(generation.time)?.to_zoned(TimeZone::system());
            let current = if generation.is_current { "(current)" } else { "" };
            let time = time.strftime("%Y-%m-%d %H:%M:%S");
            print(&format!("{:>4}   {time}   {current}", generation.number))?;
        }
        Ok(())
    }
}

impl NixCollectGarbage {
    pub(crate) fn run(&self) -> Result<()> {
        let opened = self.options.open(&self.options.store)?;
        if let Some(age) = self.delete_older_than {
            let time = SystemTime::now().checked_sub(age).context("this is too long ago")?;
            let state = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
            let state = state.or_else(|| Some(eval::home_directory()?.join(".local/state")));
            let store = opened.store.directory().and_then(Path::parent);
            let system = store.map(|store| store.join("var/nix/profiles"));
            for directory in [system, state.map(|state| state.join("nix/profiles"))] {
                if let Some(directory) = directory.filter(|directory| directory.is_dir()) {
                    delete_generations(&directory, time, rustix::process::geteuid().as_raw());
                }
            }
        }
        let options = GarbageOptions { max_freed: u64::MAX, ..opened.garbage };
        print_garbage(&opened.store.collect_garbage(options)?)
    }
}

/// Deletes the generations that were not current at `time` or later, of each profile below `directory`. The directories
/// of other users than `user` stay as they are: root could wait there for a lock, or change something else in place of a
/// profile.
fn delete_generations(directory: &Path, time: SystemTime, user: u32) {
    let report = |path: &Path, error: &dyn std::fmt::Display| {
        eprintln!("warning: the generations in '{}' stay: {error}", path.display());
    };
    match directory.symlink_metadata() {
        Ok(metadata) if metadata.uid() == user => {}
        Ok(_) if user == 0 => return report(directory, &"it belongs to another user"),
        // That of the system does not concern this user.
        Ok(_) => return,
        Err(error) => return report(directory, &error),
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => return report(directory, &error),
    };
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => return report(directory, &error),
        };
        if path.is_symlink() {
            let is_profile =
                fs::read_link(&path).is_ok_and(|it| it.to_string_lossy().ends_with("-link"));
            match is_profile.then(|| store::delete_generations(&path, time)) {
                Some(Ok(deleted)) => {
                    for generation in deleted {
                        eprintln!("removing profile version {}", generation.number);
                    }
                }
                Some(Err(error)) => report(&path, &error),
                None => {}
            }
        } else if path.is_dir() {
            delete_generations(&path, time, user);
        }
    }
}

impl NixDaemon {
    pub(crate) fn run(&self) -> Result<()> {
        serve(&self.options)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use store::Store as _;

    use super::*;

    #[test]
    fn profiles_of_other_users_stay() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let profiles = directory.path().join("profiles");
        for name in ["1", "2"] {
            let path = store.add_text(name, b"", BTreeSet::new()).unwrap();
            store::set_profile(&store, &profiles.join("a"), &path).unwrap();
        }
        let user = profiles.metadata().unwrap().uid();
        let left = |user| {
            let later = SystemTime::now() + Duration::from_secs(1);
            delete_generations(&profiles, later, user);
            store::generations(&profiles.join("a")).unwrap().len()
        };
        assert_eq!((left(user + 1), left(user)), (2, 1));
    }
}
