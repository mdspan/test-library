//! Timers: the bodies behind the names every platform arm exports.
//!
//! A timer makes the same promise a wait makes, and it makes it once, when it is armed: fire when
//! the clock has advanced this far. So an arm converts by the rules [`crate::wait`] converts by. A
//! relative duration is divided by the rate of the family the timer follows, and an absolute
//! expiry becomes a remaining fake duration, then a genuine duration, then a genuine deadline on
//! the timer's own clock. A rate change or a freeze landing afterwards reaches neither a timer nor
//! a sleep, so the two armed together still fire together.
//!
//! Which family a timer follows is the clock the kernel counts it against. `setitimer` follows
//! Realtime for `ITIMER_REAL` and Cpu for the two that count consumption; `timer_settime` and
//! `timerfd_settime` follow the clock the timer was created on, which `owner` remembers; `alarm`
//! follows Realtime, being one `ITIMER_REAL` timer under another name. The timerfd is Linux's
//! alone and the POSIX timers are Linux's and FreeBSD's, so each carries a `cfg` of its own; the
//! three interval timers are every platform's. macOS has those three and nothing else, so nothing
//! there has a clock to remember.
//!
//! A query is the other direction, and the fourth conversion the hook sees: the kernel counts a
//! timer down in genuine time, and `getitimer`, `timer_gettime` and `timerfd_gettime` owe the
//! program the count in its own units. The `old_value` an arm fills in is the same conversion,
//! because it is the query the arm replaced.
//!
//! Zero is not a duration in either direction. A zero expiry disarms a timer and a zero interval
//! stops it repeating, so neither is scaled; a frozen family must not turn a disarm into the
//! longest duration there is, and a query must not turn a disarmed timer into an armed one. Nor
//! may a field with something in it come to nothing: an arm converts to at least a nanosecond, and
//! a `timeval` field rounds up to the microsecond, in both directions.
//!
//! Nor may a field carry more than the kernel takes. macOS refuses an interval timer field past
//! 10^8 seconds and FreeBSD one past `INT32_MAX / 2`, both far short of the longest duration a
//! frozen family converts to, so a field converted past the limit is armed as the limit, by the
//! rule [`wait::Longest`] gives.

// Which clock a POSIX timer or a timerfd was created on, which is a question only where there
// are such timers to create.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) mod owner;

use std::ptr;

use common::hook::{Func, Kind};
use common::platform::clock;
use common::session::timer_remaining;
use common::time::Nanos;

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use crate::clocks;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use crate::wait::duration_of;
use crate::wait::{self, Longest, MICROS_PER_SECOND, takes, unsupported, up_to_micros, within};
use crate::{genuine, state};

/// The clock of the family an interval timer follows, or `None` for a `which` the genuine call
/// would refuse.
///
/// `ITIMER_REAL` counts wall-clock time, and `ITIMER_VIRTUAL` and `ITIMER_PROF` count slices of the
/// process's own consumption, which is the Cpu family.
const fn itimer_clock(which: libc::c_int) -> Option<libc::clockid_t> {
    match which {
        libc::ITIMER_REAL => Some(clock::REALTIME),
        libc::ITIMER_VIRTUAL | libc::ITIMER_PROF => Some(clock::PROCESS_CPUTIME),
        _ => None,
    }
}

/// The genuine `(expiry, interval)` a fake pair becomes, or `None` when the arm passes through as
/// the program wrote it: it sets nothing, or nothing fakes this clock.
///
/// The expiry is converted first, because it is the field that decides whether the timer is armed
/// at all, and an interval of nothing is a timer that does not repeat rather than a duration. Each
/// field the program set stays set, however short the rate or the hook makes it. A disarm keeps its
/// expiry of nothing and has its interval converted all the same: the kernel keeps the interval of
/// a disarmed timerfd and of a disarmed interval timer that counts consumption, and a query hands
/// it back to be converted the other way.
#[inline]
fn armed(
    func: Func,
    clock: libc::clockid_t,
    expiry: Nanos,
    interval: Nanos,
    absolute: bool,
) -> Option<(Nanos, Nanos)> {
    if expiry.0 == 0 {
        if interval.0 == 0 {
            return None;
        }
        return Some((Nanos::ZERO, genuine_interval(func, clock, interval)?));
    }
    let genuine_expiry = if absolute {
        wait::expiry_deadline(func, clock, expiry)?
    } else {
        wait::genuine_duration(func, clock, expiry)?
    };
    Some((
        still_set(genuine_expiry),
        genuine_interval(func, clock, interval)?,
    ))
}

