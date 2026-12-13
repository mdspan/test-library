//! One change to a session: the write lock from `begin`, operations staged in order, and one
//! write section at `commit`.

use std::io;
use std::path::Path;

use common::session::layout::{FamilyValue, Header, Keeper, ParamsValue};
use common::sync::{self, Anchor, WriteLock};
use common::time::{Family, Nanos, Rate};

use crate::Error;
use crate::error::CPU_HAS_ONE_SETTING;

/// What a move out of the range an instant can hold is refused with. Instants are signed 64-bit
/// nanoseconds, so the range spans about 1678 to 2262.
const OUT_OF_RANGE: &str = "the move would leave the range an instant can hold";

/// What a rate the fixed point cannot carry is refused with.
const BAD_RATE: &str = "a rate must be a number at or above zero and below the ceiling, 2^32";

/// Which of the three lines in a copy of the parameters an operation lands on.
///
/// Cpu carries no line, and is refused where an operation is staged, so every staged operation
/// names one of these.
#[derive(Debug, Clone, Copy)]
enum Slot {
    Realtime,
    Monotonic,
    Boottime,
}

impl Slot {
    /// The slot a family's operations land in, or `None` for Cpu.
    const fn of(family: Family) -> Option<Self> {
        match family {
            Family::Realtime => Some(Self::Realtime),
            Family::Monotonic => Some(Self::Monotonic),
            Family::Boottime => Some(Self::Boottime),
            Family::Cpu => None,
        }
    }

    /// The family this slot holds, for the error that names it.
    const fn family(self) -> Family {
        match self {
            Self::Realtime => Family::Realtime,
            Self::Monotonic => Family::Monotonic,
            Self::Boottime => Family::Boottime,
        }
    }

    /// This slot's line inside a working copy of the parameters.
    const fn within(self, params: &mut ParamsValue) -> &mut FamilyValue {
        match self {
            Self::Realtime => &mut params.realtime,
            Self::Monotonic => &mut params.monotonic,
            Self::Boottime => &mut params.boottime,
        }
    }

    /// This slot's line inside a copy of the parameters, to read.
    const fn in_copy(self, params: &ParamsValue) -> &FamilyValue {
        match self {
            Self::Realtime => &params.realtime,
            Self::Monotonic => &params.monotonic,
            Self::Boottime => &params.boottime,
        }
    }
}

/// One staged change. Staging writes nothing to the session; `commit` is what applies these.
#[derive(Debug, Clone, Copy)]
enum Operation {
    /// Move the family by a duration.
    Shift { slot: Slot, by: Nanos },
    /// Make the family show a value now.
    SetTime { slot: Slot, to: Nanos },
    /// Change how fast the family runs.
    SetRate { slot: Slot, rate: Rate },
}

impl Operation {
    const fn slot(self) -> Slot {
        match self {
            Self::Shift { slot, .. } | Self::SetTime { slot, .. } | Self::SetRate { slot, .. } => {
                slot
            }
        }
    }

    /// Whether this operation moves the family's value rather than its speed.
    const fn is_a_step(self) -> bool {
        matches!(self, Self::Shift { .. } | Self::SetTime { .. })
    }

