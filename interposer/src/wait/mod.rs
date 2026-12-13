//! Sleeps and timeouts: the bodies behind the wait symbols each platform arm exports.
//!
//! Every wait converts once, at the call. A relative duration is divided by the rate of the
//! family whose clock the kernel or libc measures the wait on. An absolute deadline becomes a
//! genuine deadline on the same clock. A rate change or a freeze during the wait changes neither
//! the wait nor the remainder it reports.
//!
//! Every path converts and then blocks in the genuine function. Nothing is written to shared
//! memory, nothing is allocated, and no interposed symbol is called.

// macOS reads every condition variable deadline on the wall clock.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) mod cond;

use std::ptr;

use common::hook::{Func, Kind};
use common::platform::{self, clock, monotonic_timebase};
use common::session::wait_duration;
use common::time::Nanos;

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use crate::clocks;
use crate::{genuine, interpose, state};

const NANOS_PER_MILLI: i64 = 1_000_000;

/// Microseconds as nanoseconds, the unit `usleep` and a `timeval` count their fractions in.
pub(crate) const NANOS_PER_MICRO: i64 = 1_000;

/// The first microsecond a `timeval`'s fraction may not name, in the width the field has.
pub(crate) const MICROS_PER_SECOND: crate::SusecondsT = 1_000_000;

/// The most whole seconds the kernel accepts in one relative timeout or one timer field before
/// failing the call with `EINVAL`, or `None` where any duration is accepted.
///
/// A conversion past the limit is passed as the limit, so the call blocks or arms. A timeout the
/// program itself wrote past the limit passes through unchanged.
pub(crate) type Longest = Option<crate::TimeT>;

/// For `select`: XNU's `itimerfix` rejects more than 10^8 seconds.
const SELECT_LONGEST: Longest = if cfg!(target_os = "macos") {
    Some(100_000_000)
} else {
    None
};

/// For `pselect`, `kevent`, and `kevent64`: XNU's `timespec_is_valid` rejects more than
/// `INT32_MAX` seconds.
const TIMESPEC_LONGEST: Longest = if cfg!(target_os = "macos") {
    Some(i32::MAX as crate::TimeT)
} else {
    None
};

/// Whether the kernel accepts `secs` whole seconds under `longest`.
pub(crate) const fn takes(longest: Longest, secs: crate::TimeT) -> bool {
    match longest {
        Some(most) => secs <= most,
        None => true,
    }
}

/// `genuine` clamped to `longest`.
pub(crate) const fn within(longest: Longest, genuine: Nanos) -> Nanos {
    match longest {
        Some(most) if genuine.seconds() > most => Nanos(most.saturating_mul(Nanos::SECOND)),
        _ => genuine,
    }
}

/// One wait's conversion.
#[derive(Debug, Clone, Copy)]
struct Wait {
    /// The fake duration the program asked for.
    asked: Nanos,
    /// The genuine duration the wait blocks for.
    genuine: Nanos,
}

impl Wait {
    /// The fake duration left when the genuine wait was cut short with `genuine_left` to go, in
    /// the proportion this conversion set.
    ///
    /// A conversion of `i64::MAX`, which is what a frozen family converts to, leaves all of
    /// `asked`: the kernel counts such a wait down from the end of its clock, so `genuine_left`
    /// carries no progress.
    fn remaining(self, genuine_left: Nanos) -> Nanos {
        if self.genuine.0 <= 0 {
            return Nanos::ZERO;
        }
        if self.genuine.0 == i64::MAX {
            return self.asked;
        }
        let left = i128::from(genuine_left.0.max(0)) * i128::from(self.asked.0)
            / i128::from(self.genuine.0);
        Nanos(i64::try_from(left).unwrap_or(i64::MAX))
    }

    /// The same conversion with the genuine side clamped to `longest`.
    const fn within(self, longest: Longest) -> Self {
        Self {
            asked: self.asked,
            genuine: within(longest, self.genuine),
        }
    }

    /// The same conversion with the genuine side rounded up to a whole microsecond.
    const fn in_micros(self) -> Self {
        Self {
            asked: self.asked,
            genuine: up_to_micros(self.genuine),
        }
    }
}

/// A duration rounded up to the microsecond, the unit a `timeval` counts in.
pub(crate) const fn up_to_micros(duration: Nanos) -> Nanos {
    Nanos(
        duration
            .0
            .saturating_add(NANOS_PER_MICRO - 1)
            .div_euclid(NANOS_PER_MICRO)
            .saturating_mul(NANOS_PER_MICRO),
    )
}

/// The genuine duration a fake one becomes, or `None` when the wait is on genuine time: the
/// process has no session, or the family table excludes the clock and no hook took it.
///
/// The hook converts first, and the keeper converts what the hook declines. A negative hook
/// answer becomes a wait of zero.
#[inline]
fn converted(func: Func, clock: libc::clockid_t, fake: Nanos) -> Option<Wait> {
    let keeper = wait_duration(state::session()?, clock, fake);
    let genuine = state::hook().map_or(keeper, |hook| {
        hook.convert(
            func,
            Kind::DurationToGenuine,
            clock,
            fake,
            keeper.unwrap_or(fake),
        )
        .or(keeper)
    })?;
    Some(Wait {
        asked: fake,
        genuine: Nanos(genuine.0.max(0)),
    })
}

/// The genuine side of [`converted`], for callers that report no remainder.
#[inline]
pub(crate) fn genuine_duration(func: Func, clock: libc::clockid_t, fake: Nanos) -> Option<Nanos> {
    Some(converted(func, clock, fake)?.genuine)
}

/// The genuine deadline on `clock` that a fake deadline becomes, or `None` when the wait passes
/// through unchanged.
///
/// The fake clock is read first and the genuine clock last, so the wait never ends early.
#[inline]
pub(crate) fn deadline(func: Func, clock: libc::clockid_t, at: Nanos) -> Option<Nanos> {
    let reading = Reading::of(func, clock)?;
    deadline_from(func, clock, at, reading)
}

/// The genuine deadline on `clock` that a timer's fake absolute expiry becomes, or `None` when
/// the arm passes through unchanged.
///
/// An expiry already passed keeps its converted distance behind the genuine now, floored at the
/// clock's zero, because the kernel counts a repeating timer's missed periods from the expiry.
#[inline]
pub(crate) fn expiry_deadline(func: Func, clock: libc::clockid_t, at: Nanos) -> Option<Nanos> {
    let reading = Reading::of(func, clock)?;
    let passed = reading.showing.saturating_sub(at);
    if passed.0 <= 0 || remaining_until(at, reading.showing).is_none() {
        return deadline_from(func, clock, at, reading);
    }
    let genuine_passed = genuine_remaining(func, clock, passed, reading.faked)?;
    let genuine_now = platform::genuine_nanos(clock)?;
    Some(Nanos(genuine_now.saturating_sub(genuine_passed).0.max(0)))
}

/// What a program reads on a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reading {
    /// The value the program would read.
    pub(crate) showing: Nanos,
    /// Whether the hook or the keeper answered it.
    pub(crate) faked: bool,
}

impl Reading {
    /// `clock` as the program would read it, or `None` when the kernel refuses the clock.
    fn of(func: Func, clock: libc::clockid_t) -> Option<Self> {
        match interpose::faked(func, clock) {
            Some(showing) => Some(Self {
                showing,
                faked: true,
            }),
            None => Some(Self {
                showing: platform::genuine_nanos(clock)?,
                faked: false,
            }),
        }
    }
}

/// [`deadline`], from a reading of `clock` the caller already took.
#[inline]
fn deadline_from(func: Func, clock: libc::clockid_t, at: Nanos, reading: Reading) -> Option<Nanos> {
    let remaining = remaining_until(at, reading.showing)?;
    let genuine = genuine_remaining(func, clock, remaining, reading.faked)?;
    let genuine_now = platform::genuine_nanos(clock)?;
    Some(genuine_now.saturating_add(genuine))
}

/// The genuine duration of `remaining` fake time, or `None` when the wait passes through
/// unchanged.
///
/// An unconverted duration measured from a `faked` reading is used as genuine: a hook that
/// answers reads and declines durations over the null keeper runs the clock at the genuine pace.
#[inline]
pub(crate) fn genuine_remaining(
    func: Func,
    clock: libc::clockid_t,
    remaining: Nanos,
    faked: bool,
) -> Option<Nanos> {
    converted(func, clock, remaining)
        .map_or_else(|| faked.then_some(remaining), |wait| Some(wait.genuine))
}

/// The fake duration until a clock showing `showing` reaches the deadline `at`, zero when the
/// deadline has passed, or `None` when the deadline goes to the genuine function unchanged.
///
/// A deadline before the epoch goes to the genuine function for its own error or timeout,
/// unless the clock itself reads before the epoch, which a session can set.
#[inline]
pub(crate) fn remaining_until(at: Nanos, showing: Nanos) -> Option<Nanos> {
    if at.0 < 0 && showing.0 >= 0 {
        return None;
    }
    Some(Nanos(at.saturating_sub(showing).0.max(0)))
}

