//! The Nix store: its formats, its directory and its database.
//!
//! The formats are those of Nix 2.35, and the store directory is `/nix/store`.

mod derivation;
mod error;
mod hash;
pub mod nar;
mod path;

pub use derivation::{Derivation, HashModulo, Outputs, placeholder};
pub use error::{Error, Result};
pub use hash::{Algorithm, Encoding, Hash, Hasher};
pub use path::{ContentAddress, Method, STORE_DIR, StorePath};
