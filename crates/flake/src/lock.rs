//! The lock file.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{self, Display},
};

use serde::{Deserialize, Serialize, Serializer};

use crate::{Error, Reference, Result};

/// The names of the inputs that lead from a flake to one of its direct or indirect inputs.
pub type InputPath = Vec<String>;

/// The version of the format that is written.
const VERSION: u32 = 7;

/// The contents of `flake.lock`: a graph of the direct and indirect inputs of a flake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockFile {
    /// The first one is the flake itself.
    pub(crate) nodes: Vec<Node>,
}

/// A flake or another source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Node {
    pub(crate) inputs: BTreeMap<String, Edge>,
    /// None for the flake that the lock file belongs to.
    pub(crate) source: Option<LockedSource>,
}

/// An input of a flake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Edge {
    Node(usize),
    /// The same as the input at a path that starts at the flake of the lock file.
    Follows(InputPath),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockedSource {
    /// What `flake.nix` says.
    pub(crate) original: Reference,
    /// What it led to when it was locked.
    pub(crate) locked: Reference,
    pub(crate) is_flake: bool,
    /// The flake that a relative path starts at.
    pub(crate) parent: Option<InputPath>,
}

impl LockedSource {
    /// The locked reference with its date.
    fn describe(&self) -> String {
        let date = self.locked.time();
        let date = date.map_or_default(|date| date.strftime(" (%Y-%m-%d)").to_string());
        format!("'{}'{date}", self.locked)
    }
}

/// The file as JSON.
#[derive(Serialize, Deserialize)]
struct Document {
    nodes: BTreeMap<String, NodeDocument>,
    root: String,
    version: u32,
}

#[derive(Default, Serialize, Deserialize)]
struct NodeDocument {
    /// None means true.
    #[serde(skip_serializing_if = "Option::is_none")]
    flake: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    inputs: BTreeMap<String, EdgeDocument>,
    #[serde(skip_serializing_if = "Option::is_none")]
    locked: Option<Reference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    original: Option<Reference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<InputPath>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum EdgeDocument {
    Node(String),
    Follows(InputPath),
}

impl Default for LockFile {
    fn default() -> Self {
        Self { nodes: vec![Node::default()] }
    }
}

impl LockFile {
    /// Parses the contents of a lock file.
    ///
    /// # Errors
    ///
    /// If it is malformed or has an unknown version.
    pub fn parse(text: &str) -> Result<Self> {
        let malformed = |message: String| Error::Lock(message);
        let document: Document =
            serde_json::from_str(text).map_err(|error| malformed(error.to_string()))?;
        if !(5..=VERSION).contains(&document.version) {
            return Err(malformed(format!("its version {} is not supported", document.version)));
        }
        let mut names = vec![document.root.as_str()];
        names.extend(
            document.nodes.keys().map(String::as_str).filter(|name| *name != document.root),
        );
        let numbers: BTreeMap<_, _> =
            names.iter().enumerate().map(|(number, name)| (*name, number)).collect();
        let node = |(number, name): (usize, &&str)| {
            let missing = |name: &str| malformed(format!("it has no node '{name}'"));
            let node = document.nodes.get(*name).ok_or_else(|| missing(name))?;
            let edge = |(input, edge): (&String, &EdgeDocument)| {
                let edge = match edge {
                    EdgeDocument::Node(name) => {
                        Edge::Node(*numbers.get(name.as_str()).ok_or_else(|| missing(name))?)
                    }
                    EdgeDocument::Follows(path) => Edge::Follows(path.clone()),
                };
                Ok((input.clone(), edge))
            };
            let source = match (&node.original, &node.locked) {
                (Some(original), Some(locked)) if number > 0 => Some(LockedSource {
                    original: original.clone(),
                    locked: locked.clone(),
                    is_flake: node.flake != Some(false),
                    parent: node.parent.clone(),
                }),
                _ if number > 0 => {
                    return Err(malformed(format!("the node '{name}' has no source")));
                }
                _ => None,
            };
            Ok(Node { inputs: node.inputs.iter().map(edge).collect::<Result<_>>()?, source })
        };
        Ok(Self { nodes: names.iter().enumerate().map(node).collect::<Result<_>>()? })
    }

    /// The number of the node at `path`.
    pub(crate) fn find(&self, path: &[String]) -> Result<usize> {
        self.find_from(path, &mut BTreeSet::new())
    }

    fn find_from(&self, path: &[String], visited: &mut BTreeSet<InputPath>) -> Result<usize> {
        let mut number = 0;
        for name in path {
            number = match self.nodes[number].inputs.get(name) {
                Some(Edge::Node(node)) => *node,
                Some(Edge::Follows(target)) => {
                    if !visited.insert(target.clone()) {
                        return Err(Error::FollowsItself(path.join("/")));
                    }
                    self.find_from(target, visited)?
                }
                None => return Err(Error::MissingInput(path.join("/"))),
            };
        }
        Ok(number)
    }

    /// Checks that every input leads to a source.
    pub(crate) fn check(&self) -> Result<()> {
        let edges = self.nodes.iter().flat_map(|node| node.inputs.values());
        for edge in edges {
            if let Edge::Follows(target) = edge {
                self.find_from(target, &mut BTreeSet::from([target.clone()]))?;
            }
        }
        Ok(())
    }