/// The clock among `candidates` whose reading, as the program sees it, lies nearest `at`, with
/// that reading, or `None` when none can be read.
///
/// Used for a deadline on an object whose clock was not recorded: a program sets a deadline
/// shortly after a reading of the object's own clock, and the candidate clocks read far apart.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) fn nearest(
    func: Func,
    candidates: &[libc::clockid_t],
    at: Nanos,
) -> Option<(libc::clockid_t, Reading)> {
    candidates
        .iter()
        .filter_map(|&clock| Some((clock, Reading::of(func, clock)?)))
        .min_by_key(|&(_, reading)| at.0.abs_diff(reading.showing.0))
}

/// The instant a deadline's `timespec` names, or `None` when the genuine function would reject
/// its fraction. Negative seconds are allowed: [`remaining_until`] handles them.
pub(crate) fn instant_of(ts: &libc::timespec) -> Option<Nanos> {
    (0..Nanos::SECOND)
        .contains(&ts.tv_nsec)
        .then(|| Nanos::from_timespec(ts))
}

/// The duration a relative `timespec` names, or `None` when the genuine function would reject it.
pub(crate) fn duration_of(ts: &libc::timespec) -> Option<Nanos> {
    (ts.tv_sec >= 0 && (0..Nanos::SECOND).contains(&ts.tv_nsec)).then(|| Nanos::from_timespec(ts))
}

/// The genuine timeout a relative `timespec` timeout becomes, clamped to `longest`, or `None`
/// when the call passes through unchanged: a null timeout, one the genuine function would
/// reject, or a wait nothing fakes.
///
/// # Safety
/// `timeout` must be null or valid for reads of a `timespec`.
#[inline]
unsafe fn relative_timeout(
    func: Func,
    clock: libc::clockid_t,
    timeout: *const libc::timespec,
    longest: Longest,
) -> Option<libc::timespec> {
    if timeout.is_null() {
        return None;
    }
    // Safety: `timeout` is non-null, so the caller's guarantee makes it valid for this read.
    let asked = unsafe { &*timeout };
    let fake = duration_of(asked).filter(|_| takes(longest, asked.tv_sec))?;
    Some(within(longest, converted(func, clock, fake)?.genuine).to_timespec())
}

/// The genuine deadline an absolute `timespec` deadline becomes, under the same rules.
///
/// # Safety
/// `at` must be null or valid for reads of a `timespec`.
#[inline]
unsafe fn absolute_deadline(
    func: Func,
    clock: libc::clockid_t,
    at: *const libc::timespec,
) -> Option<libc::timespec> {
    if at.is_null() {
        return None;
    }
    // Safety: `at` is non-null, so the caller's guarantee makes it valid for this read.
    let asked = instant_of(unsafe { &*at })?;
    Some(deadline(func, clock, asked)?.to_timespec())
}

/// The genuine timeout in milliseconds a fake one becomes, or `None` when the call passes through:
/// a negative timeout waits for an event and no duration at all.
#[inline]
fn relative_millis(
    func: Func,
    clock: libc::clockid_t,
    timeout: libc::c_int,
) -> Option<libc::c_int> {
    if timeout < 0 {
        return None;
    }
    let fake = Nanos(i64::from(timeout).saturating_mul(NANOS_PER_MILLI));
    Some(to_millis(converted(func, clock, fake)?.genuine))
}

/// Nanoseconds as milliseconds, rounded up so the wait never ends early, clamped to `c_int::MAX`.
fn to_millis(genuine: Nanos) -> libc::c_int {
    let millis = genuine.0.saturating_add(NANOS_PER_MILLI - 1) / NANOS_PER_MILLI;
    libc::c_int::try_from(millis).unwrap_or(libc::c_int::MAX)
}

/// The result of a call whose genuine function this libc lacks: -1 with `errno` set to `ENOSYS`.
pub(crate) fn unsupported() -> libc::c_int {
    platform::set_errno(libc::ENOSYS);
    -1
}

/// The same, for `mq_timedreceive`, whose answer is a count of bytes.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn unsupported_size() -> libc::ssize_t {
    libc::ssize_t::try_from(unsupported()).unwrap_or(-1)
}

/// A buffer for the genuine remainder of an interrupted wait, which the program receives as the
/// fake duration it stands for.
#[derive(Debug)]
struct Unused {
    /// What the genuine call left, in genuine nanoseconds.
    left: libc::timespec,
    /// Whether the program passed a buffer of its own at all.
    wanted: bool,
}

impl Unused {
    /// The buffer for a call whose caller passed `rem`.
    const fn of(rem: *mut libc::timespec) -> Self {
        Self {
            left: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            wanted: !rem.is_null(),
        }
    }

    /// The pointer for the genuine call: this buffer if the program passed one, otherwise null.
    const fn slot(&mut self) -> *mut libc::timespec {
        if self.wanted {
            &raw mut self.left
        } else {
            ptr::null_mut()
        }
    }

    /// Writes the fake duration the genuine remainder stands for into the program's own buffer.
    ///
    /// # Safety
    /// `rem` must be the pointer this was built from.
    unsafe fn report(&self, wait: Wait, rem: *mut libc::timespec) {
        if self.wanted {
            // Safety: `wanted` is `rem` being non-null, and the caller guarantees the pointer.
            unsafe {
                *rem = wait
                    .remaining(Nanos::from_timespec(&self.left))
                    .to_timespec();
            };
        }
    }
}

/// The genuine `nanosleep`. When a signal cuts it short, `rem` gets the genuine time it had left.
///
/// # Safety
/// `req` must be null or valid for reads of a `timespec`, and `rem` null or valid for writes of
/// one.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
unsafe fn genuine_nanosleep(
    req: *const libc::timespec,
    rem: *mut libc::timespec,
) -> Option<libc::c_int> {
    // Safety: the caller guarantees both, which pass on unchanged.
    unsafe { genuine::nanosleep(req, rem) }
}

/// The genuine `nanosleep` on macOS, with the remainder measured here on `CLOCK_UPTIME_RAW`, the
/// clock the kernel times the sleep on.
///
/// libSystem reads the remainder on a Mach clock port, and on `x86_64` that read reaches the
/// interposed `clock_get_time` and returns a faked value, so the genuine call gets no buffer.
///
/// # Safety
/// `req` must be null or valid for reads of a `timespec`, and `rem` null or valid for writes of
/// one.
#[cfg(target_os = "macos")]
#[inline]
unsafe fn genuine_nanosleep(
    req: *const libc::timespec,
    rem: *mut libc::timespec,
) -> Option<libc::c_int> {
    // Safety: `req` is the caller's, read only where it is non-null.
    let asked = (!req.is_null() && !rem.is_null()).then(|| duration_of(unsafe { &*req }));
    let Some(Some(asked)) = asked else {
        // No remainder to report, or a request libSystem refuses before it reads any clock.
        // Safety: the caller guarantees both, which pass on unchanged.
        return unsafe { genuine::nanosleep(req, rem) };
    };
    let started = platform::genuine_nanos(clock::MONOTONIC);
    // Safety: `req` is the caller's, and no buffer goes with it.
    let result = unsafe { genuine::nanosleep(req, ptr::null_mut()) }?;
    if result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
        let left = started
            .zip(platform::genuine_nanos(clock::MONOTONIC))
            .map_or(Nanos::ZERO, |(started, now)| {
                Nanos(started.saturating_add(asked).saturating_sub(now).0.max(0))
            });
        // Safety: `rem` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe { *rem = left.to_timespec() };
    }
    Some(result)
}

/// Blocks for a converted duration in the genuine `nanosleep`, and reports any remainder as the
/// fake duration it stands for.
///
/// # Safety
/// `rem` must be null or valid for writes of a `timespec`.
#[inline]
unsafe fn slept(wait: Wait, rem: *mut libc::timespec) -> libc::c_int {
    let request = wait.genuine.to_timespec();
    let mut unused = Unused::of(rem);
    // Safety: `request` is a live `timespec` and the slot is null or our own buffer.
    let Some(result) = (unsafe { genuine_nanosleep(&raw const request, unused.slot()) }) else {
        return unsupported();
    };
    if result != 0 {
        // Safety: `rem` is the pointer `unused` was built from.
        unsafe { unused.report(wait, rem) };
    }
    result
}

/// # Safety
/// `req` must be null or valid for reads of a `timespec`, and `rem` null or valid for writes of
/// one.
#[inline]
pub(crate) unsafe fn nanosleep(
    req: *const libc::timespec,
    rem: *mut libc::timespec,
) -> libc::c_int {
    // Safety: `req` is the caller's, read only where it is non-null.
    let wait = unsafe { relative_wait(Func::Nanosleep, monotonic_timebase(), req) };
    let Some(wait) = wait else {
        // Safety: both pointers are the caller's, passed on unchanged.
        return unsafe { genuine_nanosleep(req, rem) }.unwrap_or_else(unsupported);
    };
    // Safety: `rem` is the caller's, passed on unchanged.
    unsafe { slept(wait, rem) }
}

