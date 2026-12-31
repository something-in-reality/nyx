//! The builtin functions and constants.

mod attrs;
mod context;
mod control;
mod derivation;
mod files;
mod json;
mod lists;
mod numbers;
mod regex;
mod strings;
pub use strings::split_name;
mod xml;

pub(crate) use xml::general;

pub(crate) use numbers::arithmetic;
pub(crate) use strings::Regexes;

use crate::{
    attrs::{Attribute, Attrs},
    error::{Result, bail},
    eval::Evaluator,
    path::as_path,
    source::Pos,
    symbol::sym,
    value::{List, Ref, State, Str, Value},
};

/// A builtin function.
#[derive(Debug)]
pub(crate) struct Builtin {
    pub(crate) name: &'static str,
    /// The number of arguments, of which there is at least one.
    pub(crate) arity: usize,
    /// Runs the function with `arity` arguments, called at a position.
    pub(crate) run: Run,
}

type Run = for<'e> fn(&mut Evaluator<'e>, &[Ref<'e>], Pos) -> Result<Value<'e>>;

const fn builtin(name: &'static str, arity: usize, run: Run) -> Builtin {
    Builtin { name, arity, run }
}

/// The builtins that are in scope without `builtins.`.
const GLOBAL: [&str; 22] = [
    "abort",
    "baseNameOf",
    "break",
    "builtins",
    "derivation",
    "derivationStrict",
    "dirOf",
    "false",
    "fetchGit",
    "fetchMercurial",
    "fetchTarball",
    "fetchTree",
    "fromTOML",
    "import",
    "isNull",
    "map",
    "null",
    "placeholder",
    "removeAttrs",
    "scopedImport",
    "throw",
    "toString",
];

/// Defines all builtins as attributes of `builtins` and as variables, most of which start with two underscores.
pub(crate) fn define(evaluator: &mut Evaluator<'_>) {
    let tables = [
        attrs::BUILTINS,
        context::BUILTINS,
        control::BUILTINS,
        derivation::BUILTINS,
        files::BUILTINS,
        json::BUILTINS,
        lists::BUILTINS,
        numbers::BUILTINS,
        strings::BUILTINS,
        xml::BUILTINS,
    ];
    let functions =
        tables.into_iter().flatten().map(|builtin| (builtin.name, Value::Builtin(builtin)));
    let impure = [
        ("currentSystem", evaluator.str(evaluator.settings.system.as_bytes())),
        ("currentTime", Value::Int(control::current_time())),
    ];
    let impure = impure.into_iter().filter(|_| !evaluator.settings.is_pure);
    let constants = [
        ("false", Value::Bool(false)),
        ("langVersion", Value::Int(6)),
        ("nixPath", evaluator.search_path()),
        ("nixVersion", evaluator.str(crate::NIX_VERSION.as_bytes())),
        ("null", Value::Null),
        ("storeDir", evaluator.str(store::STORE_DIR.as_bytes())),
        ("true", Value::Bool(true)),
    ];
    for (name, value) in functions.chain(constants).chain(impure).collect::<Vec<_>>() {
        evaluator.define(name, evaluator.slot(value));
    }
    // The set is complete when the first expression is evaluated.
    let builtins = evaluator.slot(Value::Null);
    evaluator.define("builtins", builtins);
    let text = include_bytes!("derivation.nix");
    let scope = Attrs::new(evaluator.arena, &[]);
    let derivation = evaluator
        .load(None, text, as_path(b"/"), scope)
        .expect("`derivation.nix` is an expression");
    evaluator.define("derivation", derivation);

    let variables: Vec<_> = evaluator.globals.iter().map(|(&name, &value)| (name, value)).collect();
    let attribute = |(variable, value)| {
        let name = evaluator.symbols.name(variable);
        let name = evaluator.symbols.intern(name.strip_prefix(b"__").unwrap_or(name));
        Attribute { name, pos: Pos::NONE, value }
    };
    let attributes = variables.into_iter().map(attribute).collect();
    builtins.set(State::Value(evaluator.attrs(attributes)));
}

impl<'e> Evaluator<'e> {
    fn define(&mut self, name: &str, slot: Ref<'e>) {
        let variable = if GLOBAL.contains(&name) || name == "true" {
            self.symbols.intern(name.as_bytes())
        } else {
            self.symbols.intern(format!("__{name}").as_bytes())
        };
        self.globals.insert(variable, slot);
    }

    /// Evaluates a set.
    pub(crate) fn force_attrs(&mut self, slot: Ref<'e>) -> Result<Attrs<'e>> {
        match self.force(slot)? {
            Value::Attrs(attrs) => Ok(attrs),
            other => bail!(Pos::NONE, "expected a set, found a {}", other.type_name()),
        }
    }

    pub(crate) fn force_list(&mut self, slot: Ref<'e>) -> Result<List<'e>> {
        match self.force(slot)? {
            Value::List(list) => Ok(list),
            other => bail!(Pos::NONE, "expected a list, found a {}", other.type_name()),
        }
    }

    pub(crate) fn force_int(&mut self, slot: Ref<'e>) -> Result<i64> {
        match self.force(slot)? {
            Value::Int(int) => Ok(int),
            other => bail!(Pos::NONE, "expected an int, found a {}", other.type_name()),
        }
    }

    pub(crate) fn force_bool(&mut self, slot: Ref<'e>) -> Result<bool> {
        match self.force(slot)? {
            Value::Bool(bool) => Ok(bool),
            other => bail!(Pos::NONE, "expected a bool, found a {}", other.type_name()),
        }
    }

    pub(crate) fn force_string(&mut self, slot: Ref<'e>) -> Result<Str<'e>> {
        match self.force(slot)? {
            Value::String(string) => Ok(string),
            other => bail!(Pos::NONE, "expected a string, found a {}", other.type_name()),
        }
    }

    /// Evaluates a string that refers to no store path.
    pub(crate) fn force_text(&mut self, slot: Ref<'e>) -> Result<&'e [u8]> {
        let string = self.force_string(slot)?;
        if string.header().is_some() {
            let text = String::from_utf8_lossy(&string).into_owned();
            bail!(Pos::NONE, "the string '{text}' cannot refer to a store path here");
        }
        Ok(string.as_slice())
    }

    /// Evaluates a function or a set that can be called.
    pub(crate) fn force_function(&mut self, slot: Ref<'e>) -> Result<Value<'e>> {
        match self.force(slot)? {
            value @ (Value::Lambda(..) | Value::Builtin(_) | Value::Partial(_)) => Ok(value),
            value @ Value::Attrs(attrs) if attrs.get(sym::FUNCTOR).is_some() => Ok(value),
            other => bail!(Pos::NONE, "expected a function, found a {}", other.type_name()),
        }
    }

    /// Calls a function that returns a boolean.
    fn test(&mut self, predicate: Value<'e>, arguments: &[Ref<'e>], pos: Pos) -> Result<bool> {
        match self.call(predicate, arguments, pos)? {
            Value::Bool(bool) => Ok(bool),
            other => {
                bail!(pos, "expected the function to return a bool, found a {}", other.type_name())
            }
        }
    }
}
