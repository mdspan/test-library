//! Sleeps and timeouts: the bodies behind the names every platform arm exports.
//!
//! A wait is a promise about faketime: wake when the clock has advanced this far. So every wait
//! converts once, at the call. A relative duration is divided by the rate of the family the wait
//! follows. An absolute deadline becomes a remaining fake duration, then a genuine duration, then
//! a genuine deadline on the wait's own clock. A rate change or a freeze landing afterwards
//! reaches neither the wait nor what it reports when it is cut short, because nothing re-plans a
//! wait already under way.
//!
//! Which family a wait follows is the clock the kernel or libc would have measured it against:
//! `nanosleep`, `poll`, `select`, `epoll` and `kevent` are measured against the monotonic clock,
//! `clock_nanosleep` and the `clockwait` calls against the clock they were handed, a condition
//! variable against the clock it was built with, and everything with an absolute `CLOCK_REALTIME`
//! deadline against the wall clock. The monotonic clock is asked for rather than spelled, because
//! FreeBSD moved the name from one family to the other at 15.0.
//!
//! `epoll` and the two `clockwait` calls are Linux's alone, and `kevent` is the BSDs', in three
//! spellings on macOS, so each carries a `cfg` of its own. So do `thrd_sleep`, `cnd_timedwait`,
//! `mtx_timedlock` and `recvmmsg`: FreeBSD's libc builds each of them out of one call to a wait we
//! already take over, and the arm there leaves the wait to that call rather than converting it
//! twice.
//!
//! macOS has fewer of these than either: no `clock_nanosleep`, no `ppoll`, no timed mutex, rwlock,
//! semaphore, thread join, signal or message queue, and no way to build a condition variable on a
//! clock other than the wall clock. What it has beyond them is the two wider spellings of
//! `kevent`.
//!
//! Every path here converts and then blocks in the genuine function. Nothing is written to shared
//! memory, nothing is allocated, and nothing recurses into a symbol we took over.
//!
//! What the genuine function is handed stays within what its kernel takes. macOS refuses a
//! `select` timeout past 10^8 seconds and a `pselect` or `kevent` timeout past `INT32_MAX`, far
//! short of the longest duration a frozen family converts to, so a conversion past either goes in
//! as the limit; [`Longest`] has the rule. Every other wait here takes any duration, or cuts one
//! down itself.
//!
//! A timer converts by the same rules when it is armed, so [`crate::timer`] reaches these
//! conversions through [`genuine_duration`] and [`deadline`] rather than building its own.

// Which clock a condition variable was built with, which is a question only where a platform
// lets one be chosen. macOS reads every deadline of one on the wall clock.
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

/// Milliseconds as nanoseconds, the unit a `poll` or `epoll` timeout arrives in.
const NANOS_PER_MILLI: i64 = 1_000_000;

/// Microseconds as nanoseconds, the unit `usleep` and a `timeval` count their fractions in.
pub(crate) const NANOS_PER_MICRO: i64 = 1_000;

/// The first microsecond a `timeval`'s fraction may not name, in the width the field has.
pub(crate) const MICROS_PER_SECOND: crate::SusecondsT = 1_000_000;

/// The most whole seconds the kernel takes in one call's relative timeout, or in one field of a
/// timer, before it refuses the call with `EINVAL`, or `None` for a call that takes any duration
/// there is.
///
/// A frozen family converts a wait or an arm to the longest duration there is, and a slow rate or a
/// hook can carry one past a kernel's limit as well. Such a conversion goes in as the limit, the
/// longest the call can name, so the call blocks or arms rather than failing. A timeout the program
/// itself wrote past the limit passes through as written, for the kernel to refuse as it would
/// without us.
pub(crate) type Longest = Option<crate::TimeT>;

/// `select`'s: XNU passes the timeout through `itimerfix`, which refuses more than 10^8 seconds.
const SELECT_LONGEST: Longest = if cfg!(target_os = "macos") {
    Some(100_000_000)
} else {
    None
};

/// `pselect`'s, `kevent`'s and `kevent64`'s: XNU passes the timeout through `timespec_is_valid`,
/// which refuses more than `INT32_MAX` seconds.
const TIMESPEC_LONGEST: Longest = if cfg!(target_os = "macos") {
    Some(i32::MAX as crate::TimeT)
} else {
    None
};

