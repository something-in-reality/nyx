//! What becomes of the files that a builder leaves behind.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::thread;

use store::{
    Algorithm, ContentAddress, Derivation, Hash, Hasher, LocalStore, Method, Outputs, PathInfo,
    Store as _, StorePath, canonicalize, nar,
};

use crate::attributes::{Attributes, Checks};
use crate::error::IoContext as _;
use crate::references::Scanner;
use crate::sandbox::Sandbox;
use crate::{Error, Result};

/// An output with its final metadata, which is not in the store yet.
#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) info: PathInfo,
    files: PathBuf,
}

/// Takes the outputs of a derivation out of the sandbox, in which no process runs any more.
///
/// `inputs` are the paths that the builder could read.
pub(crate) fn collect(
    store: &LocalStore,
    path: &StorePath,
    derivation: &Derivation,
    attributes: &Attributes<'_>,
    sandbox: &Sandbox,
    inputs: &BTreeSet<StorePath>,
) -> Result<BTreeMap<StorePath, Output>> {
    let paths = derivation.output_paths()?;
    let mut outputs = BTreeMap::new();
    let mut all_checks = Vec::new();
    for (name, output) in &paths {
        let checks = attributes.checks(name)?;
        let mut files = sandbox.take_output(output)?;
        check_files(output, &files)?;
        let mut address = None;
        if let Outputs::Fixed(expected) = &derivation.outputs {
            let copy = sandbox.private_file();
            copy_files(&files, &copy)?;
            files = copy;
            address = Some(*expected);
        }
        canonicalize(&files)?;
        let mut hasher = Hasher::new(Algorithm::Sha256);
        let mut scanner = Scanner::new(inputs.iter().chain(paths.values()));
        nar::dump(&files, Tee(&mut hasher, &mut scanner))?;
        let nar_size = hasher.written();
        let nar_hash = hasher.finish();
        if let Some(address) = &address {
            check_address(path, output, &files, address, nar_hash)?;
        }
        let references =
            if checks.discards_references { BTreeSet::new() } else { scanner.finish() };
        if address.is_some() && !references.is_empty() {
            return Err(Error::Forbidden { output: output.clone(), paths: references });
        }
        let info = PathInfo {
            path: output.clone(),
            nar_hash,
            nar_size,
            references,
            deriver: Some(path.clone()),
            signatures: Vec::new(),
            content_address: address,
            is_built_here: true,
        };
        outputs.insert(output.clone(), Output { info, files });
        all_checks.push((output.clone(), checks));
    }
    for (output, checks) in &all_checks {
        check_references(store, &outputs, output, checks)?;
    }
    Ok(outputs)
}

/// Makes `outputs` valid, apart from those that are.
///
/// The caller has them locked, and has registered them with [`LocalStore::add_temp_root`].
pub(crate) fn register(store: &LocalStore, mut outputs: BTreeMap<StorePath, Output>) -> Result<()> {
    // Each output becomes valid after those that it refers to.
    while !outputs.is_empty() {
        let is_ready = |output: &Output| {
            let info = &output.info;
            info.references.iter().all(|path| *path == info.path || !outputs.contains_key(path))
        };
        let Some(path) =
            outputs.iter().find(|(_, output)| is_ready(output)).map(|(path, _)| path.clone())
        else {
            return Err(Error::Cycle(outputs.into_keys().collect()));
        };
        let Some(Output { info, files }) = outputs.remove(&path) else { continue };
        if store.is_valid(&path)? {
            continue;
        }
        let place = store.real_path(&path);
        store::remove(&place)?;
        if files.symlink_metadata().at(&files)?.is_dir() {
            // Only a directory that is writable can move to another one.
            fs::set_permissions(&files, Permissions::from_mode(0o755)).at(&files)?;
        }
        fs::rename(&files, &place).at(&place)?;
        canonicalize(&place)?;
        store.register(&info)?;
    }
    Ok(())
}

/// Checks that the builder has created an output that only its user could change.
fn check_files(output: &StorePath, files: &Path) -> Result<()> {
    let metadata = match files.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(Error::MissingOutput(output.clone()));
        }
        metadata => metadata.at(files)?,
    };
    if !metadata.is_symlink() && metadata.mode() & 0o022 != 0 {
        return Err(invalid(output, "its group or everyone may write to it"));
    }
    Ok(())
}

