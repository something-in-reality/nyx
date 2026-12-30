//! Files, paths and their copies in the store.

use super::{Builtin, builtin};
use crate::{
    attrs::Attribute,
    context::Element,
    error::{Error, ErrorKind, Result, bail},
    eval::{Evaluator, PATH_TEXT},
    files::{FETCHURL, Kind, Object, Place, store_path},
    path::{as_path, normalize},
    source::Pos,
    symbol::sym,
    value::{Ref, Str, Value},
};
use rustc_hash::FxHashSet;
use std::{collections::BTreeSet, os::unix::ffi::OsStrExt, path::Path};
use store::{Algorithm, ContentAddress, Hash, Hasher, Method, StorePath, nar};

pub(super) const BUILTINS: &[Builtin] = &[
    builtin("baseNameOf", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let path = evaluator.coerce(value, PATH_TEXT, pos)?;
        let text = path.strip_suffix(b"/").unwrap_or(&path);
        let start = memchr::memrchr(b'/', text).map_or(0, |slash| slash + 1);
        Ok(evaluator.str_with(&text[start..], *path.header()))
    }),
    builtin("dirOf", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let path = evaluator.coerce(value, PATH_TEXT, pos)?;
        let directory = match memchr::memrchr(b'/', &path) {
            None => &b"."[..],
            Some(0) => b"/",
            Some(slash) => &path[..slash],
        };
        Ok(match value {
            Value::Path(_) => evaluator.path(directory),
            _ => evaluator.str_with(directory, *path.header()),
        })
    }),
    builtin("filterSource", 2, |evaluator, args, pos| {
        let source = evaluator.path_argument(args[1], pos)?;
        let filter = evaluator.force_function(args[0])?;
        let copy = Copy { filter: Some(filter), ..Copy::new(&source) };
        let copy = evaluator.make_copy(&copy, pos)?;
        Ok(evaluator.store_path_value(copy))
    }),
    builtin("findFile", 2, find_file),
    builtin("hashFile", 2, |evaluator, args, pos| {
        let algorithm = evaluator.algorithm(args[0])?;
        let path = evaluator.path_argument(args[1], pos)?;
        let hash = Hash::of(algorithm, evaluator.files.read(&path)?);
        Ok(evaluator.str(hash.encode(store::Encoding::Base16).as_bytes()))
    }),
    builtin("path", 1, path),
    builtin("pathExists", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let text = evaluator.coerce(value, PATH_TEXT, pos)?;
        let path = evaluator.readable_path(text, pos)?;
        if evaluator.files.is_forbidden(&path)? {
            return Ok(Value::Bool(false));
        }
        let is_directory = text.ends_with(b"/") || text.ends_with(b"/.");
        let exists = if is_directory {
            evaluator.files.is_directory(&path)?
        } else {
            evaluator.files.kind(&path)?.is_some()
        };
        Ok(Value::Bool(exists))
    }),
    builtin("readDir", 1, |evaluator, args, pos| {
        let path = evaluator.path_argument(args[0], pos)?;
        let mut attributes = Vec::new();
        for (name, kind) in evaluator.files.entries(&path)? {
            let value = evaluator.slot(evaluator.str(kind.name().as_bytes()));
            attributes.push(Attribute {
                name: evaluator.symbols.intern(&name),
                pos: Pos::NONE,
                value,
            });
        }
        Ok(evaluator.attrs(attributes))
    }),
    builtin("readFile", 1, |evaluator, args, pos| {
        let path = evaluator.path_argument(args[0], pos)?;
        let contents = evaluator.files.read(&path)?;
        if memchr::memchr(0, &contents).is_some() {
            bail!(
                pos,
                "'{}' contains a null byte, which a string cannot have",
                String::from_utf8_lossy(&path)
            );
        }
        let references = evaluator.files.references_in(&path, &contents)?;
        let context = evaluator.contexts.of(references.into_iter().map(Element::Path));
        Ok(evaluator.str_with(&contents, context))
    }),
    builtin("readFileType", 1, |evaluator, args, pos| {
        let path = evaluator.path_argument(args[0], pos)?;
        match evaluator.files.kind(&path)? {
            Some(kind) => Ok(evaluator.str(kind.name().as_bytes())),
            None => bail!(pos, "'{}' does not exist", String::from_utf8_lossy(&path)),
        }
    }),
    builtin("storePath", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let text = evaluator.coerce(value, PATH_TEXT, pos)?;
        let path = evaluator.files.canonicalize(&absolute(text, pos)?)?;
        if evaluator.settings.is_pure {
            bail!(pos, "a pure evaluation cannot use 'storePath'");
        }
        let object = store_path(&path)?.0;
        if !evaluator.files.is_valid(&object)? {
            bail!(pos, "'{object}' is not in the store");
        }
        let context = evaluator.contexts.of([Element::Path(object)]);
        let context = evaluator.contexts.union(*text.header(), context);
        Ok(evaluator.str_with(&path, context))
    }),
    builtin("toFile", 2, to_file),
    builtin("toPath", 1, |evaluator, args, pos| {
        let value = evaluator.force(args[0])?;
        let text = evaluator.coerce(value, PATH_TEXT, pos)?;
        Ok(evaluator.str_with(&absolute(text, pos)?, *text.header()))
    }),
];

