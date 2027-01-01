use std::collections::BTreeSet;
use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use store::{Encoding, Hash, StorePath};

/// The result of an operation of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error of a build. Its message has those of its causes.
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
    /// A derivation adds rules to its sandbox, which the options do not allow.
    #[error(
        "{0} adds rules to its sandbox with `__sandboxProfile`, which could allow it everything"
    )]
    Rules(StorePath),
    /// The options do not allow any builds.
    #[error("Cannot build '{0}'.\nReason: local builds are disabled, as max-jobs is 0.")]
    Disabled(StorePath),
    /// The sandbox cannot be set up.
    #[error("cannot start the builder of {derivation}: {reason}")]
    Start {
        /// The derivation.
        derivation: StorePath,
        /// The cause.
        reason: String,
    },
    /// The program `nyx-sandbox` fails, for this reason. A [`Builder`](crate::Builder) returns
    /// [`Error::Start`] instead.
    #[error("{0}")]
    Sandbox(String),
    /// The builder failed.
    #[error(
        "Cannot build '{derivation}'.\nReason: builder failed {}.{}",
        describe(*status),
        last_lines(derivation, end)
    )]
    Builder {
        /// The derivation.
        derivation: StorePath,
        /// How the builder ended.
        status: ExitStatus,
        /// The last lines of its output.
        end: String,
    },
    /// The builder was ended after a time that the options limit.
    #[error(
        "Cannot build '{derivation}'.\nReason: timed out after {} seconds{}",
        limit.as_secs(),
        if *is_silence { " of silence" } else { "" }
    )]
    TimedOut {
        /// The derivation.
        derivation: StorePath,
        /// The time.
        limit: Duration,
        /// Whether it is the time without output, or that of the whole build.
        is_silence: bool,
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
    /// Derivations that this one needs were not built.
    #[error(
        "Cannot build '{derivation}'.\nReason: {count} {} failed.",
        if *count == 1 { "dependency" } else { "dependencies" }
    )]
    Dependencies {
        /// The derivation.
        derivation: StorePath,
        /// The number of them.
        count: usize,
    },
    /// A fixed output has other contents than its derivation says.
    #[error(
        "hash mismatch in fixed-output derivation '{derivation}':\n  specified: {}\n     got:    {}",
        expected.encode(Encoding::Sri),
        actual.encode(Encoding::Sri)
    )]
    HashMismatch {
        /// The derivation.
        derivation: StorePath,
        /// The hash in the derivation.
        expected: Box<Hash>,
        /// The hash of what the builder created.
        actual: Box<Hash>,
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
    /// Several paths have not been built because of this error.
    #[error(transparent)]
    Shared(Arc<Error>),
    /// An operation on a file failed.
    #[error("{}: {error}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The cause.
        error: io::Error,
    },
}

impl From<Error> for store::Error {
    fn from(error: Error) -> Self {
        match error {
            Error::Store(error) => error,
            error => Self::Other(Box::new(error)),
        }
    }
}

fn describe(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("with exit code {code}"),
        (None, Some(signal)) => format!("due to signal {signal}"),
        (None, None) => status.to_string(),
    }
}

fn last_lines(derivation: &StorePath, lines: &str) -> String {
    let lines: Vec<_> = lines.lines().map(|line| format!("\n> {line}")).collect();
    match lines.len() {
        0 => String::new(),
        count => format!(
            "\nLast {count} log lines:{}\nFor full logs, run:\n  nix log {derivation}",
            lines.concat()
        ),
    }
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
        self.map_err(|error| Error::Io { path: path.as_ref().to_owned(), error: error.into() })
    }
}
