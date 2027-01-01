//! The commands and their options.

mod build;
mod eval;
mod flake;
mod shell;
mod store;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};

use ::store::{DerivingPath, Signatures, Store, StorePath, copy};
use anyhow::{Context as _, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value as Json, json};

use crate::evaluation::{Evaluation, EvaluationOptions, Value};
use crate::installable::{Installable, OutputNames, Purpose};
use crate::listen::listen;
use crate::options::Options;
use crate::serve::{belongs_to_another, serve};
use crate::stores::Context;

/// Evaluates and builds flakes, and manages the store
#[derive(Debug, Parser)]
#[command(name = "nyx", version, propagate_version = true)]
pub(crate) struct Arguments {
    #[command(flatten)]
    options: Options,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Build derivations, or copy their outputs from binary caches
    Build(build::Build),
    /// Evaluate an attribute
    Eval(eval::Eval),
    /// Start a shell with the environment of a derivation, or run a command in it
    Develop(shell::Develop),
    /// Print the environment of a derivation as commands of bash
    PrintDevEnv(shell::PrintDevEnv),
    /// Start a shell in which programs are available, or run a command in it
    #[command(alias = "env")]
    Shell(shell::Shell),
    /// Run a program
    Run(shell::Run),
    /// Run the formatter of the flake in the current directory
    Fmt(shell::Fmt),
    /// Manage flakes
    #[command(subcommand)]
    Flake(flake::Flake),
    /// Print what the store knows about paths
    #[command(disable_help_flag = true)]
    PathInfo(store::PathInfo),
    /// Copy paths with their closures between stores
    Copy(store::Copy),
    /// Show derivations
    #[command(subcommand)]
    Derivation(store::Derivation),
    /// Print the log of a build
    Log(store::Log),
    /// Manage the store
    #[command(subcommand)]
    Store(store::StoreCommand),
    /// Convert hashes
    #[command(subcommand)]
    Hash(store::Hash),
    /// Show the settings
    #[command(subcommand)]
    Config(Config),
    /// Serve a local store to the client at the standard input
    Daemon(Daemon),
}

#[derive(Debug, Subcommand)]
enum Config {
    /// Print the settings that the files and variables of Nix give, or fail if they are wrong
    Show {
        /// Print the value of this setting only
        name: Option<String>,
    },
}

#[derive(Debug, Args)]
struct Daemon {
    /// Serve only the client at the standard input and output, which are a socket or pipes
    #[arg(long)]
    stdio: bool,
    /// The number of connections that a user other than root has at a time, without `--stdio`
    #[arg(long, default_value_t = 1000, value_name = "NUMBER", conflicts_with = "stdio")]
    max_connections: usize,
}

impl Arguments {
    pub(crate) fn run(&self) -> Result<()> {
        let options = &self.options;
        match &self.command {
            Command::Build(command) => command.run(options),
            Command::Eval(command) => command.run(options),
            Command::Develop(command) => command.run(options),
            Command::PrintDevEnv(command) => command.run(options),
            Command::Shell(command) => command.run(options),
            Command::Run(command) => command.run(options),
            Command::Fmt(command) => command.run(options),
            Command::Flake(command) => command.run(options),
            Command::PathInfo(command) => command.run(options),
            Command::Copy(command) => command.run(options),
            Command::Derivation(command) => command.run(options),
            Command::Log(command) => command.run(options),
            Command::Store(command) => command.run(options),
            Command::Hash(command) => command.run(),
            Command::Config(Config::Show { name }) => show_settings(options, name.as_deref()),
            Command::Daemon(Daemon { stdio: true, .. }) => serve(&options.common),
            Command::Daemon(Daemon { max_connections, .. }) => {
                let root = options.common.root()?;
                ensure!(!belongs_to_another(root), "the store of the system belongs to root");
                listen(root, *max_connections)
            }
        }
    }
}

