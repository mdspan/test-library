//! Timers: the bodies behind the timer symbols each platform arm exports.
//!
//! A timer converts once, when it is armed, by the rules [`crate::wait`] converts by. Its family
//! is that of the clock the kernel counts it on: Realtime for `ITIMER_REAL` and `alarm`, Cpu for
//! `ITIMER_VIRTUAL` and `ITIMER_PROF`, and the clock the timer was created on, which `owner`
//! records, for `timer_settime` and `timerfd_settime`.
//!
//! A query, and the `old_value` an arm fills in, converts the kernel's genuine remaining time to
//! fake time.
//!
//! Zero is never scaled: a zero expiry disarms a timer and a zero interval stops it repeating. A
//! nonzero field never becomes zero: an arm converts to at least a nanosecond, and a `timeval`
//! field rounds up to the microsecond, in both directions. A field converted past the kernel's
//! limit is armed as the limit, by the rule [`wait::Longest`] gives.

// macOS has neither POSIX timers nor a timerfd.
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
const fn itimer_clock(which: libc::c_int) -> Option<libc::clockid_t> {
    match which {
        libc::ITIMER_REAL => Some(clock::REALTIME),
        libc::ITIMER_VIRTUAL | libc::ITIMER_PROF => Some(clock::PROCESS_CPUTIME),
        _ => None,
    }
}

/// The genuine `(expiry, interval)` a fake pair becomes, or `None` when the arm passes through
/// unchanged: it sets nothing, or nothing fakes this clock.
///
/// Each field the program set stays nonzero. A disarm keeps its zero expiry and still has its
/// interval converted: the kernel keeps the interval of a disarmed timerfd and of a disarmed
/// interval timer that counts consumption, and a query converts it back.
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

/// The genuine interval a fake one becomes: zero for zero, otherwise at least a nanosecond.
#[inline]
fn genuine_interval(func: Func, clock: libc::clockid_t, interval: Nanos) -> Option<Nanos> {
    if interval.0 == 0 {
        return Some(Nanos::ZERO);
    }
    Some(still_set(wait::genuine_duration(func, clock, interval)?))
}

/// A converted field of an arm, raised to at least a nanosecond: a zero field would disarm the
/// timer or stop it repeating.
const fn still_set(genuine: Nanos) -> Nanos {
    if genuine.0 < 1 { Nanos(1) } else { genuine }
}

/// A timer field as a `timeval`, rounded up to the microsecond, so an arm never fires early and a
/// nonzero field never becomes zero.
fn timeval_of(field: Nanos) -> libc::timeval {
    up_to_micros(field).to_timeval()
}

/// The fake duration a timer's genuine remaining time becomes, or `None` when it stays unchanged:
/// it is zero, the process has no session, or the family table excludes the clock and no hook
/// took it.
///
/// The hook converts first, and the keeper converts what the hook declines.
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

/// The most seconds the kernel accepts in either field of an interval timer: XNU's `itimerfix`
/// rejects more than 10^8, and FreeBSD's `kern_setitimer` more than `INT32_MAX / 2`.
const ITIMER_LONGEST: Longest = if cfg!(target_os = "macos") {
    Some(100_000_000)
} else if cfg!(target_os = "freebsd") {
    Some(i32::MAX as crate::TimeT / 2)
} else {
    None
};

/// The longest expiry an interval timer that counts consumption is armed for on Linux.
///
/// The kernel adds a tick and the consumption so far to the expiry, and a query reads what is
/// left as a signed count, so an expiry within a tick of `i64::MAX` reads back below zero.
#[cfg(target_os = "linux")]
const CONSUMPTION_EXPIRY_LONGEST: Nanos = Nanos(i64::MAX - Nanos::SECOND);

/// The duration a `timeval` field names, or `None` when the genuine call would reject it.
fn interval_of(tv: &libc::timeval) -> Option<Nanos> {
    (tv.tv_sec >= 0
        && (0..MICROS_PER_SECOND).contains(&tv.tv_usec)
        && takes(ITIMER_LONGEST, tv.tv_sec))
    .then(|| Nanos::from_timeval(tv))
}

/// The genuine `itimerval` a fake one becomes, or `None` when the arm passes through unchanged.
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

/// Rewrites the genuine remaining time the kernel filled in as the fake remaining time.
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

/// Arms one interval timer: converts, makes the genuine call, and reports the remaining time of
/// the arm it replaced.
///
/// `func` is the name the program called, `alarm` or `setitimer`, which is what a hook receives.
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

/// What `alarm` returns when the interval timer rejects the arm, matching the platform's libc:
/// the `-1` of the failed call on FreeBSD and macOS, and 0, no alarm pending, in glibc and musl.
const ALARM_REFUSED: libc::c_uint = if cfg!(any(target_os = "freebsd", target_os = "macos")) {
    libc::c_uint::MAX
} else {
    0
};

/// Whole seconds of wall-clock alarm, armed as the `ITIMER_REAL` timer, as libc arms it, so a
/// converted duration keeps its fraction of a second.
///
/// Returns the seconds the replaced alarm had left, counted by [`alarm_seconds`], zero when there
/// was none, or [`ALARM_REFUSED`] when the interval timer rejects the arm.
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
/// libc counts them: glibc rounds to the nearest second, and musl, FreeBSD and macOS round up.
///
/// Any nonzero time counts as at least a second, since zero means there was no alarm.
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

/// The genuine `itimerspec` a fake one becomes, or `None` when the arm passes through unchanged.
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

/// What an expiry's `timespec` names, or `None` when the genuine call would reject it: a duration
/// for a relative arm, and an instant for an absolute arm, which may lie before the epoch.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn expiry_of(value: &libc::timespec, absolute: bool) -> Option<Nanos> {
    if absolute {
        wait::instant_of(value)
    } else {
        duration_of(value)
    }
}

/// The relative arm an absolute arm becomes on a timer whose clock is unknown, or `None` when the
/// arm passes through unchanged: a disarm, a relative arm, or a clock nothing fakes.
///
/// The expiry is read on the clock of [`clocks::LIKELIEST`] that [`wait::nearest`] picks, and
/// armed as the time that clock has left to reach it, which the kernel counts down on the timer's
/// own clock.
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

/// The `itimerspec` and flags to arm with, or `None` when the arm passes through unchanged.
///
/// `clock` is `None` for a timer whose clock is unknown, whose absolute arm is passed as a
/// relative arm. `absolute_flag` is the bit that marks an expiry absolute.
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
        // No session is installed in this process, so the interval's conversion answers `None`.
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
