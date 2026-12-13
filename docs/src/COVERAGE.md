# What Gets Faked

Every program that reads the time, waits, or looks at file dates through the
C library is covered, whatever language it is written in. The library
always fakes everything in this chapter; there is no setting to pick among
the groups.

## Reading the Clock

| Platform | Functions |
| --- | --- |
| all | `clock_gettime`, `gettimeofday`, `time`, `timespec_get` |
| Linux, macOS | `ftime` |
| all, CPU time | `clock`, `times`, and `getrusage` for the process itself, its children, and, where the platform has it, the calling thread |
| Linux | `syscall()` with `SYS_clock_gettime`, `SYS_gettimeofday`, or `SYS_time` |
| macOS | `mach_absolute_time`, `mach_continuous_time`, `mach_approximate_time`, `mach_continuous_approximate_time`, `clock_gettime_nsec_np`, and `clock_get_time` on a port from `host_get_clock_service` |

A function that names no clock, `time` or `gettimeofday` for instance, reads
the wall clock, and one that reports CPU time reads the CPU clock of the
process or thread it asks about. Each clock follows its
[family](CLOCKS.md).

The timezone `gettimeofday` can be handed, and the two zone fields `ftime`
fills, are not faked: they come back as the system leaves them without the
library.

`timespec_get` reads the wall clock for `TIME_UTC`. Where the C library has
the other bases of C23, `TIME_MONOTONIC` from FreeBSD 14 and glibc 2.43 on
and the two CPU-time bases from that glibc on, each reads the clock it
stands for.

`getrusage` scales the user and system CPU times and leaves every other
field as the system reported it. `times` also returns a count of elapsed
ticks, which follows the Monotonic family.

## Sleeps, Timeouts, and Timers

| Group | Platform | Functions |
| --- | --- | --- |
| sleeps | all | `nanosleep`, `sleep`, `usleep` |
| sleeps | Linux, FreeBSD | `clock_nanosleep`, `thrd_sleep` |
| sleeps | Linux | `syscall()` with `SYS_nanosleep` or `SYS_clock_nanosleep` |
| sleeps | macOS | `mach_wait_until` |
| timeouts | all | `poll`, `select`, `pselect`, `pthread_cond_timedwait`, `aio_suspend` |
| timeouts | Linux, FreeBSD | `ppoll`, `pthread_mutex_timedlock`, `sem_timedwait`, `sigtimedwait`, `pthread_rwlock_timedrdlock`, `pthread_rwlock_timedwrlock`, `pthread_timedjoin_np`, `recvmmsg`, `cnd_timedwait`, `mtx_timedlock`, `mq_timedsend`, `mq_timedreceive` |
| timeouts | Linux | `epoll_wait`, `epoll_pwait`, `epoll_pwait2`, `sem_clockwait`, `pthread_cond_clockwait`, `pthread_mutex_clocklock`, `pthread_rwlock_clockrdlock`, `pthread_rwlock_clockwrlock`, `pthread_clockjoin_np`, `aio_suspend64` |
| timeouts | Linux | `syscall()` with `SYS_futex` or `SYS_futex_waitv` |
| timeouts | Linux, glibc | `__poll_chk` and `__ppoll_chk`, which `poll` and `ppoll` become in a program compiled with `_FORTIFY_SOURCE` |
| timeouts | FreeBSD, macOS | `kevent`, and on macOS `kevent64` |
| timeouts | FreeBSD | `_umtx_op` with `UMTX_OP_WAIT`, `UMTX_OP_WAIT_UINT`, or `UMTX_OP_WAIT_UINT_PRIVATE` |
| timers | all | `setitimer`, `getitimer`, `alarm` |
| timers | Linux, FreeBSD | `timer_settime`, `timer_gettime` |
| timers | Linux | `timerfd_settime`, `timerfd_gettime` |

A wait lasts as long as the faked clock says it should. At rate 10,
`sleep(10)` returns after one real second, and a deadline one faked hour
away arrives after six real minutes.

Each wait follows the family of the clock it measures:

- A duration that names no clock follows Monotonic: the sleeps
  `nanosleep`, `sleep`, `usleep`, and `thrd_sleep`, and the timeouts of
  `poll`, `ppoll`, `select`, `pselect`, `epoll`, `kevent`, `sigtimedwait`,
  `aio_suspend`, and `recvmmsg`. So does `mach_wait_until`.
- `clock_nanosleep`, `timer_settime`, timerfds, condition variables, and
  the calls with `clock` in their name, such as `sem_clockwait` and
  `pthread_mutex_clocklock`, follow the clock they were given.
- A deadline that names no clock follows Realtime: those of
  `sem_timedwait`, the timed mutex, rwlock, and thread-join calls,
  `cnd_timedwait`, `mtx_timedlock`, `mq_timedsend`, and `mq_timedreceive`.
  So does `alarm`.
- `setitimer` follows Realtime for `ITIMER_REAL`, and Cpu for the other
  two.
- A futex wait follows Monotonic, or Realtime where its operation reads the
  deadline on the wall clock: `FUTEX_CLOCK_REALTIME`, `FUTEX_LOCK_PI`, and a
  `futex_waitv` that names `CLOCK_REALTIME`.

