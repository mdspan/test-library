//! macOS: dyld binds each call to the library that exports the name, so this library reaches the
//! program through the `__DATA,__interpose` section: a table of pairs, replacement and replacee,
//! that dyld applies to every image in the process but the one the table came from.
//!
//! `replacements!` emits each function and its row from one list, because a replacement with no
//! row is never called. Every replacement has a private name, `libtimewarp_clock_gettime` and the
//! rest, and no libc name is exported, so each replacee resolves to libSystem.
//!
//! Some names have more than one spelling, chosen by the ABI the program was compiled against. On
//! `x86_64`, `select` has three (the plain one of 10.4, the conforming `$1050`, and the
//! `$DARWIN_EXTSN` of the unlimited descriptor sets), `pselect` has rows for the last two, and the
//! four `stat` names carry the `$INODE64` of the wider buffer. aarch64 has one spelling of each.
//! Each spelling is a row of its own, because dyld matches a row by address, and `build.rs` asks
//! the linker which spellings exist. Each row calls the genuine function of its own spelling,
//! because the spellings differ: the conforming `select` and `pselect` reject more than
//! `FD_SETSIZE` descriptors, the `$DARWIN_EXTSN` ones take sets of any width, and those of 10.4 on
//! `x86_64` reject neither and wait at least 10 ms for any shorter nonzero timeout.
//!
//! Every row catches the program's own call and any library outside the shared cache. dyld
//! rewrites pointers only, so a call one library of the cache makes into another reaches a row
//! when it goes through a pointer. On `x86_64` every such call goes through one. On arm64 the
//! cache builder turned them into direct branches, except for the names it keeps interposable,
//! which among ours are `time`, `ftime`, `times`, `poll`, `pthread_cond_timedwait`, `setitimer`,
//! `getitimer`, `stat`, `fstat`, and `lstat`. A call inside one library is a direct branch on
//! both. "The cache's own use" below is the calls that reach no row by that rule.
//!
//! No row catches a call to another name. A row misses the cache's own use of its name and nothing
//! else, with these exceptions and notes:
//!
//! - `clock_gettime` also misses reads inside the cache that reach the commpage without calling it.
//! - The four `mach_*_time` names also miss a program that reads the counter register or the
//!   commpage itself.
//! - `host_get_clock_service` converts nothing: the port it returns is a name, and the read on
//!   that name is the `clock_get_time` row. A read on a port from one of the cache's own calls
//!   passes through.
//! - `clock_get_time` misses a port no row handed out, and the `mach_msg` a caller could send the
//!   port itself.
//! - `times` is scaled once: its genuine answer is built from `getrusage` and `gettimeofday`
//!   called from this library.
//! - `nanosleep` misses the `sleep` and `usleep` libSystem builds out of it, which is why each of
//!   those is a row too.
//! - `kevent_qos` converts nothing, because the call names no deadline. The timers a caller arms
//!   through it as events, libdispatch's among them, stay genuine.
//! - `pthread_cond_timedwait` misses the relative form beside it, which belongs to no group.
//! - The four `stat` names also miss the unsuffixed `x86_64` names, which fill a buffer of another
//!   shape and so have no row.
//! - `clock`, `sleep`, `usleep`, `aio_suspend`, `alarm`, `utime`, and `lutimes` miss nothing.
//!
//! Nothing is converted twice or converted back. No row calls another row: each answers from the
//! session, and a genuine call goes through this library's own import of the name, which dyld
//! binds past the table. Where libSystem builds a genuine function out of another name the table
//! carries (`utime` and `lutimes` out of `utimes`, the counter clocks out of the `mach_*_time`
//! names, the remainder of a cut-short `nanosleep` out of `clock_get_time`), the genuine side is
//! built here through this library's own imports, because on `x86_64` libSystem's inner call
//! would reach a row.

use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{genuine, interpose, mach, setter, stamp, timer, wait};

/// Whether the main executable is a program the Go toolchain linked, as [`recognise_go`] found.
static GO_PROGRAM: AtomicBool = AtomicBool::new(false);

/// What the Go linker starts a program's build information with.
const GO_BUILD_INFO_MAGIC: &[u8] = b"\xff Go buildinf:";

unsafe extern "C" {
    /// The main executable's Mach-O header, mapped for the life of the process.
    fn _NSGetMachExecuteHeader() -> *const c_void;
    /// Where the section `segment,section` of the image at `header` is mapped, with its length in
    /// `size`, or null for a section the image does not have.
    fn getsectiondata(
        header: *const c_void,
        segment: *const c_char,
        section: *const c_char,
        size: *mut libc::c_ulong,
    ) -> *mut u8;
}

