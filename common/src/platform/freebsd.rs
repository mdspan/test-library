//! FreeBSD.

use std::io;
use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};

use crate::time::Family;
use crate::time::ticks::{self, Times};

/// What the header's platform field carries for FreeBSD.
pub const OS_TAG: u32 = 2;

/// The clock ids of the families, by the names the family table gives them.
///
/// Two of these ids are one clock under two names, because the headers spell the Linux names as
/// aliases: `CLOCK_REALTIME_COARSE` is `CLOCK_REALTIME_FAST` and `CLOCK_MONOTONIC_COARSE` is
/// `CLOCK_MONOTONIC_FAST`. `CLOCK_BOOTTIME` is an alias too, of a clock that changed at 15.0, so
/// it is the one name whose id [`named`](clock::named) answers from the running kernel.
pub mod clock {
    use libc::clockid_t;

    use crate::time::Family;

    use super::counts_suspended;

    /// The wall clock.
    pub const REALTIME: clockid_t = libc::CLOCK_REALTIME;
    /// The wall clock, read with the hardware counter rather than from the last tick.
    pub const REALTIME_PRECISE: clockid_t = libc::CLOCK_REALTIME_PRECISE;
    /// The wall clock read from the last tick, which `CLOCK_REALTIME_COARSE` also names.
    pub const REALTIME_FAST: clockid_t = libc::CLOCK_REALTIME_FAST;
    /// The wall clock in whole seconds.
    pub const SECOND: clockid_t = libc::CLOCK_SECOND;
    /// The wall clock without leap seconds, which exists from 15.0.
    pub const TAI: clockid_t = 16;
    /// Time since boot. Through 14.x nothing counts suspended time; from 15.0 this one does, and
    /// `CLOCK_BOOTTIME` is another name for it.
    pub const MONOTONIC: clockid_t = libc::CLOCK_MONOTONIC;
    /// The same, read with the hardware counter.
    pub const MONOTONIC_PRECISE: clockid_t = libc::CLOCK_MONOTONIC_PRECISE;
    /// The same, read from the last tick, which `CLOCK_MONOTONIC_COARSE` also names.
    pub const MONOTONIC_FAST: clockid_t = libc::CLOCK_MONOTONIC_FAST;
    /// Time since boot, not counting suspended time from 15.0. Through 14.x `CLOCK_BOOTTIME` is
    /// another name for it.
    pub const UPTIME: clockid_t = libc::CLOCK_UPTIME;
    /// The same, read with the hardware counter.
    pub const UPTIME_PRECISE: clockid_t = libc::CLOCK_UPTIME_PRECISE;
    /// The same, read from the last tick.
    pub const UPTIME_FAST: clockid_t = libc::CLOCK_UPTIME_FAST;
    /// CPU time consumed by the whole process.
    pub const PROCESS_CPUTIME: clockid_t = libc::CLOCK_PROCESS_CPUTIME_ID;
    /// CPU time consumed by the calling thread.
    pub const THREAD_CPUTIME: clockid_t = libc::CLOCK_THREAD_CPUTIME_ID;
    /// The slice of process CPU time spent in user mode.
    pub const VIRTUAL: clockid_t = libc::CLOCK_VIRTUAL;
    /// Process CPU time in user and kernel mode together.
    pub const PROF: clockid_t = libc::CLOCK_PROF;

    /// Every clock a family holds through 14.x, by the name a user writes for a timebase.
    ///
    /// `CLOCK_BOOTTIME` is `CLOCK_UPTIME` here, and there is no TAI clock to name.
    const THROUGH_14: &[(&str, clockid_t)] = &[
        ("CLOCK_REALTIME", REALTIME),
        ("CLOCK_REALTIME_PRECISE", REALTIME_PRECISE),
        ("CLOCK_REALTIME_FAST", REALTIME_FAST),
        ("CLOCK_REALTIME_COARSE", REALTIME_FAST),
        ("CLOCK_SECOND", SECOND),
        ("CLOCK_MONOTONIC", MONOTONIC),
        ("CLOCK_MONOTONIC_PRECISE", MONOTONIC_PRECISE),
        ("CLOCK_MONOTONIC_FAST", MONOTONIC_FAST),
        ("CLOCK_MONOTONIC_COARSE", MONOTONIC_FAST),
        ("CLOCK_UPTIME", UPTIME),
        ("CLOCK_UPTIME_PRECISE", UPTIME_PRECISE),
        ("CLOCK_UPTIME_FAST", UPTIME_FAST),
        ("CLOCK_BOOTTIME", UPTIME),
        ("CLOCK_PROCESS_CPUTIME_ID", PROCESS_CPUTIME),
        ("CLOCK_THREAD_CPUTIME_ID", THREAD_CPUTIME),
        ("CLOCK_VIRTUAL", VIRTUAL),
        ("CLOCK_PROF", PROF),
    ];

    /// Every clock a family holds from 15.0, where `CLOCK_BOOTTIME` spells `CLOCK_MONOTONIC` and
    /// the TAI clock exists.
    const FROM_15: &[(&str, clockid_t)] = &[
        ("CLOCK_REALTIME", REALTIME),
        ("CLOCK_REALTIME_PRECISE", REALTIME_PRECISE),
        ("CLOCK_REALTIME_FAST", REALTIME_FAST),
        ("CLOCK_REALTIME_COARSE", REALTIME_FAST),
        ("CLOCK_SECOND", SECOND),
        ("CLOCK_TAI", TAI),
        ("CLOCK_MONOTONIC", MONOTONIC),
        ("CLOCK_MONOTONIC_PRECISE", MONOTONIC_PRECISE),
        ("CLOCK_MONOTONIC_FAST", MONOTONIC_FAST),
        ("CLOCK_MONOTONIC_COARSE", MONOTONIC_FAST),
        ("CLOCK_BOOTTIME", MONOTONIC),
        ("CLOCK_UPTIME", UPTIME),
        ("CLOCK_UPTIME_PRECISE", UPTIME_PRECISE),
        ("CLOCK_UPTIME_FAST", UPTIME_FAST),
        ("CLOCK_PROCESS_CPUTIME_ID", PROCESS_CPUTIME),
        ("CLOCK_THREAD_CPUTIME_ID", THREAD_CPUTIME),
        ("CLOCK_VIRTUAL", VIRTUAL),
        ("CLOCK_PROF", PROF),
    ];

