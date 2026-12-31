//! Flake references.

use std::{
    collections::BTreeMap,
    fmt::{self, Display},
};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use store::{Algorithm, Encoding, Hash};

use crate::{
    Error, Result,
    url::{Url, parse_query, write_path, write_query},
};

/// Where a source is, and what is known about it: the attributes that `fetchTree` takes.
///
/// It is the form in which `flake.lock` has it. The attribute `type` says which others there are, and `dir` is the
/// directory of the flake in the source.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Reference(pub(crate) BTreeMap<String, Attribute>);

/// The value of an attribute of a [`Reference`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Attribute {
    /// A boolean.
    Bool(bool),
    /// A number.
    Int(u64),
    /// A string.
    String(String),
}

impl From<&str> for Attribute {
    fn from(text: &str) -> Self {
        Self::String(text.to_owned())
    }
}

/// The attributes that each type has besides `type`, `dir`, `narHash`, `lastModified` and `__final`. The first ones
/// are required.
const TYPES: [(&str, &[&str], &[&str]); 9] = [
    ("file", &["url"], &["name", "rev", "revCount", "unpack"]),
    (
        "git",
        &["url"],
        &[
            "allRefs",
            "dirtyRev",
            "dirtyShortRev",
            "exportIgnore",
            "keytype",
            "lfs",
            "name",
            "publicKey",
            "publicKeys",
            "ref",
            "rev",
            "revCount",
            "shallow",
            "submodules",
            "verifyCommit",
        ],
    ),
    ("github", &["owner", "repo"], &["host", "ref", "rev", "treeHash"]),
    ("gitlab", &["owner", "repo"], &["host", "ref", "rev", "treeHash"]),
    ("hg", &["url"], &["name", "ref", "rev", "revCount"]),
    ("indirect", &["id"], &["ref", "rev"]),
    ("path", &["path"], &["rev", "revCount"]),
    ("sourcehut", &["owner", "repo"], &["host", "ref", "rev", "treeHash"]),
    ("tarball", &["url"], &["name", "rev", "revCount", "unpack"]),
];

impl Reference {
    /// Parses the URL-like form, such as `github:NixOS/nixpkgs/nixos-unstable`, or an absolute path.
    ///
    /// # Errors
    ///
    /// If the text is not a flake reference.
    pub fn parse(text: &str) -> Result<Self> {
        let invalid = || Error::Reference(text.to_owned());
        if let Some(reference) = parse_identifier(text) {
            return Ok(reference);
        }
        if text.starts_with('/') {
            if text.contains('#') {
                return Err(invalid());
            }
            let (path, query) = text.split_once('?').unwrap_or((text, ""));
            let query = parse_query(query).ok_or_else(invalid)?;
            return from_path(path.split('/').map(str::to_owned).collect(), query)
                .ok_or_else(invalid);
        }
        let mut url = Url::parse(text)?;
        let directory = url.query.remove("dir").filter(|directory| !directory.is_empty());
        let mut reference = from_url(url).ok_or_else(invalid)?;
        reference
            .0
            .extend(directory.map(|directory| ("dir".to_owned(), Attribute::String(directory))));
        Ok(reference)
    }