/// Copies the files of a fixed output.
///
/// Its builder has shared the network with other processes, and may have given them open files.
fn copy_files(files: &Path, copy: &Path) -> Result<()> {
    let (reader, writer) = io::pipe().at("pipe")?;
    let (dumped, restored) = thread::scope(|scope| {
        let dump = scope.spawn(|| nar::dump(files, writer));
        let restored = nar::restore(reader, copy);
        (dump.join().expect("writing an archive does not panic"), restored)
    });
    match dumped {
        // The other side has failed.
        Err(store::Error::Io { source, .. } | store::Error::Stream(source))
            if source.kind() == io::ErrorKind::BrokenPipe => {}
        dumped => dumped?,
    }
    Ok(restored?)
}

/// Checks that a fixed output has the contents that its derivation says.
fn check_address(
    derivation: &StorePath,
    output: &StorePath,
    files: &Path,
    address: &ContentAddress,
    nar_hash: Hash,
) -> Result<()> {
    let mut hasher = Hasher::new(address.hash.algorithm());
    let actual = match address.method {
        Method::Nar if nar_hash.algorithm() == address.hash.algorithm() => nar_hash,
        Method::Nar => {
            nar::dump(files, &mut hasher)?;
            hasher.finish()
        }
        Method::Flat | Method::Text => {
            let metadata = files.symlink_metadata().at(files)?;
            if !metadata.is_file() || metadata.mode() & 0o111 != 0 {
                return Err(invalid(output, "it is not a regular file that is not executable"));
            }
            io::copy(&mut fs::File::open(files).at(files)?, &mut hasher).at(files)?;
            hasher.finish()
        }
    };
    if actual == address.hash {
        Ok(())
    } else {
        Err(Error::HashMismatch {
            derivation: derivation.clone(),
            expected: address.hash.into(),
            actual: actual.into(),
        })
    }
}

/// Checks the references, the closure and the size of an output.
fn check_references(
    store: &LocalStore,
    outputs: &BTreeMap<StorePath, Output>,
    output: &StorePath,
    checks: &Checks,
) -> Result<()> {
    let info = &outputs[output].info;
    let check = |references: &BTreeSet<StorePath>,
                 allowed: &Option<BTreeSet<StorePath>>,
                 disallowed: &BTreeSet<StorePath>| {
        let is_forbidden = |path: &&StorePath| {
            disallowed.contains(path)
                || allowed.as_ref().is_some_and(|allowed| !allowed.contains(path))
        };
        let paths: BTreeSet<_> = references.iter().filter(is_forbidden).cloned().collect();
        if paths.is_empty() {
            Ok(())
        } else {
            Err(Error::Forbidden { output: output.clone(), paths })
        }
    };
    check(&info.references, &checks.allowed_references, &checks.disallowed_references)?;

    let mut requisites = BTreeSet::new();
    let mut size = 0;
    let mut remaining = vec![output.clone()];
    let mut others = BTreeSet::new();
    while let Some(path) = remaining.pop() {
        match outputs.get(&path) {
            Some(output) if requisites.insert(path.clone()) => {
                size += output.info.nar_size;
                remaining.extend(output.info.references.iter().cloned());
            }
            Some(_) => {}
            None => _ = others.insert(path),
        }
    }
    for info in store.closure(&others)? {
        size += info.nar_size;
        requisites.insert(info.path);
    }
    if !checks.requires_itself || !info.references.contains(output) {
        requisites.remove(output);
    }
    check(&requisites, &checks.allowed_requisites, &checks.disallowed_requisites)?;

    for (size, max, what) in
        [(info.nar_size, checks.max_size, "it"), (size, checks.max_closure_size, "its closure")]
    {
        if let Some(max) = max.filter(|max| size > *max) {
            return Err(invalid(output, &format!("{what} has {size} bytes, and may have {max}")));
        }
    }
    Ok(())
}

fn invalid(output: &StorePath, reason: &str) -> Error {
    Error::InvalidOutput { output: output.clone(), reason: reason.to_owned() }
}

/// Writes to two writers.
struct Tee<A, B>(A, B);

impl<A: io::Write, B: io::Write> io::Write for Tee<A, B> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.write_all(data)?;
        self.1.write_all(data)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
