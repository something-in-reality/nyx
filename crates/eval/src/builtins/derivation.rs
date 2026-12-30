//! Derivations.

use super::{Builtin, builtin};
use crate::{
    Thunk,
    attrs::{Attribute, Attrs},
    context::{Context, Element},
    error::{Error, ErrorKind, Result, bail},
    eval::{Builder, Coercion, Evaluator},
    files::{Files, Object},
    source::Pos,
    symbol::{Symbol, sym},
    value::{Ref, Str, Value},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    rc::Rc,
};
use store::{Algorithm, ContentAddress, Derivation, Hash, Method, Outputs, StorePath};

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("derivationStrict", 1, |evaluator, args, pos| {
        let attrs = evaluator.force_attrs(args[0])?;
        let Some(name) = attrs.attribute(sym::NAME) else { bail!(pos, "attribute 'name' missing") };
        let text = evaluator.force_text(name.value)?;
        evaluator.derivation(attrs, text, pos).map_err(|error| {
            error.during(
                name.pos,
                format!("while evaluating the derivation '{}'", String::from_utf8_lossy(text)),
            )
        })
    }),
    builtin("fetchGit", 1, |evaluator, args, pos| evaluator.call_sources("fetchGit", args, pos)),
    builtin("fetchMercurial", 1, |_, _, pos| unsupported("'fetchMercurial'", pos)),
    builtin("fetchTarball", 1, |evaluator, args, pos| {
        evaluator.call_sources("fetchTarball", args, pos)
    }),
    builtin("fetchTree", 1, |evaluator, args, pos| evaluator.call_sources("fetchTree", args, pos)),
    builtin("fetchurl", 1, |evaluator, args, pos| evaluator.call_sources("fetchurl", args, pos)),
    builtin("flakeRefToString", 1, |evaluator, args, pos| {
        evaluator.call_sources("flakeRefToString", args, pos)
    }),
    builtin("getFlake", 1, |evaluator, args, pos| evaluator.call_sources("getFlake", args, pos)),
    builtin("parseFlakeRef", 1, |evaluator, args, pos| {
        evaluator.call_sources("parseFlakeRef", args, pos)
    }),
    builtin("placeholder", 1, |evaluator, args, _| {
        let output = String::from_utf8_lossy(evaluator.force_text(args[0])?);
        Ok(evaluator.str(store::placeholder(&output).as_bytes()))
    }),
];

fn unsupported<'e>(what: &str, pos: Pos) -> Result<Value<'e>> {
    Err(Error::new(ErrorKind::Unsupported, pos, format!("{what} is not supported")))
}

/// The text of an attribute of a derivation.
const ATTRIBUTE: Coercion = Coercion { any: true, copy: true };

/// The attributes that say which outputs a derivation has and how they are identified.
#[derive(Default)]
struct OutputAttributes {
    names: Option<Vec<String>>,
    hash: Option<String>,
    algorithm: Option<Algorithm>,
    recursive: bool,
}

impl OutputAttributes {
    /// Uses the attributes that are more than environment variables.
    fn set(
        &mut self,
        derivation: &mut Derivation,
        name: Symbol,
        value: Str<'_>,
        pos: Pos,
    ) -> Result<()> {
        let text = String::from_utf8_lossy(&value);
        match name {
            sym::BUILDER => derivation.builder = value.to_vec().into(),
            sym::SYSTEM => derivation.platform = value.to_vec().into(),
            sym::OUTPUT_HASH => self.hash = Some(text.into_owned()),
            sym::OUTPUT_HASH_ALGO if !text.is_empty() => self.algorithm = Some(text.parse()?),
            sym::OUTPUT_HASH_MODE => match &*text {
                "flat" => self.recursive = false,
                "recursive" | "nar" => self.recursive = true,
                _ => bail!(pos, "the output hash mode '{text}' is not supported"),
            },
            sym::OUTPUTS if self.names.is_none() => {
                self.names = Some(text.split_ascii_whitespace().map(str::to_owned).collect());
            }
            _ => {}
        }
        Ok(())
    }
}

