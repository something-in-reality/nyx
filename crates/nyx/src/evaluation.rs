//! Evaluating flakes, files and expressions.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anstream::eprintln;
use anyhow::{Context as _, Result, anyhow, bail};
use clap::Args;
use eval::{Arena, Data, Evaluator, Settings, Thunk};
use flake::{Flakes, LockOptions, LockedFlake, Reference, Registry};
use store::{DerivingPath, Manage, StorePath};

use crate::installable::{Attribute, OutputNames, Purpose};
use crate::stores::Context;

/// The options of an evaluation.
#[derive(Args, Clone, Debug, Default)]
pub(crate) struct EvaluationOptions {
    #[command(flatten)]
    flake: FlakeOptions,
    /// Use the attributes of this expression in place of those of a flake
    #[arg(long, value_name = "EXPRESSION", conflicts_with = "file", group = "expression")]
    expr: Option<String>,
    /// Use the attributes of the expression in this file, with the option `--impure`
    #[arg(long, short, value_name = "FILE", group = "expression")]
    file: Option<PathBuf>,
    /// Pass an expression to a function in the place of a set of attributes
    #[arg(long, num_args = 2, value_names = ["NAME", "EXPRESSION"], requires = "expression")]
    arg: Vec<String>,
    /// Pass a string to a function in the place of a set of attributes
    #[arg(long, num_args = 2, value_names = ["NAME", "STRING"], requires = "expression")]
    argstr: Vec<String>,
}

/// The options of the evaluation of a flake.
#[derive(Args, Clone, Debug, Default)]
pub(crate) struct FlakeOptions {
    /// Let the evaluation read files, the environment and the time
    #[arg(long)]
    impure: bool,
    /// Lock an input to another flake, without writing the lock file
    #[arg(long, num_args = 2, value_names = ["INPUT", "FLAKE"])]
    override_input: Vec<String>,
    /// Let the names of the inputs of this flake stand for them, as those of the registry do
    #[arg(long, value_name = "FLAKE")]
    inputs_from: Option<String>,
    /// Do not write the lock file
    #[arg(long)]
    no_write_lock_file: bool,
}

/// An evaluation of flakes.
pub(crate) struct Evaluation<'e> {
    pub(crate) evaluator: Evaluator<'e>,
    pub(crate) flakes: Rc<Flakes>,
    /// The value of `--expr` or `--file`, and what it returns for the arguments, if it is a function.
    expression: Option<[Thunk<'e>; 2]>,
    /// The flakes so far.
    locked: BTreeMap<String, Rc<LockedFlake<'e>>>,
    pub(crate) system: String,
    /// The store that has the derivations once the evaluation has ended.
    pub(crate) store: Arc<dyn Manage>,
    directory: PathBuf,
    writes_lock: bool,
    warns_dirty: bool,
    overrides: BTreeMap<Vec<String>, Reference>,
}

/// What an attribute of a flake stands for.
#[derive(Debug)]
pub(crate) enum Value {
    Path(StorePath),
    /// The outputs with these names of a derivation.
    Outputs(StorePath, OutputNames),
}

/// The registry of this machine.
fn registry() -> Result<Registry> {
    let directory = env::var_os("NIX_CONF_DIR").map_or("/etc/nix".into(), PathBuf::from);
    Ok(Registry::read(&directory.join("registry.json"))?)
}

/// The entries of `NIX_PATH`. The path of an entry with a flake is that of its source, if it is on this machine.
fn search_path(registry: &Registry) -> Vec<(String, String)> {
    let variable = env::var("NIX_PATH").unwrap_or_default();
    // The colon after `flake` separates no entries.
    let variable = variable.replace("flake:", "flake\0");
    let entry = |entry: &str| {
        let (prefix, path) = entry.split_once('=').unwrap_or(("", entry));
        let path = match path.strip_prefix("flake\0") {
            Some(name) => {
                let source = registry.resolve(&Reference::parse(name).ok()?).ok()?;
                source.path()?.to_owned()
            }
            None => path.to_owned(),
        };
        Some((prefix.to_owned(), path))
    };
    variable.split(':').filter(|text| !text.is_empty()).filter_map(entry).collect()
}

