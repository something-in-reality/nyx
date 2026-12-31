//! The program `nyx`: evaluates, locks and builds flakes, and manages the store.
//!
//! The commands and options are those of Nix 2.35. The program goes by the names of Nix, too: `nix` is the same as `nyx`,
//! and `nix-store`, `nix-env`, `nix-collect-garbage` and `nix-daemon` have the calls that NixOS, nix-darwin and other
//! machines make.

mod commands;
mod evaluation;
mod installable;
mod listen;
mod mounts;
mod old;
mod options;
mod serve;
mod stores;

use std::env;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::process::ExitCode;

use anstream::eprintln;
use anyhow::Result;
use clap::{CommandFactory as _, FromArgMatches as _, Parser as _};

use crate::options::with_settings;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        // Whoever read the output has enough.
        Err(error) if is_closed(&error) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {}", message(&error));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let arguments = with_settings(env::args_os());
    let name = arguments.first().map(Path::new).and_then(Path::file_name);
    match name.and_then(|name| name.to_str()) {
        Some("nix-store") => old::NixStore::parse_from(arguments).run(),
        Some("nix-env") => old::NixEnv::parse_from(arguments).run(),
        Some("nix-collect-garbage") => old::NixCollectGarbage::parse_from(arguments).run(),
        Some("nix-daemon") => old::NixDaemon::parse_from(arguments).run(),
        Some("nix") => {
            // Programs read the version of Nix from this.
            let version = format!("(nyx, like Nix) {}", eval::NIX_VERSION);
            let command = commands::Arguments::command().name("nix").version(version);
            let matches = command.get_matches_from(arguments);
            commands::Arguments::from_arg_matches(&matches)?.run()
        }
        _ => commands::Arguments::parse_from(arguments).run(),
    }
}

fn is_closed(error: &anyhow::Error) -> bool {
    let error = error.downcast_ref::<io::Error>();
    error.is_some_and(|error| error.kind() == ErrorKind::BrokenPipe)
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