/// `nanosleep` called by number through `syscall()`: makes the system call itself and returns 0,
/// or -1 with `errno` set. Like `syscall()`, this is not a cancellation point.
///
/// # Safety
/// As [`nanosleep`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn nanosleep_by_number(
    req: *const libc::timespec,
    rem: *mut libc::timespec,
) -> libc::c_long {
    let by_number = |req: *const libc::timespec, rem: *mut libc::timespec| {
        let arg = |pointer: usize| libc::c_long::try_from(pointer).unwrap_or(0);
        // Safety: the arguments are ours or the caller's, under the contract the kernel gives the
        // call.
        unsafe {
            platform::genuine_syscall(
                libc::SYS_nanosleep,
                [arg(req.addr()), arg(rem.addr()), 0, 0, 0, 0],
            )
        }
    };
    // Safety: `req` is the caller's, read only where it is non-null.
    let wait = unsafe { relative_wait(Func::Nanosleep, monotonic_timebase(), req) };
    let Some(wait) = wait else {
        return by_number(req, rem);
    };
    let request = wait.genuine.to_timespec();
    let mut unused = Unused::of(rem);
    let result = by_number(&raw const request, unused.slot());
    if result != 0 {
        // Safety: `rem` is the pointer `unused` was built from.
        unsafe { unused.report(wait, rem) };
    }
    result
}

/// The conversion behind a relative sleep, or `None` when the call passes through unchanged.
///
/// # Safety
/// `req` must be null or valid for reads of a `timespec`.
#[inline]
unsafe fn relative_wait(
    func: Func,
    clock: libc::clockid_t,
    req: *const libc::timespec,
) -> Option<Wait> {
    if req.is_null() {
        return None;
    }
    // Safety: `req` is non-null, so the caller's guarantee makes it valid for this read.
    let fake = duration_of(unsafe { &*req })?;
    converted(func, clock, fake)
}

/// A sleep on the clock the program named, relative or absolute as the flags say. The result is
/// the `errno` value itself.
///
/// # Safety
/// `req` must be null or valid for reads of a `timespec`, and `rem` null or valid for writes of
/// one.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn clock_nanosleep(
    clock: libc::clockid_t,
    flags: libc::c_int,
    req: *const libc::timespec,
    rem: *mut libc::timespec,
) -> libc::c_int {
    let by_name = |clock, flags, req, rem| {
        // Safety: the arguments are ours or the caller's, under the contract libc gives the call.
        unsafe { genuine::clock_nanosleep(clock, flags, req, rem) }.unwrap_or(libc::ENOSYS)
    };
    // Safety: the caller guarantees both pointers, and libc's own call takes them.
    unsafe { sleep_on(clock, flags, req, rem, by_name) }
}

/// `clock_nanosleep` called by number through `syscall()`. Makes the system call itself, because
/// libc's function rejects some clocks on its own, `CLOCK_THREAD_CPUTIME_ID` among them.
///
/// # Safety
/// As [`clock_nanosleep`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn clock_nanosleep_by_number(
    clock: libc::clockid_t,
    flags: libc::c_int,
    req: *const libc::timespec,
    rem: *mut libc::timespec,
) -> libc::c_int {
    let by_number = |clock: libc::clockid_t,
                     flags: libc::c_int,
                     req: *const libc::timespec,
                     rem: *mut libc::timespec| {
        let arg = |pointer: usize| libc::c_long::try_from(pointer).unwrap_or(0);
        // Safety: the arguments are ours or the caller's, under the contract the kernel gives the
        // call.
        let result = unsafe {
            platform::genuine_syscall(
                libc::SYS_clock_nanosleep,
                [
                    libc::c_long::from(clock),
                    libc::c_long::from(flags),
                    arg(req.addr()),
                    arg(rem.addr()),
                    0,
                    0,
                ],
            )
        };
        if result == 0 {
            0
        } else {
            std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EINVAL)
        }
    };
    // Safety: the caller guarantees both pointers, and the kernel's call takes them.
    unsafe { sleep_on(clock, flags, req, rem, by_number) }
}

/// A sleep on `clock`, relative or absolute as `flags` say, ended in `genuine`, which answers the
/// `errno` itself as `clock_nanosleep` does.
///
/// # Safety
/// `req` must be null or valid for reads of a `timespec`, and `rem` null or valid for writes of
/// one, and `genuine` must take them under the contract of `clock_nanosleep`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
unsafe fn sleep_on(
    clock: libc::clockid_t,
    flags: libc::c_int,
    req: *const libc::timespec,
    rem: *mut libc::timespec,
    genuine: impl Fn(
        libc::clockid_t,
        libc::c_int,
        *const libc::timespec,
        *mut libc::timespec,
    ) -> libc::c_int,
) -> libc::c_int {
    if flags & libc::TIMER_ABSTIME != 0 {
        // Safety: `req` is the caller's, read only where it is non-null.
        let converted = unsafe { absolute_deadline(Func::ClockNanosleep, clock, req) };
        let until = converted.as_ref().map_or(req, ptr::from_ref);
        // An absolute sleep never fills `rem`.
        return genuine(clock, flags, until, rem);
    }
    // Safety: `req` is the caller's, read only where it is non-null.
    let wait = unsafe { relative_wait(Func::ClockNanosleep, clock, req) };
    let Some(wait) = wait else {
        return genuine(clock, flags, req, rem);
    };
    let request = wait.genuine.to_timespec();
    let mut unused = Unused::of(rem);
    let result = genuine(clock, flags, &raw const request, unused.slot());
    if result == libc::EINTR {
        // Safety: `rem` is the pointer `unused` was built from.
        unsafe { unused.report(wait, rem) };
    }
    result
}

/// Whole seconds of sleep, answering the whole seconds still owed when a signal cut it short.
#[inline]
pub(crate) fn sleep(seconds: libc::c_uint) -> libc::c_uint {
    let fake = Nanos(i64::from(seconds).saturating_mul(Nanos::SECOND));
    let Some(wait) = converted(Func::Sleep, monotonic_timebase(), fake) else {
        // Safety: the count is the caller's, passed on unchanged.
        return unsafe { genuine::sleep(seconds) }.unwrap_or(seconds);
    };
    let mut left = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // Safety: `left` is our own live buffer, which is all this sleep needs.
    if unsafe { slept(wait, &raw mut left) } == 0 {
        return 0;
    }
    // Counted as the platform's libc counts it: glibc and musl drop the fraction, and FreeBSD's
    // libc and libSystem count a fraction as a second.
    let left = Nanos::from_timespec(&left).0;
    let owed = if cfg!(target_os = "linux") {
        left / Nanos::SECOND
    } else {
        left.saturating_add(Nanos::SECOND - 1) / Nanos::SECOND
    };
    libc::c_uint::try_from(owed).unwrap_or(seconds)
}

/// Microseconds of sleep.
#[inline]
pub(crate) fn usleep(micros: libc::useconds_t) -> libc::c_int {
    let fake = Nanos(i64::from(micros).saturating_mul(NANOS_PER_MICRO));
    let Some(wait) = converted(Func::Usleep, monotonic_timebase(), fake) else {
        return genuine_usleep(micros);
    };
    // Safety: this sleep reports no remainder, so it needs no buffer for one.
    unsafe { slept(wait, ptr::null_mut()) }
}

/// The same sleep on genuine time, the count passed on unchanged.
#[inline]
pub(crate) fn genuine_usleep(micros: libc::useconds_t) -> libc::c_int {
    // Safety: `usleep` takes a count, the caller's.
    unsafe { genuine::usleep(micros) }.unwrap_or_else(unsupported)
}

/// C11's own sleep, which answers 0, -1 for a signal, and something lower for a failure.
///
/// # Safety
/// `duration` must be null or valid for reads of a `timespec`, and `remaining` null or valid for
/// writes of one.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn thrd_sleep(
    duration: *const libc::timespec,
    remaining: *mut libc::timespec,
) -> libc::c_int {
    // Safety: `duration` is the caller's, read only where it is non-null.
    let wait = unsafe { relative_wait(Func::ThrdSleep, monotonic_timebase(), duration) };
    let Some(wait) = wait else {
        // Safety: both pointers are the caller's, passed on unchanged.
        return unsafe { genuine::thrd_sleep(duration, remaining) }.unwrap_or(-2);
    };
    let request = wait.genuine.to_timespec();
    let mut unused = Unused::of(remaining);
    // Safety: `request` is a live `timespec` and the slot is null or our own buffer.
    let Some(result) = (unsafe { genuine::thrd_sleep(&raw const request, unused.slot()) }) else {
        return -2;
    };
    if result == -1 {
        // Safety: `remaining` is the pointer `unused` was built from.
        unsafe { unused.report(wait, remaining) };
    }
    result
}

/// # Safety
/// `fds` must be valid for `nfds` `pollfd`s.
#[inline]
pub(crate) unsafe fn poll(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    timeout: libc::c_int,
) -> libc::c_int {
    let timeout = relative_millis(Func::Poll, monotonic_timebase(), timeout).unwrap_or(timeout);
    // Safety: the descriptors are the caller's, passed on unchanged.
    unsafe { genuine::poll(fds, nfds, timeout) }.unwrap_or_else(unsupported)
}

/// # Safety
/// `fds` must be valid for `nfds` `pollfd`s, `timeout` null or valid for reads of a `timespec`,
/// and `sigmask` null or valid for reads of a `sigset_t`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn ppoll(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    timeout: *const libc::timespec,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted = unsafe { relative_timeout(Func::Ppoll, monotonic_timebase(), timeout, None) };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: every other argument is the caller's, passed on unchanged.
    unsafe { genuine::ppoll(fds, nfds, timeout, sigmask) }.unwrap_or_else(unsupported)
}

