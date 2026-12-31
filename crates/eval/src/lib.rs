//! The Nix language: a parser, a lazy evaluator and the builtin functions.
//!
//! An [`Evaluator`] turns expressions into [`Thunk`]s, and a thunk into JSON or the path of a derivation. The behaviour
//! is that of Nix 2.35. The derivations and files that an evaluation adds to the store are in memory until
//! [`Evaluator::write`] is called, or until the evaluation reads the output of a derivation that has to be built.
//!
//! ```
//! use eval::{Arena, Evaluator, Settings};
//! use std::path::Path;
//!
//! let arena = Arena::new();
//! let settings = Settings { system: "x86_64-linux".into(), ..Settings::default() };
//! let mut evaluator = Evaluator::new(&arena, settings)?;
//! let thunk = evaluator.expression("map (x: x * 2) [ 1 2 ]", Path::new("/"))?;
//! assert_eq!(evaluator.json(thunk)?, "[2,4]");
//! # Ok::<(), eval::Error>(())
//! ```
//!
//! # Structure
//!
//! | Module | Contents |
//! | --- | --- |
//! | `syntax` | The lexer and the parser, which return a syntax tree |
//! | `compile`, `code` | The compiler, and its output |
//! | `eval` | The evaluation of compiled code, and the conversions between values |
//! | `builtins` | The builtin functions, by subject |
//! | `value`, `attrs`, `context` | Values, attribute sets and string contexts |
//! | `files` | The files that an evaluation reads, and the store objects that it makes |
//! | `data`, `show` | Values for the callers of the evaluator, and as text |
//! | `symbol`, `source`, `error` | Interned names, positions and errors |
//! | `thin`, `stack` | Thin pointers into the arena, and the growth of the native stack |
//!
//! # Memory
//!
//! Everything that an evaluation allocates lives in one arena until the evaluation ends. Values, thunks and
//! environments are references into it, so they are `Copy`, and cycles, which every `let` and `rec` makes, need no
//! care.
//!
//! Nix allocates 0.5 GB in total to evaluate a minimal NixOS system and 0.2 GB for `firefox`, so nothing has to be
//! freed before the end. In a prototype with 18 million allocations of 1 GB, an arena took 0.7 s to 1.9 s, most of it
//! page faults. Reference counts took 0.5 s in their best case, where every allocation is freed at once and its memory
//! used again. But they leak cycles, and they need a write for each copy of a value and a destructor that doesn't
//! recurse. A tracing collector would need to find the roots on the native stack, or `unsafe` code throughout the
//! evaluator.
//!
//! A process that evaluates many configurations should have an arena for each of them.
//!
//! # Values
//!
//! A value takes 16 bytes: a tag, and a number or a pointer. Strings, lists, attribute sets and environments are thin
//! pointers to a header and a slice; `thin` implements them and is the only module with `unsafe` code.
//!
//! A slot is a mutable cell of 16 bytes with a value, a thunk, a call that is not evaluated yet, or a mark that its
//! evaluation has begun. A thunk is the number of an expression and an environment. To force a slot is to replace its
//! content by the mark, to evaluate, and to store the value. A slot that has the mark when it is forced depends on
//! itself, which is an infinite recursion. If the evaluation fails, the slot gets its thunk back, so that the next use
//! after a `tryEval` fails in the same way.
//!
//! # Attribute sets
//!
//! Names are interned as symbols of 32 bits. An attribute set is a slice of names, positions and slots that is sorted by
//! symbol. A lookup is a binary search, and `//` merges two slices. If the right operand is much smaller than the left
//! one, the result is the right slice with a reference to the left one. Functions such as `attrNames` sort by the text
//! of the names.
//!
//! # Compiled code
//!
//! The parser is written by hand: the lexer needs the state of the parser for strings, and precedence climbing suits
//! the operators. It returns a tree in a temporary arena. The compiler resolves each variable to the number of scopes
//! between its use and its definition and an index, so an environment is a slice of slots without names. It reports
//! undefined variables, combines attribute paths into nested sets, sorts the attributes of sets, and gives each constant
//! its slot. Only variables that a `with` defines are looked up by name.
//!
//! # String contexts
//!
//! The context of a string is a sorted slice of numbers of interned elements. A string without a context has a null
//! pointer. Most concatenations return the context of one operand.
//!
//! # Errors
//!
//! A position is an offset of 32 bits into the concatenation of all sources, as in rustc. It is converted to a file, a
//! line and a column only for a message, for `unsafeGetAttrPos` and for `__curPos`. An error collects the calls and
//! definitions around it while it returns. [`Evaluator::report`] displays them.
//!
//! # Recursion
//!
//! The evaluator recurses on the native stack, which grows on the heap when it is short. As in Nix, calls may
//! be nested 10,000 deep, so an infinite recursion of functions ends with an error. Calls in tail position count as well.
//! `foldl'` and `genericClosure` are loops and evaluate each accumulator and each key as they go, so their length is not
//! limited.
//!
//! # Differences from Nix
//!
//! - The fetchers and `getFlake` need [`Settings::sources`], which the crate `flake` implements. `fetchMercurial`
//!   returns an error.
//! - Content-addressed and impure derivations return an error.
//! - In a regular expression, collating symbols with a name such as `[[.hyphen.]]` are an error.
//! - `trace` prints only the type of a value that is not a string.

