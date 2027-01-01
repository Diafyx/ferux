# Ferux

A general-purpose operating system written in Rust, engineered for safety and correctness.

[![CI](https://github.com/Diafyx/ferux/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Diafyx/ferux/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

> **Status: pre-alpha.** Ferux boots in QEMU, runs on its own page tables, has a kernel heap, writes a log to the serial port and the screen, starts a timer and a scheduler for kernel threads, and logs the keys typed on a PS/2 keyboard. A kernel panic prints a report on both. Nothing here is ready for real use.

## Overview

Ferux is an operating system for developers, for secure systems, and for everyone else.

Ferux is written in Rust. Rust checks memory safety at compile time, but an operating system still has to do things the compiler cannot check, such as talking to hardware and managing page tables. In Rust, that code is marked `unsafe`.

Ferux's core design rules are about that code:

- **All `unsafe` code lives in one trusted core crate.** Every other part of Ferux, however large it grows, is safe Rust that the compiler checks.
- **Every `unsafe` block states why it is sound**, in a `// SAFETY:` comment.
- **The trusted core is measured.** CI counts the `unsafe` code on every pull request, so any growth is easy to see.
- **Proofs over time.** The parts of the trusted core that matter most, such as page tables and memory allocation, are candidates for formal verification.

Only the trusted core is kept small, because a smaller trusted core is easier to review and prove correct.

## Roadmap

| Version | Goal |
|---|---|
| 0.1.0 | Boots on x86-64 in QEMU through Limine (UEFI), writes to the serial port and the screen, reports panics, and CI boots and tests it on every pull request |
| 0.2.0 | CPU setup and interrupts: CPU exceptions are caught and reported, safe handling of stack overflows, timer and keyboard |
| 0.3.0 | Memory: physical memory management, page tables and a kernel heap |
| 0.4.0 | Multitasking: kernel threads, a scheduler and safe locking |
| 0.5.0 | User mode: programs in user mode, system calls and ELF program loading |
| 0.6.0 | Files and shell: a file system layer, a RAM disk and a first shell |

The current milestone and its issues are on the [milestones page](https://github.com/Diafyx/ferux/milestones). Each version is planned in detail when work reaches it.

## Getting started

You need [rustup](https://rustup.rs/) and a linker, and on Linux also `curl`. [Building and running](docs/src/building.md) says how to install them. The toolchain is pinned in `rust-toolchain.toml`. Install it from the repository root:

```sh
rustup toolchain install
```

The workspace has four crates:

| Crate | Purpose |
|---|---|
| `kernel` | The kernel, built for the `x86_64-unknown-none` target |
| `ferux-core` | The trusted core, the only crate that may contain `unsafe` code |
| `ferux-abi` | The numbers of the system calls and their errors, for the kernel and for programs |
| `xtask` | The build tool, run with `cargo xtask` |

Build the kernel and the boot files, then boot Ferux in QEMU:

```sh
cargo xtask build
cargo xtask run
```

`cargo xtask run` needs QEMU and the OVMF UEFI firmware. See [Building and running](docs/src/building.md) for the setup on Linux and Windows.

### Checks

CI runs these checks on every pull request. Run them locally before you push:

```sh
cargo fmt --all --check
cargo clippy -p kernel --target x86_64-unknown-none --lib --bins --test '*' -- -D warnings
cargo clippy --workspace --exclude kernel --all-targets -- -D warnings
cargo clippy -p kernel --lib --tests -- -D warnings
cargo test --workspace
cargo +nightly-2026-12-16 miri test -p ferux-core -p kernel --lib
cargo doc --no-deps -p ferux-abi -p ferux-core -p kernel --lib --all-features --document-private-items --target x86_64-unknown-none
cargo doc --no-deps -p xtask --document-private-items
cargo xtask build
cargo xtask test
cargo xtask test --release
cargo xtask image
cargo xtask check-image target/image/ferux-x86_64.iso
```

`cargo miri` needs a nightly version of Rust. See [Unit tests under Miri](docs/src/testing.md#unit-tests-under-miri).

CI also checks dependencies with [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) (`cargo deny check`), and builds the documentation and checks its links. See [Building the documentation](docs/src/building.md#building-the-documentation).

## Releases

Each release on the [releases page](https://github.com/Diafyx/ferux/releases) has a bootable ISO image for x86-64, built and tested in CI, with its SHA-256 checksum and a build provenance attestation. Check a download with the [GitHub CLI](https://cli.github.com/), for example for version 0.4.0:

```sh
gh attestation verify ferux-0.4.0-x86_64.iso --repo Diafyx/ferux --signer-workflow Diafyx/ferux/.github/workflows/release.yml --source-ref refs/tags/v0.4.0
```

Then boot it in QEMU with UEFI firmware, here with the OVMF path on Debian and Ubuntu:

```sh
qemu-system-x86_64 -machine q35 -m 256M -drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd -cdrom ferux-0.4.0-x86_64.iso -serial stdio
```

See [Releases](docs/src/releases.md) for the details and for how a release is made. The changes in each release are listed in [CHANGELOG.md](CHANGELOG.md).

### Supported platforms

| Platform | Firmware | Status |
|---|---|---|
| x86-64 in QEMU | UEFI | Supported, tested in CI |
| x86-64 hardware | UEFI | Not tested |

BIOS boot and other architectures are not supported.

## Documentation

The technical documentation is a book in [`docs/`](docs/), built with [mdBook](https://github.com/rust-lang/mdBook). It explains how Ferux is designed and how its parts work. Start with the [introduction](docs/src/introduction.md) and the [architecture overview](docs/src/architecture.md).

## Contributing

Issues and pull requests are welcome. Please read the [contributing guide](CONTRIBUTING.md) first, then open an issue. Every change goes through an issue and a reviewed pull request, and every commit must be signed and signed off. For anything larger than a small fix, agree on the approach in the issue before you write code.

Everyone taking part in Ferux is expected to follow the [code of conduct](CODE_OF_CONDUCT.md).

## Security

To report a security vulnerability, follow the [security policy](SECURITY.md). Please do not open a public issue.

## License

Ferux is licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).
