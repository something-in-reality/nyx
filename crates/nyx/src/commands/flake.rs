//! Flakes: their inputs and their outputs.

use std::collections::BTreeSet;
use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ::flake::{LockedFlake, Reference, SourceTree};
use ::store::{Encoding, StorePath};
use anstream::eprintln;
use anstyle::Style;
use anyhow::{Context as _, Result, bail};
use clap::{Args, Subcommand};
use eval::{Data, Thunk};
use jiff::tz::TimeZone;
use serde_json::{Map, Value as Json, json};

use super::{Target, build, print};
use crate::evaluation::{Evaluation, EvaluationOptions, FlakeOptions, evaluate};
use crate::options::Options;

#[derive(Debug, Subcommand)]
pub(super) enum Flake {
    /// Lock inputs to their current sources
    Update {
        /// The inputs, or all if there are none
        inputs: Vec<String>,
        /// The flake
        #[arg(long, default_value = ".")]
        flake: String,
    },
    /// Lock the inputs that the lock file does not have
    Lock(OneFlake),
    /// Evaluate the outputs, and build the checks for this machine
    Check {
        #[command(flatten)]
        flake: OneFlake,
        /// Only evaluate
        #[arg(long)]
        no_build: bool,
        /// Evaluate the outputs for all systems
        #[arg(long)]
        all_systems: bool,
    },
    /// Print the outputs
    Show {
        #[command(flatten)]
        flake: OneFlake,
        /// Print them as JSON
        #[arg(long)]
        json: bool,
        /// Evaluate the outputs for all systems
        #[arg(long)]
        all_systems: bool,
    },
    /// Print where the source and the inputs are from
    #[command(alias = "info")]
    Metadata {
        #[command(flatten)]
        flake: OneFlake,
        /// Print all as JSON
        #[arg(long)]
        json: bool,
    },
    /// Copy the source and those of all inputs to the store
    Archive {
        #[command(flatten)]
        flake: OneFlake,
        /// Print the store paths as JSON
        #[arg(long)]
        json: bool,
    },
    /// Copy a source to the store
    Prefetch {
        /// The reference of the source, which need not be a flake
        reference: String,
        /// Print the store path and the hash as JSON
        #[arg(long)]
        json: bool,
        /// Create a link to the source
        #[arg(long, short, value_name = "PATH")]
        out_link: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
pub(super) struct OneFlake {
    /// The flake
    #[arg(default_value = ".")]
    flake: String,
    #[command(flatten)]
    options: FlakeOptions,
}

impl Flake {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let mut configuration = options.configuration()?;
        // What a lock file gets is new.
        if let Self::Update { .. } | Self::Lock(_) = self {
            configuration.settings.tarball_ttl = Duration::ZERO;
        }
        let (opened, evaluated) = options.open_both()?;
        let with = |flake: &OneFlake, run: &mut dyn FnMut(&mut Evaluation<'_>) -> Result<()>| {
            evaluate(&evaluated, &configuration, &(&flake.options).into(), run)
        };
        match self {
            Self::Update { inputs, flake } => {
                evaluate(&evaluated, &configuration, &EvaluationOptions::default(), |evaluation| {
                    evaluation.update(flake, inputs)
                })
            }
            Self::Lock(flake) => with(flake, &mut |evaluation| evaluation.complete(&flake.flake)),
            Self::Metadata { flake, json } => with(flake, &mut |evaluation| {
                let locked = evaluation.flake(&flake.flake)?;
                let description = evaluation.description(&locked)?;
                let reference = Reference::resolve(&flake.flake, &env::current_dir()?)?;
                if *json {
                    print(&metadata(&locked, &reference, description).to_string())
                } else {
                    print(&describe(&locked, description))
                }
            }),
            Self::Archive { flake, json } => with(flake, &mut |evaluation| {
                let locked = evaluation.flake(&flake.flake)?;
                let sources = evaluation.flakes.sources(&locked)?;
                if *json { print(&paths(&sources).to_string()) } else { Ok(()) }
            }),
            Self::Prefetch { reference, json, out_link } => {
                let options = EvaluationOptions::default();
                let original = Reference::resolve(reference, &env::current_dir()?)?;
                let (path, locked) =
                    evaluate(&evaluated, &configuration, &options, |evaluation| {
                        Ok(evaluation.flakes.fetch(&original)?)
                    })?;
                if let Some(link) = out_link {
                    evaluated.store.add_root(link, &path)?;
                }
                let info = evaluated.store.info(&path)?.context("the source was deleted")?;
                let hash = info.nar_hash.encode(Encoding::Sri);
                if *json {
                    let mut locked = serde_json::to_value(&locked)?;
                    if let Some(locked) = locked.as_object_mut() {
                        locked.remove("__final");
                        // It is `hash`.
                        locked.remove("narHash");
                    }
                    return print(
                        &json!({
                            "hash": hash,
                            "locked": locked,
                            "original": original,
                            "storePath": path.to_string(),
                        })
                        .to_string(),
                    );
                }
                eprintln!("Downloaded '{locked}' to '{path}' (hash '{hash}').");
                Ok(())
            }
            Self::Show { flake, json, all_systems } => with(flake, &mut |evaluation| {
                let locked = evaluation.flake(&flake.flake)?;
                let outputs = evaluation.outputs(locked.outputs, *all_systems)?;
                if *json {
                    return print(&outputs.json().to_string());
                }
                print(&bold(&locked.locked.to_string()))?;
                outputs.print("")
            }),
            Self::Check { flake, no_build, all_systems } => {
                let mut checks = BTreeSet::new();
                with(flake, &mut |evaluation| {
                    let locked = evaluation.flake(&flake.flake)?;
                    let outputs = evaluation.outputs(locked.outputs, *all_systems)?;
                    evaluation.check(&outputs, &mut Vec::new(), &mut checks)
                })?;
                if !*no_build {
                    eprintln!("running {} flake checks...", checks.len());
                    let target = |path| {
                        let names = crate::installable::OutputNames::All;
                        Target::outputs(&*evaluated.store, path, names)
                    };
                    let targets: Vec<_> = checks.into_iter().map(target).collect::<Result<_>>()?;
                    build(&targets, &evaluated, &opened)?;
                }
                eprintln!("all checks passed!");
                Ok(())
            }
        }
    }
}

fn bold(text: &str) -> String {
    let style = Style::new().bold();
    format!("{style}{text}{style:#}")
}

fn metadata(flake: &LockedFlake<'_>, original: &Reference, description: Option<String>) -> Json {
    let mut metadata = json!({
        "locked": flake.locked,
        "locks": flake.lock,
        "original": original,
        "originalUrl": original.to_string(),
        "path": flake.path.to_string(),
        "resolved": flake.resolved,
        "resolvedUrl": flake.resolved.to_string(),
        "url": flake.locked.to_string(),
    });
    if let Some(description) = description {
        metadata["description"] = description.into();
    }
    for (name, attribute) in [
        ("revision", "rev"),
        ("dirtyRevision", "dirtyRev"),
        ("revCount", "revCount"),
        ("lastModified", "lastModified"),
    ] {
        if let Some(value) = metadata["locked"].get(attribute).cloned() {
            metadata[name] = value;
        }
    }
    metadata
}

fn describe(flake: &LockedFlake<'_>, description: Option<String>) -> String {
    let locked = serde_json::to_value(&flake.locked).unwrap_or_default();
    let text = |name: &str| locked.get(name).map(|value| value.to_string().replace('"', ""));
    let lines = [
        ("Resolved URL:", Some(flake.resolved.to_string())),
        ("Locked URL:", Some(flake.locked.to_string())),
        ("Description:", description),
        ("Path:", Some(flake.path.to_string())),
        ("Revision:", text("rev").or_else(|| text("dirtyRev"))),
        ("Revisions:", text("revCount")),
        (
            "Last modified:",
            flake
                .locked
                .time()
                .map(|time| time.to_zoned(TimeZone::system()).strftime("%F %T").to_string()),
        ),
    ];
    let line = |(name, value): (&str, Option<String>)| {
        let value = value?;
        Some(format!("{}{:width$}{value}", bold(name), "", width = 15 - name.len().min(14)))
    };
    let mut lines: Vec<_> = lines.into_iter().filter_map(line).collect();
    let inputs = flake.lock.tree();
    if !inputs.is_empty() {
        lines.push(bold("Inputs:"));
    }
    lines.extend(
        inputs.into_iter().map(|(branch, name, source)| format!("{branch}{}{source}", bold(&name))),
    );
    lines.join("\n")
}

fn paths(sources: &SourceTree) -> Json {
    let inputs = sources.inputs.iter().map(|(name, tree)| (name.clone(), paths(tree)));
    let mut json = json!({ "inputs": inputs.collect::<Map<_, _>>() });
    if let Some(path) = &sources.path {
        json["path"] = path.to_string().into();
    }
    json
}

/// The outputs of a flake.
#[derive(Debug)]
enum Outputs<'e> {
    Set(Vec<(String, Outputs<'e>)>),
    One(Kind, Thunk<'e>),
    /// Those for another system.
    Omitted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Derivation {
        name: String,
        description: String,
        of: &'static str,
    },
    App {
        description: Option<String>,
    },
    Configuration,
    Module,
    Overlay,
    Template {
        description: String,
    },
    /// Packages of a large set, which are not evaluated.
    Legacy,
    Unknown,
}

impl<'e> Evaluation<'e> {
    fn description(&mut self, flake: &LockedFlake<'e>) -> Result<Option<String>> {
        let Some(directory) = self.string(flake.outputs, &["outPath"])? else { return Ok(None) };
        let contents = self.evaluator.file(&Path::new(&directory).join("flake.nix"))?;
        self.string(contents, &["description"])
    }

    /// The attributes of a set, or an error with the name of the output that should be one.
    fn set(&mut self, name: &str, value: Thunk<'e>) -> Result<Vec<(String, Thunk<'e>)>> {
        match self.evaluator.data(value)? {
            Data::Attributes(attributes) => Ok(attributes),
            _ => bail!("the output '{name}' is not a set"),
        }
    }

    fn outputs(&mut self, value: Thunk<'e>, all_systems: bool) -> Result<Outputs<'e>> {
        // `getFlake` adds these to the outputs, of which one has their names.
        let Some(value) = self.evaluator.attribute(value, &["outputs"])? else {
            bail!("the flake has no outputs");
        };
        let mut outputs = Vec::new();
        for (name, value) in self.set("outputs", value)? {
            let output = match &*name {
                "packages" | "checks" | "devShells" | "apps" | "formatter" | "legacyPackages"
                | "defaultPackage" | "devShell" | "defaultApp" => {
                    let mut systems = Vec::new();
                    for (system, value) in self.set(&name, value)? {
                        let place = format!("{name}.{system}");
                        let output = if system != self.system && !all_systems {
                            self.omit(&name, &place, value)?
                        } else {
                            self.of_system(&name, &place, value)?
                        };
                        if !matches!(&output, Outputs::Set(set) if set.is_empty()) {
                            systems.push((system, output));
                        }
                    }
                    Outputs::Set(systems)
                }
                "nixosConfigurations" => self.each(&name, value, |_, _| Ok(Kind::Configuration))?,
                "nixosModules" => self.each(&name, value, |_, _| Ok(Kind::Module))?,
                "overlays" => self.each(&name, value, |_, _| Ok(Kind::Overlay))?,
                "templates" => self.each(&name, value, |evaluation, value| {
                    let description = evaluation.string(value, &["description"])?;
                    Ok(Kind::Template { description: description.unwrap_or_default() })
                })?,
                "nixosModule" => Outputs::One(Kind::Module, value),
                "overlay" => Outputs::One(Kind::Overlay, value),
                _ => Outputs::One(Kind::Unknown, value),
            };
            outputs.push((name, output));
        }
        // A set without outputs is not shown.
        outputs.retain(|(_, output)| !matches!(output, Outputs::Set(set) if set.is_empty()));
        Ok(Outputs::Set(outputs))
    }

    fn each(
        &mut self,
        name: &str,
        value: Thunk<'e>,
        kind: impl Fn(&mut Self, Thunk<'e>) -> Result<Kind>,
    ) -> Result<Outputs<'e>> {
        let mut outputs = Vec::new();
        for (name, value) in self.set(name, value)? {
            outputs.push((name, Outputs::One(kind(self, value)?, value)));
        }
        Ok(Outputs::Set(outputs))
    }

    /// The names of the outputs for another system.
    fn omit(&mut self, name: &str, place: &str, value: Thunk<'e>) -> Result<Outputs<'e>> {
        if matches!(name, "apps" | "defaultApp") {
            return self.of_system(name, place, value);
        }
        if !matches!(name, "packages" | "checks" | "devShells") {
            return Ok(Outputs::Omitted);
        }
        let outputs = self.set(place, value)?;
        Ok(Outputs::Set(outputs.into_iter().map(|(name, _)| (name, Outputs::Omitted)).collect()))
    }

    fn of_system(&mut self, name: &str, place: &str, value: Thunk<'e>) -> Result<Outputs<'e>> {
        let of = match name {
            "checks" => "derivation",
            "devShells" | "devShell" => "development environment",
            _ => "package",
        };
        Ok(match name {
            "packages" | "checks" | "devShells" => {
                self.each(place, value, |evaluation, value| evaluation.derivation(value, of))?
            }
            "apps" => self.each(place, value, Self::app)?,
            "defaultApp" => Outputs::One(self.app(value)?, value),
            "legacyPackages" => Outputs::One(Kind::Legacy, value),
            _ => Outputs::One(self.derivation(value, of)?, value),
        })
    }

    fn derivation(&mut self, value: Thunk<'e>, of: &'static str) -> Result<Kind> {
        if self.kind(value)?.as_deref() != Some("derivation") {
            return Ok(Kind::Unknown);
        }
        let name = self.string(value, &["name"])?.unwrap_or_default();
        let description = self.string(value, &["meta", "description"])?.unwrap_or_default();
        Ok(Kind::Derivation { name, description, of })
    }

    fn app(&mut self, value: Thunk<'e>) -> Result<Kind> {
        let description = self.string(value, &["meta", "description"])?;
        Ok(Kind::App { description })
    }

    /// Evaluates the outputs, and adds the derivations of the checks to `checks`.
    fn check(
        &mut self,
        outputs: &Outputs<'e>,
        names: &mut Vec<String>,
        checks: &mut BTreeSet<StorePath>,
    ) -> Result<()> {
        let (kind, value) = match outputs {
            Outputs::Omitted => return Ok(()),
            Outputs::Set(outputs) => {
                for (name, outputs) in outputs {
                    if names.is_empty() {
                        eprintln!("checking flake output '{name}'...");
                    }
                    names.push(name.clone());
                    self.check(outputs, names, checks)?;
                    names.pop();
                }
                return Ok(());
            }
            Outputs::One(kind, value) => (kind, *value),
        };
        let place = names.join(".");
        let result = match kind {
            Kind::Derivation { .. } => {
                eprintln!("checking derivation {place}...");
                self.evaluator.derivation_path(value).map(|path| {
                    eprintln!("derivation evaluated to {path}");
                    if names[0] == "checks" && names[1] == self.system {
                        checks.insert(path);
                    }
                })
            }
            Kind::Configuration => {
                eprintln!("checking the configuration '{place}'...");
                let path = ["config", "system", "build", "toplevel"];
                let system = self.evaluator.attribute(value, &path)?;
                let system = system.with_context(|| format!("'{place}' is no configuration"))?;
                self.evaluator.derivation_path(system).map(drop)
            }
            Kind::App { .. } => {
                let program = self.evaluator.attribute(value, &["program"])?;
                let program =
                    program.with_context(|| format!("the app '{place}' has no program"))?;
                self.evaluator.text(program).map(drop)
            }
            Kind::Unknown if names[0] == names[names.len() - 1] => {
                if names[0] != "lib" {
                    eprintln!("warning: unknown flake output '{place}'");
                }
                return Ok(());
            }
            Kind::Unknown => bail!("the flake output '{place}' is not a derivation"),
            Kind::Module | Kind::Overlay | Kind::Template { .. } => {
                self.evaluator.data(value).map(drop)
            }
            Kind::Legacy => return Ok(()),
        };
        // The text has the positions, which only the evaluator knows.
        result.map_err(|error| {
            let report = self.evaluator.report(&error);
            let report = report.strip_prefix("error: ").unwrap_or(&report);
            anyhow::anyhow!("while checking '{place}': {report}")
        })
    }
}

impl Outputs<'_> {
    fn json(&self) -> Json {
        match self {
            Self::Set(outputs) => outputs
                .iter()
                .map(|(name, output)| (name.clone(), output.json()))
                .collect::<Map<_, _>>()
                .into(),
            Self::Omitted | Self::One(Kind::Legacy, _) => json!({}),
            Self::One(kind, _) => match kind {
                Kind::Derivation { name, description, .. } => {
                    json!({ "description": description, "name": name, "type": "derivation" })
                }
                Kind::App { description: None } => json!({ "type": "app" }),
                Kind::App { description } => json!({ "description": description, "type": "app" }),
                Kind::Template { description } => {
                    json!({ "description": description, "type": "template" })
                }
                Kind::Configuration => json!({ "type": "nixos-configuration" }),
                Kind::Module => json!({ "type": "nixos-module" }),
                Kind::Overlay => json!({ "type": "nixpkgs-overlay" }),
                Kind::Legacy | Kind::Unknown => json!({ "type": "unknown" }),
            },
        }
    }

    fn print(&self, prefix: &str) -> Result<()> {
        let Self::Set(outputs) = self else { return Ok(()) };
        for (index, (name, output)) in outputs.iter().enumerate() {
            let is_last = index + 1 == outputs.len();
            let text = match output {
                Self::Set(_) => String::new(),
                Self::Omitted => " omitted (use '--all-systems' to show)".to_owned(),
                Self::One(kind, _) => match kind {
                    Kind::Derivation { name, of, .. } => format!(": {of} '{name}'"),
                    Kind::App { description: None } => ": app".to_owned(),
                    Kind::App { description: Some(description) } => format!(": app: {description}"),
                    Kind::Template { description } => format!(": template: {description}"),
                    Kind::Configuration => ": configuration of a system".to_owned(),
                    Kind::Module => ": module of a system".to_owned(),
                    Kind::Overlay => ": Nixpkgs overlay".to_owned(),
                    Kind::Legacy => " omitted".to_owned(),
                    Kind::Unknown => ": unknown".to_owned(),
                },
            };
            let branch = if is_last { "└───" } else { "├───" };
            print(&format!("{prefix}{branch}{}{text}", bold(name)))?;
            output.print(&format!("{prefix}{}", if is_last { "    " } else { "│   " }))?;
        }
        Ok(())
    }
}
