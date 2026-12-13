//! The reentrancy gate: one claim per thread, held while that thread is inside the hook.
//!
//! A clock read made from inside the hook finds the thread's claim, skips the hook, and takes
//! the keeper's answer.
//!
//! A thread is named by [`thread_id`], which reads no thread-local storage: a runtime that makes
//! its own threads without libc, such as the Go runtime, sets the thread pointer to a value of
//! its own, and a thread-local read on such a thread reads unrelated memory.
//!
//! The claims live in a fixed table of slots walked by linear probing. A thread that finds no
//! free slot in its window runs the keeper alone. The table is sized so that a window fills only
//! with thousands of threads inside the hook at once.
//!
//! A fork copies the table, with the claims of threads the child does not have, so the child
//! starts by freeing every slot: [`handle_forks`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::platform::{self, thread_id};

/// How many slots the table has. With a thousand randomly named threads inside the hook, about
/// one claim in 2500 finds all [`PROBES`] slots of its window held and fails.
const SLOTS: usize = 4096;

/// How far a claim walks from the slot a thread hashes to before it gives up.
const PROBES: usize = 8;

/// A slot nobody holds. Zero names no thread, so a slot says free by holding it.
const FREE: u64 = 0;

/// Who is inside the hook. Each operation takes its gate, so a test can exercise its own.
#[derive(Debug)]
pub(super) struct Gate([AtomicU64; SLOTS]);

/// The one gate of this process.
static INSIDE: Gate = Gate::new();

impl Gate {
    #[expect(
        clippy::large_stack_arrays,
        reason = "the gate of the process is a static, which this fills in place, and only a test \
                  builds one on a stack"
    )]
    const fn new() -> Self {
        Self([const { AtomicU64::new(FREE) }; SLOTS])
    }

    /// Takes the gate, or `None` when this thread already holds it or the window is full.
    #[inline]
    fn take(&self) -> Option<Held<'_>> {
        self.take_as(thread_id())
    }

    /// Takes the gate for the thread named `me`.
    #[inline]
    fn take_as(&self, me: u64) -> Option<Held<'_>> {
        if me == FREE {
            // An unnamed thread's nested call is undetectable, so the thread runs the keeper.
            return None;
        }
        // The whole window first. Only this thread writes its own claim, so the scan is exact.
        for probe in 0..PROBES {
            if self.slot(me, probe)?.load(Ordering::Acquire) == me {
                return None;
            }
        }
        for probe in 0..PROBES {
            let slot = self.slot(me, probe)?;
            if slot
                .compare_exchange(FREE, me, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(Held(slot));
            }
        }
        None
    }

    /// The slot a thread's `probe`th try lands in. Multiplicative hashing spreads names that come
    /// in runs: kernel ids counting up, FS bases a stack apart.
    fn slot(&self, thread: u64, probe: usize) -> Option<&AtomicU64> {
        let mixed = thread.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let at = usize::try_from(mixed >> 32).ok()?.wrapping_add(probe) % SLOTS;
        self.0.get(at)
    }

    /// Frees every slot, whoever holds it.
    fn clear(&self) {
        for slot in &self.0 {
            slot.store(FREE, Ordering::Release);
        }
    }

    /// Whether this thread is inside the hook. For the tests; the gate itself is [`Gate::take`].
    #[cfg(test)]
    fn held(&self) -> bool {
        let me = thread_id();
        (0..PROBES).any(|probe| {
            self.slot(me, probe)
                .is_some_and(|slot| slot.load(Ordering::Acquire) == me)
        })
    }
}

/// Proof that this thread holds the gate. Dropping it releases the gate.
///
/// A hook that leaves by `longjmp` skips this drop, so the claim stays and that thread runs the
/// keeper alone from then on.
#[derive(Debug)]
pub(super) struct Held<'gate>(&'gate AtomicU64);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.store(FREE, Ordering::Release);
    }
}

/// Takes the gate, or `None` when this thread already holds it or its window is full.
#[inline]
pub(super) fn enter() -> Option<Held<'static>> {
    INSIDE.take()
}

/// Whether the handler that frees the gate in a forked child is in place.
static FORKS_HANDLED: AtomicBool = AtomicBool::new(false);

/// Registers a fork handler that frees every slot in the child. Called where a hook is loaded,
/// since only a process with a hook ever takes the gate.
///
/// The child's copy of the table holds the claims of threads that do not exist in the child. If
/// registration fails, a child keeps the claims it inherits.
pub(super) fn handle_forks() {
    if FORKS_HANDLED.swap(true, Ordering::AcqRel) {
        return;
    }
    // Safety: the handler is a function of this library, which is never unloaded, and it only
    // stores to atomics, which is async-signal-safe, so a fork made in a signal handler may run it.
    let _refused = unsafe { libc::pthread_atfork(None, None, Some(after_fork_in_child)) };
}

extern "C" fn after_fork_in_child() {
    INSIDE.clear();
}

