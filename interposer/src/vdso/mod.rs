//! Posing as whatever a target reads the clock from when it will not call libc.
//!
//! On Linux the auxiliary vector names the vDSO a runtime reads the clock from, so we build a
//! vDSO of our own and point the target's entry at it. FreeBSD's Go runtime reads a page of kernel
//! parameters the auxiliary vector names, and when that page is absent falls back to two leaf
//! routines in its own text that make the system call directly, so we withhold the page entry and
//! interpose those routines.
//!
//! `LIBTIMEWARP_EMULATE_VDSO` is read when the session is created and recorded in its header, and
//! every process that attaches follows the header. A build without the `vdso` feature logs that
//! the request is ignored.

#[cfg(not(feature = "vdso"))]
use common::config::ENV_EMULATE_VDSO;
use common::log::Level;
use common::session::layout::Header;

// Both mechanisms share the auxiliary vector, which the constructor found before anything could
// move the environment the vector sits behind.
#[cfg(feature = "vdso")]
use crate::auxv;

#[cfg(all(feature = "vdso", target_os = "linux"))]
mod entries;
#[cfg(all(feature = "vdso", target_os = "linux"))]
mod image;

/// Poses as the clock source of a target that skips libc, when the session header requests it.
/// Called once the session is installed.
#[cfg(feature = "vdso")]
pub(crate) fn install(header: &Header) {
    if header.emulate_vdso != 1 {
        return;
    }
    match pose(header) {
        Ok(()) => {}
        Err(Miss::Nothing) => common::log!(
            Level::Info,
            "nothing to pose as in this process, so a target that reads the clock without libc \
             reads genuine time"
        ),
        #[cfg(target_os = "freebsd")]
        Err(Miss::NotGo) => common::log!(
            Level::Debug,
            "Go did not build this program, so it has no clock fallback routines to interpose"
        ),
        #[cfg(target_os = "freebsd")]
        Err(Miss::UnrecognisedGo(release)) => common::log!(
            Level::Warn,
            "this program's Go runtime, built by {release}, has clock fallback routines in no \
             encoding this library matches, so it reads genuine time"
        ),
    }
}

/// Why nothing of ours stands where a target that skips libc reads the clock.
#[cfg(feature = "vdso")]
enum Miss {
    /// Nothing in this process to pose as, or no means to: no vDSO on Linux, and on FreeBSD no
    /// memory or permission for the rewrite.
    Nothing,
    /// A program Go did not build, which has no clock fallback routines.
    #[cfg(target_os = "freebsd")]
    NotGo,
    /// A Go program whose clock fallback routines are in no encoding the library matches, and the
    /// release that built it.
    #[cfg(target_os = "freebsd")]
    UnrecognisedGo(crate::go_locate::GoRelease<'static>),
}

/// Builds the object and points the vector at it. An error when this process has no vDSO to pose
/// as, or no page to build one in.
#[cfg(all(feature = "vdso", target_os = "linux"))]
fn pose(_header: &Header) -> Result<(), Miss> {
    let base = auxv::genuine()
        .and_then(image::build)
        .ok_or(Miss::Nothing)?;
    if auxv::point_at(base) {
        Ok(())
    } else {
        Err(Miss::Nothing)
    }
}

/// Interposes the Go runtime's clock fallback routines and withholds the timekeep entry, so a Go
/// target reaches the session's read path through the routines.
///
/// All-or-nothing: `AT_TIMEKEEP` is zeroed only after the scratch-stack arena is mapped and both
/// routines are recognised by their bytes and pointed at our shims. On an error,
/// [`crate::go_locate::freebsd::interpose`] has put back the bytes it wrote and the target reads
/// genuine time.
#[cfg(all(feature = "vdso", target_os = "freebsd"))]
fn pose(_header: &Header) -> Result<(), Miss> {
    use common::elf::MainImage;

    use crate::go_locate::freebsd::{self, Refusal};

    if !crate::go_shim::install_arena() {
        return Err(Miss::Nothing);
    }
    let (phdr, phent, phnum) = auxv::program_headers().ok_or(Miss::Nothing)?;
    // Safety: the three values are this process's own, from the auxiliary vector.
    let image = unsafe { MainImage::locate(phdr, phent, phnum) }.ok_or(Miss::Nothing)?;
    // Safety: the ranges are this process's own mapped code, and the handlers are this library's
    // shims, which is exactly what `interpose` is to point the routines at.
    let interposed = unsafe {
        freebsd::interpose(
            &image,
            crate::go_shim::nanotime_handler(),
            crate::go_shim::walltime_handler(),
        )
    };
    match interposed {
        Ok(()) => {}
        // Unmatched routines may still be Go's; the build information tells the two cases apart.
        Err(Refusal::Unrecognised) => {
            // Safety: the writable ranges are this process's own data, read from the constructor
            // before the program has run a line that could write them.
            let release = unsafe { freebsd::go_release(&image) };
            return Err(release.map_or(Miss::NotGo, Miss::UnrecognisedGo));
        }
        Err(Refusal::Rewrite) => return Err(Miss::Nothing),
    }
    // Last: without the page a Go runtime falls back to the routines, which now jump to our shims.
    if auxv::withhold_timekeep() {
        Ok(())
    } else {
        Err(Miss::Nothing)
    }
}

/// Logs that the session requests vDSO emulation, which this build was made without.
#[cfg(not(feature = "vdso"))]
pub(crate) fn install(header: &Header) {
    if header.emulate_vdso == 1 {
        common::log!(
            Level::Info,
            "{ENV_EMULATE_VDSO} is ignored: this build was made without the vdso feature, so a \
             target that reads the clock without libc reads genuine time"
        );
    }
}
