//! Flakes in directories of this machine that a user works on.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use crate::{Error, LockFile, Reference, Result, error::IoContext as _, git, url::Url};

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
        let working_tree = if self.kind() == "git" { git::working_directory(self)? } else { None };
        let source = match (self.kind(), &working_tree) {
            ("path", _) => self.text("path").map(Path::new),
            (_, working_tree) => working_tree.as_deref(),
        };
        let source = source.ok_or_else(|| Error::NotWritable(self.to_string()))?;
        let path = source.join(self.directory()).join("flake.lock");
        fs::write(&path, lock.to_string()).at(&path)?;
        if let Some(repository) = &working_tree {
            git::track(repository, &path)?;
        }
        Ok(path)
    }
}
