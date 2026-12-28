//! The closure that a new thread runs, and how a value gets to the heap without
//! a panic if there is no memory.

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::vec::Vec;

/// Moves `value` to the heap. If there is no memory, drops it and returns `None`.
///
/// `Box::new` would panic then. A list can ask for memory that may fail, and one
/// with a single value becomes a box without new memory. That is why the value is
/// in an array.
pub(super) fn try_box<T>(value: T) -> Option<Box<[T; 1]>> {
    let mut list = Vec::new();
    list.try_reserve_exact(1).ok()?;
    list.push(value);
    list.try_into().ok()
}

/// What a new thread runs: a closure on the heap, whatever its type is.
pub(super) trait Main {
    /// Runs the closure. Its values are dropped before this returns.
    fn run(self: Box<Self>);
}

impl<F: FnOnce()> Main for [F; 1] {
    fn run(self: Box<Self>) {
        // The box is freed at the end of the block, before the closure runs. A
        // thread can run for a long time.
        let [main] = {
            let closure = self;
            *closure
        };
        main();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn a_closure_runs_with_its_values_and_drops_them() {
        let sum = Arc::new(AtomicU32::new(1));
        let (shared, text) = (Arc::clone(&sum), String::from("four"));
        let main: Box<dyn Main + Send> = try_box(move || {
            shared.fetch_add(text.len() as u32, Ordering::Relaxed);
        })
        .unwrap();
        assert_eq!(sum.load(Ordering::Relaxed), 1, "it has not run yet");
        main.run();
        assert_eq!(sum.load(Ordering::Relaxed), 5);
        assert_eq!(Arc::strong_count(&sum), 1);
    }

    #[test]
    fn a_closure_that_never_runs_is_dropped() {
        let value = Arc::new(());
        let copy = Arc::clone(&value);
        let main: Box<dyn Main + Send> = try_box(move || drop(copy)).unwrap();
        assert_eq!(Arc::strong_count(&value), 2);
        drop(main);
        assert_eq!(Arc::strong_count(&value), 1);
    }

    #[test]
    fn a_closure_without_values_needs_no_memory() {
        static RUNS: AtomicU32 = AtomicU32::new(0);
        let main = try_box(|| {
            RUNS.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        assert_eq!(size_of_val(&*main), 0);
        main.run();
        assert_eq!(RUNS.load(Ordering::Relaxed), 1);
    }
}
