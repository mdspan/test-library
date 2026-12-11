//! The interposer: the library a target loads.
//!
//! It runs before the program's `main`, joins or creates a session, and answers the clock from it.
//!
//! What the shared object exports is exactly the `no_mangle` items below and in `platform`:
//! rustc's own version script hides the rest, and a second one of ours cannot be added because a
//! linker takes only one anonymous version tag. FreeBSD adds five names the assembler defines
//! under a symbol version, which libc keeps in an older shape beside the current one. dyld is told
//! the same list another way, as the exported symbols of the image, and what puts those in front
//! of a program there is the interpose table rather than the name.

// The auxiliary vector, found past the environment the kernel laid out: what the vDSO and the
// FreeBSD Go fallback are posed through, and what tells that environment from a copy of it.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod auxv;
mod genuine;
mod initial_env;
mod interpose;

// The FreeBSD mechanism that reaches the Go runtime's clock reads by interposing its own fallback
// routines: the entry shims and their scratch stacks, and recognising and rewriting the routines.
// Built here so a Linux host can compile and unit-test the platform-agnostic pieces; the FreeBSD
// pose path, which wires them in, is elsewhere.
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

// Which clock an object of the program's was built with, for the calls that name none: a condition
// variable or a timer on Linux and FreeBSD, a Mach clock port on macOS.
mod clocks;

// The Mach clocks, which macOS has and neither of the others does. The arithmetic that turns their
// ticks into nanoseconds is built under test everywhere, so its cases run wherever the suite does.
#[cfg(any(target_os = "macos", test))]
mod mach;

// Posing as what a target reads the clock from without libc: the vDSO on Linux. On FreeBSD it
// withholds the timekeep entry and interposes the Go runtime's clock fallback routines. macOS
// hands Go libSystem, which interposition already reaches.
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
/// The `libc` crate marks the name deprecated on musl, ahead of widening it on musl's 32-bit
/// targets, so this alias is the one place that names it.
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
/// Everything else in this library that names a clock is faked, so this is the only way back to
/// what the operating system actually says.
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
    // C starts `main` with `errno` at 0. The start below makes calls that are refused on the way,
    // `mkdir` on a session directory that is already there among them, and on FreeBSD the
    // initializer of the libthr this library links runs first and can leave the `ESRCH` of a
    // `thr_wake(-1)`.
    start();
    common::platform::set_errno(0);
}

/// Everything the library does before the program's `main`, in the order it has to happen.
fn start() {
    // The genuine side of every wait, found before the program can call one. A lookup takes the
    // loader's own lock, and this is the one moment where nothing of the program's is holding it.
    // macOS has nothing to find: dyld bound every genuine function there as an import at load.
    #[cfg(not(target_os = "macos"))]
    genuine::prime();
    // The same for the genuine clock. On Linux and FreeBSD this also has to come before
    // `vdso::install` changes the auxiliary vector: on Linux it points `AT_SYSINFO_EHDR` away from
    // the kernel's vDSO, and on FreeBSD it withholds `AT_TIMEKEEP`, the entry naming the kernel's
    // timekeep page that libc reads.
    common::platform::prime_genuine();
    // And the ratio the Mach counter runs at, which every reading of it converts through.
    #[cfg(target_os = "macos")]
    mach::prime();
    // And whether the program is Go's, whose runtime pauses through `usleep` here.
    #[cfg(target_os = "macos")]
    platform::recognise_go();
    // The environment the kernel laid out, and on Linux and FreeBSD the auxiliary vector behind it,
    // before libc's pointer can be moved off it: `publish` below writes a variable of ours, and a
    // libc that grows the environment moves it to a copy.
    initial_env::prime();
    // The unit tests' own executable compiles these sources too, and its tests read what the steps
    // above found. A session is not for it: one built from whatever environment runs the tests
    // would be left behind, and would fake the clock the tests measure with.
    if cfg!(test) {
        return;
    }
    // We are inside somebody else's program before its `main`. A panic here would abort a process
    // that has done nothing wrong, so the worst case is that the target runs on genuine time.
    drop(std::panic::catch_unwind(attach_or_create));
}

