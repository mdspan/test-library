//! Which clock a condition variable reads its deadlines on, recorded at `pthread_cond_init` and
//! removed at `pthread_cond_destroy`.
//!
//! A variable on `CLOCK_REALTIME` is not kept: that is the default, which a variable built from
//! `PTHREAD_COND_INITIALIZER` has without reaching `pthread_cond_init`. A variable with nothing
//! kept may also be one another process built in shared memory, or one the table had no room
//! for, so its clock is unknown.

use crate::clocks::Table;

/// Every variable this process remembers.
static TABLE: Table = Table::new();

fn key_of(cond: *const libc::pthread_cond_t) -> usize {
    cond.addr()
}

/// Records that `cond` reads its deadlines on `clock`, or clears the record for the default clock.
pub(crate) fn remember(cond: *const libc::pthread_cond_t, clock: libc::clockid_t) {
    TABLE.record(key_of(cond), clock);
}

/// Forgets `cond`, which is what `pthread_cond_destroy` does.
pub(crate) fn forget(cond: *const libc::pthread_cond_t) {
    TABLE.forget(key_of(cond));
}

/// The clock kept for `cond`, or `None` where nothing was kept, which leaves its clock unknown.
pub(crate) fn clock_of(cond: *const libc::pthread_cond_t) -> Option<libc::clockid_t> {
    TABLE.kept(key_of(cond))
}

#[cfg(test)]
mod tests {
    use common::platform::clock;

    use super::*;

    /// A clock other than the default, under whatever name this platform gives it: the first clock
    /// of the Boottime family's column.
    fn boottime() -> libc::clockid_t {
        common::platform::default_timebase(common::time::Family::Boottime)
            .expect("every family but Cpu tracks a clock")
    }

    /// A variable at an address no real one of this process occupies, so the cases below can plant
    /// keys in the process's own table without colliding with the program's.
    fn cond(which: usize) -> *const libc::pthread_cond_t {
        std::ptr::without_provenance(
            (0xBEEF_0000 + which * size_of::<libc::pthread_cond_t>()) | 1 << 40,
        )
    }

    #[test]
    fn a_variable_nobody_named_has_no_clock_kept() {
        assert_eq!(clock_of(cond(1)), None);
        assert_eq!(clock_of(std::ptr::null()), None);
    }

    #[test]
    fn a_variable_keeps_its_clock_until_it_is_destroyed() {
        remember(cond(2), clock::MONOTONIC);
        assert_eq!(clock_of(cond(2)), Some(clock::MONOTONIC));
        forget(cond(2));
        assert_eq!(clock_of(cond(2)), None);
    }

    #[test]
    fn re_initialising_with_the_default_forgets_the_clock() {
        remember(cond(3), boottime());
        assert_eq!(clock_of(cond(3)), Some(boottime()));
        remember(cond(3), clock::REALTIME);
        assert_eq!(clock_of(cond(3)), None);
    }
}
