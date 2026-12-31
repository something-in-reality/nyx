//! The commands and their options.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use clap::{ArgAction, Args, Parser, Subcommand};
use daemon::Settings;
use serde_json::{Value as Json, json};
use store::{DerivingPath, PathInfo, STORE_DIR, Signatures, Store, StorePath, copy};

use crate::evaluation::{EvaluationOptions, Value, evaluate};
use crate::installable::{Installable, OutputNames};
use crate::listen::listen;
use crate::serve::serve;
use crate::stores::{Opened, StoreOptions};

/// Evaluates and builds flakes, and copies and describes store paths
#[derive(Debug, Parser)]
#[command(name = "nyx", version, propagate_version = true)]
pub(crate) struct Arguments {
    #[command(flatten)]
    stores: StoreOptions,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Build derivations, or copy their outputs from binary caches
    Build(BuildCommand),
    /// Evaluate an attribute of a flake
    Eval(EvalCommand),
    /// Manage flakes
    #[command(subcommand)]
    Flake(FlakeCommand),
    /// Print what the store knows about paths
    #[command(disable_help_flag = true)]
    PathInfo(PathInfoCommand),
    /// Copy paths with their closures between stores
    Copy(CopyCommand),
    /// Show the settings
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Serve a local store to the client at the standard input
    Daemon(DaemonCommand),
}

#[derive(Debug, Args)]
struct BuildCommand {
    #[command(flatten)]
    installables: Installables,
    /// Do not create links to the outputs
    #[arg(long)]
    no_link: bool,
    /// The path of the link to the first output
    #[arg(long, short, default_value = "result", value_name = "PATH")]
    out_link: PathBuf,
    /// Print the paths of the outputs
    #[arg(long)]
    print_out_paths: bool,
    /// Print the derivations and their outputs as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct EvalCommand {
    /// `<flake>#<attribute>`
    #[arg(default_value = ".")]
    installable: String,
    #[command(flatten)]
    evaluation: EvaluationOptions,
    /// Print the result of this function for the value
    #[arg(long, value_name = "FUNCTION")]
    apply: Option<String>,
    /// Print the value as JSON
    #[arg(long, required_unless_present = "raw", conflicts_with = "raw")]
    json: bool,
    /// Print a string as it is
    #[arg(long)]
    raw: bool,
}

#[derive(Debug, Subcommand)]
enum FlakeCommand {
    /// Lock inputs to their current sources
    Update {
        /// The inputs, or all if there are none
        inputs: Vec<String>,
        /// The flake
        #[arg(long, default_value = ".")]
        flake: String,
    },
}

#[derive(Debug, Args)]
#[expect(clippy::struct_excessive_bools, reason = "each one is an option")]
struct PathInfoCommand {
    #[command(flatten)]
    installables: Installables,
    /// Print the closures of the paths
    #[arg(long, short)]
    recursive: bool,
    /// Print derivations instead of their outputs
    #[arg(long)]
    derivation: bool,
    /// Print the size of each path
    #[arg(long, short)]
    size: bool,
    /// Print the size of the closure of each path
    #[arg(long, short = 'S')]
    closure_size: bool,
    /// Print sizes with units
    #[arg(long, short = 'h')]
    human_readable: bool,
    /// Print help
    #[arg(long, action = ArgAction::Help)]
    help: Option<bool>,
    /// Print signatures
    #[arg(long)]
    sigs: bool,
    /// Print all as JSON
    #[arg(long)]
    json: bool,
    /// The version of the JSON format
    #[arg(long, value_parser = clap::value_parser!(u8).range(1..=2), value_name = "VERSION")]
    json_format: Option<u8>,
}

#[derive(Debug, Args)]
struct CopyCommand {
    #[command(flatten)]
    installables: Installables,
    /// The store from which paths are copied. By default, it is that of `--store`
    #[arg(long, value_name = "URL", required_unless_present = "to")]
    from: Option<String>,
    /// The store to which paths are copied. By default, it is that of `--store`
    #[arg(long, value_name = "URL")]
    to: Option<String>,
    /// Copy derivations instead of their outputs
    #[arg(long)]
    derivation: bool,
    /// Copy paths without a signature that the store trusts
    #[arg(long)]
    no_check_sigs: bool,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print the settings that the files and variables of Nix give, or fail if they are wrong
    Show {
        /// Print the value of this setting only
        name: Option<String>,
    },
}