/// The genuine interval a fake one becomes: nothing for a timer that does not repeat, and at least
/// a nanosecond for one that does.
#[inline]
fn genuine_interval(func: Func, clock: libc::clockid_t, interval: Nanos) -> Option<Nanos> {
    if interval.0 == 0 {
        return Some(Nanos::ZERO);
    }
    Some(still_set(wait::genuine_duration(func, clock, interval)?))
}

/// A converted field of an arm, at least a nanosecond, because the program set the field and a
/// field of nothing would disarm the timer or stop it repeating. One that comes due at once fires
/// at once.
const fn still_set(genuine: Nanos) -> Nanos {
    if genuine.0 < 1 { Nanos(1) } else { genuine }
}

/// A timer field as a `timeval`, rounded up to the microsecond: an arm fires no earlier than its
/// conversion says, and a field with anything in it never comes out as the nothing that disarms,
/// on the way to the kernel or back from it.
fn timeval_of(field: Nanos) -> libc::timeval {
    up_to_micros(field).to_timeval()
}

/// What a timer's genuine remaining becomes in the program's own units, or `None` when it stands as
/// the kernel left it: nothing is left, this process runs on genuine time, or the clock is one the
/// family table leaves alone and no hook took it.
///
/// The hook goes first, in the genuine-to-fake duration shape, and the keeper answers what it
/// declines.
#[inline]
fn remaining(func: Func, clock: libc::clockid_t, genuine: Nanos) -> Option<Nanos> {
    if genuine.0 == 0 {
        return None;
    }
    let keeper = timer_remaining(state::session()?, clock, genuine);
    state::hook().map_or(keeper, |hook| {
        hook.convert(
            func,
            Kind::DurationToFake,
            clock,
            genuine,
            keeper.unwrap_or(genuine),
        )
        .or(keeper)
    })
}

/// The most seconds the kernel takes in either field of an interval timer: XNU passes both
/// through `itimerfix`, which refuses more than 10^8, and FreeBSD's `kern_setitimer` refuses more
/// than `INT32_MAX / 2`.
const ITIMER_LONGEST: Longest = if cfg!(target_os = "macos") {
    Some(100_000_000)
} else if cfg!(target_os = "freebsd") {
    Some(i32::MAX as crate::TimeT / 2)
} else {
    None
};

/// The longest expiry an interval timer that counts consumption is armed for on Linux, a second
/// short of the longest count of nanoseconds there is. The kernel adds a tick and the consumption
/// so far to the expiry it is handed, and a query reads what is left of that as a signed count, so
/// an expiry within a tick of the end reads back below zero, as a timer with nothing left.
#[cfg(target_os = "linux")]
const CONSUMPTION_EXPIRY_LONGEST: Nanos = Nanos(i64::MAX - Nanos::SECOND);

/// The duration a `timeval` field names, or `None` when the pair is one the genuine call would
/// refuse.
fn interval_of(tv: &libc::timeval) -> Option<Nanos> {
    (tv.tv_sec >= 0
        && (0..MICROS_PER_SECOND).contains(&tv.tv_usec)
        && takes(ITIMER_LONGEST, tv.tv_sec))
    .then(|| Nanos::from_timeval(tv))
}