mod attrs;
mod builtins;
mod code;
mod compile;
mod context;
mod data;
mod error;
mod eval;
mod files;
mod home;
mod path;
mod show;
mod source;
mod stack;
mod symbol;
mod syntax;
mod thin;
mod value;

pub use builtins::split_name;
pub use bumpalo::Bump as Arena;
pub use data::{Data, Sources, Thunk};
pub use error::{Error, ErrorKind};
pub use eval::Evaluator;
pub use home::home_directory;

use context::Element;
use eval::Builder;
use source::Pos;
use std::{fmt::Write, path::Path, rc::Rc, sync::Arc};
use store::{Build, DerivingPath, Store, StorePath};
use symbol::sym;
use value::Value;

/// The version of Nix whose language this is, which `builtins.nixVersion` returns.
pub const NIX_VERSION: &str = "2.35.6";

/// What an evaluation knows of the machine.
#[derive(Clone, Debug, Default)]
pub struct Settings {
    /// The system that `builtins.currentSystem` names, such as `x86_64-linux`.
    pub system: String,
    /// The entries of `builtins.nixPath`: a prefix of names in `<…>`, and the path that it stands for.
    pub search_path: Vec<(String, String)>,
    /// The store whose objects the evaluation can use, and to which [`Evaluator::write`] adds. It is on this machine,
    /// as the evaluation reads its files. Without it, only store objects that the evaluation makes exist.
    pub store: Option<Arc<dyn Store>>,
    /// What builds a derivation if the evaluation reads its output (import from derivation). Its
    /// [`Build::store`] is `store` itself. Without it, reading an output that is not valid is an error.
    pub builder: Option<Arc<dyn Build>>,
    /// Whether the result depends on nothing but the expression: there is no current system, time, environment or
    /// search path, and only store objects that the evaluation makes or fetches can be read.
    pub is_pure: bool,
    /// What fetches sources and evaluates flakes. Without it, the builtin functions that need it return an error.
    pub sources: Option<Rc<dyn Sources>>,
}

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

    /// The attribute of `thunk` at `path`, unless a value on the way is no set or does not have it.
    ///
    /// # Errors
    ///
    /// If the evaluation of a value on the way fails.
    pub fn attribute(
        &mut self,
        thunk: Thunk<'e>,
        path: &[impl AsRef<str>],
    ) -> Result<Option<Thunk<'e>>, Error> {
        stack::with_large_stack(|| {
            let mut slot = thunk.0;
            for name in path {
                let Value::Attrs(attrs) = self.force(slot)? else { return Ok(None) };
                let name = self.symbols.find(name.as_ref().as_bytes());
                let Some(value) = name.and_then(|name| attrs.get(name)) else { return Ok(None) };
                slot = value;
            }
            Ok(Some(Thunk(slot)))
        })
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

    /// The text of a string, a path, or a set such as a derivation that stands for one, and what it refers to. A path is
    /// copied to the store by [`Self::write`].
    ///
    /// # Errors
    ///
    /// If the evaluation fails, or the value is something else.
    pub fn text(&mut self, thunk: Thunk<'e>) -> Result<(String, Vec<DerivingPath>), Error> {
        stack::with_large_stack(|| {
            let value = self.force(thunk.0)?;
            let text = self.coerce(value, eval::INTERPOLATE, Pos::NONE)?;
            let elements = self.contexts.elements(*text.header()).map(|element| match element {
                Element::Path(path) | Element::Closure(path) => {
                    DerivingPath::Constant(path.clone())
                }
                Element::Output(derivation, output) => DerivingPath::Output {
                    derivation: derivation.clone(),
                    output: output.to_string(),
                },
            });
            let elements = elements.collect();
            Ok((String::from_utf8_lossy(&text).into_owned(), elements))
        })
    }

    /// The path of a derivation. It is valid after [`Self::write`].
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

    /// What the store path that is the value of `thunk` comes from. The value is a string that refers to this path only,
    /// or another path, which is copied to the store by [`Self::write`].
    ///
    /// # Errors
    ///
    /// If the evaluation fails, or the value is something else.
    pub fn deriving_path(&mut self, thunk: Thunk<'e>) -> Result<DerivingPath, Error> {
        stack::with_large_stack(|| {
            let value = self.force(thunk.0)?;
            if let Value::Path(path) = value {
                return Ok(DerivingPath::Constant(self.copy_as_source(&path)?));
            }
            let text = self.coerce(value, eval::PATH_TEXT, Pos::NONE)?;
            let is_text = |path: &StorePath| path.to_string().as_bytes() == &*text;
            let elements: Vec<_> = self.contexts.elements(*text.header()).collect();
            match elements.as_slice() {
                [Element::Path(path)] if is_text(path) => {
                    return Ok(DerivingPath::Constant(path.clone()));
                }
                [Element::Output(derivation, output)] => {
                    let paths = self.files.derivation(derivation)?;
                    if paths.output_paths()?.get(&**output).is_some_and(is_text) {
                        let (derivation, output) = (derivation.clone(), output.to_string());
                        return Ok(DerivingPath::Output { derivation, output });
                    }
                }
                _ => {}
            }
            let text = String::from_utf8_lossy(&text);
            error::bail!(Pos::NONE, "the string '{text}' is not the store path that it refers to")
        })
    }

    /// Adds the derivations and files that the evaluation has made so far to the store, if it has one.
    ///
    /// # Errors
    ///
    /// If a file that the evaluation copied has changed since, or writing fails.
    pub fn write(&mut self) -> Result<(), Error> {
        Ok(self.files.write()?)
    }

    /// The message of `error`, with what led to it and the positions.
    #[must_use]
    pub fn report(&self, error: &Error) -> String {
        let mut report = format!("error: {error}");
        for frames in error.trace().chunk_by(PartialEq::eq) {
            let frame = &frames[0];
            if !frame.message.is_empty() {
                write!(report, "\n  … {}", frame.message).expect("a string accepts all writes");
            }
            if let Some(location) = self.sources.locate(frame.pos) {
                write!(report, "\n    at {location}").expect("a string accepts all writes");
            }
            if frames.len() > 1 {
                write!(report, "\n    {} times", frames.len())
                    .expect("a string accepts all writes");
            }
        }
        report
    }
}
