//! Profiles: links whose earlier targets are kept as generations.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::error::IoContext as _;
use crate::lock::LockFile;
use crate::{Error, Result, Store, StorePath, replace_link};

/// One of the targets that a profile has had.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Generation {
    /// The number, by which generations are sorted.
    pub number: u64,
    /// The link `<profile>-<number>-link` to the store path.
    pub link: PathBuf,
    /// When the link was made.
    pub time: SystemTime,
    /// Whether the profile leads to it.
    pub is_current: bool,
}

/// The directory of a profile, and its name in it.
fn split(profile: &Path) -> Result<(&Path, &str)> {
    profile.parent().zip(profile.file_name().and_then(|name| name.to_str())).ok_or_else(|| {
        Error::Io { path: profile.to_owned(), source: io::ErrorKind::InvalidFilename.into() }
    })
}

/// The path of a link itself, without other links in it.
fn canonical(link: &Path) -> Option<PathBuf> {
    Some(link.parent()?.canonicalize().ok()?.join(link.file_name()?))
}

/// The generations of `profile`, the oldest first.
///
/// # Errors
///
/// If the directory of the profile cannot be read.
pub fn generations(profile: &Path) -> Result<Vec<Generation>> {
    let (directory, name) = split(profile)?;
    let current = fs::read_link(profile).ok().and_then(|target| canonical(&directory.join(target)));
    let mut generations = Vec::new();
    for entry in fs::read_dir(directory).at(directory)? {
        let entry = entry.at(directory)?;
        let file = entry.file_name();
        let number = file.to_str().and_then(|file| {
            file.strip_prefix(name)?.strip_prefix('-')?.strip_suffix("-link")?.parse().ok()
        });
        let Some(number) = number else { continue };
        let link = entry.path();
        let time = entry.metadata().and_then(|metadata| metadata.modified()).at(&link)?;
        let is_current = current.is_some() && current == canonical(&link);
        generations.push(Generation { number, link, time, is_current });
    }
    generations.sort_unstable_by_key(|generation| generation.number);
    Ok(generations)
}

/// Removes the generations of `profile` that were not current at `time` or later, and returns them. The one that was
/// current then stays, as does the one that the profile leads to.
///
/// # Errors
///
/// If the directory of the profile cannot be read or written.
pub fn delete_generations(profile: &Path, time: SystemTime) -> Result<Vec<Generation>> {
    let (directory, name) = split(profile)?;
    let _lock = LockFile::acquire(directory.join(format!("{name}.lock")))?;
    let mut generations = generations(profile)?;
    let current_then = generations.iter().rposition(|generation| generation.time <= time);
    generations.truncate(current_then.unwrap_or(0));
    generations.retain(|generation| !generation.is_current);
    for generation in &generations {
        fs::remove_file(&generation.link).at(&generation.link)?;
    }
    Ok(generations)
}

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
    let (directory, name) = split(profile)?;
    fs::create_dir_all(directory).at(directory)?;
    let _lock = LockFile::acquire(directory.join(format!("{name}.lock")))?;
    let last = generations(profile)?.last().map_or(0, |generation| generation.number);
    let generation = |number: u64| format!("{name}-{number}-link");
    let is_last = fs::read_link(directory.join(generation(last)))
        .is_ok_and(|target| target == Path::new(&path.to_string()));
    let number = if is_last { last } else { last + 1 };
    store.add_root(&directory.join(generation(number)), path)?;
    replace_link(Path::new(&generation(number)), profile)
}

