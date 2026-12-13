//! The auxiliary vector: the entries the kernel leaves above the environment on the initial stack.
//!
//! One entry locates the clock source: `AT_SYSINFO_EHDR` for the Linux vDSO, `AT_TIMEKEEP` for the
//! FreeBSD timekeep page. A target that skips libc finds the clock by walking the vector, so the
//! entry is rewritten in place: on Linux it points at a vDSO of ours, and on FreeBSD it is zeroed,
//! which sends the Go runtime to the fallback routines interposed in its own text.
//!
//! The vector is found in the constructor, past the terminator of the array [`crate::initial_env`]
//! takes for the environment, and checked against the value libc returns for an entry the kernel
//! gives every process. A match also shows that the array is the one the kernel laid out.
//!
//! On FreeBSD the walk also keeps `AT_PHDR`, `AT_PHENT`, and `AT_PHNUM`, which locate the Go
//! fallback routines in the program's own text: `elf_aux_info` answers none of the three.

use std::ffi::c_char;
#[cfg(any(feature = "vdso", target_os = "freebsd"))]
use std::ptr;
#[cfg(feature = "vdso")]
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::elf::{AT_PHDR, AT_PHENT, AT_PHNUM};

/// The entry that locates the clock source: the vDSO on Linux, the timekeep page on FreeBSD.
#[cfg(all(feature = "vdso", target_os = "linux"))]
const TAG: libc::c_ulong = common::platform::AT_SYSINFO_EHDR;
#[cfg(all(feature = "vdso", target_os = "freebsd"))]
const TAG: libc::c_ulong = WITNESS;

/// The entry checked against libc's own reader. The kernel gives every process one, and its value
/// is an address that no word past a copy of the environment would hold.
#[cfg(target_os = "linux")]
const WITNESS: libc::c_ulong = libc::AT_RANDOM;
#[cfg(target_os = "freebsd")]
const WITNESS: libc::c_ulong = common::platform::AT_TIMEKEEP as libc::c_ulong;

/// The entry that ends the vector.
const AT_NULL: libc::c_ulong = 0;

/// The bound on the walk. A kernel's vector runs to a couple of dozen entries.
const MAX_ENTRIES: usize = 64;

/// Above every tag a kernel has used. A larger word shows that the walk left the vector.
const MAX_TAG: libc::c_ulong = 1024;

/// Both words of an entry are pointer-width, so the value is read and written as an address.
const _: () = assert!(size_of::<usize>() == size_of::<libc::c_ulong>());

/// One entry: which fact, and what it carries.
#[derive(Debug)]
#[repr(C)]
struct Entry {
    /// Which fact this is. [`AT_NULL`] ends the vector.
    tag: libc::c_ulong,
    /// What it carries. Atomic because a thread the program starts later reads this word to find
    /// the vDSO, and the Release store in `point_at` publishes the object behind the address.
    value: AtomicUsize,
}

/// The [`TAG`] entry of this process, or null when it was not found.
#[cfg(feature = "vdso")]
static SLOT: AtomicPtr<Entry> = AtomicPtr::new(ptr::null_mut());

/// What the kernel left in that entry, or zero when this process has nothing there.
#[cfg(feature = "vdso")]
static GENUINE: AtomicUsize = AtomicUsize::new(0);

/// This process's `AT_PHDR`, `AT_PHENT`, and `AT_PHNUM`, in that order, zero where not found.
#[cfg(target_os = "freebsd")]
static PROGRAM_HEADERS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

/// Finds the vector past the terminator of `strings` and keeps the entries the library reads.
/// Returns whether the vector follows `strings`, which holds only for the kernel's own array.
///
/// Called once, from the constructor. Relaxed stores: every reader is a thread started afterwards.
///
/// # Safety
/// `strings` must be a null-terminated array of pointers, and the words past its terminator must be
/// readable as far as a walk goes before it stops at a word no vector holds.
pub(crate) unsafe fn prime(strings: *mut *mut c_char) -> bool {
    let Ok(wanted) = usize::try_from(witness_value()) else {
        return false;
    };
    // Safety: the caller guarantees `strings`.
    let Some(vector) = (unsafe { walk(strings, wanted) }) else {
        return false;
    };
    keep(vector);
    true
}

