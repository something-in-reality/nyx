//! Profiles: links whose earlier targets are kept as generations.

use std::fs;
use std::io;
use std::path::Path;

use crate::error::IoContext as _;
use crate::lock::LockFile;
use crate::{Error, Result, Store, StorePath, replace_link};

/// Lets `profile` lead to `path`, as `nix-env --set` does.
///
/// The profile is a link to its current generation, the link `<profile>-<number>-link` beside it. A
/// new generation has the next number, unless the last one leads to `path` already. The directory of
/// the profile is created if it does not exist.
///
/// # Errors
///
/// If `path` is not valid, the store is on another machine, or writing fails.
pub fn set_profile(store: &dyn Store, profile: &Path, path: &StorePath) -> Result<()> {
    let (Some(directory), Some(name)) =
        (profile.parent(), profile.file_name().and_then(|name| name.to_str()))
    else {
        let source = io::ErrorKind::InvalidFilename.into();
        return Err(Error::Io { path: profile.to_owned(), source });
    };
    fs::create_dir_all(directory).at(directory)?;
    let _lock = LockFile::acquire(directory.join(format!("{name}.lock")))?;
    let mut last = 0;
    for entry in fs::read_dir(directory).at(directory)? {
        let file = entry.at(directory)?.file_name();
        let number = file.to_str().and_then(|file| {
            file.strip_prefix(name)?.strip_prefix('-')?.strip_suffix("-link")?.parse().ok()
        });
        last = last.max(number.unwrap_or(0));
    }
    let generation = |number: u64| format!("{name}-{number}-link");
    let is_last = fs::read_link(directory.join(generation(last)))
        .is_ok_and(|target| target == Path::new(&path.to_string()));
    let number = if is_last { last } else { last + 1 };
    store.add_root(&directory.join(generation(number)), path)?;
    replace_link(Path::new(&generation(number)), profile)
}
