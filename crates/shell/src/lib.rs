//! The environment in which the builder of a derivation runs, for a shell of a developer.
//!
//! [`Environment::build`] builds a derivation like the given one, whose builder is bash and runs the `setup` of its
//! `stdenv`. It writes its variables and functions to a file in place of building something.

mod parse;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use bstr::{BString, ByteSlice as _};
use store::{Build, Derivation, DerivingPath, HashModulo, Outputs, Store, StorePath, nar};

/// The result of an operation of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error of an environment.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An operation on the store or a build failed.
    #[error(transparent)]
    Store(#[from] store::Error),
    /// The builder of a derivation is not bash.
    #[error("the builder of {0} is not bash, which a shell needs")]
    Builder(StorePath),
    /// The file with an environment is malformed.
    #[error("the environment of the derivation has an unknown form")]
    Environment,
}

/// The variables that a shell keeps, or that are of a build only.
const KEPT: [&str; 16] = [
    "BASHOPTS",
    "HOME",
    "NIX_BUILD_TOP",
    "NIX_ENFORCE_PURITY",
    "NIX_LOG_FD",
    "NIX_REMOTE",
    "PPID",
    "SHELLOPTS",
    "SSL_CERT_FILE",
    "TEMP",
    "TEMPDIR",
    "TERM",
    "TMP",
    "TMPDIR",
    "TZ",
    "UID",
];

/// The variables whose value in the shell follows that of the environment.
const EXTENDED: [&str; 2] = ["PATH", "XDG_DATA_DIRS"];

/// The value of a variable of bash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Variable {
    /// A text.
    Text {
        /// The text.
        value: String,
        /// Whether other programs see it.
        is_exported: bool,
    },
    /// An array.
    List(Vec<String>),
    /// An associative array.
    Table(BTreeMap<String, String>),
}

/// The variables and functions of a builder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    /// The variables, by their names.
    pub variables: BTreeMap<String, Variable>,
    /// The functions, as bash defines them.
    pub functions: String,
    /// The contents of the files `NIX_ATTRS_SH_FILE` and `NIX_ATTRS_JSON_FILE`, if the derivation has structured
    /// attributes.
    pub attributes: Option<[String; 2]>,
}

impl Environment {
    /// Builds the environment of the derivation at `path`, and returns the store path of the file that has it.
    ///
    /// # Errors
    ///
    /// If the builder of the derivation is not bash, or the build fails.
    pub fn build(builder: &dyn Build, path: &StorePath) -> Result<StorePath> {
        let store = builder.store();
        let mut derivation = store.derivation(path)?;
        if derivation.builder.rsplit(|byte| *byte == b'/').next() != Some(b"bash") {
            return Err(Error::Builder(path.clone()));
        }
        let script = store.add_text("dump.sh", include_bytes!("dump.sh"), BTreeSet::new())?;
        derivation.arguments = vec![script.to_string().into()];
        derivation.input_sources.insert(script);
        derivation.name.push_str("-env");
        remove_checks(&mut derivation);
        let names: Vec<_> = derivation.output_paths()?.into_keys().map(str::to_owned).collect();
        for name in &names {
            derivation.environment.insert(name.as_str().into(), BString::default());
        }
        derivation.outputs = Outputs::InputAddressed(BTreeMap::new());
        let paths = HashModulo::default().output_paths(
            &derivation,
            names.iter().map(String::as_str),
            |path| store.derivation(path),
        )?;
        derivation.set_outputs(Outputs::InputAddressed(paths.clone()))?;
        let derivation = store.add_derivation(&derivation)?;
        let output = |name: &String| DerivingPath::Output {
            derivation: derivation.clone(),
            output: name.clone(),
        };
        builder.realise(&names.iter().map(output).collect())?;
        for path in paths.into_values() {
            if !contents(store, &path)?.is_empty() {
                return Ok(path);
            }
        }
        Err(Error::Environment)
    }

    /// Reads the file at the store path that [`Self::build`] has returned.
    ///
    /// # Errors
    ///
    /// If the path is not valid, or another file is there.
    pub fn read(store: &dyn Store, path: &StorePath) -> Result<Self> {
        let contents = contents(store, path)?;
        let text = String::from_utf8_lossy(&contents);
        let mut parts = text.split("\0\n");
        let (Some(variables), Some(functions)) = (parts.next(), parts.next()) else {
            return Err(Error::Environment);
        };
        let attributes = parts.next().zip(parts.next());
        Ok(Self {
            variables: parse::variables(variables)?,
            functions: functions.to_owned(),
            attributes: attributes.map(|(shell, json)| [shell, json].map(str::to_owned)),
        })
    }

