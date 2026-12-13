//! The interposer: the library a target loads.
//!
//! It runs before the program's `main`, joins or creates a session, and answers the clock from it.
//!
//! The shared object exports exactly the `no_mangle` items below and in `platform`: rustc's own
//! version script hides the rest. FreeBSD adds five names the assembler defines under a symbol
//! version, which libc keeps in an older shape beside the current one. On macOS the interpose
//! table is what puts an exported symbol in front of a program.

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod auxv;
mod genuine;
mod initial_env;
mod interpose;

// FreeBSD's interposition of the Go runtime's clock fallback routines. Also built under test on
// Linux, which unit-tests the platform-agnostic pieces.
#[cfg(any(
    all(target_os = "freebsd", feature = "vdso"),
    all(test, any(target_os = "linux", target_os = "freebsd"))
))]
mod go_locate;
#[cfg(any(
    all(target_os = "freebsd", feature = "vdso"),
    all(test, any(target_os = "linux", target_os = "freebsd"))
))]
mod go_shim;

mod platform;
mod setter;
mod stamp;
mod state;
mod timer;
mod wait;

mod clocks;

// The Mach clocks of macOS. The tick arithmetic is built under test on every platform.
#[cfg(any(target_os = "macos", test))]
mod mach;

// The clock source a target reads without libc. macOS hands Go libSystem, which interposition
// already reaches.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod vdso;

use std::fmt::Display;
use std::path::{Path, PathBuf};

use common::config::{self, BadValue, ENV_SHARED_FILE, EnvLookup, ProcessEnv, Settings};
use common::log::{self, Level};
use common::platform::genuine_clock_gettime;
use common::session::layout::{Fault, FaultCode, Header};
use common::session::{self, SessionError, Setup, naming};

/// What a process that fails closed exits with: the `EX_CONFIG` of `sysexits.h`.
const EX_CONFIG: libc::c_int = 78;

/// `time_t`, 64 bits on every target the library builds for.
///
/// The `libc` crate deprecates the name on musl, so this alias is the one place that names it.
#[cfg_attr(
    target_env = "musl",
    expect(
        deprecated,
        reason = "64 bits already on the musl targets this library builds for"
    )
)]
pub(crate) type TimeT = libc::time_t;

/// `suseconds_t`, the microseconds of a `timeval`: 32 bits on macOS and 64 elsewhere. Named here
/// alone, for the reason [`TimeT`] is.
#[cfg_attr(
    target_env = "musl",
    expect(
        deprecated,
        reason = "64 bits already on the musl targets this library builds for"
    )
)]
pub(crate) type SusecondsT = libc::suseconds_t;

/// The genuine reading of `clock`, for a hook loaded into a faked process.
///
/// # Safety
/// `ts` must be valid for writes of a `timespec`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn libtimewarp_genuine_clock_gettime(
    clock: libc::clockid_t,
    ts: *mut libc::timespec,
) -> libc::c_int {
    // Safety: the caller guarantees `ts`, which is exactly what the seam asks for.
    unsafe { genuine_clock_gettime(clock, ts) }
}

#[ctor::ctor]
fn constructor() {
    // C starts `main` with `errno` at 0. `start` makes calls that fail, such as `mkdir` on an
    // existing session directory, and on FreeBSD the initializer of the libthr this library links
    // can leave the `ESRCH` of a `thr_wake(-1)`.
    start();
    common::platform::set_errno(0);
}

/// Everything the library does before the program's `main`, in the order it has to happen.
fn start() {
    // Looks up the genuine side of every wait now, because a lookup takes the loader's lock and
    // nothing of the program's holds it yet. On macOS dyld bound them as imports at load.
    #[cfg(not(target_os = "macos"))]
    genuine::prime();
    // The same for the genuine clock. Must precede `vdso::install`, which points `AT_SYSINFO_EHDR`
    // away from the kernel's vDSO on Linux and withholds `AT_TIMEKEEP` on FreeBSD.
    common::platform::prime_genuine();
    // And the ratio the Mach counter runs at, which every reading of it converts through.
    #[cfg(target_os = "macos")]
    mach::prime();
    // And whether the program is Go's, whose runtime pauses through `usleep` here.
    #[cfg(target_os = "macos")]
    platform::recognise_go();
    // The environment the kernel laid out, and on Linux and FreeBSD the auxiliary vector behind it.
    // Must precede `publish`, whose `setenv` moves libc's pointer to a copy.
    initial_env::prime();
    // The unit test executable runs the steps above, whose results its tests read. It gets no
    // session: one would be left behind and would fake the clock the tests measure with.
    if cfg!(test) {
        return;
    }
    // A panic is caught, so that the target runs on genuine time and is not aborted.
    drop(std::panic::catch_unwind(attach_or_create));
}