    /// **W6** for one operation: the family re-anchored at the **W5** instant, showing what this
    /// operation asked for.
    ///
    /// `params` is the working copy the operations before this one already landed on, so applying
    /// the staged operations in order is applying each to what the one before it left. `before` is
    /// the copy readers have been reading, which a move backwards is measured against: no
    /// operation of the transaction has been shown to anybody before the commit publishes them all.
    fn apply(
        self,
        before: &ParamsValue,
        params: &mut ParamsValue,
        anchor: &Anchor,
    ) -> Result<(), Refused> {
        let slot = self.slot();
        let Some(now) = anchor.of(slot.in_copy(before).timebase) else {
            return Err(Refused::Unread);
        };
        // What the family shows at the anchor: the value that bounds everything readers have
        // received, because no read completes between the counter going odd and this instant.
        let shown = slot.in_copy(before).line.project(now);
        let line = slot.within(params);
        // Where the operations before this one have left the family at the same instant.
        let so_far = line.line.project(now);

        let requested = match self {
            Self::Shift { by, .. } => {
                // Saturating for the comparison and checked for the value: a backwards move is
                // named as backwards whatever its magnitude, and a forward one that would leave
                // the range an instant holds is refused rather than wrapped.
                refuse_backwards(slot, shown, so_far.saturating_add(by))?;
                Nanos(
                    so_far
                        .0
                        .checked_add(by.0)
                        .ok_or(Refused::Argument(OUT_OF_RANGE))?,
                )
            }
            Self::SetTime { to, .. } => {
                refuse_backwards(slot, shown, to)?;
                to
            }
            Self::SetRate { rate, .. } => {
                line.line.rate = rate;
                so_far
            }
        };
        // Both anchors move together, so the old and new lines agree at the anchor and the time
        // readers observe is continuous across everything but the step the user asked for.
        line.line.fake_anchor = requested;
        line.line.timebase_anchor = now;

        if self.is_a_step() {
            // A move of the value is the user's own discontinuity, marked in the published epoch; a
            // change of speed leaves the line where it is.
            params.epoch = params.epoch.wrapping_add(1);
        }
        Ok(())
    }
}

/// Monotonic and Boottime refuse a value below `shown`, what the family shows at the anchor under
/// the parameters readers have been reading.
///
/// The comparison sits here, inside the section, rather than before it: the anchor is the one
/// value that bounds everything readers have already received, and a value compared before the
/// section was already stale when the comparison finished.
fn refuse_backwards(slot: Slot, shown: Nanos, requested: Nanos) -> Result<(), Refused> {
    let family = slot.family();
    if family.is_nondecreasing() && requested < shown {
        return Err(Refused::Backwards(family));
    }
    Ok(())
}

/// Why a commit was refused, in a form that allocates nothing, since nothing may be allocated or
/// freed while the write section is open: a thread of this process interrupted inside the
/// allocator, whose signal handler reads the clock, waits for the section to close, and would
/// still be holding the allocator's lock. The [`Error`] that names it is built after the section.
#[derive(Debug)]
enum Refused {
    /// A move the family's range has no room for.
    Argument(&'static str),
    /// A move backwards on a family that may not take one.
    Backwards(Family),
    /// The family's timebase would not read at the anchor.
    Unread,
    /// The write lock stayed with the process this one was forked from, which is known before the
    /// section opens.
    Io(io::Error),
}

impl From<io::Error> for Refused {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<Refused> for Error {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::Argument(why) => Self::BadArgument(why),
            Refused::Backwards(family) => Self::WouldGoBackwards(family),
            Refused::Unread => Self::Io(io::Error::other(
                "the family's timebase would not read inside the write section",
            )),
            Refused::Io(err) => Self::Io(err),
        }
    }
}

/// A change in flight: the write lock is held and nothing is written until [`Transaction::commit`].
///
/// The sequence counter stays even from `begin` to `commit`, so every reader in the session keeps
/// reading the old parameters and only other writers wait. A controller that dies in between
/// releases the lock through the kernel and leaves nothing behind, because **W2** never ran.
#[derive(Debug)]
pub struct Transaction<'a> {
    header: &'a Header,
    lock: WriteLock,
    staged: Vec<Operation>,
}

impl<'a> Transaction<'a> {
    /// **W1** over a session the caller already holds mapped: takes the write lock, and closes
    /// the section of a writer that died inside one.
    ///
    /// The sequence counter is even from then on, so every reader in the session keeps reading the old
    /// parameters until the commit and only other writers wait. The wait has no bound: a held lock
    /// means a live writer that will finish.
    ///
    /// [`Controller::begin`](crate::Controller::begin) is this over the session a controller
    /// attached. A target that sets the time is a writer for that one call and comes through here
    /// with the mapping its own constructor made, so a setter opens no second view of the session.
    ///
    /// # Errors
    /// [`Error::UnsupportedForKeeper`] on a null session, which has no parameters to change, and
    /// [`Error::Io`] when the lock file cannot be opened, is not ours, or cannot be locked.
    pub fn begin(header: &'a Header, lock_path: &Path) -> Result<Self, Error> {
        if Keeper::from_tag(header.keeper) != Some(Keeper::Affine) {
            return Err(Error::UnsupportedForKeeper);
        }
        Ok(Self::new(header, sync::begin(header, lock_path)?))
    }