#[derive(Debug, Args)]
struct DaemonCommand {
    /// Serve only the client at the standard input and output, which are a socket or pipes
    #[arg(long)]
    stdio: bool,
    /// The number of connections that a user other than root has at a time, without `--stdio`
    #[arg(long, default_value_t = 1000, value_name = "NUMBER")]
    max_connections: usize,
}

/// What a command is about.
#[derive(Debug, Args)]
struct Installables {
    /// `<flake>#<attribute>[^<outputs>]` or `<store path>[^<outputs>]`
    #[arg(default_value = ".")]
    installables: Vec<String>,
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

impl Arguments {
    pub(crate) fn run(&self) -> Result<()> {
        match &self.command {
            Command::Build(command) => command.run(&self.stores),
            Command::Eval(command) => command.run(&self.stores),
            Command::Flake(FlakeCommand::Update { inputs, flake }) => {
                let (_, opened) = self.stores.open_both()?;
                evaluate(&opened, &EvaluationOptions::default(), |evaluation| {
                    evaluation.update(flake, inputs)
                })
            }
            Command::PathInfo(command) => command.run(&self.stores),
            Command::Copy(command) => command.run(&self.stores),
            Command::Config(ConfigCommand::Show { name }) => show_settings(name.as_deref()),
            Command::Daemon(DaemonCommand { stdio: true, .. }) => serve(&self.stores),
            Command::Daemon(DaemonCommand { max_connections, .. }) => {
                listen(self.stores.root()?, *max_connections)
            }
        }
    }
}

impl Installables {
    /// The store paths of the installables. Derivations are in the store of the evaluation or in `store`.
    fn resolve(&self, evaluation: &Opened, store: &dyn Store) -> Result<Vec<Target>> {
        let mut installables = Vec::new();
        let mut attributes = Vec::new();
        for text in &self.installables {
            match Installable::parse(text)? {
                Installable::Path(path, OutputNames::Default) => {
                    installables.push(Some(Value::Path(path)));
                }
                Installable::Path(path, names) => {
                    installables.push(Some(Value::Outputs(path, names)));
                }
                Installable::Flake(attribute, names) => {
                    installables.push(None);
                    attributes.push((attribute, names));
                }
            }
        }
        let mut values = Vec::new();
        if !attributes.is_empty() {
            values = evaluate(evaluation, &self.evaluation, |evaluation| {
                let value = |(attribute, names)| evaluation.value(&attribute, names);
                attributes.into_iter().map(value).collect()
            })?;
        }
        let mut values = values.into_iter();
        let values = installables.into_iter().filter_map(|value| value.or_else(|| values.next()));
        let target = |value| match value {
            Value::Path(path) => Ok(Target::Path(path)),
            Value::Outputs(path, names) => {
                let store =
                    if evaluation.store.is_valid(&path)? { &*evaluation.store } else { store };
                Target::outputs(store, path, names)
            }
        };
        values.map(target).collect()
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

/// Builds what is not valid of `targets`, whose derivations may be in the store of the evaluation only.
fn build(targets: &[Target], evaluation: &Opened, opened: &Opened) -> Result<()> {
    let paths = targets.iter().flat_map(Target::paths).map(|(_, path)| path.clone()).collect();
    let valid = opened.store.valid(&paths)?;
    let mut missing = BTreeSet::new();
    let mut derivations = BTreeSet::new();
    for target in targets {
        let paths = target.paths().into_iter().filter(|(_, path)| !valid.contains(*path));
        for (name, path) in paths {
            missing.insert(match target {
                Target::Path(_) => DerivingPath::Constant(path.clone()),
                Target::Outputs(derivation, _) => {
                    derivations.insert(derivation.clone());
                    DerivingPath::Output { derivation: derivation.clone(), output: name.to_owned() }
                }
            });
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let derivations = evaluation.store.valid(&derivations)?;
    copy(&*evaluation.store, &*opened.store, &derivations, Signatures::Checked, &|_| {})?;
    Ok(opened.builder.realise(&missing)?)
}

impl BuildCommand {
    fn run(&self, stores: &StoreOptions) -> Result<()> {
        let (opened, evaluation) = stores.open_both()?;
        let targets = self.installables.resolve(&evaluation, &*opened.store)?;
        build(&targets, &evaluation, &opened)?;
        if !self.no_link && opened.store.directory().is_some() {
            for (index, target) in targets.iter().enumerate() {
                for (name, path) in target.paths() {
                    let mut link = self.out_link.clone().into_os_string();
                    if index > 0 {
                        link.push(format!("-{index}"));
                    }
                    if name != "out" {
                        link.push(format!("-{name}"));
                    }
                    opened.store.add_root(link.as_ref(), path)?;
                }
            }
        }
        if self.json {
            print(&Json::from_iter(targets.iter().map(Target::json)).to_string())?;
        }
        if self.print_out_paths {
            for (_, path) in targets.iter().flat_map(Target::paths) {
                print(&path.to_string())?;
            }
        }
        Ok(())
    }
}

impl EvalCommand {
    fn run(&self, stores: &StoreOptions) -> Result<()> {
        let (_, opened) = stores.open_both()?;
        let attribute = Installable::attribute(&self.installable)?;
        let function = self.apply.as_deref();
        let text = evaluate(&opened, &self.evaluation, |evaluation| {
            if self.raw {
                evaluation.text(&attribute, function)
            } else {
                evaluation.json(&attribute, function)
            }
        })?;
        if self.raw {
            return Ok(io::stdout().write_all(text.as_bytes())?);
        }
        print(&text)
    }
}

impl PathInfoCommand {
    fn run(&self, stores: &StoreOptions) -> Result<()> {
        let (opened, evaluation) = stores.open_both()?;
        let targets = self.installables.resolve(&evaluation, &*opened.store)?;
        let store = &*opened.store;
        let mut paths = BTreeSet::new();
        for target in &targets {
            if self.derivation {
                paths.insert(target.derivation(store)?);
            } else {
                paths.extend(target.paths().into_iter().map(|(_, path)| path.clone()));
            }
        }
        let infos: Vec<(StorePath, Option<PathInfo>)> = if self.recursive {
            let closure = store.closure(&paths)?;
            closure.into_iter().map(|info| (info.path.clone(), Some(info))).collect()
        } else {
            let info = |path: StorePath| Ok((path.clone(), store.info(&path)?));
            paths.into_iter().map(info).collect::<Result<_>>()?
        };
        if self.json { self.print_json(store, &infos) } else { self.print_table(store, infos) }
    }

    fn print_table(
        &self,
        store: &dyn Store,
        infos: Vec<(StorePath, Option<PathInfo>)>,
    ) -> Result<()> {
        let size = |size: u64| {
            if self.human_readable { with_unit(size) } else { format!("{size:>11}") }
        };
        let has_columns = self.size || self.closure_size || self.sigs;
        let widths = infos.iter().map(|(path, _)| path.to_string().len());
        let width = if has_columns { widths.max().unwrap_or_default() } else { 0 };
        for (path, info) in infos {
            let info = info.with_context(|| format!("path '{path}' is not valid"))?;
            let mut columns = vec![format!("{:<width$}", path.to_string())];
            if self.size {
                columns.push(size(info.nar_size));
            }
            if self.closure_size {
                columns.push(size(closure_size(store, &path)?));
            }
            if self.sigs {
                let mut signatures = Vec::new();
                if info.is_built_here {
                    signatures.push("ultimate".to_owned());
                }
                signatures.extend(info.content_address.map(|address| format!("ca:{address}")));
                signatures.extend(info.signatures.iter().map(ToString::to_string));
                columns.push(signatures.join(" "));
            }
            print(&columns.join("\t"))?;
        }
        Ok(())
    }

    fn print_json(&self, store: &dyn Store, infos: &[(StorePath, Option<PathInfo>)]) -> Result<()> {
        if self.json_format.is_none() {
            eprintln!(
                "warning: '--json' without '--json-format' is deprecated; it is that of '--json-format 1'"
            );
        }
        let version = self.json_format.unwrap_or(1);
        // The second version has no directory in its paths.
        let name = |path: &StorePath| {
            if version == 1 { path.to_string() } else { path.base_name().to_owned() }
        };
        let mut objects = serde_json::Map::new();
        for (path, info) in infos {
            let mut object = Json::Null;
            if let Some(info) = info {
                object = json!({
                    "ca": info.content_address.map(|address| address.to_string()),
                    "deriver": info.deriver.as_ref().map(name),
                    "narHash": info.nar_hash.encode(store::Encoding::Sri),
                    "narSize": info.nar_size,
                    "references": info.references.iter().map(name).collect::<Vec<_>>(),
                    "signatures": info.signatures.iter().map(ToString::to_string).collect::<Vec<_>>(),
                    "storeDir": STORE_DIR,
                    "ultimate": info.is_built_here,
                    "version": version,
                });
                if self.closure_size {
                    object["closureSize"] = closure_size(store, path)?.into();
                }
            }
            objects.insert(name(path), object);
        }
        let mut json = Json::from(objects);
        if version == 2 {
            json = json!({ "info": json, "storeDir": STORE_DIR, "version": version });
        }
        print(&json.to_string())
    }
}

impl CopyCommand {
    fn run(&self, stores: &StoreOptions) -> Result<()> {
        let (opened, evaluation) = stores.open_both()?;
        let open = |url: &Option<String>| match url {
            Some(url) => stores.open(url),
            None => Ok(opened.clone()),
        };
        let (from, to) = (open(&self.from)?, open(&self.to)?);
        let targets = self.installables.resolve(&evaluation, &*from.store)?;
        let paths = if self.derivation {
            let derivations = targets.iter().map(|target| target.derivation(&*from.store));
            let derivations = derivations.collect::<Result<_>>()?;
            let evaluated = evaluation.store.valid(&derivations)?;
            copy(&*evaluation.store, &*from.store, &evaluated, Signatures::Checked, &|_| {})?;
            derivations
        } else {
            build(&targets, &evaluation, &from)?;
            targets.iter().flat_map(Target::paths).map(|(_, path)| path.clone()).collect()
        };
        let signatures = if self.no_check_sigs { Signatures::Ignored } else { Signatures::Checked };
        copy(&*from.store, &*to.store, &paths, signatures, &stores.log())?;
        Ok(())
    }
}

fn show_settings(name: Option<&str>) -> Result<()> {
    let settings = Settings::load()?;
    let values = settings.values();
    if let Some(name) = name {
        let value = values.get(name).with_context(|| format!("could not find setting '{name}'"))?;
        return print(value);
    }
    values.iter().try_for_each(|(name, value)| print(&format!("{name} = {value}")))
}

/// The sum of the sizes of a path and all that it refers to.
fn closure_size(store: &dyn Store, path: &StorePath) -> Result<u64> {
    let closure = store.closure(&[path.clone()].into())?;
    Ok(closure.iter().map(|info| info.nar_size).sum())
}

/// The size with a unit so that the number is less than 1024.
fn with_unit(size: u64) -> String {
    #[expect(clippy::cast_precision_loss, reason = "one decimal place is printed")]
    let mut number = size as f64 / 1024.0;
    let mut units = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"].into_iter();
    let mut unit = units.next().unwrap_or_default();
    while number >= 1024.0
        && let Some(next) = units.next()
    {
        number /= 1024.0;
        unit = next;
    }
    format!("{number:>6.1} {unit}")
}

/// Prints a line, or returns an error if the output is closed.
fn print(line: &str) -> Result<()> {
    Ok(writeln!(io::stdout(), "{line}")?)
}