impl<'e> Evaluator<'e> {
    fn call_sources(&mut self, name: &str, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
        let Some(sources) = self.settings.sources.clone() else {
            return unsupported(&format!("'{name}'"), pos);
        };
        let result = sources.call(self, name, Thunk(args[0])).map_err(|error| error.at(pos))?;
        self.force(result.0)
    }

    /// Makes the derivation that `attrs` describes, and returns its path and those of its outputs.
    fn derivation(&mut self, attrs: Attrs<'e>, name: &[u8], pos: Pos) -> Result<Value<'e>> {
        let flag = |evaluator: &mut Self, name| {
            attrs.get(name).map_or(Ok(false), |slot| evaluator.force_bool(slot))
        };
        let ignore_nulls = flag(self, sym::IGNORE_NULLS)?;
        let structured = flag(self, sym::STRUCTURED_ATTRS)?;
        if flag(self, sym::CONTENT_ADDRESSED)? || flag(self, sym::IMPURE)? {
            return unsupported("a content-addressed or impure derivation", pos);
        }

        let mut derivation = Derivation {
            name: String::from_utf8_lossy(name).into_owned(),
            outputs: Outputs::InputAddressed(BTreeMap::new()),
            input_derivations: BTreeMap::new(),
            input_sources: BTreeSet::new(),
            platform: b"".into(),
            builder: b"".into(),
            arguments: Vec::new(),
            environment: BTreeMap::new(),
        };
        let mut outputs = OutputAttributes::default();
        let mut context = None;
        let mut json = Builder::default();
        for attribute in self.sorted(attrs) {
            let during = |evaluator: &Self, error: Error| {
                let message = format!(
                    "while evaluating the attribute '{}'",
                    evaluator.symbols.display(attribute.name)
                );
                error.during(attribute.pos, message)
            };
            let value = self.force(attribute.value).map_err(|error| during(self, error))?;
            if attribute.name == sym::IGNORE_NULLS || (ignore_nulls && matches!(value, Value::Null))
            {
                continue;
            }
            if attribute.name == sym::ARGS {
                for argument in self.force_list(attribute.value)?.as_slice() {
                    let argument = self.force(argument).map_err(|error| during(self, error))?;
                    let argument = self
                        .coerce(argument, ATTRIBUTE, pos)
                        .map_err(|error| during(self, error))?;
                    context = self.contexts.union(context, *argument.header());
                    derivation.arguments.push(argument.to_vec().into());
                }
                continue;
            }
            if structured && attribute.name == sym::STRUCTURED_ATTRS {
                continue;
            }
            // The names of the outputs are a list in structured attributes.
            if structured && attribute.name == sym::OUTPUTS {
                let mut names = Vec::new();
                for name in self.force_list(attribute.value)?.as_slice() {
                    names.push(String::from_utf8_lossy(self.force_text(name)?).into_owned());
                }
                outputs.names = Some(names);
            }
            let text = if structured {
                json.text.push(if json.text.is_empty() { b'{' } else { b',' });
                super::json::write_string(
                    &mut json.text,
                    self.symbols.name(attribute.name),
                    attribute.pos,
                )?;
                json.text.push(b':');
                self.write_json(&mut json, value, attribute.pos)
                    .map_err(|error| during(self, error))?;
                match (attribute.name, value) {
                    (sym::BUILDER | sym::SYSTEM, _) | (_, Value::String(_)) => {
                        self.coerce(value, ATTRIBUTE, pos)?
                    }
                    _ => continue,
                }
            } else {
                let text =
                    self.coerce(value, ATTRIBUTE, pos).map_err(|error| during(self, error))?;
                context = self.contexts.union(context, *text.header());
                let name = self.symbols.name(attribute.name);
                derivation.environment.insert(name.into(), text.to_vec().into());
                text
            };
            outputs.set(&mut derivation, attribute.name, text, pos)?;
        }
        if structured {
            json.text.extend_from_slice(if json.text.is_empty() { b"{}" } else { b"}" });
            context = self.contexts.union(context, json.context);
            derivation.environment.insert(b"__json".into(), json.text.into());
        }
        if derivation.name.as_bytes().ends_with(b".drv") {
            bail!(pos, "the name of a derivation cannot end in '.drv'");
        }
        if derivation.builder.is_empty() {
            bail!(pos, "attribute 'builder' missing");
        }
        if derivation.platform.is_empty() {
            bail!(pos, "attribute 'system' missing");
        }
        self.add_inputs(&mut derivation, context)?;
        self.finish_derivation(derivation, outputs, pos)
    }

    /// Adds the store paths that `context` refers to as inputs.
    fn add_inputs(&mut self, derivation: &mut Derivation, context: Context<'e>) -> Result<()> {
        let mut closures = Vec::new();
        for element in self.contexts.elements(context) {
            match element {
                Element::Path(path) => {
                    derivation.input_sources.insert(path.clone());
                }
                Element::Output(path, output) => {
                    let outputs = derivation.input_derivations.entry(path.clone()).or_default();
                    outputs.insert(output.to_string());
                }
                Element::Closure(path) => closures.push(path.clone()),
            }
        }
        // All outputs of every derivation in a closure are inputs.
        let mut seen = BTreeSet::new();
        while let Some(path) = closures.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let input = read_derivation(&self.files, &path)?;
            let outputs = input.output_paths()?.into_keys().map(str::to_owned);
            derivation.input_derivations.entry(path.clone()).or_default().extend(outputs);
            derivation.input_sources.insert(path);
            derivation.input_sources.extend(input.input_sources);
            closures.extend(input.input_derivations.into_keys());
        }
        Ok(())
    }

