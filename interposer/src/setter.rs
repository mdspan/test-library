//! Setting the time from inside a target.
//!
//! A program that sets the clock becomes a writer for that one call: it runs a one-operation
//! transaction on the Realtime family, the way a controller would, with every maskable signal
//! blocked across the write section. The call succeeds only where the kernel would have let this
//! process set the clock genuinely, so a program that probes for privilege sees exactly what it
//! would have seen without us.
//!
//! Setters are the one group that never falls through to the genuine function. Once there is a
//! session, the hook answers the call or declines it, and a declined setter goes to the keeper:
//! the affine keeper runs the set, and the null keeper answers as an unprivileged process would
//! see. A process with no session has nothing of ours to move, so there the genuine function is
//! the whole of the answer. So is it for a `clock_settime` of a clock the family table leaves on
//! genuine time, once the hook has declined it, as it is for every read of that clock.
//!
//! A refusal is the one the kernel would have made. A call can fail several of the kernel's checks
//! at once, a malformed value from a process without privilege for one, and each platform makes
//! them in its own order, so the errno is that of the first failure in [`platform::SET_ORDER`].

use common::hook::{Func, Status};
use common::platform::{self, SetCheck, clock};
use common::session::clock_now;
use common::session::layout::{Header, Keeper};
use common::time::{Family, Nanos};
use controller::Transaction;

use crate::state;

/// Microseconds in a second, the unit `settimeofday` and `adjtime` count their fractions in.
const MICROS_PER_SECOND: i64 = 1_000_000;

/// The first whole second a `timespec` may not name: past it the nanoseconds it stands for leave
/// the range an instant holds.
const SECONDS_CEILING: i64 = i64::MAX / Nanos::SECOND;

/// Why a setter was refused, under the `errno` the kernel would have refused it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// A pointer the call could not read.
    Fault,
    /// A clock that cannot be set, or a field outside what it may hold.
    Invalid,
    /// A process the kernel would not have let set the clock.
    Denied,
}

impl Refused {
    /// The `errno` the program sees.
    const fn errno(self) -> libc::c_int {
        match self {
            Self::Fault => libc::EFAULT,
            Self::Invalid => libc::EINVAL,
            Self::Denied => libc::EPERM,
        }
    }
}

impl From<controller::Error> for Refused {
    /// The `errno` a refused transaction reports to the program.
    ///
    /// A value the family will not take is the kernel's `EINVAL`. Anything else is a refusal this
    /// process could do nothing about, which is what an unprivileged one sees.
    fn from(error: controller::Error) -> Self {
        match error {
            controller::Error::BadArgument(_) | controller::Error::WouldGoBackwards(_) => {
                Self::Invalid
            }
            _ => Self::Denied,
        }
    }
}

impl From<SetCheck> for Refused {
    /// The `errno` a failed check of the kernel's reports.
    fn from(check: SetCheck) -> Self {
        match check {
            SetCheck::Clock | SetCheck::Value => Self::Invalid,
            SetCheck::Pointer => Self::Fault,
            SetCheck::Privilege => Self::Denied,
        }
    }
}

/// What a set carries for the kernel to check, beside the clock it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carried {
    /// A value the call may carry.
    Good,
    /// No value at all: a null pointer.
    Nothing,
    /// A value outside what the call may carry.
    Malformed,
}

/// The refusal a kernel that checks in `order` makes of a call failing the checks `fails` names:
/// the first of them, or `None` when the call fails none.
fn first_refusal(order: &[SetCheck], fails: impl Fn(SetCheck) -> bool) -> Option<Refused> {
    order
        .iter()
        .copied()
        .find(|&check| fails(check))
        .map(Refused::from)
}

/// The refusal this platform's kernel makes of a set of `clock` carrying `carried`, by this
/// process under this session, or `None` when it would let the set through.
fn refusal(header: &Header, clock: libc::clockid_t, carried: Carried) -> Option<Refused> {
    first_refusal(&platform::SET_ORDER, |check| match check {
        SetCheck::Clock => !platform::settable(clock),
        SetCheck::Pointer => carried == Carried::Nothing,
        SetCheck::Privilege => permitted(header).is_err(),
        SetCheck::Value => carried == Carried::Malformed,
    })
}

