//! What a store knows about a path, its signatures, and `.narinfo` files.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use data_encoding::BASE64;
use ed25519_dalek::{Signer as _, SigningKey, VerifyingKey};

use crate::{Algorithm, ContentAddress, Error, Hash, Method, Result, StorePath, nar};

/// What a store knows about a valid path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathInfo {
    /// The path.
    pub path: StorePath,
    /// The SHA-256 hash of the archive of the path.
    pub nar_hash: Hash,
    /// The size of the archive.
    pub nar_size: u64,
    /// The paths whose hashes occur in the contents, which may include the path itself.
    pub references: BTreeSet<StorePath>,
    /// The derivation that the path was built from.
    pub deriver: Option<StorePath>,
    /// The signatures of [`PathInfo::fingerprint`].
    pub signatures: Vec<Signature>,
    /// The content address, if the path follows from the contents.
    pub content_address: Option<ContentAddress>,
    /// Whether the path was built in this store and not copied to it.
    pub is_built_here: bool,
}

impl PathInfo {
    /// The information about an object with a content address.
    ///
    /// # Errors
    ///
    /// If `name` is not valid, or `address` does not allow the references.
    pub fn from_contents(
        name: &str,
        address: ContentAddress,
        references: BTreeSet<StorePath>,
        (nar_hash, nar_size): (Hash, u64),
    ) -> Result<Self> {
        Ok(Self {
            path: StorePath::from_contents(name, &address, &references)?,
            nar_hash,
            nar_size,
            references,
            deriver: None,
            signatures: Vec::new(),
            content_address: Some(address),
            is_built_here: false,
        })
    }

    /// The information about a regular file that is not executable, whose path follows from its
    /// contents and references.
    ///
    /// # Errors
    ///
    /// If `name` is not valid.
    pub fn of_text(name: &str, contents: &[u8], references: BTreeSet<StorePath>) -> Result<Self> {
        let archive = nar::of_file(contents);
        let nar = (Hash::of(Algorithm::Sha256, &archive), archive.len() as u64);
        let address =
            ContentAddress { method: Method::Text, hash: Hash::of(Algorithm::Sha256, contents) };
        Self::from_contents(name, address, references, nar)
    }

    /// The text that signatures cover: the path, and the hash, size and references of its archive.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let references: Vec<_> = self.references.iter().map(ToString::to_string).collect();
        format!("1;{};{};{};{}", self.path, self.nar_hash, self.nar_size, references.join(","))
    }

    /// Adds a signature by `key`.
    pub fn sign(&mut self, key: &SecretKey) {
        let signature = key.key.sign(self.fingerprint().as_bytes());
        let signature = Signature { key: key.name.clone(), bytes: signature.to_bytes() };
        if !self.signatures.contains(&signature) {
            self.signatures.push(signature);
        }
    }

    /// Whether the information is known to be right for the path: one of `keys` signed it, or the
    /// path follows from its content address.
    #[must_use]
    pub fn is_trusted(&self, keys: &[PublicKey]) -> bool {
        self.has_content_address()
            || self.signatures.iter().any(|signature| {
                let bytes = ed25519_dalek::Signature::from_bytes(&signature.bytes);
                keys.iter().any(|key| {
                    key.name == signature.key
                        && key.key.verify_strict(self.fingerprint().as_bytes(), &bytes).is_ok()
                })
            })
    }

    /// Whether the path follows from the content address and the references.
    fn has_content_address(&self) -> bool {
        self.content_address.is_some_and(|address| {
            StorePath::from_contents(self.path.name(), &address, &self.references)
                .is_ok_and(|path| path == self.path)
        })
    }
}

/// An Ed25519 signature with the name of its key.
///
/// It displays as `<key>:<base-64>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    key: String,
    bytes: [u8; 64],
}

/// The key that a binary cache or a machine signs with.
#[derive(Clone, Debug)]
pub struct SecretKey {
    name: String,
    key: SigningKey,
}

/// The key that checks the signatures of a [`SecretKey`].
///
/// It displays as `<name>:<base-64>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicKey {
    name: String,
    key: VerifyingKey,
}

