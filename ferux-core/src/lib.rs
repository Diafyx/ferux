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

pub mod boot;
pub mod cpu;
pub mod framebuffer;
pub mod panic;
mod port;
#[cfg(feature = "qemu-exit")]
pub mod qemu;
pub mod serial;
pub mod sync;
