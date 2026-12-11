# Introduction

libtimewarp is a library that virtualizes a program's time without requiring
the binary to be re-compiled, instrumented, or otherwise changed.
It is optimized for performance, runs across macOS, Linux, and FreeBSD (currently limited to `x86-64` and `aarch64`),
and supports Go executables.

## Examples

- **Set the time:** make a program think it's January 1, 2100.

- **Change how fast time passes:** run a program's clock at 30x real speed,
  0.5x real speed, or freeze it outright.

- **Change the clock live:** shift, set, speed up, or freeze a running
  program from another terminal.

- **Treat clocks differently:** make the monotonic clock tick at 0.5x speed
  while the realtime clock ticks at 2x speed.

- **Fine-grained control:** [hooks](HOOKS.md) allow you to intercept the program's
  clock reads and execute your own logic.


## Where to Start

[Installation](INSTALL.md) builds the library, and [First Steps](FIRST_STEPS.md)
walks through faking a program and changing its clock while it runs.


<!-- TODO: we should put benchmarks here, including the live modification case (we should be much faster there)-->
<!-- my system uses HPET so we would have to run the benchmarks on another system that has TSC -->
## Compared With libfaketime

This library is similar in function to [libfaketime](https://github.com/wolfcw/libfaketime).
Some differences:

- **Go programs.** libfaketime cannot fake dynamically linked Go programs.

- **Live changes.** libfaketime rereads a configuration file every so
  often. libtimewarp changes are immediate, through a controller.

- **Monotonic clocks stay monotonic** when the settings change mid-run.

- **Signal handlers.** A libfaketime clock read from a signal handler can
  deadlock. A libtimewarp read cannot.

- **Clocks are grouped.** libfaketime applies one transformation to every
  clock. libtimewarp allows for the wall clocks, the monotonic clocks, and the CPU
  clocks to be configured independently.

<!-- TODO: this part doesn't belong in README.md, which is an introduction; it's too technical for an introduction -->
## What It Promises

- **Monotonic clocks never run backwards**, in any process, including
  while you change them.
- **The wall clock moves backwards only when you move it**, or when the
  system clock it follows steps back. [Clocks and Families](CLOCKS.md#timebases)
  shows how to shut the second case out.
- **A change reaches every process at once.** The next read in every
  process of the tree sees it.
- **A crash never breaks the clock.** A process that dies while changing
  the clock leaves the others reading a valid time.
- **Clock reads are safe in signal handlers.**