    /// The clocks a user may name as a timebase, one list per column of the family table.
    #[must_use]
    pub fn named() -> &'static [(&'static str, clockid_t)] {
        if counts_suspended() {
            FROM_15
        } else {
            THROUGH_14
        }
    }

    /// The family a clock id belongs to, or `None` when the id is left on genuine time.
    ///
    /// The names crossed over at 15.0: through 14.x nothing counts suspended time and
    /// `CLOCK_MONOTONIC` is the Monotonic family's; from 15.0 it counts suspended time and belongs
    /// to Boottime, with `CLOCK_UPTIME` taking its place. Ids from `clock_getcpuclockid` and
    /// `pthread_getcpuclockid` fall through, this process's own included: a reading through one
    /// is a measurement of one particular process or thread, and the honest answer is the
    /// genuine one.
    #[must_use]
    pub fn family_of(clock: clockid_t) -> Option<Family> {
        let counting = counts_suspended();
        match clock {
            REALTIME | REALTIME_PRECISE | REALTIME_FAST | SECOND => Some(Family::Realtime),
            TAI if counting => Some(Family::Realtime),
            MONOTONIC | MONOTONIC_PRECISE | MONOTONIC_FAST => Some(if counting {
                Family::Boottime
            } else {
                Family::Monotonic
            }),
            UPTIME | UPTIME_PRECISE | UPTIME_FAST => Some(if counting {
                Family::Monotonic
            } else {
                Family::Boottime
            }),
            PROCESS_CPUTIME | THREAD_CPUTIME | VIRTUAL | PROF => Some(Family::Cpu),
            _ => None,
        }
    }

    /// Whether this clock reads the Realtime line plus the TAI offset.
    #[must_use]
    pub fn is_tai(clock: clockid_t) -> bool {
        clock == TAI && counts_suspended()
    }
}

/// The first clock in the family's column of the family table.
///
/// A family's zero always comes from it, and with no override it is the timebase too. Cpu has
/// none, because each of its clocks tracks passage through its own reading. Which column applies
/// is the running kernel's to say; see [`counts_suspended`].
#[must_use]
pub fn default_timebase(family: Family) -> Option<libc::clockid_t> {
    let counting = counts_suspended();
    Some(match family {
        Family::Realtime => clock::REALTIME,
        Family::Monotonic if counting => clock::UPTIME,
        Family::Monotonic => clock::MONOTONIC,
        Family::Boottime if counting => clock::MONOTONIC,
        Family::Boottime => clock::UPTIME,
        Family::Cpu => return None,
    })
}

/// `__FreeBSD_version` of the first release where `CLOCK_MONOTONIC` and `CLOCK_BOOTTIME` count
/// suspended time and `CLOCK_UPTIME` is the one that stops: 15.0.
const CROSSOVER: i32 = 1_500_000;

/// The kernel's `__FreeBSD_version`, or 0 before anyone has asked and -1 for a kernel that would
/// not say.
static OSRELDATE: AtomicI32 = AtomicI32::new(0);

/// Whether the running kernel counts suspended time in `CLOCK_MONOTONIC` and `CLOCK_BOOTTIME`,
/// which is what decides between the two FreeBSD columns of the family table.
///
/// Asked of the kernel once and remembered, because a clock read reaches this. A kernel that will
/// not answer is read as the older layout, which every kernel before 15.0 has.
#[must_use]
pub fn counts_suspended() -> bool {
    osreldate() >= CROSSOVER
}

/// `kern.osreldate`, read once per process.
///
/// Relaxed throughout: two threads racing here both ask the kernel and store the same answer, and
/// nothing else is published alongside it.
fn osreldate() -> i32 {
    let known = OSRELDATE.load(Ordering::Relaxed);
    if known != 0 {
        return known;
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_OSRELDATE];
    let mut value: libc::c_int = 0;
    let mut len = size_of::<libc::c_int>();
    // Safety: `mib` names a two-element sysctl, and `value` and `len` are live words of the types
    // that name says it answers in.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut value).cast::<libc::c_void>(),
            &raw mut len,
            std::ptr::null(),
            0,
        )
    };
    let answer = if read == 0 && value > 0 { value } else { -1 };
    OSRELDATE.store(answer, Ordering::Relaxed);
    answer
}

/// Runs `cold` as it stands.
///
/// The Go runtime's signal handler takes its goroutine pointer from thread-local storage on
/// `x86_64`. On aarch64 Go builds no program the loader reaches without linking it externally,
/// which brings in the cgo runtime, whose handler does the same.
#[inline]
pub fn hold_signals<R>(cold: impl FnOnce() -> R) -> R {
    cold()
}

/// The id the kernel gives this thread.
///
/// What names a thread where thread-local storage cannot: a runtime that makes its own threads
/// without libc leaves the thread pointer holding something of its own.
#[must_use]
pub fn thread_id() -> u64 {
    let mut id: libc::c_long = 0;
    // Safety: `thr_self` writes this thread's own id into a live word and reads nothing.
    if unsafe { libc::thr_self(&raw mut id) } != 0 {
        return 0;
    }
    u64::try_from(id).unwrap_or(0)
}

/// Nothing to settle: [`thread_id`] answers the same way from the first call.
#[expect(
    clippy::missing_const_for_fn,
    reason = "a seam item the hook loader calls at run time, which only Linux on `x86_64` fills"
)]
pub fn prime_thread_id() {}

/// Sets this thread's `errno`, which is how a refused call reports itself in libc's convention.
pub fn set_errno(value: libc::c_int) {
    // Safety: `__error` answers this thread's own `errno`, taking nothing.
    let location = unsafe { libc::__error() };
    // Safety: the location libc just named is live for as long as this thread is.
    unsafe { *location = value };
}

