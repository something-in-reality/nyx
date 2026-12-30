//! Hashes and their text encodings.

use std::fmt;
use std::fs::File;
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;

use data_encoding::{BASE64, BASE64_NOPAD, BitOrder, HEXLOWER, HEXLOWER_PERMISSIVE, Specification};
use sha2::Digest as _;
use sha2::digest::DynDigest;

use crate::error::IoContext as _;
use crate::{Error, Result};

/// The base-32 of Nix is the reversed least-significant-bit-first base-32 with this alphabet.
static NIX32: LazyLock<data_encoding::Encoding> = LazyLock::new(|| {
    let mut specification = Specification::new();
    specification.symbols.push_str("0123456789abcdfghijklmnpqrsvwxyz");
    specification.bit_order = BitOrder::LeastSignificantFirst;
    specification.encoding().expect("the alphabet has 32 distinct symbols")
});

/// Base-64 as Nix reads it: line breaks and the unused bits of the last digit are ignored.
static BASE64_LENIENT: LazyLock<data_encoding::Encoding> = LazyLock::new(|| {
    let mut specification = BASE64_NOPAD.specification();
    specification.check_trailing_bits = false;
    specification.ignore.push('\n');
    specification.encoding().expect("the specification is that of base-64")
});

pub(crate) fn encode_nix32(bytes: &[u8]) -> String {
    NIX32.encode(bytes).chars().rev().collect()
}

pub(crate) fn decode_nix32(text: &str) -> Option<Vec<u8>> {
    let reversed: Vec<u8> = text.bytes().rev().collect();
    NIX32.decode(&reversed).ok()
}

/// A hash algorithm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[expect(missing_docs, reason = "the names are those of the algorithms")]
pub enum Algorithm {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl Algorithm {
    /// The length of a hash in bytes.
    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }
}

impl fmt::Display for Algorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Md5 => "md5",
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
            Self::Sha512 => "sha512",
        })
    }
}

impl FromStr for Algorithm {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        match text {
            "md5" => Ok(Self::Md5),
            "sha1" => Ok(Self::Sha1),
            "sha256" => Ok(Self::Sha256),
            "sha512" => Ok(Self::Sha512),
            _ => Err(Error::Hash(text.to_owned())),
        }
    }
}

/// A text encoding of a [`struct@Hash`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// Lowercase hexadecimal digits.
    Base16,
    /// The base-32 of Nix.
    Nix32,
    /// Base-64 with padding.
    Base64,
    /// Subresource integrity: `<algorithm>-<base-64>`.
    Sri,
}

/// A hash and its algorithm.
///
/// It displays as `<algorithm>:<nix32>`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash {
    algorithm: Algorithm,
    /// The hash, followed by zeros.
    bytes: [u8; 64],
}

impl Hash {
    /// Hashes `data`.
    #[must_use]
    pub fn of(algorithm: Algorithm, data: impl AsRef<[u8]>) -> Self {
        let mut hasher = Hasher::new(algorithm);
        hasher.update(data.as_ref());
        hasher.finish()
    }

    /// Hashes the contents of a regular file.
    ///
    /// # Errors
    ///
    /// If `path` is not a regular file, or reading fails.
    pub fn of_file(algorithm: Algorithm, path: &Path) -> Result<Self> {
        if !path.symlink_metadata().at(path)?.is_file() {
            return Err(Error::FileType(path.to_owned()));
        }
        let mut hasher = Hasher::new(algorithm);
        io::copy(&mut File::open(path).at(path)?, &mut hasher).at(path)?;
        Ok(hasher.finish())
    }

    /// The hash with the given bytes, or `None` if their number is not that of `algorithm`.
    #[must_use]
    pub fn from_bytes(algorithm: Algorithm, hash: &[u8]) -> Option<Self> {
        let mut bytes = [0; 64];
        (hash.len() == algorithm.size()).then(|| bytes[..hash.len()].copy_from_slice(hash))?;
        Some(Self { algorithm, bytes })
    }

    /// Parses `<algorithm>:<hash>`, `<algorithm>-<base-64>[?<options>]`, or a hash alone if
    /// `algorithm` is given.
    ///
    /// The encoding of the hash follows from its length. The options are ignored.
    ///
    /// # Errors
    ///
    /// If `text` has none of these forms, or names an algorithm other than `algorithm`.
    pub fn parse(text: &str, algorithm: Option<Algorithm>) -> Result<Self> {
        let error = || Error::Hash(text.to_owned());
        let of_algorithm = |name: &str| {
            let named = name.parse()?;
            if algorithm.is_none_or(|algorithm| algorithm == named) {
                Ok(named)
            } else {
                Err(error())
            }
        };
        let base64 = |hash: &str| BASE64_LENIENT.decode(hash.trim_end_matches('=').as_bytes()).ok();
        let (algorithm, bytes) = if let Some((name, hash)) = text.split_once('-') {
            let hash = hash.split_once('?').map_or(hash, |(hash, _options)| hash);
            (of_algorithm(name)?, base64(hash))
        } else {
            let (algorithm, hash) = match text.split_once(':') {
                Some((name, hash)) => (of_algorithm(name)?, hash),
                None => (algorithm.ok_or_else(error)?, text),
            };
            let size = algorithm.size();
            let bytes = if hash.len() == size * 2 {
                HEXLOWER_PERMISSIVE.decode(hash.as_bytes()).ok()
            } else if hash.len() == size.div_ceil(3) * 4 {
                base64(hash)
            } else {
                decode_nix32(hash)
            };
            (algorithm, bytes)
        };
        bytes.and_then(|bytes| Self::from_bytes(algorithm, &bytes)).ok_or_else(error)
    }