/// The genuine `itimerval` a fake one becomes, or `None` when the arm passes through as the program
/// wrote it.
///
/// # Safety
/// `new_value` must be null or valid for reads of an `itimerval`.
#[inline]
unsafe fn armed_itimerval(
    func: Func,
    clock: libc::clockid_t,
    new_value: *const libc::itimerval,
) -> Option<libc::itimerval> {
    if new_value.is_null() {
        return None;
    }
    // Safety: `new_value` is non-null, so the caller's guarantee makes it valid for this read.
    let asked = unsafe { &*new_value };
    let expiry = interval_of(&asked.it_value)?;
    let interval = interval_of(&asked.it_interval)?;
    // An interval timer's expiry is always relative: `setitimer` has no absolute form.
    let (expiry, interval) = armed(func, clock, expiry, interval, false)?;
    #[cfg(target_os = "linux")]
    let expiry = if clock == clock::PROCESS_CPUTIME {
        expiry.min(CONSUMPTION_EXPIRY_LONGEST)
    } else {
        expiry
    };
    Some(libc::itimerval {
        it_interval: timeval_of(within(ITIMER_LONGEST, interval)),
        it_value: timeval_of(within(ITIMER_LONGEST, expiry)),
    })
}

/// Rewrites the remaining the kernel filled in, in genuine units, as the remaining the program is
/// owed in its own.
///
/// # Safety
/// `value` must be null or valid for reads and writes of an `itimerval`.
#[inline]
unsafe fn report_itimerval(func: Func, clock: libc::clockid_t, value: *mut libc::itimerval) {
    if value.is_null() {
        return;
    }
    // Safety: `value` is non-null, so the caller's guarantee makes it valid for this access.
    let left = unsafe { &mut *value };
    if let Some(expiry) = remaining(func, clock, Nanos::from_timeval(&left.it_value)) {
        left.it_value = timeval_of(expiry);
    }
    if let Some(interval) = remaining(func, clock, Nanos::from_timeval(&left.it_interval)) {
        left.it_interval = timeval_of(interval);
    }
}

/// One interval timer armed: the conversion, the genuine call, and the remaining the call it
/// replaced reports back.
///
/// `func` is the name the program called, so a hook sees `alarm` for an alarm and `setitimer` for a
/// `setitimer`, though both arm the one `ITIMER_REAL` timer.
///
/// # Safety
/// `new_value` must be null or valid for reads of an `itimerval`, and `old_value` null or valid for
/// reads and writes of one.
#[inline]
unsafe fn set_interval(
    func: Func,
    which: libc::c_int,
    clock: libc::clockid_t,
    new_value: *const libc::itimerval,
    old_value: *mut libc::itimerval,
) -> libc::c_int {
    // Safety: `new_value` is the caller's, read only where it is non-null.
    let converted = unsafe { armed_itimerval(func, clock, new_value) };
    let request = converted.as_ref().map_or(new_value, ptr::from_ref);
    // Safety: the request is ours or the caller's, and `old_value` passes on unchanged.
    let Some(result) = (unsafe { genuine::setitimer(which, request, old_value) }) else {
        return unsupported();
    };
    if result == 0 {
        // Safety: `old_value` is the caller's, written only where it is non-null.
        unsafe { report_itimerval(func, clock, old_value) };
    }
    result
}

/// # Safety
/// `new_value` must be null or valid for reads of an `itimerval`, and `old_value` null or valid for
/// reads and writes of one.
#[inline]
pub(crate) unsafe fn setitimer(
    which: libc::c_int,
    new_value: *const libc::itimerval,
    old_value: *mut libc::itimerval,
) -> libc::c_int {
    let Some(clock) = itimer_clock(which) else {
        // Safety: both pointers are the caller's, passed on unchanged.
        return unsafe { genuine::setitimer(which, new_value, old_value) }
            .unwrap_or_else(unsupported);
    };
    // Safety: both pointers are the caller's, passed on under the same contract.
    unsafe { set_interval(Func::Setitimer, which, clock, new_value, old_value) }
}

/// # Safety
/// `curr_value` must be null or valid for reads and writes of an `itimerval`.
#[inline]
pub(crate) unsafe fn getitimer(
    which: libc::c_int,
    curr_value: *mut libc::itimerval,
) -> libc::c_int {
    // Safety: the buffer is the caller's, passed on unchanged.
    let Some(result) = (unsafe { genuine::getitimer(which, curr_value) }) else {
        return unsupported();
    };
    if let (0, Some(clock)) = (result, itimer_clock(which)) {
        // Safety: `curr_value` is the caller's, written only where it is non-null.
        unsafe { report_itimerval(Func::Getitimer, clock, curr_value) };
    }
    result
}

