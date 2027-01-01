//! What a store does, wherever it is.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, PipeReader, Write};
use std::panic::resume_unwind;
use std::path::Path;
use std::sync::mpsc;
use std::{fmt, thread};

use crate::{
    Algorithm, ContentAddress, Derivation, Error, Hash, Hasher, Method, PathInfo, Result,
    StorePath, nar,
};

/// Valid store paths with their files.
///
/// Other processes may use the store at the same time, and garbage collection by one of them removes
/// paths that no root needs. Until this value is dropped, it does not remove a path that was added with it or that
/// [`Store::valid`] has found, nor what such a path refers to. An operation on another path fails if that is not valid.
/// Valid paths always have their references.
pub trait Store: fmt::Debug + Send + Sync {
    /// The directory with the files of the store paths, or `None` if it is on another machine.
    fn directory(&self) -> Option<&Path>;

    /// Those of `paths` that are valid.
    ///
    /// # Errors
    ///
    /// If the store cannot be read.
    fn valid(&self, paths: &BTreeSet<StorePath>) -> Result<BTreeSet<StorePath>>;

    /// What is known about `path`, or `None` if it is not valid.
    ///
    /// # Errors
    ///
    /// If the store cannot be read.
    fn info(&self, path: &StorePath) -> Result<Option<PathInfo>>;

    /// Writes the archive of `path` to `writer`.
    ///
    /// # Errors
    ///
    /// If `path` is not valid, or reading or writing fails.
    fn archive(&self, path: &StorePath, writer: &mut (dyn Write + Send)) -> Result<()>;

    /// Adds the objects that are not valid. Each comes after those of `objects` that it refers to.
    ///
    /// `write` is called with each object that is added and writes its archive.
    ///
    /// # Errors
    ///
    /// If an object lacks a signature, an archive does not have the hash, the size and the content
    /// address of its object, a reference is not valid, or writing fails. The objects that were
    /// added before stay.
    fn add_all(
        &self,
        objects: &[PathInfo],
        signatures: Signatures,
        write: &mut WriteArchive<'_>,
    ) -> Result<()>;

    /// Makes `link` a link to `path`, which stays valid while the link exists.
    ///
    /// # Errors
    ///
    /// If `path` is not valid, something other than a link is at `link`, the store is on another
    /// machine, or writing fails.
    fn add_root(&self, link: &Path, path: &StorePath) -> Result<()>;

    /// Whether `path` is complete and has its references.
    ///
    /// # Errors
    ///
    /// If the store cannot be read.
    fn is_valid(&self, path: &StorePath) -> Result<bool> {
        Ok(!self.valid(&BTreeSet::from([path.clone()]))?.is_empty())
    }

    /// The paths, those that they refer to, those that these refer to, and so on, each after those
    /// that it refers to.
    ///
    /// # Errors
    ///
    /// If one of the paths is not valid, or the store cannot be read.
    fn closure(&self, paths: &BTreeSet<StorePath>) -> Result<Vec<PathInfo>> {
        let infos = sorted(paths, |path| self.info(path), |_| true)?;
        // The order does not depend on which of the paths are `paths`, as in Nix.
        let infos: BTreeMap<_, _> =
            infos.into_iter().map(|info| (info.path.clone(), info)).collect();
        sorted(&infos.keys().cloned().collect(), |path| Ok(infos.get(path).cloned()), |_| true)
    }

    /// The paths, each after those of them that it refers to.
    ///
    /// # Errors
    ///
    /// If one of the paths is not valid, or the store cannot be read.
    fn sort(&self, paths: &BTreeSet<StorePath>) -> Result<Vec<PathInfo>> {
        sorted(paths, |path| self.info(path), |path| paths.contains(path))
    }