/// `poll` under the name glibc's headers give it with `_FORTIFY_SOURCE`, which adds the array's
/// length. libc keeps the length check. Where libc lacks the name, the wait goes to `poll`.
///
/// # Safety
/// `fds` must be valid for `nfds` `pollfd`s.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn poll_chk(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    timeout: libc::c_int,
    fdslen: libc::size_t,
) -> libc::c_int {
    let timeout = relative_millis(Func::Poll, monotonic_timebase(), timeout).unwrap_or(timeout);
    // Safety: the descriptors and the length are the caller's, passed on unchanged.
    if let Some(answer) = unsafe { genuine::__poll_chk(fds, nfds, timeout, fdslen) } {
        return answer;
    }
    // Safety: as above.
    unsafe { genuine::poll(fds, nfds, timeout) }.unwrap_or_else(unsupported)
}

/// `ppoll` under its fortified name, handled the way [`poll_chk`] handles `poll`.
///
/// # Safety
/// `fds` must be valid for `nfds` `pollfd`s, `timeout` null or valid for reads of a `timespec`,
/// and `sigmask` null or valid for reads of a `sigset_t`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn ppoll_chk(
    fds: *mut libc::pollfd,
    nfds: libc::nfds_t,
    timeout: *const libc::timespec,
    sigmask: *const libc::sigset_t,
    fdslen: libc::size_t,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted = unsafe { relative_timeout(Func::Ppoll, monotonic_timebase(), timeout, None) };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: every other argument is the caller's, passed on unchanged.
    if let Some(answer) = unsafe { genuine::__ppoll_chk(fds, nfds, timeout, sigmask, fdslen) } {
        return answer;
    }
    // Safety: as above.
    unsafe { genuine::ppoll(fds, nfds, timeout, sigmask) }.unwrap_or_else(unsupported)
}

/// One spelling of the genuine `select`. macOS keeps several, which differ in what they refuse and
/// how they wait, so a row there passes the one of its own spelling.
pub(crate) type Select = unsafe fn(
    libc::c_int,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *mut libc::timeval,
) -> Option<libc::c_int>;

/// One spelling of the genuine `pselect`, as [`Select`] is of `select`.
pub(crate) type Pselect = unsafe fn(
    libc::c_int,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *mut libc::fd_set,
    *const libc::timespec,
    *const libc::sigset_t,
) -> Option<libc::c_int>;

/// Waits in `spelling`, the genuine `select` of the name the program called.
///
/// # Safety
/// The three sets must be null or valid for writes of an `fd_set`, and `timeout` null or valid for
/// reads and writes of a `timeval`.
#[inline]
pub(crate) unsafe fn select(
    spelling: Select,
    nfds: libc::c_int,
    readfds: *mut libc::fd_set,
    writefds: *mut libc::fd_set,
    exceptfds: *mut libc::fd_set,
    timeout: *mut libc::timeval,
) -> libc::c_int {
    let asked = if timeout.is_null() {
        None
    } else {
        // Safety: `timeout` is non-null, so the caller's guarantee makes it valid for this read.
        let tv = unsafe { *timeout };
        select_takes(&tv)
            .then(|| Nanos::from_timeval(&tv))
            .and_then(|fake| converted(Func::Select, monotonic_timebase(), fake))
            .map(|wait| wait.within(SELECT_LONGEST).in_micros())
    };
    let Some(wait) = asked else {
        // Safety: every argument is the caller's, passed on unchanged.
        return unsafe { spelling(nfds, readfds, writefds, exceptfds, timeout) }
            .unwrap_or_else(unsupported);
    };
    let mut request = wait.genuine.to_timeval();
    // Safety: the sets are the caller's and the timeout is our own live buffer.
    let result = unsafe { spelling(nfds, readfds, writefds, exceptfds, &raw mut request) }
        .unwrap_or_else(unsupported);
    // glibc writes the time not waited into the timeout. musl, FreeBSD and macOS leave the timeout
    // unchanged, which converts back to `asked`.
    let left = wait.remaining(Nanos::from_timeval(&request));
    // Written only under glibc, and only when changed: on the other platforms a program may keep
    // its timeout where nothing can be written.
    if cfg!(all(target_os = "linux", target_env = "gnu")) && left != wait.asked {
        // Safety: `timeout` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe { *timeout = left.to_timeval() };
    }
    result
}

/// Whether the platform's `select` accepts `tv` as a timeout.
///
/// Linux carries microseconds past a second into the seconds. FreeBSD and macOS reject them.
const fn select_takes(tv: &libc::timeval) -> bool {
    let fraction_fits = cfg!(target_os = "linux") || tv.tv_usec < MICROS_PER_SECOND;
    tv.tv_sec >= 0 && tv.tv_usec >= 0 && fraction_fits && takes(SELECT_LONGEST, tv.tv_sec)
}

/// Waits in `spelling`, the genuine `pselect` of the name the program called.
///
/// # Safety
/// The three sets must be null or valid for writes of an `fd_set`, `timeout` null or valid for
/// reads of a `timespec`, and `sigmask` null or valid for reads of a `sigset_t`.
#[inline]
pub(crate) unsafe fn pselect(
    spelling: Pselect,
    nfds: libc::c_int,
    readfds: *mut libc::fd_set,
    writefds: *mut libc::fd_set,
    exceptfds: *mut libc::fd_set,
    timeout: *const libc::timespec,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted = unsafe {
        relative_timeout(
            Func::Pselect,
            monotonic_timebase(),
            timeout,
            TIMESPEC_LONGEST,
        )
    };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: every other argument is the caller's, passed on unchanged.
    unsafe { spelling(nfds, readfds, writefds, exceptfds, timeout, sigmask) }
        .unwrap_or_else(unsupported)
}

/// # Safety
/// `events` must be valid for writes of `maxevents` `epoll_event`s.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn epoll_wait(
    epfd: libc::c_int,
    events: *mut libc::epoll_event,
    maxevents: libc::c_int,
    timeout: libc::c_int,
) -> libc::c_int {
    let timeout =
        relative_millis(Func::EpollWait, monotonic_timebase(), timeout).unwrap_or(timeout);
    // Safety: every other argument is the caller's, passed on unchanged.
    unsafe { genuine::epoll_wait(epfd, events, maxevents, timeout) }.unwrap_or_else(unsupported)
}

/// # Safety
/// `events` must be valid for writes of `maxevents` `epoll_event`s, and `sigmask` null or valid
/// for reads of a `sigset_t`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn epoll_pwait(
    epfd: libc::c_int,
    events: *mut libc::epoll_event,
    maxevents: libc::c_int,
    timeout: libc::c_int,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    let timeout =
        relative_millis(Func::EpollPwait, monotonic_timebase(), timeout).unwrap_or(timeout);
    // Safety: every other argument is the caller's, passed on unchanged.
    unsafe { genuine::epoll_pwait(epfd, events, maxevents, timeout, sigmask) }
        .unwrap_or_else(unsupported)
}

/// # Safety
/// `events` must be valid for writes of `maxevents` `epoll_event`s, `timeout` null or valid for
/// reads of a `timespec`, and `sigmask` null or valid for reads of a `sigset_t`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn epoll_pwait2(
    epfd: libc::c_int,
    events: *mut libc::epoll_event,
    maxevents: libc::c_int,
    timeout: *const libc::timespec,
    sigmask: *const libc::sigset_t,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted =
        unsafe { relative_timeout(Func::EpollPwait2, monotonic_timebase(), timeout, None) };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: every other argument is the caller's, passed on unchanged.
    unsafe { genuine::epoll_pwait2(epfd, events, maxevents, timeout, sigmask) }
        .unwrap_or_else(unsupported)
}

/// The BSDs' own wait on a set of events, whose timeout is a relative `timespec` the kernel
/// measures against the monotonic clock.
///
/// # Safety
/// `changelist` must be valid for reads of `nchanges` `kevent`s, `eventlist` valid for writes of
/// `nevents` of them, and `timeout` null or valid for reads of a `timespec`.
#[cfg(any(target_os = "freebsd", target_os = "macos"))]
#[inline]
pub(crate) unsafe fn kevent(
    kq: libc::c_int,
    changelist: *const libc::kevent,
    nchanges: libc::c_int,
    eventlist: *mut libc::kevent,
    nevents: libc::c_int,
    timeout: *const libc::timespec,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted = unsafe {
        relative_timeout(
            Func::Kevent,
            monotonic_timebase(),
            timeout,
            TIMESPEC_LONGEST,
        )
    };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: every other argument is the caller's, passed on unchanged.
    unsafe { genuine::kevent(kq, changelist, nchanges, eventlist, nevents, timeout) }
        .unwrap_or_else(unsupported)
}

/// The same wait over the wider event macOS added beside it, whose timeout is the same relative
/// `timespec` on the same clock. `flags` chooses between waiting and polling and names no duration.
///
/// # Safety
/// `changelist` must be valid for reads of `nchanges` `kevent64_s`, `eventlist` valid for writes
/// of `nevents` of them, and `timeout` null or valid for reads of a `timespec`.
#[cfg(target_os = "macos")]
#[inline]
pub(crate) unsafe fn kevent64(
    kq: libc::c_int,
    changelist: *const libc::kevent64_s,
    nchanges: libc::c_int,
    eventlist: *mut libc::kevent64_s,
    nevents: libc::c_int,
    flags: libc::c_uint,
    timeout: *const libc::timespec,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted = unsafe {
        relative_timeout(
            Func::Kevent64,
            monotonic_timebase(),
            timeout,
            TIMESPEC_LONGEST,
        )
    };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: every other argument is the caller's, passed on unchanged.
    unsafe { genuine::kevent64(kq, changelist, nchanges, eventlist, nevents, flags, timeout) }
        .unwrap_or_else(unsupported)
}