/// Whether the kernel takes `secs` whole seconds as a timeout or timer field under `longest`.
pub(crate) const fn takes(longest: Longest, secs: crate::TimeT) -> bool {
    match longest {
        Some(most) => secs <= most,
        None => true,
    }
}

/// A converted duration as the kernel takes it under `longest`: itself, or the limit where it
/// carries more seconds than that.
pub(crate) const fn within(longest: Longest, genuine: Nanos) -> Nanos {
    match longest {
        Some(most) if genuine.seconds() > most => Nanos(most.saturating_mul(Nanos::SECOND)),
        _ => genuine,
    }
}

/// One wait's conversion: the fake duration the program asked for, and the genuine duration it
/// blocks in.
#[derive(Debug, Clone, Copy)]
struct Wait {
    /// What the program asked to wait, in the family's own time.
    asked: Nanos,
    /// What that is on the genuine clock.
    genuine: Nanos,
}

impl Wait {
    /// How much of the fake duration is left when the genuine wait was cut short, in the
    /// proportion this conversion set.
    ///
    /// The conversion the call made stands, so a rate change since then reaches neither the wait
    /// nor the remainder it reports, and a program that sleeps the remainder out waits exactly the
    /// rest of what it asked for.
    ///
    /// A conversion as long as a count of nanoseconds goes, which is what a frozen family owes, is
    /// one the kernel counts down from the end of its own clock rather than from where the wait
    /// began, so what it leaves says nothing of how far the wait got, and the whole of the fake
    /// duration is still owed.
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

    /// The same conversion with the genuine side as the kernel takes it under `longest`, so a
    /// remainder is reported in the proportion of what the call actually blocked in.
    const fn within(self, longest: Longest) -> Self {
        Self {
            asked: self.asked,
            genuine: within(longest, self.genuine),
        }
    }

