//! Building derivations.
//!
//! A [`Builder`] implements [`Build`](store::Build) for a [`LocalStore`](store::LocalStore): it
//! copies what a binary cache has, and builds the rest. A builder runs in a sandbox that has only
//! its inputs, as the manual of Nix specifies. If one fails, the others end, unless
//! [`Options::keep_going`] is set.
//!
//! The sandbox is set up by the program `nyx-sandbox` of this crate, which is installed beside the
//! program that builds; [`Options::sandbox`] names it.

mod attributes;
mod builder;
mod builtins;
mod environment;
mod error;
mod log;
mod outputs;
mod references;
mod sandbox;
mod users;

pub use builder::{Builder, Options, Outcome, Plan};
pub use environment::quote;
pub use error::{Error, Result};
pub use log::open_log;
pub use sandbox::sandbox_main;