/// Finds out whether the program is Go's. The Go linker keeps a program's build information in
/// `__DATA,__go_buildinfo`, whether it links the program itself or hands it to the system linker.
pub(crate) fn recognise_go() {
    // Safety: takes nothing, and answers a header that stays mapped.
    let header = unsafe { _NSGetMachExecuteHeader() };
    if header.is_null() {
        return;
    }
    let mut size: libc::c_ulong = 0;
    // Safety: `header` is the main executable's, and both names are NUL-terminated.
    let data = unsafe {
        getsectiondata(
            header,
            c"__DATA".as_ptr(),
            c"__go_buildinfo".as_ptr(),
            &raw mut size,
        )
    };
    if data.is_null() || usize::try_from(size).map_or(true, |len| len < GO_BUILD_INFO_MAGIC.len()) {
        return;
    }
    // Safety: `getsectiondata` answered at least this many bytes mapped at `data`.
    let start = unsafe { std::slice::from_raw_parts(data, GO_BUILD_INFO_MAGIC.len()) };
    GO_PROGRAM.store(start == GO_BUILD_INFO_MAGIC, Ordering::Relaxed);
}

/// Whether the program is Go's.
///
/// The Go runtime makes its own pauses through `usleep` here (a yield, and the backoff of its
/// scheduler and its locks), and Go code sleeps on the runtime's timers. So in a Go program the
/// row for `usleep` leaves every call genuine, which keeps those pauses at their genuine length
/// under any rate and under a frozen clock.
pub(crate) fn go_program() -> bool {
    GO_PROGRAM.load(Ordering::Relaxed)
}

/// One row of the table dyld reads at load: the replacement, and the function it stands in for.
#[repr(C)]
struct Row {
    /// Ours, which every call to `replacee` outside this library reaches instead.
    replacement: *const c_void,
    /// libSystem's, bound by the loader like any other reference to a name it exports.
    replacee: *const c_void,
}

// Safety: a row is two addresses of functions that live as long as the process, written once by
// the loader before any thread of the program exists and only read afterwards.
unsafe impl Sync for Row {}

