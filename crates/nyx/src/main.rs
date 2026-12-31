//! The program `nyx`: evaluates, locks and builds flakes, and copies and describes store paths.
//!
//! The commands and options are those of Nix 2.35.

mod commands;
mod evaluation;
mod installable;
mod listen;
mod mounts;
mod serve;
mod stores;

use std::process::ExitCode;

use anstream::eprintln;
use clap::Parser as _;

fn main() -> ExitCode {
    match commands::Arguments::parse().run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {}", message(&error));
            ExitCode::FAILURE
        }
    }
}

/// The message of an error with those of its causes that it does not contain.
fn message(error: &anyhow::Error) -> String {
    error.chain().map(ToString::to_string).fold(String::new(), |message, cause| {
        if message.is_empty() {
            cause
        } else if message.ends_with(&cause) {
            message
        } else {
            format!("{message}: {cause}")
        }
    })
}
