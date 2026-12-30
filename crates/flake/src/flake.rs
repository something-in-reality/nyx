//! Reading `flake.nix`.

use std::{
    collections::BTreeMap,
    fmt::{self, Display},
    path::{Component, Path, PathBuf},
};

use eval::{Data, Evaluator, Thunk};

use crate::{
    Attribute, Error, Reference, Result,
    error::IoContext as _,
    fetch::{Fetcher, Source},
    lock::{InputPath, LockFile},
    reference::is_identifier,
};

/// Where a flake is: a source, and a directory in it, which may contain `.` and `..`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Location {
    pub(crate) source: Reference,
    pub(crate) directory: String,
}

/// What `flake.nix` says about its inputs.
#[derive(Debug)]
pub(crate) struct Flake {
    pub(crate) inputs: BTreeMap<String, Input>,
    /// The lock file beside it.
    pub(crate) lock: Option<LockFile>,
}

/// An input that `flake.nix` declares.
#[derive(Clone, Debug)]
pub(crate) struct Input {
    pub(crate) reference: Option<Reference>,
    pub(crate) is_flake: bool,
    /// The input that it is the same as, from the flake that declares it.
    pub(crate) follows: Option<InputPath>,
    /// What replaces the inputs of the input.
    pub(crate) inputs: BTreeMap<String, Input>,
}

impl Location {
    /// The location of a flake whose source is locked.
    pub(crate) fn new(locked: &Reference) -> Self {
        let mut source = locked.clone();
        source.0.remove("dir");
        source.set("__final", Attribute::Bool(true));
        Self { source, directory: locked.directory().to_owned() }
    }

    /// The location that a relative path in the flake leads to.
    pub(crate) fn relative(&self, reference: &Reference) -> Self {
        let path = reference.text("path").unwrap_or_default();
        let separator = if self.directory.is_empty() { "" } else { "/" };
        let directory = format!("{}{separator}{path}", self.directory);
        Self { source: self.source.clone(), directory }
    }

    /// The location without `.` and `..` in its directory.
    pub(crate) fn normalize(&self) -> Result<Self> {
        let mut parts = Vec::new();
        for part in self.directory.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    let outside =
                        || Error::Flake(format!("'{}' is outside of the source", self.directory));
                    parts.pop().ok_or_else(outside)?;
                }
                part => parts.push(part),
            }
        }
        Ok(Self { source: self.source.clone(), directory: parts.join("/") })
    }
}

impl Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut reference = self.source.clone();
        if !self.directory.is_empty() {
            reference.set("dir", self.directory.as_str().into());
        }
        reference.fmt(f)
    }
}

impl Flake {
    /// Reads the flake at a location.
    pub(crate) fn read(
        fetcher: &Fetcher,
        evaluator: &mut Evaluator<'_>,
        location: &Location,
    ) -> Result<Self> {
        let source = fetcher.fetch(&location.source)?;
        let location = location.normalize()?;
        let directory = source.files.join(&location.directory);
        if !directory.join("flake.nix").is_file() {
            return Err(Error::Flake(format!(
                "'{}' has no file '{}'",
                location.source,
                Path::new(&location.directory).join("flake.nix").display()
            )));
        }
        let lock = directory.join("flake.lock");
        let lock = if lock.exists() {
            Some(LockFile::parse(&std::fs::read_to_string(&lock).at(lock)?)?)
        } else {
            None
        };
        let inputs =
            Reader { evaluator, source: &source, directory: &location.directory }.read()?;
        Ok(Self { inputs, lock })
    }
}

struct Reader<'a, 'e> {
    evaluator: &'a mut Evaluator<'e>,
    source: &'a Source,
    directory: &'a str,
}

