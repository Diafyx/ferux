# Introduction

Ferux is a general-purpose operating system written in Rust, engineered for safety and correctness. This book is its technical documentation. It explains how Ferux is designed, how its parts work, and why.

> [!NOTE]
> Ferux is pre-alpha. It does not boot yet, and this book describes only what exists today.

## Chapters

- [Architecture overview](architecture.md) describes the crates, the trusted core and the rules for `unsafe` code.
- [Building and running](building.md) describes the toolchain, the build, the checks and how to build this book.

## The book and the API documentation

Each crate also has API documentation, generated from its source code by rustdoc. The API documentation describes single functions and types. This book describes the design as a whole: what each part is for and how the parts fit together.

## Keeping the book current

A pull request that adds or changes a feature updates the matching chapter in the same pull request. The source of this book is in `docs/src` in the [repository](https://github.com/Diafyx/ferux). CI builds the book on every pull request and fails if an internal link is broken.

See the [contributing guide](https://github.com/Diafyx/ferux/blob/main/CONTRIBUTING.md) for how changes are proposed and reviewed.