/// `kevent_qos`, the form with a quality-of-service class, which takes no timeout to convert.
///
/// A caller sets a deadline by arming an `EVFILT_TIMER` in the change list, which passes through
/// uncopied, so timers armed through this call, libdispatch's among them, run on genuine time.
///
/// # Safety
/// Every argument must satisfy the contract libSystem gives this function.
#[cfg(darwin_kevent_qos)]
#[inline]
pub(crate) unsafe fn kevent_qos(
    kq: libc::c_int,
    changelist: *const std::ffi::c_void,
    nchanges: libc::c_int,
    eventlist: *mut std::ffi::c_void,
    nevents: libc::c_int,
    data_out: *mut std::ffi::c_void,
    data_available: *mut libc::size_t,
    flags: libc::c_uint,
) -> libc::c_int {
    // Safety: every argument is the caller's, passed on unchanged.
    unsafe {
        genuine::kevent_qos(
            kq,
            changelist,
            nchanges,
            eventlist,
            nevents,
            data_out,
            data_available,
            flags,
        )
    }
    .unwrap_or_else(unsupported)
}

/// Learns which clock this condition variable will read its deadlines on, and reads no time.
///
/// # Safety
/// `cond` must be valid for writes of a `pthread_cond_t`, and `attr` null or valid for reads of a
/// `pthread_condattr_t`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn pthread_cond_init(
    cond: *mut libc::pthread_cond_t,
    attr: *const libc::pthread_condattr_t,
) -> libc::c_int {
    // Safety: both pointers are the caller's, passed on unchanged.
    let result = unsafe { genuine::pthread_cond_init(cond, attr) }.unwrap_or(libc::ENOSYS);
    if result == 0 {
        // Safety: `attr` is the caller's, read only where it is non-null.
        let on = unsafe { attribute_clock(attr) };
        cond::remember(cond, on);
    }
    result
}

/// The clock an attribute names, or `CLOCK_REALTIME` when it names none.
///
/// # Safety
/// `attr` must be null or valid for reads of a `pthread_condattr_t`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
unsafe fn attribute_clock(attr: *const libc::pthread_condattr_t) -> libc::clockid_t {
    if attr.is_null() {
        return clock::REALTIME;
    }
    let mut named = clock::REALTIME;
    // Safety: `attr` is the caller's and `named` is our own live buffer. This is not a name we
    // interpose, so the call goes straight to libc.
    let read = unsafe { pthread_condattr_getclock(attr, &raw mut named) };
    if read == 0 { named } else { clock::REALTIME }
}

#[cfg(target_os = "freebsd")]
use libc::pthread_condattr_getclock;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    /// The `libc` crate does not declare this function on Linux.
    fn pthread_condattr_getclock(
        attr: *const libc::pthread_condattr_t,
        clock: *mut libc::clockid_t,
    ) -> libc::c_int;
}

/// Forgets the variable's clock once libc has destroyed it, and reads no time.
///
/// Only on success: FreeBSD's libthr fails with `EBUSY` for a variable threads still wait on, and
/// that variable keeps its clock. The record is removed before the call returns to the program,
/// so no other variable is at that address yet.
///
/// # Safety
/// `cond` must be valid for writes of a `pthread_cond_t`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn pthread_cond_destroy(cond: *mut libc::pthread_cond_t) -> libc::c_int {
    // Safety: the variable is the caller's, passed on unchanged.
    let result = unsafe { genuine::pthread_cond_destroy(cond) }.unwrap_or(libc::ENOSYS);
    if result == 0 {
        cond::forget(cond);
    }
    result
}

/// # Safety
/// The variable and the mutex must be the caller's live ones, and `abstime` null or valid for
/// reads of a `timespec`.
#[inline]
pub(crate) unsafe fn pthread_cond_timedwait(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // The clock recorded for the variable. macOS reads every such deadline on the wall clock.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let Some(on) = cond::clock_of(cond) else {
        // Safety: the caller's contract, passed on whole.
        return unsafe { unrecorded_cond_timedwait(cond, mutex, abstime) };
    };
    #[cfg(target_os = "macos")]
    let on = clock::REALTIME;
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::PthreadCondTimedwait, on, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the variable and the mutex are the caller's, passed on unchanged.
    unsafe { genuine::pthread_cond_timedwait(cond, mutex, abstime) }.unwrap_or(libc::ENOSYS)
}

/// A wait on a variable with no recorded clock: one built on the default clock, one another
/// process built in shared memory, or one the table had no room for.
///
/// The deadline is read on the clock of [`clocks::LIKELIEST`] that [`nearest`] picks. The wait is
/// measured on that clock where libc has `pthread_cond_clockwait`, and on the variable's own
/// clock on FreeBSD, musl, and glibc before 2.30.
///
/// # Safety
/// As [`pthread_cond_timedwait`].
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[cold]
unsafe fn unrecorded_cond_timedwait(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    let func = Func::PthreadCondTimedwait;
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let asked = (!abstime.is_null())
        .then(|| instant_of(unsafe { &*abstime }))
        .flatten();
    let converted = asked.and_then(|at| {
        let (on, reading) = nearest(func, &clocks::LIKELIEST, at)?;
        Some((on, deadline_from(func, on, at, reading)?.to_timespec()))
    });
    let Some((on, at)) = converted else {
        // Safety: the variable, the mutex and the deadline are the caller's, passed on unchanged.
        return unsafe { genuine::pthread_cond_timedwait(cond, mutex, abstime) }
            .unwrap_or(libc::ENOSYS);
    };
    // Safety: the variable and the mutex are the caller's, and the deadline is our own.
    unsafe { cond_wait_on(cond, mutex, on, &at) }
}

/// Waits on `cond` until `on` reaches `at`: through `pthread_cond_clockwait` where libc has it,
/// otherwise through `pthread_cond_timedwait` on the variable's own clock.
///
/// # Safety
/// The variable and the mutex must be the caller's live ones.
#[cfg(target_os = "linux")]
unsafe fn cond_wait_on(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    on: libc::clockid_t,
    at: &libc::timespec,
) -> libc::c_int {
    // Safety: the variable and the mutex are the caller's, and the deadline is a live one.
    if let Some(answer) = unsafe { genuine::pthread_cond_clockwait(cond, mutex, on, at) } {
        return answer;
    }
    // Safety: as above.
    unsafe { genuine::pthread_cond_timedwait(cond, mutex, at) }.unwrap_or(libc::ENOSYS)
}

/// FreeBSD's libc has no call that names the clock, so the wait is on the variable's own clock.
///
/// # Safety
/// The variable and the mutex must be the caller's live ones.
#[cfg(target_os = "freebsd")]
unsafe fn cond_wait_on(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    _on: libc::clockid_t,
    at: &libc::timespec,
) -> libc::c_int {
    // Safety: the variable and the mutex are the caller's, and the deadline is a live one.
    unsafe { genuine::pthread_cond_timedwait(cond, mutex, at) }.unwrap_or(libc::ENOSYS)
}

/// # Safety
/// As [`pthread_cond_timedwait`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn pthread_cond_clockwait(
    cond: *mut libc::pthread_cond_t,
    mutex: *mut libc::pthread_mutex_t,
    clock: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::PthreadCondClockwait, clock, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the variable and the mutex are the caller's, passed on unchanged.
    unsafe { genuine::pthread_cond_clockwait(cond, mutex, clock, abstime) }.unwrap_or(libc::ENOSYS)
}

/// # Safety
/// The mutex must be the caller's live one, and `abstime` null or valid for reads of a `timespec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn pthread_mutex_timedlock(
    mutex: *mut libc::pthread_mutex_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted =
        unsafe { absolute_deadline(Func::PthreadMutexTimedlock, clock::REALTIME, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the mutex is the caller's, passed on unchanged.
    unsafe { genuine::pthread_mutex_timedlock(mutex, abstime) }.unwrap_or(libc::ENOSYS)
}

/// The same lock with the clock its deadline is read on named in the call.
///
/// # Safety
/// As [`pthread_mutex_timedlock`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn pthread_mutex_clocklock(
    mutex: *mut libc::pthread_mutex_t,
    clock: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::PthreadMutexClocklock, clock, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the mutex is the caller's, passed on unchanged.
    unsafe { genuine::pthread_mutex_clocklock(mutex, clock, abstime) }.unwrap_or(libc::ENOSYS)
}

