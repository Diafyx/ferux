//! The Ferux kernel library: the console, its font and the log.
//!
//! The kernel binary in `main.rs` uses this library. Unlike the binary, the
//! library also builds for the host, so its unit tests run with `cargo test`.

// Host tests use the standard library. Every other build is `no_std`.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod console;
mod font;
pub mod log;
