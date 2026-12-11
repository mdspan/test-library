//! The bodies behind the interposed names. Portable; the platform arms only export them.
//!
//! Every path here is a read path: no lock, no allocation, nothing written to shared memory, and
//! nothing that could recurse into a symbol we took over.

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use std::sync::atomic::{AtomicU8, Ordering};

use common::hook::{Func, Kind};
use common::platform::{
    CLOCKS_PER_SEC, clock, genuine_clock_gettime, genuine_getrusage, genuine_times,
    monotonic_timebase,
};
use common::session::{clock_now, cpu_scaled};
use common::time::Nanos;
use common::time::ticks;

use crate::{genuine, state};

/// The base C11 gives `timespec_get` for the wall clock, and the one every libc defines.
const TIME_UTC: libc::c_int = 1;

/// The bases C23 adds beside it, where some libc defines them, each with the clock it stands for:
/// `TIME_MONOTONIC`, which FreeBSD has from 14.0 and glibc from 2.43, and that glibc's
/// `TIME_ACTIVE` and `TIME_THREAD_ACTIVE`.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
const OPTIONAL_BASES: &[(libc::c_int, libc::clockid_t)] = &[
    (2, libc::CLOCK_MONOTONIC),
    #[cfg(target_os = "linux")]
    (3, clock::PROCESS_CPUTIME),
    #[cfg(target_os = "linux")]
    (4, clock::THREAD_CPUTIME),
];

/// Whether the libc past ours defines each of [`OPTIONAL_BASES`], which it is asked once: 0 until
/// then, and [`DEFINED`] or [`UNDEFINED`] after.
///
/// Relaxed both ways: the answer is a fact about the libc this process loaded, so two threads
/// racing to ask store the same thing.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
static BASES_DEFINED: [AtomicU8; 3] = [AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0)];

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
const DEFINED: u8 = 1;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
const UNDEFINED: u8 = 2;

/// The failure `clock` and `times` report: `(clock_t)-1`, whose sign differs by platform.
const NO_TICKS: libc::clock_t = !0;

/// What the session shows for `clock`, or `None` when the genuine reading is the answer: this
/// process runs on genuine time, or the clock is one the family table leaves alone and no hook took
/// it.
///
/// The hook goes first and the keeper answers what it declines. `func` is the interposed function
/// the program called, which a hook may switch on; every clock read is the same conversion, a
/// genuine reading into a fake one.
#[inline]
pub(crate) fn faked(func: Func, clock: libc::clockid_t) -> Option<Nanos> {
    let keeper = clock_now(state::session()?, clock);
    state::hook().map_or(keeper, |hook| {
        hook.read_clock(func, clock, keeper).or(keeper)
    })
}

/// A reading of `clock` as the program should see it: faked where the session fakes it, genuine
/// where it does not. `None` only when the kernel refuses the clock, which every caller reports the
/// way its own function reports a failure.
#[cfg(any(target_os = "freebsd", all(test, target_os = "linux")))]
#[inline]
pub(crate) fn reading(func: Func, clock: libc::clockid_t) -> Option<Nanos> {
    faked(func, clock).or_else(|| common::platform::genuine_nanos(clock))
}

/// The same for a function that reports a failure through `errno`, which a refusal leaves saying
/// what the kernel refused the clock with.
#[inline]
fn reading_or_errno(func: Func, clock: libc::clockid_t) -> Option<Nanos> {
    faked(func, clock).or_else(|| {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // Safety: `ts` is a live, correctly typed buffer.
        let refused = unsafe { genuine_clock_gettime(clock, &raw mut ts) } != 0;
        (!refused).then(|| Nanos::from_timespec(&ts))
    })
}

/// What the session shows for an amount of CPU time the program has already consumed, or `None`
/// when the genuine amount stands.
///
/// The shape `times` and `getrusage` need: the consumption arrives in the call's own fields, so the
/// number to convert comes from there rather than from a clock read. It is still a reading coming
/// towards the program, so it is the same kind as one.
#[inline]
fn faked_cpu(func: Func, clock: libc::clockid_t, genuine: Nanos) -> Option<Nanos> {
    let keeper = cpu_scaled(state::session()?, clock, genuine);
    state::hook().map_or(keeper, |hook| {
        hook.convert(
            func,
            Kind::InstantToFake,
            clock,
            genuine,
            keeper.unwrap_or(genuine),
        )
        .or(keeper)
    })
}