/// # Safety
/// The lock must be the caller's live one, and `abstime` null or valid for reads of a `timespec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn pthread_rwlock_timedrdlock(
    rwlock: *mut libc::pthread_rwlock_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted =
        unsafe { absolute_deadline(Func::PthreadRwlockTimedrdlock, clock::REALTIME, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the lock is the caller's, passed on unchanged.
    unsafe { genuine::pthread_rwlock_timedrdlock(rwlock, abstime) }.unwrap_or(libc::ENOSYS)
}

/// # Safety
/// As [`pthread_rwlock_timedrdlock`].
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn pthread_rwlock_timedwrlock(
    rwlock: *mut libc::pthread_rwlock_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted =
        unsafe { absolute_deadline(Func::PthreadRwlockTimedwrlock, clock::REALTIME, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the lock is the caller's, passed on unchanged.
    unsafe { genuine::pthread_rwlock_timedwrlock(rwlock, abstime) }.unwrap_or(libc::ENOSYS)
}

/// The two timed locks above with the clock the deadline is read on named in the call.
///
/// # Safety
/// As [`pthread_rwlock_timedrdlock`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn pthread_rwlock_clockrdlock(
    rwlock: *mut libc::pthread_rwlock_t,
    clock: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::PthreadRwlockClockrdlock, clock, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the lock is the caller's, passed on unchanged.
    unsafe { genuine::pthread_rwlock_clockrdlock(rwlock, clock, abstime) }.unwrap_or(libc::ENOSYS)
}

/// # Safety
/// As [`pthread_rwlock_timedrdlock`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn pthread_rwlock_clockwrlock(
    rwlock: *mut libc::pthread_rwlock_t,
    clock: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::PthreadRwlockClockwrlock, clock, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the lock is the caller's, passed on unchanged.
    unsafe { genuine::pthread_rwlock_clockwrlock(rwlock, clock, abstime) }.unwrap_or(libc::ENOSYS)
}

/// # Safety
/// `retval` must be null or valid for writes of a pointer, and `abstime` null or valid for reads
/// of a `timespec`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn pthread_timedjoin_np(
    thread: libc::pthread_t,
    retval: *mut *mut std::ffi::c_void,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted =
        unsafe { absolute_deadline(Func::PthreadTimedjoinNp, clock::REALTIME, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the thread and the slot for its answer are the caller's, passed on unchanged.
    unsafe { genuine::pthread_timedjoin_np(thread, retval, abstime) }.unwrap_or(libc::ENOSYS)
}

/// The same join with the clock its deadline is read on named in the call.
///
/// # Safety
/// As [`pthread_timedjoin_np`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn pthread_clockjoin_np(
    thread: libc::pthread_t,
    retval: *mut *mut std::ffi::c_void,
    clock: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::PthreadClockjoinNp, clock, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the thread and the slot for its answer are the caller's, passed on unchanged.
    unsafe { genuine::pthread_clockjoin_np(thread, retval, clock, abstime) }.unwrap_or(libc::ENOSYS)
}

/// `pthread_timedjoin_np` where libthr subtracts the interposed `clock_gettime(CLOCK_REALTIME)`
/// from the deadline: the deadline passed is that call's answer plus the genuine time left.
///
/// libthr reads the clock again after an interrupted wait, which times out early on a clock
/// faster than the genuine clock, so a timeout before the genuine deadline is waited out again.
///
/// # Safety
/// `retval` must be null or valid for writes of a pointer, and `abstime` null or valid for reads
/// of a `timespec`.
#[cfg(target_os = "freebsd")]
#[inline]
pub(crate) unsafe fn pthread_timedjoin_np(
    thread: libc::pthread_t,
    retval: *mut *mut std::ffi::c_void,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted =
        unsafe { absolute_deadline(Func::PthreadTimedjoinNp, clock::REALTIME, abstime) };
    let Some(until) = converted.as_ref().map(Nanos::from_timespec) else {
        // Safety: the thread and the slot for its answer are the caller's, passed on unchanged.
        return unsafe { genuine::pthread_timedjoin_np(thread, retval, abstime) }
            .unwrap_or(libc::ENOSYS);
    };
    loop {
        let now = platform::genuine_nanos(clock::REALTIME).unwrap_or(until);
        let showing = interpose::reading(Func::ClockGettime, clock::REALTIME).unwrap_or(now);
        let request = showing
            .saturating_add(Nanos(until.saturating_sub(now).0.max(0)))
            .to_timespec();
        // Safety: the thread and the slot for its answer are the caller's, and `request` is a live
        // `timespec` of our own.
        let result = unsafe { genuine::pthread_timedjoin_np(thread, retval, &raw const request) }
            .unwrap_or(libc::ENOSYS);
        let early = result == libc::ETIMEDOUT
            && platform::genuine_nanos(clock::REALTIME).is_some_and(|after| after < until);
        if !early {
            return result;
        }
    }
}

/// # Safety
/// The semaphore must be the caller's live one, and `abstime` null or valid for reads of a
/// `timespec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn sem_timedwait(
    sem: *mut libc::sem_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::SemTimedwait, clock::REALTIME, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the semaphore is the caller's, passed on unchanged.
    unsafe { genuine::sem_timedwait(sem, abstime) }.unwrap_or_else(unsupported)
}

/// # Safety
/// As [`sem_timedwait`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn sem_clockwait(
    sem: *mut libc::sem_t,
    clock: libc::clockid_t,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::SemClockwait, clock, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the semaphore is the caller's, passed on unchanged.
    unsafe { genuine::sem_clockwait(sem, clock, abstime) }.unwrap_or_else(unsupported)
}

/// # Safety
/// `set` must be valid for reads of a `sigset_t`, `info` null or valid for writes of a
/// `siginfo_t`, and `timeout` null or valid for reads of a `timespec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn sigtimedwait(
    set: *const libc::sigset_t,
    info: *mut libc::siginfo_t,
    timeout: *const libc::timespec,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted =
        unsafe { relative_timeout(Func::Sigtimedwait, monotonic_timebase(), timeout, None) };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: the set and the slot for the signal are the caller's, passed on unchanged.
    unsafe { genuine::sigtimedwait(set, info, timeout) }.unwrap_or_else(unsupported)
}

/// # Safety
/// `list` must be valid for reads of `nent` pointers, and `timeout` null or valid for reads of a
/// `timespec`.
#[inline]
pub(crate) unsafe fn aio_suspend(
    list: *const *const libc::aiocb,
    nent: libc::c_int,
    timeout: *const libc::timespec,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted =
        unsafe { relative_timeout(Func::AioSuspend, monotonic_timebase(), timeout, None) };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: the list is the caller's, passed on unchanged.
    unsafe { genuine::aio_suspend(list, nent, timeout) }.unwrap_or_else(unsupported)
}

/// `aio_suspend` under the name glibc's header gives it where `_FILE_OFFSET_BITS` is 64, over a
/// list of the same type on every 64-bit Linux.
///
/// Where libc exports no such name, as in musl since 1.2.4, the genuine function is `aio_suspend`.
///
/// # Safety
/// As [`aio_suspend`].
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn aio_suspend64(
    list: *const *const libc::aiocb,
    nent: libc::c_int,
    timeout: *const libc::timespec,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let converted =
        unsafe { relative_timeout(Func::AioSuspend, monotonic_timebase(), timeout, None) };
    let timeout = converted.as_ref().map_or(timeout, ptr::from_ref);
    // Safety: the list is the caller's, passed on unchanged.
    let named = unsafe { genuine::aio_suspend64(list, nent, timeout) };
    named
        // Safety: as above.
        .or_else(|| unsafe { genuine::aio_suspend(list, nent, timeout) })
        .unwrap_or_else(unsupported)
}

/// # Safety
/// `msgvec` must be valid for `vlen` `mmsghdr`s, and `timeout` null or valid for reads and writes
/// of a `timespec`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn recvmmsg(
    sockfd: libc::c_int,
    msgvec: *mut libc::mmsghdr,
    vlen: libc::c_uint,
    flags: libc::c_int,
    timeout: *mut libc::timespec,
) -> libc::c_int {
    // Safety: `timeout` is the caller's, read only where it is non-null.
    let wait = unsafe { relative_wait(Func::Recvmmsg, monotonic_timebase(), timeout) };
    let Some(wait) = wait else {
        // Safety: every argument is the caller's, passed on unchanged.
        return unsafe { genuine::recvmmsg(sockfd, msgvec, vlen, flags, timeout) }
            .unwrap_or_else(unsupported);
    };
    let mut request = wait.genuine.to_timespec();
    // Safety: the messages are the caller's and the timeout is our own live buffer.
    let result = unsafe { genuine::recvmmsg(sockfd, msgvec, vlen, flags, &raw mut request) }
        .unwrap_or_else(unsupported);
    // The kernel writes the time not waited into the timeout only once a message has come.
    if result > 0 {
        // Safety: `timeout` is non-null, since a null one took the branch above.
        unsafe { *timeout = wait.remaining(Nanos::from_timespec(&request)).to_timespec() };
    }
    result
}

/// C11's own timed condition wait, whose deadline is always read on `TIME_UTC`, the wall clock.
///
/// # Safety
/// The variable and the mutex must be the caller's live ones, and `deadline` null or valid for
/// reads of a `timespec`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn cnd_timedwait(
    cond: *mut std::ffi::c_void,
    mutex: *mut std::ffi::c_void,
    deadline: *const libc::timespec,
) -> libc::c_int {
    // Safety: `deadline` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::CndTimedwait, clock::REALTIME, deadline) };
    let deadline = converted.as_ref().map_or(deadline, ptr::from_ref);
    // Safety: the variable and the mutex are the caller's, passed on unchanged.
    unsafe { genuine::cnd_timedwait(cond, mutex, deadline) }.unwrap_or(libc::ENOSYS)
}

