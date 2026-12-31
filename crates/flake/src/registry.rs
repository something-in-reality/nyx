//! The registry: what names such as `nixpkgs` stand for.

use std::{collections::BTreeMap, fs, io::ErrorKind, path::Path};

use serde::Deserialize;

use crate::{Attribute, Error, LockFile, Reference, Result, error::IoContext as _, lock::Edge};

/// The flakes that names stand for.
///
/// It is that of the system, a file, and those that a caller adds. There is none on the network.
#[derive(Clone, Debug, Default)]
pub struct Registry(BTreeMap<String, Reference>);

#[derive(Deserialize)]
struct Document {
    flakes: Vec<Entry>,
    version: u32,
}

#[derive(Deserialize)]
struct Entry {
    from: Reference,
    to: Reference,
}

impl Registry {
    /// Reads a file such as `/etc/nix/registry.json`. If it does not exist, the registry is empty.
    ///
    /// # Errors
    ///
    /// If the file cannot be read or is malformed.
    pub fn read(path: &Path) -> Result<Self> {
        let text = match fs::read(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            text => text.at(path)?,
        };
        let malformed = |message: String| Error::Registry { path: path.to_owned(), message };
        let document: Document =
            serde_json::from_slice(&text).map_err(|error| malformed(error.to_string()))?;
        if document.version != 2 {
            return Err(malformed(format!("its version {} is not supported", document.version)));
        }
        let entry = |Entry { from, to }| match from.text("id") {
            Some(id) if from.kind() == "indirect" => Ok((id.to_owned(), to)),
            _ => Err(malformed(format!("the entry for '{from}' has no name"))),
        };
        Ok(Self(document.flakes.into_iter().map(entry).collect::<Result<_>>()?))
    }

    /// Lets the names of the inputs of a flake stand for what its lock file says.
    pub fn add_inputs(&mut self, lock: &LockFile) {
        for (name, edge) in &lock.nodes[0].inputs {
            let number = match edge {
                Edge::Node(number) => Some(*number),
                Edge::Follows(path) => lock.find(path).ok(),
            };
            if let Some(source) = number.and_then(|number| lock.nodes[number].source.as_ref()) {
                let mut locked = source.locked.clone();
                // A lock file has all that is known about a source.
                locked.set("__final", Attribute::Bool(true));
                self.0.insert(name.clone(), locked);
            }
        }
    }

    /// What `reference` stands for if it is a name, and otherwise the reference itself.
    ///
    /// # Errors
    ///
    /// If the registry does not have the name, or what it stands for cannot have the branch or commit of the
    /// reference.
    pub fn resolve(&self, reference: &Reference) -> Result<Reference> {
        if reference.kind() != "indirect" {
            return Ok(reference.clone());
        }
        let id = reference.text("id").unwrap_or_default();
        let mut resolved = self.0.get(id).ok_or_else(|| Error::Name(id.to_owned()))?.clone();
        let versions = ["ref", "rev"].map(|name| (name, reference.text(name)));
        if versions.iter().any(|(_, value)| value.is_some()) {
            if !matches!(resolved.kind(), "git" | "github") {
                return Err(Error::Name(reference.to_string()));
            }
            for name in ["ref", "rev", "narHash", "lastModified", "revCount", "__final"] {
                resolved.0.remove(name);
            }
            for (name, value) in versions {
                if let Some(value) = value {
                    resolved.set(name, value.into());
                }
            }
        }
        if let Some(directory) = reference.text("dir") {
            resolved.set("dir", directory.into());
        }
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stand_for_references() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("registry.json");
        assert!(Registry::read(&path).unwrap().0.is_empty());
        let text = r#"{"flakes": [
            {"exact": true, "from": {"id": "nixpkgs", "type": "indirect"},
             "to": {"path": "/nix/store/a", "type": "path"}},
            {"from": {"id": "other", "type": "indirect"},
             "to": {"owner": "a", "repo": "b", "rev": "0000000000000000000000000000000000000000",
                    "type": "github"}}
        ], "version": 2}"#;
        fs::write(&path, text).unwrap();
        let registry = Registry::read(&path).unwrap();
        let resolve = |text: &str| {
            let resolved = registry.resolve(&Reference::parse(text).unwrap());
            resolved.map(|reference| reference.to_string()).map_err(|error| error.to_string())
        };
        assert_eq!(resolve("nixpkgs").unwrap(), "path:/nix/store/a");
        assert_eq!(resolve("flake:nixpkgs").unwrap(), "path:/nix/store/a");
        assert_eq!(resolve("other/branch").unwrap(), "github:a/b/branch");
        assert_eq!(resolve("github:c/d").unwrap(), "github:c/d");
        assert!(resolve("nixpkgs/branch").is_err());
        assert_eq!(resolve("c").unwrap_err(), "the registry has no flake 'c'");
    }
}