    fn finish_derivation(
        &mut self,
        mut derivation: Derivation,
        attributes: OutputAttributes,
        pos: Pos,
    ) -> Result<Value<'e>> {
        let names = attributes.names.unwrap_or_else(|| vec!["out".to_owned()]);
        if names.is_empty() {
            bail!(pos, "a derivation has at least one output");
        }
        let unique: BTreeSet<_> = names.iter().map(String::as_str).collect();
        if unique.len() < names.len() || unique.contains("drv") || unique.contains("drvPath") {
            bail!(pos, "an output name is used twice or reserved");
        }
        let files = &self.files;
        let read = |path: &StorePath| read_derivation(files, path);
        if let Some(hash) = attributes.hash {
            if names != ["out"] {
                bail!(pos, "a derivation with a fixed output has no other output than 'out'");
            }
            let hash = match attributes.algorithm {
                Some(algorithm) if hash.is_empty() => {
                    Hash::from_bytes(algorithm, &vec![0; algorithm.size()])
                        .expect("the size of the algorithm")
                }
                algorithm => Hash::parse(&hash, algorithm)?,
            };
            let method = if attributes.recursive { Method::Nar } else { Method::Flat };
            derivation.set_outputs(Outputs::Fixed(ContentAddress { method, hash }))?;
        } else {
            let paths = self.modulo.output_paths(&derivation, unique, read)?;
            derivation.set_outputs(Outputs::InputAddressed(paths))?;
        }
        let path = self.modulo.insert(&derivation, read)?;

        let mut fields = Vec::new();
        for (output, output_path) in derivation.output_paths()? {
            let context = self.contexts.of([Element::Output(path.clone(), Rc::from(output))]);
            fields.push((
                output.to_owned(),
                self.str_with(output_path.to_string().as_bytes(), context),
            ));
        }
        let context = self.contexts.of([Element::Closure(path.clone())]);
        fields.push(("drvPath".to_owned(), self.str_with(path.to_string().as_bytes(), context)));
        self.files.objects.entry(path).or_insert_with(|| Object::Derivation(Box::new(derivation)));
        let mut attributes = Vec::new();
        for (name, value) in fields {
            let name = self.symbols.intern(name.as_bytes());
            attributes.push(Attribute { name, pos: Pos::NONE, value: self.slot(value) });
        }
        Ok(self.attrs(attributes))
    }
}

/// The derivation at `path`, which the evaluation made or the store has.
fn read_derivation(files: &Files, path: &StorePath) -> store::Result<Derivation> {
    if let Some(Object::Derivation(derivation)) = files.objects.get(path) {
        return Ok((**derivation).clone());
    }
    let file = path.to_string();
    let contents =
        fs::read(&file).map_err(|source| store::Error::Io { path: file.into(), source })?;
    Derivation::parse(path.derivation_name().unwrap_or_default(), &contents)
}
