//! Errors of an evaluation.

use crate::source::Pos;
use std::{borrow::Cow, fmt};

/// The result of an evaluation.
pub(crate) type Result<T, E = Error> = std::result::Result<T, E>;

/// An error of an evaluation, with the calls and definitions that led to it.
///
/// [`Evaluator::report`](crate::Evaluator::report) displays it with its positions.
#[derive(Debug)]
pub struct Error(Box<Inner>);

#[derive(Debug)]
struct Inner {
    kind: ErrorKind,
    message: String,
    /// Where the error occurred, then what surrounds it from the inside out.
    trace: Vec<Frame>,
}

/// One step of a trace.
#[derive(Debug, PartialEq)]
pub(crate) struct Frame {
    pub(crate) pos: Pos,
    pub(crate) message: Cow<'static, str>,
}

/// What failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The text is no expression, or it uses an undefined variable.
    Syntax,
    /// `throw`, or a path that `<…>` does not find. `tryEval` returns it.
    Thrown,
    /// The condition of an `assert` is false. `tryEval` returns it.
    Assertion,
    /// `abort`.
    Aborted,
    /// The expression needs a feature of Nix that the evaluator does not have.
    Unsupported,
    /// Any other error.
    Evaluation,
}

impl Error {
    #[cold]
    pub(crate) fn new(kind: ErrorKind, pos: Pos, message: impl Into<String>) -> Self {
        let trace = vec![Frame { pos, message: Cow::Borrowed("") }];
        Self(Box::new(Inner { kind, message: message.into(), trace }))
    }

    /// Adds what the evaluator was doing at `pos`.
    #[cold]
    pub(crate) fn during(mut self, pos: Pos, message: impl Into<Cow<'static, str>>) -> Self {
        self.0.trace.push(Frame { pos, message: message.into() });
        self
    }

    /// Sets the position where the error occurred if it has none.
    #[cold]
    pub(crate) fn at(mut self, pos: Pos) -> Self {
        if let Some(origin) = self.0.trace.first_mut()
            && origin.pos == Pos::NONE
        {
            origin.pos = pos;
        }
        self
    }

    /// What failed.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.0.kind
    }

    /// Whether `tryEval` returns the error as a value.
    pub(crate) fn is_catchable(&self) -> bool {
        matches!(self.0.kind, ErrorKind::Thrown | ErrorKind::Assertion)
    }

    pub(crate) fn trace(&self) -> &[Frame] {
        &self.0.trace
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for Error {}

/// Returns an [`ErrorKind::Evaluation`] error with a position and a formatted message.
macro_rules! bail {
    ($pos:expr, $($message:tt)*) => {
        return Err($crate::error::Error::new($crate::error::ErrorKind::Evaluation, $pos, format!($($message)*)))
    };
}
pub(crate) use bail;
