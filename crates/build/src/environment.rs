//! The environment variables and the files that a builder gets.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use bstr::{BString, ByteSlice as _};
use serde::Serialize;
use serde_json::Value;
use serde_json::value::{RawValue, to_raw_value};
use store::{Algorithm, Derivation, Encoding, Hash, Outputs, STORE_DIR, Store, StorePath};

use crate::Result;
use crate::attributes::{Attributes, JSON};

/// The environment variables and the files that a builder gets.
#[derive(Debug)]
pub(crate) struct Environment {
    pub(crate) variables: BTreeMap<BString, BString>,
    /// The names and contents of the files in the build directory.
    pub(crate) files: Vec<(String, Vec<u8>)>,
}

impl Environment {
    /// The environment of a derivation without placeholders, whose build directory is `top` and
    /// whose builder may read `inputs`.
    pub(crate) fn new(
        store: &Store,
        derivation: &Derivation,
        attributes: &Attributes<'_>,
        inputs: &BTreeSet<StorePath>,
        cores: usize,
        top: &Path,
    ) -> Result<Self> {
        let mut environment = Self {
            variables: [
                ("PATH", "/path-not-set"),
                ("HOME", "/homeless-shelter"),
                ("NIX_STORE", STORE_DIR),
                ("NIX_BUILD_CORES", &cores.to_string()),
            ]
            .map(|(name, value)| (name.into(), value.into()))
            .into(),
            files: Vec::new(),
        };
        if attributes.structured().is_some() {
            environment.add_structured(store, derivation, attributes, inputs, top)?;
        } else {
            environment.add_flat(store, derivation, attributes, inputs, top)?;
        }
        let variables = &mut environment.variables;
        if let Outputs::Fixed(_) = derivation.outputs {
            variables.insert("NIX_OUTPUT_CHECKED".into(), "1".into());
            for name in attributes.list("impureEnvVars")?.unwrap_or_default() {
                let value = env::var_os(&name).unwrap_or_default();
                variables.insert(name.into(), value.into_vec().into());
            }
        }
        for name in ["NIX_BUILD_TOP", "TMPDIR", "TEMPDIR", "TMP", "TEMP", "PWD"] {
            variables.insert(name.into(), to_bytes(top));
        }
        variables.insert("NIX_LOG_FD".into(), "2".into());
        variables.insert("TERM".into(), "xterm-256color".into());
        Ok(environment)
    }

    /// Adds the attributes as variables, or as files if `passAsFile` names them.
    fn add_flat(
        &mut self,
        store: &Store,
        derivation: &Derivation,
        attributes: &Attributes<'_>,
        inputs: &BTreeSet<StorePath>,
        top: &Path,
    ) -> Result<()> {
        let passed_as_files = attributes.list("passAsFile")?.unwrap_or_default();
        for (name, value) in &derivation.environment {
            if passed_as_files.iter().any(|file| file == name) {
                let hash = Hash::of(Algorithm::Sha256, name).encode(Encoding::Nix32);
                let file = format!(".attr-{hash}");
                self.variables.insert(format!("{name}Path").into(), to_bytes(top.join(&file)));
                self.files.push((file, value.to_vec()));
            } else {
                self.variables.insert(name.clone(), value.clone());
            }
        }
        for (name, paths) in graphs(attributes, inputs)? {
            let mut graph = String::new();
            for path in closure(store, paths)? {
                let info = store.info(&path)?.ok_or(store::Error::NotValid(path))?;
                let _ = writeln!(graph, "{}\n\n{}", info.path, info.references.len());
                for reference in info.references {
                    let _ = writeln!(graph, "{reference}");
                }
            }
            self.files.push((name, graph.into_bytes()));
        }
        Ok(())
    }

    /// Adds the files with the structured attributes.
    fn add_structured(
        &mut self,
        store: &Store,
        derivation: &Derivation,
        attributes: &Attributes<'_>,
        inputs: &BTreeSet<StorePath>,
        top: &Path,
    ) -> Result<()> {
        let json = &derivation.environment[JSON.as_bytes().as_bstr()];
        // The text of the attributes that stay as they are is that of the derivation.
        let mut texts: BTreeMap<String, Box<RawValue>> =
            serde_json::from_slice(json).expect("the attributes are JSON");
        texts.insert(
            "outputs".to_owned(),
            raw(&derivation
                .output_paths()?
                .into_iter()
                .map(|(name, path)| (name, path.to_string()))
                .collect::<BTreeMap<_, _>>()),
        );
        for (name, paths) in graphs(attributes, inputs)? {
            let graph = closure(store, paths)?
                .into_iter()
                .map(|path| Node::new(store, path))
                .collect::<Result<Vec<_>>>()?;
            texts.insert(name, raw(&graph));
        }
        let mut script = String::new();
        for (name, text) in &texts {
            let value = serde_json::from_str(text.get()).expect("the text is JSON");
            declare(&mut script, name, &value);
        }
        for (variable, file, contents) in [
            ("NIX_ATTRS_JSON_FILE", ".attrs.json", raw(&texts).get()),
            ("NIX_ATTRS_SH_FILE", ".attrs.sh", &script),
        ] {
            self.variables.insert(variable.into(), to_bytes(top.join(file)));
            self.files.push((file.to_owned(), contents.into()));
        }
        Ok(())
    }
}