/// libc's convention for a setter: 0, or -1 with `errno` set to what refused it.
fn report(outcome: Result<(), Refused>) -> libc::c_int {
    match outcome {
        Ok(()) => 0,
        Err(why) => {
            platform::set_errno(why.errno());
            -1
        }
    }
}

/// What one setter asks of the family.
#[derive(Debug, Clone, Copy)]
enum Motion {
    /// Make the family show this value now, which is what `settimeofday` and `clock_settime` ask.
    To(Nanos),
    /// Move the family by this duration, applied at once rather than slewed, which is what
    /// `adjtime` asks.
    By(Nanos),
}

/// # Safety
/// `tv` must be null or valid for reads of a `timeval`, and `tz` null or valid for reads of a
/// `timezone`.
pub(crate) unsafe fn settimeofday(
    tv: *const libc::timeval,
    tz: *const libc::c_void,
) -> libc::c_int {
    if tv.is_null() && platform::SETTIMEOFDAY_NULL_ANSWERS {
        // libc's own answer, made before anything else, with a session or without.
        return 0;
    }
    if !tv.is_null() && !tz.is_null() && platform::settimeofday_takes_one() {
        // libc's own refusal, made before it asks the kernel anything, so it comes first whatever
        // else is wrong with the call and whether or not there is a session.
        return report(Err(Refused::Invalid));
    }
    let Some(header) = state::session() else {
        // Safety: both pointers are the caller's, passed on unchanged.
        return unsafe { platform::genuine_settimeofday(tv, tz) };
    };
    if tv.is_null() {
        // Nothing to move. The kernel makes this the privilege check and no more, whether the call
        // is a bare probe for privilege or a set of the obsolete timezone, which is a field we
        // already answer as zero wherever the program can read it.
        return report(permitted(header));
    }
    // Safety: `tv` is non-null, so the caller's guarantee makes it valid for this read.
    let Some(at) = instant_of(unsafe { &*tv }) else {
        let why = refusal(header, clock::REALTIME, Carried::Malformed);
        return report(Err(why.unwrap_or(Refused::Invalid)));
    };
    report(set(
        header,
        Func::Settimeofday,
        clock::REALTIME,
        Motion::To(at),
    ))
}

/// # Safety
/// `tp` must be null or valid for reads of a `timespec`.
pub(crate) unsafe fn clock_settime(
    clock: libc::clockid_t,
    tp: *const libc::timespec,
) -> libc::c_int {
    let Some(header) = state::session() else {
        // Safety: `tp` is the caller's, passed on unchanged.
        return unsafe { platform::genuine_clock_settime(clock, tp) };
    };
    if clock::family_of(clock).is_none() {
        // Safety: `tp` is the caller's, passed on unchanged.
        return unsafe { passed_through(clock, tp) };
    }
    if tp.is_null() {
        let why = refusal(header, clock, Carried::Nothing);
        return report(Err(why.unwrap_or(Refused::Fault)));
    }
    // Safety: `tp` is non-null, so the caller's guarantee makes it valid for this read.
    let ts = unsafe { &*tp };
    let Some(at) = settable(ts.tv_sec, ts.tv_nsec) else {
        let why = refusal(header, clock, Carried::Malformed);
        return report(Err(why.unwrap_or(Refused::Invalid)));
    };
    report(set(header, Func::ClockSettime, clock, Motion::To(at)))
}

/// A set of a clock the family table leaves on genuine time: a dynamic clock, another process's
/// CPU clock, or an id no family holds. The hook sees it first, as it sees a read of that clock,
/// and the genuine function answers whatever the hook declines, privilege and refusals included.
///
/// # Safety
/// `tp` must be null or valid for reads of a `timespec`.
unsafe fn passed_through(clock: libc::clockid_t, tp: *const libc::timespec) -> libc::c_int {
    if let Some(hook) = state::hook()
        && !tp.is_null()
    {
        // Safety: `tp` is non-null, so the caller's guarantee makes it valid for this read.
        let ts = unsafe { &*tp };
        // A pair the kernel would refuse names no instant to hand the hook, and goes on to hear
        // the refusal.
        if let Some(at) = whole(ts.tv_sec, ts.tv_nsec)
            && hook.set(Func::ClockSettime, clock, at) == Status::Handled
        {
            return 0;
        }
    }
    // Safety: `tp` is the caller's, passed on unchanged.
    unsafe { platform::genuine_clock_settime(clock, tp) }
}

