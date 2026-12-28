//! The place where a thread leaves its result for the owner of its handle.
//!
//! The two share a block of memory on the heap. Each has one [`Share`]. Whoever
//! gives up the second share frees the block, and drops the result if it is still
//! there. `Arc` would do the same, but `Arc::new` panics if there is no memory.

use alloc::boxed::Box;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};

use super::closure::try_box;
use crate::sync::SpinLock;

struct Block<T> {
    /// The result, from the end of the thread until it is taken.
    result: SpinLock<Option<T>>,
    /// Whether one of the two shares was given up.
    one_left: AtomicBool,
}

/// One of the two shares of a block.
pub(super) struct Share<T>(NonNull<Block<T>>);

// SAFETY: Both shares give access to the block from their threads at the same time,
// and only through a shared reference. That is allowed because `Block<T>` is `Sync`
// for every `T` that is `Send`: the result is behind a lock, and the flag is atomic.
// The share that is given up last drops the result, maybe in another thread than the
// one that made it, which needs `T: Send` too.
unsafe impl<T: Send> Send for Share<T> {}

// SAFETY: As above. A shared reference to a share gives the same access.
unsafe impl<T: Send> Sync for Share<T> {}

impl<T> Share<T> {
    /// Makes a block without a result, and returns its two shares. Returns `None` if
    /// there is no memory.
    pub(super) fn pair() -> Option<[Self; 2]> {
        let block = try_box(Block::<T> {
            result: SpinLock::new(None),
            one_left: AtomicBool::new(false),
        })?;
        let block = NonNull::from(Box::leak(block)).cast::<Block<T>>();
        Some([Self(block), Self(block)])
    }

    /// Leaves the result.
    pub(super) fn put(&self, result: T) {
        let old = self.block().result.lock().replace(result);
        assert!(old.is_none(), "a thread has one result");
    }

    /// Takes the result, if it is there.
    pub(super) fn take(&self) -> Option<T> {
        self.block().result.lock().take()
    }

    fn block(&self) -> &Block<T> {
        // SAFETY: `pair` got the address from a box, so it is valid and aligned. The
        // block is freed when the second share is dropped, and `self` is a share that
        // still exists. Nothing makes a `&mut` to the block before that.
        unsafe { self.0.as_ref() }
    }
}

impl<T> Drop for Share<T> {
    fn drop(&mut self) {
        // `AcqRel`: everything that the other owner did with the block happens before
        // the block is freed here.
        if self.block().one_left.swap(true, Ordering::AcqRel) {
            // SAFETY: `pair` got the pointer from a box of this type. It made exactly
            // two shares, and a share cannot be copied. The other one has set the
            // flag in its `drop` and does not use the block after that. So this is
            // the only access, and it happens once.
            drop(unsafe { Box::from_raw(self.0.cast::<[Block<T>; 1]>().as_ptr()) });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    /// Counts how often it is dropped.
    struct Value(Arc<AtomicUsize>);

    impl Drop for Value {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn a_result_goes_from_one_share_to_the_other() {
        let [mine, theirs] = Share::pair().unwrap();
        assert_eq!(theirs.take(), None);
        mine.put(String::from("done"));
        drop(mine);
        assert_eq!(theirs.take().as_deref(), Some("done"));
        assert_eq!(theirs.take(), None);
    }

    #[test]
    fn a_result_that_nobody_takes_is_dropped_once() {
        for thread_first in [true, false] {
            let dropped = Arc::new(AtomicUsize::new(0));
            let [mine, theirs] = Share::pair().unwrap();
            mine.put(Value(dropped.clone()));
            let (first, second) = if thread_first {
                (mine, theirs)
            } else {
                (theirs, mine)
            };
            drop(first);
            assert_eq!(dropped.load(Ordering::Relaxed), 0);
            drop(second);
            assert_eq!(dropped.load(Ordering::Relaxed), 1);
        }
    }

    /// Miri reports it if the two threads use the block without the right order, or
    /// if the block is freed twice or never.
    #[test]
    fn two_threads_can_give_up_their_shares_at_the_same_time() {
        for round in 0..50 {
            let dropped = Arc::new(AtomicUsize::new(0));
            let [mine, theirs] = Share::pair().unwrap();
            let value = Value(dropped.clone());
            let thread = thread::spawn(move || {
                mine.put(value);
            });
            // The owner looks for the result in some rounds.
            let taken = (round % 2 == 0).then(|| theirs.take());
            drop(theirs);
            thread.join().unwrap();
            drop(taken);
            assert_eq!(dropped.load(Ordering::Relaxed), 1);
        }
    }
}
