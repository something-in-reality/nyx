//! Store paths and how they follow from contents.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use const_format::concatcp;

use crate::hash::{decode_nix32, encode_nix32};
use crate::{Algorithm, Encoding, Error, Hash, Hasher, Result, nar};

/// What the store and its state are below, unless `NYX_PREFIX` is set while this is built.
const PREFIX: &str = match option_env!("NYX_PREFIX") {
    Some(prefix) => prefix,
    None => "/nix",
};

/// The store directory. It is part of the hash of every store path.
pub const STORE_DIR: &str = concatcp!(PREFIX, "/store");

/// The directory of the database, the roots and the files with which processes agree.
pub const STATE_DIR: &str = concatcp!(PREFIX, "/var/nix");

/// The number of base-32 digits at the start of the base name.
const HASH_LEN: usize = 32;

/// A store path: a direct child of [`STORE_DIR`], named `<hash>-<name>`.
///
/// It displays as the absolute path.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorePath(Arc<str>);

impl StorePath {
    /// Parses `<hash>-<name>`.
    ///
    /// # Errors
    ///
    /// If `text` has another form.
    pub fn from_base_name(text: &str) -> Result<Self> {
        match text.split_at_checked(HASH_LEN) {
            Some((hash, name))
                if decode_nix32(hash).is_some()
                    && name.strip_prefix('-').is_some_and(is_valid_name) =>
            {
                Ok(Self(text.into()))
            }
            _ => Err(Error::Path(text.to_owned())),
        }
    }

    /// Splits an absolute path into the store path that contains it and the rest, which is empty
    /// or starts with `/`.
    ///
    /// # Errors
    ///
    /// If `path` is not in a store path.
    pub fn split(path: &str) -> Result<(Self, &str)> {
        let base = path
            .strip_prefix(STORE_DIR)
            .and_then(|path| path.strip_prefix('/'))
            .ok_or_else(|| Error::Path(path.to_owned()))?;
        let (base, rest) = base.split_at(base.find('/').unwrap_or(base.len()));
        Ok((Self::from_base_name(base)?, rest))
    }

    /// The path of an object that is identified by its contents and references.
    ///
    /// `references` leaves out a reference of the object to itself.
    ///
    /// # Errors
    ///
    /// If `name` is not valid, or `address` allows no references and there are some.
    pub fn from_contents(
        name: &str,
        address: &ContentAddress,
        references: &BTreeSet<Self>,
    ) -> Result<Self> {
        let with_references = |kind: &str| {
            references.iter().fold(kind.to_owned(), |kind, path| format!("{kind}:{path}"))
        };
        match (address.method, address.hash.algorithm()) {
            (Method::Text, Algorithm::Sha256) => {
                Self::new(&with_references("text"), &address.hash, name)
            }
            (Method::Nar, Algorithm::Sha256) => {
                Self::new(&with_references("source"), &address.hash, name)
            }
            (Method::Text, _) => Err(Error::ContentAddress(address.to_string())),
            _ if !references.is_empty() => Err(Error::ContentAddress(address.to_string())),
            _ => {
                let inner = Hash::of(Algorithm::Sha256, format!("{}:", address.output()));
                Self::new("output:out", &inner, name)
            }
        }
    }

    /// The path of the output `output` of a derivation with the given hash modulo.
    pub(crate) fn from_derivation(derivation: &str, output: &str, modulo: &Hash) -> Result<Self> {
        Self::new(&format!("output:{output}"), modulo, &output_name(derivation, output))
    }

    fn new(kind: &str, inner: &Hash, name: &str) -> Result<Self> {
        if !is_valid_name(name) {
            return Err(Error::Path(name.to_owned()));
        }
        let inner = inner.encode(Encoding::Base16);
        let hash = Hash::of(Algorithm::Sha256, format!("{kind}:sha256:{inner}:{STORE_DIR}:{name}"));
        let mut compressed = [0; 20];
        for (i, byte) in hash.as_bytes().iter().enumerate() {
            compressed[i % 20] ^= byte;
        }
        Ok(Self(format!("{}-{name}", encode_nix32(&compressed)).into()))
    }

    /// The last component of the path, `<hash>-<name>`.
    #[must_use]
    pub fn base_name(&self) -> &str {
        &self.0
    }

    /// The 32 base-32 digits that identify the path.
    #[must_use]
    pub fn hash_part(&self) -> &str {
        &self.0[..HASH_LEN]
    }

    /// The name after the hash.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.0[HASH_LEN + 1..]
    }

    /// The name of the derivation in this path, or `None` if the path does not end in `.drv`.
    #[must_use]
    pub fn derivation_name(&self) -> Option<&str> {
        self.name().strip_suffix(".drv")
    }
}

