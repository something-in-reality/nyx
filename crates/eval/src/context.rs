//! String contexts: the store paths that a string refers to.
//!
//! An element is interned, and a context is a sorted slice of element numbers. The union of two contexts, which every
//! concatenation of strings needs, is a merge of integers that often returns one of the two as it is.

use crate::thin::Thin;
use bumpalo::Bump;
use rustc_hash::FxHashMap;
use std::rc::Rc;
use store::StorePath;

/// The context of a string.
pub(crate) type Context<'e> = Option<Thin<'e, (), ElementId>>;

/// The number of an [`Element`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ElementId(u32);

/// What a string refers to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Element {
    /// A store path that exists.
    Path(StorePath),
    /// A derivation with the outputs of all derivations that it needs, as in the context of `drvPath`.
    Closure(StorePath),
    /// An output of a derivation.
    Output(StorePath, Rc<str>),
}

/// All context elements of an evaluation.
#[derive(Debug)]
pub(crate) struct Contexts<'e> {
    arena: &'e Bump,
    elements: Vec<Element>,
    ids: FxHashMap<Element, ElementId>,
    /// Reused by `union`.
    buffer: Vec<ElementId>,
}

impl<'e> Contexts<'e> {
    pub(crate) fn new(arena: &'e Bump) -> Self {
        Self { arena, elements: Vec::new(), ids: FxHashMap::default(), buffer: Vec::new() }
    }

    fn intern(&mut self, element: Element) -> ElementId {
        if let Some(&id) = self.ids.get(&element) {
            return id;
        }
        let id = ElementId(
            u32::try_from(self.elements.len()).expect("fewer than 2^32 context elements"),
        );
        self.elements.push(element.clone());
        self.ids.insert(element, id);
        id
    }

    /// The context with exactly `elements`.
    pub(crate) fn of(&mut self, elements: impl IntoIterator<Item = Element>) -> Context<'e> {
        let mut ids: Vec<_> = elements.into_iter().map(|element| self.intern(element)).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() { None } else { Some(Thin::new(self.arena, (), &ids)) }
    }

    pub(crate) fn union(&mut self, left: Context<'e>, right: Context<'e>) -> Context<'e> {
        let (Some(a), Some(b)) = (left, right) else { return left.or(right) };
        if a.ptr_eq(b) {
            return left;
        }
        self.buffer.clear();
        let (mut rest, mut other) = (a.as_slice(), b.as_slice());
        while let (Some(first), Some(second)) = (rest.first(), other.first()) {
            let least = *first.min(second);
            rest = rest.strip_prefix(&[least]).unwrap_or(rest);
            other = other.strip_prefix(&[least]).unwrap_or(other);
            self.buffer.push(least);
        }
        self.buffer.extend(rest.iter().chain(other));
        if self.buffer.len() == a.len() {
            left
        } else if self.buffer.len() == b.len() {
            right
        } else {
            Some(Thin::new(self.arena, (), &self.buffer))
        }
    }

    pub(crate) fn elements(&self, context: Context<'e>) -> impl Iterator<Item = &Element> {
        context.into_iter().flat_map(Thin::as_slice).map(|id| &self.elements[id.0 as usize])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_reuses_a_context_that_has_all_elements() {
        let arena = Bump::new();
        let mut contexts = Contexts::new(&arena);
        let path = |digit: char| {
            let base = format!("{}-a", digit.to_string().repeat(32));
            Element::Path(StorePath::from_base_name(&base).expect("a store path"))
        };
        let all = contexts.of(['1', '2', '3'].map(path));
        let some = contexts.of(['3', '1'].map(path));
        let other = contexts.of([path('4')]);
        assert!(contexts.union(some, all).expect("a context").ptr_eq(all.expect("a context")));
        assert!(contexts.union(all, None).expect("a context").ptr_eq(all.expect("a context")));
        let union = contexts.union(other, some);
        assert_eq!(
            contexts.elements(union).cloned().collect::<Vec<_>>(),
            ['1', '3', '4'].map(path)
        );
    }
}