fn to_bytes(path: impl AsRef<Path>) -> BString {
    path.as_ref().as_os_str().as_bytes().into()
}

fn raw(value: &impl Serialize) -> Box<RawValue> {
    to_raw_value(value).expect("the keys are strings")
}

/// A path in the structured form of `exportReferencesGraph`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    #[serde(skip_serializing_if = "Option::is_none")]
    ca: Option<String>,
    closure_size: u64,
    nar_hash: String,
    nar_size: u64,
    path: String,
    references: Vec<String>,
    valid: bool,
}

impl Node {
    fn new(store: &Store, path: StorePath) -> Result<Self> {
        let info = store.info(&path)?.ok_or_else(|| store::Error::NotValid(path.clone()))?;
        Ok(Self {
            ca: info.content_address.map(|address| address.to_string()),
            closure_size: total_size(store, &store.closure([path])?)?,
            nar_hash: info.nar_hash.to_string(),
            nar_size: info.nar_size,
            path: info.path.to_string(),
            references: info.references.iter().map(ToString::to_string).collect(),
            valid: true,
        })
    }
}

/// The size of the archives of `paths`.
pub(crate) fn total_size(store: &Store, paths: &BTreeSet<StorePath>) -> Result<u64> {
    let mut size = 0;
    for path in paths {
        size += store.info(path)?.map_or(0, |info| info.nar_size);
    }
    Ok(size)
}

/// The graphs of `exportReferencesGraph`, which are about `inputs`.
fn graphs(
    attributes: &Attributes<'_>,
    inputs: &BTreeSet<StorePath>,
) -> Result<Vec<(String, Vec<StorePath>)>> {
    let graphs = attributes.graphs()?;
    let is_valid = |(name, paths): &(String, Vec<StorePath>)| {
        !name.contains('/')
            && !matches!(name.as_str(), "" | "." | "..")
            && paths.iter().all(|path| inputs.contains(path))
    };
    if graphs.iter().all(is_valid) {
        Ok(graphs)
    } else {
        Err(attributes.error("exportReferencesGraph", "about names of files and inputs"))
    }
}

/// The closure of `paths`, and that of the valid outputs of the derivations in it.
fn closure(store: &Store, paths: Vec<StorePath>) -> Result<BTreeSet<StorePath>> {
    let mut closure = store.closure(paths)?;
    let mut outputs = Vec::new();
    for path in closure.iter().filter(|path| path.derivation_name().is_some()) {
        for output in store.derivation(path)?.output_paths()?.into_values() {
            if store.is_valid(&output)? {
                outputs.push(output);
            }
        }
    }
    closure.extend(store.closure(outputs)?);
    Ok(closure)
}

/// Declares the variable `name` of Bash, if there can be one with this name and value.
fn declare(script: &mut String, name: &str, value: &Value) {
    let is_name = name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && !name.is_empty();
    let declaration = match value {
        Value::Array(values) => values
            .iter()
            .map(|value| Some(word(value)? + " "))
            .collect::<Option<String>>()
            .map(|words| format!("-a {name}=({words})")),
        Value::Object(values) => values
            .iter()
            .map(|(key, value)| Some(format!("[{}]={} ", quote(key), word(value)?)))
            .collect::<Option<String>>()
            .map(|words| format!("-A {name}=({words})")),
        value => word(value).map(|word| format!("{name}={word}")),
    };
    if let Some(declaration) = declaration.filter(|_| is_name) {
        let _ = writeln!(script, "declare {declaration}");
    }
}

/// The word of Bash for a value, or `None` if it has none.
#[expect(clippy::cast_possible_truncation, reason = "Nix converts numbers to 32 bits")]
fn word(value: &Value) -> Option<String> {
    Some(match value {
        Value::Null => quote(""),
        Value::Bool(value) => if *value { "1" } else { "" }.to_owned(),
        Value::String(value) => quote(value),
        Value::Number(number) => match (number.as_i64(), number.as_f64()) {
            (Some(value), _) => (value as i32).to_string(),
            (None, Some(value)) if value.fract() == 0.0 => (value as i32).to_string(),
            _ => return None,
        },
        Value::Array(_) | Value::Object(_) => return None,
    })
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Replaces the placeholders of the outputs with their paths.
pub(crate) fn resolve_placeholders(derivation: &mut Derivation) -> Result<()> {
    let outputs: Vec<_> = derivation
        .output_paths()?
        .into_iter()
        .map(|(name, path)| (store::placeholder(name), path.to_string()))
        .collect();
    let resolve = |text: &mut BString| {
        for (placeholder, path) in &outputs {
            if text.contains_str(placeholder) {
                *text = text.replace(placeholder, path).into();
            }
        }
    };
    resolve(&mut derivation.builder);
    derivation.arguments.iter_mut().for_each(resolve);
    derivation.environment.values_mut().for_each(resolve);
    Ok(())
}