/// Keeps the entries of `vector` the rest of the library reads.
#[cfg(any(feature = "vdso", target_os = "freebsd"))]
fn keep(vector: &'static [Entry]) {
    #[cfg(feature = "vdso")]
    if let Some(entry) = entry_of(vector, TAG) {
        GENUINE.store(entry.value.load(Ordering::Relaxed), Ordering::Relaxed);
        SLOT.store(ptr::from_ref(entry).cast_mut(), Ordering::Relaxed);
    }
    #[cfg(target_os = "freebsd")]
    for (kept, tag) in PROGRAM_HEADERS.iter().zip([AT_PHDR, AT_PHENT, AT_PHNUM]) {
        if let Some(entry) = entry_of(vector, tag) {
            kept.store(entry.value.load(Ordering::Relaxed), Ordering::Relaxed);
        }
    }
}

/// Nothing to keep on Linux in a build that cannot pose as the vDSO: libc answers the program
/// headers there.
#[cfg(not(any(feature = "vdso", target_os = "freebsd")))]
const fn keep(_: &'static [Entry]) {}

/// What the kernel left in the entry, or `None` when this process has nothing there to pose as or
/// the vector could not be reached.
#[cfg(all(feature = "vdso", target_os = "linux"))]
pub(crate) fn genuine() -> Option<usize> {
    if SLOT.load(Ordering::Relaxed).is_null() {
        return None;
    }
    let base = GENUINE.load(Ordering::Relaxed);
    (base != 0).then_some(base)
}

/// Points the entry at `base`, and says whether there was an entry to point.
#[cfg(feature = "vdso")]
pub(crate) fn point_at(base: usize) -> bool {
    let slot = SLOT.load(Ordering::Relaxed);
    let Some(entry) = (!slot.is_null()).then(|| {
        // Safety: the pointer names an auxiliary vector entry, which lives as long as the process.
        unsafe { &*slot }
    }) else {
        return false;
    };
    // Release: a reader that loads this address goes on to read the object behind it.
    entry.value.store(base, Ordering::Release);
    true
}

/// Zeroes the timekeep entry, so a Go runtime finds no page at startup and falls back to the
/// routine interposed in its own text. Returns whether there was an entry to zero.
///
/// Release, as in [`point_at`]: the fallback reads the session this process installed first.
#[cfg(all(feature = "vdso", target_os = "freebsd"))]
pub(crate) fn withhold_timekeep() -> bool {
    point_at(0)
}

/// This process's `AT_PHDR`, `AT_PHENT`, and `AT_PHNUM`: where its program header array is, how
/// long one entry is, and how many there are. `None` when any is absent.
#[cfg_attr(
    not(any(test, all(target_os = "freebsd", feature = "vdso"))),
    expect(
        dead_code,
        reason = "only the FreeBSD pose path reads the headers through this; elsewhere it is \
                  unused"
    )
)]
pub(crate) fn program_headers() -> Option<(usize, usize, usize)> {
    let [phdr, phent, phnum] = program_header_entries();
    (phdr != 0 && phent != 0 && phnum != 0).then_some((phdr, phent, phnum))
}

/// The three values through libc's own reader, zero for any it does not answer.
#[cfg(target_os = "linux")]
fn program_header_entries() -> [usize; 3] {
    [AT_PHDR, AT_PHENT, AT_PHNUM].map(|tag| {
        // Safety: `getauxval` takes a tag and answers a number, touching nothing of ours.
        usize::try_from(unsafe { libc::getauxval(tag) }).unwrap_or(0)
    })
}

/// The three values as the constructor's walk kept them.
#[cfg(target_os = "freebsd")]
fn program_header_entries() -> [usize; 3] {
    PROGRAM_HEADERS
        .each_ref()
        .map(|kept| kept.load(Ordering::Relaxed))
}

/// The vector past the environment `strings` holds, up to its terminator, or `None` when what
/// follows the environment is not a vector whose [`WITNESS`] entry carries `wanted`.
///
/// # Safety
/// As for [`prime`].
unsafe fn walk(strings: *mut *mut c_char, wanted: usize) -> Option<&'static [Entry]> {
    let mut strings = strings;
    // Past the environment's own terminator is where the vector starts.
    loop {
        // Safety: the environment is a NUL-terminated array, so this walk stops at its terminator.
        let string = unsafe { *strings };
        if string.is_null() {
            break;
        }
        // Safety: as above; the terminator has not been reached, so there is another element.
        strings = unsafe { strings.add(1) };
    }
    // Safety: the terminator is the last element of the array, and the vector follows it.
    let entries: *const Entry = unsafe { strings.add(1) }.cast();

    for index in 0..MAX_ENTRIES {
        // Safety: the walk stops at the terminator, at a tag no kernel uses, and at `MAX_ENTRIES`.
        let at = unsafe { entries.add(index) };
        // Safety: as above.
        let entry = unsafe { &*at };
        if entry.tag > MAX_TAG {
            return None;
        }
        if entry.tag == AT_NULL {
            // Safety: every entry ahead of the terminator was read above as one of the vector's.
            let vector = unsafe { std::slice::from_raw_parts(entries, index) };
            return entry_of(vector, WITNESS)
                .is_some_and(|found| found.value.load(Ordering::Relaxed) == wanted)
                .then_some(vector);
        }
    }
    None
}