    /// The derivation at `path`.
    ///
    /// # Errors
    ///
    /// If `path` is not a derivation, cannot be read, is one that this crate does not support, or has other contents than
    /// its path says, which is [`Error::Damaged`].
    fn derivation(&self, path: &StorePath) -> Result<Derivation> {
        let name = path.derivation_name().ok_or_else(|| Error::Path(path.to_string()))?;
        let mut archive = Vec::new();
        self.archive(path, &mut archive)?;
        // An archive of something else than a regular file has no contents that the path could follow from.
        let Ok(contents) = nar::contents(&archive) else {
            return Err(Error::Damaged(path.clone()));
        };
        let derivation = match Derivation::parse(name, contents) {
            Ok(derivation) if derivation.path()? == *path => return Ok(derivation),
            derivation => derivation,
        };
        let info = self.info(path)?.ok_or_else(|| Error::NotValid(path.clone()))?;
        let expected = PathInfo::of_text(path.name(), contents, info.references)?;
        if expected.path == *path { derivation } else { Err(Error::Damaged(path.clone())) }
    }

    /// Adds a regular file that is not executable, and returns its path.
    ///
    /// # Errors
    ///
    /// If `name` is not valid, a reference is not valid, or writing fails.
    fn add_text(
        &self,
        name: &str,
        contents: &[u8],
        references: BTreeSet<StorePath>,
    ) -> Result<StorePath> {
        let archive = nar::of_file(contents);
        let info = PathInfo::of_text(name, contents, references)?;
        self.add_all(std::slice::from_ref(&info), Signatures::Checked, &mut |_, writer| {
            writer.write_all(&archive).map_err(Error::Stream)
        })?;
        Ok(info.path)
    }

    /// Adds the `.drv` file of a derivation, and returns its path.
    ///
    /// # Errors
    ///
    /// If an input is not valid, an output does not have the right path, or writing fails.
    fn add_derivation(&self, derivation: &Derivation) -> Result<StorePath> {
        let name = format!("{}.drv", derivation.name);
        self.add_text(&name, &derivation.to_bytes()?, derivation.references())
    }

    /// Adds a copy of the files at `source` with those inside it that `filter` includes, and returns
    /// its path, which has no references.
    ///
    /// The path follows from the SHA-256 hash of what `method` says. The files do not change
    /// meanwhile.
    ///
    /// # Errors
    ///
    /// If `name` is not valid, or reading or writing fails.
    fn add_files(
        &self,
        name: &str,
        source: &Path,
        method: Method,
        filter: &(dyn Fn(&Path) -> bool + Sync),
    ) -> Result<StorePath> {
        let dump = |writer: &mut dyn Write| {
            nar::dump_filtered(source, |path, _| Ok::<_, Error>(filter(path)), writer)
        };
        let mut hasher = Hasher::new(Algorithm::Sha256);
        dump(&mut hasher)?;
        let size = hasher.written();
        let nar_hash = hasher.finish();
        let hash = match method {
            Method::Nar => nar_hash,
            Method::Flat | Method::Text => Hash::of_file(Algorithm::Sha256, source)?,
        };
        let address = ContentAddress { method, hash };
        let info = PathInfo::from_contents(name, address, BTreeSet::new(), (nar_hash, size))?;
        self.add_all(std::slice::from_ref(&info), Signatures::Checked, &mut |_, writer| {
            dump(writer)
        })?;
        Ok(info.path)
    }
}