/// What `alarm` answers when the interval timer under it refuses the arm, which is what the
/// platform's libc answers then: the `-1` of the refused call on FreeBSD and macOS, and no alarm
/// pending in glibc and musl.
const ALARM_REFUSED: libc::c_uint = if cfg!(any(target_os = "freebsd", target_os = "macos")) {
    libc::c_uint::MAX
} else {
    0
};

/// Whole seconds of wall-clock alarm, which is the one `ITIMER_REAL` timer under another name, as
/// it is in libc.
///
/// Arming through the interval timer is what keeps the precision a fast clock needs: a fake second
/// under a ten-times clock is a tenth of a genuine one, which no whole count of genuine seconds
/// could name. The answer is the seconds the alarm it replaced still had, counted as
/// [`alarm_seconds`] says, and zero says there was no alarm at all. An arm the interval timer
/// refuses answers [`ALARM_REFUSED`].
#[inline]
pub(crate) fn alarm(seconds: libc::c_uint) -> libc::c_uint {
    let request = libc::itimerval {
        it_interval: Nanos::ZERO.to_timeval(),
        it_value: Nanos(i64::from(seconds).saturating_mul(Nanos::SECOND)).to_timeval(),
    };
    let mut previous = libc::itimerval {
        it_interval: Nanos::ZERO.to_timeval(),
        it_value: Nanos::ZERO.to_timeval(),
    };
    // Safety: both structs are our own live buffers.
    let result = unsafe {
        set_interval(
            Func::Alarm,
            libc::ITIMER_REAL,
            clock::REALTIME,
            &raw const request,
            &raw mut previous,
        )
    };
    if result != 0 {
        return ALARM_REFUSED;
    }
    let left = alarm_seconds(Nanos::from_timeval(&previous.it_value).0);
    libc::c_uint::try_from(left).unwrap_or(libc::c_uint::MAX)
}

/// The whole seconds an alarm with `left` nanoseconds to run reports, counted as the platform's
/// libc counts them: glibc rounds to the nearest second, as Linux's own `alarm` does, and musl,
/// FreeBSD and macOS round up. Each counts any time at all as at least a second, since zero says
/// there was no alarm.
const fn alarm_seconds(left: i64) -> i64 {
    let whole = left / Nanos::SECOND;
    let fraction = left % Nanos::SECOND;
    let up = if cfg!(all(target_os = "linux", target_env = "gnu")) {
        fraction >= Nanos::SECOND / 2 || (whole == 0 && fraction > 0)
    } else {
        fraction > 0
    };
    if up { whole.saturating_add(1) } else { whole }
}

/// Learns which clock the timer this creates will arm against, and reads no time.
///
/// # Safety
/// `sevp` must be null or valid for reads of a `sigevent`, and `timerid` valid for writes of a
/// `timer_t`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn timer_create(
    clock: libc::clockid_t,
    sevp: *mut libc::sigevent,
    timerid: *mut libc::timer_t,
) -> libc::c_int {
    // Safety: both pointers are the caller's, passed on unchanged.
    let Some(result) = (unsafe { genuine::timer_create(clock, sevp, timerid) }) else {
        return unsupported();
    };
    if result == 0 && !timerid.is_null() {
        // Safety: the genuine call succeeded, so it filled the caller's slot with the id it made.
        owner::remember_timer(unsafe { *timerid }, clock);
    }
    result
}

