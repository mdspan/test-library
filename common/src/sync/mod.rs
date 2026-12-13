//! The seqlock, and the two flows around it.
//!
//! A writer killed at any instant leaves a whole copy behind: readers keep completing past it, and
//! the next writer repairs. `R1` through `R10` and `W1` through `W12` name the steps of the two
//! flows.

mod lock;
mod read;
mod write;

pub use lock::{WriteLock, create, install, lock_request, probe_held, unlock_request};
pub use read::{READ_PATIENCE_NS, read};
pub use write::{Anchor, WRITE_SETTLE_NS, begin};

#[cfg(all(test, loom))]
mod interleavings;
#[cfg(test)]
mod tests;
