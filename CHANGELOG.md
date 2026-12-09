# Changelog

All notable changes to Ferux are listed in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Ferux follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0] - 2026-12-09

The first release. Ferux boots on x86-64 in QEMU with UEFI firmware, writes its log to the serial port and the screen, and halts.

### Added

- Boot through the Limine boot protocol, with the kernel entry point and the Limine requests in the trusted core `ferux-core`.
- A serial port driver and a kernel log with the levels `ERROR`, `WARN`, `INFO` and `DEBUG`. At boot, the kernel logs the bootloader, the screen and the memory map.
- A framebuffer text console that shows the kernel log on the screen, using the Spleen 8x16 font.
- Kernel panic reports on the serial port and the screen, with the message and the source location. A report also appears when the panic happens while the serial or console lock is held.
- The `cargo xtask` build tool. It downloads Limine and checks its SHA-256 checksums, builds the boot files, runs Ferux in QEMU, runs the tests in QEMU, and builds and checks the release image.
- Tests that boot the kernel and test kernels in QEMU and check their serial output.
- A UEFI ISO image for x86-64, built by the release workflow, booted in QEMU before release, and published with its SHA-256 checksum and a build provenance attestation.
- CI on every pull request: formatting, Clippy and unit tests on Linux and Windows, the boot files, the tests in QEMU, the release image, a count of `unsafe` code in the trusted core, a dependency check with cargo-deny, and the documentation build with a link check.
- A pull request check for the Developer Certificate of Origin sign-off, and size labels set from the number of changed lines.
- The technical documentation as an mdBook: architecture, building and running, boot and serial output, the framebuffer console, panic reports, testing and releases.
- The project files: license, notice, contributing guide, code of conduct, security policy, issue forms and the pull request template.

[Unreleased]: https://github.com/Diafyx/ferux/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Diafyx/ferux/releases/tag/v0.1.0
