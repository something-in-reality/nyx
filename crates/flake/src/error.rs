//! Errors.

use std::{io, path::PathBuf};

/// The result of an operation on flakes.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error of an operation on flakes.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A text is not a URL.
    #[error("'{0}' is not a valid URL")]
    Url(String),
    /// A text is not a flake reference.
    #[error("'{0}' is not a flake reference")]
    Reference(String),
    /// An attribute that a reference needs is missing.
    #[error("attribute '{0}' missing in a flake reference")]
    MissingAttribute(String),
    /// The type of a reference is not known.
    #[error("the type '{0}' of a flake reference is not supported")]
    Type(String),
    /// An attribute does not belong to the type of a reference, or has a wrong value.
    #[error("the attribute '{name}' of a flake reference of type '{kind}' is unknown or malformed")]
    Attribute {
        /// The name of the attribute.
        name: String,
        /// The type of the reference.
        kind: String,
    },
    /// A reference has a branch or tag and a commit.
    #[error("a flake reference has both 'ref' and 'rev'")]
    RefAndRev,
    /// A source does not have the hash that its reference says.
    #[error("the source '{reference}' has the hash '{actual}' and not '{expected}'")]
    Hash {
        /// Where the source is from.
        reference: String,
        /// The hash that the reference says.
        expected: String,
        /// The hash of the source.
        actual: String,
    },
    /// A request failed.
    #[error("cannot fetch '{url}': {error}")]
    Request {
        /// The address.
        url: String,
        /// The cause.
        error: Box<ureq::Error>,
    },
    /// A source is on the network, which may not be used.
    #[error("cannot fetch '{0}' without the network")]
    Offline(String),
    /// `git` failed.
    #[error("git: {0}")]
    Git(String),
    /// An archive is malformed or has an unknown format.
    #[error("cannot unpack '{url}': {message}")]
    Archive {
        /// Where the archive is from.
        url: String,
        /// The cause.
        message: String,
    },
    /// A feature is missing here that Nix has.
    #[error("{0} is not supported")]
    Unsupported(String),
    /// The registry does not have a name, or not with this branch or commit.
    #[error("the registry has no flake '{0}'")]
    Name(String),
    /// The file of the registry is malformed.
    #[error("cannot read the registry '{}': {message}", path.display())]
    Registry {
        /// The file.
        path: PathBuf,
        /// The cause.
        message: String,
    },
    /// `flake.nix` does not have the form of a flake.
    #[error("{0}")]
    Flake(String),
    /// `flake.lock` is malformed.
    #[error("cannot read the lock file: {0}")]
    Lock(String),
    /// The lock file of a flake cannot change, as its source is not a directory of this machine.
    #[error("cannot write the lock file of '{0}', which is not a directory of this machine")]
    NotWritable(String),
    /// A flake does not have an output.
    #[error("the flake has no output '{0}'")]
    MissingOutput(String),
    /// There is no directory for what is fetched.
    #[error("there is no home directory")]
    NoHome,
    /// An input that another one follows, or that is to be updated, does not exist.
    #[error("the flake has no input '{0}'")]
    MissingInput(String),
    /// An input follows itself.
    #[error("the input '{0}' follows itself")]
    FollowsItself(String),
    /// A flake is an input of itself.
    #[error("the flake '{0}' is an input of itself")]
    Cycle(String),
    /// An input could not be locked.
    #[error("in the input '{path}': {error}")]
    Input {
        /// The names that lead to the input.
        path: String,
        /// The cause.
        error: Box<Error>,
    },
    /// A pure evaluation fetches a source that may change.
    #[error("a pure evaluation cannot fetch '{0}', which has no hash")]
    Unlocked(String),
    /// An argument of a builtin function has the wrong type.
    #[error("expected {0}")]
    Argument(&'static str),
    /// Reading or writing a file failed.
    #[error("{path}: {error}")]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        error: io::Error,
    },
    /// An operation of the store failed.
    #[error(transparent)]
    Store(#[from] store::Error),
    /// The store of a [`Flakes`](crate::Flakes) is on another machine.
    #[error("the store for sources is on another machine")]
    RemoteStore,
    /// An evaluation failed.
    #[error(transparent)]
    Eval(#[from] eval::Error),
}

impl From<Error> for eval::Error {
    fn from(error: Error) -> Self {
        match error {
            Error::Eval(error) => error,
            Error::Unsupported(what) => Self::unsupported(what),
            Error::Input { error, .. } if matches!(*error, Error::Unsupported(_)) => {
                (*error).into()
            }
            error => Self::other(error),
        }
    }
}

/// Adds the path to an I/O error.
pub(crate) trait IoContext<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|error| Error::Io { path: path.into(), error })
    }
}