fn show_settings(options: &Options, name: Option<&str>) -> Result<()> {
    let values = options.configuration()?.settings.values();
    if let Some(name) = name {
        let value = values.get(name).with_context(|| format!("could not find setting '{name}'"))?;
        return print(value);
    }
    values.iter().try_for_each(|(name, value)| print(&format!("{name} = {value}")))
}

/// What a command is about.
#[derive(Debug, Args)]
struct Installables {
    /// `<flake>#<attribute>[^<outputs>]` or `<store path>[^<outputs>]`, or attributes of `--expr` or `--file`
    installables: Vec<String>,
    #[command(flatten)]
    evaluation: EvaluationOptions,
}

/// The one thing that a command is about.
#[derive(Debug, Args)]
struct OneInstallable {
    /// `<flake>#<attribute>` or a store path, or an attribute of `--expr` or `--file`
    installable: Option<String>,
    #[command(flatten)]
    evaluation: EvaluationOptions,
}

/// The store paths that an installable stands for.
#[derive(Debug)]
enum Target {
    Path(StorePath),
    /// Outputs of a derivation by their names.
    Outputs(StorePath, BTreeMap<String, StorePath>),
}

/// The texts, or the one that stands for the default.
fn or_default<'a>(texts: &'a [String], evaluation: &EvaluationOptions) -> Vec<&'a str> {
    if texts.is_empty() {
        vec![if evaluation.has_expression() { "" } else { "." }]
    } else {
        texts.iter().map(String::as_str).collect()
    }
}

impl Installables {
    /// A single one, without options.
    fn of(text: &str) -> Self {
        Self { installables: vec![text.to_owned()], evaluation: EvaluationOptions::default() }
    }
}

impl Context {
    /// The store paths of installables. Derivations are in the store of the evaluation or in that for builds.
    fn resolve(&self, installables: &Installables) -> Result<Vec<Target>> {
        let Installables { installables, evaluation } = installables;
        let texts = or_default(installables, evaluation);
        let (targets, ()) = self.resolve_all(&texts, evaluation, Purpose::Package, |_| Ok(()))?;
        Ok(targets)
    }

    /// The store paths of installables, and the result of `also` in the same evaluation.
    fn resolve_all<T: Default>(
        &self,
        texts: &[&str],
        options: &EvaluationOptions,
        purpose: Purpose,
        also: impl FnOnce(&mut Evaluation<'_>) -> Result<T>,
    ) -> Result<(Vec<Target>, T)> {
        let mut installables = Vec::new();
        let mut attributes = Vec::new();
        for text in texts {
            match Installable::parse(text, options.has_expression())? {
                Installable::Path(path, OutputNames::Default) => {
                    installables.push(Some(Value::Path(path)));
                }
                Installable::Path(path, names) => {
                    installables.push(Some(Value::Outputs(path, names)));
                }
                Installable::Attribute(attribute, names) => {
                    installables.push(None);
                    attributes.push((attribute, names));
                }
            }
        }
        let (mut values, mut result) = (Vec::new(), T::default());
        if !attributes.is_empty() {
            (values, result) = self.evaluate(options, |evaluation| {
                let value = |(attribute, names)| evaluation.value(&attribute, purpose, names);
                let values = attributes.into_iter().map(value).collect::<Result<_>>()?;
                Ok((values, also(evaluation)?))
            })?;
        }
        let mut values = values.into_iter();
        let values = installables.into_iter().filter_map(|value| value.or_else(|| values.next()));
        let target = |value| match value {
            Value::Path(path) => Ok(Target::Path(path)),
            Value::Outputs(path, names) => {
                let is_evaluated = self.evaluation.store.is_valid(&path)?;
                let opened = if is_evaluated { &self.evaluation } else { &self.opened };
                Target::outputs(&*opened.store, path, names)
            }
        };
        Ok((values.map(target).collect::<Result<_>>()?, result))
    }

    /// Copies those of `paths` that the store of the evaluation has to that for builds.
    fn copy_evaluated(&self, paths: &BTreeSet<StorePath>) -> Result<()> {
        let (from, to) = (&*self.evaluation.store, &*self.opened.store);
        Ok(copy(from, to, &from.valid(paths)?, Signatures::Checked, &|_| {})?)
    }

    /// What is not valid of `targets`. Their derivations are copied from the store of the evaluation.
    fn prepare(&self, targets: &[Target]) -> Result<BTreeSet<DerivingPath>> {
        let paths = targets.iter().flat_map(Target::paths).map(|(_, path)| path.clone()).collect();
        let valid = self.opened.store.valid(&paths)?;
        let missing: BTreeSet<_> = targets
            .iter()
            .flat_map(|target| target.deriving_paths(|path| !valid.contains(path)))
            .collect();
        let derivations = missing.iter().filter_map(|path| match path {
            DerivingPath::Output { derivation, .. } => Some(derivation.clone()),
            DerivingPath::Constant(_) => None,
        });
        self.copy_evaluated(&derivations.collect())?;
        Ok(missing)
    }

    /// Builds what is not valid of `targets`, whose derivations may be in the store of the evaluation only.
    fn build(&self, targets: &[Target]) -> Result<()> {
        let missing = self.prepare(targets)?;
        if !missing.is_empty() {
            self.opened.builder.realise(&missing)?;
        }
        Ok(())
    }
}
impl Target {
    fn outputs(store: &dyn Store, derivation: StorePath, names: OutputNames) -> Result<Self> {
        let contents = store.derivation(&derivation)?;
        let mut paths = contents.output_paths()?;
        let names = match names {
            OutputNames::Named(names) => names,
            OutputNames::Default | OutputNames::All => {
                paths.keys().map(ToString::to_string).collect()
            }
        };
        let path = |name: String| match paths.remove(&*name) {
            Some(path) => Ok((name, path)),
            None => bail!("the derivation '{derivation}' doesn't have an output named '{name}'"),
        };
        let outputs = names.into_iter().map(path).collect::<Result<_>>()?;
        Ok(Self::Outputs(derivation, outputs))
    }

