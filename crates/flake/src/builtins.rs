//! The builtin functions.

use std::collections::BTreeMap;

use eval::{Data, Evaluator, Sources, Thunk};
use jiff::Timestamp;
use store::{Algorithm, Encoding, Hash};

use crate::{Attribute, Error, Flakes, LockOptions, Reference, Result, fetch::Source};

/// The length of `shortRev`.
const SHORT_REV: usize = 7;

const NO_REV: &str = "0000000000000000000000000000000000000000";

impl Sources for Flakes {
    fn call<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        name: &str,
        argument: Thunk<'e>,
    ) -> Result<Thunk<'e>, eval::Error> {
        let argument = evaluator.data(argument)?;
        Ok(match name {
            "fetchGit" => self.fetch_git(evaluator, argument),
            "fetchTarball" => self.fetch_url(evaluator, argument, true),
            "fetchTree" => self.fetch_tree(evaluator, argument),
            "fetchurl" => self.fetch_url(evaluator, argument, false),
            "flakeRefToString" => {
                let Data::Attributes(attributes) = argument else {
                    return Err(Error::Argument("a set").into());
                };
                let reference = Reference::from_attributes(to_attributes(evaluator, attributes)?)?;
                Ok(evaluator.thunk(Data::String(reference.to_string())))
            }
            "getFlake" => self.get_flake(evaluator, argument),
            "parseFlakeRef" => {
                let reference = Reference::parse(&to_text(argument)?)?;
                Ok(attributes(evaluator, &reference))
            }
            name => Err(Error::Unsupported(format!("'{name}'"))),
        }?)
    }
}

impl Flakes {
    fn get_flake<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        argument: Data<'e>,
    ) -> Result<Thunk<'e>> {
        let reference = Reference::parse(&to_text(argument)?)?;
        let is_final = evaluator.is_pure();
        if is_final && !reference.is_locked() {
            return Err(Error::Unlocked(reference.to_string()));
        }
        let options = LockOptions { is_final, ..LockOptions::default() };
        Ok(self.get(evaluator, &reference, &options)?.outputs)
    }

    fn fetch_tree<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        argument: Data<'e>,
    ) -> Result<Thunk<'e>> {
        let reference = match argument {
            Data::Attributes(attributes) => {
                let mut attributes = to_attributes(evaluator, attributes)?;
                if attributes.contains_key("name") {
                    return Err(Error::Attribute {
                        name: "name".to_owned(),
                        kind: "fetchTree".to_owned(),
                    });
                }
                if attributes.get("type") == Some(&"git".into()) {
                    attributes.entry("shallow".to_owned()).or_insert(Attribute::Bool(true));
                }
                Reference::from_attributes(attributes)?
            }
            argument => Reference::parse(&to_text(argument)?)?,
        };
        let source = self.fetch_allowed(evaluator, &reference)?;
        Ok(source_info(evaluator, &source))
    }

    fn fetch_git<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        argument: Data<'e>,
    ) -> Result<Thunk<'e>> {
        let mut attributes = match argument {
            Data::Attributes(attributes) => to_attributes(evaluator, attributes)?,
            argument => BTreeMap::from([("url".to_owned(), Attribute::String(to_text(argument)?))]),
        };
        attributes.insert("type".to_owned(), "git".into());
        let has_submodules = attributes.get("submodules") == Some(&Attribute::Bool(true));
        attributes.entry("exportIgnore".to_owned()).or_insert(Attribute::Bool(!has_submodules));
        let reference = Reference::from_attributes(attributes)?;
        let mut source = self.fetch_allowed(evaluator, &reference)?;
        source.locked.0.entry("rev".to_owned()).or_insert(NO_REV.into());
        source.locked.0.entry("revCount".to_owned()).or_insert(Attribute::Int(0));
        Ok(source_info(evaluator, &source))
    }

    fn fetch_allowed(&self, evaluator: &Evaluator<'_>, reference: &Reference) -> Result<Source> {
        if evaluator.is_pure() && !reference.is_locked() {
            return Err(Error::Unlocked(reference.to_string()));
        }
        self.fetcher.fetch(reference)
    }

    /// Fetches a file, or the contents of an archive.
    fn fetch_url<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        argument: Data<'e>,
        is_archive: bool,
    ) -> Result<Thunk<'e>> {
        let (mut url, mut name, mut hash) = (None, None, None);
        match argument {
            Data::Attributes(attributes) => {
                for (attribute, value) in attributes {
                    let text = to_text(evaluator.data(value)?)?;
                    match attribute.as_str() {
                        "url" => url = Some(text),
                        "name" => name = Some(text),
                        "sha256" => hash = Some(text),
                        _ => return Err(Error::MissingAttribute(attribute)),
                    }
                }
            }
            argument => url = Some(to_text(argument)?),
        }
        let url = url.ok_or_else(|| Error::MissingAttribute("url".to_owned()))?;
        let hash = hash
            .filter(|hash| !hash.is_empty())
            .map(|hash| Hash::parse(&hash, Some(Algorithm::Sha256)))
            .transpose()?;
        if hash.is_none() && evaluator.is_pure() {
            return Err(Error::Unlocked(url));
        }
        let (path, files) = if is_archive {
            let mut attributes = BTreeMap::from([
                ("type".to_owned(), "tarball".into()),
                ("url".to_owned(), Attribute::String(url)),
            ]);
            attributes.extend(name.map(|name| ("name".to_owned(), Attribute::String(name))));
            let hash = hash.map(|hash| Attribute::String(hash.encode(Encoding::Sri)));
            if let Some(hash) = hash {
                attributes.insert("narHash".to_owned(), hash);
                attributes.insert("__final".to_owned(), Attribute::Bool(true));
            }
            let source = self.fetcher.fetch(&Reference::from_attributes(attributes)?)?;
            (source.path, source.files)
        } else {
            let base = url.rsplit('/').next().unwrap_or_default().to_owned();
            self.fetcher.fetch_file(&url, &name.unwrap_or(base), hash)?
        };
        Ok(evaluator.source(&path, &files))
    }
}

