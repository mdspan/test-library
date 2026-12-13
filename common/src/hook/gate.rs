//! The reentrancy gate: one claim per thread, held while that thread is inside the hook.
//!
//! A hook that wants the faked value of another clock reads that clock the way any program would.
//! The gate is what keeps that nested read from calling the hook again: the thread's claim is
//! already there, so the read skips the hook and takes the keeper's answer. Per thread, because the
//! hook of one thread says nothing about another's.
//!
//! A thread is named by [`thread_id`], which reads no thread-local storage. Storage is libc's,
//! reached through the thread pointer, and a runtime that makes its own threads without libc sets
//! that pointer to something of its own: the Go runtime does, and a thread-local read on such a
//! thread reads somebody else's memory. On `x86_64` Linux the name is one register read where the
//! kernel allows it; elsewhere it is the kernel's thread id. Only a session with a hook ever asks.
//!
//! The claims live in a fixed set of slots walked by linear probing, like every other table this
//! library keeps for objects it must recognise again. A thread that finds no free slot in its
//! window runs the keeper alone, which is the answer the gate gives a nested call too: the wrong
//! answer to give is the hook twice. The keeper's answer is still not the hook's, so the table is
//! sized for a window to fill only with thousands of threads inside the hook at once, which a
//! hook that blocks its callers, to step them with a simulator for one, can hold there.
//!
//! A fork copies the table, with the claims of threads the child does not have, so the child
//! starts by freeing every slot: [`handle_forks`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::platform::{self, thread_id};

/// How many slots the table has. A thread is refused once the [`PROBES`] slots from the one it
/// hashes to are all held, which with a thousand threads inside the hook, named at random, is about
/// one claim in two and a half thousand, and rarer for names that come in runs.
const SLOTS: usize = 4096;

/// How far a claim walks from the slot a thread hashes to before it gives up.
const PROBES: usize = 8;

/// A slot nobody holds. Zero names no thread, so a slot says free by holding it.
const FREE: u64 = 0;

/// Who is inside the hook. The operations take the gate they work on, so a case can exercise one of
/// its own rather than the process's.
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
            // A thread we cannot name is one whose nested call we could not tell apart, so it runs
            // the keeper.
            return None;
        }
        // The whole window first: a claim of this thread's own can only have been written by this
        // thread, so a scan that missed it would be the one mistake this table must not make.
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

    /// The slot a thread's `probe`th try lands in. Multiplicative hashing, because names come in
    /// runs, kernel ids counting up and FS bases a stack apart, and neighbouring ones would otherwise
    /// share a window.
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
/// keeper alone from then on. That is accepted rather than prevented: catching it would mean the
/// clock read hot path writing shared memory, and the hot path writes none.
#[derive(Debug)]
pub(super) struct Held<'gate>(&'gate AtomicU64);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.store(FREE, Ordering::Release);
    }
}

/// Takes the gate, or `None` when this thread already holds it or its window is full.
///
/// `None` is what makes a nested clock read from inside the hook run the keeper alone.
#[inline]
pub(super) fn enter() -> Option<Held<'static>> {
    INSIDE.take()
}

/// Whether the handler that frees the gate in a forked child is in place.
static FORKS_HANDLED: AtomicBool = AtomicBool::new(false);

/// Has every child forked from this process start with a gate nobody holds. Called where a hook
/// is loaded, since only a process with a hook ever takes the gate.
///
/// The child is the one thread that forked, under an id of its own, and its copy of the table
/// holds the claims of every thread that was inside the hook when the copy was made. None of
/// those threads exists in the child to release its claim, so the child frees every slot before
/// it runs anything else.
///
/// A handler that could not be put in place leaves the gate as a fork finds it.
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