/// The name of the store path of an output.
pub(crate) fn output_name(derivation: &str, output: &str) -> String {
    if output == "out" { derivation.to_owned() } else { format!("{derivation}-{output}") }
}

fn is_valid_name(name: &str) -> bool {
    let is_dots = |part: &str| part == "." || part == "..";
    (1..=211).contains(&name.len())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"+-._?=".contains(&c))
        && !is_dots(name.split('-').next().unwrap_or_default())
}

impl fmt::Display for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{STORE_DIR}/{}", self.0)
    }
}

impl fmt::Debug for StorePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StorePath({})", self.0)
    }
}

impl FromStr for StorePath {
    type Err = Error;

    /// Parses an absolute path.
    fn from_str(text: &str) -> Result<Self> {
        match Self::split(text)? {
            (path, "") => Ok(path),
            _ => Err(Error::Path(text.to_owned())),
        }
    }
}

/// What the hash of a [`ContentAddress`] covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Method {
    /// The contents of a regular file, which may refer to other store paths.
    Text,
    /// The contents of a regular file.
    Flat,
    /// The archive of a file system object; `recursive` in a derivation.
    Nar,
}

impl Method {
    /// The hash by this method of `files`, whose archive has `nar_hash`.
    ///
    /// # Errors
    ///
    /// If the files cannot be read, or the method is for regular files and there is none.
    pub fn hash(self, algorithm: Algorithm, files: &Path, nar_hash: Hash) -> Result<Hash> {
        match self {
            Self::Nar if nar_hash.algorithm() == algorithm => Ok(nar_hash),
            Self::Nar => {
                let mut hasher = Hasher::new(algorithm);
                nar::dump(files, &mut hasher)?;
                Ok(hasher.finish())
            }
            Self::Flat | Self::Text => Hash::of_file(algorithm, files),
        }
    }
}

/// A hash of the contents of a store object, from which its path follows.
///
/// It displays as in the store database, such as `fixed:r:sha256:<nix32>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentAddress {
    /// What the hash covers.
    pub method: Method,
    /// The hash.
    pub hash: Hash,
}

impl ContentAddress {
    /// The method and the algorithm as in a derivation, such as `r:sha256`.
    pub(crate) fn method_and_algorithm(&self) -> String {
        let method = match self.method {
            Method::Text => "text:",
            Method::Flat => "",
            Method::Nar => "r:",
        };
        format!("{method}{}", self.hash.algorithm())
    }

    /// The text that identifies a fixed output, without its path.
    pub(crate) fn output(&self) -> String {
        format!("fixed:out:{}:{}", self.method_and_algorithm(), self.hash.encode(Encoding::Base16))
    }
}

impl fmt::Display for ContentAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let method = match self.method {
            Method::Text => "text",
            Method::Flat => "fixed",
            Method::Nar => "fixed:r",
        };
        write!(f, "{method}:{}", self.hash)
    }
}

impl FromStr for ContentAddress {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let (method, hash) = if let Some(hash) = text.strip_prefix("text:") {
            (Method::Text, hash)
        } else if let Some(hash) = text.strip_prefix("fixed:r:") {
            (Method::Nar, hash)
        } else if let Some(hash) = text.strip_prefix("fixed:") {
            (Method::Flat, hash)
        } else {
            return Err(Error::ContentAddress(text.to_owned()));
        };
        Ok(Self { method, hash: hash.parse()? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let hash = "0".repeat(32);
        let parse = |name: &str| StorePath::from_base_name(&format!("{hash}-{name}"));
        for name in ["a", ".a", "...", ".a-b", "a?b=c+_", &"x".repeat(211)] {
            assert_eq!(parse(name).unwrap().name(), name);
        }
        for name in ["", ".", "..", ".-a", "..-a", "a/b", "a b", "é", &"x".repeat(212)] {
            assert!(parse(name).is_err(), "{name}");
        }
        assert!(StorePath::from_base_name(&format!("{}-a", "e".repeat(32))).is_err());
        assert!(StorePath::from_base_name(&"é".repeat(20)).is_err());
    }

    #[test]
    fn split() {
        let path = format!("{STORE_DIR}/{}-a", "0".repeat(32));
        let inside = format!("{path}/bin/a");
        assert_eq!(StorePath::split(&inside).unwrap(), (path.parse().unwrap(), "/bin/a"));
        assert!(inside.parse::<StorePath>().is_err());
        assert!(StorePath::split(STORE_DIR).is_err());
    }
}