/// The set that `fetchTree` returns.
pub(crate) fn source_info<'e>(evaluator: &mut Evaluator<'e>, source: &Source) -> Thunk<'e> {
    let locked = &source.locked;
    let mut attributes = BTreeMap::new();
    for name in ["dirtyRev", "dirtyShortRev", "lastModified", "narHash", "rev", "revCount"] {
        if let Some(value) = locked.0.get(name) {
            attributes.insert(name, value.clone());
        }
    }
    if let Some(rev) = locked.text("rev") {
        attributes.insert("shortRev", rev.get(..SHORT_REV).unwrap_or(rev).into());
    }
    if let Some(&Attribute::Int(seconds)) = locked.0.get("lastModified") {
        let time = i64::try_from(seconds).ok().and_then(|time| Timestamp::from_second(time).ok());
        let date = time.unwrap_or(Timestamp::MAX).strftime("%Y%m%d%H%M%S").to_string();
        attributes.insert("lastModifiedDate", Attribute::String(date));
    }
    if locked.kind() == "git" {
        attributes.insert("submodules", Attribute::Bool(locked.flag("submodules")));
    }
    let attributes = attributes.into_iter();
    let mut attributes: Vec<_> =
        attributes.map(|(name, value)| (name.to_owned(), to_thunk(evaluator, &value))).collect();
    attributes.push(("outPath".to_owned(), evaluator.source(&source.path, &source.files)));
    evaluator.thunk(Data::Attributes(attributes))
}

/// A reference as a set.
pub(crate) fn attributes<'e>(evaluator: &mut Evaluator<'e>, reference: &Reference) -> Thunk<'e> {
    let attributes = reference.0.iter();
    let attributes =
        attributes.map(|(name, value)| (name.clone(), to_thunk(evaluator, value))).collect();
    evaluator.thunk(Data::Attributes(attributes))
}

fn to_thunk<'e>(evaluator: &mut Evaluator<'e>, value: &Attribute) -> Thunk<'e> {
    evaluator.thunk(match value {
        Attribute::Bool(bool) => Data::Bool(*bool),
        Attribute::Int(int) => Data::Int(i64::try_from(*int).unwrap_or(i64::MAX)),
        Attribute::String(text) => Data::String(text.clone()),
    })
}

fn to_attributes<'e>(
    evaluator: &mut Evaluator<'e>,
    attributes: Vec<(String, Thunk<'e>)>,
) -> Result<BTreeMap<String, Attribute>> {
    let attribute = |(name, value)| {
        let value = match evaluator.data(value)? {
            Data::Bool(bool) => Attribute::Bool(bool),
            Data::Int(int) => {
                Attribute::Int(int.try_into().map_err(|_| Error::Argument("a positive number"))?)
            }
            value => Attribute::String(to_text(value)?),
        };
        Ok((name, value))
    };
    attributes.into_iter().map(attribute).collect()
}

fn to_text(value: Data<'_>) -> Result<String> {
    match value {
        Data::String(text) => Ok(text),
        Data::Path(path) => Ok(path.to_string_lossy().into_owned()),
        _ => Err(Error::Argument("a string")),
    }
}