// The names libc's own bindings do not spell for this platform, spell for one architecture of it,
// or spell only behind a deprecation. The binding for `select` and for the `stat` names is the
// suffixed one on `x86_64` and the plain one on aarch64, and the plain spelling of a `stat` name
// on `x86_64` fills a narrower buffer than the one this libc declares. A row has to name the
// address it means, so each is written out here.
unsafe extern "C" {
    /// The CPU time this process has consumed, in `CLOCKS_PER_SEC` units.
    fn clock() -> libc::clock_t;
    /// C11's own wall-clock read.
    fn timespec_get(ts: *mut libc::timespec, base: libc::c_int) -> libc::c_int;
    /// The wall clock in whole seconds and milliseconds, which POSIX withdrew and macOS kept.
    fn ftime(tp: *mut interpose::Timeb) -> libc::c_int;

    /// The unsuffixed `select`, which on `x86_64` is the wait as 10.4 defined it.
    #[link_name = "select"]
    fn plain_select(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *mut libc::timeval,
    ) -> libc::c_int;

    /// The conforming `select` of 10.5, which `x86_64` keeps under a suffix and aarch64 does not
    /// have at all: there the one spelling above is already this one.
    #[cfg(darwin_select_1050)]
    #[link_name = "select$1050"]
    fn select_1050(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *mut libc::timeval,
    ) -> libc::c_int;

    /// The `select` a program compiled against the Darwin extensions calls, which takes descriptor
    /// sets of any width.
    #[cfg(darwin_select_extsn)]
    #[link_name = "select$DARWIN_EXTSN"]
    fn select_extsn(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *mut libc::timeval,
    ) -> libc::c_int;

    /// The same for `pselect`.
    #[cfg(darwin_pselect_extsn)]
    #[link_name = "pselect$DARWIN_EXTSN"]
    fn pselect_extsn(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *const libc::timespec,
        sigmask: *const libc::sigset_t,
    ) -> libc::c_int;

    /// The `stat` that fills the buffer this libc declares.
    #[cfg_attr(darwin_inode64, link_name = "stat$INODE64")]
    #[cfg_attr(not(darwin_inode64), link_name = "stat")]
    fn wide_stat(path: *const c_char, buf: *mut libc::stat) -> libc::c_int;

    /// The `fstat` of that set.
    #[cfg_attr(darwin_inode64, link_name = "fstat$INODE64")]
    #[cfg_attr(not(darwin_inode64), link_name = "fstat")]
    fn wide_fstat(fd: libc::c_int, buf: *mut libc::stat) -> libc::c_int;

    /// The `lstat` of that set.
    #[cfg_attr(darwin_inode64, link_name = "lstat$INODE64")]
    #[cfg_attr(not(darwin_inode64), link_name = "lstat")]
    fn wide_lstat(path: *const c_char, buf: *mut libc::stat) -> libc::c_int;

    /// The `fstatat` of that set.
    #[cfg_attr(darwin_inode64, link_name = "fstatat$INODE64")]
    #[cfg_attr(not(darwin_inode64), link_name = "fstatat")]
    fn wide_fstatat(
        dirfd: libc::c_int,
        path: *const c_char,
        buf: *mut libc::stat,
        flags: libc::c_int,
    ) -> libc::c_int;

    /// Ticks of the counter that stops while the machine sleeps.
    fn mach_absolute_time() -> u64;

    /// The same counter read from the last tick rather than from the hardware.
    #[cfg(darwin_mach_approximate_time)]
    fn mach_approximate_time() -> u64;

    /// Ticks of the counter that keeps counting while the machine sleeps.
    #[cfg(darwin_mach_continuous_time)]
    fn mach_continuous_time() -> u64;

    /// The same read from the last tick.
    #[cfg(darwin_mach_continuous_approximate_time)]
    fn mach_continuous_approximate_time() -> u64;

    /// A clock read in nanoseconds, under the ids `clock_gettime` takes.
    fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;

    /// A sleep until the counter reads a given tick.
    fn mach_wait_until(deadline: u64) -> libc::kern_return_t;

    /// A port naming one of the Mach clocks.
    fn host_get_clock_service(
        host: libc::host_t,
        id: libc::c_int,
        port: *mut libc::mach_port_t,
    ) -> libc::kern_return_t;

    /// A read on such a port.
    fn clock_get_time(port: libc::mach_port_t, at: *mut mach::MachTimespec) -> libc::kern_return_t;

    /// `kevent_qos`, a name Apple keeps private and the SDK may not expose.
    #[cfg(darwin_kevent_qos)]
    fn kevent_qos(
        kq: libc::c_int,
        changelist: *const c_void,
        nchanges: libc::c_int,
        eventlist: *mut c_void,
        nevents: libc::c_int,
        data_out: *mut c_void,
        data_available: *mut libc::size_t,
        flags: libc::c_uint,
    ) -> libc::c_int;
}

