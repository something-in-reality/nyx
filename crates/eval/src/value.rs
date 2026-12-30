//! Values, thunks and environments.
//!
//! All of them are `Copy` references into the arena of the evaluation.

use crate::{
    builtins::Builtin,
    code::{ExprId, LambdaId},
    context::Context,
    source::Pos,
    symbol::Symbol,
    thin::Thin,
};
use std::cell::Cell;

/// A value in weak head normal form: the elements of lists and sets may be unevaluated.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Value<'e> {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(Str<'e>),
    /// An absolute path in normal form.
    Path(Thin<'e, (), u8>),
    List(List<'e>),
    Attrs(Attrs<'e>),
    Lambda(LambdaId, Env<'e>),
    Builtin(&'static Builtin),
    /// A builtin with fewer arguments than it takes.
    Partial(Application<'e>),
}

/// Where a value is, or will be once it is needed. Everything that shares a value shares its slot.
pub(crate) type Slot<'e> = Cell<State<'e>>;

/// A reference to a slot.
pub(crate) type Ref<'e> = &'e Slot<'e>;

#[derive(Clone, Copy, Debug)]
pub(crate) enum State<'e> {
    Value(Value<'e>),
    Thunk(Closure<'e>),
    /// The call of the function in the header.
    Call(Thin<'e, Ref<'e>, Ref<'e>>),
    /// A thunk that is being evaluated.
    Blackhole,
}

/// An expression and its environment.
///
/// The alignment lets it share the first word of a [`State`] with the tag.
#[derive(Clone, Copy, Debug)]
#[repr(Rust, packed(4))]
pub(crate) struct Closure<'e> {
    pub(crate) id: ExprId,
    pub(crate) env: Env<'e>,
}

// Millions of slots exist at a time.
const _: () = assert!(size_of::<Slot<'_>>() == 16 && size_of::<Attribute<'_>>() == 16);

/// The bytes of a string, after its context.
pub(crate) type Str<'e> = Thin<'e, Context<'e>, u8>;

pub(crate) type List<'e> = Thin<'e, (), Ref<'e>>;

/// Arguments, after a builtin that takes more.
pub(crate) type Application<'e> = Thin<'e, &'static Builtin, Ref<'e>>;

/// Attributes in the order of their symbols.
pub(crate) type Attrs<'e> = Thin<'e, (), Attribute<'e>>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Attribute<'e> {
    pub(crate) name: Symbol,
    /// Where the attribute is defined.
    pub(crate) pos: Pos,
    pub(crate) value: Ref<'e>,
}

impl<'e> Attrs<'e> {
    pub(crate) fn attribute(self, name: Symbol) -> Option<&'e Attribute<'e>> {
        let attributes = self.as_slice();
        attributes
            .binary_search_by_key(&name, |attribute| attribute.name)
            .ok()
            .map(|index| &attributes[index])
    }

    pub(crate) fn get(self, name: Symbol) -> Option<Ref<'e>> {
        self.attribute(name).map(|attribute| attribute.value)
    }
}

/// The values of the variables of one scope, after the environment of the enclosing scope.
///
/// A value is missing while the definitions of a recursive scope are being added.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Env<'e>(pub(crate) Thin<'e, Option<Env<'e>>, Cell<Option<Ref<'e>>>>);

impl<'e> Env<'e> {
    /// The environment `depth` scopes further out. The compiler has counted them.
    pub(crate) fn up(self, depth: u32) -> Self {
        (0..depth).fold(self, |env, _| env.0.header().expect("an enclosing scope"))
    }

    pub(crate) fn get(self, index: u32) -> Option<Ref<'e>> {
        self.0[index as usize].get()
    }
}

impl Value<'_> {
    /// The name of the type, as `typeOf` returns it.
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::String(_) => "string",
            Self::Path(_) => "path",
            Self::List(_) => "list",
            Self::Attrs(_) => "set",
            Self::Lambda(..) | Self::Builtin(_) | Self::Partial(_) => "lambda",
        }
    }
}