impl<'e> Reader<'_, 'e> {
    /// The path of the directory of the flake in the store.
    fn directory(&self) -> PathBuf {
        let source = self.source.path.to_string();
        if self.directory.is_empty() {
            source.into()
        } else {
            Path::new(&source).join(self.directory)
        }
    }

    fn read(mut self) -> Result<BTreeMap<String, Input>> {
        self.evaluator.source(&self.source.path, &self.source.files);
        let flake = self.evaluator.file(&self.directory().join("flake.nix"))?;
        let mut inputs = BTreeMap::new();
        let mut parameters = None;
        for (name, value) in self.attributes(flake, "a flake")? {
            match name.as_str() {
                "description" => {
                    let Data::String(_) = self.literal(value, "description")? else {
                        return Err(wrong("description", "a string"));
                    };
                }
                "inputs" => inputs = self.inputs(value)?,
                "outputs" => {
                    let Data::Function(names) = self.literal(value, "outputs")? else {
                        return Err(wrong("outputs", "a function"));
                    };
                    parameters = Some(names);
                }
                "nixConfig" => self.check_configuration(value)?,
                name => {
                    return Err(Error::Flake(format!("a flake has no attribute '{name}'")));
                }
            }
        }
        let parameters =
            parameters.ok_or_else(|| Error::Flake("the flake has no 'outputs'".to_owned()))?;
        // `inputs.self` has settings of the flake itself.
        if let Some(settings) = inputs.remove("self")
            && settings.reference.is_some_and(|settings| {
                settings.0.iter().any(|(name, value)| {
                    ["lfs", "submodules"].contains(&name.as_str())
                        && *value == Attribute::Bool(true)
                })
            })
        {
            return Err(Error::Unsupported("a flake with submodules or files in LFS".to_owned()));
        }
        for name in parameters.into_iter().filter(|name| name != "self") {
            inputs.entry(name).or_insert_with(Input::from_registry);
        }
        for (name, input) in &mut inputs {
            if input.reference.is_none() && input.follows.is_none() {
                input.reference = Some(registered(name)?);
            }
        }
        Ok(inputs)
    }

    /// Evaluates a value that does not depend on a computation.
    fn literal(&mut self, value: Thunk<'e>, name: &str) -> Result<Data<'e>> {
        if !self.evaluator.is_literal(value) {
            return Err(Error::Flake(format!("'{name}' of a flake is computed and not a literal")));
        }
        Ok(self.evaluator.data(value)?)
    }

    fn attributes(&mut self, value: Thunk<'e>, name: &str) -> Result<Vec<(String, Thunk<'e>)>> {
        match self.literal(value, name)? {
            Data::Attributes(attributes) => Ok(attributes),
            _ => Err(wrong(name, "a set")),
        }
    }

    fn inputs(&mut self, value: Thunk<'e>) -> Result<BTreeMap<String, Input>> {
        let inputs = self.attributes(value, "inputs")?;
        inputs.into_iter().map(|(name, input)| Ok((name, self.input(input)?))).collect()
    }

    fn input(&mut self, value: Thunk<'e>) -> Result<Input> {
        let mut input = Input::from_registry();
        let mut url = None;
        let mut attributes = BTreeMap::new();
        for (name, value) in self.attributes(value, "inputs")? {
            if name == "inputs" {
                input.inputs = self.inputs(value)?;
                continue;
            }
            match (name.as_str(), self.literal(value, &name)?) {
                ("url", Data::String(text)) => url = Some(Self::parse(&text)?),
                ("url", Data::Path(path)) => url = Some(self.relative(&path)?),
                ("flake", Data::Bool(is_flake)) => input.is_flake = is_flake,
                ("follows", Data::String(path)) => {
                    let names = path.split('/').filter(|name| !name.is_empty());
                    input.follows = Some(names.map(str::to_owned).collect());
                }
                ("url" | "flake" | "follows", _) => return Err(wrong(&name, "of the right type")),
                (_, Data::Bool(bool)) => {
                    attributes.insert(name, Attribute::Bool(bool));
                }
                (_, Data::String(text)) => {
                    attributes.insert(name, Attribute::String(text));
                }
                (_, Data::Int(int)) => {
                    let int = u64::try_from(int).map_err(|_| wrong(&name, "a positive number"))?;
                    attributes.insert(name, Attribute::Int(int));
                }
                _ => return Err(wrong(&name, "a string, a boolean or an integer")),
            }
        }
        input.reference = match url {
            Some(Reference(mut url)) => {
                url.extend(attributes);
                Some(Reference::from_attributes(url)?)
            }
            None if attributes.contains_key("type") => {
                Some(Reference::from_attributes(attributes)?)
            }
            // The settings of `inputs.self`.
            None if !attributes.is_empty() => Some(Reference(attributes)),
            None => None,
        };
        if input.reference.is_some() && input.follows.is_some() {
            return Err(Error::Flake(
                "an input of a flake has both 'url' and 'follows'".to_owned(),
            ));
        }
        Ok(input)
    }

    /// Parses a reference that may be a relative path.
    fn parse(text: &str) -> Result<Reference> {
        if text.contains('#') {
            return Err(Error::Reference(text.to_owned()));
        }
        let is_relative = |text: &str| {
            text == "." || text == ".." || text.starts_with("./") || text.starts_with("../")
        };
        if is_relative(text) {
            Reference::parse(&format!("path:{text}"))
        } else {
            Reference::parse(text)
        }
    }

    /// The reference of a path literal, which leads to a file of the flake.
    fn relative(&self, path: &Path) -> Result<Reference> {
        let directory = self.directory();
        let common =
            directory.components().zip(path.components()).take_while(|(a, b)| a == b).count();
        let up = directory.components().skip(common).map(|_| Component::ParentDir);
        let relative: PathBuf = up.chain(path.components().skip(common)).collect();
        if !path.starts_with(self.source.path.to_string()) {
            return Err(Error::Flake(format!("'{}' is outside of the flake", path.display())));
        }
        let mut reference = Reference::default();
        reference.set("type", "path".into());
        reference.set("path", relative.to_string_lossy().as_ref().into());
        Ok(reference)
    }

    fn check_configuration(&mut self, value: Thunk<'e>) -> Result<()> {
        for (name, value) in self.attributes(value, "nixConfig")? {
            let is_valid = match self.literal(value, &name)? {
                Data::String(_) | Data::Path(_) | Data::Int(_) | Data::Bool(_) => true,
                Data::List(elements) => {
                    let mut all = true;
                    for element in elements {
                        all &= matches!(self.evaluator.data(element)?, Data::String(_));
                    }
                    all
                }
                _ => false,
            };
            if !is_valid {
                return Err(wrong(&name, "a string, a boolean, an integer or a list of strings"));
            }
        }
        Ok(())
    }
}

impl Input {
    fn from_registry() -> Self {
        Self { reference: None, is_flake: true, follows: None, inputs: BTreeMap::new() }
    }
}

/// The reference to a flake in the registry.
fn registered(name: &str) -> Result<Reference> {
    if !is_identifier(name) {
        return Err(Error::Reference(name.to_owned()));
    }
    let mut reference = Reference::default();
    reference.set("type", "indirect".into());
    reference.set("id", name.into());
    Ok(reference)
}

fn wrong(name: &str, expected: &str) -> Error {
    Error::Flake(format!("'{name}' of a flake is not {expected}"))
}
