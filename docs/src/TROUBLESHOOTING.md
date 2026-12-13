# Logging and Troubleshooting

## Turning On the Log

The library writes nothing unless you ask, except the one line of a
program [failing closed](CONFIGURATION.md#failing-closed): a program's
standard error belongs to the program, and a line from the library could
end up in its output. Name a destination:

```sh
LIBTIMEWARP_LOG=/tmp/timewarp.log ...    # append to a file
LIBTIMEWARP_LOG_FD=2 ...                 # write to standard error
```

Every program of the session appends to the same file, one whole line at a
time. The file is created readable by you alone. A file the library cannot
open gets no lines and no complaint: the path must not be a symbolic link,
and its directory has to exist.

A line looks like this:

```text
libtimewarp[26663] error: LIBTIMEWARP_RATE: not a valid value
```

## What Gets Logged

| Level | Event |
| --- | --- |
| `error` | A [wrong value](CONFIGURATION.md#when-a-value-is-wrong), a hook that fails to load, or a session file the program cannot use. The program is running on real time. Or a `LIBTIMEWARP_LOG_FD` that names no open descriptor, which sends the lines to `LIBTIMEWARP_LOG` instead; the program is faked as usual. |
| `warn` | A program that was changing the clock appears to have died mid-change. The session recovers by itself. Or, on FreeBSD, a Go program built by a Go release the library does not match, named in the line when Go 1.18 or later built the program; that program's Go code reads real time. Or a program started with nothing in its environment for the session's name to take the place of, or whose starting environment the library could not find; the programs a Go program like it starts begin sessions of their own. |
| `info` | A setting this build of the library ignores, such as asking for Go support from a build without it, or a program the library cannot fake Go in. |
| `debug` | On FreeBSD, a program that is not written in Go, so has no Go clock routines to take over. |

A healthy session logs nothing at `info` or above, except the `warn` line
of a program started with neither `LIBTIMEWARP__SHARED_FILE` nor a variable
that only a new session reads, such as one that takes every setting from
the [configuration file](CONFIGURATION.md#the-configuration-file), and
that of a program whose starting environment the library could not find.
Each problem is logged once per program.

## Faults

Log lines can be lost with a closed file. So a problem that sends a program
to real time is also recorded in its session, where
[`libtimewarp info`](CLI.md#output) shows it long after the program is
gone:

```text
keeper=null
...
fault=bad_value
fault-pid=28964
```

`fault-pid` is the program that hit the problem. A problem in the program
that created the session sends the whole session to real time, which
`keeper=null` shows. A problem in a program that joined later, such as a
hook that fails to load there, sends only that program to real time, and the
rest of the session carries on.

The session keeps the first fault it gets. Later ones appear only in the
log, and so does a problem met before there is a session to record it in: a
configuration file that cannot be used, both command lists set, a session
directory that cannot be used, or a session a program inherited that it
cannot open. `libtimewarp info` then finds no session of that program's.

## Common Problems

**Nothing is faked.**

- Check the library path in `LD_PRELOAD` or `DYLD_INSERT_LIBRARIES`. Use an
  absolute path. Run with `LIBTIMEWARP_LOG_FD=2` to see errors.
- A statically linked program never loads the library. `file ./program`
  says whether it is dynamically linked. Go programs are statically linked
  by default; see [Go](PLATFORMS.md#go).
- On FreeBSD, a Go program built by a Go release outside 1.21 through 1.27
  may run on real time. A `warn` line in the log names the release; see
  [Go](PLATFORMS.md#go).
- On macOS, system programs and programs started through `/bin/sh` refuse
  the library; see [macOS](PLATFORMS.md#macos).
- The program may be on `LIBTIMEWARP_SKIP_CMDS`, or missing from
  `LIBTIMEWARP_ONLY_CMDS`, perhaps in a
  [configuration file](CONFIGURATION.md#the-configuration-file).
- `libtimewarp info` may show a fault: an earlier wrong value sent the whole
  session to real time.
- The session directory may have no room left for another session file; see
  [Cleaning Up](SESSIONS.md#cleaning-up).

**A child program ignores its own settings.** It joined its parent's
session, as every child does. See
[One Clock per Process Tree](SESSIONS.md#one-clock-per-process-tree).

**The programs a Go program starts are on a clock of their own.** The Go
program was started with no clock, Go, hook, or timekeeper setting and no
`LIBTIMEWARP__SHARED_FILE` in its environment, perhaps because its settings
are in the configuration file, and a `warn` line in the log says so. Start
it with `LIBTIMEWARP__SHARED_FILE=` set to empty; see
[How Programs Find the Session](SESSIONS.md#how-programs-find-the-session).

**A Go program reads a setting it was started with as empty.** The
session's name took its place in the environment the program started
with. See [How Programs Find the Session](SESSIONS.md#how-programs-find-the-session).

**A program hangs after a freeze and never recovers.** Threads that slept
under a frozen clock stay asleep after a thaw. Restart the program. See
[What Gets Faked](COVERAGE.md#sleeps-timeouts-and-timers).

**HTTPS or git fails under a shifted date.** Certificates look expired or
not yet valid on the faked date. Exclude those programs with
[`LIBTIMEWARP_SKIP_CMDS`](CONFIGURATION.md#excluding-commands). For git
over HTTPS, name `git-remote-https` too, the helper that makes the
connection.

**The command-line tool cannot find the session.** It looks in the
[session directory](SESSIONS.md#where-they-live) its own environment
computes. Run it with the same `LIBTIMEWARP_SESSION_DIR`, `XDG_RUNTIME_DIR`,
`TMPDIR`, and configuration file as the faked program, or pass `--dir` or `--session`. With
`--pid`, give a process started by the faked program; for the program you
started yourself, use `--creator`.

**A session file is refused after an upgrade.** Delete it and start the
program again; see [After an Upgrade](SESSIONS.md#after-an-upgrade).
