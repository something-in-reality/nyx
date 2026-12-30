//! Computing a lock file.

use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use eval::Evaluator;

use crate::{
    Error, Reference, Result,
    fetch::Fetcher,
    flake::{Flake, Input, Location},
    lock::{Edge, InputPath, LockFile, LockedSource, Node},
};

/// What to change in a lock file besides what `flake.nix` asks for.
#[derive(Clone, Debug, Default)]
pub struct LockOptions {
    /// Whether to ignore the existing lock file.
    pub update_all: bool,
    /// The inputs that are fetched again, with their inputs.
    pub updates: BTreeSet<InputPath>,
    /// Inputs that are locked to another source than that in `flake.nix`.
    pub overrides: BTreeMap<InputPath, Reference>,
    /// Whether all inputs must be locked already.
    pub is_final: bool,
}

/// An input at its place in the graph.
#[derive(Clone, Debug)]
struct Wanted {
    /// Where it is, unless it follows another input.
    source: Result<Reference, InputPath>,
    is_flake: bool,
    /// The flake that declares it.
    declared_by: InputPath,
}

/// A node of an existing lock file.
#[derive(Clone)]
struct Old {
    lock: Rc<LockFile>,
    number: usize,
    /// Where the flake of the lock file is in the new graph.
    prefix: InputPath,
}

impl Old {
    /// The inputs as the lock file has them.
    fn wanted(&self) -> BTreeMap<String, Wanted> {
        let inputs = self.lock.nodes[self.number].inputs.iter();
        let wanted = |(name, edge): (&String, &Edge)| {
            let wanted = match edge {
                Edge::Follows(target) => Wanted {
                    source: Err(concat(&self.prefix, target)),
                    is_flake: true,
                    declared_by: Vec::new(),
                },
                Edge::Node(number) => {
                    let source = self.lock.nodes[*number].source.as_ref()?;
                    Wanted {
                        source: Ok(source.original.clone()),
                        is_flake: source.is_flake,
                        declared_by: self.parent(source),
                    }
                }
            };
            Some((name.clone(), wanted))
        };
        inputs.filter_map(wanted).collect()
    }

    fn parent(&self, source: &LockedSource) -> InputPath {
        source.parent.as_ref().map_or_default(|parent| concat(&self.prefix, parent))
    }

    fn input(&self, name: &str) -> Option<(Self, &LockedSource)> {
        let Some(&Edge::Node(number)) = self.lock.nodes[self.number].inputs.get(name) else {
            return None;
        };
        let source = self.lock.nodes[number].source.as_ref()?;
        Some((Self { number, ..self.clone() }, source))
    }
}

fn concat(prefix: &[String], path: &[String]) -> InputPath {
    [prefix, path].concat()
}

struct Update<'a, 'e> {
    fetcher: &'a Fetcher,
    evaluator: &'a mut Evaluator<'e>,
    options: &'a LockOptions,
    /// What the flakes that were read say about inputs of their inputs.
    overrides: BTreeMap<InputPath, Wanted>,
    /// Where the flakes of the graph are.
    locations: BTreeMap<InputPath, Location>,
    /// The flakes between the root and the current input that the lock file did not have.
    ancestors: Vec<Location>,
    lock: LockFile,
}

/// Computes the lock file of the flake at `location`, in which inputs that have not changed stay as they are. Returns it
/// and the file that exists.
pub(crate) fn update(
    fetcher: &Fetcher,
    evaluator: &mut Evaluator<'_>,
    location: Location,
    options: &LockOptions,
) -> Result<(LockFile, Option<LockFile>)> {
    let mut flake = Flake::read(fetcher, evaluator, &location)?;
    let previous = flake.lock.take();
    let old = previous.clone().filter(|_| !options.update_all).unwrap_or_default();
    let mut update = Update {
        fetcher,
        evaluator,
        options,
        overrides: BTreeMap::new(),
        locations: BTreeMap::from([(Vec::new(), location)]),
        ancestors: Vec::new(),
        lock: LockFile::default(),
    };
    let old = Old { lock: Rc::new(old), number: 0, prefix: Vec::new() };
    let wanted = update.declare(&flake, &Vec::new());
    update.lock_inputs(0, &Vec::new(), wanted, Some(&old))?;
    let lock = update.lock;
    lock.check()?;
    for path in options.updates.iter().chain(options.overrides.keys()) {
        lock.find(path)?;
    }
    Ok((lock, previous))
}

impl Update<'_, '_> {
    /// The inputs of the flake at `path`. What it says about their inputs is added to the overrides, unless a flake
    /// closer to the root has said something else.
    fn declare(&mut self, flake: &Flake, path: &InputPath) -> BTreeMap<String, Wanted> {
        let wanted = |input: &Input| Wanted {
            source: match (&input.follows, &input.reference) {
                (Some(target), _) => Err(concat(path, target)),
                (None, Some(reference)) => Ok(reference.clone()),
                (None, None) => Err(Vec::new()),
            },
            is_flake: input.is_flake,
            declared_by: path.clone(),
        };
        let mut nested: Vec<(InputPath, &Input)> = Vec::new();
        for (name, input) in &flake.inputs {
            nested.push((concat(path, std::slice::from_ref(name)), input));
        }
        while let Some((path, input)) = nested.pop() {
            for (name, input) in &input.inputs {
                let path = concat(&path, std::slice::from_ref(name));
                if input.follows.is_some() || input.reference.is_some() {
                    self.overrides.entry(path.clone()).or_insert_with(|| wanted(input));
                }
                nested.push((path, input));
            }
        }
        flake.inputs.iter().map(|(name, input)| (name.clone(), wanted(input))).collect()
    }