/// The genuine `itimerspec` a fake one becomes, or `None` when the arm passes through as the
/// program wrote it.
///
/// # Safety
/// `new_value` must be null or valid for reads of an `itimerspec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
unsafe fn armed_itimerspec(
    func: Func,
    clock: libc::clockid_t,
    new_value: *const libc::itimerspec,
    absolute: bool,
) -> Option<libc::itimerspec> {
    if new_value.is_null() {
        return None;
    }
    // Safety: `new_value` is non-null, so the caller's guarantee makes it valid for this read.
    let asked = unsafe { &*new_value };
    let expiry = expiry_of(&asked.it_value, absolute)?;
    let interval = duration_of(&asked.it_interval)?;
    let (expiry, interval) = armed(func, clock, expiry, interval, absolute)?;
    Some(libc::itimerspec {
        it_interval: interval.to_timespec(),
        it_value: expiry.to_timespec(),
    })
}

/// What an expiry's `timespec` names, or `None` when the pair is one the genuine call would refuse:
/// a duration for a relative arm, which is never negative, and an instant for an absolute one,
/// which sits before the epoch where the timer's clock has been set there.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn expiry_of(value: &libc::timespec, absolute: bool) -> Option<Nanos> {
    if absolute {
        wait::instant_of(value)
    } else {
        duration_of(value)
    }
}

/// The relative arm an absolute one becomes on a timer whose clock is unknown, or `None` when the
/// arm passes through as the program wrote it: it disarms the timer, it is relative, so that only
/// the timer's own family could say how to scale it, or nothing fakes the clock it is read on.
///
/// Of [`clocks::LIKELIEST`], the expiry is read on the one whose reading lies nearest it, as
/// [`wait::nearest`] has it, and armed as the time that clock has left to reach it, which the
/// kernel then counts down on the timer's own clock. So the arm comes due when that clock reaches
/// the expiry, and at once where it already has.
///
/// # Safety
/// `new_value` must be null or valid for reads of an `itimerspec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[cold]
unsafe fn armed_unrecorded(
    func: Func,
    new_value: *const libc::itimerspec,
    absolute: bool,
) -> Option<libc::itimerspec> {
    if !absolute || new_value.is_null() {
        return None;
    }
    // Safety: `new_value` is non-null, so the caller's guarantee makes it valid for this read.
    let asked = unsafe { &*new_value };
    let expiry = expiry_of(&asked.it_value, absolute)?;
    let interval = duration_of(&asked.it_interval)?;
    if expiry.0 == 0 {
        return None;
    }
    let (clock, reading) = wait::nearest(func, &clocks::LIKELIEST, expiry)?;
    let remaining = wait::remaining_until(expiry, reading.showing)?;
    let expiry = still_set(wait::genuine_remaining(
        func,
        clock,
        remaining,
        reading.faked,
    )?);
    let interval = genuine_interval(func, clock, interval)?;
    Some(libc::itimerspec {
        it_interval: interval.to_timespec(),
        it_value: expiry.to_timespec(),
    })
}

/// What an arm hands the kernel in place of the program's own, and with which flags, or `None`
/// when it passes through as the program wrote it. `clock` is `None` for a timer whose clock is
/// unknown, whose absolute arm goes in as a relative one; `absolute_flag` is the bit that says an
/// expiry is absolute.
///
/// # Safety
/// `new_value` must be null or valid for reads of an `itimerspec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
unsafe fn arm_request(
    func: Func,
    clock: Option<libc::clockid_t>,
    new_value: *const libc::itimerspec,
    flags: libc::c_int,
    absolute_flag: libc::c_int,
) -> Option<(libc::itimerspec, libc::c_int)> {
    let absolute = flags & absolute_flag != 0;
    match clock {
        // Safety: `new_value` is the caller's, under the same contract.
        Some(clock) => Some((
            unsafe { armed_itimerspec(func, clock, new_value, absolute) }?,
            flags,
        )),
        // Safety: as above.
        None => Some((
            unsafe { armed_unrecorded(func, new_value, absolute) }?,
            flags & !absolute_flag,
        )),
    }
}

/// Rewrites a `timespec` pair of remaining, as [`report_itimerval`] rewrites a `timeval` one.
///
/// # Safety
/// `value` must be null or valid for reads and writes of an `itimerspec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
unsafe fn report_itimerspec(func: Func, clock: libc::clockid_t, value: *mut libc::itimerspec) {
    if value.is_null() {
        return;
    }
    // Safety: `value` is non-null, so the caller's guarantee makes it valid for this access.
    let left = unsafe { &mut *value };
    if let Some(expiry) = remaining(func, clock, Nanos::from_timespec(&left.it_value)) {
        left.it_value = expiry.to_timespec();
    }
    if let Some(interval) = remaining(func, clock, Nanos::from_timespec(&left.it_interval)) {
        left.it_interval = interval.to_timespec();
    }
}

