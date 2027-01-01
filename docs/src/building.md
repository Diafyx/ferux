# Building and running

## Toolchain

Ferux is built with stable Rust. It uses no unstable language or library features, so it does not need a nightly toolchain. The exact version is pinned in `rust-toolchain.toml`, so every machine and every CI run uses the same compiler. A new version is pinned in its own pull request.

Install [rustup](https://rustup.rs/), then install the toolchain from the repository root:

```sh
rustup toolchain install
```

This installs the pinned compiler with the `rust-src`, `rustfmt`, `clippy` and `llvm-tools` components and the `x86_64-unknown-none` target. Cargo then uses it for every command in the repository.

Rust needs a linker to build `xtask` and the unit tests. On Windows, the rustup installer offers to install the Visual Studio build tools, which include one. On Debian and Ubuntu, install one with a C compiler. The build also needs `curl`:

```sh
sudo apt update
sudo apt install build-essential curl
```

## Building

The build tool `xtask` builds the kernel and everything needed to boot it:

```sh
cargo xtask build
```

It does three things:

1. It builds the kernel for `x86_64-unknown-none`. The kernel is written to `target/x86_64-unknown-none/debug/kernel`. The build stops with an error if the file has a [boot request](boot.md#limine-requests) that is not from `ferux-core`.
2. It downloads the [Limine](https://github.com/limine-bootloader/limine) bootloader, an exact release set in `xtask/src/limine.rs`, and checks the SHA-256 checksum of the download and of each file it takes from it. A file with a wrong checksum is deleted, and the build stops with an error. The checked files are cached in `target/limine/`, so later builds need no network.
3. It lays out the boot directory, which QEMU uses as a FAT drive:

   ```text
   target/boot/
     EFI/BOOT/BOOTX64.EFI   Limine, started by the UEFI firmware
     EFI/BOOT/limine.conf   the Limine configuration
     boot/ferux             the kernel
   ```

   If a kernel has [modules](boot.md#modules), their files are in `boot/modules/`, and the Limine configuration has a line for each one. `KERNEL` in `xtask/src/modules.rs` is the list of the modules of the Ferux kernel, for the boot directory and for the ISO image. It is empty for now. A name can have small letters, digits, `-`, `_` and `.`. It starts with a letter or a digit, and has at most 64 characters.

The download uses the `curl` and `tar` programs. Windows 10 and later and macOS include both. On Linux, install `curl` as shown above if it is missing.

To build only the kernel, run `cargo build -p kernel --target x86_64-unknown-none`.

### Updating Limine

To move to a new Limine release, change the version and all SHA-256 checksums in `xtask/src/limine.rs` in the same commit. The checksums are those of the release file `limine-binary.tar.gz` and of the four files the build takes from it: `BOOTX64.EFI`, `limine-uefi-cd.bin`, `LICENSE` and `3RDPARTY.md`.

## Building the ISO image

```sh
cargo xtask image
```

This builds the kernel with `--release` and writes a bootable ISO image to `target/image/ferux-x86_64.iso`. The chapter [Releases](releases.md) describes what is in it. The release profile in `Cargo.toml` keeps the integer overflow checks and debug assertions on, so the release kernel checks as much as a debug build.

The image is written by [xorriso](https://www.gnu.org/software/xorriso/). On Debian and Ubuntu, install it with:

```sh
sudo apt install xorriso
```

On Windows, build the image in WSL.

## Running

Ferux runs in [QEMU](https://www.qemu.org/), with OVMF as the UEFI firmware.

On Debian and Ubuntu, install both with:

```sh
sudo apt install qemu-system-x86 ovmf
```

On Windows, install QEMU from [qemu.org](https://www.qemu.org/download/#windows). It includes the UEFI firmware as `share\edk2-x86_64-code.fd`, and `xtask` finds it in the default install folder. The installer does not add QEMU to the `PATH`. Add its folder, by default `C:\Program Files\qemu`, to the `PATH`, or set `FERUX_QEMU` to the full path of `qemu-system-x86_64.exe`. Open a new terminal after you change the `PATH`. If QEMU is in another folder, also set `FERUX_OVMF` to the full path of its `edk2-x86_64-code.fd`. CI tests Ferux on Windows with QEMU 11.1.0, from the installers that page links to. Windows security features such as Smart App Control can block QEMU and newly built programs. In that case, build and run Ferux in WSL with the Debian and Ubuntu steps, starting with rustup. If WSL cannot open the QEMU window, run QEMU without one, as shown below.

Then build and boot Ferux:

```sh
cargo xtask run
```

QEMU starts with the boot directory as a drive and the serial port on the terminal. What the firmware writes to this drive goes to a temporary file, so the boot directory does not change. Limine starts, loads the kernel and prints its progress on the serial port. The kernel then writes its log to the serial port and the QEMU window, and waits. Keys that you type in the QEMU window appear in the log, see [Keyboard](keyboard.md). The chapter [Boot and serial output](boot.md) shows what the output looks like.

QEMU keeps running while the kernel waits. Stop it with Ctrl+C in the terminal, or close its window. QEMU runs with `-no-reboot`, so if the CPU resets after a fatal error, QEMU exits instead of starting again.

Arguments after `--` are passed to QEMU. For example, to run without a window:

```sh
cargo xtask run -- -display none
```

### Debugging with GDB

```sh
cargo xtask run --gdb
```

QEMU stops before the first instruction and waits for GDB on `localhost:1234`. The command prints how to connect GDB with the kernel's symbols. The addresses in the kernel file start at 0, but Limine loads the kernel at `0xffffffff80000000`. The printed command gives GDB this offset. Without it, breakpoints are set at the wrong addresses.

### Settings

| Variable | Meaning |
|---|---|
| `FERUX_QEMU` | The QEMU program to run. The default is `qemu-system-x86_64` from the `PATH`. |
| `FERUX_OVMF` | The OVMF firmware code file. By default, `xtask` searches the usual install locations on Linux, macOS and Windows. |

A relative path in these variables starts at the current folder. A plain program name in `FERUX_QEMU` is searched in the `PATH`, so write `./` in front of a program in the current folder.

## Checks

CI runs these checks on every pull request. Run them before you push:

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

`cargo xtask test` and `cargo xtask check-image` need QEMU and OVMF, and `cargo xtask image` needs xorriso. The chapter [Testing](testing.md) describes what they check. `cargo miri` needs a nightly version of Rust, see [Unit tests under Miri](testing.md#unit-tests-under-miri).

The two `cargo doc` commands build the code documentation, which is written in the comments of the source. They must give no warnings: CI treats each one as an error, such as a link to something that does not exist. The result is in `target/x86_64-unknown-none/doc` for the kernel crates and in `target/doc` for `xtask`.

CI also checks dependencies with [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) (`cargo deny check`), and builds this book and checks its links as described below.

## Building the documentation

The book is built with [mdBook](https://github.com/rust-lang/mdBook), and its links are checked with [lychee](https://github.com/lycheeverse/lychee). CI uses mdBook 0.5.4 and lychee 0.24.2. Install both from their release pages, or with `cargo install`.

Build the book from the repository root:

```sh
mdbook build docs
```

The book is written to `docs/book`. Open `docs/book/index.html` in a browser. To rebuild the book on every change while you write, run `mdbook serve docs --open`.

Check the links in the built book:

```sh
lychee --offline --no-progress --no-ignore --include-fragments=anchor-only --extensions html --root-dir "$PWD/docs/book" docs/book
```

This checks every link between pages of the book, including links to a heading on a page. With `--offline`, links to other websites are skipped. `--root-dir` is needed because the 404 page links from the root of the site. A chapter that is listed in `SUMMARY.md` but has no file is an error when the book is built.