/// What to copy to the store, and how.
struct Copy<'p, 'e> {
    source: &'p [u8],
    name: Vec<u8>,
    filter: Option<Value<'e>>,
    method: Method,
    /// The hash that the copy must have.
    hash: Option<Hash>,
}

impl<'p> Copy<'p, '_> {
    fn new(source: &'p [u8]) -> Self {
        let name =
            as_path(source).file_name().map_or(&b"source"[..], |name| name.as_encoded_bytes());
        Self { source, name: name.to_vec(), filter: None, method: Method::Nar, hash: None }
    }
}

impl<'e> Evaluator<'e> {
    /// The entries of `nixPath`.
    pub(super) fn search_path(&self) -> Value<'e> {
        let entry = |(prefix, path): &(String, String)| {
            let fields = [
                (sym::PATH, self.str(path.as_bytes())),
                (sym::PREFIX, self.str(prefix.as_bytes())),
            ];
            self.slot(self.record(fields))
        };
        self.list(&self.settings.search_path.iter().map(entry).collect::<Vec<_>>())
    }

    /// The path that `text` gives, unless it is in an output that is not built.
    fn readable_path(&self, text: Str<'e>, pos: Pos) -> Result<Vec<u8>> {
        let path = absolute(text, pos)?;
        let from_derivation = self
            .contexts
            .elements(*text.header())
            .any(|element| matches!(element, Element::Output(..)));
        if from_derivation
            && let Ok((output, _)) = store_path(&path)
            && !self.files.is_valid(&output)?
        {
            let message =
                format!("'{output}' is not built, and import from derivation is not supported");
            return Err(Error::new(ErrorKind::Unsupported, pos, message));
        }
        Ok(path)
    }

    /// Evaluates a path whose contents are needed.
    pub(super) fn path_argument(&mut self, slot: Ref<'e>, pos: Pos) -> Result<Vec<u8>> {
        let value = self.force(slot)?;
        let text = self.coerce(value, PATH_TEXT, pos)?;
        self.readable_path(text, pos)
    }

    /// The store path of a copy of `path`.
    pub(crate) fn copy_to_store(&mut self, path: &[u8]) -> Result<StorePath> {
        if let Some(copy) = self.files.copies.get(path) {
            return Ok(copy.clone());
        }
        let copy = self.make_copy(&Copy::new(path), Pos::NONE)?;
        self.files.copies.insert(path.to_vec(), copy.clone());
        Ok(copy)
    }

    fn make_copy(&mut self, copy: &Copy<'_, 'e>, pos: Pos) -> Result<StorePath> {
        // The name may be that of a store path itself, but the source is what the evaluation can read.
        let source = match self.files.kind(copy.source)? {
            Some(Kind::Symlink) => copy.source.to_vec(),
            _ => self.files.canonicalize(copy.source)?,
        };
        let Ok(name) = str::from_utf8(&copy.name) else {
            bail!(pos, "'{}' is no name of a store path", String::from_utf8_lossy(&copy.name));
        };
        let algorithm = copy.hash.map_or(Algorithm::Sha256, |hash| hash.algorithm());
        let files = match self.files.place(&source)? {
            Place::Disk(files) => files.into_owned(),
            Place::Memory(contents) => {
                // A file that the evaluation made.
                let hash = match copy.method {
                    Method::Nar => Hash::of(algorithm, nar::of_file(&contents)),
                    _ => Hash::of(algorithm, &contents),
                };
                let object =
                    Object::Text { contents: contents.into_owned(), references: BTreeSet::new() };
                return self.finish_copy(copy, name, hash, object, pos);
            }
            _ => bail!(pos, "'{}' cannot be read", String::from_utf8_lossy(copy.source)),
        };
        let mut excluded = FxHashSet::default();
        let hash = if copy.method == Method::Nar {
            let mut hasher = Hasher::new(algorithm);
            let filter = |file: &Path, file_type| -> Result<bool> {
                let inner = file.strip_prefix(&files).unwrap_or(file).as_os_str().as_bytes();
                if matches!(self.files.place(&[&*source, b"/", inner].concat())?, Place::Nowhere) {
                    excluded.insert(file.to_owned());
                    return Ok(false);
                }
                let Some(filter) = copy.filter else { return Ok(true) };
                // The filter sees the path as it was given.
                let seen = self.slot(self.str(&[copy.source, b"/", inner].concat()));
                let kind = self.slot(self.str(Kind::from(file_type).name().as_bytes()));
                let keep = self.test(filter, &[seen, kind], pos)?;
                if !keep {
                    excluded.insert(file.to_owned());
                }
                Ok(keep)
            };
            nar::dump_filtered(&files, filter, &mut hasher)?;
            hasher.finish()
        } else {
            Hash::of(algorithm, self.files.read(copy.source)?)
        };
        self.finish_copy(copy, name, hash, Object::Copy { source: files, excluded }, pos)
    }

    /// Adds a copy with the given hash to the objects.
    fn finish_copy(
        &mut self,
        copy: &Copy<'_, 'e>,
        name: &str,
        hash: Hash,
        object: Object,
        pos: Pos,
    ) -> Result<StorePath> {
        if copy.hash.is_some_and(|expected| expected != hash) {
            bail!(
                pos,
                "the copy of '{}' has the hash {hash}",
                String::from_utf8_lossy(copy.source)
            );
        }
        let address = ContentAddress { method: copy.method, hash };
        let path = StorePath::from_contents(name, &address, &BTreeSet::new())?;
        self.files.objects.entry(path.clone()).or_insert(object);
        Ok(path)
    }

    /// The text of a store path that exists, with the path as its context.
    fn store_path_value(&mut self, path: StorePath) -> Value<'e> {
        let text = path.to_string();
        let context = self.contexts.of([Element::Path(path)]);
        self.str_with(text.as_bytes(), context)
    }
}