    /// Whether a locked source is a git repository with uncommitted changes.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.kind() == "git" && self.text("rev").is_none()
    }

    /// When a locked source was last changed.
    #[must_use]
    pub fn time(&self) -> Option<Timestamp> {
        let Some(Attribute::Int(seconds)) = self.0.get("lastModified") else { return None };
        Timestamp::from_second(i64::try_from(*seconds).ok()?).ok()
    }

    /// The path of a reference of the type `path`.
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        if self.kind() == "path" { self.text("path") } else { None }
    }

    /// The reference with the given attributes.
    ///
    /// # Errors
    ///
    /// If they are not those of a type, or a value is malformed.
    pub fn from_attributes(attributes: BTreeMap<String, Attribute>) -> Result<Self> {
        let reference = Self(attributes);
        let kind = reference.kind();
        let missing = |name: &str| Error::MissingAttribute(name.to_owned());
        if kind.is_empty() {
            return Err(missing("type"));
        }
        let (_, required, optional) = TYPES
            .iter()
            .find(|(name, ..)| *name == kind)
            .ok_or_else(|| Error::Type(kind.to_owned()))?;
        if let Some(name) = required.iter().find(|name| reference.text(name).is_none()) {
            return Err(missing(name));
        }
        for (name, value) in &reference.0 {
            let name = name.as_str();
            let is_known = ["type", "dir", "narHash", "lastModified", "__final"].contains(&name)
                || required.contains(&name)
                || optional.contains(&name);
            let is_valid = match (name, value) {
                ("ref", Attribute::String(name)) => is_ref(name),
                ("rev", Attribute::String(rev)) => {
                    // Those of `path` and `tarball` are only passed on.
                    matches!(kind, "path" | "tarball" | "file") || is_rev(rev)
                }
                ("id", Attribute::String(id)) => is_identifier(id),
                ("host", Attribute::String(host)) => is_host(host),
                ("url", Attribute::String(url)) if matches!(kind, "tarball" | "file") => {
                    Url::parse(url).is_ok()
                }
                ("lastModified" | "revCount", value) => matches!(value, Attribute::Int(_)),
                (
                    "allRefs" | "exportIgnore" | "lfs" | "shallow" | "submodules" | "unpack"
                    | "verifyCommit" | "__final",
                    value,
                ) => matches!(value, Attribute::Bool(_)),
                (_, value) => matches!(value, Attribute::String(_)),
            };
            if !is_known || !is_valid {
                return Err(Error::Attribute { name: name.to_owned(), kind: kind.to_owned() });
            }
        }
        if reference.is_archive()
            && reference.text("ref").is_some()
            && reference.text("rev").is_some()
        {
            return Err(Error::RefAndRev);
        }
        if kind != "path" {
            reference.nar_hash()?;
        }
        Ok(reference)
    }

    /// The value of `type`.
    pub(crate) fn kind(&self) -> &str {
        self.text("type").unwrap_or_default()
    }

    pub(crate) fn text(&self, name: &str) -> Option<&str> {
        match self.0.get(name) {
            Some(Attribute::String(text)) => Some(text),
            _ => None,
        }
    }

    pub(crate) fn flag(&self, name: &str) -> bool {
        self.0.get(name) == Some(&Attribute::Bool(true))
    }

    pub(crate) fn set(&mut self, name: &str, value: Attribute) {
        self.0.insert(name.to_owned(), value);
    }

    /// The directory of the flake in the source.
    pub(crate) fn directory(&self) -> &str {
        self.text("dir").unwrap_or_default()
    }

    /// The hash that the archive of the source must have.
    pub(crate) fn nar_hash(&self) -> Result<Option<Hash>> {
        self.text("narHash")
            .map(|hash| {
                if hash.is_empty() {
                    return Ok(
                        Hash::from_bytes(Algorithm::Sha256, &[0; 32]).expect("32 bytes are a hash")
                    );
                }
                Ok(Hash::parse(hash, None)?)
            })
            .transpose()
    }

    /// Whether the reference is of a hosting service that has an archive of each revision.
    pub(crate) fn is_archive(&self) -> bool {
        matches!(self.kind(), "github" | "gitlab" | "sourcehut")
    }

    /// Whether the reference is a path that starts at a flake.
    pub(crate) fn is_relative(&self) -> bool {
        self.kind() == "path" && self.text("path").is_some_and(|path| !path.starts_with('/'))
    }

    /// Whether the reference always leads to the same source.
    pub(crate) fn is_locked(&self) -> bool {
        let has_rev = self.is_archive() || self.kind() == "git";
        self.text("narHash").is_some() || (has_rev && self.text("rev").is_some())
    }
}

impl Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut query = BTreeMap::new();
        let mut add = |name: &str| match self.0.get(name) {
            Some(Attribute::String(text)) => {
                let text = match self.nar_hash() {
                    Ok(Some(hash)) if name == "narHash" && self.kind() != "path" => {
                        hash.encode(Encoding::Sri)
                    }
                    _ => text.clone(),
                };
                query.insert(name.to_owned(), text);
            }
            Some(Attribute::Int(int)) => {
                query.insert(name.to_owned(), int.to_string());
            }
            Some(Attribute::Bool(true)) => {
                query.insert(name.to_owned(), "1".to_owned());
            }
            Some(Attribute::Bool(false)) | None => {}
        };
        if !self.directory().is_empty() {
            add("dir");
        }
        let rev = self.text("rev").map(str::to_ascii_lowercase);
        match self.kind() {
            kind @ ("github" | "gitlab" | "sourcehut") => {
                add("host");
                add("narHash");
                write!(f, "{kind}:")?;
                let parts =
                    [self.text("owner"), self.text("repo"), self.text("ref"), rev.as_deref()];
                write_segments(f, parts)?;
            }
            "indirect" => {
                f.write_str("flake:")?;
                write_segments(f, [self.text("id"), self.text("ref"), rev.as_deref()])?;
            }
            "path" => {
                ["lastModified", "narHash", "rev", "revCount"].into_iter().for_each(add);
                let path = self.text("path").unwrap_or_default();
                f.write_str("path:")?;
                write_path(f, path.split('/'))?;
                if path.len() > 1 && path.ends_with('/') {
                    f.write_str("/")?;
                }
            }
            kind => {
                match kind {
                    "git" => {
                        ["exportIgnore", "lfs", "ref", "rev", "shallow", "submodules"]
                            .into_iter()
                            .for_each(add);
                    }
                    "hg" => ["ref", "rev"].into_iter().for_each(add),
                    _ => add("narHash"),
                }
                let text = self.text("url").unwrap_or_default();
                let mut url = Url::parse(&git_url(text)).map_err(|_| fmt::Error)?;
                let prefix = match kind {
                    "git" if url.scheme != "git" => "git+",
                    "hg" => "hg+",
                    _ => "",
                };
                url.query.append(&mut query);
                return write!(f, "{prefix}{url}");
            }
        }
        write_query(f, &query)
    }
}