/// Declares the replacements: each function the program reaches, and the row that puts it there.
///
/// One list emits both, because a replacement with no row is never called and still compiles. A
/// test reads the rows back out of the built library.
macro_rules! replacements {
    ($(
        $(#[doc = $doc:expr])*
        $(#[cfg($on:meta)])?
        replaces $genuine:path;
        fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty $body:block
    )*) => {
        $(
            $(#[doc = $doc])*
            ///
            /// # Safety
            /// Called by the program with libc's contract for this function.
            $(#[cfg($on)])?
            #[unsafe(no_mangle)]
            pub(super) unsafe extern "C" fn $name($($arg: $ty),*) -> $ret $body
        )*

        /// The number of rows: one per replacement above that this build has a name for.
        const ROWS: usize = [$( $(#[cfg($on)])? stringify!($name) ),*].len();

        /// The table dyld reads at load and applies to every image in the process but ours.
        /// `#[used]` keeps the linker from stripping it, because nothing in this library reads it.
        #[used]
        #[unsafe(link_section = "__DATA,__interpose")]
        #[expect(
            clippy::fn_to_numeric_cast_any,
            reason = "a row is two addresses, which is how dyld reads the table, and taking a \
                      function's address as data is the cast"
        )]
        static TABLE: [Row; ROWS] = [$(
            $(#[cfg($on)])?
            Row {
                replacement: $name as *const c_void,
                replacee: $genuine as *const c_void,
            }
        ),*];
    };
}

replacements! {
    /// A clock read in a `timespec`, under the id the program named.
    replaces libc::clock_gettime;
    fn libtimewarp_clock_gettime(clock: libc::clockid_t, ts: *mut libc::timespec) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { interpose::clock_gettime(clock, ts) }
    }

    /// The wall clock in a `timeval`.
    replaces libc::gettimeofday;
    fn libtimewarp_gettimeofday(tv: *mut libc::timeval, tz: *mut c_void) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { interpose::gettimeofday(tv, tz) }
    }

    /// The wall clock in whole seconds.
    replaces libc::time;
    fn libtimewarp_time(t: *mut crate::TimeT) -> crate::TimeT {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { interpose::time(t) }
    }

    /// C11's own wall-clock read, which answers the base it was given.
    replaces timespec_get;
    fn libtimewarp_timespec_get(ts: *mut libc::timespec, base: libc::c_int) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { interpose::timespec_get(ts, base) }
    }

    /// The wall clock in whole seconds and milliseconds, for a program old enough to ask this way.
    replaces ftime;
    fn libtimewarp_ftime(tp: *mut interpose::Timeb) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { interpose::ftime(tp) }
    }

    /// The CPU time this process has consumed, which takes no argument and so needs no contract.
    replaces clock;
    fn libtimewarp_clock() -> libc::clock_t {
        interpose::clock()
    }

    /// The process times: consumption in the buffer, elapsed time as the answer.
    replaces libc::times;
    fn libtimewarp_times(buf: *mut libc::tms) -> libc::clock_t {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { interpose::times(buf) }
    }

    /// The resource usage of a target, whose two times follow the Cpu family.
    replaces libc::getrusage;
    fn libtimewarp_getrusage(who: libc::c_int, usage: *mut libc::rusage) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { interpose::getrusage(who, usage) }
    }

    // The Mach clocks, which count in ticks; `mach` has the rules.

    /// Ticks of the counter that stops while the machine sleeps, which is the Monotonic family's.
    replaces mach_absolute_time;
    fn libtimewarp_mach_absolute_time() -> u64 {
        mach::mach_absolute_time()
    }

    /// The same counter read from the last tick, which is the same family.
    #[cfg(darwin_mach_approximate_time)]
    replaces mach_approximate_time;
    fn libtimewarp_mach_approximate_time() -> u64 {
        mach::mach_approximate_time()
    }

    /// Ticks of the counter that counts while the machine sleeps, which is Boottime's.
    #[cfg(darwin_mach_continuous_time)]
    replaces mach_continuous_time;
    fn libtimewarp_mach_continuous_time() -> u64 {
        mach::mach_continuous_time()
    }

    /// The same counter read from the last tick.
    #[cfg(darwin_mach_continuous_approximate_time)]
    replaces mach_continuous_approximate_time;
    fn libtimewarp_mach_continuous_approximate_time() -> u64 {
        mach::mach_continuous_approximate_time()
    }

    /// A clock read in nanoseconds, which follows the family of the id it was handed.
    replaces clock_gettime_nsec_np;
    fn libtimewarp_clock_gettime_nsec_np(clock: libc::clockid_t) -> u64 {
        mach::clock_gettime_nsec_np(clock)
    }

    /// A port naming one of the Mach clocks, remembered so that a read on it knows which.
    replaces host_get_clock_service;
    fn libtimewarp_host_get_clock_service(
        host: libc::host_t,
        id: libc::c_int,
        port: *mut libc::mach_port_t,
    ) -> libc::kern_return_t {
        // Safety: the caller is the program, calling under Mach's contract.
        unsafe { mach::host_get_clock_service(host, id, port) }
    }

    /// A read on such a port, which answers whichever clock the port names.
    replaces clock_get_time;
    fn libtimewarp_clock_get_time(
        port: libc::mach_port_t,
        at: *mut mach::MachTimespec,
    ) -> libc::kern_return_t {
        // Safety: the caller is the program, calling under Mach's contract.
        unsafe { mach::clock_get_time(port, at) }
    }

    // The sleeps and the timeouts; `wait` has the rules.

    /// A sleep of a relative duration, which every other sleep here converts through.
    replaces libc::nanosleep;
    fn libtimewarp_nanosleep(
        req: *const libc::timespec,
        rem: *mut libc::timespec,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::nanosleep(req, rem) }
    }

    /// Whole seconds of sleep, which takes a count and so needs no contract.
    replaces libc::sleep;
    fn libtimewarp_sleep(seconds: libc::c_uint) -> libc::c_uint {
        wait::sleep(seconds)
    }

    /// Microseconds of sleep, which takes a count and so needs no contract. Genuine in a Go
    /// program, for the reason [`go_program`] gives.
    replaces libc::usleep;
    fn libtimewarp_usleep(micros: libc::useconds_t) -> libc::c_int {
        if go_program() {
            wait::genuine_usleep(micros)
        } else {
            wait::usleep(micros)
        }
    }

    /// A sleep to an absolute deadline in ticks, which converts through the timebase on both ends.
    replaces mach_wait_until;
    fn libtimewarp_mach_wait_until(deadline: u64) -> libc::kern_return_t {
        mach::mach_wait_until(deadline)
    }

    /// A wait on a set of descriptors with a timeout in milliseconds.
    replaces libc::poll;
    fn libtimewarp_poll(
        fds: *mut libc::pollfd,
        nfds: libc::nfds_t,
        timeout: libc::c_int,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::poll(fds, nfds, timeout) }
    }

    /// A wait on three sets of descriptors, in the spelling of 10.4.
    replaces plain_select;
    fn libtimewarp_select(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *mut libc::timeval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::select(genuine::select, nfds, readfds, writefds, exceptfds, timeout) }
    }

    /// The same wait in the conforming spelling of 10.5, which exists only on `x86_64`.
    #[cfg(darwin_select_1050)]
    replaces select_1050;
    fn libtimewarp_select_1050(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *mut libc::timeval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::select(genuine::select_1050, nfds, readfds, writefds, exceptfds, timeout) }
    }

    /// The same wait in the spelling a program compiled against the Darwin extensions calls.
    #[cfg(darwin_select_extsn)]
    replaces select_extsn;
    fn libtimewarp_select_extsn(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *mut libc::timeval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::select(genuine::select_extsn, nfds, readfds, writefds, exceptfds, timeout) }
    }

    /// The same again with a `timespec` timeout and a signal mask.
    replaces libc::pselect;
    fn libtimewarp_pselect(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *const libc::timespec,
        sigmask: *const libc::sigset_t,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::pselect(genuine::pselect, nfds, readfds, writefds, exceptfds, timeout, sigmask) }
    }

    /// The same in the Darwin-extensions spelling.
    #[cfg(darwin_pselect_extsn)]
    replaces pselect_extsn;
    fn libtimewarp_pselect_extsn(
        nfds: libc::c_int,
        readfds: *mut libc::fd_set,
        writefds: *mut libc::fd_set,
        exceptfds: *mut libc::fd_set,
        timeout: *const libc::timespec,
        sigmask: *const libc::sigset_t,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::pselect(genuine::pselect_extsn, nfds, readfds, writefds, exceptfds, timeout, sigmask) }
    }

    /// The platform's own wait on a set of events.
    replaces libc::kevent;
    fn libtimewarp_kevent(
        kq: libc::c_int,
        changelist: *const libc::kevent,
        nchanges: libc::c_int,
        eventlist: *mut libc::kevent,
        nevents: libc::c_int,
        timeout: *const libc::timespec,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::kevent(kq, changelist, nchanges, eventlist, nevents, timeout) }
    }

    /// The same over the wider event, which is a function of its own rather than a spelling.
    replaces libc::kevent64;
    fn libtimewarp_kevent64(
        kq: libc::c_int,
        changelist: *const libc::kevent64_s,
        nchanges: libc::c_int,
        eventlist: *mut libc::kevent64_s,
        nevents: libc::c_int,
        flags: libc::c_uint,
        timeout: *const libc::timespec,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::kevent64(kq, changelist, nchanges, eventlist, nevents, flags, timeout) }
    }

    /// The form that carries a quality-of-service class. It names no deadline, so the row converts
    /// nothing.
    #[cfg(darwin_kevent_qos)]
    replaces kevent_qos;
    fn libtimewarp_kevent_qos(
        kq: libc::c_int,
        changelist: *const c_void,
        nchanges: libc::c_int,
        eventlist: *mut c_void,
        nevents: libc::c_int,
        data_out: *mut c_void,
        data_available: *mut libc::size_t,
        flags: libc::c_uint,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe {
            wait::kevent_qos(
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
    }

    /// A condition variable with a deadline, which this platform always reads on the wall clock.
    replaces libc::pthread_cond_timedwait;
    fn libtimewarp_pthread_cond_timedwait(
        cond: *mut libc::pthread_cond_t,
        mutex: *mut libc::pthread_mutex_t,
        abstime: *const libc::timespec,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::pthread_cond_timedwait(cond, mutex, abstime) }
    }

    /// A wait for an asynchronous read, with a relative timeout.
    replaces libc::aio_suspend;
    fn libtimewarp_aio_suspend(
        list: *const *const libc::aiocb,
        nent: libc::c_int,
        timeout: *const libc::timespec,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { wait::aio_suspend(list, nent, timeout) }
    }

    // The timers; `timer` has the rules. This platform has no POSIX timers and no timerfd.

    /// An interval timer armed, which follows Realtime or Cpu by the timer it names.
    replaces libc::setitimer;
    fn libtimewarp_setitimer(
        which: libc::c_int,
        new_value: *const libc::itimerval,
        old_value: *mut libc::itimerval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { timer::setitimer(which, new_value, old_value) }
    }

    /// The same timer queried.
    replaces libc::getitimer;
    fn libtimewarp_getitimer(
        which: libc::c_int,
        curr_value: *mut libc::itimerval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { timer::getitimer(which, curr_value) }
    }

    /// Whole seconds of wall-clock alarm, which takes a count and so needs no contract.
    replaces libc::alarm;
    fn libtimewarp_alarm(seconds: libc::c_uint) -> libc::c_uint {
        timer::alarm(seconds)
    }

    // The file timestamps; `stamp` has the rules. The buffer here also carries a birth time, which
    // is faked with the rest.

    /// A file's timestamps by path.
    replaces wide_stat;
    fn libtimewarp_stat(path: *const c_char, buf: *mut libc::stat) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::stat(path, buf) }
    }

    /// The same by descriptor.
    replaces wide_fstat;
    fn libtimewarp_fstat(fd: libc::c_int, buf: *mut libc::stat) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::fstat(fd, buf) }
    }

    /// The same without following a link.
    replaces wide_lstat;
    fn libtimewarp_lstat(path: *const c_char, buf: *mut libc::stat) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::lstat(path, buf) }
    }

    /// The same relative to a directory.
    replaces wide_fstatat;
    fn libtimewarp_fstatat(
        dirfd: libc::c_int,
        path: *const c_char,
        buf: *mut libc::stat,
        flags: libc::c_int,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::fstatat(dirfd, path, buf, flags) }
    }

    /// A set in whole seconds, which this libc keeps as a call of its own.
    replaces libc::utime;
    fn libtimewarp_utime(path: *const c_char, times: *const libc::utimbuf) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::utime(path, times) }
    }

    /// A set in microseconds, by path.
    replaces libc::utimes;
    fn libtimewarp_utimes(
        path: *const c_char,
        times: *const libc::timeval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::utimes(path, times) }
    }

    /// The same by descriptor.
    replaces libc::futimes;
    fn libtimewarp_futimes(
        fd: libc::c_int,
        times: *const libc::timeval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::futimes(fd, times) }
    }

    /// The same without following a link.
    replaces libc::lutimes;
    fn libtimewarp_lutimes(
        path: *const c_char,
        times: *const libc::timeval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::lutimes(path, times) }
    }

    /// A set in nanoseconds, relative to a directory, which takes `UTIME_NOW` and `UTIME_OMIT`.
    replaces libc::utimensat;
    fn libtimewarp_utimensat(
        dirfd: libc::c_int,
        path: *const c_char,
        times: *const libc::timespec,
        flags: libc::c_int,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::utimensat(dirfd, path, times, flags) }
    }

    /// The same by descriptor.
    replaces libc::futimens;
    fn libtimewarp_futimens(
        fd: libc::c_int,
        times: *const libc::timespec,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { stamp::futimens(fd, times) }
    }

    // The setters; `setter` has the rules.

    /// The wall clock set from a `timeval`.
    replaces libc::settimeofday;
    fn libtimewarp_settimeofday(
        tv: *const libc::timeval,
        tz: *const c_void,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { setter::settimeofday(tv, tz) }
    }

    /// A clock set from a `timespec`, which succeeds for the wall clock alone.
    replaces libc::clock_settime;
    fn libtimewarp_clock_settime(
        clock: libc::clockid_t,
        tp: *const libc::timespec,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { setter::clock_settime(clock, tp) }
    }

    /// The wall clock moved by a delta, applied at once rather than slewed.
    replaces libc::adjtime;
    fn libtimewarp_adjtime(
        delta: *const libc::timeval,
        olddelta: *mut libc::timeval,
    ) -> libc::c_int {
        // Safety: the caller is the program, calling under libc's contract.
        unsafe { setter::adjtime(delta, olddelta) }
    }
}
