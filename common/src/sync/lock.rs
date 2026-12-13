//! The write lock, writer against writer: an exclusive kernel lock on `<name>.lock`, owned by the
//! open file description one `open` call creates.
//!
//! A holder's death releases it, only the holder can drop it, and the kernel reports whether it
//! is held without naming a pid. Every acquire opens a description of its own, and descriptions
//! conflict within one process as across processes, so two threads of a process exclude each
//! other on one session's lock, and one thread may hold several sessions' locks at once.

use std::ffi::CString;
use std::io;
use std::os::raw::c_char;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering, fence};

use crate::platform;
use crate::session::layout::Header;
use crate::session::naming;

#[path = "held.rs"]
mod held;

use held::{Entry, Registry};

/// The descriptors of the write locks this process holds, for a forked child to close.
static HELD: Registry = Registry {
    slots: AtomicPtr::new(ptr::null_mut()),
    forks: AtomicU64::new(0),
};

/// Whether the fork handlers are in place. Threads that race to the first acquire may each put
/// them in place, which costs a fork a second walk that finds nothing.
static FORKS_HANDLED: AtomicBool = AtomicBool::new(false);

/// Puts the handlers that keep [`HELD`] in step with forks in place, once per process.
fn handle_forks() -> io::Result<()> {
    if FORKS_HANDLED.load(Ordering::Acquire) {
        return Ok(());
    }
    // Safety: the three handlers are functions of this library, which is never unloaded, and each
    // does only what a fork handler may.
    let refused = unsafe {
        libc::pthread_atfork(
            Some(before_fork),
            Some(after_fork_in_parent),
            Some(after_fork_in_child),
        )
    };
    if refused != 0 {
        return Err(io::Error::from_raw_os_error(refused));
    }
    FORKS_HANDLED.store(true, Ordering::Release);
    Ok(())
}

extern "C" fn before_fork() {
    HELD.forking();
}

extern "C" fn after_fork_in_parent() {
    HELD.forked();
}

/// Closes every write lock descriptor the child inherited, which leaves the locks with the
/// parent. Only exchanges and `close`, so a fork from a signal handler is covered too.
extern "C" fn after_fork_in_child() {
    HELD.forked_child(|fd| {
        // Safety: `fd` is a lock descriptor the parent held when it forked, and this process,
        // which never locked it, keeps no other use of it.
        unsafe { libc::close(fd) };
    });
}

/// One mapped session this process may read, and the lock file a reader of it probes.
///
/// Nodes and paths are leaked, so the fallback walks [`PROBES`] with no lock, and a reader inside
/// `open` keeps a valid path while a later mapping at the same address replaces it.
struct Probe {
    /// The address of the mapped header, which is what a reader holds.
    header: usize,
    /// The lock file, NUL-terminated and ready for `open`.
    path: AtomicPtr<c_char>,
    /// The node pushed before this one, or null. Set before this node is published.
    next: *const Self,
}

/// Every mapping [`install`] has named a lock file for, newest first.
static PROBES: AtomicPtr<Probe> = AtomicPtr::new(ptr::null_mut());

/// The node naming the lock file of the session mapped at `header`, if [`install`] made one.
///
/// A load per node and no writes, so the fallback can walk it inside a signal handler.
fn probe_for(header: &Header) -> Option<&'static Probe> {
    let key = ptr::from_ref(header).addr();
    let mut node = PROBES.load(Ordering::Acquire);
    // Safety: every node was leaked by `install`, is never freed, and had `next` set before the
    // release that published it.
    while let Some(probe) = unsafe { node.as_ref() } {
        if probe.header == key {
            return Some(probe);
        }
        node = probe.next.cast_mut();
    }
    None
}

/// The question every acquire and every probe asks: the write lock, byte 0, length 1.
///
/// Zeroed first, because Linux refuses a probe whose `l_pid` is not zero.
#[must_use]
pub fn lock_request() -> libc::flock {
    // Safety: `flock` is a plain-old-data struct, so an all-zero value is a valid one.
    let mut request: libc::flock = unsafe { std::mem::zeroed() };
    request.l_type = kind(libc::F_WRLCK);
    request.l_whence = kind(libc::SEEK_SET);
    request.l_start = 0;
    request.l_len = 1;
    request
}

/// The same range with the lock given up: what a holder hands the kernel at **W12**.
#[must_use]
pub fn unlock_request() -> libc::flock {
    let mut request = lock_request();
    request.l_type = kind(libc::F_UNLCK);
    request
}