impl Context {
    /// Evaluates something with `evaluate`, and adds the store objects that the evaluation makes to its store.
    pub(crate) fn evaluate<T>(
        &self,
        options: &EvaluationOptions,
        evaluate: impl FnOnce(&mut Evaluation<'_>) -> Result<T>,
    ) -> Result<T> {
        let Self { configuration, evaluation: opened, .. } = self;
        let cache = flake::cache_directory().context("there is no home directory")?;
        let flakes = Flakes::new(opened.store.clone(), cache);
        let registry = registry()?;
        let is_pure = !options.flake.impure && options.file.is_none();
        let search_path = if is_pure { Vec::new() } else { search_path(&registry) };
        let flakes = flakes.context("use `--eval-store auto`")?.with_registry(registry);
        let flakes = flakes.with_builder(opened.builder.clone());
        let settings = &configuration.settings;
        let flakes = flakes.with_tokens(settings.access_tokens.clone());
        let flakes = flakes.with_max_age(settings.tarball_ttl);
        let flakes = Rc::new(if configuration.is_offline { flakes.offline() } else { flakes });
        let system = settings.system.clone();
        let evaluator_settings = Settings {
            system: system.clone(),
            search_path,
            store: Some(opened.store.clone()),
            builder: Some(opened.builder.clone()),
            is_pure,
            sources: Some(flakes.clone()),
        };
        let directory = env::current_dir()?;
        let overrides = options.flake.override_input.as_chunks().0.iter().map(|[input, flake]| {
            let input = input.split('/').map(str::to_owned).collect();
            Ok((input, Reference::resolve(flake, &directory)?))
        });
        let arena = Arena::new();
        let mut evaluation = Evaluation {
            evaluator: Evaluator::new(&arena, evaluator_settings)?,
            flakes,
            expression: None,
            locked: BTreeMap::new(),
            system,
            store: opened.store.clone(),
            overrides: overrides.collect::<Result<_>>()?,
            directory,
            writes_lock: !options.flake.no_write_lock_file,
            warns_dirty: settings.warn_dirty,
        };
        let result = evaluation.prepare(options).and_then(|()| evaluate(&mut evaluation));
        let result = result.and_then(|value| {
            evaluation.evaluator.write()?;
            Ok(value)
        });
        result.map_err(|error| evaluation.report(error))
    }
}

impl EvaluationOptions {
    /// Whether attributes are those of an expression and not of a flake.
    pub(crate) const fn has_expression(&self) -> bool {
        self.expr.is_some() || self.file.is_some()
    }
}

impl From<&FlakeOptions> for EvaluationOptions {
    fn from(flake: &FlakeOptions) -> Self {
        Self { flake: flake.clone(), ..Self::default() }
    }
}

impl<'e> Evaluation<'e> {
    /// The error with the positions in the sources, if it is one of the evaluation.
    fn report(&self, error: anyhow::Error) -> anyhow::Error {
        let evaluation = match error.downcast_ref() {
            Some(flake::Error::Eval(error)) => Some(error),
            _ => error.downcast_ref(),
        };
        match evaluation.map(|error| self.evaluator.report(error)) {
            Some(report) => anyhow!("{}", report.strip_prefix("error: ").unwrap_or(&report)),
            None => error,
        }
    }

    /// Evaluates what the options have beside the attributes.
    fn prepare(&mut self, options: &EvaluationOptions) -> Result<()> {
        if let Some(flake) = &options.flake.inputs_from {
            let flake = self.flake(flake)?;
            self.flakes.add_inputs(&flake.lock);
        }
        let expression = match (&options.expr, &options.file) {
            (Some(text), _) => self.evaluator.expression(text, &self.directory)?,
            (None, Some(path)) => self.evaluator.file(&self.directory.join(path))?,
            (None, None) => return Ok(()),
        };
        let mut arguments = Vec::new();
        for [name, text] in options.arg.as_chunks().0 {
            arguments.push((name.clone(), self.evaluator.expression(text, &self.directory)?));
        }
        for [name, text] in options.argstr.as_chunks().0 {
            arguments.push((name.clone(), self.evaluator.thunk(Data::String(text.clone()))));
        }
        self.expression = Some([expression, self.evaluator.call_with(expression, &arguments)?]);
        Ok(())
    }