    /// The same conversion with the genuine side as a `timeval` carries it, rounded up to the
    /// microsecond, so the wait never ends before the clock has advanced as far as it was asked
    /// to, and a remainder is reported in the proportion of what the call actually blocked in.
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

/// The genuine duration a fake one becomes, or `None` when the wait belongs to the genuine clock:
/// this process runs on genuine time, or the clock is one the family table leaves alone and no
/// hook took it.
///
/// The hook goes first, in the fake-to-genuine duration shape, and the keeper answers what it
/// declines. A hook may answer less than nothing, which no call can be asked to wait: a negative
/// `timespec` is refused and a negative count of milliseconds waits without end. Such an answer is
/// a wait of nothing.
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

/// The genuine duration a fake one becomes, or `None` when it passes through as the program wrote
/// it, under the rules [`converted`] applies. What a timer arm needs, which carries no remainder.
#[inline]
pub(crate) fn genuine_duration(func: Func, clock: libc::clockid_t, fake: Nanos) -> Option<Nanos> {
    Some(converted(func, clock, fake)?.genuine)
}

/// The genuine deadline on `clock` that a fake deadline becomes, or `None` when the wait passes
/// through as the program wrote it.
///
/// The fake clock first, so the deadline becomes a duration the hook and the keeper can convert,
/// and the genuine clock last, so the deadline it is added to is no older than the reading the
/// duration was measured from. A wait that lands a hair late keeps its promise; one that lands
/// early breaks it.
#[inline]
pub(crate) fn deadline(func: Func, clock: libc::clockid_t, at: Nanos) -> Option<Nanos> {
    let reading = Reading::of(func, clock)?;
    deadline_from(func, clock, at, reading)
}

/// The genuine deadline on `clock` that a timer's fake absolute expiry becomes, or `None` when the
/// arm passes through as the program wrote it.
///
/// An expiry still ahead becomes one as [`deadline`] has it. One the clock has already passed fires
/// at once all the same, and it keeps its place as well: the kernel counts the periods a repeating
/// timer has missed since such an expiry, and fires the later ones on the grid that expiry starts.
/// So the time the clock has run past it converts as a duration does and is taken back from the
/// genuine now, though never past the zero of the clock, which an arm may not name.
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

/// What a program reads on a clock: the value, and whether the session faked it or it is the
/// genuine clock's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reading {
    /// The value the program would read.
    pub(crate) showing: Nanos,
    /// Whether the hook or the keeper answered it, rather than the genuine clock.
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

/// The same, from a reading of `clock` the caller already took.
#[inline]
fn deadline_from(func: Func, clock: libc::clockid_t, at: Nanos, reading: Reading) -> Option<Nanos> {
    let remaining = remaining_until(at, reading.showing)?;
    let genuine = genuine_remaining(func, clock, remaining, reading.faked)?;
    let genuine_now = platform::genuine_nanos(clock)?;
    Some(genuine_now.saturating_add(genuine))
}

/// The genuine time a fake one still to run comes to, measured from a reading that was `faked` or
/// not, or `None` when the wait passes through as the program wrote it.
///
/// A duration nothing converts is still owed on the genuine clock where the reading it was
/// measured from was faked: a hook that answers the session's clock reads and declines its
/// durations, over the null keeper, has said the clock moves at the genuine clock's pace, and a
/// deadline in the program's own terms means nothing to the kernel.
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

/// The fake duration a clock showing `showing` still has to advance to reach the deadline `at`,
/// which is nothing once it has, or `None` when the deadline goes to the genuine function as the
/// program wrote it.
///
/// A deadline before the epoch is one no kernel's clock can reach, and each genuine function has
/// an answer of its own for it: a refusal from some, a timeout on sight from others. A program
/// whose clock reads at or past the epoch gets that answer. A session may set the wall clock before
/// 1970, and a program reading that clock writes its deadlines there, so under such a clock they
/// convert like any other.
#[inline]
pub(crate) fn remaining_until(at: Nanos, showing: Nanos) -> Option<Nanos> {
    if at.0 < 0 && showing.0 >= 0 {
        return None;
    }
    Some(Nanos(at.saturating_sub(showing).0.max(0)))
}

/// The clock among `candidates` whose reading, as the program sees it, lies nearest `at`, with
/// that reading, or `None` when none of them can be read.
///
/// What a deadline is read on when the object it belongs to has a clock nobody recorded. A program
/// sets a deadline a short way past a reading of the object's own clock, and the clocks an object
/// can be built on read far apart, the wall clock decades from the elapsed ones. So the nearest is
/// the object's own for any deadline that lies nearer it than half the way to another.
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

/// The instant a deadline's `timespec` names, or `None` when its fraction is one the genuine
/// function would refuse. The seconds may be negative: [`remaining_until`] is what decides whether
/// an instant before the epoch is a deadline this session can reach.
pub(crate) fn instant_of(ts: &libc::timespec) -> Option<Nanos> {
    (0..Nanos::SECOND)
        .contains(&ts.tv_nsec)
        .then(|| Nanos::from_timespec(ts))
}

/// The duration a relative `timespec` names, or `None` when the pair is one the genuine function
/// would refuse.
pub(crate) fn duration_of(ts: &libc::timespec) -> Option<Nanos> {
    (ts.tv_sec >= 0 && (0..Nanos::SECOND).contains(&ts.tv_nsec)).then(|| Nanos::from_timespec(ts))
}

/// The genuine timeout a relative `timespec` timeout becomes, or `None` when the call passes
/// through as the program wrote it: no timeout at all, a pair the genuine function would refuse,
/// or a wait nothing fakes. `longest` is the call's own limit, which the genuine timeout is kept
/// within.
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

/// Nanoseconds as a count of milliseconds, rounded up so a wait never wakes before the clock has
/// advanced as far as it was asked to, and clamped to the widest such a timeout holds.
///
/// A frozen family reaches here with the longest duration there is, and leaves with the longest a
/// `poll` timeout can name.
fn to_millis(genuine: Nanos) -> libc::c_int {
    let millis = genuine.0.saturating_add(NANOS_PER_MILLI - 1) / NANOS_PER_MILLI;
    libc::c_int::try_from(millis).unwrap_or(libc::c_int::MAX)
}

/// What a call reports when this libc defines no function by that name, which only a program
/// calling a name its own libc never had can reach. libc's convention.
pub(crate) fn unsupported() -> libc::c_int {
    platform::set_errno(libc::ENOSYS);
    -1
}

/// The same, for `mq_timedreceive`, whose answer is a count of bytes.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn unsupported_size() -> libc::ssize_t {
    libc::ssize_t::try_from(unsupported()).unwrap_or(-1)
}

/// A buffer for the genuine time a wait did not use, kept only where the program asked for it.
///
/// The genuine call fills this one and the program gets the fake duration it stands for, so a
/// sleep cut short by a signal is owed the rest of what it asked for rather than the rest of what
/// it blocked in.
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

    /// What to hand the genuine call: our own buffer where the program asked for a remainder, and
    /// null where it did not.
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

