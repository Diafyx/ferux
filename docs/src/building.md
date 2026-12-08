# Building and running

## Toolchain

Ferux is built with a pinned nightly Rust toolchain. Nightly is needed for features that are not stable yet, such as the `x86-interrupt` calling convention and custom test frameworks. The date is pinned in `rust-toolchain.toml`, so every machine and every CI run uses the same compiler.

Install [rustup](https://rustup.rs/), then install the toolchain from the repository root:

```sh
rustup toolchain install
```

This installs the pinned compiler with the `rust-src`, `rustfmt`, `clippy` and `llvm-tools` components and the `x86_64-unknown-none` target. Cargo then uses it for every command in the repository.

## Building the kernel

```sh
cargo build -p kernel --target x86_64-unknown-none
```

The kernel binary is written to `target/x86_64-unknown-none/debug/kernel`.

The kernel has no boot entry point yet, so the linker warns that it cannot find the entry symbol `_start`. This is expected until Ferux boots.

## Running

Ferux does not boot yet. This section will describe how to run Ferux in QEMU once the build tool can create a boot image.

## Checks

CI runs these checks on every pull request. Run them before you push:

```sh
cargo fmt --all --check
cargo clippy -p kernel --target x86_64-unknown-none -- -D warnings
cargo clippy --workspace --exclude kernel --all-targets -- -D warnings
cargo test --workspace --exclude kernel
```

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
