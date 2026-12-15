# Rust Firebird Client

![Build](https://github.com/fernandobatels/rsfbclient/workflows/testing_changes/badge.svg)
[![Crate](https://img.shields.io/crates/v/rsfbclient.svg)](https://crates.io/crates/rsfbclient)
[![API](https://docs.rs/rsfbclient/badge.svg)](https://docs.rs/rsfbclient)
[![github sponsors](https://img.shields.io/github/sponsors/fernandobatels)](https://github.com/sponsors/fernandobatels)

A [Firebird](https://firebirdsql.org/) client library for the [Rust programming language](https://rust-lang.org/).

## [How to use](https://docs.rs/rsfbclient/latest/rsfbclient/index.html#how-to-use-it)

## [Examples](https://github.com/fernandobatels/rsfbclient/tree/master/rsfbclient/examples)

## Features

- [x] Rust API
- [x] Dynamic link with fbclient
- [x] Dynamic loading of fbclient (.dll, .so or .dylib)
- [x] Pure Rust client, without fbclient
- [x] ARM support
- [x] Firebird embedded support
- [x] Events and services (backup, restore, ...)
- [x] Diesel backend and r2d2 connection pool
- [x] Date and time values as `chrono` (feature `chrono`, on by default) or `jiff` (feature `jiff`); disable the default features to use neither

## Crates

| Crate | Description |
|---|---|
| [rsfbclient](https://github.com/fernandobatels/rsfbclient/tree/master/rsfbclient) | High-level API, the crate most users need |
| [rsfbclient-core](https://github.com/fernandobatels/rsfbclient/tree/master/rsfbclient-core) | Core traits and types shared by the backends |
| [rsfbclient-native](https://github.com/fernandobatels/rsfbclient/tree/master/rsfbclient-native) | Backend using the official fbclient library |
| [rsfbclient-rust](https://github.com/fernandobatels/rsfbclient/tree/master/rsfbclient-rust) | Pure Rust backend implementing the wire protocol |
| [rsfbclient-derive](https://github.com/fernandobatels/rsfbclient/tree/master/rsfbclient-derive) | Derive macros |
| [rsfbclient-diesel](https://github.com/fernandobatels/rsfbclient/tree/master/rsfbclient-diesel) | Firebird backend for Diesel |
| [r2d2_firebird](https://github.com/fernandobatels/rsfbclient/tree/master/r2d2_firebird) | Firebird support for the r2d2 connection pool |

## Contributing

- [Contributing guide](https://github.com/fernandobatels/rsfbclient/blob/master/CONTRIBUTING.md): how to send changes, commits, stacked PRs and testing.
- [API design](https://github.com/fernandobatels/rsfbclient/blob/master/API_DESIGN.md): how the public API is organized and the patterns new code must follow.

## License

[MIT](https://github.com/fernandobatels/rsfbclient/blob/master/LICENSE)
