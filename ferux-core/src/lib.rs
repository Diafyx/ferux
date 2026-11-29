//! The trusted core of Ferux.
//!
//! This is the only crate in Ferux that may contain `unsafe` code. Every
//! `unsafe` block has a `// SAFETY:` comment that states why it is sound, and
//! every `unsafe fn` documents what its callers must guarantee in a
//! `# Safety` section.

// Host tests use the standard library. Every other build is `no_std`.
#![cfg_attr(not(test), no_std)]