/// C11's own timed lock, whose deadline is read on the wall clock like `cnd_timedwait`'s.
///
/// # Safety
/// The mutex must be the caller's live one, and `deadline` null or valid for reads of a
/// `timespec`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn mtx_timedlock(
    mutex: *mut std::ffi::c_void,
    deadline: *const libc::timespec,
) -> libc::c_int {
    // Safety: `deadline` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::MtxTimedlock, clock::REALTIME, deadline) };
    let deadline = converted.as_ref().map_or(deadline, ptr::from_ref);
    // Safety: the mutex is the caller's, passed on unchanged.
    unsafe { genuine::mtx_timedlock(mutex, deadline) }.unwrap_or(libc::ENOSYS)
}

/// # Safety
/// `msg` must be valid for reads of `len` bytes, and `abstime` null or valid for reads of a
/// `timespec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn mq_timedsend(
    mqdes: libc::mqd_t,
    msg: *const libc::c_char,
    len: libc::size_t,
    priority: libc::c_uint,
    abstime: *const libc::timespec,
) -> libc::c_int {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::MqTimedsend, clock::REALTIME, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the queue and the message are the caller's, passed on unchanged.
    unsafe { genuine::mq_timedsend(mqdes, msg, len, priority, abstime) }.unwrap_or_else(unsupported)
}

/// # Safety
/// `msg` must be valid for writes of `len` bytes, `priority` null or valid for writes of an
/// unsigned, and `abstime` null or valid for reads of a `timespec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn mq_timedreceive(
    mqdes: libc::mqd_t,
    msg: *mut libc::c_char,
    len: libc::size_t,
    priority: *mut libc::c_uint,
    abstime: *const libc::timespec,
) -> libc::ssize_t {
    // Safety: `abstime` is the caller's, read only where it is non-null.
    let converted = unsafe { absolute_deadline(Func::MqTimedreceive, clock::REALTIME, abstime) };
    let abstime = converted.as_ref().map_or(abstime, ptr::from_ref);
    // Safety: the queue and the buffer are the caller's, passed on unchanged.
    unsafe { genuine::mq_timedreceive(mqdes, msg, len, priority, abstime) }
        .unwrap_or_else(unsupported_size)
}

/// The genuine timeout for a `futex` call, or `None` when the call goes to the kernel unchanged:
/// an operation with no timeout, a null timeout, one the kernel rejects, or a wait nothing fakes.
///
/// The operation selects how the kernel reads the fourth argument. `FUTEX_WAIT` carries a
/// relative timeout on the monotonic clock. `FUTEX_WAIT_BITSET`, `FUTEX_WAIT_REQUEUE_PI` and
/// `FUTEX_LOCK_PI2` carry an absolute deadline, on the monotonic clock or with
/// `FUTEX_CLOCK_REALTIME` on the wall clock, and `FUTEX_LOCK_PI` one on the wall clock always.
/// Every other operation carries a number there, which is never read as a pointer here.
///
/// # Safety
/// Where `op` is one of the five waits, `timeout` must be null or valid for reads of a `timespec`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn futex_timeout(
    op: libc::c_int,
    timeout: *const libc::timespec,
) -> Option<libc::timespec> {
    match op & libc::FUTEX_CMD_MASK {
        // Safety: the operation is a wait, so the caller guarantees `timeout`.
        libc::FUTEX_WAIT => unsafe {
            relative_timeout(Func::Futex, monotonic_timebase(), timeout, None)
        },
        libc::FUTEX_WAIT_BITSET | libc::FUTEX_WAIT_REQUEUE_PI | libc::FUTEX_LOCK_PI2 => {
            let on = if op & libc::FUTEX_CLOCK_REALTIME == 0 {
                clock::MONOTONIC
            } else {
                clock::REALTIME
            };
            // Safety: as above.
            unsafe { absolute_deadline(Func::Futex, on, timeout) }
        }
        // Safety: as above.
        libc::FUTEX_LOCK_PI => unsafe { absolute_deadline(Func::Futex, clock::REALTIME, timeout) },
        _ => None,
    }
}

/// The genuine deadline for a `futex_waitv` call, under the rules [`futex_timeout`] applies.
///
/// The deadline is always absolute, on the clock the call names. The kernel accepts the monotonic
/// clock and the wall clock there, and rejects every other clock before it reads the deadline.
///
/// # Safety
/// `timeout` must be null or valid for reads of a `timespec`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn futex_waitv_timeout(
    on: libc::clockid_t,
    timeout: *const libc::timespec,
) -> Option<libc::timespec> {
    if on != clock::MONOTONIC && on != clock::REALTIME {
        return None;
    }
    // Safety: the caller guarantees `timeout`.
    unsafe { absolute_deadline(Func::FutexWaitv, on, timeout) }
}

