//! Evaluating flakes.

use std::collections::{BTreeMap, BTreeSet};
use std::env::{self, consts};
use std::path::PathBuf;
use std::rc::Rc;

use anstream::eprintln;
use anyhow::{Context as _, Result, anyhow, bail};
use clap::Args;
use eval::{Arena, Data, Evaluator, Settings, Thunk};
use flake::{Flakes, LockOptions, LockedFlake, Reference};
use store::{DerivingPath, StorePath};

use crate::installable::{Attribute, OutputNames};
use crate::stores::Opened;

/// The options of an evaluation.
#[derive(Args, Debug, Default)]
pub(crate) struct EvaluationOptions {
    /// Let the evaluation read files, the environment and the time
    #[arg(long)]
    impure: bool,
    /// Lock an input to another flake, without writing the lock file
    #[arg(long, num_args = 2, value_names = ["INPUT", "FLAKE"])]
    override_input: Vec<String>,
    /// Do not write the lock file
    #[arg(long)]
    no_write_lock_file: bool,
}

/// An evaluation of flakes.
pub(crate) struct Evaluation<'e> {
    evaluator: Evaluator<'e>,
    flakes: Rc<Flakes>,
    /// The flakes so far.
    locked: BTreeMap<String, Thunk<'e>>,
    system: String,
    directory: PathBuf,
    writes_lock: bool,
    overrides: BTreeMap<Vec<String>, Reference>,
}

/// What an attribute of a flake stands for.
#[derive(Debug)]
pub(crate) enum Value {
    Path(StorePath),
    /// The outputs with these names of a derivation.
    Outputs(StorePath, OutputNames),
}

/// Evaluates something with `evaluate`, and adds the store objects that the evaluation makes to the store.
pub(crate) fn evaluate<T>(
    opened: &Opened,
    options: &EvaluationOptions,
    evaluate: impl FnOnce(&mut Evaluation<'_>) -> Result<T>,
) -> Result<T> {
    let cache = env::var_os("XDG_CACHE_HOME").map(PathBuf::from);
    let cache = cache.filter(|path| path.is_absolute());
    let cache = cache.or_else(|| Some(env::home_dir()?.join(".cache")));
    let cache = cache.context("there is no home directory")?.join("nix/flakes");
    let flakes = Flakes::new(opened.store.clone(), cache);
    let flakes = Rc::new(flakes.context("use `--eval-store auto`")?);
    let system = format!("{}-{}", consts::ARCH, consts::OS.replace("macos", "darwin"));
    let settings = Settings {
        system: system.clone(),
        store: Some(opened.store.clone()),
        builder: Some(opened.builder.clone()),
        is_pure: !options.impure,
        sources: Some(flakes.clone()),
        ..Settings::default()
    };
    let directory = env::current_dir()?;
    let overrides = options.override_input.as_chunks().0.iter().map(|[input, flake]| {
        let input = input.split('/').map(str::to_owned).collect();
        Ok((input, Reference::resolve(flake, &directory)?))
    });
    let arena = Arena::new();
    let mut evaluation = Evaluation {
        evaluator: Evaluator::new(&arena, settings)?,
        flakes,
        locked: BTreeMap::new(),
        system,
        overrides: overrides.collect::<Result<_>>()?,
        directory,
        writes_lock: !options.no_write_lock_file && options.override_input.is_empty(),
    };
    let result = evaluate(&mut evaluation);
    let result = result.and_then(|value| {
        evaluation.evaluator.write()?;
        Ok(value)
    });
    result.map_err(|error| evaluation.report(error))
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

    /// Locks a flake, and writes its lock file if it has changed.
    fn lock(&mut self, reference: &str, options: &LockOptions) -> Result<LockedFlake<'e>> {
        let reference = Reference::resolve(reference, &self.directory)?;
        let flake = self.flakes.get(&mut self.evaluator, &reference, options)?;
        let previous = flake.previous.clone().unwrap_or_default();
        if flake.lock.to_string() == previous.to_string() {
            return Ok(flake);
        }
        let changes = flake.lock.changes(&previous);
        let changes = changes.trim_end();
        if !self.writes_lock {
            eprintln!("warning: not writing modified lock file of flake '{reference}':\n{changes}");
            return Ok(flake);
        }
        if let Some(input) = flake.lock.uncommitted() {
            eprintln!(
                "warning: not writing lock file of flake '{reference}' because the input '{input}' has uncommitted changes"
            );
            return Ok(flake);
        }
        let path = reference.write_lock(&flake.lock)?;
        let verb = if flake.previous.is_some() { "updating" } else { "creating" };
        eprintln!("warning: {verb} lock file \"{}\":\n{changes}", path.display());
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
        self.lock(reference, &options).map(drop)
    }

    /// The value of an attribute.
    fn find(&mut self, attribute: &Attribute) -> Result<Thunk<'e>> {
        let flake = &attribute.reference;
        let outputs = if let Some(outputs) = self.locked.get(flake) {
            *outputs
        } else {
            let overrides = self.overrides.clone();
            let outputs =
                self.lock(flake, &LockOptions { overrides, ..LockOptions::default() })?.outputs;
            self.locked.insert(flake.clone(), outputs);
            outputs
        };
        let candidates = attribute.candidates(&self.system)?;
        for names in &candidates {
            if let Some(value) = self.evaluator.attribute(outputs, names)? {
                return Ok(value);
            }
        }
        let names: Vec<_> =
            candidates.iter().map(|names| format!("'{}'", names.join("."))).collect();
        bail!("flake '{flake}' has none of the attributes {}", names.join(", "))
    }

    /// What a store path, or a set that describes a derivation, stands for.
    pub(crate) fn value(&mut self, attribute: &Attribute, outputs: OutputNames) -> Result<Value> {
        let value = self.find(attribute)?;
        let kind = self.evaluator.attribute(value, &["type"])?;
        let is_derivation = match kind {
            Some(kind) => {
                matches!(self.evaluator.data(kind)?, Data::String(kind) if kind == "derivation")
            }
            None => false,
        };
        if is_derivation {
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
        let value = self.find(attribute)?;
        let Some(function) = function else { return Ok(value) };
        let function = self.evaluator.expression(function, &self.directory)?;
        Ok(self.evaluator.call_later(function, value))
    }

    /// The value of an attribute, or what `function` returns for it, as JSON.
    pub(crate) fn json(&mut self, attribute: &Attribute, function: Option<&str>) -> Result<String> {
        let value = self.apply(attribute, function)?;
        Ok(self.evaluator.json(value)?)
    }

    /// The string that is the value of an attribute, or that `function` returns for it.
    pub(crate) fn text(&mut self, attribute: &Attribute, function: Option<&str>) -> Result<String> {
        let value = self.apply(attribute, function)?;
        match self.evaluator.data(value)? {
            Data::String(text) => Ok(text),
            _ => bail!("the value is not a string"),
        }
    }
}
