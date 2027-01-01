use std::io;
use std::path::{Path, PathBuf};

use crate::StorePath;

/// The result of an operation of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error of the store or of one of its formats. Its message has those of its causes.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A text is not a hash.
    #[error("invalid hash `{0}`")]
    Hash(String),
    /// A text is not a store path.
    #[error("invalid store path `{0}`")]
    Path(String),
    /// A text is not a content address, or a store path cannot have it.
    #[error("invalid content address `{0}`")]
    ContentAddress(String),
    /// A derivation is malformed.
    #[error("invalid derivation `{name}`: {reason}")]
    Derivation {
        /// The name of the derivation.
        name: String,
        /// What is wrong with it.
        reason: String,
    },
    /// A text is not a signature or a key.
    #[error("invalid signature or key `{0}`")]
    Signature(String),
    /// A `.narinfo` file is malformed.
    #[error("invalid narinfo: {0}")]
    NarInfo(String),
    /// A registration is malformed.
    #[error("invalid registration: {0}")]
    Registration(String),
    /// A path is not valid in the store.
    #[error("{0} is not valid")]
    NotValid(StorePath),
    /// A path cannot be deleted, because it is a root, or something that is not deleted refers to it.
    #[error(
        "cannot delete {0}, as it is still alive; `nix-store --query --roots` and `--referrers` show why"
    )]
    InUse(StorePath),
    /// The contents of a path are not those that are recorded or that its name requires.
    #[error("{0} has other contents than expected")]
    Contents(StorePath),
    /// A valid derivation has other contents than its path says, as after a loss of power soon after it was added.
    #[error(
        "the derivation {0} is damaged; delete it and what refers to it with `nix-store --delete`, and evaluate again"
    )]
    Damaged(StorePath),
    /// A path that is added has neither a content address nor a signature by a trusted key.
    #[error("{0} lacks a signature by a trusted key")]
    Untrusted(StorePath),
    /// The store has another version.
    #[error("the version of the store is `{0}`, not 10")]
    Schema(String),
    /// The database cannot be read or written.
    #[error("cannot access the database: {0}")]
    Database(rusqlite::Error),
    /// A request to a binary cache failed.
    #[error("{0}: {1}")]
    Cache(String, ureq::Error),
    /// A profile lacks a generation.
    #[error("the profile {} has no {missing}", profile.display())]
    Generation {
        /// The profile.
        profile: PathBuf,
        /// The generation, in words.
        missing: String,
    },
    /// An archive is malformed, or an object cannot be archived.
    #[error("invalid archive: {0}")]
    Archive(String),
    /// A file is neither regular, a directory nor a symbolic link.
    #[error("{0} is neither a regular file, a directory nor a symbolic link")]
    FileType(PathBuf),
    /// An operation on a file failed.
    #[error("{}: {error}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        error: io::Error,
    },
    /// Reading or writing a stream failed.
    #[error("cannot transfer data: {0}")]
    Stream(io::Error),
    /// Another implementation of [`Store`](crate::Store) or [`Build`](crate::Build) failed.
    #[error("{0}")]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

/// Names the file of an I/O error.
pub(crate) trait IoContext<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|error| Error::Io { path: path.to_owned(), error })
    }
}