    /// The paths, each with the name of its output.
    fn paths(&self) -> Vec<(&str, &StorePath)> {
        match self {
            Self::Path(path) => vec![("out", path)],
            Self::Outputs(_, outputs) => {
                outputs.iter().map(|(name, path)| (name.as_str(), path)).collect()
            }
        }
    }

    /// What has to be realised for the paths that `is_wanted` accepts.
    fn deriving_paths(&self, is_wanted: impl Fn(&StorePath) -> bool) -> BTreeSet<DerivingPath> {
        let deriving_path = |(name, path): (&str, &StorePath)| match self {
            Self::Path(_) => DerivingPath::Constant(path.clone()),
            Self::Outputs(derivation, _) => {
                DerivingPath::Output { derivation: derivation.clone(), output: name.to_owned() }
            }
        };
        self.paths().into_iter().filter(|(_, path)| is_wanted(path)).map(deriving_path).collect()
    }

    /// The derivation that the paths come from.
    fn derivation(&self, store: &dyn Store) -> Result<StorePath> {
        match self {
            Self::Outputs(derivation, _) => Ok(derivation.clone()),
            Self::Path(path) if path.derivation_name().is_some() => Ok(path.clone()),
            Self::Path(path) => store
                .info(path)?
                .and_then(|info| info.deriver)
                .with_context(|| format!("'{path}' does not have a known deriver")),
        }
    }

    fn json(&self) -> Json {
        match self {
            Self::Path(path) => json!(path.to_string()),
            Self::Outputs(derivation, outputs) => {
                let outputs: BTreeMap<_, _> =
                    outputs.iter().map(|(name, path)| (name, path.to_string())).collect();
                json!({ "drvPath": derivation.to_string(), "outputs": outputs })
            }
        }
    }
}

/// Prints a line, or returns an error if the output is closed.
pub(crate) use store::{print_failures, print_garbage};

pub(crate) fn print(line: &str) -> Result<()> {
    Ok(writeln!(io::stdout(), "{line}")?)
}
