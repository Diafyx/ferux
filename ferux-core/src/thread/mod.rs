//! The base of kernel threads: their stacks and the context switch.
//!
//! A *thread* is a piece of code with a stack of its own, so it can be paused
//! and continued later. `context` pauses one piece of code and continues
//! another one, and `stack` gives each thread its memory.
//!
//! There is no scheduler yet, so the kernel cannot start a thread. Until then,
//! only tests build this module: [`switch_test`] uses it in test kernels and in a
//! unit test.

mod context;
#[cfg(target_os = "none")]
mod stack;
pub mod switch_test;