/// # Safety
/// `new_value` must be null or valid for reads of an `itimerspec`, and `old_value` null or valid
/// for reads and writes of one.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn timer_settime(
    timerid: libc::timer_t,
    flags: libc::c_int,
    new_value: *const libc::itimerspec,
    old_value: *mut libc::itimerspec,
) -> libc::c_int {
    let clock = owner::timer_clock(timerid);
    // Safety: `new_value` is the caller's, read only where it is non-null.
    let converted = unsafe {
        arm_request(
            Func::TimerSettime,
            clock,
            new_value,
            flags,
            libc::TIMER_ABSTIME,
        )
    };
    let (request, flags) = converted
        .as_ref()
        .map_or((new_value, flags), |(spec, flags)| {
            (ptr::from_ref(spec), *flags)
        });
    // Safety: the request is ours or the caller's, and the timer and `old_value` pass on unchanged.
    let Some(result) = (unsafe { genuine::timer_settime(timerid, flags, request, old_value) })
    else {
        return unsupported();
    };
    if let (0, Some(clock)) = (result, clock) {
        // Safety: `old_value` is the caller's, written only where it is non-null.
        unsafe { report_itimerspec(Func::TimerSettime, clock, old_value) };
    }
    result
}

/// # Safety
/// `curr_value` must be null or valid for reads and writes of an `itimerspec`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) unsafe fn timer_gettime(
    timerid: libc::timer_t,
    curr_value: *mut libc::itimerspec,
) -> libc::c_int {
    // Safety: the timer and the buffer are the caller's, passed on unchanged.
    let Some(result) = (unsafe { genuine::timer_gettime(timerid, curr_value) }) else {
        return unsupported();
    };
    if let (0, Some(clock)) = (result, owner::timer_clock(timerid)) {
        // Safety: `curr_value` is the caller's, written only where it is non-null.
        unsafe { report_itimerspec(Func::TimerGettime, clock, curr_value) };
    }
    result
}

/// Forgets which clock the timer was created on, before the id can go to another, and reads no
/// time.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
#[inline]
pub(crate) fn timer_delete(timerid: libc::timer_t) -> libc::c_int {
    owner::forget_timer(timerid);
    // Safety: the call takes the timer the program named, passed on unchanged.
    unsafe { genuine::timer_delete(timerid) }.unwrap_or_else(unsupported)
}

/// Learns which clock the timerfd this creates will arm against, and reads no time.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) fn timerfd_create(clock: libc::clockid_t, flags: libc::c_int) -> libc::c_int {
    // Safety: the call takes two plain values and touches no memory of the caller's.
    let Some(fd) = (unsafe { genuine::timerfd_create(clock, flags) }) else {
        return unsupported();
    };
    if fd >= 0 {
        owner::remember_timerfd(fd, clock);
    }
    fd
}

/// # Safety
/// `new_value` must be null or valid for reads of an `itimerspec`, and `old_value` null or valid
/// for reads and writes of one.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn timerfd_settime(
    fd: libc::c_int,
    flags: libc::c_int,
    new_value: *const libc::itimerspec,
    old_value: *mut libc::itimerspec,
) -> libc::c_int {
    let clock = owner::timerfd_clock(fd);
    // Safety: `new_value` is the caller's, read only where it is non-null.
    let converted = unsafe {
        arm_request(
            Func::TimerfdSettime,
            clock,
            new_value,
            flags,
            libc::TFD_TIMER_ABSTIME,
        )
    };
    let (request, flags) = converted
        .as_ref()
        .map_or((new_value, flags), |(spec, flags)| {
            (ptr::from_ref(spec), *flags)
        });
    // Safety: the request is ours or the caller's, and `old_value` passes on unchanged.
    let Some(result) = (unsafe { genuine::timerfd_settime(fd, flags, request, old_value) }) else {
        return unsupported();
    };
    if let (0, Some(clock)) = (result, clock) {
        // Safety: `old_value` is the caller's, written only where it is non-null.
        unsafe { report_itimerspec(Func::TimerfdSettime, clock, old_value) };
    }
    result
}

