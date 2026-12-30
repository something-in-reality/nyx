use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use store::{Encoding, Hash, StorePath};

/// The result of an operation of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error of a build.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An operation on the store failed.
    #[error(transparent)]
    Store(#[from] store::Error),
    /// A derivation has no output of this name.
    #[error("{0} has no output `{1}`")]
    UnknownOutput(StorePath, String),
    /// An attribute of a derivation is malformed.
    #[error("{derivation}: the attribute `{attribute}` is not {expected}")]
    Attribute {
        /// The derivation.
        derivation: StorePath,
        /// The name of the attribute.
        attribute: String,
        /// What it has to be.
        expected: &'static str,
    },
    /// This machine cannot run the builder.
    #[error("{derivation} needs {requirement}, which this machine does not have")]
    Unsupported {
        /// The derivation.
        derivation: StorePath,
        /// The system or the feature that it needs.
        requirement: String,
    },
    /// The sandbox cannot be set up, or the program cannot be executed in it.
    #[error("cannot start the builder of {derivation}: {reason}")]
    Start {
        /// The derivation.
        derivation: StorePath,
        /// The cause.
        reason: String,
    },
    /// The program `nix-sandbox` fails, for this reason. A [`Builder`](crate::Builder) returns
    /// [`Error::Start`] instead.
    #[error("{0}")]
    Sandbox(String),
    /// The builder failed.
    #[error("the builder of {derivation} failed with {status}")]
    Builder {
        /// The derivation.
        derivation: StorePath,
        /// How the builder ended.
        status: ExitStatus,
    },
    /// The builder succeeded without creating this output.
    #[error("the builder did not create {0}")]
    MissingOutput(StorePath),
    /// The builder has created something that cannot be this output.
    #[error("{output} is not valid: {reason}")]
    InvalidOutput {
        /// The output.
        output: StorePath,
        /// What is wrong with it.
        reason: String,
    },
    /// A fixed output has other contents than its derivation says.
    #[error("{output} has the hash {}, which is not that of its derivation", actual.encode(Encoding::Sri))]
    HashMismatch {
        /// The output.
        output: StorePath,
        /// The hash of what the builder created.
        actual: Hash,
    },
    /// An output refers to paths that its derivation does not allow.
    #[error("{output} may not refer to {}", list(paths))]
    Forbidden {
        /// The output.
        output: StorePath,
        /// The paths.
        paths: BTreeSet<StorePath>,
    },
    /// Outputs refer to each other in a cycle.
    #[error("the references of {} form a cycle", list(.0))]
    Cycle(BTreeSet<StorePath>),
    /// A second build gave other contents.
    #[error("another build of {} gave other contents", list(.0))]
    NotReproducible(BTreeSet<StorePath>),
    /// An operation on a file failed.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
}

fn list(paths: &BTreeSet<StorePath>) -> String {
    paths.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

/// Names the file of an I/O error.
pub(crate) trait IoContext<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T>;
}

impl<T, E: Into<io::Error>> IoContext<T> for Result<T, E> {
    fn at(self, path: impl AsRef<Path>) -> Result<T> {
        self.map_err(|source| Error::Io { path: path.as_ref().to_owned(), source: source.into() })
    }
}