/// FreeBSD's `_umtx_op`, with the timeout of a wait on a word converted.
///
/// `UMTX_OP_WAIT`, `UMTX_OP_WAIT_UINT` and `UMTX_OP_WAIT_UINT_PRIVATE` carry their timeout in
/// `uaddr2`, in the shape the size in `uaddr` says: a relative `timespec`, counted on the wall
/// clock, or a `_umtx_time`, which names its clock and says whether the pair is a deadline or a
/// duration. Every other operation goes to the kernel unchanged: libc's semaphores wait in one of
/// them, with a deadline `sem_timedwait` has already converted.
///
/// # Safety
/// The arguments must satisfy the contract the kernel gives this call.
#[cfg(target_os = "freebsd")]
#[inline]
pub(crate) unsafe fn umtx_op(
    obj: *mut std::ffi::c_void,
    op: libc::c_int,
    val: libc::c_ulong,
    uaddr: *mut std::ffi::c_void,
    uaddr2: *mut std::ffi::c_void,
) -> libc::c_int {
    let func = Func::UmtxOp;
    let waits = matches!(
        op,
        libc::UMTX_OP_WAIT | libc::UMTX_OP_WAIT_UINT | libc::UMTX_OP_WAIT_UINT_PRIVATE
    );
    if !waits || uaddr2.is_null() {
        // Safety: every argument is the caller's, passed on unchanged.
        return unsafe { genuine::_umtx_op(obj, op, val, uaddr, uaddr2) }
            .unwrap_or_else(unsupported);
    }
    if uaddr.addr() <= size_of::<libc::timespec>() {
        // Safety: the operation is a wait and the size names a `timespec`.
        let converted =
            unsafe { relative_timeout(func, clock::REALTIME, uaddr2.cast_const().cast(), None) };
        let timeout = converted
            .as_ref()
            .map_or(uaddr2, |timeout| ptr::from_ref(timeout).cast_mut().cast());
        // Safety: the timeout is ours or the caller's, and the rest is passed on unchanged.
        return unsafe { genuine::_umtx_op(obj, op, val, uaddr, timeout) }
            .unwrap_or_else(unsupported);
    }
    // Safety: the operation is a wait and the size names a `_umtx_time`, which the kernel copies
    // in from wherever it lies.
    let asked = unsafe { uaddr2.cast::<libc::_umtx_time>().read_unaligned() };
    let on: libc::clockid_t = platform::clock_id(asked._clockid);
    let pair = &raw const asked._timeout;
    let timeout = if asked._flags & libc::UMTX_ABSTIME == 0 {
        // Safety: `pair` points at a live `timespec` of our own.
        unsafe { relative_timeout(func, on, pair, None) }
    } else {
        // Safety: as above.
        unsafe { absolute_deadline(func, on, pair) }
    };
    let converted = timeout.map(|timeout| libc::_umtx_time {
        _timeout: timeout,
        ..asked
    });
    let timeout = converted
        .as_ref()
        .map_or(uaddr2, |timeout| ptr::from_ref(timeout).cast_mut().cast());
    // Safety: the timeout is ours or the caller's, and the rest is passed on unchanged.
    unsafe { genuine::_umtx_op(obj, op, val, uaddr, timeout) }.unwrap_or_else(unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn converting(asked: i64, genuine: i64) -> Wait {
        Wait {
            asked: Nanos(asked),
            genuine: Nanos(genuine),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    #[test]
    fn a_deadline_is_read_on_the_clock_whose_reading_lies_nearest_it() {
        // No session is installed in this process, so every clock reads as the genuine one, and
        // the wall clock reads decades from the elapsed ones.
        let func = Func::PthreadCondTimedwait;
        let candidates = [clock::REALTIME, clock::MONOTONIC];
        for clock in candidates {
            let now = platform::genuine_nanos(clock).expect("the clock reads");
            for ahead in [0, 50_000_000, Nanos::SECOND * 3_600, -Nanos::SECOND] {
                let picked = nearest(func, &candidates, Nanos(now.0 + ahead)).map(|(on, _)| on);
                assert_eq!(picked, Some(clock), "{clock} {ahead}");
            }
        }
        assert_eq!(nearest(func, &[], Nanos(0)), None);
    }

    #[test]
    fn a_remainder_comes_back_in_the_proportion_the_call_set() {
        // Ten times faster: a second asked for is a tenth of a second genuine, and half of that
        // genuine remainder is half a fake second.
        let wait = converting(Nanos::SECOND, Nanos::SECOND / 10);
        assert_eq!(wait.remaining(Nanos(50_000_000)), Nanos(Nanos::SECOND / 2));
        assert_eq!(wait.remaining(Nanos::ZERO), Nanos::ZERO);
        assert_eq!(
            wait.remaining(Nanos(Nanos::SECOND / 10)),
            Nanos(Nanos::SECOND)
        );

        // Half speed, the other direction.
        let wait = converting(Nanos::SECOND, 2 * Nanos::SECOND);
        assert_eq!(
            wait.remaining(Nanos(Nanos::SECOND)),
            Nanos(Nanos::SECOND / 2)
        );
    }

    #[test]
    fn a_wait_of_nothing_has_nothing_left() {
        assert_eq!(
            converting(Nanos::SECOND, 0).remaining(Nanos(5)),
            Nanos::ZERO
        );
        assert_eq!(converting(0, 0).remaining(Nanos(5)), Nanos::ZERO);
        // A genuine remainder the kernel could not have left is no remainder either.
        assert_eq!(converting(10, 10).remaining(Nanos(-5)), Nanos::ZERO);
    }

    #[test]
    fn a_remainder_saturates_instead_of_wrapping() {
        let frozen = converting(i64::MAX, i64::MAX);
        assert_eq!(frozen.remaining(Nanos(i64::MAX)), Nanos(i64::MAX));
    }

    #[test]
    fn a_frozen_wait_the_kernel_counts_from_the_end_of_its_clock_owes_all_of_it() {
        // Linux counts a wait as long as a count of nanoseconds goes down from the end of its own
        // clock, so what it leaves falls short of that count by the time since boot.
        let day = 86_400 * Nanos::SECOND;
        let frozen = converting(day, i64::MAX);
        assert_eq!(frozen.remaining(Nanos(i64::MAX - 3 * day)), Nanos(day));
    }

    #[test]
    fn a_millisecond_timeout_rounds_up_and_clamps() {
        assert_eq!(to_millis(Nanos::ZERO), 0);
        assert_eq!(to_millis(Nanos(1)), 1, "a wait of nothing would wake early");
        assert_eq!(to_millis(Nanos(NANOS_PER_MILLI)), 1);
        assert_eq!(to_millis(Nanos(NANOS_PER_MILLI + 1)), 2);
        // A frozen family's `i64::MAX` clamps to the longest such a timeout can name.
        assert_eq!(to_millis(Nanos(i64::MAX)), libc::c_int::MAX);
    }

    /// The limits the kernels set: XNU's `itimerfix`, XNU's `timespec_is_valid`, and FreeBSD's
    /// `kern_setitimer`.
    const LIMITS: [Longest; 3] = [
        Some(100_000_000),
        Some(i32::MAX as crate::TimeT),
        Some(i32::MAX as crate::TimeT / 2),
    ];

    #[test]
    fn a_conversion_past_the_kernels_limit_goes_in_as_the_limit() {
        for longest in LIMITS {
            let most = longest.unwrap();
            let limit = Nanos(most * Nanos::SECOND);
            // A frozen family's longest duration, and anything else whose seconds are past it.
            assert_eq!(within(longest, Nanos(i64::MAX)), limit);
            assert_eq!(within(longest, Nanos((most + 1) * Nanos::SECOND)), limit);
            // The limit's own seconds are taken with any fraction, so a duration there stands.
            let last = Nanos(limit.0 + Nanos::SECOND - 1);
            assert_eq!(within(longest, last), last);
            for short in [Nanos::ZERO, Nanos(1), Nanos(Nanos::SECOND), limit] {
                assert_eq!(within(longest, short), short);
            }
        }
        // A call that takes any duration is handed the conversion as it is.
        assert_eq!(within(None, Nanos(i64::MAX)), Nanos(i64::MAX));
    }

    #[test]
    fn a_timeout_the_program_wrote_past_the_limit_is_left_for_the_kernel_to_refuse() {
        for longest in LIMITS {
            let most = longest.unwrap();
            assert!(takes(longest, 0));
            assert!(takes(longest, most));
            assert!(!takes(longest, most + 1));
            assert!(!takes(longest, crate::TimeT::MAX));
        }
        assert!(takes(None, crate::TimeT::MAX));
    }

    #[test]
    fn a_wait_a_timeval_carries_rounds_up_and_reports_back_what_was_asked() {
        // Three times as fast: a second asked for is a third of a second genuine, which no whole
        // count of microseconds names.
        let wait = converting(Nanos::SECOND, Nanos::SECOND / 3).in_micros();
        assert_eq!(wait.genuine, Nanos(333_334 * NANOS_PER_MICRO));
        // A timeout the kernel leaves unchanged reports all of what the program asked for.
        let untouched = Nanos::from_timeval(&wait.genuine.to_timeval());
        assert_eq!(wait.remaining(untouched), Nanos(Nanos::SECOND));
        assert_eq!(wait.remaining(Nanos::ZERO), Nanos::ZERO);

        // A wait shorter than the struct can name still blocks, for the least it can.
        let short = converting(500 * NANOS_PER_MICRO, 500).in_micros();
        assert_eq!(short.genuine, Nanos(NANOS_PER_MICRO));
        // Nothing asked for is still nothing, and a whole count stays as it is.
        assert_eq!(up_to_micros(Nanos::ZERO), Nanos::ZERO);
        assert_eq!(up_to_micros(Nanos(7_000)), Nanos(7_000));
        assert_eq!(up_to_micros(Nanos(7_001)), Nanos(8_000));
        // A frozen family's longest duration stays the longest a `timeval` holds.
        assert_eq!(
            up_to_micros(Nanos(i64::MAX)).to_timeval().tv_sec,
            i64::MAX / Nanos::SECOND
        );
    }

    #[test]
    fn a_frozen_wait_cut_to_the_limit_reports_back_what_was_asked() {
        // Frozen: a second asked for is the longest duration there is, which goes in as the limit.
        let longest = Some(100_000_000);
        let wait = converting(Nanos::SECOND, i64::MAX).within(longest);
        assert_eq!(wait.genuine, Nanos(100_000_000 * Nanos::SECOND));
        // The whole limit left reports all of what the program asked for, and half reports half.
        assert_eq!(wait.remaining(wait.genuine), Nanos(Nanos::SECOND));
        assert_eq!(
            wait.remaining(Nanos(wait.genuine.0 / 2)),
            Nanos(Nanos::SECOND / 2)
        );
        // Within the limit the conversion stands.
        let short = converting(Nanos::SECOND, Nanos::SECOND / 10).within(longest);
        assert_eq!(short.genuine, Nanos(Nanos::SECOND / 10));
    }

    #[test]
    fn a_select_timeout_is_taken_where_the_platform_takes_it() {
        let pair = |sec, usec| libc::timeval {
            tv_sec: sec,
            tv_usec: usec,
        };
        assert!(select_takes(&pair(0, 0)));
        assert!(select_takes(&pair(3, MICROS_PER_SECOND - 1)));
        assert!(!select_takes(&pair(-1, 0)));
        assert!(!select_takes(&pair(0, -1)));
        // Microseconds past a second are a longer timeout on Linux and a refusal elsewhere.
        let past = pair(0, MICROS_PER_SECOND + MICROS_PER_SECOND / 2);
        assert_eq!(select_takes(&past), cfg!(target_os = "linux"));
        assert_eq!(Nanos::from_timeval(&past), Nanos(Nanos::SECOND * 3 / 2));
    }

    #[test]
    fn the_pairs_a_genuine_call_would_refuse_name_no_duration() {
        let pair = |sec, nsec| libc::timespec {
            tv_sec: sec,
            tv_nsec: nsec,
        };
        assert_eq!(duration_of(&pair(1, 500)), Some(Nanos(Nanos::SECOND + 500)));
        assert_eq!(duration_of(&pair(0, 0)), Some(Nanos::ZERO));
        assert_eq!(duration_of(&pair(-1, 0)), None);
        assert_eq!(duration_of(&pair(0, Nanos::SECOND)), None);
        assert_eq!(duration_of(&pair(0, -1)), None);

        // A deadline may sit before the epoch, which is where a clock set before 1970 reads.
        assert_eq!(instant_of(&pair(-1, 0)), Some(Nanos(-Nanos::SECOND)));
        assert_eq!(instant_of(&pair(0, Nanos::SECOND)), None);
    }

    #[test]
    fn a_deadline_before_the_epoch_is_one_only_a_clock_set_there_can_reach() {
        let decade = Nanos(-315_619_200 * Nanos::SECOND);
        let before = Nanos(-Nanos::SECOND);
        // Under a clock at or past the epoch the pair is the genuine function's to answer.
        assert_eq!(remaining_until(before, Nanos::ZERO), None);
        assert_eq!(
            remaining_until(before, Nanos(1_700_000_000 * Nanos::SECOND)),
            None
        );
        // Under a clock set before 1970 it is a deadline like any other, ahead or already past.
        assert_eq!(
            remaining_until(before, decade),
            Some(Nanos(before.0 - decade.0))
        );
        assert_eq!(remaining_until(decade, before), Some(Nanos::ZERO));
        // And a deadline at or past the epoch converts whatever the clock shows.
        assert_eq!(remaining_until(Nanos(5), Nanos(2)), Some(Nanos(3)));
        assert_eq!(remaining_until(Nanos(2), Nanos(5)), Some(Nanos::ZERO));
        assert_eq!(remaining_until(Nanos::ZERO, decade), Some(Nanos(-decade.0)));
        assert_eq!(
            remaining_until(Nanos(i64::MAX), Nanos(i64::MIN)),
            Some(Nanos(i64::MAX))
        );
    }
}
