//! Interned names of variables and attributes.

use crate::{
    thin::Thin,
    value::{Ref, State, Str, Value},
};
use bumpalo::Bump;
use rustc_hash::FxHashMap;
use std::{cell::Cell, fmt};

/// An interned name. The order of symbols is the order in which they were interned, not that of their text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Symbol(u32);

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Symbol({})", self.0)
    }
}

/// The names of all symbols of an evaluation.
#[derive(Debug)]
pub(crate) struct Symbols<'e> {
    arena: &'e Bump,
    /// The text of each symbol, and a slot with the text as a value.
    names: Vec<(Str<'e>, Ref<'e>)>,
    indices: FxHashMap<&'e [u8], Symbol>,
}

impl<'e> Symbols<'e> {
    pub(crate) fn new(arena: &'e Bump) -> Self {
        let mut symbols = Self { arena, names: Vec::new(), indices: FxHashMap::default() };
        for name in sym::NAMES {
            symbols.intern(name.as_bytes());
        }
        symbols
    }

    pub(crate) fn intern(&mut self, name: &[u8]) -> Symbol {
        if let Some(&symbol) = self.indices.get(name) {
            return symbol;
        }
        let symbol = Symbol(u32::try_from(self.names.len()).expect("fewer than 2^32 names"));
        let name = Thin::new(self.arena, None, name);
        let slot = self.arena.alloc(Cell::new(State::Value(Value::String(name))));
        self.names.push((name, slot));
        self.indices.insert(name.as_slice(), symbol);
        symbol
    }

    /// The symbol of `name` if some expression or value has used it.
    pub(crate) fn find(&self, name: &[u8]) -> Option<Symbol> {
        self.indices.get(name).copied()
    }

    pub(crate) fn name(&self, symbol: Symbol) -> &'e [u8] {
        self.names[symbol.0 as usize].0.as_slice()
    }

    /// The name of `symbol` as a value.
    pub(crate) fn slot(&self, symbol: Symbol) -> Ref<'e> {
        self.names[symbol.0 as usize].1
    }

    /// The name of `symbol` for a message.
    pub(crate) fn display(&self, symbol: Symbol) -> impl fmt::Display + use<'e> {
        String::from_utf8_lossy(self.name(symbol))
    }
}

macro_rules! symbols {
    ($($constant:ident $name:literal,)*) => {
        /// The symbols that the evaluator itself uses.
        pub(crate) mod sym {
            use super::Symbol;

            pub(super) const NAMES: &[&str] = &[$($name),*];

            #[expect(non_camel_case_types, clippy::upper_case_acronyms, reason = "named as the constants below")]
            enum Index { $($constant),* }

            $(pub(crate) const $constant: Symbol = Symbol(Index::$constant as u32);)*
        }
    };
}

symbols! {
    ALL_OUTPUTS "allOutputs",
    ARGS "args",
    BODY "body",
    BUILDER "builder",
    COLUMN "column",
    CONTENT_ADDRESSED "__contentAddressed",
    CURRENT_POSITION "__curPos",
    DIV "__div",
    DRV_PATH "drvPath",
    FILE "file",
    FILTER "filter",
    FIND_FILE "__findFile",
    FUNCTOR "__functor",
    HASH "hash",
    HASH_ALGO "hashAlgo",
    IGNORE_NULLS "__ignoreNulls",
    IMPURE "__impure",
    KEY "key",
    LESS_THAN "__lessThan",
    LINE "line",
    MUL "__mul",
    NAME "name",
    NIX_PATH "__nixPath",
    OPERATOR "operator",
    OUT_PATH "outPath",
    OUTPUT_HASH "outputHash",
    OUTPUT_HASH_ALGO "outputHashAlgo",
    OUTPUT_HASH_MODE "outputHashMode",
    OUTPUTS "outputs",
    OVERRIDES "__overrides",
    PATH "path",
    PREFIX "prefix",
    RECURSIVE "recursive",
    RIGHT "right",
    SHA256 "sha256",
    START_SET "startSet",
    STRUCTURED_ATTRS "__structuredAttrs",
    SUB "__sub",
    SUCCESS "success",
    SYSTEM "system",
    TO_HASH_FORMAT "toHashFormat",
    TO_STRING "__toString",
    TYPE "type",
    VALUE "value",
    VERSION "version",
    WRONG "wrong",
}
