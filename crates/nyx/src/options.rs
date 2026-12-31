//! The options that every command has.

use std::ffi::OsString;
use std::time::Duration;

use anyhow::Result;
use clap::{Args, ValueEnum};
use daemon::Settings;

/// The options of the commands of `nix`.
#[derive(Args, Debug)]
pub(crate) struct Options {
    #[command(flatten)]
    pub(crate) common: StoreOptions,
    /// The store for the evaluation, which is on this machine. By default, it is that of `--store`
    #[arg(long, global = true, value_name = "URL")]
    pub(crate) eval_store: Option<String>,
    /// Look up again what a flake reference without a commit leads to, as `--tarball-ttl 0` does
    #[arg(long, global = true)]
    refresh: bool,
}

/// Which store to use, and the settings. The older programs evaluate nothing, and have only these.
#[derive(Args, Debug)]
pub(crate) struct StoreOptions {
    /// The store: `daemon`, `unix://<socket>[?root=<directory>]`, `ssh-ng://<host>`, or the directory of a local store
    #[arg(long, global = true, env = "NIX_REMOTE", default_value = "auto", value_name = "URL")]
    pub(crate) store: String,
    /// Print the output of builders
    #[arg(long, short = 'L', global = true)]
    print_build_logs: bool,
    /// Give a setting of `nix.conf` another value, as `--<name> <value>` does
    #[arg(long, global = true, num_args = 2, value_names = ["NAME", "VALUE"])]
    option: Vec<String>,
    /// Use nothing from the network, but what was fetched before
    #[arg(long, global = true, alias = "no-net")]
    offline: bool,
    /// How the output of builders is shown: at the end if one fails, or at once in the forms with logs
    #[arg(long, global = true, value_name = "FORMAT")]
    log_format: Option<LogFormat>,
    /// Options of Nix that say how much it prints or remembers, and change nothing here
    #[command(flatten)]
    _ignored: Ignored,
}

/// The forms of Nix that a person reads. The one for programs is not here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum LogFormat {
    Raw,
    Bar,
    Multiline,
    RawWithLogs,
    BarWithLogs,
    MultilineWithLogs,
}

#[derive(Args, Debug)]
struct Ignored {
    #[arg(long, global = true, hide = true)]
    show_trace: bool,
    #[arg(long, global = true, hide = true)]
    quiet: bool,
    #[arg(long, short, global = true, hide = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[arg(long, global = true, hide = true)]
    no_eval_cache: bool,
}

/// The settings for a call.
#[derive(Clone, Debug)]
pub(crate) struct Configuration {
    /// Those of the machine with those that the user has given.
    pub(crate) settings: Settings,
    /// Those that the user has given.
    pub(crate) given: Vec<(String, String)>,
    /// Whether the network may not be used.
    pub(crate) is_offline: bool,
}

impl Options {
    pub(crate) fn configuration(&self) -> Result<Configuration> {
        let mut configuration = self.common.configuration()?;
        if self.refresh {
            configuration.settings.tarball_ttl = Duration::ZERO;
        }
        Ok(configuration)
    }
}

impl StoreOptions {
    pub(crate) fn configuration(&self) -> Result<Configuration> {
        let mut settings = Settings::load()?;
        let mut given = Settings::of_environment()?;
        let mut options: Vec<_> = self.option.as_chunks().0.to_vec();
        if self.offline {
            options.push(["substitute", "false"].map(str::to_owned));
        }
        for [name, value] in options {
            settings.set(&name, &value)?;
            given.push((name, value));
        }
        Ok(Configuration { settings, given, is_offline: self.offline })
    }

    /// Whether the output of builders is printed at once.
    pub(crate) fn prints_build_logs(&self) -> bool {
        use LogFormat::{BarWithLogs, MultilineWithLogs, RawWithLogs};
        self.print_build_logs
            || matches!(self.log_format, Some(BarWithLogs | MultilineWithLogs | RawWithLogs))
    }
}

/// Replaces `--<setting> <value>`, `--<setting>` and `--no-<setting>` by `--option <setting> <value>`, as well as the
/// short forms `-j` and `-k`. What follows `--`, `-c` or `--command` is for another program.
pub(crate) fn with_settings(arguments: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let names = Settings::default().values();
    let kind =
        |name: &str| names.get(name.strip_prefix("extra-").unwrap_or(name)).map(String::as_str);
    let is_flag = |name: &str| matches!(kind(name), Some("true" | "false"));
    let mut replaced = Vec::new();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let text = argument.to_str().unwrap_or_default();
        let (name, value) = match text {
            "--" | "-c" | "--command" => {
                replaced.push(argument);
                replaced.extend(arguments);
                break;
            }
            "-j" => ("max-jobs", arguments.next()),
            "-k" => ("keep-going", Some("true".into())),
            _ if let Some(number) = text.strip_prefix("-j") => ("max-jobs", Some(number.into())),
            _ => match text.strip_prefix("--") {
                Some(name) if is_flag(name) => (name, Some("true".into())),
                Some(name) if kind(name).is_some() || name == "system-features" => {
                    (name, arguments.next())
                }
                Some(name)
                    if let Some(name) = name.strip_prefix("no-").filter(|name| is_flag(name)) =>
                {
                    (name, Some("false".into()))
                }
                _ => {
                    replaced.push(argument);
                    continue;
                }
            },
        };
        replaced.extend(["--option".into(), name.into()]);
        replaced.extend(value);
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_options() {
        let replace = |text: &str| {
            let arguments = with_settings(text.split(' ').map(OsString::from));
            arguments.iter().map(|it| it.to_str().unwrap()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(
            replace("nix build -j4 -k --cores 2"),
            "nix build --option max-jobs 4 --option keep-going true --option cores 2"
        );
        assert_eq!(
            replace("nix --no-warn-dirty run a -- -j 4"),
            "nix --option warn-dirty false run a -- -j 4"
        );
        assert_eq!(replace("nix develop -c cargo -j 4"), "nix develop -c cargo -j 4");
        let features = "nix --extra-experimental-features nix-command build --no-link";
        assert_eq!(
            replace(features),
            "nix --option extra-experimental-features nix-command build --no-link"
        );
    }
}
