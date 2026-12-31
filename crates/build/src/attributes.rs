//! The attributes of a derivation that say how to build it and what its outputs may be.

use std::collections::{BTreeMap, BTreeSet};

use bstr::{BString, ByteSlice as _};
use serde_json::{Map, Value};
use store::{Derivation, StorePath};

use crate::{Error, Result};

/// The environment variable that holds structured attributes.
pub(crate) const JSON: &str = "__json";

/// The attributes of a derivation, which are strings or, if they are structured, JSON.
#[derive(Debug)]
pub(crate) struct Attributes<'a> {
    path: &'a StorePath,
    outputs: BTreeMap<&'a str, StorePath>,
    source: Source<'a>,
}

#[derive(Debug)]
enum Source<'a> {
    Environment(&'a BTreeMap<BString, BString>),
    Structured(Map<String, Value>),
}

/// What an output may be.
#[derive(Debug, Default)]
pub(crate) struct Checks {
    pub(crate) allowed_references: Option<BTreeSet<StorePath>>,
    pub(crate) disallowed_references: BTreeSet<StorePath>,
    /// These are about the references, their references, and so on.
    pub(crate) allowed_requisites: Option<BTreeSet<StorePath>>,
    pub(crate) disallowed_requisites: BTreeSet<StorePath>,
    /// Whether the output is one of its own requisites if it refers to itself.
    pub(crate) requires_itself: bool,
    pub(crate) max_size: Option<u64>,
    pub(crate) max_closure_size: Option<u64>,
    /// Whether the output has no references, whatever it contains.
    pub(crate) discards_references: bool,
}

impl<'a> Attributes<'a> {
    /// The attributes of the derivation at `path`.
    pub(crate) fn new(path: &'a StorePath, derivation: &'a Derivation) -> Result<Self> {
        let environment = &derivation.environment;
        let source = match environment.get(JSON.as_bytes().as_bstr()) {
            None => Source::Environment(environment),
            Some(json) => match serde_json::from_slice(json) {
                Ok(attributes) => Source::Structured(attributes),
                Err(_) => return Err(malformed(path, JSON, "a JSON object")),
            },
        };
        Ok(Self { path, outputs: derivation.output_paths()?, source })
    }

    pub(crate) fn structured(&self) -> Option<&Map<String, Value>> {
        match &self.source {
            Source::Environment(_) => None,
            Source::Structured(attributes) => Some(attributes),
        }
    }

    /// The Boolean `name`, or `None` if there is no such attribute.
    pub(crate) fn flag(&self, name: &str) -> Result<Option<bool>> {
        match &self.source {
            Source::Environment(variables) => {
                Ok(variables.get(name.as_bytes().as_bstr()).map(|value| value == "1"))
            }
            Source::Structured(attributes) => attributes
                .get(name)
                .map(|value| value.as_bool().ok_or_else(|| self.error(name, "a Boolean")))
                .transpose(),
        }
    }

    /// The string `name`, or `None` if there is no such attribute.
    pub(crate) fn text(&self, name: &str) -> Result<Option<String>> {
        match &self.source {
            Source::Environment(variables) => variables
                .get(name.as_bytes().as_bstr())
                .map(|value| Ok(value.to_str().map_err(|_| self.error(name, "UTF-8"))?.to_owned()))
                .transpose(),
            Source::Structured(attributes) => attributes
                .get(name)
                .map(|value| value.as_str().map(str::to_owned))
                .map(|value| value.ok_or_else(|| self.error(name, "a string")))
                .transpose(),
        }
    }

    /// The list of strings `name`, or `None` if there is no such attribute.
    pub(crate) fn list(&self, name: &str) -> Result<Option<Vec<String>>> {
        match &self.source {
            Source::Environment(variables) => variables
                .get(name.as_bytes().as_bstr())
                .map(|value| {
                    let value = value.to_str().map_err(|_| self.error(name, "UTF-8"))?;
                    Ok(value.split_ascii_whitespace().map(str::to_owned).collect())
                })
                .transpose(),
            Source::Structured(attributes) => self.strings(attributes, name),
        }
    }