/// # Safety
/// `delta` must be null or valid for reads of a `timeval`, and `olddelta` null or valid for writes
/// of one.
pub(crate) unsafe fn adjtime(
    delta: *const libc::timeval,
    olddelta: *mut libc::timeval,
) -> libc::c_int {
    let Some(header) = state::session() else {
        // Safety: both pointers are the caller's, passed on unchanged.
        return unsafe { platform::genuine_adjtime(delta, olddelta) };
    };
    let outcome = if delta.is_null() {
        if platform::ADJTIME_NULL_ASKS {
            // A question rather than a set, which needs no privilege: an adjustment here lands at
            // once rather than slewed, so there is never one still under way to report.
            Ok(())
        } else {
            let why = refusal(header, clock::REALTIME, Carried::Nothing);
            Err(why.unwrap_or(Refused::Fault))
        }
    } else {
        // Safety: `delta` is non-null, so the caller's guarantee makes it valid for this read.
        duration_of(unsafe { &*delta }).map_or_else(
            || {
                let why = refusal(header, clock::REALTIME, Carried::Malformed);
                Err(why.unwrap_or(Refused::Invalid))
            },
            |by| set(header, Func::Adjtime, clock::REALTIME, Motion::By(by)),
        )
    };
    if outcome.is_ok() && !olddelta.is_null() {
        // Safety: `olddelta` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe {
            *olddelta = libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            };
        }
    }
    report(outcome)
}

/// One setter, from the arguments the program gave to the answer it sees.
///
/// The hook goes first and answers or declines. A declined setter goes to the keeper and never to
/// the genuine function: the affine keeper runs the transaction where the kernel would have let
/// this process set the clock, and refuses it the way the kernel would otherwise.
fn set(header: &Header, func: Func, clock: libc::clockid_t, motion: Motion) -> Result<(), Refused> {
    if let Some(hook) = state::hook() {
        // The hook wants the instant the program asked for, which a move by a duration names only
        // together with what the family shows now.
        let asked = match motion {
            Motion::To(at) => at,
            Motion::By(by) => showing(header, clock).saturating_add(by),
        };
        if hook.set(func, clock, asked) == Status::Handled {
            // The hook took the set into its own state, so the program sees success and nothing of
            // the keeper's moved.
            return Ok(());
        }
    }
    if let Some(why) = refusal(header, clock, Carried::Good) {
        return Err(why);
    }
    transact(header, motion)
}

/// Whether this process may set the clock at all, which is the whole answer for a setter with
/// nothing to move.
///
/// A session that fakes nothing may not move the machine's own clock either, so it answers as an
/// unprivileged process would see whatever this process actually holds.
fn permitted(header: &Header) -> Result<(), Refused> {
    if Keeper::from_tag(header.keeper) != Some(Keeper::Affine) {
        return Err(Refused::Denied);
    }
    if platform::may_set_the_clock() {
        Ok(())
    } else {
        Err(Refused::Denied)
    }
}

/// **W1** through **W12**: one transaction of one operation on the Realtime family, the same write
/// section a controller's commit runs.
///
/// With cancellation held off from the first step to the last, so the set stays what it is for
/// the kernel: no cancellation point.
#[expect(
    clippy::significant_drop_tightening,
    reason = "a transaction is consumed by `commit`, which is where its lock is released; the lint \
              does not see through a method taking `self` and suggests a drop that would not \
              compile"
)]
fn transact(header: &Header, motion: Motion) -> Result<(), Refused> {
    let _uncancelled = Uncancelled::enter();
    // Installing a session names its lock file in the same breath, so a session word without one
    // is a state nothing can leave behind.
    let lock_file = state::lock_file().ok_or(Refused::Denied)?;
    let mut transaction = Transaction::begin(header, lock_file)?;
    match motion {
        Motion::To(at) => transaction.set_time(Family::Realtime, at),
        Motion::By(by) => transaction.shift(Family::Realtime, by),
    }?;
    transaction.commit()?;
    Ok(())
}