impl SecretKey {
    /// The public key.
    #[must_use]
    pub fn public(&self) -> PublicKey {
        PublicKey { name: self.name.clone(), key: self.key.verifying_key() }
    }
}

/// Splits `<name>:<base-64>`, where the bytes have the length `N`.
///
/// White space separates signatures in the database and lines in other formats, so a name has none.
fn named_bytes<const N: usize>(text: &str) -> Option<(String, [u8; N])> {
    let (name, bytes) = text.split_once(':')?;
    let bytes = BASE64.decode(bytes.as_bytes()).ok()?.try_into().ok()?;
    let is_name =
        !name.is_empty() && !name.contains(|it: char| it.is_whitespace() || it.is_control());
    is_name.then(|| (name.to_owned(), bytes))
}

impl FromStr for Signature {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let (key, bytes) = named_bytes(text).ok_or_else(|| Error::Signature(text.to_owned()))?;
        Ok(Self { key, bytes })
    }
}

impl FromStr for PublicKey {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        named_bytes(text)
            .and_then(|(name, bytes)| {
                Some(Self { name, key: VerifyingKey::from_bytes(&bytes).ok()? })
            })
            .ok_or_else(|| Error::Signature(text.to_owned()))
    }
}

impl FromStr for SecretKey {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        named_bytes(text)
            .and_then(|(name, bytes)| {
                Some(Self { name, key: SigningKey::from_keypair_bytes(&bytes).ok()? })
            })
            .ok_or_else(|| Error::Signature("(secret key)".to_owned()))
    }
}

impl fmt::Display for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.key, BASE64.encode(&self.bytes))
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.name, BASE64.encode(self.key.as_bytes()))
    }
}

/// How the archives of a binary cache are compressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(missing_docs, reason = "the names are those of the formats")]
pub enum Compression {
    None,
    Xz,
    Zstd,
}

/// The file `<hash>.narinfo` of a binary cache: a path and where its archive is.
///
/// It displays as the contents of the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NarInfo {
    /// The path.
    pub info: PathInfo,
    /// Where the archive is, relative to the cache.
    pub url: String,
    /// The compression of the archive.
    pub compression: Compression,
    /// The hash of the compressed archive.
    pub file_hash: Option<Hash>,
    /// The size of the compressed archive.
    pub file_size: Option<u64>,
}

impl fmt::Display for NarInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let info = &self.info;
        writeln!(f, "StorePath: {}", info.path)?;
        writeln!(f, "URL: {}", self.url)?;
        let compression = match self.compression {
            Compression::None => "none",
            Compression::Xz => "xz",
            Compression::Zstd => "zstd",
        };
        writeln!(f, "Compression: {compression}")?;
        if let Some(hash) = &self.file_hash {
            writeln!(f, "FileHash: {hash}")?;
        }
        if let Some(size) = self.file_size {
            writeln!(f, "FileSize: {size}")?;
        }
        writeln!(f, "NarHash: {}", info.nar_hash)?;
        writeln!(f, "NarSize: {}", info.nar_size)?;
        let references: Vec<_> = info.references.iter().map(StorePath::base_name).collect();
        writeln!(f, "References: {}", references.join(" "))?;
        if let Some(deriver) = &info.deriver {
            writeln!(f, "Deriver: {}", deriver.base_name())?;
        }
        for signature in &info.signatures {
            writeln!(f, "Sig: {signature}")?;
        }
        if let Some(address) = &info.content_address {
            writeln!(f, "CA: {address}")?;
        }
        Ok(())
    }
}