/// # Safety
/// `curr_value` must be null or valid for reads and writes of an `itimerspec`.
#[cfg(target_os = "linux")]
#[inline]
pub(crate) unsafe fn timerfd_gettime(
    fd: libc::c_int,
    curr_value: *mut libc::itimerspec,
) -> libc::c_int {
    // Safety: the buffer is the caller's, passed on unchanged.
    let Some(result) = (unsafe { genuine::timerfd_gettime(fd, curr_value) }) else {
        return unsupported();
    };
    if let (0, Some(clock)) = (result, owner::timerfd_clock(fd)) {
        // Safety: `curr_value` is the caller's, written only where it is non-null.
        unsafe { report_itimerspec(Func::TimerfdGettime, clock, curr_value) };
    }
    result
}

#[cfg(test)]
mod tests {
    use common::time::Rate;

    use super::*;
    use crate::wait::NANOS_PER_MICRO;

    fn timeval(sec: crate::TimeT, usec: crate::SusecondsT) -> libc::timeval {
        libc::timeval {
            tv_sec: sec,
            tv_usec: usec,
        }
    }

    #[test]
    fn an_interval_timer_follows_realtime_and_the_two_cpu_timers_follow_cpu() {
        assert_eq!(itimer_clock(libc::ITIMER_REAL), Some(clock::REALTIME));
        assert_eq!(
            itimer_clock(libc::ITIMER_VIRTUAL),
            Some(clock::PROCESS_CPUTIME)
        );
        assert_eq!(
            itimer_clock(libc::ITIMER_PROF),
            Some(clock::PROCESS_CPUTIME)
        );
        // A timer the kernel has no such id for is left for the genuine call to refuse.
        for which in [-1, 3, 4_242] {
            assert_eq!(itimer_clock(which), None, "{which}");
        }
    }

    #[test]
    fn the_pairs_a_genuine_call_would_refuse_name_no_interval() {
        assert_eq!(
            interval_of(&timeval(1, 500)),
            Some(Nanos(Nanos::SECOND + 500_000))
        );
        assert_eq!(interval_of(&timeval(0, 0)), Some(Nanos::ZERO));
        assert_eq!(interval_of(&timeval(-1, 0)), None);
        assert_eq!(interval_of(&timeval(0, MICROS_PER_SECOND)), None);
        assert_eq!(interval_of(&timeval(0, -1)), None);
    }

    #[test]
    fn a_disarm_is_its_own_conversion() {
        // No session is installed in this process, so an arm that got as far as the keeper would
        // answer `None` too. What this pins is that a zero expiry never gets that far: the answer
        // is the same whatever the rate, so nothing can turn a disarm into an arm.
        assert_eq!(
            armed(
                Func::Setitimer,
                clock::REALTIME,
                Nanos::ZERO,
                Nanos(Nanos::SECOND),
                false
            ),
            None
        );
    }

    #[test]
    fn an_alarm_reports_its_seconds_left_as_libc_counts_them() {
        let glibc = cfg!(all(target_os = "linux", target_env = "gnu"));
        assert_eq!(alarm_seconds(0), 0);
        // Any time at all is a second, since zero says there was no alarm.
        assert_eq!(alarm_seconds(1), 1);
        assert_eq!(alarm_seconds(Nanos::SECOND), 1);
        assert_eq!(alarm_seconds(Nanos::SECOND + 1), if glibc { 1 } else { 2 });
        assert_eq!(alarm_seconds(3 * Nanos::SECOND / 2), 2);
        assert_eq!(
            alarm_seconds(3 * Nanos::SECOND / 2 - 1),
            if glibc { 1 } else { 2 }
        );
        assert_eq!(alarm_seconds(i64::MAX), i64::MAX / Nanos::SECOND + 1);
    }

