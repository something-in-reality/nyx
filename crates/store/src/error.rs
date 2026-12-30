use std::io;
use std::path::{Path, PathBuf};

/// The result of an operation of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error of the store or of one of its formats.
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
    /// An archive is malformed, or an object cannot be archived.
    #[error("invalid archive: {0}")]
    Archive(String),
    /// A file is neither regular, a directory nor a symbolic link.
    #[error("{0} is neither a regular file, a directory nor a symbolic link")]
    FileType(PathBuf),
    /// An operation on a file failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// Reading or writing a stream failed.
    #[error("cannot transfer data: {0}")]
    Stream(#[source] io::Error),
}

/// Names the file of an I/O error.
pub(crate) trait IoContext<T> {
    fn at(self, path: &Path) -> Result<T>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn at(self, path: &Path) -> Result<T> {
        self.map_err(|source| Error::Io { path: path.to_owned(), source })
    }
}
