//! The compiled form of expressions.
//!
//! Variables are resolved to a scope and an index, attribute paths and repeated definitions are combined into nested
//! sets, and names are sorted by symbol. Constants have their slots already.

use crate::{
    source::Pos,
    symbol::{Symbol, sym},
    syntax::Operator,
    value::Ref,
};

/// The number of an expression that may be evaluated later.
///
/// It takes half a word, so that a thunk with its environment has the size of a value.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExprId(pub(crate) u32);

/// The number of a [`Lambda`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LambdaId(pub(crate) u32);

/// All compiled code of an evaluation.
#[derive(Debug, Default)]
pub(crate) struct Code<'e> {
    pub(crate) expressions: Vec<&'e Expr<'e>>,
    pub(crate) lambdas: Vec<&'e Lambda<'e>>,
}

impl<'e> Code<'e> {
    pub(crate) fn expression(&self, id: ExprId) -> &'e Expr<'e> {
        self.expressions[id.0 as usize]
    }

    pub(crate) fn lambda(&self, id: LambdaId) -> &'e Lambda<'e> {
        self.lambdas[id.0 as usize]
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Expr<'e> {
    Constant(Ref<'e>),
    /// The variable `index` of the scope that is `depth` scopes further out.
    Variable {
        depth: u32,
        index: u32,
    },
    /// A variable that a `with` defines.
    WithVariable(&'e WithVariable<'e>),
    /// `__curPos`
    Position(Pos),
    Select(&'e Select<'e>),
    /// `subject ? path`
    Has(&'e (Expr<'e>, &'e [Name<'e>])),
    Lambda(LambdaId),
    Call(&'e Call<'e>),
    List(&'e [ExprId]),
    Set(&'e Set<'e>),
    /// A recursive set whose attributes are the variables of an expression.
    Let(&'e Set<'e>, &'e Expr<'e>),
    /// An expression in a scope whose one variable is the set of a `with`.
    With(ExprId, &'e Expr<'e>),
    Assert(&'e Expr<'e>, &'e Expr<'e>, Pos),
    If(&'e [Expr<'e>; 3], Pos),
    Not(&'e Expr<'e>, Pos),
    Negate(&'e Expr<'e>, Pos),
    Binary(Operator, &'e [Expr<'e>; 2], Pos),
    /// The parts of a string.
    Interpolation(&'e [(Pos, Expr<'e>)]),
    /// A path and what is appended to it.
    PathInterpolation(&'e [(Pos, Expr<'e>)]),
}

const _: () = assert!(size_of::<Expr<'_>>() == 24);

#[derive(Debug)]
pub(crate) struct WithVariable<'e> {
    pub(crate) name: Symbol,
    pub(crate) pos: Pos,
    /// The depths of the scopes of the enclosing `with`s, from the inside out.
    pub(crate) scopes: &'e [u32],
}

#[derive(Debug)]
pub(crate) struct Select<'e> {
    pub(crate) subject: Expr<'e>,
    pub(crate) path: &'e [Name<'e>],
    pub(crate) default: Option<Expr<'e>>,
}

/// One element of an attribute path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Name<'e> {
    pub(crate) pos: Pos,
    pub(crate) kind: NameKind<'e>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum NameKind<'e> {
    Static(Symbol),
    Dynamic(&'e Expr<'e>),
}

#[derive(Debug)]
pub(crate) struct Call<'e> {
    pub(crate) function: Expr<'e>,
    pub(crate) arguments: &'e [ExprId],
    pub(crate) pos: Pos,
}

/// The attributes of a set or the variables of a `let`.
///
/// A recursive set has a scope: its attributes in the same order, then its sources. A set that is not recursive has a
/// scope of its sources, if there are any. All expressions of the set are in the scope.
#[derive(Debug)]
pub(crate) struct Set<'e> {
    pub(crate) recursive: bool,
    /// Sorted by name.
    pub(crate) attributes: &'e [Definition],
    /// The sets of `inherit (source) …`.
    pub(crate) sources: &'e [ExprId],
    /// The attributes `${name} = value`.
    pub(crate) dynamic: &'e [(Pos, Expr<'e>, ExprId)],
}

impl Set<'_> {
    pub(crate) fn has_scope(&self) -> bool {
        self.recursive || !self.sources.is_empty()
    }

    /// The index of `__overrides` in a recursive set.
    pub(crate) fn overrides(&self) -> Option<u32> {
        if !self.recursive {
            return None;
        }
        let found = self.attributes.binary_search_by_key(&sym::OVERRIDES, |found| found.name);
        found.ok().and_then(|index| u32::try_from(index).ok())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Definition {
    pub(crate) name: Symbol,
    pub(crate) pos: Pos,
    pub(crate) value: ExprId,
}

/// A function. Its scope has its formals, then its name if it has one.
#[derive(Debug)]
pub(crate) struct Lambda<'e> {
    pub(crate) pos: Pos,
    /// The name of the definition whose value is the function.
    pub(crate) label: Option<Symbol>,
    pub(crate) formals: Option<Formals<'e>>,
    /// The name of the whole argument.
    pub(crate) name: Option<Symbol>,
    pub(crate) body: Expr<'e>,
}

#[derive(Debug)]
pub(crate) struct Formals<'e> {
    /// Sorted by name.
    pub(crate) formals: &'e [Formal],
    pub(crate) ellipsis: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Formal {
    pub(crate) name: Symbol,
    pub(crate) pos: Pos,
    pub(crate) default: Option<ExprId>,
}