    /// What differs from an older lock file, as Nix displays it: a line for each input that was added, updated or
    /// removed, with its sources.
    #[must_use]
    pub fn changes(&self, old: &Self) -> String {
        let (old, new) = (old.sources(), self.sources());
        let paths: BTreeSet<_> = old.keys().chain(new.keys()).collect();
        let change = |path: &InputPath| {
            let name = path.join("/");
            match (old.get(path), new.get(path)) {
                (Some(old), Some(new)) if old != new => {
                    Some(format!("• Updated input '{name}':\n    {old}\n  → {new}\n"))
                }
                (None, Some(new)) => Some(format!("• Added input '{name}':\n    {new}\n")),
                (Some(_), None) => Some(format!("• Removed input '{name}'\n")),
                _ => None,
            }
        };
        paths.into_iter().filter_map(change).collect()
    }

    /// What each input leads to.
    fn sources(&self) -> BTreeMap<InputPath, String> {
        let mut sources = BTreeMap::new();
        let mut visited = BTreeSet::from([0]);
        let mut nodes = vec![(InputPath::new(), 0)];
        while let Some((prefix, number)) = nodes.pop() {
            for (name, edge) in &self.nodes[number].inputs {
                let path = [prefix.as_slice(), std::slice::from_ref(name)].concat();
                let source = match edge {
                    Edge::Follows(target) => format!("follows '{}'", target.join("/")),
                    Edge::Node(node) => {
                        if visited.insert(*node) {
                            nodes.push((path.clone(), *node));
                        }
                        self.nodes[*node].source.as_ref().map_or_default(LockedSource::describe)
                    }
                };
                sources.insert(path, source);
            }
        }
        sources
    }

    /// What the input `name` of the flake is locked to.
    #[must_use]
    pub fn input(&self, name: &str) -> Option<&Reference> {
        let number = self.find(&[name.to_owned()]).ok()?;
        self.nodes[number].source.as_ref().map(|source| &source.locked)
    }

    /// The inputs and their sources as Nix displays them. A line has the branches of the tree, the name of the input and
    /// its source. The inputs of a source are there once.
    #[must_use]
    pub fn tree(&self) -> Vec<(String, String, String)> {
        let mut lines = Vec::new();
        self.describe_inputs(0, "", &mut BTreeSet::from([0]), &mut lines);
        lines
    }

    fn describe_inputs(
        &self,
        number: usize,
        prefix: &str,
        visited: &mut BTreeSet<usize>,
        lines: &mut Vec<(String, String, String)>,
    ) {
        let inputs = &self.nodes[number].inputs;
        for (index, (name, edge)) in inputs.iter().enumerate() {
            let is_last = index + 1 == inputs.len();
            let branch = if is_last { "└───" } else { "├───" };
            let mut push = |source| lines.push((format!("{prefix}{branch}"), name.clone(), source));
            match edge {
                Edge::Follows(target) => {
                    push(format!(" follows input '{}'", target.join("/")));
                }
                Edge::Node(node) => {
                    if let Some(LockedSource { locked, .. }) = &self.nodes[*node].source {
                        let date = locked.time();
                        let date = date.map_or_default(|it| it.strftime(" (%F %T)").to_string());
                        push(format!(": {locked}{date}"));
                    }
                    if visited.insert(*node) {
                        let prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
                        self.describe_inputs(*node, &prefix, visited, lines);
                    }
                }
            }
        }
    }

    /// The source of an input that has uncommitted changes, so that the lock file cannot lead to it later.
    #[must_use]
    pub fn uncommitted(&self) -> Option<&Reference> {
        let mut sources = self.nodes.iter().filter_map(|node| node.source.as_ref());
        sources.find(|source| source.locked.is_dirty()).map(|source| &source.original)
    }

    /// The names of the nodes in the file: that of the input that first leads to the node, with a number if another
    /// node has it already.
    pub(crate) fn names(&self) -> Vec<String> {
        let mut names = vec!["root".to_owned()];
        names.resize(self.nodes.len(), String::new());
        self.name_inputs(0, &mut names);
        names
    }

    fn name_inputs(&self, number: usize, names: &mut [String]) {
        for (input, edge) in &self.nodes[number].inputs {
            let &Edge::Node(node) = edge else { continue };
            if !names[node].is_empty() {
                continue;
            }
            let numbered = (2..).map(|number| format!("{input}_{number}"));
            names[node] = std::iter::once(input.clone())
                .chain(numbered)
                .find(|name| !names.contains(name))
                .unwrap_or_default();
            self.name_inputs(node, names);
        }
    }
}

impl Display for LockFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = serde_json::to_string_pretty(self).map_err(|_| fmt::Error)?;
        writeln!(f, "{text}")
    }
}

impl Serialize for LockFile {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let names = self.names();
        let node = |(node, name): (&Node, &String)| {
            let edge = |(input, edge): (&String, &Edge)| {
                let edge = match edge {
                    Edge::Node(number) => EdgeDocument::Node(names[*number].clone()),
                    Edge::Follows(path) => EdgeDocument::Follows(path.clone()),
                };
                (input.clone(), edge)
            };
            let inputs = node.inputs.iter().map(edge).collect();
            let document = match &node.source {
                None => NodeDocument { inputs, ..NodeDocument::default() },
                Some(source) => NodeDocument {
                    flake: (!source.is_flake).then_some(false),
                    inputs,
                    locked: Some(source.locked.clone()),
                    original: Some(source.original.clone()),
                    parent: source.parent.clone(),
                },
            };
            (name.clone(), document)
        };
        let nodes = self.nodes.iter().zip(&names).filter(|(_, name)| !name.is_empty()).map(node);
        let document =
            Document { nodes: nodes.collect(), root: names[0].clone(), version: VERSION };
        document.serialize(serializer)
    }
}