**A futex wait is covered where it goes through `syscall()`.** The C
library has no function for one, so a library that builds its own locks asks
for it by number: libstdc++ behind `std::future` and its semaphores, Rust's
standard library behind `Condvar`, `thread::park_timeout`, and the channels,
and GLib, Qt, and abseil. The timeout of `FUTEX_WAIT`, `FUTEX_WAIT_BITSET`,
`FUTEX_WAIT_REQUEUE_PI`, `FUTEX_LOCK_PI`, and `FUTEX_LOCK_PI2` is converted,
along with the deadline of `futex_waitv`. A program that makes the system
call with an instruction of its own, the Go runtime for one, waits on real
time.

On FreeBSD the same kind of wait is a call to `_umtx_op`, which Rust's
standard library makes there. Its three operations that wait on a word are
converted, on the clock the call names, or on `CLOCK_REALTIME`, as the
system takes it, where the call names none.

**A wall clock set before 1970 still times its deadlines.** A program
under such a clock names deadlines before 1970, and its waits and timers
come due when the faked clock reaches them. Under a clock at 1970 or later,
a deadline before 1970 gets the answer the system gives it, an error from
some calls and an immediate timeout from others.

**A wait is converted once, when it starts.** A change you make while a
program sleeps reaches that sleep's end only if the program sleeps again.
Timers behave the same way: a timer is converted when it is armed.

**A wait ends no earlier than asked.** The real time a wait or a timer is
converted to rounds up to the next whole nanosecond, so the faked clock has
advanced at least as far as the call asked by the time it ends. At a rate
above 0 and up to 1, the interval `timer_gettime` or `timerfd_gettime` reads
back is the interval the timer was armed with. Above 1 it can read a few
nanoseconds more, fewer than the rate. Under a frozen clock, a query of an
armed timer reads the longest duration there is, about 292 years, for the
time left and for an interval alike.

**A timer you arm stays armed.** However fast the clock runs, a timer armed
for any time at all fires, at once when its real time comes to less than
the call can carry, and one given any interval at all repeats. A query of
an armed timer, the old value an arm hands back included, never reads as
nothing left. `setitimer`, `getitimer` and `alarm` count in microseconds
underneath, and every value converted for them rounds up to the next whole
microsecond.

**Timers and condition variables keep the clock they were made with.** A
POSIX timer, a timerfd, and a condition variable are measured against the
clock they were created on, however many a program makes. A condition
variable initialized again follows the clock it was given last, whether or
not it was destroyed in between. On Linux a timerfd's clock comes from
`/proc`, so a copy made with `dup`, `dup2`, `dup3`, or `fcntl` follows it
too. The library keeps the clock of up to 4096 live POSIX timers, and of as
many condition variables a program builds on a clock other than the wall
clock. A deadline on any other condition variable, which includes one
another program built in memory the two share, and on a timer past that
number, is read on whichever of `CLOCK_REALTIME` and `CLOCK_MONOTONIC`
reads nearer the deadline, which is the right one unless the deadline is
decades away or you set the wall clock close to the monotonic clock's
reading; one made on any other clock has its deadline read on the nearer
of those two. A timer it
could not keep that is armed for a duration rather than a deadline, or
queried, runs on real time. Where `/proc` cannot be read, a timerfd under a
number some other timerfd was created under follows that one's clock. On
macOS every condition variable waits on the wall clock.

**Freezing is one way.** A sleep that starts under rate 0 gets the longest
wait there is, about 292 years, and a wait for a wall-clock deadline lasts
until 2262, the last date the clock can name. Where the system's own limit
for a call is shorter, the call waits that long: about 24 days for `poll`,
`epoll_wait`, and `epoll_pwait`, about 34 years for the interval timers on
FreeBSD, and on macOS about three years for `select` and the interval
timers and about 68 years for `pselect` and the `kevent` calls, among
others. Setting the rate back leaves it asleep, so every thread
that sleeps while the clock is frozen stays asleep until the program is
killed. A sleep already under way when you freeze still ends on time,
since a wait is converted once, and the next one the thread starts under
the freeze is the one that never ends. A zero-length sleep or timeout still
returns at once, as does a wait for a deadline the frozen clock has already
reached, and a timer armed for such a deadline fires at once. Plan on
restarting a frozen program, or freeze the wall clock alone with
`LIBTIMEWARP_REALTIME_RATE=0`, which leaves the waits that follow the
monotonic clocks running.

## File Timestamps

A file you write under a faked clock shows a modification time from the
faked clock, and a file's dates follow the faked wall clock's speed.

| Platform | Functions |
| --- | --- |
| all | `stat`, `fstat`, `lstat`, `fstatat`, for the access, modification, and change times, and on macOS and FreeBSD the birth time; `utime`, `utimes`, `futimes`, `lutimes`, `utimensat`, `futimens` |
| Linux | `statx`, which carries the birth time as well, and `syscall()` with `SYS_statx`, which is how Node reads a file's dates |
| Linux, glibc | `__xstat`, `__fxstat`, `__lxstat`, `__fxstatat`, and their `64` spellings, which is how a program built against a glibc older than 2.33 calls `stat` and its neighbors |
| where they exist | the `64` and `$INODE64` spellings of the above |