    /// A transaction over `header`, holding the write lock `lock`, with nothing staged yet.
    const fn new(header: &'a Header, lock: WriteLock) -> Self {
        Self {
            header,
            lock,
            staged: Vec::new(),
        }
    }

    /// Stages a move of `family` by a duration. A change lands on every clock of the family.
    ///
    /// Nothing is written to the session, and a refusal here leaves the transaction as it was, so
    /// the caller may stage something else or abort.
    ///
    /// # Errors
    /// [`Error::BadArgument`] for Cpu, which has one setting and no single value it shows now.
    pub fn shift(&mut self, family: Family, by: Nanos) -> Result<(), Error> {
        let slot = Slot::of(family).ok_or(Error::BadArgument(CPU_HAS_ONE_SETTING))?;
        self.staged.push(Operation::Shift { slot, by });
        Ok(())
    }

    /// Stages a value for `family` to show now. A change lands on every clock of the family.
    ///
    /// Whether the value is one the family may take is decided at [`Transaction::commit`], against
    /// the anchor sampled inside the write section.
    ///
    /// # Errors
    /// [`Error::BadArgument`] for Cpu, which has one setting and no single value it shows now.
    pub fn set_time(&mut self, family: Family, to: Nanos) -> Result<(), Error> {
        let slot = Slot::of(family).ok_or(Error::BadArgument(CPU_HAS_ONE_SETTING))?;
        self.staged.push(Operation::SetTime { slot, to });
        Ok(())
    }

    /// Stages how fast `family` runs: fake nanoseconds per nanosecond of its timebase. A rate of
    /// zero freezes the family.
    ///
    /// A rate crosses this edge as a `double` and converts to the library's 32.32 fixed point
    /// here, the same conversion a rate the configuration names goes through when a session is
    /// created.
    ///
    /// # Errors
    /// [`Error::BadArgument`] for a negative rate, a rate at or above the ceiling, a rate that is
    /// not a number, or for Cpu, whose rate is fixed at creation because a writer in another
    /// process cannot read the target thread's own CPU clock.
    pub fn set_rate(&mut self, family: Family, rate: f64) -> Result<(), Error> {
        let slot = Slot::of(family).ok_or(Error::BadArgument(CPU_HAS_ONE_SETTING))?;
        let rate = Rate::from_f64(rate).ok_or(Error::BadArgument(BAD_RATE))?;
        self.staged.push(Operation::SetRate { slot, rate });
        Ok(())
    }

    /// **W2** through **W12**: the staged operations applied in order against one anchor, and
    /// published once.
    ///
    /// The whole transaction is one write section, so a reader sees all of it or none of it, and
    /// three families change together against timebases sampled inside that one section.
    ///
    /// # Errors
    /// Whatever the first refused operation refused with. A refusal aborts the whole transaction
    /// with nothing written: **W6** through **W9** never ran and the shadow-complete flag is still
    /// clear, so the section closes looking to a reader exactly like a writer that died between
    /// **W3** and **W7**.
    pub fn commit(self) -> Result<(), Error> {
        self.commit_or_else(|refusal| refusal)
    }

    /// [`Transaction::commit`], with `refused` handed the refusal while the write lock is still
    /// held, so whatever it puts back outside the session is back before another writer begins.
    ///
    /// # Errors
    /// What `refused` makes of the first refused operation's [`Error`].
    pub fn commit_or_else<E>(self, refused: impl FnOnce(Error) -> E) -> Result<(), E> {
        let Self {
            header,
            lock,
            staged,
        } = self;
        // The operations are borrowed, so the list holding them is freed after the section rather
        // than inside it.
        let published = lock.publish::<Refused>(header, |anchor, live| {
            let mut next = live;
            for &operation in &staged {
                operation.apply(&live, &mut next, anchor)?;
            }
            Ok(next)
        });
        drop(staged);
        let outcome = published.map_err(|refusal| refused(Error::from(refusal)));
        drop(lock); // W12
        outcome
    }

    /// Discards the staged operations and releases the write lock, having written nothing.
    pub fn abort(self) {
        drop(self);
    }
}