    /// The names of the files of `exportReferencesGraph`, each with the paths whose closure the file
    /// describes.
    pub(crate) fn graphs(&self) -> Result<Vec<(String, Vec<StorePath>)>> {
        const NAME: &str = "exportReferencesGraph";
        let path = |text: &String| StorePath::split(text).map(|(path, _)| path);
        if let Some(attributes) = self.structured() {
            let Some(graphs) = attributes.get(NAME) else { return Ok(Vec::new()) };
            let graphs = graphs.as_object().ok_or_else(|| self.error(NAME, "an attribute set"))?;
            let graph = |(name, value): (&String, &Value)| {
                // The lists may be nested.
                let mut values = vec![value];
                let mut paths = Vec::new();
                while let Some(value) = values.pop() {
                    match value {
                        Value::Array(list) => values.extend(list),
                        Value::String(text) => paths.push(path(text)?),
                        _ => return Err(self.error(NAME, "about store paths")),
                    }
                }
                Ok((name.clone(), paths))
            };
            return graphs.iter().map(graph).collect();
        }
        let list = self.list(NAME)?.unwrap_or_default();
        let (pairs, rest) = list.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(self.error(NAME, "a list of pairs"));
        }
        pairs.iter().map(|[name, text]| Ok((name.clone(), vec![path(text)?]))).collect()
    }

    /// What the output `output` may be.
    pub(crate) fn checks(&self, output: &str) -> Result<Checks> {
        let paths = |name: &str, list: Option<Vec<String>>| {
            let path = |text: String| match self.outputs.get(text.as_str()) {
                Some(path) => Ok(path.clone()),
                None => StorePath::split(&text)
                    .map(|(path, _)| path)
                    .map_err(|_| self.error(name, "a list of store paths and names of outputs")),
            };
            list.map(|list| list.into_iter().map(path).collect::<Result<BTreeSet<_>>>()).transpose()
        };
        let Some(attributes) = self.structured() else {
            let paths = |name| paths(name, self.list(name)?);
            return Ok(Checks {
                allowed_references: paths("allowedReferences")?,
                disallowed_references: paths("disallowedReferences")?.unwrap_or_default(),
                allowed_requisites: paths("allowedRequisites")?,
                disallowed_requisites: paths("disallowedRequisites")?.unwrap_or_default(),
                ..Checks::default()
            });
        };
        let of_output = |name| attributes.get(name).and_then(|outputs| outputs.get(output));
        let discards_references = of_output("unsafeDiscardReferences") == Some(&Value::Bool(true));
        let checks = match of_output("outputChecks") {
            None => &Map::new(),
            Some(Value::Object(checks)) => checks,
            Some(_) => return Err(self.error("outputChecks", "a set of attribute sets")),
        };
        let paths = |name| paths(name, self.strings(checks, name)?);
        let size = |name| {
            let size = checks.get(name).map(|size| {
                size.as_u64().ok_or_else(|| self.error(name, "a number that is not negative"))
            });
            size.transpose()
        };
        Ok(Checks {
            allowed_references: paths("allowedReferences")?,
            disallowed_references: paths("disallowedReferences")?.unwrap_or_default(),
            allowed_requisites: paths("allowedRequisites")?,
            disallowed_requisites: paths("disallowedRequisites")?.unwrap_or_default(),
            requires_itself: true,
            max_size: size("maxSize")?,
            max_closure_size: size("maxClosureSize")?,
            discards_references,
        })
    }

    /// The strings `name` of `attributes`: a list, or one alone.
    fn strings(&self, attributes: &Map<String, Value>, name: &str) -> Result<Option<Vec<String>>> {
        let error = || self.error(name, "a list of strings");
        let string = |value: &Value| value.as_str().map(str::to_owned).ok_or_else(error);
        match attributes.get(name) {
            None => Ok(None),
            Some(Value::Array(values)) => {
                values.iter().map(string).collect::<Result<_>>().map(Some)
            }
            Some(value) => Ok(Some(vec![string(value)?])),
        }
    }

    pub(crate) fn error(&self, attribute: &str, expected: &'static str) -> Error {
        malformed(self.path, attribute, expected)
    }
}

fn malformed(derivation: &StorePath, attribute: &str, expected: &'static str) -> Error {
    Error::Attribute { derivation: derivation.clone(), attribute: attribute.to_owned(), expected }
}
