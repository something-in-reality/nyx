//! The native stack.
//!
//! Evaluation recurses on the native stack, which grows on the heap when it is short. So the depth of thunks that
//! force each other is limited by memory alone, and the caller needs no thread with a large stack.

/// The stack that a function may use before it calls [`with_stack`] again.
const RED_ZONE: usize = 128 << 10;

/// The size of the first segment. Its pages take no memory until they are used.
const FIRST_SEGMENT: usize = 256 << 20;

/// Runs `f` with at least [`RED_ZONE`] of stack.
pub(crate) fn with_stack<T>(f: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(RED_ZONE, 32 << 20, f)
}

/// Runs an evaluation on a stack that rarely has to grow.
pub(crate) fn with_large_stack<T>(f: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(FIRST_SEGMENT / 2, FIRST_SEGMENT, f)
}
