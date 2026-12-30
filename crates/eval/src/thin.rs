//! Thin pointers to a header and a slice in an arena.
//!
//! `&'e [T]` is two words. A [`Thin`] is one, because the length is stored in front of the elements, as in rustc's
//! `ty::List`. It keeps a [`Value`](crate::value::Value) at 16 bytes and saves an allocation of 16 bytes for each
//! list, attribute set, environment and string.
//!
//! This is the only module of the crate with `unsafe` code. Its tests pass under Miri.
#![allow(unsafe_code, reason = "Rust has no safe constructor of a slice behind a thin pointer")]

use bumpalo::Bump;
use std::{alloc::Layout, fmt, marker::PhantomData, ops::Deref, ptr::NonNull, slice};

/// A shared reference to a header `H` and a slice of `T` that live in an arena for `'e`.
pub(crate) struct Thin<'e, H, T> {
    /// Points to a `Head<H>` that is followed by `length` initialized elements at `Self::OFFSET`.
    head: NonNull<Head<H>>,
    marker: PhantomData<&'e (H, [T; 0])>,
}

struct Head<H> {
    length: usize,
    header: H,
}

impl<'e, H, T> Thin<'e, H, T> {
    /// The distance in bytes from the head to the first element.
    const OFFSET: usize = size_of::<Head<H>>().next_multiple_of(align_of::<T>());

    /// Allocates `header` and the `length` elements that `element` returns for `0..length`.
    ///
    /// The arena runs no destructors, so neither type may have one.
    pub(crate) fn from_fn(
        arena: &'e Bump,
        header: H,
        length: usize,
        mut element: impl FnMut(usize) -> T,
    ) -> Self {
        const { assert!(!std::mem::needs_drop::<H>() && !std::mem::needs_drop::<T>()) };
        let layout = Layout::array::<T>(length)
            .and_then(|elements| Layout::new::<Head<H>>().extend(elements))
            .map(|(layout, _)| layout)
            .expect("an allocation is smaller than the address space");
        let head = arena.alloc_layout(layout).cast::<Head<H>>();
        // SAFETY: the allocation has the size and alignment of a `Head<H>` followed by `length` elements, and nothing
        // else refers to it. `Layout::extend` puts the elements at `OFFSET`. If `element` panics, no `Thin` exists.
        unsafe {
            head.write(Head { length, header });
            let elements = head.byte_add(Self::OFFSET).cast::<T>();
            for index in 0..length {
                elements.add(index).write(element(index));
            }
        }
        Self { head, marker: PhantomData }
    }

    /// Allocates `header` and a copy of `elements`.
    pub(crate) fn new(arena: &'e Bump, header: H, elements: &[T]) -> Self
    where
        T: Copy,
    {
        Self::from_fn(arena, header, elements.len(), |index| elements[index])
    }

    /// The header, for the lifetime of the arena.
    pub(crate) fn header(self) -> &'e H {
        // SAFETY: `from_fn` initialized the head, which is only shared from then on and lives for `'e`.
        unsafe { &self.head.as_ref().header }
    }

    /// The elements, for the lifetime of the arena.
    pub(crate) fn as_slice(self) -> &'e [T] {
        // SAFETY: `from_fn` initialized `length` elements at `OFFSET`, which are only shared from then on and live for
        // `'e`.
        unsafe {
            let length = self.head.as_ref().length;
            slice::from_raw_parts(self.head.byte_add(Self::OFFSET).cast::<T>().as_ptr(), length)
        }
    }

    /// Whether both refer to the same allocation.
    pub(crate) fn ptr_eq(self, other: Self) -> bool {
        self.head == other.head
    }
}

impl<H, T> Clone for Thin<'_, H, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<H, T> Copy for Thin<'_, H, T> {}

impl<H, T> Deref for Thin<'_, H, T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<H, T> fmt::Debug for Thin<'_, H, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Thin({} elements)", self.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn bytes_after_a_pointer() {
        let arena = Bump::new();
        let number = 7;
        let text = Thin::new(&arena, Some(&number), b"hello");
        assert_eq!((text.header(), &*text), (&Some(&7), &b"hello"[..]));
        assert!(Thin::<Option<&u32>, u8>::new(&arena, None, b"").is_empty());
    }

    #[test]
    fn elements_with_a_larger_alignment_than_the_header() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        #[repr(align(32))]
        struct Aligned(u8);

        let arena = Bump::new();
        arena.alloc(1_u8);
        let slice = Thin::new(&arena, 3_u8, &[Aligned(1), Aligned(2)]);
        assert_eq!((*slice.header(), &*slice), (3, &[Aligned(1), Aligned(2)][..]));
        assert_eq!(slice.as_ptr().align_offset(32), 0);
    }

    #[test]
    fn cells_that_refer_to_their_own_slice() {
        type Node<'e> = Cell<Option<Link<'e>>>;
        #[derive(Clone, Copy)]
        struct Link<'e>(&'e Cell<u32>, Option<&'e Node<'e>>);

        let arena = Bump::new();
        let count = arena.alloc(Cell::new(0));
        let nodes: Thin<'_, (), Node<'_>> = Thin::from_fn(&arena, (), 2, |_| Cell::new(None));
        let copy = nodes;
        nodes[0].set(Some(Link(count, Some(&nodes.as_slice()[1]))));
        copy[1].set(Some(Link(count, Some(&nodes.as_slice()[0]))));
        nodes[0].get().and_then(|link| link.1).and_then(Cell::get).expect("a cycle").0.set(5);
        assert_eq!(count.get(), 5);
        assert!(nodes.ptr_eq(copy));
    }
}
