//! The Nix store: its formats, its directory and its database.
//!
//! The formats are those of Nix 2.35, and the store directory is `/nix/store`.

mod cache;
mod database;
mod derivation;
mod error;
mod export;
mod garbage;
mod hash;
mod info;
mod local;
mod lock;
mod manage;
pub mod nar;
mod object;
mod path;
mod profile;
mod registration;
mod roots;
mod store;
mod tree;

pub use cache::{BinaryCache, Substitutes, http_agent};
pub use database::Relation;
pub use derivation::{
    Derivation, HashModulo, Outputs, extra_platforms, placeholder, system, system_features,
};
pub use error::{Error, Result};
pub use export::{export, import};
pub use garbage::{Dead, Garbage, GarbageOptions, with_unit};
pub use hash::{Algorithm, Encoding, Hash, Hasher};
pub use info::{Compression, NarInfo, PathInfo, PublicKey, SecretKey, Signature};
pub use local::LocalStore;
pub use lock::LockFile;
pub use manage::Manage;
pub use object::Kind;
pub use path::{ContentAddress, Method, STATE_DIR, STORE_DIR, StorePath};
pub use profile::{Generation, delete_generations, generations, set_profile, switch_generation};
pub use roots::replace_link;
pub use store::{
    Build, DerivingPath, Event, Log, Missing, Signatures, Store, WriteArchive, copy, with_archives,
};
pub use tree::{canonicalize, find_foreign, remove};
