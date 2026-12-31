//! Attribute sets.
//!
//! A set is a slice of attributes that is sorted by symbol. The result of `left // right` with a small `right` refers
//! to the attributes of `left` instead of copying them, so a set has at most two slices: overriding a few attributes
//! of the package set does not copy the thousands of others.

use crate::{source::Pos, symbol::Symbol, thin::Thin, value::Ref};
use bumpalo::Bump;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Attrs<'e>(Thin<'e, Base<'e>, Attribute<'e>>);

/// The set whose attributes are also in this one, unless this one defines them itself. It has no base.
type Base<'e> = Option<Attrs<'e>>;

/// How many times larger a base is than the attributes that refer to it.
const BASE_RATIO: usize = 4;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Attribute<'e> {
    pub(crate) name: Symbol,
    /// Where the attribute is defined.
    pub(crate) pos: Pos,
    pub(crate) value: Ref<'e>,
}

impl<'e> Attrs<'e> {
    /// What tells this set from others while both exist.
    pub(crate) fn address(self) -> usize {
        self.0.as_slice().as_ptr().addr()
    }

    /// A set of the attributes that `attribute` returns for `0..length`, in the order of their symbols.
    pub(crate) fn from_fn(
        arena: &'e Bump,
        length: usize,
        attribute: impl FnMut(usize) -> Attribute<'e>,
    ) -> Self {
        Self(Thin::from_fn(arena, None, length, attribute))
    }

    /// A set of attributes in the order of their symbols.
    pub(crate) fn new(arena: &'e Bump, sorted: &[Attribute<'e>]) -> Self {
        Self(Thin::new(arena, None, sorted))
    }

    pub(crate) fn is_empty(self) -> bool {
        // A set without attributes of its own has no base.
        self.0.is_empty()
    }

    pub(crate) fn len(self) -> usize {
        self.iter().count()
    }

    pub(crate) fn attribute(self, name: Symbol) -> Option<&'e Attribute<'e>> {
        let attributes = self.0.as_slice();
        match attributes.binary_search_by_key(&name, |attribute| attribute.name) {
            Ok(index) => Some(&attributes[index]),
            Err(_) => self.0.header().and_then(|base| base.attribute(name)),
        }
    }

    pub(crate) fn get(self, name: Symbol) -> Option<Ref<'e>> {
        self.attribute(name).map(|attribute| attribute.value)
    }

    /// The attributes in the order of their symbols, which is not that of their names.
    pub(crate) fn iter(self) -> Iter<'e, 'e> {
        Iter { base: self.0.header().map_or(&[], |base| base.0.as_slice()), own: self.0.as_slice() }
    }

    /// `self // other`
    pub(crate) fn update(self, other: Self, arena: &'e Bump) -> Self {
        if other.is_empty() {
            return self;
        } else if self.is_empty() {
            return other;
        }
        let (base, own) = self.0.header().map_or((self, None), |base| (base, Some(self)));
        let merged: Vec<_>;
        let updates = if own.is_none() && other.0.header().is_none() {
            other.0.as_slice()
        } else {
            let others: Vec<_> = other.iter().copied().collect();
            let own = own.map_or(&[][..], |own| own.0.as_slice());
            merged = Iter { base: own, own: &others }.copied().collect();
            &merged
        };
        if updates.len() * BASE_RATIO <= base.0.len() {
            return Self(Thin::new(arena, Some(base), updates));
        }
        let mut all = Iter { base: base.0.as_slice(), own: updates };
        Self::from_fn(arena, all.clone().count(), |_| *all.next().expect("one of those counted"))
    }
}

/// The attributes of a set and its base.
#[derive(Clone, Debug)]
pub(crate) struct Iter<'a, 'e> {
    base: &'a [Attribute<'e>],
    own: &'a [Attribute<'e>],
}

impl<'a, 'e> Iterator for Iter<'a, 'e> {
    type Item = &'a Attribute<'e>;

    fn next(&mut self) -> Option<Self::Item> {
        let from = match (self.base.first(), self.own.first()) {
            (Some(base), Some(own)) if base.name < own.name => &mut self.base,
            (Some(base), Some(own)) => {
                if base.name == own.name {
                    self.base = &self.base[1..];
                }
                &mut self.own
            }
            (Some(_), None) => &mut self.base,
            (None, _) => &mut self.own,
        };
        from.split_off_first()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        symbol::Symbols,
        value::{State, Value},
    };
    use std::{cell::Cell, collections::BTreeMap};

    fn address(slot: Ref<'_>) -> usize {
        std::ptr::from_ref(slot).addr()
    }

    #[test]
    fn updates_are_those_of_a_map() {
        let arena = Bump::new();
        let mut symbols = Symbols::new(&arena);
        let names: Vec<_> = (0..64).map(|i| symbols.intern(format!("n{i}").as_bytes())).collect();
        let set = |length: usize, step: usize, tag: i64| -> Vec<Attribute<'_>> {
            let slot = |i| &*arena.alloc(Cell::new(State::Value(Value::Int(tag + i))));
            let attribute = |(i, &name)| Attribute { name, pos: Pos::NONE, value: slot(i) };
            (0..).zip(names.iter().step_by(step)).take(length).map(attribute).collect()
        };
        let mut attrs = Attrs::new(&arena, &[]);
        let mut map = BTreeMap::new();
        let updates = [(64, 1), (2, 9), (0, 1), (3, 5), (1, 1), (30, 2), (4, 3), (13, 5)];
        for (tag, (length, step)) in (0..).step_by(100).zip(updates) {
            let update = set(length, step, tag);
            let small = Attrs::new(&arena, &update[..length / 16])
                .update(Attrs::new(&arena, &update[length / 16..]), &arena);
            attrs = attrs.update(small, &arena);
            map.extend(update.iter().map(|attribute| (attribute.name, attribute.value)));
            let pair = |attribute: &Attribute<'_>| (attribute.name, address(attribute.value));
            let expected: Vec<_> = map.iter().map(|(&name, slot)| (name, address(slot))).collect();
            assert_eq!(attrs.iter().map(pair).collect::<Vec<_>>(), expected);
            assert_eq!(attrs.len(), map.len());
            for name in &names {
                let (found, expected) = (attrs.get(*name), map.get(name).copied());
                assert_eq!(found.map(address), expected.map(address));
            }
        }
    }
}