Reading a date converts it from real time to faked time, and setting one
converts it back, so a file you touch now shows now to every program in the
session. A timestamp from 1970 or later that would fall before 1970 on the
faked clock shows as 1970; one already before 1970 converts like any other.
A date before 1677-09-21 or after 2262-04-11, which some filesystems
keep, is not converted either way. The birth time FreeBSD reports for a
file whose filesystem keeps none, one second before 1970, is not converted
either.
Under a frozen wall clock, setting a date stores the real current time.

A date you set reads back as you set it, to the nanosecond, whichever of
the calls above set it, unless it is before 1970 and lands on a real date from 1970 on,
which shows as 1970 by the rule above. Above a rate of 1 the faked clock
skips nanoseconds, and a date reads back fewer than that many nanoseconds
later. With a wall clock [timebase](CLOCKS.md#timebases) other than
`CLOCK_REALTIME`, each date of each read and each set converts against its
own pair of readings of the two clocks, so a date can move by microseconds
from one read to the next, two dates that are equal on disk can read
microseconds apart in one `stat`, and one set to a whole second can read
back just before it. A date the system refuses, such as a fraction of a second outside its
range, gets the error the system gives it; macOS refuses none.

**A live change to the wall clock moves every file's dates with it.** Each
read and each set converts through the wall clock as it runs at that
moment, so a [change](CONTROL.md) re-dates files dated before it too. After
`libtimewarp shift realtime 1d`, a file you dated 2020-06-01 shows
2020-06-02; after a rate change, a file's age is measured at the new rate
back to when it was written; under a freeze, every file shows the frozen
instant, whenever it was written.

## Setting the Time

`settimeofday`, `clock_settime(CLOCK_REALTIME, ...)`, and `adjtime` change
the session's wall clock, for every program in it, and leave the system
clock alone. `adjtime` applies its whole adjustment at once.

The call succeeds only where the system would have let the program set the
real clock. On Linux and FreeBSD the library asks the system, with a call
that changes nothing, rather than judging by what the program holds: the
`CAP_SYS_TIME` capability counts on Linux only outside a user namespace, so
root under `unshare -r` or in a rootless container gets `EPERM`, and root
counts on FreeBSD only outside a jail, unless the jail was made with
`allow.settime`. On macOS it takes root. Any other program gets `EPERM`, as
it would without the library. `clock_settime` on any other clock of a
family is refused. A clock that is never faked, such as a PTP card's, is
set for real, exactly as it would be without the library: a program that
has the device open for writing can set its clock, and setting another
process's CPU clock fails on Linux with `EPERM`, or on glibc with `EINVAL`
when the nanoseconds lie outside a second.

A session on the `null` keeper, one that fell back after a
[wrong value](CONFIGURATION.md#when-a-value-is-wrong) included, has no
clock to set: there these calls get the refusal a program without
privilege gets, whatever the program holds, and the system clock stays as
it is.

A refused call gets the error the system would have given it. Where a call
is wrong in more than one way, which error that is depends on the system:
a program without privilege that passes a malformed time gets `EINVAL` on
Linux and `EPERM` on FreeBSD and macOS, and FreeBSD answers `EPERM` even for
a clock that cannot be set. On macOS, `adjtime` with no adjustment is
refused, with the library or without it: with `EPERM` for a program that
is not root, and with `EFAULT` for root. Linux sets the clock to no time from
2232-04-18T23:47:16Z on, and glibc 2.31 and later refuse a `settimeofday` that carries both
a time and a timezone; each gets `EINVAL`, as it does without the library.

## What Stays Real

- `clock_getres`, and `adjtimex`, `clock_adjtime`, `ntp_adjtime`,
  `ntp_gettime`, and `stime`.
- `futimesat`, on Linux and FreeBSD. A date set through it is stored as the
  program wrote it, and reads back converted like any other date on disk.
- `syscall()` with any number not listed above on Linux, and with every
  number on FreeBSD and macOS.
- A socket timeout set with `SO_RCVTIMEO` or `SO_SNDTIMEO`. The system
  counts it in real time, so at a rate other than 1 a blocking read or write
  on that socket times out early or late on the faked clock.
- The CPU time `wait3` and `wait4` report for a child that ended, and
  FreeBSD's `wait6`. Under a Cpu rate other than 1 they report the child's
  real usage, where `getrusage(RUSAGE_CHILDREN)` and `times` report it
  scaled, so zsh's `time` and GNU `time`, which read it through `wait4` and
  `wait3`, disagree with what the child read of itself. Bash's `time` reads
  `getrusage` and agrees with it.
- The clocks listed under [Which Clock Is in Which Family](CLOCKS.md#which-clock-is-in-which-family)
  as never faked.
- Programs that read the time without the C library, beyond the ones
  covered in [Platform Notes](PLATFORMS.md).