/// The paths and the references among them that `is_included` accepts, and so on, each after those
/// that it refers to.
pub(crate) fn sorted(
    paths: &BTreeSet<StorePath>,
    info: impl Fn(&StorePath) -> Result<Option<PathInfo>>,
    is_included: impl Fn(&StorePath) -> bool,
) -> Result<Vec<PathInfo>> {
    enum Step {
        Enter(StorePath),
        Leave(Box<PathInfo>),
    }
    let mut closure = Vec::new();
    let mut seen = HashSet::new();
    let mut steps: Vec<_> = paths.iter().rev().cloned().map(Step::Enter).collect();
    while let Some(step) = steps.pop() {
        match step {
            Step::Enter(path) if seen.insert(path.clone()) => {
                let info = info(&path)?.ok_or(Error::NotValid(path))?;
                let references: Vec<_> = info
                    .references
                    .iter()
                    .rev()
                    .filter(|path| is_included(path))
                    .cloned()
                    .collect();
                steps.push(Step::Leave(Box::new(info)));
                steps.extend(references.into_iter().map(Step::Enter));
            }
            Step::Enter(_) => {}
            Step::Leave(info) => closure.push(*info),
        }
    }
    Ok(closure)
}

/// Writes the archive of an object.
pub type WriteArchive<'a> = dyn FnMut(&PathInfo, &mut (dyn Write + Send)) -> Result<()> + Send + 'a;

/// Calls `read` with the archives of `objects`, in this order, which `write` writes in another
/// thread. `read` may leave an archive before its end.
///
/// # Errors
///
/// If `write` or `read` fails.
pub fn with_archives(
    objects: &[PathInfo],
    write: &mut WriteArchive<'_>,
    read: impl FnOnce(mpsc::IntoIter<PipeReader>) -> Result<()>,
) -> Result<()> {
    let (sender, archives) = mpsc::sync_channel(0);
    let write_all = move || {
        for info in objects {
            let (reader, mut writer) = io::pipe().map_err(Error::Stream)?;
            if sender.send(reader).is_err() {
                break;
            }
            match write(info, &mut writer) {
                Err(Error::Stream(error) | Error::Io { source: error, .. })
                    if error.kind() == io::ErrorKind::BrokenPipe => {}
                result => result?,
            }
        }
        Ok(())
    };
    thread::scope(|scope| {
        let written = scope.spawn(write_all);
        let read = read(archives.into_iter());
        // An error of `write` is the cause of that of `read`.
        written.join().unwrap_or_else(|panic| resume_unwind(panic)).and(read)
    })
}

/// What a store requires of objects whose paths do not follow from their contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signatures {
    /// They have a signature by a key that the store trusts.
    Checked,
    /// The caller vouches for them. A daemon accepts this only from users that it trusts, and checks
    /// the signatures otherwise.
    Ignored,
}

/// Copies `paths` with their closures from one store to another, except for what is valid there.
/// `log` receives an [`Event::Copying`] for each path that is copied.
///
/// # Errors
///
/// If one of the paths is not valid in `from`, or adding fails as in [`Store::add_all`].
pub fn copy(
    from: &dyn Store,
    to: &dyn Store,
    paths: &BTreeSet<StorePath>,
    signatures: Signatures,
    log: &(dyn Fn(Event<'_>) + Sync),
) -> Result<()> {
    if to.valid(paths)?.len() == paths.len() {
        return Ok(());
    }
    if let Some(path) = paths.difference(&from.valid(paths)?).next() {
        return Err(Error::NotValid(path.clone()));
    }
    let mut objects = from.closure(paths)?;
    for info in &mut objects {
        info.is_built_here = false;
    }
    to.add_all(&objects, signatures, &mut |info, writer| {
        log(Event::Copying(&info.path));
        from.archive(&info.path, writer)
    })
}

/// Makes paths valid.
pub trait Build: fmt::Debug + Send + Sync {
    /// The store in which the paths become valid.
    fn store(&self) -> &dyn Store;

    /// Makes `paths` valid: copies what is available elsewhere, and builds the rest.
    ///
    /// # Errors
    ///
    /// If a derivation is not valid, a builder fails, a path is not available, or an operation on
    /// the store fails.
    fn realise(&self, paths: &BTreeSet<DerivingPath>) -> Result<()>;

    /// What [`Build::realise`] would build and copy.
    ///
    /// # Errors
    ///
    /// If a derivation is not valid, or an operation on the store fails.
    fn missing(&self, paths: &BTreeSet<DerivingPath>) -> Result<Missing>;
}

/// What has to be built and copied to make paths valid.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Missing {
    /// The derivations to build.
    pub builds: BTreeSet<StorePath>,
    /// The paths to copy.
    pub copies: BTreeSet<StorePath>,
    /// The paths that are not available.
    pub unknown: BTreeSet<StorePath>,
    /// The number of bytes to download.
    pub download_size: u64,
    /// The size of the archives of the paths to copy.
    pub nar_size: u64,
}

/// A store path, or an output of a derivation that may not be built yet.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DerivingPath {
    /// The path itself.
    Constant(StorePath),
    /// An output.
    Output {
        /// The derivation.
        derivation: StorePath,
        /// The name of the output.
        output: String,
    },
}