fn attach_or_create() {
    // The configuration file holds the logging and exclusion variables as well as the session's,
    // so nothing can be decided before it is read. A file that cannot be read leaves the
    // environment alone to say where the failure is logged and whether the process exits over it.
    let settings = match Settings::load(ProcessEnv) {
        Ok(settings) => settings,
        Err(bad) => {
            log::init(&ProcessEnv);
            return report_failure(&ProcessEnv, &bad);
        }
    };

    // Before anything else that can fail, and read afresh at every exec: the logging variables say
    // where this process writes, not how the session behaves, so a process joining somebody else's
    // session reads them too.
    log::init(&settings);

    // The decision is per process, made before the session is touched at all, attaching or
    // creating alike, so an excluded command never attaches, never creates, and never faults.
    let names = command_names();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    match config::excluded(&settings, &names) {
        Ok(true) => return,
        Ok(false) => {}
        Err(bad) => return report_failure(&settings, &bad),
    }

    if let Some(inherited) = ProcessEnv.nonempty(ENV_SHARED_FILE) {
        // The inherited path always wins, whatever else the environment says: a session built from
        // this environment instead would fake something nobody asked for.
        match session::attach(Path::new(&inherited)) {
            Ok(session) => {
                // The children get the session's absolute path, which a relative inherited one
                // would stop matching once a process changes directory.
                if session.path() != Path::new(&inherited) {
                    name_for_children(session.path());
                }
                join(session);
            }
            // The session the parent named is gone or unusable, so there is none to record the
            // failure in either.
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

/// Installs the session and names it for whatever this process execs, so its children attach to it
/// rather than making one of their own.
fn publish(session: session::Session) {
    name_for_children(session.path());
    install(session);
}

/// Names `path`, which [`session::Session::path`] keeps absolute, as the session whatever this
/// process execs attaches to: in libc's environment, and then in the one the process started with,
/// which is what a Go runtime hands its children.
///
/// The paths the configuration file and the log are named by go to the children absolute too, the
/// way the session's own path does: each process reads them again, and a relative one would name
/// another file, or none, in a child that changed directory.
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
    // After the session, so a target that finds the synthetic vDSO on Linux, or the Go fallback
    // routines interposed on FreeBSD, and reads through them reads the session rather than genuine
    // time.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    vdso::install(header);
}

/// Joins the session this process inherited, loading the hook it names.
///
/// A hook that will not load here is the first thing a process can fail at with a session already in
/// hand, so the fault goes into that session before this process runs on genuine time or leaves. The
/// session outlives us, and a controller should still be able to read why we gave up on it.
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
/// The process runs on, because we live inside somebody else's program and its exit is not ours to
/// cause, and it runs genuine rather than half-faked: the null keeper, with no hook. The session is
/// published all the same, carrying the fault, so children attach quietly and a controller can read
/// what went wrong.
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

/// Reports a failure in a session that outlives this process: the fault slot first, then the `error`
/// line, then the exit when the session fails closed.
///
/// First fault wins, so a later process joining the same broken session adds nothing but a line of
/// its own. The session's own flag decides whether this process runs on, because an attacher reads
/// none of the setup variables.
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
/// With no header to follow, the variable in `env` decides on its own whether the process runs on, and a caller this returns to still has whatever it can publish to publish.
fn report_failure(env: &impl EnvLookup, reason: &dyn Display) {
    common::log!(Level::Error, "{reason}");
    if session::fails_closed(None, env) {
        fail_closed(reason);
    }
}

/// One line to the program's own stderr, then `_exit`.
///
/// `_exit`, because we are in the middle of starting somebody's program and its `atexit` handlers
/// are theirs to run.
fn fail_closed(reason: &dyn Display) -> ! {
    log::Sink::stderr().write(Level::Error, format_args!("{reason}"));
    // Safety: `_exit` ends the process, so nothing here can be reached afterwards.
    unsafe { libc::_exit(EX_CONFIG) }
}

/// The names this process's command goes by, which the command lists are matched against: the
/// basename of the file it runs, and the basename of the path it was executed as, where the two
/// differ. A symbolic link gives them apart: `sh` whose file is `dash`, `python3` whose file is
/// `python3.13`, and `git-remote-https`, which git runs by that name, whose file is
/// `git-remote-http`.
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
/// `std::env::current_exe` asks `/proc/self/exe` on Linux and a `sysctl` on FreeBSD, which both
/// name the file itself. On macOS it asks `_NSGetExecutablePath`, which answers the path the
/// program was started by, a symbolic link's own when it was started through one, so the path is
/// resolved here. A path that no longer resolves stands as it was answered.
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
