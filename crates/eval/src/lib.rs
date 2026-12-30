//! The Nix language.

mod attrs;
mod builtins;
mod code;
mod compile;
mod context;
mod error;
mod eval;
mod files;
mod path;
mod source;
mod stack;
mod symbol;
mod syntax;
mod thin;
mod value;

pub use bumpalo::Bump as Arena;
pub use error::{Error, ErrorKind};
pub use eval::Evaluator;
pub use files::Object;

use eval::Builder;
use source::Pos;
use std::{fmt::Write, path::Path};
use store::StorePath;
use symbol::sym;
use value::{Ref, Value};

/// What an evaluation knows of the machine.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The system that `builtins.currentSystem` names, such as `x86_64-linux`.
    pub system: String,
    /// The entries of `builtins.nixPath`: a prefix of names in `<…>`, and the path that it stands for.
    pub search_path: Vec<(String, String)>,
}

/// A value of the language that is computed when it is needed.
#[derive(Clone, Copy, Debug)]
pub struct Thunk<'e>(Ref<'e>);

impl<'e> Evaluator<'e> {
    /// The value of the expression `text`, in which relative paths start at `directory`.
    ///
    /// # Errors
    ///
    /// If the text is not an expression.
    pub fn expression(&mut self, text: &str, directory: &Path) -> Result<Thunk<'e>, Error> {
        let scope = attrs::Attrs::new(self.arena, &[]);
        self.load(None, text.as_bytes(), directory, scope).map(Thunk)
    }

    /// The value of the expression in the file `path`, or in `default.nix` in the directory `path`.
    ///
    /// # Errors
    ///
    /// If the file cannot be read or is not an expression.
    pub fn file(&mut self, path: &Path) -> Result<Thunk<'e>, Error> {
        self.import(path.as_os_str().as_encoded_bytes(), None).map(Thunk)
    }

    /// The attribute of `thunk` at `path`. A function on the way is called with an empty set, as by `nix-instantiate`.
    ///
    /// # Errors
    ///
    /// If the evaluation fails, or there is no such attribute.
    pub fn attribute(&mut self, thunk: Thunk<'e>, path: &[&str]) -> Result<Thunk<'e>, Error> {
        stack::with_large_stack(|| {
            let mut value = self.call_with_defaults(thunk.0)?;
            for name in path {
                let attrs = self.force_attrs(self.slot(value))?;
                let Some(slot) =
                    self.symbols.find(name.as_bytes()).and_then(|name| attrs.get(name))
                else {
                    error::bail!(Pos::NONE, "attribute '{name}' missing");
                };
                value = self.call_with_defaults(slot)?;
            }
            Ok(Thunk(self.slot(value)))
        })
    }

    /// The value in `slot`, called with an empty set if it is a function whose parameters have defaults.
    fn call_with_defaults(&mut self, slot: Ref<'e>) -> Result<Value<'e>, Error> {
        match self.force(slot)? {
            value @ Value::Lambda(id, _) if self.code.lambda(id).formals.is_some() => {
                self.call(value, &[self.slot(self.attrs(Vec::new()))], Pos::NONE)
            }
            value => Ok(value),
        }
    }

    /// The value as JSON, as `builtins.toJSON` gives it.
    ///
    /// # Errors
    ///
    /// If the evaluation fails, or the value contains a function.
    pub fn json(&mut self, thunk: Thunk<'e>) -> Result<String, Error> {
        stack::with_large_stack(|| {
            let value = self.force(thunk.0)?;
            let mut json = Builder::default();
            self.write_json(&mut json, value, Pos::NONE)?;
            Ok(String::from_utf8_lossy(&json.text).into_owned())
        })
    }

    /// The path of a derivation, which [`Self::objects`] has with all others that it needs.
    ///
    /// # Errors
    ///
    /// If the evaluation fails, or the value is no derivation.
    pub fn derivation_path(&mut self, thunk: Thunk<'e>) -> Result<StorePath, Error> {
        stack::with_large_stack(|| {
            let attrs = self.force_attrs(thunk.0)?;
            let Some(path) = attrs.get(sym::DRV_PATH) else {
                error::bail!(Pos::NONE, "the value is not a derivation");
            };
            let path = self.force_string(path)?;
            Ok(String::from_utf8_lossy(&path).parse()?)
        })
    }

    /// The store objects that the evaluation has made so far. None of them is written to the store.
    pub fn objects(&self) -> impl Iterator<Item = (&StorePath, &Object)> {
        self.files.objects.iter()
    }

    /// The message of `error`, with what led to it and the positions.
    #[must_use]
    pub fn report(&self, error: &Error) -> String {
        let mut report = format!("error: {error}");
        for frame in error.trace() {
            if !frame.message.is_empty() {
                write!(report, "\n  … {}", frame.message).expect("a string accepts all writes");
            }
            if let Some(location) = self.sources.locate(frame.pos) {
                write!(report, "\n    at {location}").expect("a string accepts all writes");
            }
        }
        report
    }
}