/// Narrows an `fcntl` lock kind or whence to the `c_short` field that holds it. The constants are
/// `c_int` on Linux and `c_short` on the BSDs, and all are small, so nothing is lost.
fn kind<T: Into<i64>>(value: T) -> libc::c_short {
    libc::c_short::try_from(value.into()).unwrap_or(0)
}

/// Creates a lock file if it is missing, and checks it is one of ours.
///
/// A lock file carries no data, so a plain `O_CREAT` has nothing to initialize and no race.
///
/// # Errors
/// [`io::Error`] when the file cannot be created or opened, or is not one of ours.
pub fn create(path: &Path) -> io::Result<()> {
    drop(open_checked(path)?);
    Ok(())
}

/// Opens a lock file read-only, creating it if it is missing, and gives back the checked path.
///
/// The umask may clear the owner's write bit at creation, so a file of ours with another mode is
/// set to `0600`. A file that already has `0600` gets no `fchmod`, which would fail on a
/// read-only filesystem.
fn open_checked(path: &Path) -> io::Result<CString> {
    let c_path = c_path(path)?;
    // Safety: `c_path` is a live NUL-terminated path.
    let fd = unsafe { libc::open(c_path.as_ptr(), READ_FLAGS | libc::O_CREAT, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let checked = ours(fd).and_then(|mode| {
        // Safety: `fd` is open on a file this process owns, and `fchmod` reads no memory.
        if mode != MODE && unsafe { libc::fchmod(fd, MODE) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    });
    // Safety: we opened this descriptor and nothing else holds it.
    unsafe { libc::close(fd) };
    checked?;
    Ok(c_path)
}

/// The mode of every lock file: a wider one would let another user take a shared lock on it and
/// block every writer for good.
const MODE: libc::mode_t = 0o600;

/// Names the lock file a reader of the session mapped at `header` probes, creating it if it is
/// missing.
///
/// Called once per mapping by whoever creates or attaches to the session. The file is vetted
/// here, because a reader's probe is three syscalls and no more. A relative `path` is resolved
/// against the working directory of this call. A mapping placed where an earlier one was replaces
/// the earlier one's name.
///
/// # Errors
/// [`io::Error`] when the file cannot be created or opened, or is not one of ours, or when `path`
/// is relative and the working directory cannot be learned. The mapping keeps whatever name it had.
pub fn install(header: &Header, path: &Path) -> io::Result<()> {
    let c_path = open_checked(&naming::absolute(path)?)?.into_raw();
    if let Some(probe) = probe_for(header) {
        probe.path.store(c_path, Ordering::Release);
        return Ok(());
    }
    let probe = Box::leak(Box::new(Probe {
        header: ptr::from_ref(header).addr(),
        path: AtomicPtr::new(c_path),
        next: ptr::null(),
    }));
    let mut head = PROBES.load(Ordering::Relaxed);
    loop {
        probe.next = head;
        match PROBES.compare_exchange_weak(head, probe, Ordering::Release, Ordering::Relaxed) {
            Ok(_) => return Ok(()),
            Err(now) => head = now,
        }
    }
}

/// How a reader opens the lock file. `O_NOFOLLOW` rejects a planted symlink and `O_NONBLOCK` keeps
/// a planted FIFO from blocking the open. Read-only, because the probe requires no write access.
const READ_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// **R6**: whether the write lock of the session mapped at `header` is held, as the kernel reports
/// it. Takes no lock.
///
/// `None` when [`install`] named no lock file for this mapping or the file cannot be probed, which
/// a caller must not take for a released lock.
///
/// The probe opens a description of its own, which the holder's description-owned lock conflicts
/// with on every platform, FreeBSD's `flock` against its `F_GETLK` included, so a probe from the
/// process holding the lock also returns held.
///
/// Async-signal-safe: a walk of loads, an `open`, one `fcntl`, and a `close`, none of which is a
/// cancellation point or writes `errno`. The descriptor is closed before returning, and the answer
/// carries no pid, so pid recycling and pid namespaces cannot make it wrong.
#[must_use]
pub fn probe_held(header: &Header) -> Option<bool> {
    let path = probe_for(header)?.path.load(Ordering::Acquire);
    // Safety: `path` is a NUL-terminated path leaked by `install`, so it outlives this call.
    let fd = unsafe { platform::open_quietly(path, READ_FLAGS) };
    if fd < 0 {
        return None;
    }
    let mut request = lock_request();
    // Safety: `fd` is open on the lock file and `request` is a live `flock`.
    let answered = unsafe { platform::probe_write_lock(fd, &raw mut request) } == 0;
    platform::close_quietly(fd);
    // One parser for all three platforms: any lock kind other than `F_UNLCK` means held. The pid
    // the kernel fills in is -1 for a description-owned lock and plays no part in the answer.
    answered.then(|| i64::from(request.l_type) != i64::from(libc::F_UNLCK))
}

/// **W1**: the write lock, held across the whole write flow.
///
/// Dropping it is **W12**: the lock is given up on the description that owns it, and the
/// descriptor closed. The kernel releases a dead holder's lock once the last reference to the
/// description is gone, so the fork handler closes a forked child's copy of the descriptor.
#[derive(Debug)]
#[clippy::has_significant_drop]
pub struct WriteLock {
    /// The descriptor owning the lock, as entered in [`HELD`].
    entry: Entry,
}

impl WriteLock {
    /// Takes the write lock on `path`, blocking until the holder releases it.
    ///
    /// The wait has no bound: a held lock means a live writer that will finish. A thread that
    /// already holds the lock on `path` waits on itself, as on any other holder.
    ///
    /// # Errors
    /// [`io::Error`] when the lock file cannot be opened, is not ours, or cannot be locked, when
    /// the handlers that close a held lock in a forked child cannot be put in place, or when this
    /// process is a child forked from a signal handler during the wait.
    pub fn acquire(path: &Path) -> io::Result<Self> {
        handle_forks()?;
        let entry = loop {
            let Some(generation) = HELD.generation() else {
                // A fork is under way and may be copying descriptors right now.
                std::thread::yield_now();
                continue;
            };
            let fd = open_for_writing(path)?;
            let entry = HELD.enter(generation, fd);
            if HELD.unforked_since(generation) {
                break entry;
            }
            // A fork started between the open and the entry, so a child may hold this description
            // with nothing naming it. It is never locked; the next one is opened past the fork.
            release(entry);
        };
        loop {
            // Safety: the descriptor is open on the lock file, for writing.
            if unsafe { platform::take_write_lock(entry.fd()) } == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            // A signal can interrupt the wait on every platform, whatever its documentation says.
            if err.kind() != io::ErrorKind::Interrupted {
                release(entry);
                return Err(err);
            }
            if !entry.held() {
                // A fork from the signal handler, and this is the child, whose handler closed the
                // descriptor: the number is no longer ours to lock.
                return Err(forked_away());
            }
        }
        Ok(Self { entry })
    }

    /// Whether this process holds the lock: always in the process that took it, and never in a
    /// child forked while it was held, which keeps the value and none of the lock.
    pub(super) fn held(&self) -> bool {
        self.entry.held()
    }
}

impl Drop for WriteLock {
    fn drop(&mut self) {
        release(self.entry);
    }
}

#[cfg(test)]
impl WriteLock {
    /// The descriptor that owns the lock, for a case that holds a copy of it the way a child does.
    pub(super) fn descriptor(&self) -> libc::c_int {
        self.entry.fd()
    }
}

/// Takes `entry` out of [`HELD`], gives up the lock its descriptor owns and closes the descriptor,
/// unless a fork handler closed it first.
///
/// The lock is given up explicitly, because a close releases it only with the last reference to
/// the description, and a child that another thread is forking or spawning holds one until its
/// fork handler runs or it execs.
fn release(entry: Entry) {
    if entry.leave() {
        // Safety: the entry was still ours, so the descriptor is open on the lock file.
        let _unlocked = unsafe { platform::drop_write_lock(entry.fd()) };
        // Safety: as above, and nothing else in this process holds the number.
        unsafe { libc::close(entry.fd()) };
    }
}

/// What a child forked while a write lock was held is told when it uses that lock.
pub(super) fn forked_away() -> io::Error {
    io::Error::other("the write lock stayed with the process this one was forked from")
}

/// Opens the lock file writable, as a write lock requires, and checks it is a regular file of ours.
fn open_for_writing(path: &Path) -> io::Result<libc::c_int> {
    let c_path = c_path(path)?;
    // Safety: `c_path` is a live NUL-terminated path.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    match ours(fd) {
        Ok(_) => Ok(fd),
        Err(err) => {
            // Safety: we opened this descriptor and nothing else holds it.
            unsafe { libc::close(fd) };
            Err(err)
        }
    }
}

/// The lock file's half of the session's security checks: a regular file belonging to us. Gives
/// back the file's permission bits.
fn ours(fd: libc::c_int) -> io::Result<libc::mode_t> {
    let st = platform::status_quietly(fd)?;
    if st.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(io::Error::other("the lock file is not a regular file"));
    }
    // Safety: `geteuid` reads process state and cannot fail.
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(io::Error::other("the lock file belongs to another user"));
    }
    Ok(st.st_mode & 0o777)
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::other("a path with a NUL in it names nothing"))
}