    /// The algorithm.
    #[must_use]
    pub const fn algorithm(&self) -> Algorithm {
        self.algorithm
    }

    /// The bytes of the hash.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.algorithm.size()]
    }

    /// The hash as text; only [`Encoding::Sri`] names the algorithm.
    #[must_use]
    pub fn encode(&self, encoding: Encoding) -> String {
        match encoding {
            Encoding::Base16 => HEXLOWER.encode(self.as_bytes()),
            Encoding::Nix32 => encode_nix32(self.as_bytes()),
            Encoding::Base64 => BASE64.encode(self.as_bytes()),
            Encoding::Sri => format!("{}-{}", self.algorithm, BASE64.encode(self.as_bytes())),
        }
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.algorithm, self.encode(Encoding::Nix32))
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Hash({self})")
    }
}

impl FromStr for Hash {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        Self::parse(text, None)
    }
}

/// Computes the [`struct@Hash`] of what is written to it.
pub struct Hasher {
    algorithm: Algorithm,
    state: Box<dyn DynDigest + Send>,
    written: u64,
}

impl Hasher {
    /// A hasher that has read nothing.
    #[must_use]
    pub fn new(algorithm: Algorithm) -> Self {
        let state: Box<dyn DynDigest + Send> = match algorithm {
            Algorithm::Md5 => Box::new(md5::Md5::new()),
            Algorithm::Sha1 => Box::new(sha1::Sha1::new()),
            Algorithm::Sha256 => Box::new(sha2::Sha256::new()),
            Algorithm::Sha512 => Box::new(sha2::Sha512::new()),
        };
        Self { algorithm, state, written: 0 }
    }

    /// Hashes `data` after what came before it.
    pub fn update(&mut self, data: &[u8]) {
        self.state.update(data);
        self.written += data.len() as u64;
    }

    /// The number of bytes hashed so far.
    #[must_use]
    pub const fn written(&self) -> u64 {
        self.written
    }

    /// The hash of everything written.
    #[must_use]
    pub fn finish(self) -> Hash {
        let hash = self.state.finalize();
        let mut bytes = [0; 64];
        bytes[..hash.len()].copy_from_slice(&hash);
        Hash { algorithm: self.algorithm, bytes }
    }
}

impl io::Write for Hasher {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.update(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl fmt::Debug for Hasher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hasher").field("algorithm", &self.algorithm).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn encodings_of_nix() {
        // The output of `nix hash convert`.
        let hash = Hash::of(Algorithm::Sha256, "abc");
        for text in [
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "sha256:1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s",
            "sha256:ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
            "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
            "sha256-ungWv48Bz+pBQUDeXa4iI7AD\nYaOWF3qctBD/YfIAFa1?option",
        ] {
            assert_eq!(text.parse::<Hash>().unwrap(), hash);
        }
        assert_eq!(hash.encode(Encoding::Sri).parse::<Hash>().unwrap(), hash);
        assert!(
            Hash::parse("sha256-1b8m03r63zqhnjf7l5wnldhh7c134ap5vpj0850ymkq1iyzicy5s", None)
                .is_err()
        );
        assert!(Hash::parse("sha256:ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0", None).is_err());
        assert!(Hash::parse(&hash.to_string(), Some(Algorithm::Sha1)).is_err());
        // The first digit of 256 bits in base-32 holds one bit.
        assert!(Hash::parse(&"z".repeat(52), Some(Algorithm::Sha256)).is_err());
    }

    proptest! {
        #[test]
        fn encodings_round_trip(data: Vec<u8>) {
            for algorithm in [Algorithm::Md5, Algorithm::Sha1, Algorithm::Sha256, Algorithm::Sha512] {
                let hash = Hash::of(algorithm, &data);
                for encoding in [Encoding::Base16, Encoding::Nix32, Encoding::Base64, Encoding::Sri] {
                    prop_assert_eq!(Hash::parse(&hash.encode(encoding), Some(algorithm)).unwrap(), hash);
                }
            }
        }

        #[test]
        fn parse_is_total(text: String) {
            let _ = Hash::parse(&text, Some(Algorithm::Sha256));
        }
    }
}
