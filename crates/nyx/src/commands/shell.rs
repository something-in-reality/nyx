//! Running programs, and shells with the environment of a derivation.

use std::collections::{BTreeSet, VecDeque};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use ::build::quote;
use ::shell::Environment;
use ::store::{DerivingPath, Signatures, StorePath, copy};
use anyhow::{Context as _, Result, bail};
use clap::Args;
use daemon::Settings;

use super::build::set_profile;
use super::{Installables, OneInstallable, Target, build, or_default, resolve_all};
use crate::evaluation::{Evaluation, EvaluationOptions, Value, evaluate};
use crate::installable::{Attribute, Installable, OutputNames, Purpose};
use crate::options::Options;
use crate::stores::Opened;

#[derive(Debug, Args)]
pub(super) struct Develop {
    #[command(flatten)]
    installable: OneInstallable,
    /// Run this command in place of an interactive shell
    #[arg(long, short, num_args = 1.., allow_hyphen_values = true, value_name = "COMMAND")]
    command: Vec<String>,
    /// Make the environment the next generation of this profile
    #[arg(long, value_name = "PATH")]
    profile: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(super) struct PrintDevEnv {
    #[command(flatten)]
    installable: OneInstallable,
    /// Make the environment the next generation of this profile
    #[arg(long, value_name = "PATH")]
    profile: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub(super) struct Shell {
    #[command(flatten)]
    installables: Installables,
    /// Run this command in place of an interactive shell
    #[arg(long, short, num_args = 1.., allow_hyphen_values = true, value_name = "COMMAND")]
    command: Vec<OsString>,
}

#[derive(Debug, Args)]
pub(super) struct Run {
    #[command(flatten)]
    installable: OneInstallable,
    /// The arguments of the program, after `--` if they start with a dash
    arguments: Vec<OsString>,
}

#[derive(Debug, Args)]
pub(super) struct Fmt {
    /// The arguments of the formatter
    #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
    arguments: Vec<OsString>,
}

/// Replaces this process with a program.
fn execute(command: &mut Command) -> Result<()> {
    let error = command.exec();
    Err(error).with_context(|| format!("cannot execute '{}'", command.get_program().display()))
}

/// The environment of an installable, and the store path of the file that has it. The store is on this machine.
fn environment(
    installable: &OneInstallable,
    profile: Option<&Path>,
    options: &Options,
    settings: &Settings,
    also: impl FnOnce(&mut Evaluation<'_>) -> Result<Option<Target>>,
) -> Result<(Opened, Environment, StorePath, Option<Target>)> {
    let (opened, evaluation) = options.open_both()?;
    let OneInstallable { installable, evaluation: attributes } = installable;
    let texts = or_default(installable.as_slice(), attributes);
    let (targets, other) = resolve_all(
        &texts,
        attributes,
        Purpose::Shell,
        settings,
        &evaluation,
        &*opened.store,
        also,
    )?;
    let target = &targets[0];
    // The result of an earlier call may be an argument, too.
    let path = match target {
        Target::Path(path) if path.name().ends_with("-env") => {
            build(&targets, &evaluation, &opened)?;
            path.clone()
        }
        _ => {
            let derivation = target.derivation(&*evaluation.store)?;
            let derivations = BTreeSet::from([derivation.clone()]);
            copy(&*evaluation.store, &*opened.store, &derivations, Signatures::Checked, &|_| {})?;
            Environment::build(&*opened.builder, &derivation)?
        }
    };
    if let Some(profile) = profile {
        set_profile(&opened, profile, &[Target::Path(path.clone())])?;
    }
    if let Some(other) = &other {
        build(std::slice::from_ref(other), &evaluation, &opened)?;
    }
    let environment = Environment::read(&*opened.store, &path)?;
    Ok((opened, environment, path, other))
}

/// Where the outputs of the derivation of a shell are for it.
fn outputs() -> Result<PathBuf> {
    Ok(env::current_dir()?.join("outputs"))
}

impl PrintDevEnv {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let profile = self.profile.as_deref();
        let (_, environment, ..) =
            environment(&self.installable, profile, options, &settings, |_| Ok(None))?;
        Ok(io::stdout().write_all(environment.to_bash(&outputs()?).as_bytes())?)
    }
}

impl Develop {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let profile = self.profile.as_deref();
        let flake = match &self.installable.installable {
            Some(text) => text.split('#').next().unwrap_or_default().to_owned(),
            None => ".".to_owned(),
        };
        let has_flake = !self.installable.evaluation.has_expression();
        let (_, environment, path, bash) = environment(
            &self.installable,
            profile,
            options,
            &settings,
            // The bash of a build cannot edit a line.
            |evaluation| Ok(evaluation.bash(has_flake.then_some(&*flake))),
        )?;
        let mut script = environment.to_bash(&outputs()?);
        let bash = bash.and_then(|target| {
            let paths = target.paths();
            let mut bash = paths.iter().map(|(_, path)| format!("{path}/bin"));
            bash.find(|directory| Path::new(directory).join("bash").exists())
        });
        let program = match &bash {
            Some(directory) => format!("{directory}/bash"),
            None => "bash".to_owned(),
        };
        script.extend(["SHELL=", &quote(&program), "\n"]);
        if let Some(directory) = &bash {
            script.extend(["PATH=", &quote(directory), "${PATH:+:$PATH}\n"]);
        }
        let mut file = tempfile::Builder::new().prefix("nix-shell.").tempfile()?;
        let remove = format!("command rm -f {}\n", quote(&file.path().display().to_string()));
        let mut command = Command::new(&program);
        // The shell has the environment open as long as it runs.
        command.env("SHELL", &program).env("NIX_GCROOT", path.to_string());
        if self.command.is_empty() {
            let start =
                "[ -n \"$PS1\" ] && [ -e ~/.bashrc ] && . ~/.bashrc\nshopt -u expand_aliases\n";
            writeln!(file, "{start}{script}{remove}shopt -s expand_aliases")?;
            command.arg("--rcfile");
        } else {
            let words: Vec<_> = self.command.iter().map(|word| quote(word)).collect();
            writeln!(file, "{script}{remove}exec {}", words.join(" "))?;
        }
        let (_, file) = file.keep()?;
        execute(command.arg(&file)).inspect_err(|_| {
            let _ = fs::remove_file(&file);
        })
    }
}

impl Shell {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let (settings, _) = options.settings()?;
        let (opened, evaluation) = options.open_both()?;
        let targets = self.installables.resolve(&settings, &evaluation, &*opened.store)?;
        build(&targets, &evaluation, &opened)?;
        let paths = targets.iter().flat_map(Target::paths);
        let mut next: VecDeque<_> = paths.map(|(_, path)| path.clone()).collect();
        let mut seen = BTreeSet::new();
        let mut directories = Vec::new();
        while let Some(path) = next.pop_front() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let path = PathBuf::from(path.to_string());
            directories.push(path.join("bin"));
            let others = fs::read_to_string(path.join("nix-support/propagated-user-env-packages"));
            for other in others.unwrap_or_default().split_whitespace() {
                next.push_back(other.parse()?);
            }
        }
        let before = env::var_os("PATH").unwrap_or_default();
        directories.extend(env::split_paths(&before));
        let search_path = env::join_paths(directories)?;
        let shell = env::var_os("SHELL").unwrap_or_else(|| "bash".into());
        let (program, arguments) = match self.command.split_first() {
            Some((program, arguments)) => (program, arguments),
            None => (&shell, &[][..]),
        };
        // The program is looked for in the new `PATH`.
        let is_program = |path: &PathBuf| path.is_file();
        let found = if program.to_string_lossy().contains('/') {
            None
        } else {
            env::split_paths(&search_path).map(|it| it.join(program)).find(is_program)
        };
        let mut command = Command::new(found.as_deref().unwrap_or(program.as_ref()));
        execute(command.arg0(program).args(arguments).env("PATH", &search_path))
    }
}

