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
            let is_nix_store = env::args_os()
                .next()
                .is_some_and(|it| it.as_encoded_bytes().ends_with(b"nix-store"));
            ExitCode::from(if is_nix_store { old::status(&error) } else { 1 })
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

#[cfg(test)]
#[path = "../tests/options/table.rs"]
mod table;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// The options of a command and of those below it, each after the names that lead to it.
    fn options(path: &str, command: &clap::Command, is_first: bool) -> Vec<String> {
        let arguments = command.get_arguments().filter(|it| is_first || !it.is_global_set());
        let names = arguments.filter_map(|argument| argument.get_long());
        let mut all: Vec<_> = names.map(|name| format!("{path} --{name}")).collect();
        for command in command.get_subcommands() {
            all.append(&mut options(&format!("{path} {}", command.get_name()), command, false));
        }
        all
    }

    /// An option that the program accepts is one that does something, or there is a reason.
    #[test]
    fn every_option_is_in_the_table() {
        let programs = [
            commands::Arguments::command().name("nix"),
            old::NixStore::command(),
            old::NixEnv::command(),
            old::NixCollectGarbage::command(),
            old::NixDaemon::command(),
        ];
        let options: BTreeSet<_> =
            programs.iter().flat_map(|it| options(it.get_name(), it, true)).collect();
        let table = table::all().into_iter().map(|row| format!("{} {}", row.command, row.option));
        let table: Vec<_> = table.collect();
        let names: BTreeSet<_> = table.iter().cloned().collect();
        let missing: Vec<_> = options.difference(&names).collect();
        let others: Vec<_> = names.difference(&options).collect();
        assert!(missing.is_empty() && others.is_empty(), "{missing:#?} {others:#?}");
        assert_eq!(names.len(), table.len(), "an option is there twice");
    }

    /// A test that the table names is one of these files.
    #[test]
    fn tests_in_the_table_exist() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR"));
        let files = ["tests/nyx.rs", "tests/daemon.rs", "../flake/src/git.rs"];
        let text =
            files.map(|file| std::fs::read_to_string(directory.join(file)).unwrap()).concat();
        for table::Row { command, option, shown, call } in
            table::all().into_iter().chain(table::settings())
        {
            use table::Shown::{By, Fails, In, Not, Omits, Without, Works, Writes};
            let is_right = match shown {
                In(name) => text.contains(&format!("fn {name}()")),
                Not(reason) => !reason.is_empty(),
                By(_, added, text)
                | Without(_, added, text)
                | Writes(_, added, text)
                | Omits(_, added, text)
                | Fails(_, added, text) => {
                    !call.is_empty() && added.contains(option.as_str()) && !text.is_empty()
                }
                Works(_, added) => !call.is_empty() && added.contains(option.as_str()),
            };
            assert!(is_right, "{command} {option}: {shown:?}");
        }
    }

    /// Each setting is an option, too.
    #[test]
    fn every_setting_is_in_the_table() {
        let settings: BTreeSet<_> =
            daemon::Settings::default().values().into_keys().map(str::to_owned).collect();
        let table: BTreeSet<_> = table::settings().into_iter().map(|row| row.option).collect();
        assert_eq!(table, settings);
    }
}