/// Writes the parts that are there, each of which may contain a slash, with slashes between them.
fn write_segments<const N: usize>(
    f: &mut fmt::Formatter<'_>,
    parts: [Option<&str>; N],
) -> fmt::Result {
    write_path(f, parts.into_iter().flatten())
}

/// The URL of a git repository that may be given as a path or in the form `host:path` of SSH.
pub(crate) fn git_url(text: &str) -> String {
    if text.starts_with('/') {
        return format!("file://{text}");
    }
    if let Some((host, path)) = text.split_once(':')
        && host.contains('@')
        && !host.contains('/')
    {
        return format!("ssh://{host}/{path}");
    }
    text.to_owned()
}

/// An identifier of the registry without a scheme: `nixpkgs`, `nixpkgs/<ref>`, `nixpkgs/<rev>` or
/// `nixpkgs/<ref>/<rev>`.
fn parse_identifier(text: &str) -> Option<Reference> {
    let parts: Vec<_> = text.split('/').collect();
    let is_plain = |part: &&str| {
        part.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-._@".contains(&byte))
    };
    if !parts.iter().all(is_plain) {
        return None;
    }
    from_identifier(&parts)
}

fn from_identifier(parts: &[&str]) -> Option<Reference> {
    let mut reference = Reference::default();
    reference.set("type", "indirect".into());
    let (&id, rest) = parts.split_first()?;
    is_identifier(id).then(|| reference.set("id", id.into()))?;
    match *rest {
        [] => {}
        [rev] if is_rev(rev) => reference.set("rev", rev.into()),
        [name] if is_ref(name) => reference.set("ref", name.into()),
        [name, rev] if is_ref(name) && !is_rev(name) && is_rev(rev) => {
            reference.set("ref", name.into());
            reference.set("rev", rev.into());
        }
        _ => return None,
    }
    Some(reference)
}