/// How many arguments a FreeBSD system call takes at most.
const SYSCALL_ARGS: usize = 6;

/// The system call numbers this arm uses, from `sys/syscall.h`. The libc crate spells none of them
/// for this platform.
mod sys {
    /// `write(2)`.
    pub(super) const WRITE: i64 = 4;
    /// `open(2)`.
    pub(super) const OPEN: i64 = 5;
    /// `close(2)`.
    pub(super) const CLOSE: i64 = 6;
    /// `fcntl(2)`.
    pub(super) const FCNTL: i64 = 92;
    /// `getrusage(2)`.
    pub(super) const GETRUSAGE: i64 = 117;
    /// `settimeofday(2)`.
    pub(super) const SETTIMEOFDAY: i64 = 122;
    /// `adjtime(2)`.
    pub(super) const ADJTIME: i64 = 140;
    /// `clock_gettime(2)`.
    pub(super) const CLOCK_GETTIME: i64 = 232;
    /// `clock_settime(2)`.
    pub(super) const CLOCK_SETTIME: i64 = 233;
    /// `sigprocmask(2)`.
    pub(super) const SIGPROCMASK: i64 = 340;
    /// `sigpending(2)`.
    pub(super) const SIGPENDING: i64 = 343;
    /// `sigtimedwait(2)`.
    pub(super) const SIGTIMEDWAIT: i64 = 345;
    /// `fstat(2)`, as it has been since the inode number grew to 64 bits in 12.0.
    pub(super) const FSTAT: i64 = 551;
}

/// A pointer as a system call argument. `*mut` coerces, so one spelling serves both directions.
fn as_arg<T>(ptr: *const T) -> libc::c_long {
    libc::c_long::try_from(ptr.addr().cast_signed()).unwrap_or(0)
}

/// What the kernel answered: the value, and whether the call was refused.
///
/// FreeBSD reports a refusal in the carry flag and puts the error number where the value would go,
/// rather than returning the negative of it the way Linux does, so the two come back together.
struct Answer {
    value: libc::c_long,
    refused: bool,
}

impl Answer {
    /// Whether the kernel refused the call with `errno`.
    fn refused_with(&self, errno: libc::c_int) -> bool {
        self.refused && self.value == libc::c_long::from(errno)
    }

    /// The answer the way Linux gives one: the value, or the negative of what refused the call.
    fn value_or_negative(&self) -> libc::c_int {
        let value = libc::c_int::try_from(self.value).unwrap_or(libc::EINVAL);
        if self.refused { -value } else { value }
    }
}