/// Lets `profile` lead to its generation `number`, or without a number to the last one before the current.
///
/// # Errors
///
/// If there is no such generation, or the directory of the profile cannot be read or written.
pub fn switch_generation(profile: &Path, number: Option<u64>) -> Result<()> {
    let (directory, name) = split(profile)?;
    let _lock = LockFile::acquire(directory.join(format!("{name}.lock")))?;
    let generations = generations(profile)?;
    let place = match number {
        Some(number) => generations.iter().position(|generation| generation.number == number),
        None => generations.iter().position(|it| it.is_current).and_then(|it| it.checked_sub(1)),
    };
    let Some(place) = place else {
        let missing = number.map_or_else(
            || "generation before the current one".to_owned(),
            |number| format!("generation {number}"),
        );
        return Err(Error::Generation { profile: profile.to_owned(), missing });
    };
    replace_link(Path::new(&format!("{name}-{}-link", generations[place].number)), profile)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;
    use crate::LocalStore;

    #[test]
    fn generations_that_were_current_stay() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let profile = directory.path().join("profiles/system");
        let paths: Vec<_> = (0..5)
            .map(|number| store.add_text(&number.to_string(), b"", BTreeSet::new()).unwrap())
            .collect();
        let mut times = Vec::new();
        for path in &paths {
            set_profile(&store, &profile, path).unwrap();
            times.push(generations(&profile).unwrap().last().unwrap().time);
            std::thread::sleep(Duration::from_millis(20));
        }
        // One of another profile, whose name has the same start.
        set_profile(&store, &directory.path().join("profiles/system-a"), &paths[0]).unwrap();
        let numbers = |generations: &[Generation]| -> Vec<_> {
            generations.iter().map(|generation| generation.number).collect()
        };
        assert_eq!(numbers(&generations(&profile).unwrap()), [1, 2, 3, 4, 5]);
        let before = times[0] - Duration::from_secs(1);
        assert_eq!(delete_generations(&profile, before).unwrap(), []);
        // The third one was current then.
        let time = times[2] + Duration::from_millis(5);
        assert_eq!(numbers(&delete_generations(&profile, time).unwrap()), [1, 2]);
        // The profile leads back to an older one, which stays whatever its age.
        replace_link(Path::new("system-3-link"), &profile).unwrap();
        let later = times[4] + Duration::from_secs(1);
        assert_eq!(numbers(&delete_generations(&profile, later).unwrap()), [4]);
        let left = generations(&profile).unwrap();
        assert_eq!(numbers(&left), [3, 5]);
        assert!(left[0].is_current && !left[1].is_current);
        assert_eq!(fs::read_link(&left[0].link).unwrap(), Path::new(&paths[2].to_string()));
    }

    /// The link may name its directory by another path, and the generation that it leads to stays.
    #[test]
    fn the_current_generation_stays_whatever_its_name() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let profiles = directory.path().join("profiles");
        let profile = profiles.join("a");
        for name in ["1", "2", "3"] {
            let path = store.add_text(name, b"", BTreeSet::new()).unwrap();
            set_profile(&store, &profile, &path).unwrap();
        }
        std::os::unix::fs::symlink(&profiles, directory.path().join("alias")).unwrap();
        replace_link(&directory.path().join("alias/a-1-link"), &profile).unwrap();
        let later = SystemTime::now() + Duration::from_secs(1);
        let deleted = delete_generations(&profile, later).unwrap();
        assert_eq!(deleted.iter().map(|it| it.number).collect::<Vec<_>>(), [2]);
    }

    /// A user could lead root to a file of another one.
    #[test]
    fn a_link_in_the_place_of_a_lock_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let path = store.add_text("a", b"", BTreeSet::new()).unwrap();
        let other = directory.path().join("other");
        std::os::unix::fs::symlink(&other, directory.path().join("profile.lock")).unwrap();
        let profile = directory.path().join("profile");
        set_profile(&store, &profile, &path).unwrap_err();
        assert!(!other.exists());
        // Each function that changes a profile takes the lock.
        fs::remove_file(directory.path().join("profile.lock")).unwrap();
        for contents in [b"1", b"2"] {
            let path = store.add_text("a", contents, BTreeSet::new()).unwrap();
            set_profile(&store, &profile, &path).unwrap();
        }
        std::os::unix::fs::symlink(&other, directory.path().join("profile.lock")).unwrap();
        switch_generation(&profile, Some(1)).unwrap_err();
        delete_generations(&profile, SystemTime::now()).unwrap_err();
        assert!(!other.exists());
        assert_eq!(fs::read_link(&profile).unwrap(), Path::new("profile-2-link"));
    }

    /// Only a file that is removed has contents, and this one would never be.
    #[test]
    fn a_lock_file_with_contents_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let path = store.add_text("a", b"", BTreeSet::new()).unwrap();
        fs::write(directory.path().join("profile.lock"), "d").unwrap();
        let profile = directory.path().join("profile");
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(set_profile(&store, &profile, &path).is_err()));
        assert_eq!(receiver.recv_timeout(Duration::from_secs(5)), Ok(true));
    }
}