/// A program that an attribute stands for, with what it needs.
#[derive(Debug)]
struct Program {
    path: String,
    needs: BTreeSet<DerivingPath>,
}

/// Finds the program of an installable, and makes what it needs valid.
fn program(
    installable: Option<&str>,
    attributes: &EvaluationOptions,
    purpose: Purpose,
    options: &Options,
) -> Result<String> {
    let (settings, _) = options.settings()?;
    let (opened, evaluation) = options.open_both()?;
    let text =
        or_default(&installable.map(str::to_owned).into_iter().collect::<Vec<_>>(), attributes)[0]
            .to_owned();
    let Installable::Attribute(attribute, OutputNames::Default) =
        Installable::parse(&text, attributes.has_expression())?
    else {
        bail!("'{text}' does not stand for a program")
    };
    let Program { path, needs } = evaluate(&evaluation, &settings, attributes, |evaluation| {
        evaluation.program(&attribute, purpose)
    })?;
    let derivations = needs.iter().map(|path| match path {
        DerivingPath::Output { derivation: path, .. } | DerivingPath::Constant(path) => {
            path.clone()
        }
    });
    let derivations = evaluation.store.valid(&derivations.collect())?;
    copy(&*evaluation.store, &*opened.store, &derivations, Signatures::Checked, &|_| {})?;
    opened.builder.realise(&needs)?;
    Ok(path)
}