/// A clock read that answers in a `timespec`, under whichever name the program called.
///
/// # Safety
/// `ts` must be null or valid for writes of a `timespec`.
#[inline]
unsafe fn read_timespec(
    func: Func,
    clock: libc::clockid_t,
    ts: *mut libc::timespec,
) -> libc::c_int {
    if !ts.is_null()
        && let Some(now) = faked(func, clock)
    {
        // Safety: `ts` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe { *ts = now.to_timespec() };
        return 0;
    }
    // Safety: `ts` is the caller's, passed on unchanged.
    unsafe { genuine_clock_gettime(clock, ts) }
}

/// # Safety
/// `ts` must be null or valid for writes of a `timespec`.
#[inline]
pub(crate) unsafe fn clock_gettime(clock: libc::clockid_t, ts: *mut libc::timespec) -> libc::c_int {
    // Safety: `ts` is the caller's, passed on unchanged.
    unsafe { read_timespec(Func::ClockGettime, clock, ts) }
}

/// C11's own clock read, which answers the base it was given rather than zero.
///
/// `TIME_UTC` reads the wall clock. Any other base is a failure unless the libc past ours defines
/// it, and one it defines reads the clock the base stands for.
///
/// # Safety
/// `ts` must be null or valid for writes of a `timespec`.
#[inline]
pub(crate) unsafe fn timespec_get(ts: *mut libc::timespec, base: libc::c_int) -> libc::c_int {
    if ts.is_null() {
        return 0;
    }
    let clock = if base == TIME_UTC {
        Some(clock::REALTIME)
    } else {
        optional_base_clock(base)
    };
    let Some(clock) = clock else {
        return 0;
    };
    // Safety: `ts` is non-null and the caller guarantees it.
    if unsafe { read_timespec(Func::TimespecGet, clock, ts) } == 0 {
        base
    } else {
        0
    }
}

/// The clock a base beside `TIME_UTC` stands for, or `None` for a base the libc past ours does not
/// define, which that libc says itself the first time a program names the base.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn optional_base_clock(base: libc::c_int) -> Option<libc::clockid_t> {
    let index = OPTIONAL_BASES
        .iter()
        .position(|&(known, _)| known == base)?;
    let (&(_, clock), asked) = OPTIONAL_BASES.get(index).zip(BASES_DEFINED.get(index))?;
    let defined = match asked.load(Ordering::Relaxed) {
        0 => {
            let mut scratch = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // Safety: `scratch` is a live, correctly typed buffer.
            let answer = unsafe { genuine::timespec_get(&raw mut scratch, base) };
            let defined = answer == Some(base);
            asked.store(if defined { DEFINED } else { UNDEFINED }, Ordering::Relaxed);
            defined
        }
        answer => answer == DEFINED,
    };
    defined.then_some(clock)
}

/// The clock a base beside `TIME_UTC` stands for: none, since libSystem defines no such base.
#[cfg(target_os = "macos")]
const fn optional_base_clock(_base: libc::c_int) -> Option<libc::clockid_t> {
    None
}

/// # Safety
/// `tv` and `tz` must be null or valid for writes of a `timeval` and a `timezone`.
#[inline]
pub(crate) unsafe fn gettimeofday(tv: *mut libc::timeval, tz: *mut libc::c_void) -> libc::c_int {
    let Some(now) = reading_or_errno(Func::Gettimeofday, clock::REALTIME) else {
        return -1;
    };
    if !tz.is_null() {
        // Safety: `tz` is non-null and the caller's, under the contract it came with.
        let answered = unsafe { timezone(tz) };
        if answered != 0 {
            return answered;
        }
    }
    if !tv.is_null() {
        // Safety: `tv` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe { *tv = now.to_timeval() };
    }
    0
}