    /// The flake that `reference` leads to, which is locked once.
    pub(crate) fn flake(&mut self, reference: &str) -> Result<Rc<LockedFlake<'e>>> {
        if let Some(flake) = self.locked.get(reference) {
            return Ok(flake.clone());
        }
        // The inputs in place of others are for this evaluation only.
        let writes_lock = self.writes_lock && self.overrides.is_empty();
        let flake = Rc::new(self.lock(reference, &self.lock_options(), writes_lock)?);
        self.locked.insert(reference.to_owned(), flake.clone());
        Ok(flake)
    }

    fn lock_options(&self) -> LockOptions {
        LockOptions { overrides: self.overrides.clone(), ..LockOptions::default() }
    }

    /// Locks the inputs of a flake that its lock file does not have, or for which there are others.
    pub(crate) fn complete(&mut self, reference: &str) -> Result<()> {
        self.lock(reference, &self.lock_options(), self.writes_lock).map(drop)
    }

    /// Locks a flake, and writes its lock file if it has changed and `writes_lock` says so.
    fn lock(
        &mut self,
        reference: &str,
        options: &LockOptions,
        writes_lock: bool,
    ) -> Result<LockedFlake<'e>> {
        let reference = Reference::resolve(reference, &self.directory)?;
        let evaluator = &mut self.evaluator;
        let flake = if writes_lock {
            let log = |change: &str| eprintln!("warning: {change}");
            self.flakes.lock(evaluator, &reference, options, &log)?
        } else {
            let flake = self.flakes.get(evaluator, &reference, options)?;
            let previous = flake.previous.clone().unwrap_or_default();
            if flake.lock.to_string() != previous.to_string() {
                let changes = flake.lock.changes(&previous);
                let changes = changes.trim_end();
                eprintln!(
                    "warning: not writing modified lock file of flake '{reference}':\n{changes}"
                );
            }
            flake
        };
        if self.warns_dirty && flake.locked.is_dirty() {
            eprintln!("warning: the git repository of '{reference}' has uncommitted changes");
        }
        Ok(flake)
    }

    /// Locks `inputs` of a flake again, or all of them if there are none.
    pub(crate) fn update(&mut self, reference: &str, inputs: &[String]) -> Result<()> {
        let updates = inputs.iter().map(|input| input.split('/').map(str::to_owned).collect());
        let options = LockOptions {
            update_all: inputs.is_empty(),
            updates: updates.collect::<BTreeSet<_>>(),
            ..LockOptions::default()
        };
        self.lock(reference, &options, self.writes_lock).map(drop)
    }

    /// The value of an attribute, with the names that lead to it.
    pub(crate) fn find(
        &mut self,
        attribute: &Attribute,
        purpose: Purpose,
    ) -> Result<(Vec<String>, Thunk<'e>)> {
        let root = match (&attribute.flake, self.expression) {
            (Some(flake), _) => self.flake(flake)?.outputs,
            (None, Some([_, expression])) => expression,
            (None, None) => bail!("there is no expression"),
        };
        let candidates = attribute.candidates(&self.system, purpose)?;
        for names in &candidates {
            if let Some(value) = self.evaluator.attribute(root, names)? {
                return Ok((names.clone(), value));
            }
        }
        let names: Vec<_> =
            candidates.iter().map(|names| format!("'{}'", names.join("."))).collect();
        match &attribute.flake {
            Some(flake) => bail!("flake '{flake}' does not provide attribute {}", names.join(", ")),
            None => bail!("the expression does not have the attribute {}", names.join(", ")),
        }
    }

    /// What a store path, or a set that describes a derivation, stands for.
    pub(crate) fn value(
        &mut self,
        attribute: &Attribute,
        purpose: Purpose,
        outputs: OutputNames,
    ) -> Result<Value> {
        let (_, value) = self.find(attribute, purpose)?;
        self.value_of(attribute, value, outputs)
    }

    fn value_of(
        &mut self,
        attribute: &Attribute,
        value: Thunk<'e>,
        outputs: OutputNames,
    ) -> Result<Value> {
        if self.kind(value)?.as_deref() == Some("derivation") {
            let derivation = self.evaluator.derivation_path(value)?;
            let outputs = match outputs {
                OutputNames::Default => OutputNames::Named(self.default_outputs(value)?),
                outputs => outputs,
            };
            return Ok(Value::Outputs(derivation, outputs));
        }
        if outputs != OutputNames::Default {
            bail!("'{}' is not a derivation", attribute.name);
        }
        Ok(match self.evaluator.deriving_path(value)? {
            DerivingPath::Constant(path) => Value::Path(path),
            DerivingPath::Output { derivation, output } => {
                Value::Outputs(derivation, OutputNames::Named([output].into()))
            }
        })
    }

    /// The attribute `type` of a set.
    pub(crate) fn kind(&mut self, value: Thunk<'e>) -> Result<Option<String>> {
        self.string(value, &["type"])
    }

    /// The string at `path` in a set, or `None` if there is none.
    pub(crate) fn string(&mut self, value: Thunk<'e>, path: &[&str]) -> Result<Option<String>> {
        let Some(value) = self.evaluator.attribute(value, path)? else { return Ok(None) };
        Ok(match self.evaluator.data(value)? {
            Data::String(text) => Some(text),
            _ => None,
        })
    }

    /// The outputs of a derivation that stand for it: the one that was selected, those in `meta.outputsToInstall`, or
    /// `out`.
    fn default_outputs(&mut self, derivation: Thunk<'e>) -> Result<BTreeSet<String>> {
        let mut read = |path: &[&str]| -> Result<_> {
            let value = self.evaluator.attribute(derivation, path)?;
            Ok(value.map(|value| self.evaluator.data(value)).transpose()?)
        };
        if let Some(Data::Bool(true)) = read(&["outputSpecified"])?
            && let Some(Data::String(name)) = read(&["outputName"])?
        {
            return Ok([name].into());
        }
        let Some(Data::List(names)) = read(&["meta", "outputsToInstall"])? else {
            return Ok(["out".to_owned()].into());
        };
        let names = names.into_iter().map(|name| match self.evaluator.data(name)? {
            Data::String(name) => Ok(name),
            _ => bail!("'meta.outputsToInstall' has an element that is not a string"),
        });
        names.collect()
    }

    /// The attribute, or what `function` returns for it.
    fn apply(&mut self, attribute: &Attribute, function: Option<&str>) -> Result<Thunk<'e>> {
        let value = match (attribute, self.expression) {
            (Attribute { flake: None, name }, Some([expression, _])) if name.is_empty() => {
                expression
            }
            _ => self.find(attribute, Purpose::Package)?.1,
        };
        let Some(function) = function else { return Ok(value) };
        let function = self.evaluator.expression(function, &self.directory)?;
        Ok(self.evaluator.call_later(function, value))
    }

    /// The value of an attribute, or what `function` returns for it, as text.
    pub(crate) fn print(
        &mut self,
        attribute: &Attribute,
        function: Option<&str>,
        format: Format,
    ) -> Result<String> {
        let value = self.apply(attribute, function)?;
        Ok(match format {
            Format::Nix => self.evaluator.show(value)?,
            Format::Json => self.evaluator.json(value)?,
            Format::Raw => self.evaluator.text(value)?.0,
        })
    }
}

/// How a value is printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    /// In the syntax of the language.
    Nix,
    Json,
    /// A string as it is.
    Raw,
}