impl Evaluation<'_> {
    /// The program of an app, of a formatter or of a package.
    fn program(&mut self, attribute: &Attribute, purpose: Purpose) -> Result<Program> {
        let (names, value) = self.find(attribute, purpose)?;
        let name = names.join(".");
        match self.kind(value)?.as_deref() {
            Some("app") => {
                let program = self.evaluator.attribute(value, &["program"])?;
                let program =
                    program.with_context(|| format!("the app '{name}' has no program"))?;
                let (path, needs) = self.evaluator.text(program)?;
                Ok(Program { path, needs: needs.into_iter().collect() })
            }
            Some("derivation") => {
                let (output, needs) = self.evaluator.text(value)?;
                let mut names = [&["meta", "mainProgram"][..], &["pname"]].into_iter();
                let main = loop {
                    let Some(path) = names.next() else { break None };
                    if let Some(name) = self.string(value, path)? {
                        break Some(name);
                    }
                };
                let main = match main {
                    Some(main) => main,
                    None => without_version(&self.string(value, &["name"])?.unwrap_or_default()),
                };
                Ok(Program {
                    path: format!("{output}/bin/{main}"),
                    needs: needs.into_iter().collect(),
                })
            }
            _ => bail!("the attribute '{name}' is neither an app nor a derivation"),
        }
    }

    /// The bash for interactive use of the nixpkgs that a flake uses, or that of the registry.
    fn bash(&mut self, flake: Option<&str>) -> Option<Target> {
        let nixpkgs = flake
            .and_then(|flake| self.flake(flake).ok())
            .and_then(|flake| flake.lock.input("nixpkgs").map(ToString::to_string))
            .unwrap_or_else(|| "nixpkgs".to_owned());
        let name = "bashInteractive".to_owned();
        let attribute = Attribute { flake: Some(nixpkgs), name };
        let value = self.value(&attribute, Purpose::Package, OutputNames::Default).ok()?;
        match value {
            Value::Path(path) => Some(Target::Path(path)),
            Value::Outputs(path, names) => Target::outputs(&*self.store, path, names).ok(),
        }
    }
}

/// A name without what follows the first dash before something other than a letter.
fn without_version(name: &str) -> String {
    let bytes = name.as_bytes();
    let end = bytes.windows(2).position(|pair| pair[0] == b'-' && !pair[1].is_ascii_alphabetic());
    name[..end.unwrap_or(name.len())].to_owned()
}

impl Run {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let OneInstallable { installable, evaluation } = &self.installable;
        let program = program(installable.as_deref(), evaluation, Purpose::App, options)?;
        execute(Command::new(program).args(&self.arguments))
    }
}

impl Fmt {
    pub(super) fn run(&self, options: &Options) -> Result<()> {
        let evaluation = EvaluationOptions::default();
        let program = program(None, &evaluation, Purpose::Formatter, options)?;
        let mut command = Command::new(program);
        if let Some(root) =
            flake::Reference::resolve(".", &env::current_dir()?)?.local_directory()?
        {
            command.env("PRJ_ROOT", root);
        }
        execute(command.args(&self.arguments))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_begin_with_a_digit() {
        assert_eq!(without_version("hello-2.12"), "hello");
        assert_eq!(without_version("nix-direnv-3.2.0"), "nix-direnv");
        assert_eq!(without_version("hello"), "hello");
    }
}