    #[test]
    fn a_timer_with_nothing_left_reports_nothing_left() {
        assert_eq!(
            remaining(Func::Getitimer, clock::REALTIME, Nanos::ZERO),
            None
        );
    }

    /// What a timer field reads as once it has been through a `timeval`.
    fn through_timeval(field: Nanos) -> Nanos {
        Nanos::from_timeval(&timeval_of(field))
    }

    #[test]
    fn a_field_the_program_set_converts_to_at_least_a_nanosecond() {
        assert_eq!(still_set(Nanos::ZERO), Nanos(1));
        assert_eq!(still_set(Nanos(-5)), Nanos(1));
        assert_eq!(still_set(Nanos(7)), Nanos(7));
        assert_eq!(still_set(Nanos(i64::MAX)), Nanos(i64::MAX));
    }

    #[test]
    fn a_timeval_field_rounds_up_to_the_microsecond() {
        assert_eq!(through_timeval(Nanos::ZERO), Nanos::ZERO);
        assert_eq!(through_timeval(Nanos(1)), Nanos(NANOS_PER_MICRO));
        assert_eq!(through_timeval(Nanos(999)), Nanos(NANOS_PER_MICRO));
        assert_eq!(
            through_timeval(Nanos(NANOS_PER_MICRO)),
            Nanos(NANOS_PER_MICRO)
        );
        assert_eq!(
            through_timeval(Nanos(NANOS_PER_MICRO + 1)),
            Nanos(2 * NANOS_PER_MICRO)
        );
        assert_eq!(
            through_timeval(Nanos(Nanos::SECOND - 1)),
            Nanos(Nanos::SECOND)
        );
        // A frozen family's longest duration stays the longest a `timeval` holds.
        assert_eq!(timeval_of(Nanos(i64::MAX)).tv_sec, i64::MAX / Nanos::SECOND);
    }

    #[test]
    fn a_short_arm_on_a_fast_clock_stays_armed() {
        let twice = Rate::from_f64(2.0).unwrap();
        let thousand = Rate::from_f64(1_000.0).unwrap();

        // A nanosecond of `timespec` at twice the speed is half a genuine one.
        assert_eq!(still_set(Nanos(twice.unscale(1))), Nanos(1));
        // A microsecond of `timeval` at twice the speed, and anything under a millisecond at a
        // thousand times, is under a genuine microsecond.
        assert_eq!(
            through_timeval(still_set(Nanos(twice.unscale(NANOS_PER_MICRO)))),
            Nanos(NANOS_PER_MICRO)
        );
        assert_eq!(
            through_timeval(still_set(Nanos(thousand.unscale(999 * NANOS_PER_MICRO)))),
            Nanos(NANOS_PER_MICRO)
        );
        // Nothing asked of either is still nothing.
        assert_eq!(through_timeval(Nanos(twice.unscale(0))), Nanos::ZERO);
    }

    #[test]
    fn a_short_remaining_on_a_slow_clock_reads_as_armed() {
        // Three genuine microseconds at 0.3 are under one fake microsecond.
        let slow = Rate::from_f64(0.3).unwrap();
        assert_eq!(
            through_timeval(Nanos(slow.scale(3 * NANOS_PER_MICRO))),
            Nanos(NANOS_PER_MICRO)
        );
    }

    #[test]
    fn a_frozen_field_arms_for_the_longest_the_kernel_takes() {
        // XNU's limit and FreeBSD's, each taken with nothing past the whole seconds.
        for most in [100_000_000, crate::TimeT::from(i32::MAX) / 2] {
            let field = timeval_of(within(Some(most), still_set(Nanos(i64::MAX))));
            assert_eq!((field.tv_sec, field.tv_usec), (most, 0));
            assert!(takes(Some(most), field.tv_sec));
        }
        // Where the kernel takes any field, the longest duration there is goes in as it is.
        let field = timeval_of(within(None, Nanos(i64::MAX)));
        assert_eq!(field.tv_sec, i64::MAX / Nanos::SECOND);
    }
}