/// Makes a system call, returning exactly what the kernel returned.
///
/// The instruction rather than libc's, because the interposer exports these names too: a call
/// through libc from inside the interposer would come back to its own definition. It takes no lock,
/// allocates nothing, and touches no shared state, so it is async-signal-safe wherever the program
/// is.
///
/// # Safety
/// The number and the arguments must be a call the kernel will accept, with every pointer among
/// them valid for what that call does with it.
#[inline]
unsafe fn raw_syscall(number: libc::c_long, args: [libc::c_long; SYSCALL_ARGS]) -> Answer {
    let [a0, a1, a2, a3, a4, a5] = args;
    let value: libc::c_long;
    let carry: u8;
    #[cfg(target_arch = "x86_64")]
    // Safety: the caller guarantees the call. The kernel takes the number in `rax` and the
    // arguments in these six registers, answers in `rax` with the carry flag set on a refusal, and
    // clobbers `rdx`, `rcx` and `r11`. It zeroes `r8`, `r9` and `r10` on the way back, so those
    // are spent too. `setc` reads the flag before anything else can move it.
    unsafe {
        std::arch::asm!(
            "syscall",
            "setc {carry}",
            carry = lateout(reg_byte) carry,
            inlateout("rax") number => value,
            in("rdi") a0,
            in("rsi") a1,
            inlateout("rdx") a2 => _,
            inlateout("r10") a3 => _,
            inlateout("r8") a4 => _,
            inlateout("r9") a5 => _,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    #[cfg(target_arch = "aarch64")]
    // Safety: as above. The kernel takes the number in `x8` and the arguments in `x0` through
    // `x5`, answers in `x0` with the carry flag set on a refusal, and clobbers `x1`.
    unsafe {
        std::arch::asm!(
            "svc 0",
            "cset {carry:w}, cs",
            carry = lateout(reg) carry,
            in("x8") number,
            inlateout("x0") a0 => value,
            inlateout("x1") a1 => _,
            in("x2") a2,
            in("x3") a3,
            in("x4") a4,
            in("x5") a5,
            options(nostack),
        );
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    compile_error!(
        "libtimewarp supports x86_64 and aarch64. Add the system call instruction of the \
         architecture to raw_syscall in common/src/platform/freebsd.rs."
    );
    Answer {
        value,
        refused: carry != 0,
    }
}

/// Makes a system call the way libc's own stubs do: the kernel's answer, or -1 with `errno` set to
/// what it refused with.
///
/// # Safety
/// As [`raw_syscall`]: the number and the arguments must be a call the kernel will accept.
#[must_use]
#[inline]
unsafe fn genuine_syscall(
    number: libc::c_long,
    args: [libc::c_long; SYSCALL_ARGS],
) -> libc::c_long {
    // Safety: the caller guarantees the call.
    let answered = unsafe { raw_syscall(number, args) };
    if answered.refused {
        set_errno(libc::c_int::try_from(answered.value).unwrap_or(libc::EINVAL));
        return -1;
    }
    answered.value
}

/// libc's `clock_gettime`, the definition past ours, or null until [`prime_genuine`] has found it.
static LIBC_CLOCK: AtomicPtr<libc::c_void> = AtomicPtr::new(std::ptr::null_mut());

/// What libc's `clock_gettime` is called through.
type LibcClockGettime = unsafe extern "C" fn(libc::clockid_t, *mut libc::timespec) -> libc::c_int;

/// Finds libc's `clock_gettime`, and ties it to the kernel's own timekeep page before the auxiliary
/// vector entry naming that page is withheld.
///
/// libc computes the time from the page the auxiliary vector names, taking its copy of that entry
/// the first time anybody asks and keeping the page it found for good. The read below is that
/// first time wherever nothing earlier was, so a session that withholds the entry afterwards leaves
/// libc on the kernel's page. Until this has run, and in a process that never runs it, the clock
/// is read through the system call.
///
/// Nothing to do: a program that is not the library never primes, so its genuine clock is the
/// system call, which no library loaded beside it can answer.
pub const fn read_past_library() {}

/// A lookup takes the loader's lock, which is why this belongs to the constructor rather than to
/// the first read.
pub fn prime_genuine() {
    // Safety: the name is NUL-terminated.
    let Some(found) = (unsafe { super::genuine_symbol(b"clock_gettime\0") }) else {
        return;
    };
    // Safety: libc declares this name with this signature.
    let read =
        unsafe { std::mem::transmute::<*mut libc::c_void, LibcClockGettime>(found.as_ptr()) };
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // Safety: `ts` is a live, correctly typed buffer.
    let _read = unsafe { read(clock::REALTIME, &raw mut ts) };
    LIBC_CLOCK.store(found.as_ptr(), Ordering::Relaxed);
}

/// Reads a genuine clock, libc's convention.
///
/// Through libc once [`prime_genuine`] has found it, which reads the kernel's timekeep page without
/// entering the kernel and makes the system call itself where the page cannot answer. Through the
/// system call before then, and for a null `ts`, which the system call refuses with `EFAULT` where
/// libc would write through it.
///
/// Relaxed, for the reason a genuine function's slot is: the answer names a function in a library
/// mapped before this process ran a line, and reaching its code is an address dependency.
///
/// # Safety
/// `ts` must be null or valid for writes of a `timespec`.
#[inline]
pub unsafe fn genuine_clock_gettime(
    clock: libc::clockid_t,
    ts: *mut libc::timespec,
) -> libc::c_int {
    let found = LIBC_CLOCK.load(Ordering::Relaxed);
    if !ts.is_null() && !found.is_null() {
        // Safety: the slot only ever holds libc's `clock_gettime`, which has this signature.
        let read = unsafe { std::mem::transmute::<*mut libc::c_void, LibcClockGettime>(found) };
        // Safety: the caller guarantees `ts`, and libc takes the clock id as it comes.
        return unsafe { read(clock, ts) };
    }
    // Safety: the caller guarantees `ts`, and the kernel takes the clock id as it comes.
    let result = unsafe {
        genuine_syscall(
            sys::CLOCK_GETTIME,
            [libc::c_long::from(clock), as_arg(ts), 0, 0, 0, 0],
        )
    };
    // The syscall answers 0 or -1, so the narrowing never changes what the caller sees.
    libc::c_int::try_from(result).unwrap_or(-1)
}

/// How many clock ticks a second holds in the units `times(2)` counts in.
///
/// FreeBSD fixes `CLK_TCK` at 128, and `sysconf(_SC_CLK_TCK)` answers that same constant, so the
/// scaling done here and the scaling done above the seam agree.
const TICKS_PER_SECOND: i64 = 128;

/// The genuine resource usage of `who`, or `None` with `errno` set when the kernel refuses it.
fn rusage(who: libc::c_int) -> Option<libc::rusage> {
    // Safety: `rusage` is plain data, so an all-zero value is a valid one.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // Safety: `usage` is a live, correctly typed buffer.
    (unsafe { genuine_getrusage(who, &raw mut usage) } == 0).then_some(usage)
}

/// Reads the genuine process times `times(3)` reports, or `None` with `errno` set when a call it
/// is built from is refused.
///
/// FreeBSD has no `times` system call. libc builds the function out of two `getrusage` calls and
/// one read of `CLOCK_MONOTONIC`, and so does this, with `getrusage` through the raw call because
/// the interposer exports that name. The counts are libc's, before it narrows them to `clock_t`.
#[must_use]
#[inline]
pub fn genuine_times() -> Option<Times> {
    let mine = rusage(libc::RUSAGE_SELF)?;
    let theirs = rusage(libc::RUSAGE_CHILDREN)?;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // Safety: `now` is a live, correctly typed buffer.
    if unsafe { genuine_clock_gettime(clock::MONOTONIC, &raw mut now) } != 0 {
        return None;
    }
    Some(Times {
        user: ticks::of_timeval(&mine.ru_utime, TICKS_PER_SECOND),
        system: ticks::of_timeval(&mine.ru_stime, TICKS_PER_SECOND),
        children_user: ticks::of_timeval(&theirs.ru_utime, TICKS_PER_SECOND),
        children_system: ticks::of_timeval(&theirs.ru_stime, TICKS_PER_SECOND),
        elapsed: ticks::of_timespec(&now, TICKS_PER_SECOND),
    })
}

/// Reads the genuine resource usage of `who` into `usage`. libc's convention.
///
/// Through the raw system call, because the interposer exports `getrusage`.
///
/// # Safety
/// `usage` must be valid for writes of a `rusage`.
#[inline]
pub unsafe fn genuine_getrusage(who: libc::c_int, usage: *mut libc::rusage) -> libc::c_int {
    // Safety: the caller guarantees `usage`, and the kernel takes `who` as it comes.
    let result = unsafe {
        genuine_syscall(
            sys::GETRUSAGE,
            [libc::c_long::from(who), as_arg(usage), 0, 0, 0, 0],
        )
    };
    libc::c_int::try_from(result).unwrap_or(-1)
}

/// Sets the genuine wall clock, libc's convention, for a process this library is not faking.
///
/// A null `tv` leaves the clock where it is and a null `tz` leaves the obsolete timezone alone,
/// which is what the kernel makes of each, so both pass through as the program wrote them.
///
/// # Safety
/// `tv` must be null or valid for reads of a `timeval`, and `tz` null or valid for reads of a
/// `timezone`.
#[must_use]
pub unsafe fn genuine_settimeofday(
    tv: *const libc::timeval,
    tz: *const libc::c_void,
) -> libc::c_int {
    // Safety: the caller guarantees both pointers, which the kernel reads and no more.
    let result =
        unsafe { genuine_syscall(sys::SETTIMEOFDAY, [as_arg(tv), as_arg(tz), 0, 0, 0, 0]) };
    libc::c_int::try_from(result).unwrap_or(-1)
}

/// Sets a genuine clock, libc's convention, for a process this library is not faking.
///
/// # Safety
/// `tp` must be null or valid for reads of a `timespec`.
#[must_use]
pub unsafe fn genuine_clock_settime(
    clock: libc::clockid_t,
    tp: *const libc::timespec,
) -> libc::c_int {
    // Safety: the caller guarantees `tp`, and the kernel takes the clock id as it comes.
    let result = unsafe {
        genuine_syscall(
            sys::CLOCK_SETTIME,
            [libc::c_long::from(clock), as_arg(tp), 0, 0, 0, 0],
        )
    };
    libc::c_int::try_from(result).unwrap_or(-1)
}

/// Makes the genuine one-shot offset adjustment, libc's convention, for a process this library is
/// not faking.
///
/// # Safety
/// `delta` must be null or valid for reads of a `timeval`, and `olddelta` null or valid for writes
/// of one.
#[must_use]
pub unsafe fn genuine_adjtime(
    delta: *const libc::timeval,
    olddelta: *mut libc::timeval,
) -> libc::c_int {
    // Safety: the caller guarantees both pointers, which the kernel reads and writes and no more.
    let result =
        unsafe { genuine_syscall(sys::ADJTIME, [as_arg(delta), as_arg(olddelta), 0, 0, 0, 0]) };
    libc::c_int::try_from(result).unwrap_or(-1)
}

/// The microseconds the platform's own `adjtime` moves the clock by for `delta`, or `None` when the
/// delta lies past the range an instant holds.
///
/// `adjtime` is a system call of its own here, taking the `timeval` as it comes, so that range is
/// the only bound rather than anything libc imposes. Whole seconds carry out of the microseconds
/// before the seconds are measured.
#[must_use]
pub const fn adjtime_micros(delta: &libc::timeval) -> Option<i64> {
    const MICROS_PER_SECOND: i64 = 1_000_000;
    let bound = i64::MAX / 1_000_000_000;
    let micros = delta.tv_usec;
    let seconds = delta.tv_sec.saturating_add(micros / MICROS_PER_SECOND);
    if seconds < -bound || seconds > bound {
        return None;
    }
    Some(seconds * MICROS_PER_SECOND + micros % MICROS_PER_SECOND)
}

/// Whether libc's `settimeofday` answers a call with no time as a success at once, without asking
/// the kernel anything: it hands the call to the kernel.
pub const SETTIMEOFDAY_NULL_ANSWERS: bool = false;

/// The first whole second a set of the wall clock may not name. The kernel's own bound, eight
/// thousand years, lies past the range an instant holds, so the end of that range is the bound.
pub const SET_SECONDS_CEILING: i64 = i64::MAX / 1_000_000_000;

/// Whether libc's `settimeofday` refuses a time and a timezone handed to it together: it does not.
/// The call is the kernel's, which sets the time and leaves the timezone alone.
#[must_use]
pub const fn settimeofday_takes_one() -> bool {
    false
}

/// The order the kernel checks a set of the clock in.
///
/// It copies the value in, then asks for privilege, and only then looks at the clock id and at the
/// value. A process without privilege hears `EPERM` for any set it can name, a clock that cannot be
/// set included.
pub const SET_ORDER: [super::SetCheck; 4] = [
    super::SetCheck::Pointer,
    super::SetCheck::Privilege,
    super::SetCheck::Clock,
    super::SetCheck::Value,
];

/// Whether `adjtime` with no delta is a question that needs no privilege: it is, and the kernel
/// answers it before it asks for any.
pub const ADJTIME_NULL_ASKS: bool = true;

/// The units `clock` answers in: `CLOCKS_PER_SEC`, which this platform's headers fix at 128 rather
/// than at the million an XSI system names, and which libc's own `clock` counts in.
pub const CLOCKS_PER_SEC: i64 = 128;

/// Whether the kernel would let this process set the clock, which only the kernel can answer.
///
/// `clock_settime` asks for `PRIV_CLOCK_SETTIME` before it looks at the clock or the value, so a
/// set of a clock that cannot be set, to a value no clock can hold, is `EPERM` without the
/// privilege and `EINVAL` with it, and changes nothing either way. That is the answer a jail
/// gives its root, which has the privilege only under `allow.settime`, and a MAC policy gives a
/// user it grants the privilege to. Nothing is written to `errno`.
#[must_use]
pub fn may_set_the_clock() -> bool {
    let nowhere = libc::timespec {
        tv_sec: 0,
        tv_nsec: -1,
    };
    // Safety: the kernel copies the `timespec` in and writes nothing back.
    let answer = unsafe {
        raw_syscall(
            sys::CLOCK_SETTIME,
            [
                libc::c_long::from(clock::MONOTONIC),
                as_arg(&raw const nowhere),
                0,
                0,
                0,
                0,
            ],
        )
    };
    answer.refused && answer.value == libc::c_long::from(libc::EINVAL)
}

/// Takes the write lock on `fd`: an exclusive `flock` over the whole file, blocking until the
/// current holder releases it. libc's convention, so a caller retries `EINTR` itself.
///
/// `flock` rather than the `fcntl` locks Linux and macOS use, because FreeBSD has no
/// description-owned `fcntl` lock and these are description-owned. The kernel keeps both kinds in
/// one table per file, so [`probe_write_lock`] sees this holder.
///
/// # Safety
/// `fd` must be an open descriptor on the lock file, opened for writing.
#[must_use]
pub unsafe fn take_write_lock(fd: libc::c_int) -> libc::c_int {
    // Safety: the caller guarantees `fd`.
    unsafe { libc::flock(fd, libc::LOCK_EX) }
}

/// Gives up the write lock the description behind `fd` owns, whichever descriptors still name that
/// description. libc's convention.
///
/// # Safety
/// `fd` must be an open descriptor on the lock file.
#[must_use]
pub unsafe fn drop_write_lock(fd: libc::c_int) -> libc::c_int {
    // Safety: the caller guarantees `fd`.
    unsafe { libc::flock(fd, libc::LOCK_UN) }
}

/// Asks the kernel whether the write lock on `fd` is held, taking nothing.
///
/// Fills `request`, which the caller has zeroed and filled with the question, and answers zero, or
/// the negative of what refused it, with `errno` left alone, for the reason [`open_quietly`] gives.
///
/// The answer covers the `flock` holder as well as any `fcntl` one, because the kernel keeps the
/// two in one table per file.
///
/// # Safety
/// `fd` must be an open descriptor on the lock file and `request` a live `flock`.
#[must_use]
pub unsafe fn probe_write_lock(fd: libc::c_int, request: *mut libc::flock) -> libc::c_int {
    // Safety: the caller guarantees both arguments, and the kernel fills `request` and no more.
    let answered = unsafe {
        raw_syscall(
            sys::FCNTL,
            [
                libc::c_long::from(fd),
                libc::c_long::from(libc::F_GETLK),
                as_arg(request),
                0,
                0,
                0,
            ],
        )
    };
    answered.value_or_negative()
}

/// Opens `path` for a reader: the descriptor, or the negative of what refused it, with `errno` left
/// alone.
///
/// The system call itself: a clock read is no cancellation point and writes no `errno`, and one
/// that falls back to this stays so.
///
/// # Safety
/// `path` must be NUL-terminated.
#[must_use]
pub unsafe fn open_quietly(path: *const libc::c_char, flags: libc::c_int) -> libc::c_int {
    // Safety: the caller guarantees the path, which the kernel only reads.
    let answered = unsafe {
        raw_syscall(
            sys::OPEN,
            [as_arg(path), libc::c_long::from(flags), 0, 0, 0, 0],
        )
    };
    answered.value_or_negative()
}

/// Closes a descriptor [`open_quietly`] opened, the same way.
pub fn close_quietly(fd: libc::c_int) {
    // Safety: closing a number reads and writes no memory of ours.
    let _closed = unsafe { raw_syscall(sys::CLOSE, [libc::c_long::from(fd), 0, 0, 0, 0, 0]) };
}

/// What the kernel says of the file `fd` is open on, in the shape `fstat(2)` fills.
///
/// Asked of the kernel by number, so the answer is the file's own and passes through no session
/// and no hook: by name, `fstat` inside the interposer is the interposer's own export.
///
/// # Errors
/// What the kernel refused the call with.
pub fn status_quietly(fd: libc::c_int) -> io::Result<libc::stat> {
    // Safety: `stat` is a plain-old-data struct, so an all-zero value is a valid one.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // Safety: `st` is a live `stat` of the size this call fills, and the kernel writes no more.
    let answered = unsafe {
        raw_syscall(
            sys::FSTAT,
            [libc::c_long::from(fd), as_arg(&raw mut st), 0, 0, 0, 0],
        )
    };
    if answered.refused {
        let refusal = libc::c_int::try_from(answered.value).unwrap_or(libc::EINVAL);
        return Err(io::Error::from_raw_os_error(refusal));
    }
    Ok(st)
}

/// The `stat` [`sys::FSTAT`] fills is the one of 12.0 and later, which is the one libc must spell.
const _: () = assert!(size_of::<libc::stat>() == 224);

/// A set of signals as the kernel keeps one: a bit for each, the first signal in the lowest bit of
/// the first word.
type SignalSet = [u32; 4];

/// `SIGPIPE`'s bit, which sits in the first word of a [`SignalSet`].
const PIPE_BIT: u32 = 1 << (libc::SIGPIPE - 1);

/// `SIGXFSZ`'s bit, which sits in the first word of a [`SignalSet`] too.
const SIZE_BIT: u32 = 1 << (libc::SIGXFSZ - 1);

/// Writes `bytes` to `fd` in one call, retried only when a signal cut it off before anything left.
///
/// With `errno` left alone and at no cancellation point, for the reason [`open_quietly`] gives: a
/// log line can be written in the middle of a read.
///
/// With `SIGPIPE` and `SIGXFSZ` held back across the call as well. A write to a pipe whose reader
/// has gone raises the first in the writing thread, and one to a file already at the process's
/// file-size limit raises the second for the process, and the default action of either ends the
/// process, which would be the program dying of a line the library wrote. The signal this write
/// raised is taken back before the thread's mask is put back, so the program sees none of it. One
/// that was pending before the write is the program's own, and stays. The process takes `SIGXFSZ`
/// on whichever thread lets it through, so holding it back here keeps it from a process that has
/// one thread, as a process has while the constructor writes its lines.
pub fn write_quietly(fd: libc::c_int, bytes: &[u8]) {
    let raisable: SignalSet = [PIPE_BIT | SIZE_BIT, 0, 0, 0];
    let mut before: SignalSet = [0; 4];
    // Safety: both sets are live and of the kernel's own size.
    let held = !unsafe {
        raw_syscall(
            sys::SIGPROCMASK,
            [
                libc::c_long::from(libc::SIG_BLOCK),
                as_arg(&raw const raisable),
                as_arg(&raw mut before),
                0,
                0,
                0,
            ],
        )
    }
    .refused;
    let pending_before = pending_signals();

    let written = loop {
        // Safety: the pointer and length name a live buffer, which the kernel only reads.
        let written = unsafe {
            raw_syscall(
                sys::WRITE,
                [
                    libc::c_long::from(fd),
                    as_arg(bytes.as_ptr()),
                    libc::c_long::try_from(bytes.len()).unwrap_or(libc::c_long::MAX),
                    0,
                    0,
                    0,
                ],
            )
        };
        if !written.refused_with(libc::EINTR) {
            break written;
        }
    };

    if !held {
        return;
    }
    let raised = if written.refused_with(libc::EPIPE) {
        PIPE_BIT
    } else if written.refused_with(libc::EFBIG) {
        SIZE_BIT
    } else {
        0
    };
    if raised != 0 && pending_before & raised == 0 {
        take_back(&[raised, 0, 0, 0]);
    }
    // Safety: `before` is the mask the kernel handed back above.
    let _restored = unsafe {
        raw_syscall(
            sys::SIGPROCMASK,
            [
                libc::c_long::from(libc::SIG_SETMASK),
                as_arg(&raw const before),
                0,
                0,
                0,
                0,
            ],
        )
    };
}

/// The first word of the signals raised for this thread or its process and not yet delivered,
/// which holds every signal a write raises, or none where the kernel would not say.
fn pending_signals() -> u32 {
    let mut pending: SignalSet = [0; 4];
    // Safety: `pending` is a live set of the kernel's own size.
    let asked = unsafe { raw_syscall(sys::SIGPENDING, [as_arg(&raw mut pending), 0, 0, 0, 0, 0]) };
    let [low, ..] = pending;
    if asked.refused { 0 } else { low }
}

/// Takes the pending signal of `set` off this thread or its process, waiting for none.
///
/// The kernel sends the call back with `EINTR`, and the signal still pending, when another signal
/// is there to deliver first, so the call is made again until it has answered for this one.
fn take_back(set: &SignalSet) {
    let at_once = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    loop {
        // Safety: the set and the timeout are live, and a null pointer asks for no description of
        // the signal taken.
        let taken = unsafe {
            raw_syscall(
                sys::SIGTIMEDWAIT,
                [as_arg(set), 0, as_arg(&raw const at_once), 0, 0, 0],
            )
        };
        if !taken.refused_with(libc::EINTR) {
            return;
        }
    }
}

/// The id of this process.
#[must_use]
pub fn process_id() -> u32 {
    std::process::id()
}

/// The auxiliary vector entry naming where the kernel mapped the timekeep page. The libc crate
/// spells none of this platform's tags, so it is spelled here.
pub const AT_TIMEKEEP: libc::c_int = 22;

/// Fills `buf` with randomness from the kernel.
///
/// # Errors
/// Whatever `getrandom(2)` refused with, other than an interruption, which is retried.
pub fn random_bytes(buf: &mut [u8]) -> io::Result<()> {
    let mut filled = 0;
    while let Some(rest) = buf.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        // Safety: the pointer and length name the unfilled tail of a live buffer.
        let got =
            unsafe { libc::getrandom(rest.as_mut_ptr().cast::<libc::c_void>(), rest.len(), 0) };
        if got < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
            continue;
        }
        filled += usize::try_from(got).unwrap_or(0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Nanos;

    /// The two columns of the family table, as the kernel's era picks between them.
    fn column(counting: bool) -> Vec<(libc::clockid_t, Family)> {
        let elapsed = |monotonic, boottime| if counting { boottime } else { monotonic };
        vec![
            (clock::REALTIME, Family::Realtime),
            (clock::REALTIME_PRECISE, Family::Realtime),
            (clock::REALTIME_FAST, Family::Realtime),
            (clock::SECOND, Family::Realtime),
            (
                clock::MONOTONIC,
                elapsed(Family::Monotonic, Family::Boottime),
            ),
            (
                clock::MONOTONIC_PRECISE,
                elapsed(Family::Monotonic, Family::Boottime),
            ),
            (
                clock::MONOTONIC_FAST,
                elapsed(Family::Monotonic, Family::Boottime),
            ),
            (clock::UPTIME, elapsed(Family::Boottime, Family::Monotonic)),
            (
                clock::UPTIME_PRECISE,
                elapsed(Family::Boottime, Family::Monotonic),
            ),
            (
                clock::UPTIME_FAST,
                elapsed(Family::Boottime, Family::Monotonic),
            ),
            (clock::PROCESS_CPUTIME, Family::Cpu),
            (clock::THREAD_CPUTIME, Family::Cpu),
            (clock::VIRTUAL, Family::Cpu),
            (clock::PROF, Family::Cpu),
        ]
    }

    #[test]
    fn the_family_table_places_every_clock_of_this_kernels_column() {
        for (id, family) in column(counts_suspended()) {
            assert_eq!(clock::family_of(id), Some(family), "clock {id}");
        }
    }

    #[test]
    fn the_two_columns_swap_the_names_that_crossed_over_at_15() {
        let through_14 = column(false);
        let from_15 = column(true);
        // The wall clocks and the Cpu clocks sit where they are in both.
        for (id, family) in [
            (clock::REALTIME, Family::Realtime),
            (clock::SECOND, Family::Realtime),
            (clock::VIRTUAL, Family::Cpu),
            (clock::PROF, Family::Cpu),
        ] {
            assert!(through_14.contains(&(id, family)));
            assert!(from_15.contains(&(id, family)));
        }
        // The two that crossed over swapped families, in both directions.
        assert!(through_14.contains(&(clock::MONOTONIC, Family::Monotonic)));
        assert!(from_15.contains(&(clock::MONOTONIC, Family::Boottime)));
        assert!(through_14.contains(&(clock::UPTIME, Family::Boottime)));
        assert!(from_15.contains(&(clock::UPTIME, Family::Monotonic)));
    }

    #[test]
    fn the_kernel_says_which_column_applies() {
        let release = osreldate();
        assert!(release > 1_000_000, "kern.osreldate answered {release}");
        assert_eq!(counts_suspended(), release >= CROSSOVER);
        // And the answer is remembered rather than asked again.
        assert_eq!(OSRELDATE.load(Ordering::Relaxed), release);
    }

    #[test]
    fn a_family_defaults_to_the_first_clock_of_its_column() {
        assert_eq!(default_timebase(Family::Realtime), Some(clock::REALTIME));
        let monotonic = default_timebase(Family::Monotonic).unwrap();
        let boottime = default_timebase(Family::Boottime).unwrap();
        assert_eq!(clock::family_of(monotonic), Some(Family::Monotonic));
        assert_eq!(clock::family_of(boottime), Some(Family::Boottime));
        assert_ne!(monotonic, boottime);
        // Cpu tracks passage through each clock's own reading, so it has none.
        assert_eq!(default_timebase(Family::Cpu), None);
    }

    #[test]
    fn the_names_a_user_may_write_are_this_kernels_own() {
        let named = clock::named();
        let boottime = named
            .iter()
            .find(|(name, _)| *name == "CLOCK_BOOTTIME")
            .map(|&(_, id)| id);
        let tai = named.iter().any(|(name, _)| *name == "CLOCK_TAI");
        if counts_suspended() {
            assert_eq!(boottime, Some(clock::MONOTONIC));
            assert!(tai, "15.0 has a TAI clock");
        } else {
            assert_eq!(boottime, Some(clock::UPTIME));
            assert!(!tai, "before 15.0 there is no TAI clock");
        }
        // The FreeBSD-only Cpu clocks are nameable in both.
        for name in ["CLOCK_VIRTUAL", "CLOCK_PROF"] {
            assert!(named.iter().any(|(known, _)| *known == name), "{name}");
        }
    }

    #[test]
    fn the_tai_clock_carries_the_offset_only_where_it_exists() {
        assert_eq!(clock::is_tai(clock::TAI), counts_suspended());
        assert!(!clock::is_tai(clock::REALTIME));
    }

    #[test]
    fn the_probe_agrees_with_a_bare_settimeofday() {
        // A `settimeofday` with neither a time nor a timezone is a privilege check and nothing
        // more, made under the name that call asks for the privilege by.
        // Safety: with both pointers null the kernel reads nothing and writes nothing.
        let bare = unsafe { raw_syscall(sys::SETTIMEOFDAY, [0; SYSCALL_ARGS]) };
        assert_eq!(
            may_set_the_clock(),
            !bare.refused,
            "clock_settime and settimeofday disagree about this process's privilege"
        );
    }

    #[test]
    fn a_refused_call_reports_itself_the_way_libc_does() {
        // Safety: an unknown clock id is refused before the kernel reads the buffer.
        let refused = unsafe { genuine_clock_gettime(0x7fff_ffff, std::ptr::null_mut()) };
        assert_eq!(refused, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
    }

    #[test]
    fn the_genuine_clocks_read() {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // Safety: `ts` is a live, correctly typed buffer.
        let read = unsafe { genuine_clock_gettime(clock::REALTIME, &raw mut ts) };
        assert_eq!(read, 0);
        assert!(
            ts.tv_sec > 1_700_000_000,
            "the wall clock read {}",
            ts.tv_sec
        );
        for &(name, id) in clock::named() {
            // Safety: as above, for every clock this kernel's column names.
            let read = unsafe { genuine_clock_gettime(id, &raw mut ts) };
            // The TAI clock is refused with `EINVAL` until a time daemon has told the kernel the
            // TAI offset.
            if id == clock::TAI && read != 0 {
                assert_eq!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(libc::EINVAL),
                    "{name}"
                );
                continue;
            }
            assert_eq!(read, 0, "{name}");
        }
    }

    /// The monotonic clock through the system call, which is what libc's reading is held against.
    fn monotonic_by_number() -> Nanos {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // Safety: `ts` is a live, correctly typed buffer.
        let read = unsafe {
            genuine_syscall(
                sys::CLOCK_GETTIME,
                [
                    libc::c_long::from(clock::MONOTONIC),
                    as_arg(&raw mut ts),
                    0,
                    0,
                    0,
                    0,
                ],
            )
        };
        assert_eq!(read, 0);
        Nanos::from_timespec(&ts)
    }

    #[test]
    fn once_primed_the_genuine_clock_reads_through_libc() {
        prime_genuine();
        assert!(!LIBC_CLOCK.load(Ordering::Relaxed).is_null());

        let before = monotonic_by_number();
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // Safety: `ts` is a live, correctly typed buffer.
        let answered = unsafe { genuine_clock_gettime(clock::MONOTONIC, &raw mut ts) };
        let after = monotonic_by_number();
        assert_eq!(answered, 0);
        let read = Nanos::from_timespec(&ts);
        assert!(
            before <= read && read <= after,
            "libc read {read:?}, outside the system calls around it at {before:?} and {after:?}"
        );

        // Safety: as above; an unknown clock id is refused before anything is written.
        let refused = unsafe { genuine_clock_gettime(0x7fff_ffff, &raw mut ts) };
        assert_eq!(refused, -1);
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EINVAL)
        );
    }

    #[test]
    fn the_process_times_are_the_ones_libc_answers() {
        let empty = libc::tms {
            tms_utime: 0,
            tms_stime: 0,
            tms_cutime: 0,
            tms_cstime: 0,
        };
        let (mut before, mut after) = (empty, empty);
        // Safety: the buffer is a live, correctly typed `tms`.
        let elapsed_before = unsafe { libc::times(&raw mut before) };
        let read = genuine_times().expect("the calls times is built from answer");
        // Safety: as above.
        let elapsed_after = unsafe { libc::times(&raw mut after) };
        let elapsed = ticks::narrow::<libc::clock_t>(read.elapsed);
        assert!(
            (elapsed_before..=elapsed_after).contains(&elapsed),
            "elapsed {elapsed}, outside {elapsed_before}..={elapsed_after}"
        );
        let tms = read.tms();
        for (field, low, mid, high) in [
            (
                "tms_utime",
                before.tms_utime,
                tms.tms_utime,
                after.tms_utime,
            ),
            (
                "tms_stime",
                before.tms_stime,
                tms.tms_stime,
                after.tms_stime,
            ),
            (
                "tms_cutime",
                before.tms_cutime,
                tms.tms_cutime,
                after.tms_cutime,
            ),
            (
                "tms_cstime",
                before.tms_cstime,
                tms.tms_cstime,
                after.tms_cstime,
            ),
        ] {
            assert!(
                (low..=high).contains(&mid),
                "{field} {mid}, outside {low}..={high}"
            );
        }
    }
}
