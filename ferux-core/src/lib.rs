//! The trusted core of Ferux.
//!
//! This is the only crate in Ferux that may contain `unsafe` code. Every
//! `unsafe` block has a `// SAFETY:` comment that states why it is sound, and
//! every `unsafe fn` documents what its callers must guarantee in a
//! `# Safety` section.
//!
//! The crate wraps each `unsafe` operation in a safe interface. The macros it
//! exports, such as [`entry_point!`], expand to code in other crates. That code
//! is part of the trusted core and is reviewed with it.

// Host tests use the standard library. Every other build is `no_std`.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod apic;
mod bitmap;
pub mod boot;
pub mod cpu;
pub mod framebuffer;
pub mod frames;
// Host builds use the allocator of the standard library. They only compile this
// module for its unit tests.
#[cfg(any(target_os = "none", test))]
pub mod heap;
pub mod keyboard;
pub mod panic;
// The page tables map the kernel image, which only exists in kernel builds.
// Host builds only compile this module for its unit tests and doc tests.
#[cfg_attr(
    not(any(target_os = "none", test)),
    allow(dead_code, reason = "only kernel builds edit page tables")
)]
pub mod paging;
pub mod pic;
mod port;
#[cfg(feature = "qemu-exit")]
pub mod qemu;
pub mod serial;
pub mod stack;
pub mod sync;
// Nothing starts a thread yet, so only tests build this module.
#[cfg(any(all(feature = "thread-tests", target_os = "none"), test))]
pub mod thread;
pub mod timer;