/// This thread with cancellation held off, and as it was again once this is dropped.
///
/// A transaction opens the lock file, waits for the write lock and closes the descriptor through
/// libc, and each of those calls is a cancellation point. A thread with a cancellation pending
/// that sets the clock under this finishes the set, and is cancelled at the next cancellation
/// point the program itself reaches.
struct Uncancelled {
    /// The state the thread had, or `None` where libc would not change it.
    before: Option<libc::c_int>,
}

impl Uncancelled {
    fn enter() -> Self {
        let mut before = 0;
        // Safety: `before` is a live `int`, which is all the call writes.
        let held = unsafe { pthread_setcancelstate(CANCEL_DISABLE, &raw mut before) } == 0;
        Self {
            before: held.then_some(before),
        }
    }
}

impl Drop for Uncancelled {
    fn drop(&mut self) {
        if let Some(before) = self.before {
            let mut held = 0;
            // Safety: `held` is a live `int`, which is all the call writes.
            unsafe { pthread_setcancelstate(before, &raw mut held) };
        }
    }
}

unsafe extern "C" {
    /// Sets whether the calling thread acts on a cancellation, and answers what it was set to.
    /// Every libc here has it, and the crate libc is bound through declares it for none of them.
    fn pthread_setcancelstate(state: libc::c_int, oldstate: *mut libc::c_int) -> libc::c_int;
}

/// `PTHREAD_CANCEL_DISABLE`, which libSystem numbers 0 and glibc, musl and FreeBSD's libc 1.
const CANCEL_DISABLE: libc::c_int = if cfg!(target_os = "macos") { 0 } else { 1 };

/// The microseconds a `timeval`'s field holds, in whatever width the platform gives it:
/// `suseconds_t` is 64 bits on Linux and FreeBSD and 32 on macOS.
fn micros_of<T: Into<i64>>(micros: T) -> i64 {
    micros.into()
}

/// What the program would read from `clock` now: the session's value where it fakes it, and the
/// genuine reading where it does not.
fn showing(header: &Header, clock: libc::clockid_t) -> Nanos {
    clock_now(header, clock)
        .or_else(|| platform::genuine_nanos(clock))
        .unwrap_or(Nanos::ZERO)
}

/// The instant a `timeval` names, or `None` when the kernel would refuse the fields.
fn instant_of(tv: &libc::timeval) -> Option<Nanos> {
    let micros = micros_of(tv.tv_usec);
    if !(0..MICROS_PER_SECOND).contains(&micros) {
        return None;
    }
    settable(tv.tv_sec, micros.saturating_mul(1_000))
}

/// The duration a `timeval` names as a signed delta, or `None` when the platform's own `adjtime`
/// would refuse it: whatever [`platform::adjtime_micros`] makes of it.
fn duration_of(delta: &libc::timeval) -> Option<Nanos> {
    platform::adjtime_micros(delta).map(|micros| Nanos(micros.saturating_mul(1_000)))
}

/// The instant a set of the wall clock names with `seconds` and `nanos`, or `None` when the kernel
/// would refuse the pair: one [`whole`] refuses, or a second at or past the last the platform lets
/// the wall clock be set to.
fn settable(seconds: crate::TimeT, nanos: i64) -> Option<Nanos> {
    whole(seconds, nanos).filter(|_| seconds < platform::SET_SECONDS_CEILING)
}