/// What happens while paths are made valid.
#[derive(Clone, Copy, Debug)]
pub enum Event<'a> {
    /// A path is copied from elsewhere.
    Copying(&'a StorePath),
    /// The builder of a derivation starts.
    Building(&'a StorePath),
    /// The builder of a derivation has written this line, which is without its end.
    Output(&'a StorePath, &'a [u8]),
    /// The copy or the builder has ended. Stores on other machines and daemons do not report this.
    Done(&'a StorePath),
    /// A message for the user.
    Message(&'a str),
}

impl fmt::Display for Event<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = |path: &StorePath| path.derivation_name().unwrap_or(path.name()).to_owned();
        match self {
            Self::Copying(path) => write!(f, "copying {}", name(path)),
            Self::Building(path) => write!(f, "building {}", name(path)),
            Self::Output(path, line) => {
                write!(f, "{}> {}", name(path), String::from_utf8_lossy(line))
            }
            Self::Done(path) => write!(f, "done with {}", name(path)),
            Self::Message(message) => f.write_str(message),
        }
    }
}

/// Receives the events, from several threads.
pub type Log = Box<dyn Fn(Event<'_>) + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    /// A store with one object, a regular file.
    #[derive(Debug)]
    struct One {
        info: PathInfo,
        contents: Vec<u8>,
    }

    impl Store for One {
        fn directory(&self) -> Option<&Path> {
            None
        }

        fn valid(&self, paths: &BTreeSet<StorePath>) -> Result<BTreeSet<StorePath>> {
            Ok(paths.iter().filter(|path| **path == self.info.path).cloned().collect())
        }

        fn info(&self, path: &StorePath) -> Result<Option<PathInfo>> {
            Ok((*path == self.info.path).then(|| self.info.clone()))
        }

        fn archive(&self, _: &StorePath, writer: &mut (dyn Write + Send)) -> Result<()> {
            writer.write_all(&nar::of_file(&self.contents)).map_err(Error::Stream)
        }

        fn add_all(&self, _: &[PathInfo], _: Signatures, _: &mut WriteArchive<'_>) -> Result<()> {
            unreachable!()
        }

        fn add_root(&self, _: &Path, _: &StorePath) -> Result<()> {
            unreachable!()
        }
    }

    /// Nix can have added it, and its file is as it should be.
    #[test]
    fn a_derivation_that_is_not_supported_is_not_damaged() {
        let input: StorePath = "/nix/store/00000000000000000000000000000000-input".parse().unwrap();
        let contents = format!(
            r#"Derive([("out","","r:sha256","")],[],["{input}"],"x86_64-linux","/bin/sh",[],[("out","")])"#
        );
        let info = PathInfo::of_text("floating.drv", contents.as_bytes(), [input].into()).unwrap();
        let path = info.path.clone();
        let mut store = One { info, contents: contents.into() };
        let error = store.derivation(&path).unwrap_err();
        assert!(matches!(error, Error::Derivation { .. }), "{error}");
        store.contents.clear();
        assert!(matches!(store.derivation(&path), Err(Error::Damaged(_))));
    }
}
