//! Values for the callers of the evaluator, and the builtin functions that a caller implements.

use crate::{
    Error, ErrorKind, Evaluator,
    attrs::Attribute,
    code::Expr,
    context::Element,
    error::Result,
    files::Object,
    path::as_path,
    source::Pos,
    stack,
    value::{Closure, Ref, State, Value},
};
use rustc_hash::FxHashSet;
use std::{
    fmt,
    path::{Path, PathBuf},
};
use store::StorePath;

/// A value of the language that is computed when it is needed.
#[derive(Clone, Copy, Debug)]
pub struct Thunk<'e>(pub(crate) Ref<'e>);

/// A value whose elements may not be computed yet.
#[derive(Clone, Debug)]
pub enum Data<'e> {
    /// `null`
    Null,
    /// A boolean.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A floating-point number.
    Float(f64),
    /// A string. Bytes that are not UTF-8 are replaced.
    String(String),
    /// A path.
    Path(PathBuf),
    /// A list.
    List(Vec<Thunk<'e>>),
    /// A set, whose names are in order.
    Attributes(Vec<(String, Thunk<'e>)>),
    /// A function, with the names of its parameters if it takes a set. It cannot be converted to a thunk.
    Function(Vec<String>),
}

/// The builtin functions that fetch sources and evaluate flakes.
///
/// The evaluator defines `fetchGit`, `fetchTarball`, `fetchTree`, `fetchurl`, `flakeRefToString`, `getFlake` and
/// `parseFlakeRef`, each with one parameter, and leaves their calls to [`Settings::sources`](crate::Settings).
pub trait Sources: fmt::Debug {
    /// Calls the builtin function `name`.
    ///
    /// # Errors
    ///
    /// If the call fails.
    fn call<'e>(
        &self,
        evaluator: &mut Evaluator<'e>,
        name: &str,
        argument: Thunk<'e>,
    ) -> Result<Thunk<'e>, Error>;
}

impl<'e> Evaluator<'e> {
    /// Evaluates `thunk`, but not the elements of a list or a set.
    ///
    /// # Errors
    ///
    /// If the evaluation fails.
    pub fn data(&mut self, thunk: Thunk<'e>) -> Result<Data<'e>> {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Ok(match stack::with_large_stack(|| self.force(thunk.0))? {
            Value::Null => Data::Null,
            Value::Bool(bool) => Data::Bool(bool),
            Value::Int(int) => Data::Int(int),
            Value::Float(float) => Data::Float(float),
            Value::String(string) => Data::String(text(&string)),
            Value::Path(path) => Data::Path(as_path(&path).to_owned()),
            Value::List(list) => Data::List(list.iter().map(|&slot| Thunk(slot)).collect()),
            Value::Attrs(attrs) => Data::Attributes(
                self.sorted(attrs)
                    .iter()
                    .map(|found| (text(self.symbols.name(found.name)), Thunk(found.value)))
                    .collect(),
            ),
            Value::Lambda(id, _) => Data::Function(
                self.code
                    .lambda(id)
                    .formals
                    .iter()
                    .flat_map(|formals| formals.formals)
                    .map(|formal| text(self.symbols.name(formal.name)))
                    .collect(),
            ),
            Value::Builtin(_) | Value::Partial(_) => Data::Function(Vec::new()),
        })
    }

    /// Whether `thunk` is a literal, a set or list of any expressions, or a function: what can be known without an
    /// evaluation.
    #[must_use]
    pub fn is_literal(&self, thunk: Thunk<'e>) -> bool {
        match thunk.0.get() {
            State::Value(_) => true,
            State::Thunk(Closure { id, .. }) => match self.code.expression(id) {
                Expr::Set(set) => set.dynamic.is_empty(),
                Expr::List(_) => true,
                _ => false,
            },
            State::Call(_) | State::Blackhole => false,
        }
    }

    /// The thunk of a value that is known.
    ///
    /// # Panics
    ///
    /// If `data` is a function.
    pub fn thunk(&mut self, data: Data<'e>) -> Thunk<'e> {
        let value = match data {
            Data::Null => Value::Null,
            Data::Bool(bool) => Value::Bool(bool),
            Data::Int(int) => Value::Int(int),
            Data::Float(float) => Value::Float(float),
            Data::String(text) => self.str(text.as_bytes()),
            Data::Path(path) => self.path(path.as_os_str().as_encoded_bytes()),
            Data::List(elements) => {
                self.list(&elements.iter().map(|element| element.0).collect::<Vec<_>>())
            }
            Data::Attributes(attributes) => {
                let attributes = attributes.into_iter().map(|(name, value)| Attribute {
                    name: self.symbols.intern(name.as_bytes()),
                    pos: Pos::NONE,
                    value: value.0,
                });
                let attributes = attributes.collect();
                self.attrs(attributes)
            }
            Data::Function(_) => panic!("a function has no literal"),
        };
        Thunk(self.slot(value))
    }

    /// The call of `function` with `argument`, which is evaluated when it is needed.
    #[must_use]
    pub fn call_later(&self, function: Thunk<'e>, argument: Thunk<'e>) -> Thunk<'e> {
        Thunk(self.lazy_call(function.0, &[argument.0]))
    }

    /// A string with the store path of a source, whose contents are at `files`, a path without a symbolic link. The
    /// evaluation may read it, also if it is pure.
    pub fn source(&mut self, path: &StorePath, files: &Path) -> Thunk<'e> {
        let object = Object::Copy { source: files.to_owned(), excluded: FxHashSet::default() };
        self.files.objects.entry(path.clone()).or_insert(object);
        let context = self.contexts.of([Element::Path(path.clone())]);
        Thunk(self.slot(self.str_with(path.to_string().as_bytes(), context)))
    }

    /// Whether the evaluation is pure; see [`Settings::is_pure`](crate::Settings).
    #[must_use]
    pub fn is_pure(&self) -> bool {
        self.settings.is_pure
    }
}

impl Error {
    /// An error of something that the evaluation called.
    pub fn other(error: impl fmt::Display) -> Self {
        Self::new(ErrorKind::Evaluation, Pos::NONE, error.to_string())
    }

    /// An error for a feature that is not supported.
    pub fn unsupported(what: impl fmt::Display) -> Self {
        Self::new(ErrorKind::Unsupported, Pos::NONE, format!("{what} is not supported"))
    }
}