impl FromStr for NarInfo {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let error = |reason: &str| Error::NarInfo(reason.to_owned());
        let fields = |name: &'static str| {
            text.lines()
                .filter_map(move |line| Some(line.strip_prefix(name)?.strip_prefix(':')?.trim()))
        };
        let field = |name| fields(name).next().filter(|value| !value.is_empty());
        let required = |name| field(name).ok_or_else(|| error(&format!("no {name}")));
        let size = |text: &str| text.parse().map_err(|_| error("a size is not a number"));
        let nar_hash: Hash = required("NarHash")?.parse()?;
        if nar_hash.algorithm() != Algorithm::Sha256 {
            return Err(error("NarHash is not SHA-256"));
        }
        let info = PathInfo {
            path: required("StorePath")?.parse()?,
            nar_hash,
            nar_size: size(required("NarSize")?)?,
            references: field("References")
                .unwrap_or_default()
                .split_ascii_whitespace()
                .map(StorePath::from_base_name)
                .collect::<Result<_>>()?,
            deriver: field("Deriver")
                .filter(|deriver| *deriver != "unknown-deriver")
                .map(StorePath::from_base_name)
                .transpose()?,
            signatures: fields("Sig").map(str::parse).collect::<Result<_>>()?,
            content_address: field("CA").map(str::parse).transpose()?,
            is_built_here: false,
        };
        let compression = match required("Compression")? {
            "none" => Compression::None,
            "xz" => Compression::Xz,
            "zstd" => Compression::Zstd,
            _ => return Err(error("an unknown compression")),
        };
        Ok(Self {
            info,
            url: required("URL")?.to_owned(),
            compression,
            file_hash: field("FileHash").map(str::parse).transpose()?,
            file_size: field("FileSize").map(size).transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A file of `cache.nixos.org`. Its references are of an older nixpkgs: the sources of this crate can be a fixed output,
    /// which must not contain a path of its builder.
    const EXAMPLE: &str = "\
StorePath: /nix/store/da37vd9ri4pfc4kgfy0wi3p973lyrp1c-mtools-4.0.49
URL: nar/0yybdigmnl7xkshn87s2c50v221sjsm7cjc5f35nwhiw1lbs6knm.nar.zst
Compression: zstd
FileHash: sha256:0x6j022gbx0qgka8nnzkv1k51j5fip75i37bsphq5591yv41cnxg
FileSize: 127513
NarHash: sha256:0yybdigmnl7xkshn87s2c50v221sjsm7cjc5f35nwhiw1lbs6knm
NarSize: 393384
References: czx7cscpnqqmc9nwmbpnv2zcvck64mmf-bash-5.3p20 da37vd9ri4pfc4kgfy0wi3p973lyrp1c-mtools-4.0.49 nhphqkv18x8fpf3flz0bsm1h554pawn7-glibc-2.44-57
Deriver: ijsgqgv238a4yn10nif0h50l1cwjhisx-mtools-4.0.49.drv
Sig: cache.nixos.org-1:AOj86bfsDE9GSS2N9s4nteVZxpg6/SJBDs4esGIlTaLZceQCg/dr/s7b1zrjh+POggoFBNgnLUbc9PTqv7ZGBQ==
";
    const KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";

    #[test]
    fn signatures() {
        let narinfo: NarInfo = EXAMPLE.parse().unwrap();
        assert_eq!(narinfo.to_string(), EXAMPLE);
        let key: PublicKey = KEY.parse().unwrap();
        let mut info = narinfo.info;
        assert!(info.is_trusted(std::slice::from_ref(&key)));
        assert!(!info.is_trusted(&[]));

        info.nar_size += 1;
        assert!(!info.is_trusted(std::slice::from_ref(&key)));
        let secret = SecretKey { name: "a".to_owned(), key: SigningKey::from_bytes(&[1; 32]) };
        info.sign(&secret);
        assert!(info.is_trusted(&[key, secret.public()]));
        let renamed = PublicKey { name: "b".to_owned(), ..secret.public() };
        assert!(!info.is_trusted(&[renamed]));
    }

    #[test]
    fn content_addresses_need_no_signature() {
        let hash = Hash::of(Algorithm::Sha256, "a");
        let address = ContentAddress { method: Method::Text, hash };
        let mut info = PathInfo::from_contents("a", address, BTreeSet::new(), (hash, 120)).unwrap();
        assert!(info.is_trusted(&[]));
        info.references.insert(info.path.clone());
        assert!(!info.is_trusted(&[]));
    }

    proptest! {
        #[test]
        fn parse_is_total(at: prop::sample::Index, replacement: String) {
            let mut text = EXAMPLE.to_owned();
            let at = at.index(text.len());
            text.replace_range(at..=at, &replacement);
            let _ = text.parse::<NarInfo>();
        }
    }
}