/// The same on macOS, built here. libSystem's own reads the time left on a Mach clock port, and on
/// `x86_64` that read reaches our `clock_get_time` row and comes back faked. So the genuine call
/// gets no buffer, and the time left is measured around it on `CLOCK_UPTIME_RAW`, the counter the
/// kernel times the sleep on and the one libSystem's port reads.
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

/// The same sleep asked for by number through `syscall()`, which ends in the system call itself
/// and answers as `syscall()` answers: 0, or -1 beside an `errno`. `syscall()` is no cancellation
/// point and libc's `nanosleep` is one, so a thread with a cancellation pending sleeps through
/// here and is cancelled where the program next lets it be.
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

/// The conversion behind a relative sleep, or `None` when the call passes through as the program
/// wrote it.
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

/// A sleep on the clock the program named, relative or absolute as the flags say. Unlike every
/// other wait here, the answer is the `errno` itself rather than -1 beside it.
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

/// The same sleep asked for by number through `syscall()`, which ends in the system call itself
/// rather than in libc's function: a program that asks by number asked the kernel, and libc's
/// function answers some clocks with refusals of its own, `CLOCK_THREAD_CPUTIME_ID` among them.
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
        // The deadline is ours or the caller's, and `rem`, which an absolute sleep never fills,
        // passes on unchanged.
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
    // Counted as the platform's libc counts it: glibc and musl answer the whole seconds left,
    // dropping the fraction, and FreeBSD's libc and libSystem count a fraction as a second. A
    // program that sleeps what `sleep` answers again, as a loop finishing a sleep that signals keep
    // cutting short does, only finishes where the count goes down to zero.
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

/// `poll` under the name glibc's headers give it in a program compiled with `_FORTIFY_SOURCE`,
/// with the length of the array beside the count. The wait is the same one, and the check of the
/// count against the length stays libc's, which ends the program where the count runs past the
/// length. A libc with no such name checks nothing, so the wait goes to its `poll`.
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
    // glibc leaves the time not waited in the struct it was handed, and ours holds it in genuine
    // time, so the program gets the fake duration that stands for. musl, FreeBSD and macOS leave
    // the struct as they found it, which comes back as the duration the program itself wrote.
    let left = wait.remaining(Nanos::from_timeval(&request));
    // Written only where libc writes it, glibc, and only where it differs from what is there. A
    // platform that leaves the timeout as it found it never writes one, a timeout that converted
    // to nothing included, and a program there may keep its timeout where nothing can be written.
    if cfg!(all(target_os = "linux", target_env = "gnu")) && left != wait.asked {
        // Safety: `timeout` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe { *timeout = left.to_timeval() };
    }
    result
}

/// Whether the platform's `select` takes `tv` as a timeout rather than refusing the call.
///
/// Neither field may be negative anywhere. Linux carries microseconds past a second into the
/// seconds, in the kernel and in glibc and musl ahead of it, so a program there may write a whole
/// timeout in that field; FreeBSD and macOS refuse one that does not fit inside a second.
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

/// The form that carries a quality-of-service class, which converts nothing: it takes no
/// deadline at all.
///
/// A caller that wants one arms an `EVFILT_TIMER` in the change list instead, and a change list is
/// the program's own array of a length we do not know, which nothing on this path may copy. So the
/// row exists to catch the call rather than to alter it, and the timers a caller arms through it,
/// libdispatch's among them, run on genuine time.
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

/// The clock an attribute names, or `CLOCK_REALTIME` when it names none. A libc without the call
/// has no way to ask for another clock either, so the default is the whole answer there.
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

/// Which clock a condition variable built with this attribute reads its deadlines on, as the
/// FreeBSD binding of libc already declares it.
#[cfg(target_os = "freebsd")]
use libc::pthread_condattr_getclock;

#[cfg(target_os = "linux")]
unsafe extern "C" {
    /// The same on Linux: libc declares the name, and the crate we bind libc through does not.
    fn pthread_condattr_getclock(
        attr: *const libc::pthread_condattr_t,
        clock: *mut libc::clockid_t,
    ) -> libc::c_int;
}