fn attach_or_create() {
    // The configuration file holds the logging and exclusion variables too, so it is read first.
    // If it cannot be read, the environment alone decides the log sink and whether to exit.
    let settings = match Settings::load(ProcessEnv) {
        Ok(settings) => settings,
        Err(bad) => {
            log::init(&ProcessEnv);
            return report_failure(&ProcessEnv, &bad);
        }
    };

    // Before anything else that can fail. The logging variables are per process, so a process
    // joining a session reads them too.
    log::init(&settings);

    // Decided before a session is touched: an excluded command never attaches, creates, or faults.
    let names = command_names();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    match config::excluded(&settings, &names) {
        Ok(true) => return,
        Ok(false) => {}
        Err(bad) => return report_failure(&settings, &bad),
    }

    if let Some(inherited) = ProcessEnv.nonempty(ENV_SHARED_FILE) {
        // The inherited path wins over everything else the environment says.
        match session::attach(Path::new(&inherited)) {
            Ok(session) => {
                // Children get the absolute path, which stays valid after a change of directory.
                if session.path() != Path::new(&inherited) {
                    name_for_children(session.path());
                }
                join(session);
            }
            // The session the parent named is gone or unusable, so no session records the failure.
            Err(reason) => report_failure(&settings, &reason),
        }
        return;
    }

    let dir = match naming::session_dir_from_env(&settings) {
        Ok(dir) => dir,
        // A relative directory with no working directory to take it against is as unusable as a
        // directory that cannot be made.
        Err(err) => return report_failure(&settings, &SessionError::Io(err)),
    };
    let created = Setup::from_env(&settings, dir.clone())
        .map_err(SessionError::from)
        .and_then(|setup| session::create(&setup));
    match created {
        Ok(session) => publish(session),
        Err(SessionError::BadValue(bad)) => fall_back(&settings, dir, &bad),
        // An unusable directory leaves no place for a session file, so nothing can be recorded.
        Err(reason) => report_failure(&settings, &reason),
    }
}

/// Installs the session and names it for whatever this process execs, so its children attach to it.
fn publish(session: session::Session) {
    name_for_children(session.path());
    install(session);
}

/// Names `path`, which [`session::Session::path`] keeps absolute, as the session whatever this
/// process execs attaches to: in libc's environment, and then in the one the process started with,
/// which is what a Go runtime hands its children.
///
/// The configuration file's and the log's paths are made absolute for the children too: each
/// process reads them again, possibly from another directory.
fn name_for_children(path: &Path) {
    set_variable(ENV_SHARED_FILE, path.as_os_str());
    initial_env::name_session(path);
    for name in [config::ENV_CONFIG, config::ENV_LOG] {
        let Some(value) = ProcessEnv.nonempty(name) else {
            continue;
        };
        let given = Path::new(&value);
        if given.is_absolute() {
            continue;
        }
        if let Ok(absolute) = naming::absolute(given) {
            set_variable(name, absolute.as_os_str());
            initial_env::rename(name, absolute.as_os_str());
        }
    }
}

/// Sets `name` to `value` in libc's environment, through libc's own `setenv` on Linux and FreeBSD,
/// where a program that defines a `setenv` of its own, as bash does, would otherwise take the call.
fn set_variable(name: &str, value: &std::ffi::OsStr) {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use std::os::unix::ffi::OsStrExt as _;

        if let (Ok(name), Ok(value)) = (
            std::ffi::CString::new(name),
            std::ffi::CString::new(value.as_bytes()),
        ) {
            // Safety: both strings are live and NUL-terminated, and a constructor runs before
            // `main`, so nothing in the program is reading `environ` yet to race this write.
            let set = unsafe { genuine::setenv(name.as_ptr(), value.as_ptr(), 1) };
            if set.is_some() {
                return;
            }
        }
    }
    // Safety: as above.
    unsafe { std::env::set_var(name, value) };
}

/// Hands the session to the process for good: the mapped header, the hook in front of its keeper,
/// and the lock file a setter takes the write lock on.
fn install(session: session::Session) {
    let lock_file = naming::lock_path(session.path());
    let (header, hook) = session.leak();
    state::install(header, hook, lock_file);
    // After the session, so a read through the synthetic vDSO on Linux, or through the Go fallback
    // routines interposed on FreeBSD, reads the session.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    vdso::install(header);
}

/// Joins the session this process inherited, loading the hook it names.
///
/// A hook that fails to load is recorded as a fault in the session, where a controller can read
/// it, before this process runs on genuine time or exits.
fn join(mut session: session::Session) {
    match session.load_hook() {
        Ok(()) => install(session),
        // Genuine, never half-faked: a hook that failed while the session's settings applied would
        // fake the wrong thing silently. The session stays as it is for whoever else attaches.
        Err(bad) => report_failure_in(session.header(), &bad),
    }
}

