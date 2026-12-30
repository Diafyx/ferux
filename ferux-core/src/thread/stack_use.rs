//! Measuring how much of its stack a thread has used, for test kernels.
//!
//! A new stack is filled with a known value. When the thread has ended, the bytes that
//! still have this value from the lowest address on were never used, because a stack
//! grows down. The handlers of device interrupts run on the stack of the thread that
//! they stop, so their part is included.

#![forbid(unsafe_code)]

use super::Thread;
#[cfg(target_os = "none")]
use crate::sync::SpinLock;

/// Every byte of a new stack. It is not 0, because a stack often holds zeros.
pub(super) const UNUSED: u8 = 0xa7;

/// How many bytes [`used`] compares in one step.
const STEP: usize = 16;

/// How many entries the list has.
const ENTRIES: usize = 16;

/// The stacks of all threads with the same name.
#[derive(Clone, Copy)]
pub struct StackUse {
    /// The thread that used the most.
    pub thread: Thread,
    /// How many bytes it used, rounded up to a multiple of 16.
    pub bytes: usize,
    /// How many threads with this name have ended.
    pub threads: u64,
}

/// One entry for each name, in the order in which the first threads ended.
struct List([Option<StackUse>; ENTRIES]);

#[cfg(target_os = "none")]
static LIST: SpinLock<List> = SpinLock::new(List::new());

/// Returns how much of their stacks the threads have used that have ended and whose
/// memory is free again. Threads with the same name share an entry. If there are more
/// than 15 names, all others share the last entry.
///
/// The main thread and the idle thread never end, so they are not in the list.
#[cfg(target_os = "none")]
pub fn stack_use() -> impl Iterator<Item = StackUse> {
    LIST.lock().0.into_iter().flatten()
}

/// Adds a thread to the list whose memory is free again. It has used `bytes` bytes of
/// its stack.
#[cfg(target_os = "none")]
pub(super) fn record(thread: Thread, bytes: usize) {
    LIST.lock().add(thread, bytes);
}

/// Returns how many bytes at the end of `stack` were used, rounded up to a multiple of
/// [`STEP`].
pub(super) fn used(stack: &[u8]) -> usize {
    // From the end of the stack, so the start does not have to be aligned.
    let (_, steps) = stack.as_rchunks::<STEP>();
    let unused = steps.iter().take_while(|step| **step == [UNUSED; STEP]);
    (steps.len() - unused.count()) * STEP
}

impl List {
    const fn new() -> Self {
        Self([None; ENTRIES])
    }

    fn add(&mut self, thread: Thread, bytes: usize) {
        let same_name = |entry: &Option<StackUse>| {
            entry.is_none_or(|entry| entry.thread.name() == thread.name())
        };
        let index = self.0.iter().position(same_name).unwrap_or(ENTRIES - 1);
        let entry = self.0[index].get_or_insert(StackUse {
            thread,
            bytes,
            threads: 0,
        });
        entry.threads += 1;
        if bytes > entry.bytes {
            (entry.thread, entry.bytes) = (thread, bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::name::Name;
    use super::*;

    fn thread(number: u64, name: &str) -> Thread {
        let name = Name::new(name);
        Thread { number, name }
    }

    #[test]
    fn a_stack_is_used_from_its_end() {
        let mut stack = [UNUSED; 256];
        assert_eq!(used(&stack), 0);
        stack[255] = 1;
        assert_eq!(used(&stack), 16);
        stack[240] = 1;
        assert_eq!(used(&stack), 16);
        stack[239] = 1;
        assert_eq!(used(&stack), 32);
        // Bytes with the value of an unused one do not count if there is another one
        // below them. So a hole in the stack changes nothing.
        stack[100] = 0;
        assert_eq!(used(&stack), 160);
        stack[0] = 0;
        assert_eq!(used(&stack), 256);
    }

    #[test]
    fn threads_with_the_same_name_share_an_entry() {
        let mut list = List::new();
        for (number, name, bytes) in [(2, "a", 100), (3, "b", 50), (4, "a", 300), (5, "a", 200)] {
            list.add(thread(number, name), bytes);
        }
        let entries: Vec<_> = list.0.into_iter().flatten().collect();
        let entries: Vec<_> = entries
            .iter()
            .map(|entry| (entry.thread.number(), entry.bytes, entry.threads))
            .collect();
        assert_eq!(entries, [(4, 300, 3), (3, 50, 1)]);
    }

    #[test]
    fn a_full_list_loses_no_thread() {
        let mut list = List::new();
        for number in 0..40 {
            list.add(thread(number, &format!("thread {number}")), number as usize);
        }
        let threads = |entry: &Option<StackUse>| entry.map(|entry| entry.threads);
        assert!(
            list.0[..ENTRIES - 1]
                .iter()
                .all(|entry| threads(entry) == Some(1))
        );
        let last = list.0[ENTRIES - 1].unwrap();
        assert_eq!((last.threads, last.bytes), (25, 39));
        assert_eq!(last.thread.number(), 39);
    }
}