/// The entry of `vector` under `tag`.
fn entry_of(vector: &'static [Entry], tag: libc::c_ulong) -> Option<&'static Entry> {
    vector.iter().find(|entry| entry.tag == tag)
}

/// The value of the [`WITNESS`] entry from libc's own reader, which is independent of the walk it
/// validates, or zero when this process has no such entry.
#[cfg(target_os = "linux")]
fn witness_value() -> libc::c_ulong {
    // Safety: `getauxval` takes a tag and answers a number, touching nothing of ours.
    unsafe { libc::getauxval(WITNESS) }
}

#[cfg(target_os = "freebsd")]
fn witness_value() -> libc::c_ulong {
    let mut at: *mut libc::c_void = ptr::null_mut();
    let len = libc::c_int::try_from(size_of::<*mut libc::c_void>()).unwrap_or(0);
    // Safety: the buffer is a live pointer-sized word, which is what this entry answers in.
    let asked =
        unsafe { libc::elf_aux_info(common::platform::AT_TIMEKEEP, (&raw mut at).cast(), len) };
    if asked != 0 {
        return 0;
    }
    libc::c_ulong::try_from(at.addr()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;

    /// The constructor found the entry. It walks before it names the session in the environment,
    /// because a libc that grows the environment moves it off the stack the vector sits on.
    #[test]
    #[cfg(all(feature = "vdso", target_os = "linux"))]
    fn the_entry_was_found_and_what_the_kernel_left_in_it_was_kept() {
        let genuine = genuine().expect("a program the kernel started carries the entry");
        // Safety: the address is what the kernel left in the vector, where it maps an ELF object.
        let magic = unsafe { ptr::with_exposed_provenance::<[u8; 4]>(genuine).read() };
        assert_eq!(magic, [0x7f, b'E', b'L', b'F'], "the entry named no object");
    }

    /// The walk rejects the words that follow a copy of the environment on the heap.
    #[test]
    fn a_walk_that_lands_outside_a_vector_finds_nothing() {
        // A terminator, then addresses, which no kernel uses as tags.
        let planted: [*mut c_char; 3] = [
            ptr::null_mut(),
            ptr::without_provenance_mut(0x4000_0000),
            ptr::without_provenance_mut(0x4000_1000),
        ];
        // Safety: the array is terminated, and the walk stops at the first word past it.
        assert!(unsafe { walk(planted.as_ptr().cast_mut(), 0) }.is_none());
    }

    /// A walk that lands on a vector carrying the entry keeps every entry up to the terminator,
    /// those after the entry included.
    #[test]
    fn a_walk_that_lands_on_a_vector_keeps_all_of_it() {
        let word = |value: libc::c_ulong| {
            ptr::without_provenance_mut::<c_char>(usize::try_from(value).unwrap())
        };
        // One variable and the environment's terminator, then two entries and the terminator.
        let planted = [
            word(0x4000_0000),
            word(0),
            word(WITNESS),
            word(0x5000),
            word(AT_PHNUM),
            word(9),
            word(AT_NULL),
            word(0),
        ];
        // Safety: the array is terminated, and so is the vector planted past it.
        let vector =
            unsafe { walk(planted.as_ptr().cast_mut(), 0x5000) }.expect("the entry is there");
        assert_eq!(vector.len(), 2);
        let phnum = entry_of(vector, AT_PHNUM).expect("the entry after it is kept");
        assert_eq!(phnum.value.load(Ordering::Relaxed), 9);

        // Safety: as above.
        assert!(unsafe { walk(planted.as_ptr().cast_mut(), 0x6000) }.is_none());
    }

    /// The program headers this process reports locate an image that covers its own code, which is
    /// what the scan for the Go fallback routines runs over.
    #[test]
    fn the_program_headers_are_found_and_describe_this_image() {
        let (phdr, phent, phnum) = program_headers().expect("a program the kernel started");
        assert_eq!(phent, size_of::<common::elf::Phdr>());
        // Safety: the three values are this process's own, from the auxiliary vector.
        let image = unsafe { common::elf::MainImage::locate(phdr, phent, phnum) };
        assert!(image.is_some(), "the headers located no image");
    }
}
