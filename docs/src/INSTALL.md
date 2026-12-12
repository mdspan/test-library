# Installation

libtimewarp is built from source with Cargo.

## Requirements

<!-- TODO: platform support is implicit from the README.md -->
- A 64-bit Linux, macOS, or FreeBSD system, on `x86_64` or `aarch64`.

- Rust.

## Building

From the repository root:

```sh
cargo build --release
```

This builds the library and the command-line tool into `target/release`:

| File | What it is |
| --- | --- |
| `libtimewarp.so` (`libtimewarp.dylib` on macOS) | The main library. |
| `libtimewarp` | The [command-line tool](CLI.md) that changes the clock live. |

The C header for writing a [hook](HOOKS.md) is `include/libtimewarp_hook.h`.

Put the library anywhere you like. The examples in this guide use the
build directory:

```sh
export TIMEWARP=$PWD/target/release/libtimewarp.so     # libtimewarp.dylib on macOS
```

Use an absolute path. Programs that change directory, and the programs they
start, still need to find the library.

## Leaving Out Go Support

Faking Go programs on Linux and FreeBSD takes code that the rest of the
library does without. To build without it:

```sh
cargo build --release -p interposer --no-default-features
```

Everything else works the same. Programs that read the clock without
libc, Go programs among them, then see the real time. The
same effect is available for a single run through
[`LIBTIMEWARP_EMULATE_VDSO=0`](CONFIGURATION.md#go-and-programs-that-bypass-libc).

## The Command-Line Tool

The tool runs from `target/release/libtimewarp`, or from Cargo's `bin`
directory after `cargo install --path cli`; see
[The Command-Line Tool](CLI.md#installing).