/// The instant `seconds` and `nanos` name together, or `None` when the kernel would refuse the
/// pair: a date before 1970, a fraction that is not inside a second, or a value past the range an
/// instant holds.
fn whole(seconds: crate::TimeT, nanos: i64) -> Option<Nanos> {
    if !(0..Nanos::SECOND).contains(&nanos) || !(0..SECONDS_CEILING).contains(&seconds) {
        return None;
    }
    Some(Nanos(
        seconds.saturating_mul(Nanos::SECOND).saturating_add(nanos),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timeval(seconds: i64, micros: i64) -> libc::timeval {
        libc::timeval {
            tv_sec: seconds,
            // `suseconds_t` is 32 bits on macOS, and every value tested here fits it.
            tv_usec: crate::SusecondsT::try_from(micros).unwrap_or_default(),
        }
    }

    #[test]
    fn a_timeval_names_the_instant_its_two_fields_add_up_to() {
        assert_eq!(
            instant_of(&timeval(1_700_000_000, 123_456)),
            Some(Nanos(1_700_000_000_123_456_000))
        );
        assert_eq!(instant_of(&timeval(0, 0)), Some(Nanos::ZERO));
    }

    #[test]
    fn the_fields_the_kernel_refuses_name_no_instant() {
        // A fraction that is not inside a second, in either direction.
        assert_eq!(instant_of(&timeval(1, 1_000_000)), None);
        assert_eq!(instant_of(&timeval(1, -1)), None);
        // A date before 1970, and one past the range an instant holds.
        assert_eq!(instant_of(&timeval(-1, 0)), None);
        assert_eq!(instant_of(&timeval(SECONDS_CEILING, 0)), None);
        // And the widest pair it does name, which is the last instant short of the ceiling.
        assert_eq!(
            whole(SECONDS_CEILING - 1, Nanos::SECOND - 1),
            Some(Nanos(
                (SECONDS_CEILING - 1) * Nanos::SECOND + Nanos::SECOND - 1
            ))
        );
    }

    #[test]
    fn the_wall_clock_is_set_no_further_than_the_platform_sets_it() {
        let ceiling = platform::SET_SECONDS_CEILING;
        assert!(ceiling <= SECONDS_CEILING);
        // The last second short of the bound, to its last microsecond and nanosecond.
        assert_eq!(
            instant_of(&timeval(ceiling - 1, MICROS_PER_SECOND - 1)),
            Some(Nanos(
                (ceiling - 1) * Nanos::SECOND + (MICROS_PER_SECOND - 1) * 1_000
            ))
        );
        assert_eq!(
            settable(ceiling - 1, Nanos::SECOND - 1),
            Some(Nanos((ceiling - 1) * Nanos::SECOND + Nanos::SECOND - 1))
        );
        // And the bound itself, by either call that sets the wall clock.
        assert_eq!(instant_of(&timeval(ceiling, 0)), None);
        assert_eq!(settable(ceiling, 0), None);
    }

    /// Linux keeps thirty years between the wall clock and the end of its own count, so a set
    /// stops at 2232, which a clock no family holds is not held to.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_refuses_a_set_of_the_wall_clock_from_2232_on() {
        const BOUND: i64 = 8_277_292_036;
        assert_eq!(platform::SET_SECONDS_CEILING, BOUND);
        assert_eq!(settable(BOUND, 0), None);
        assert_eq!(whole(BOUND, 0), Some(Nanos(BOUND * Nanos::SECOND)));
    }

    #[test]
    fn a_delta_may_be_negative_where_an_instant_may_not() {
        assert_eq!(
            duration_of(&timeval(-2, -500_000)),
            Some(Nanos(-2_500_000_000))
        );
        assert_eq!(
            duration_of(&timeval(600, 0)),
            Some(Nanos(600 * Nanos::SECOND))
        );
        // A fraction wider than a second adds to the seconds rather than failing, which is what
        // libc makes of it.
        assert_eq!(
            duration_of(&timeval(1, 2_500_000)),
            Some(Nanos(3_500_000_000))
        );
    }

    /// The bounds libc's own `adjtime` keeps: glibc's two seconds short of an `int` of
    /// microseconds either way, once the seconds carried out of the microseconds are in.
    #[cfg(all(target_os = "linux", not(target_env = "musl")))]
    #[test]
    fn a_delta_past_what_glibc_folds_into_an_int_is_refused() {
        assert_eq!(
            duration_of(&timeval(2_145, 0)),
            Some(Nanos(2_145 * Nanos::SECOND))
        );
        assert_eq!(duration_of(&timeval(2_146, 0)), None);
        assert_eq!(
            duration_of(&timeval(2_144, 1_000_000)),
            Some(Nanos(2_145 * Nanos::SECOND))
        );
        assert_eq!(duration_of(&timeval(2_145, 1_000_000)), None);
        assert_eq!(duration_of(&timeval(-2_146, 0)), None);
    }

    /// musl's: the two fields as written, more than 1000 seconds or a billion microseconds
    /// refused, and nothing below.
    #[cfg(all(target_os = "linux", target_env = "musl"))]
    #[test]
    fn a_delta_past_what_musl_measures_is_refused() {
        assert_eq!(
            duration_of(&timeval(1_000, 0)),
            Some(Nanos(1_000 * Nanos::SECOND))
        );
        assert_eq!(duration_of(&timeval(1_001, 0)), None);
        assert_eq!(duration_of(&timeval(0, 1_000_000_001)), None);
        assert_eq!(
            duration_of(&timeval(-3_000, 0)),
            Some(Nanos(-3_000 * Nanos::SECOND))
        );
    }

    #[test]
    fn each_refusal_carries_the_errno_the_kernel_would_have_used() {
        assert_eq!(Refused::Fault.errno(), libc::EFAULT);
        assert_eq!(Refused::Invalid.errno(), libc::EINVAL);
        assert_eq!(Refused::Denied.errno(), libc::EPERM);
        assert_eq!(report(Ok(())), 0);
        assert_eq!(report(Err(Refused::Denied)), -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM)
        );
    }

    #[test]
    fn a_call_failing_several_checks_is_refused_for_the_first_the_kernel_makes() {
        use SetCheck::{Clock, Pointer, Privilege, Value};

        // The orders Linux, macOS and FreeBSD check in.
        let linux = [Clock, Pointer, Value, Privilege];
        let macos = [Clock, Privilege, Pointer, Value];
        let freebsd = [Pointer, Privilege, Clock, Value];

        // A malformed value from a process without privilege: the value is looked at first on
        // Linux, and privilege on the other two.
        let malformed = |check| matches!(check, Privilege | Value);
        assert_eq!(first_refusal(&linux, malformed), Some(Refused::Invalid));
        assert_eq!(first_refusal(&macos, malformed), Some(Refused::Denied));
        assert_eq!(first_refusal(&freebsd, malformed), Some(Refused::Denied));
        // A clock that cannot be set, named by a process without privilege.
        let unsettable = |check| matches!(check, Clock | Privilege);
        assert_eq!(first_refusal(&linux, unsettable), Some(Refused::Invalid));
        assert_eq!(first_refusal(&macos, unsettable), Some(Refused::Invalid));
        assert_eq!(first_refusal(&freebsd, unsettable), Some(Refused::Denied));
        // A null pointer beside a clock that cannot be set.
        let unread = |check| matches!(check, Clock | Pointer);
        assert_eq!(first_refusal(&linux, unread), Some(Refused::Invalid));
        assert_eq!(first_refusal(&macos, unread), Some(Refused::Invalid));
        assert_eq!(first_refusal(&freebsd, unread), Some(Refused::Fault));
        // And a call that fails nothing is not refused at all.
        assert_eq!(first_refusal(&platform::SET_ORDER, |_| false), None);
    }

    #[test]
    fn this_platforms_order_makes_every_check_once() {
        for check in [
            SetCheck::Clock,
            SetCheck::Pointer,
            SetCheck::Privilege,
            SetCheck::Value,
        ] {
            assert_eq!(
                platform::SET_ORDER
                    .iter()
                    .filter(|made| **made == check)
                    .count(),
                1,
                "{check:?}"
            );
        }
    }

    #[test]
    fn a_refused_transaction_reports_a_bad_value_apart_from_a_refusal_we_could_not_help() {
        assert_eq!(
            Refused::from(controller::Error::BadArgument("")),
            Refused::Invalid
        );
        assert_eq!(
            Refused::from(controller::Error::WouldGoBackwards(Family::Monotonic)),
            Refused::Invalid
        );
        assert_eq!(
            Refused::from(controller::Error::UnsupportedForKeeper),
            Refused::Denied
        );
        assert_eq!(Refused::from(controller::Error::NoSession), Refused::Denied);
    }
}