/// The normal form of `text`, which is an absolute path.
fn absolute(text: Str<'_>, pos: Pos) -> Result<Vec<u8>> {
    if text.starts_with(b"/") {
        return Ok(normalize(&text));
    }
    bail!(pos, "the string '{}' is not an absolute path", String::from_utf8_lossy(&text))
}

fn path<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let attrs = evaluator.force_attrs(args[0])?;
    let Some(source) = attrs.get(sym::PATH) else { bail!(pos, "attribute 'path' missing") };
    let source = evaluator.path_argument(source, pos)?;
    let mut copy = Copy::new(&source);
    for attribute in attrs.iter() {
        match attribute.name {
            sym::PATH => {}
            sym::NAME => copy.name = evaluator.force_text(attribute.value)?.to_vec(),
            sym::FILTER => copy.filter = Some(evaluator.force_function(attribute.value)?),
            sym::RECURSIVE => {
                copy.method =
                    if evaluator.force_bool(attribute.value)? { Method::Nar } else { Method::Flat };
            }
            sym::SHA256 => {
                let hash = String::from_utf8_lossy(evaluator.force_text(attribute.value)?);
                copy.hash = Some(Hash::parse(&hash, Some(Algorithm::Sha256))?);
            }
            other => bail!(pos, "unexpected attribute '{}'", evaluator.symbols.display(other)),
        }
    }
    let copy = evaluator.make_copy(&copy, pos)?;
    Ok(evaluator.store_path_value(copy))
}

fn to_file<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let name = String::from_utf8_lossy(evaluator.force_text(args[0])?);
    let contents = evaluator.force_string(args[1])?;
    let mut references = BTreeSet::new();
    for element in evaluator.contexts.elements(*contents.header()) {
        match element {
            Element::Path(path) => references.insert(path.clone()),
            Element::Closure(path) | Element::Output(path, _) => {
                bail!(
                    pos,
                    "the file '{name}' refers to the derivation '{path}', which `toFile` does not support"
                )
            }
        };
    }
    let address =
        ContentAddress { method: Method::Text, hash: Hash::of(Algorithm::Sha256, &*contents) };
    let path = StorePath::from_contents(&name, &address, &references)?;
    let object = Object::Text { contents: contents.to_vec(), references };
    evaluator.files.objects.entry(path.clone()).or_insert(object);
    Ok(evaluator.store_path_value(path))
}

/// Finds a file in the entries of a search path. The rest of a name after the prefix of an entry is appended to its
/// path.
fn find_file<'e>(evaluator: &mut Evaluator<'e>, args: &[Ref<'e>], pos: Pos) -> Result<Value<'e>> {
    let name = evaluator.force_text(args[1])?;
    for entry in evaluator.force_list(args[0])?.as_slice() {
        let entry = evaluator.force_attrs(entry)?;
        let prefix =
            entry.get(sym::PREFIX).map_or(Ok(&b""[..]), |prefix| evaluator.force_text(prefix))?;
        let rest = match name.strip_prefix(prefix) {
            Some(rest) if prefix.is_empty() || rest.is_empty() || rest.starts_with(b"/") => rest,
            _ => continue,
        };
        let Some(path) = entry.get(sym::PATH) else { bail!(pos, "attribute 'path' missing") };
        let path = evaluator.force(path)?;
        let path = evaluator.coerce(path, PATH_TEXT, pos)?;
        if !path.starts_with(b"/") {
            continue;
        }
        let file = normalize(&[&*path, b"/", rest].concat());
        if evaluator.files.kind(&file)?.is_some() {
            return Ok(evaluator.path(&evaluator.files.canonicalize(&file)?));
        }
    }
    if name == b"nix/fetchurl.nix" {
        return Ok(evaluator.path(FETCHURL));
    }
    let message = format!("'{}' is not in the search path", String::from_utf8_lossy(name));
    Err(Error::new(ErrorKind::Thrown, pos, message))
}