/// Has the platform's own `gettimeofday` answer the obsolete timezone a program handed ours, and
/// answers what that call did.
///
/// No session keeps a timezone, and what a libc leaves in the argument is its own affair: glibc
/// and FreeBSD's kernel zero it, musl leaves it as it found it, and libSystem works the local
/// zone's offset out of the zone's rules. The genuine reading that comes with it goes unused.
///
/// # Safety
/// `tz` must be non-null and valid for writes of a `timezone`.
#[inline]
unsafe fn timezone(tz: *mut libc::c_void) -> libc::c_int {
    let mut unused = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    // Safety: `unused` is a live buffer, and `tz` is the caller's, passed on unchanged.
    if let Some(answered) = unsafe { genuine::gettimeofday(&raw mut unused, tz) } {
        return answered;
    }
    // A libc with no call of its own has nothing to say about the zone, so both of the two `int`s
    // a `timezone` is read zero. The libc crate declares the struct with no fields, which is why
    // its shape is spelled here.
    // Safety: `tz` is non-null and the caller guarantees it for a write of a `timezone`.
    unsafe { tz.cast::<[libc::c_int; 2]>().write_unaligned([0, 0]) };
    0
}

/// # Safety
/// `t` must be null or valid for writes of a `time_t`.
#[inline]
pub(crate) unsafe fn time(t: *mut crate::TimeT) -> crate::TimeT {
    let Some(now) = reading_or_errno(Func::Time, clock::REALTIME) else {
        return -1;
    };
    let seconds = now.seconds();
    if !t.is_null() {
        // Safety: `t` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe { *t = seconds };
    }
    seconds
}

/// The buffer `ftime` fills. glibc dropped `<sys/timeb.h>` at 2.33 and kept the symbol, so a
/// program built against an older one still calls it, and macOS keeps both the header and the
/// function as the obsolete things they are.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct Timeb {
    /// Whole seconds of the wall clock.
    time: crate::TimeT,
    /// Milliseconds past that second.
    millitm: libc::c_ushort,
    /// Minutes west of UTC: zero from glibc and musl, and from libSystem the local zone's, which
    /// its `gettimeofday` works out.
    timezone: libc::c_short,
    /// Whether daylight saving applies, from the same place.
    dstflag: libc::c_short,
}

/// # Safety
/// `tp` must be null or valid for writes of a `timeb`.
#[cfg_attr(
    target_os = "freebsd",
    expect(
        dead_code,
        reason = "a call this libc does not have, so that arm has none of a program's to catch"
    )
)]
#[inline]
pub(crate) unsafe fn ftime(tp: *mut Timeb) -> libc::c_int {
    // Unlike `time`, this has nowhere but the buffer to answer in, so a null one is a failure.
    if tp.is_null() {
        return -1;
    }
    let Some(now) = reading_or_errno(Func::Ftime, clock::REALTIME) else {
        return -1;
    };
    let millis = now.0.rem_euclid(Nanos::SECOND) / 1_000_000;
    let mut zone: [libc::c_int; 2] = [0, 0];
    // Safety: `zone` is a live buffer of the two `int`s a `timezone` holds.
    if cfg!(target_os = "macos") && unsafe { timezone(zone.as_mut_ptr().cast()) } != 0 {
        return -1;
    }
    let [minutes_west, daylight] = zone.map(|field| libc::c_short::try_from(field).unwrap_or(0));
    // Safety: `tp` is non-null, so the caller's guarantee makes it valid for this write.
    unsafe {
        *tp = Timeb {
            time: now.seconds(),
            millitm: libc::c_ushort::try_from(millis).unwrap_or(0),
            timezone: minutes_west,
            dstflag: daylight,
        }
    };
    0
}

/// The CPU time this process has consumed, in the units `CLOCKS_PER_SEC` names rather than
/// nanoseconds.
#[inline]
pub(crate) fn clock() -> libc::clock_t {
    let Some(cpu) = reading_or_errno(Func::Clock, clock::PROCESS_CPUTIME) else {
        return NO_TICKS;
    };
    ticks::narrow(ticks::of_nanos(cpu, CLOCKS_PER_SEC))
}

