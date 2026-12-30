//! Evaluates a flake or an expression, or prints the lock file of a flake.
//!
//! - `flake <root> <cache> lock <reference> [--all] [--update <input>] [--override <input> <reference>]`
//! - `flake <root> <cache> eval <reference> <attribute path> [--drv]`
//! - `flake <root> <cache> expr <expression> [--pure]`
//!
//! Sources are fetched to the store in the directory `<root>`. The store of the machine is read as well.

use eval::{Arena, Evaluator, Settings};
use flake::{Flakes, LockOptions, Reference};
use std::{error::Error, process::ExitCode, rc::Rc};
use store::Store;

fn main() -> ExitCode {
    let arena = Arena::new();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [root, cache, command, subject, rest @ ..] = &arguments[..] else {
        eprintln!("expected: <root> <cache> <command> <subject>");
        return ExitCode::FAILURE;
    };
    let store = Rc::new(Store::open(root).expect("a writable store"));
    let machine = Rc::new(Store::open_read_only("/").expect("the store of the machine"));
    let flakes = Rc::new(Flakes::new(store.clone(), vec![machine.clone()], cache.into()));
    let has = |flag: &str| rest.iter().any(|argument| argument == flag);
    let system =
        format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS.replace("macos", "darwin"));
    let settings = Settings {
        system,
        is_pure: command == "eval" || has("--pure"),
        stores: vec![store, machine],
        sources: Some(flakes.clone()),
        ..Settings::default()
    };
    let mut evaluator = Evaluator::new(&arena, settings);
    let result = match command.as_str() {
        "lock" => lock(&flakes, &mut evaluator, subject, rest),
        "eval" => evaluate(&flakes, &mut evaluator, subject, rest, has("--drv")),
        _ => evaluator
            .expression(subject, &std::env::current_dir().expect("a working directory"))
            .and_then(|thunk| evaluator.json(thunk))
            .map_err(Into::into),
    };
    match result {
        Ok(text) => {
            println!("{}", text.trim_end());
            ExitCode::SUCCESS
        }
        Err(error) => {
            let report = error.downcast_ref().map(|error| evaluator.report(error));
            eprintln!("{}", report.unwrap_or_else(|| format!("error: {error}")));
            ExitCode::FAILURE
        }
    }
}

fn lock(
    flakes: &Flakes,
    evaluator: &mut Evaluator<'_>,
    subject: &str,
    mut arguments: &[String],
) -> Result<String, Box<dyn Error>> {
    let path = |text: &str| text.split('/').map(str::to_owned).collect();
    let mut options = LockOptions::default();
    loop {
        arguments = match arguments {
            [] => break,
            [flag, rest @ ..] if flag == "--all" => {
                options.update_all = true;
                rest
            }
            [flag, input, rest @ ..] if flag == "--update" => {
                options.updates.insert(path(input));
                rest
            }
            [flag, input, reference, rest @ ..] if flag == "--override" => {
                options.overrides.insert(path(input), Reference::parse(reference)?);
                rest
            }
            _ => return Err("an unknown argument".into()),
        };
    }
    Ok(flakes.get(evaluator, &Reference::parse(subject)?, &options)?.lock.to_string())
}

fn evaluate(
    flakes: &Flakes,
    evaluator: &mut Evaluator<'_>,
    subject: &str,
    arguments: &[String],
    is_derivation: bool,
) -> Result<String, Box<dyn Error>> {
    let flake = flakes.get(evaluator, &Reference::parse(subject)?, &LockOptions::default())?;
    let path: Vec<_> = arguments[0].split('.').filter(|name| !name.is_empty()).collect();
    let value = evaluator.attribute(flake.outputs, &path)?;
    if is_derivation {
        return Ok(evaluator.derivation_path(value)?.to_string());
    }
    Ok(evaluator.json(value)?)
}
