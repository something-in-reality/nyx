//! The syntax tree.
//!
//! A tree lives in an arena of its own until it is compiled. It has the structure of the text: attribute paths and
//! repeated definitions are combined by [`compile`](crate::compile).

mod lexer;
mod parser;

pub(crate) use parser::parse;

use crate::{source::Pos, symbol::Symbol};

/// An expression and where it starts, or for an operator where that is.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Node<'a> {
    pub(crate) pos: Pos,
    pub(crate) kind: Kind<'a>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind<'a> {
    Int(i64),
    Float(f64),
    /// A string without interpolation.
    String(&'a [u8]),
    /// A string with interpolation.
    Interpolation(&'a [Node<'a>]),
    /// An absolute path.
    Path(&'a [u8]),
    /// A path with interpolation, of which the first part is a [`Kind::Path`].
    PathInterpolation(&'a [Node<'a>]),
    /// `<name>`.
    SearchPath(&'a [u8]),
    Variable(Symbol),
    /// `subject.path or default`.
    Select(&'a Node<'a>, &'a [Name<'a>], Option<&'a Node<'a>>),
    /// `subject ? path`.
    Has(&'a Node<'a>, &'a [Name<'a>]),
    Lambda(&'a Parameter<'a>, &'a Node<'a>),
    /// A function and at least one argument.
    Call(&'a Node<'a>, &'a [Node<'a>]),
    List(&'a [Node<'a>]),
    Set(Set<'a>),
    Let(&'a [Binding<'a>], &'a Node<'a>),
    With(&'a Node<'a>, &'a Node<'a>),
    Assert(&'a Node<'a>, &'a Node<'a>),
    If(&'a [Node<'a>; 3]),
    Not(&'a Node<'a>),
    Negate(&'a Node<'a>),
    Binary(Operator, &'a [Node<'a>; 2]),
}

/// A binary operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operator {
    Implies,
    Or,
    And,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Update,
    Add,
    Subtract,
    Multiply,
    Divide,
    Concat,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Set<'a> {
    pub(crate) recursive: bool,
    pub(crate) bindings: &'a [Binding<'a>],
}

/// A definition in a set or a `let`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Binding<'a> {
    /// `path = value;`
    Define { path: &'a [Name<'a>], value: Node<'a> },
    /// `inherit names;` or `inherit (source) names;`
    Inherit { source: Option<&'a Node<'a>>, names: &'a [(Pos, Symbol)] },
}

/// One element of an attribute path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Name<'a> {
    pub(crate) pos: Pos,
    pub(crate) kind: NameKind<'a>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum NameKind<'a> {
    Static(Symbol),
    Dynamic(&'a Node<'a>),
}

/// The parameter of a function.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Parameter<'a> {
    /// `name: …`
    Name(Symbol),
    /// `{ formals, ... } @ name: …`
    Set { formals: &'a [Formal<'a>], ellipsis: bool, name: Option<Symbol> },
}

/// `name ? default`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Formal<'a> {
    pub(crate) pos: Pos,
    pub(crate) name: Symbol,
    pub(crate) default: Option<Node<'a>>,
}