    /// Adds the inputs of the flake at `path`, which is the node `number`.
    fn lock_inputs(
        &mut self,
        number: usize,
        path: &InputPath,
        inputs: BTreeMap<String, Wanted>,
        old: Option<&Old>,
    ) -> Result<()> {
        for (name, mut wanted) in inputs {
            let path = concat(path, std::slice::from_ref(&name));
            let declared = wanted.source.clone();
            if let Some(replacement) = self.overrides.get(&path) {
                wanted = Wanted { is_flake: wanted.is_flake, ..replacement.clone() };
            }
            let replacement = self.options.overrides.get(&path);
            let edge = match (wanted.source, replacement) {
                (Err(target), None) => Edge::Follows(target),
                (source, _) => {
                    let original = match (source.or(declared), replacement) {
                        (Ok(original), _) => original,
                        (Err(_), Some(replacement)) => replacement.clone(),
                        (Err(_), None) => unreachable!("the input follows another one"),
                    };
                    let parent = original.is_relative().then_some(wanted.declared_by);
                    let input = LockedSource {
                        locked: replacement.unwrap_or(&original).clone(),
                        original,
                        is_flake: wanted.is_flake,
                        parent,
                    };
                    let old = old.and_then(|old| old.input(&name));
                    let error =
                        |error| Error::Input { path: path.join("/"), error: Box::new(error) };
                    Edge::Node(self.lock_input(&path, input, old).map_err(error)?)
                }
            };
            self.lock.nodes[number].inputs.insert(name, edge);
        }
        Ok(())
    }

    /// Adds the node of the input at `path`. The `locked` source of `input` is the one to fetch.
    fn lock_input(
        &mut self,
        path: &InputPath,
        mut input: LockedSource,
        old: Option<(Old, &LockedSource)>,
    ) -> Result<usize> {
        let old = old.filter(|(old, source)| {
            source.original == input.original
                && input.parent.as_ref().is_none_or(|parent| *parent == old.parent(source))
                && !self.options.overrides.contains_key(path)
                && !self.options.updates.contains(path)
        });
        let wanted = input.locked.clone();
        if let Some((_, source)) = &old {
            input.locked = source.locked.clone();
            input.is_flake = source.is_flake;
        } else if input.parent.is_none() || input.locked != input.original {
            if self.options.is_final && !input.locked.is_locked() {
                return Err(Error::Unlocked(input.locked.to_string()));
            }
            input.locked = self.fetcher.fetch(&input.locked)?.locked;
        }
        let location = match &input.parent {
            Some(parent) if input.locked.is_relative() => self
                .locations
                .get(parent)
                .ok_or_else(|| Error::MissingInput(parent.join("/")))?
                .relative(&input.locked),
            _ => Location::new(&input.locked),
        };
        self.locations.insert(path.clone(), location.clone());
        let number = self.lock.nodes.len();
        let is_flake = input.is_flake;
        self.lock.nodes.push(Node { inputs: BTreeMap::new(), source: Some(input) });
        if !is_flake {
            return Ok(number);
        }
        let is_new = old.is_none();
        if is_new {
            let flake = if wanted.is_relative() {
                location.normalize()?
            } else {
                Location { source: wanted, directory: String::new() }
            };
            if self.ancestors.contains(&flake) {
                return Err(Error::Cycle(flake.to_string()));
            }
            self.ancestors.push(flake);
        }
        match old {
            Some((old, _)) if !self.is_changed(path, path, &old) => {
                self.copy_inputs(number, &old);
            }
            old => {
                let mut flake = Flake::read(self.fetcher, self.evaluator, &location)?;
                let own = flake.lock.take().map(Rc::new);
                let own = own.map(|lock| Old { lock, number: 0, prefix: path.clone() });
                let wanted = self.declare(&flake, path);
                self.lock_inputs(number, path, wanted, old.map(|(old, _)| old).or(own).as_ref())?;
            }
        }
        if is_new {
            self.ancestors.pop();
        }
        Ok(number)
    }

    /// Whether the inputs of the input at `root` may differ from those in the lock file, where `old` is the node at
    /// `path`: some of them are updated, a flake that was read replaces them by others, or none says any more that one
    /// of them follows an input elsewhere.
    fn is_changed(&self, root: &InputPath, path: &InputPath, old: &Old) -> bool {
        old.wanted().into_iter().any(|(name, wanted)| {
            let path = concat(path, std::slice::from_ref(&name));
            if self.options.updates.contains(&path) || self.options.overrides.contains_key(&path) {
                return true;
            }
            if self.overrides.get(&path).is_some_and(|new| new.source != wanted.source) {
                return true;
            }
            match &wanted.source {
                Err(target) => {
                    let is_inside = target.len() > root.len() && target.starts_with(root);
                    !is_inside && !self.overrides.contains_key(&path)
                }
                Ok(_) => {
                    old.input(&name).is_some_and(|(old, _)| self.is_changed(root, &path, &old))
                }
            }
        })
    }

    /// Adds the inputs of the node `old` to the node `number`, as the lock file has them.
    fn copy_inputs(&mut self, number: usize, old: &Old) {
        for (name, wanted) in old.wanted() {
            let edge = if let Err(target) = wanted.source {
                Edge::Follows(target)
            } else {
                let Some((old, source)) = old.input(&name) else { continue };
                let source = LockedSource {
                    parent: source.parent.is_some().then_some(wanted.declared_by),
                    ..source.clone()
                };
                let node = self.lock.nodes.len();
                self.lock.nodes.push(Node { inputs: BTreeMap::new(), source: Some(source) });
                self.copy_inputs(node, &old);
                Edge::Node(node)
            };
            self.lock.nodes[number].inputs.insert(name, edge);
        }
    }
}
