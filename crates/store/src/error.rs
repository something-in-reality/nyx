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
}