/// Settles how a thread is named. Runs where a hook is loaded, before any call can reach the gate,
/// so a thread's outer call and its nested one are named alike.
pub(super) fn prime() {
    platform::prime_thread_id();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A gate of the case's own, with naming settled first, the order loading a hook keeps.
    fn new_gate() -> Gate {
        prime();
        Gate::new()
    }

    #[test]
    fn the_gate_is_free_until_it_is_taken_and_free_again_afterwards() {
        let gate = new_gate();
        assert!(!gate.held());
        {
            let _inside = gate.take().expect("a free gate lets the first caller in");
            assert!(gate.held());
        }
        assert!(!gate.held());
        assert!(
            gate.take().is_some(),
            "the gate was released on the way out"
        );
    }

    #[test]
    fn a_nested_call_is_refused_and_the_outer_one_keeps_the_gate() {
        let gate = new_gate();
        let outer = gate.take().expect("the outer call takes the gate");
        assert!(gate.take().is_none(), "a nested call runs the keeper alone");
        assert!(gate.held());
        drop(outer);
        assert!(gate.take().is_some(), "the outer call released it");
    }

    #[test]
    fn one_thread_inside_the_hook_leaves_every_other_thread_free() {
        let gate = new_gate();
        let outer = gate.take().expect("the outer call takes the gate");
        let elsewhere = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let nested = gate.take().is_none();
                    (gate.held(), nested)
                })
                .join()
                .expect("the other thread ran")
        });
        assert_eq!(
            elsewhere,
            (false, false),
            "another thread's gate answered for this one"
        );
        drop(outer);
    }

    /// A hook leaving by `longjmp` skips the release, which is documented rather than prevented.
    #[test]
    fn a_gate_that_is_never_released_keeps_that_thread_on_the_keeper() {
        let gate = new_gate();
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _never_released =
                        std::mem::ManuallyDrop::new(gate.take().expect("the gate was free"));
                    for _ in 0..3 {
                        assert!(
                            gate.take().is_none(),
                            "the thread runs the keeper from now on"
                        );
                    }
                })
                .join()
                .expect("the thread ran");
        });
        // And the thread that leaked it is the only one affected.
        assert!(gate.take().is_some());
    }

    /// The gate the process shares is the one the hook takes, and it starts free.
    #[test]
    fn the_process_gate_lets_a_call_in_and_refuses_the_one_inside_it() {
        prime();
        let held = enter().expect("the gate is free");
        assert!(enter().is_none(), "a nested call runs the keeper alone");
        drop(held);
    }

    /// Every thread has a name of its own, which is what the table keys on.
    #[test]
    fn a_thread_is_named_by_something_no_other_thread_answers() {
        prime();
        let mine = thread_id();
        assert_ne!(mine, FREE);
        let theirs = std::thread::spawn(thread_id).join().expect("it ran");
        assert_ne!(mine, theirs);
    }

    /// A thousand threads inside the hook at once, named the way the kernel names threads, in a
    /// run of ids.
    #[test]
    fn a_thousand_threads_inside_the_hook_each_hold_a_claim_of_their_own() {
        let gate = Gate::new();
        let inside: Vec<_> = (70_000..71_000_u64)
            .map(|thread| {
                gate.take_as(thread)
                    .unwrap_or_else(|| panic!("thread {thread} found no room"))
            })
            .collect();
        // Each is still told apart from a call of its own inside the hook.
        for thread in 70_000..71_000_u64 {
            assert!(gate.take_as(thread).is_none(), "{thread} was let in twice");
        }
        drop(inside);
        assert!(gate.take_as(70_000).is_some(), "the claims were released");
    }

    /// A forked child inherits the claims of threads it does not have, and frees them.
    #[test]
    fn a_forked_child_starts_with_a_gate_nobody_holds() {
        handle_forks();
        // Stands for a thread inside the hook while the fork is made: a claim held across the
        // fork, under an id no thread has.
        let stranger = INSIDE
            .take_as(u64::MAX - 7)
            .expect("the gate has room for one more");

        // Safety: the child reads atomics and leaves through `_exit`, both async-signal-safe, the
        // limit POSIX sets for a child forked from a process with other threads.
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork: {}", std::io::Error::last_os_error());
        if child == 0 {
            let held = INSIDE
                .0
                .iter()
                .any(|slot| slot.load(Ordering::Acquire) != FREE);
            // Safety: `_exit` ends the child, so nothing here can be reached afterwards.
            unsafe { libc::_exit(i32::from(held)) };
        }
        drop(stranger);

        let mut status = 0;
        // Safety: `child` is a child of ours and `status` is a live buffer.
        let reaped = unsafe { libc::waitpid(child, &raw mut status, 0) };
        assert_eq!(reaped, child);
        assert!(
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
            "the child inherited a claim: {status:#x}"
        );
    }

    /// Threads crowding one window take the keeper rather than the hook twice.
    #[test]
    fn more_threads_than_a_window_holds_leaves_the_rest_on_the_keeper() {
        let gate = new_gate();
        let me = thread_id();
        for probe in 0..PROBES {
            // A claim of somebody else's, which is what a crowded window is full of.
            let planted = u64::MAX - u64::try_from(probe).unwrap_or(0);
            gate.slot(me, probe)
                .expect("the window is inside the table")
                .store(planted, Ordering::Release);
        }
        assert!(gate.take().is_none(), "a full window answers the keeper");

        gate.slot(me, PROBES - 1)
            .expect("the window is inside the table")
            .store(FREE, Ordering::Release);
        assert!(
            gate.take().is_some(),
            "and lets a thread in once there is room"
        );
    }
}