/// The process times: consumption in `buf`, which follows the Cpu family, and elapsed time since an
/// arbitrary point as the answer, which is time passing and so follows Monotonic.
///
/// Every count stays 64 bits wide until it is written out, where it narrows to `clock_t` the way
/// libc's own `times` narrows it.
///
/// # Safety
/// `buf` must be null or valid for writes of a `tms`.
#[inline]
pub(crate) unsafe fn times(buf: *mut libc::tms) -> libc::clock_t {
    // The genuine reading first: its CPU times are what there is to scale, and nothing else knows
    // what the children of this process have consumed.
    let Some(mut read) = genuine_times() else {
        return NO_TICKS;
    };
    if state::session().is_some() {
        let per_second = ticks_per_second();
        // The children's two times are consumption as well, so they scale with the other two.
        for field in [
            &mut read.user,
            &mut read.system,
            &mut read.children_user,
            &mut read.children_system,
        ] {
            *field = scaled_ticks(*field, per_second);
        }
        if let Some(now) = faked(Func::Times, monotonic_timebase()) {
            read.elapsed = ticks::of_nanos(now, per_second);
        }
    }
    if !buf.is_null() {
        // Safety: `buf` is non-null, so the caller's guarantee makes it valid for this write.
        unsafe { *buf = read.tms() };
    }
    ticks::narrow(read.elapsed)
}

/// The resource usage of `who`, with the user and system times scaled by the Cpu family and every
/// other field left as the kernel gave it.
///
/// # Safety
/// `usage` must be valid for writes of a `rusage`.
#[inline]
pub(crate) unsafe fn getrusage(who: libc::c_int, usage: *mut libc::rusage) -> libc::c_int {
    // Safety: `usage` is the caller's, passed on unchanged.
    let result = unsafe { genuine_getrusage(who, usage) };
    if result != 0 || usage.is_null() || state::session().is_none() {
        return result;
    }
    let clock = rusage_clock(who);
    // Safety: `usage` is non-null, the caller guarantees it, and the genuine call has filled it.
    let usage = unsafe { &mut *usage };
    for field in [&mut usage.ru_utime, &mut usage.ru_stime] {
        let genuine = Nanos::from_timeval(field);
        if let Some(faked) = faked_cpu(Func::Getrusage, clock, genuine) {
            *field = faked.to_timeval();
        }
    }
    0
}

/// Which Cpu clock a `getrusage` target names: the whole process for itself and its children, the
/// calling thread for anything else, which is the target a platform that has one spells this way.
const fn rusage_clock(who: libc::c_int) -> libc::clockid_t {
    if who == libc::RUSAGE_SELF || who == libc::RUSAGE_CHILDREN {
        clock::PROCESS_CPUTIME
    } else {
        clock::THREAD_CPUTIME
    }
}

/// One of the CPU times `times` reports, scaled by the Cpu family: ticks out to nanoseconds,
/// through the hook and the keeper, and back to ticks.
#[inline]
fn scaled_ticks(count: i64, per_second: i64) -> i64 {
    let genuine = from_ticks(count, per_second);
    faked_cpu(Func::Times, clock::PROCESS_CPUTIME, genuine)
        .map_or(count, |faked| ticks::of_nanos(faked, per_second))
}

/// How many ticks a second holds, in the units `times` counts in.
///
/// From libc, which neither allocates nor locks to answer it: glibc reads the auxiliary vector, and
/// FreeBSD's libc and libSystem answer a constant.
fn ticks_per_second() -> i64 {
    // Safety: `sysconf` takes a name and answers a number, touching nothing of ours.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks > 0 { ticks } else { 100 }
}

/// A count of ticks as nanoseconds.
#[inline]
fn from_ticks(count: i64, per_second: i64) -> Nanos {
    let nanos = i128::from(count) * i128::from(Nanos::SECOND) / i128::from(per_second.max(1));
    Nanos(i64::try_from(nanos).unwrap_or(i64::MAX))
}