/// Converts a URL without `dir`. Returns none if it is malformed or has a parameter that its type does not know.
fn from_url(mut url: Url) -> Option<Reference> {
    match url.scheme.as_str() {
        kind @ ("github" | "gitlab" | "sourcehut") => {
            let mut reference = Reference::default();
            reference.set("type", kind.into());
            let segments: Vec<_> = url.segments().collect();
            let (&[owner, repo], rest) = segments.split_first_chunk()?;
            reference.set("owner", owner.into());
            reference.set("repo", repo.into());
            match rest {
                [] => {}
                [rev] if is_rev(rev) => reference.set("rev", (*rev).into()),
                parts => reference.set("ref", parts.join("/").as_str().into()),
            }
            let is_named = !rest.is_empty();
            for (name, value) in &url.query {
                match name.as_str() {
                    "ref" | "rev" if is_named => return None,
                    "host" | "narHash" | "ref" | "rev" => {
                        reference.set(name, value.as_str().into());
                    }
                    _ => return None,
                }
            }
            let is_valid = url.authority.is_none()
                && reference.text("ref").is_none_or(is_ref)
                && reference.text("rev").is_none_or(is_rev)
                && reference.text("host").is_none_or(is_host)
                && !(reference.text("ref").is_some() && reference.text("rev").is_some());
            is_valid.then_some(reference)
        }
        "flake" => from_identifier(&url.segments().collect::<Vec<_>>()),
        "path" => {
            url.authority.is_none_or(|authority| authority.is_empty()).then_some(())?;
            from_path(url.path, url.query)
        }
        "hg+http" | "hg+https" | "hg+ssh" | "hg+file" => {
            let parameters = [("ref", Parameter::Text), ("rev", Parameter::Text)];
            Some(with_url("hg", url, "hg+", &parameters))
        }
        scheme if scheme == "git" || scheme.starts_with("git+") => {
            if ["keytype", "publicKey", "publicKeys", "verifyCommit"]
                .iter()
                .any(|name| url.query.contains_key(*name))
            {
                return None;
            }
            if scheme == "git+file" {
                match url.authority.as_deref() {
                    Some("") if url.path.is_empty() => url.path = vec![String::new(); 2],
                    None | Some("") => {}
                    Some(_) => return None,
                }
            }
            let parameters = [
                ("allRefs", Parameter::Flag),
                ("exportIgnore", Parameter::Flag),
                ("lfs", Parameter::Flag),
                ("ref", Parameter::Text),
                ("rev", Parameter::Text),
                ("shallow", Parameter::Flag),
                ("submodules", Parameter::Flag),
            ];
            let reference = with_url("git", url, "git+", &parameters);
            reference.text("ref").is_none_or(is_ref).then_some(reference)
        }
        scheme => {
            let (kind, prefix) = match scheme {
                "http" | "https" | "file" => ("tarball", ""),
                "tarball+http" | "tarball+https" | "tarball+file" => ("tarball", "tarball+"),
                "file+http" | "file+https" | "file+file" => ("file", "file+"),
                _ => return None,
            };
            let parameters = [
                ("lastModified", Parameter::Int),
                ("narHash", Parameter::Text),
                ("rev", Parameter::Text),
                ("revCount", Parameter::Int),
            ];
            Some(with_url(kind, url, prefix, &parameters))
        }
    }
}

/// The type of a parameter of a URL.
#[derive(Clone, Copy)]
enum Parameter {
    Text,
    /// A number, or else it is ignored.
    Int,
    /// `1` for true.
    Flag,
}

/// The reference of a type with `url`. The given parameters become attributes, and the others remain in the URL.
fn with_url(kind: &str, mut url: Url, prefix: &str, parameters: &[(&str, Parameter)]) -> Reference {
    let mut reference = Reference::default();
    reference.set("type", kind.into());
    for (name, parameter) in parameters {
        let Some(value) = url.query.remove(*name) else { continue };
        let value = match parameter {
            Parameter::Text => Some(Attribute::String(value)),
            Parameter::Int => value.parse().ok().map(Attribute::Int),
            Parameter::Flag => Some(Attribute::Bool(value == "1")),
        };
        if let Some(value) = value {
            reference.set(name, value);
        }
    }
    url.scheme = url.scheme.strip_prefix(prefix).unwrap_or(&url.scheme).to_owned();
    reference.set("url", url.to_string().as_str().into());
    reference
}

/// The reference of a path. An empty one is the root, and empty parts are left out.
fn from_path(parts: Vec<String>, query: BTreeMap<String, String>) -> Option<Reference> {
    if parts.iter().any(|part| part.contains('/')) {
        return None;
    }
    let is_absolute = parts.first().is_none_or(String::is_empty);
    let ends_in_slash = parts.len() > 1 && parts.last().is_some_and(String::is_empty);
    let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    let mut path = parts.join("/");
    if is_absolute {
        path.insert(0, '/');
    }
    if ends_in_slash && !parts.is_empty() {
        path.push('/');
    }
    let mut reference = Reference::default();
    reference.set("type", "path".into());
    reference.set("path", path.as_str().into());
    for (name, value) in query {
        match name.as_str() {
            "dir" if value.is_empty() => {}
            "dir" | "narHash" | "rev" => reference.set(&name, Attribute::String(value)),
            "lastModified" | "revCount" => {
                reference.set(&name, Attribute::Int(value.parse().ok()?));
            }
            _ => return None,
        }
    }
    Some(reference)
}

pub(crate) fn is_identifier(text: &str) -> bool {
    text.starts_with(|char: char| char.is_ascii_alphabetic())
        && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

/// Whether the text is the hash of a commit.
pub(crate) fn is_rev(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_host(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
}

/// Whether git allows the text as the name of a branch or tag.
fn is_ref(text: &str) -> bool {
    let is_part = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part.strip_suffix(".lock").is_none()
            && !part.ends_with('.')
    };
    text != "@"
        && !text.starts_with('-')
        && !text.contains("..")
        && !text.contains("@{")
        && text.split('/').all(is_part)
        && !text.chars().any(|char| char.is_ascii_control() || " ~^:?*[\\".contains(char))
}