    /// The commands that give bash this environment, and then run its `shellHook`.
    ///
    /// The outputs of the derivation are in the directory `outputs`, which need not exist.
    #[must_use]
    pub fn to_bash(&self, outputs: &Path) -> String {
        let mut script = "unset shellHook\n".to_owned();
        for name in EXTENDED {
            let _ = writeln!(script, "nyx_{name}=${{{name}-}}");
        }
        for (name, variable) in &self.variables {
            if KEPT.contains(&name.as_str()) {
                continue;
            }
            let _ = match variable {
                Variable::Text { value, is_exported } => {
                    let export =
                        if *is_exported { format!("\nexport {name}") } else { String::new() };
                    writeln!(script, "{name}={}{export}", quote(value))
                }
                Variable::List(elements) => {
                    let elements: Vec<_> = elements.iter().map(|it| quote(it)).collect();
                    writeln!(script, "declare -a {name}=({})", elements.join(" "))
                }
                Variable::Table(table) => {
                    let element = |(key, value): (&String, &String)| {
                        format!("[{}]={}", quote(key), quote(value))
                    };
                    let elements: Vec<_> = table.iter().map(element).collect();
                    writeln!(script, "declare -A {name}=({})", elements.join(" "))
                }
            };
        }
        script.push_str(&self.functions);
        for name in EXTENDED {
            let _ =
                writeln!(script, "{name}=${name}${{nyx_{name}:+:$nyx_{name}}}; unset nyx_{name}");
        }
        script.push_str("export NIX_BUILD_TOP=\"$(mktemp -d -t nix-shell.XXXXXX)\"\n");
        for name in ["TMP", "TMPDIR", "TEMP", "TEMPDIR"] {
            let _ = writeln!(script, "export {name}=\"$NIX_BUILD_TOP\"");
        }
        if let Some(attributes) = &self.attributes {
            for (kind, contents) in ["sh", "json"].iter().zip(attributes) {
                let (file, name) = (format!("$NIX_BUILD_TOP/.attrs.{kind}"), kind.to_uppercase());
                let _ = writeln!(script, "printf %s {} > \"{file}\"", quote(contents));
                let _ = writeln!(script, "export NIX_ATTRS_{name}_FILE=\"{file}\"");
            }
        }
        script.push_str("eval \"${shellHook-}\"\n");
        for (name, path) in self.outputs() {
            script = script.replace(&path, &outputs.join(name).display().to_string());
        }
        script
    }

    /// The outputs by their names.
    fn outputs(&self) -> BTreeMap<String, String> {
        let text = |name: &str| match self.variables.get(name) {
            Some(Variable::Text { value, .. }) => Some(value.clone()),
            _ => None,
        };
        match self.variables.get("outputs") {
            Some(Variable::Table(outputs)) => outputs.clone(),
            Some(Variable::Text { value, .. }) => value
                .split_whitespace()
                .filter_map(|name| Some((name.to_owned(), text(name)?)))
                .collect(),
            _ => BTreeMap::new(),
        }
    }
}

/// The contents of the file at a store path.
fn contents(store: &dyn Store, path: &StorePath) -> Result<Vec<u8>> {
    let mut archive = Vec::new();
    store.archive(path, &mut archive)?;
    Ok(nar::contents(&archive)?.to_vec())
}

/// Removes what a derivation says about its outputs, which the environment would not fulfil.
fn remove_checks(derivation: &mut Derivation) {
    let checks =
        ["allowedReferences", "allowedRequisites", "disallowedReferences", "disallowedRequisites"];
    for name in checks {
        derivation.environment.remove(name.as_bytes().as_bstr());
    }
    let name = derivation.name.clone();
    if let Some(json) = derivation.environment.get_mut(b"__json".as_bstr())
        && let Ok(serde_json::Value::Object(mut attributes)) = serde_json::from_slice(json)
    {
        attributes.remove("outputChecks");
        *json = serde_json::Value::Object(attributes).to_string().into();
    } else {
        derivation.environment.insert("name".into(), name.into());
    }
}

/// The text as one word of bash.
#[must_use]
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