/// A creator that cannot set up what the environment asked for.
///
/// The process keeps running on genuine time: the null keeper, with no hook. The session is still
/// published, carrying the fault, so that children attach to it and a controller can read it.
fn fall_back(env: &impl EnvLookup, dir: PathBuf, bad: &BadValue) {
    // Nothing is on disk yet, so a creator that leaves here leaves the directory clean.
    report_failure(env, bad);

    let setup = Setup::fallback(env, dir);
    match session::create_faulted(&setup, Fault::new(FaultCode::BadValue, std::process::id())) {
        Ok(session) => publish(session),
        // No place for a file, so the bad value stays in the log alone.
        Err(reason) => common::log!(Level::Error, "{reason}"),
    }
}

/// Reports a failure in a session that outlives this process: the fault slot first, then the
/// `error` line, then the exit when the session fails closed.
///
/// The first fault wins. The session's own flag decides whether this process exits, because an
/// attacher reads none of the setup variables.
fn report_failure_in(header: &Header, reason: &dyn Display) {
    header.record_fault(Fault::new(FaultCode::BadValue, std::process::id()));
    common::log!(Level::Error, "{reason}");
    if session::fails_closed(Some(header), &ProcessEnv) {
        fail_closed(reason);
    }
}

/// Reports a failure that has no session to be recorded in: the `error` line, and the exit when
/// this process fails closed.
///
/// With no header, the variable in `env` alone decides whether the process exits.
fn report_failure(env: &impl EnvLookup, reason: &dyn Display) {
    common::log!(Level::Error, "{reason}");
    if session::fails_closed(None, env) {
        fail_closed(reason);
    }
}

/// One line to the program's own stderr, then `_exit`, which runs none of the program's `atexit`
/// handlers.
fn fail_closed(reason: &dyn Display) -> ! {
    log::Sink::stderr().write(Level::Error, format_args!("{reason}"));
    // Safety: `_exit` ends the process, so nothing here can be reached afterwards.
    unsafe { libc::_exit(EX_CONFIG) }
}

/// The names the command lists are matched against: the basenames of the file this process runs
/// and of the path it was executed as, which differ under a symbolic link (`sh` to `dash`).
fn command_names() -> Vec<String> {
    let mut names: Vec<String> = [own_command(), invoked_command()]
        .into_iter()
        .flatten()
        .collect();
    names.dedup();
    names
}

/// The basename of the file this process runs, or `None` when it cannot be learned.
///
/// The path is resolved because `std::env::current_exe` on macOS returns the path the program was
/// started by, which may be a symbolic link. A path that fails to resolve is used as returned.
fn own_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    Some(exe.file_name()?.to_string_lossy().into_owned())
}

/// The basename of the path this process was executed as, a link's own name when it was executed
/// through one, or `None` when it cannot be learned: `AT_EXECFN`, the path `execve` was handed.
#[cfg(target_os = "linux")]
fn invoked_command() -> Option<String> {
    // Safety: `getauxval` takes a tag and answers a number, touching nothing of ours.
    let path = unsafe { libc::getauxval(libc::AT_EXECFN) };
    let path: *const libc::c_char = std::ptr::with_exposed_provenance(usize::try_from(path).ok()?);
    if path.is_null() {
        return None;
    }
    // Safety: the kernel put a NUL-terminated path there, which lives as long as the process.
    let path = unsafe { std::ffi::CStr::from_ptr(path) };
    basename(path.to_bytes())
}

/// The same from `AT_EXECPATH`, which the kernel gives as the program named it when the name is
/// absolute, as a shell's search of `PATH` makes it.
#[cfg(target_os = "freebsd")]
fn invoked_command() -> Option<String> {
    let mut path = [0u8; 1024];
    let len = libc::c_int::try_from(path.len()).ok()?;
    // Safety: the buffer is ours and `len` bytes long, which is all `elf_aux_info` writes.
    let asked = unsafe { libc::elf_aux_info(libc::AT_EXECPATH, path.as_mut_ptr().cast(), len) };
    if asked != 0 {
        return None;
    }
    let end = path.iter().position(|&byte| byte == 0)?;
    basename(path.get(..end)?)
}

/// The same from `argv[0]`, which is the name the program was started by on macOS.
#[cfg(target_os = "macos")]
fn invoked_command() -> Option<String> {
    // Safety: `_NSGetArgv` takes nothing and answers the address of a process-wide word.
    let slot = unsafe { libc::_NSGetArgv() };
    // Safety: that word holds `argv` for the life of the process.
    let argv = unsafe { *slot };
    if argv.is_null() {
        return None;
    }
    // Safety: `argv` is the process's own argument array, whose first entry is null or a string.
    let first = unsafe { *argv };
    if first.is_null() {
        return None;
    }
    // Safety: the entry is a NUL-terminated string that lives as long as the process.
    let name = unsafe { std::ffi::CStr::from_ptr(first) };
    basename(name.to_bytes())
}

/// The last component of a path, or `None` for a path with none.
fn basename(path: &[u8]) -> Option<String> {
    use std::os::unix::ffi::OsStrExt as _;

    let name = Path::new(std::ffi::OsStr::from_bytes(path)).file_name()?;
    Some(name.to_string_lossy().into_owned())
}
