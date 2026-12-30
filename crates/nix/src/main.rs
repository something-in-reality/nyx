//! The program `nix`: evaluates, locks and builds flakes, and copies and describes store paths.
//!
//! The commands and options are those of Nix 2.35.

mod commands;
mod evaluation;
mod installable;
mod stores;

use std::process::ExitCode;

use anstream::eprintln;
use clap::Parser as _;

fn main() -> ExitCode {
    match commands::Arguments::parse().run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