/// Forgets the variable's clock once libc has destroyed it, and reads no time.
///
/// Only then: FreeBSD's libthr refuses to destroy a variable threads still wait on, with `EBUSY`,
/// and the variable lives on with its clock. A refusal can only come back to the thread that asked,
/// before the program can free the memory, so no other variable is at that address yet.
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
    // The clock the variable was built with where this process kept one, and the wall clock where
    // the platform reads every such deadline on it and has no attribute to say otherwise.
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

/// A wait on a variable whose clock is unknown, because this process kept none for it: one built on
/// the default clock, by this process or by the static initializer, one another process built in
/// memory the two share, or one the table had no room for.
///
/// The deadline is read on whichever of [`clocks::LIKELIEST`] reads nearest it, as [`nearest`]
/// has it, which for a variable on the default clock is that clock for any deadline nearer it than
/// half the way to the other. Where libc can wait on a clock it is handed, the wait is measured on that
/// one, whichever the variable was built with. Elsewhere, on FreeBSD, musl and a glibc before 2.30,
/// it is measured on the variable's own clock, which is that one for every deadline the rule reads
/// right.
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

/// Waits on `cond` until `on` reaches `at`, through the call that names the clock where libc has
/// it, and on the variable's own clock where it does not.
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

/// The same where libc has no call that names the clock, so the wait is measured on the variable's
/// own.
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

/// The same, where libthr turns the deadline into a timeout itself, by subtracting what
/// `clock_gettime(CLOCK_REALTIME)` answers. That call reaches the interposer, so the genuine
/// deadline goes in as what that call answers now plus the genuine time left. libthr reads the
/// clock again after an interrupted wait, and on a clock running faster than the genuine one that
/// times out early, so a timeout before the genuine deadline is waited out again.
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

/// `aio_suspend` under the name glibc's header gives it where `_FILE_OFFSET_BITS` is 64, as a
/// build with meson's defaults has it, over a list of the same type on every 64-bit Linux. Where
/// libc exports no such name, as musl has not since 1.2.4, the genuine function is the plain one,
/// which is where musl's loader sends the name.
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
    // The kernel leaves the time not waited in the struct it was given once a message has come,
    // and nothing in it otherwise, so the program gets the fake duration ours holds where the
    // kernel wrote one.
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

/// The genuine timeout a `futex` call is handed in place of the program's, or `None` when the call
/// goes to the kernel as the program wrote it: an operation that takes no timeout, a wait with
/// none, a pair the kernel refuses, or a wait nothing fakes.
///
/// libc has no function for this call, so a program makes it by number. The libraries that build
/// their own locks make it that way: libstdc++ behind `std::future` and the semaphores, Rust's
/// standard library behind `Condvar`, `park_timeout` and the channels, and Qt and abseil. Each
/// computes its deadline from the clock the program reads, which is the faked one.
///
/// The operation says how the kernel reads the fourth argument. `FUTEX_WAIT` carries a relative
/// timeout, counted on the monotonic clock. `FUTEX_WAIT_BITSET`, `FUTEX_WAIT_REQUEUE_PI` and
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

/// The genuine deadline a `futex_waitv` call is handed in place of the program's, under the rules
/// [`futex_timeout`] applies. Its deadline is always absolute, on the clock the call names, and the
/// kernel takes the monotonic clock and the wall clock there and refuses every other before it
/// reads the deadline.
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
/// libc has no futex, and this is the call a program that builds locks of its own waits in:
/// Rust's standard library, behind `Condvar`, `park_timeout` and the channels, hands it a deadline
/// taken from the clock the program reads. `UMTX_OP_WAIT`, `UMTX_OP_WAIT_UINT` and
/// `UMTX_OP_WAIT_UINT_PRIVATE` carry their timeout in `uaddr2`, in the shape the size in `uaddr`
/// says: a relative `timespec`, counted on the wall clock, or a `_umtx_time`, which names its
/// clock and says whether the pair is a deadline or a duration. Every other operation goes to the
/// kernel as the program wrote it: libc's semaphores wait in one of them, with a deadline
/// `sem_timedwait` has already converted.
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
        // A frozen family arrives with the longest duration there is and leaves with the longest
        // such a timeout can name.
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
        // A kernel that leaves the timeout as it found it leaves all of it there, and all of it
        // is all of what the program asked for.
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
        // A kernel that leaves the timeout as it found it leaves the limit there, which is all of
        // what the program asked for, and half of it is half.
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
