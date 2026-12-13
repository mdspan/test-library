//! The controller: how a session changes after it is created.
//!
//! A change is a [transaction](Transaction): [`Controller::begin`] takes the write lock,
//! operations are staged in order, and `commit` applies them in one write section against one
//! anchor and publishes once. [`Controller::get`] and [`Controller::info`] read a session,
//! including one on the null keeper, where every change is rejected.
//!
//! State kept between changes, such as the rate a freeze returns to, belongs to the caller.

mod error;
mod info;
mod transaction;

use std::io;
use std::path::Path;

use common::platform::{default_timebase, genuine_nanos};
use common::session::layout::Keeper;
use common::session::{self, Session, clock_now, naming};
use common::time::{Family, Nanos};

pub use error::{Code, Error};
pub use info::{FamilyInfo, Info};
pub use transaction::Transaction;

/// Message for a family clock the kernel fails to read: only a removed clock id leads here.
const NO_READING: &str = "the family's clock would not read";

/// A session opened for change, by the path of its session file.
///
/// Holding one keeps the session mapped. The write lock alone marks a transaction in flight.
#[derive(Debug)]
pub struct Controller {
    session: Session,
}

impl Controller {
    /// Attaches by the path of the session file, applying the security checks a target applies.
    ///
    /// The file and its directory must be ours, the file must be a regular file, and neither a
    /// symlink nor a FIFO is followed. The path comes from `LIBTIMEWARP__SHARED_FILE` in the
    /// environment of any process of the tree, or from reading the session directory.
    ///
    /// # Errors
    /// [`Error::NoSession`] when the path holds nothing, [`Error::BadSessionFile`] when what it
    /// holds is not a session this library can read, [`Error::NotOurs`] when the file or its
    /// directory belongs to somebody else, and [`Error::Io`] when a step fails outright.
    pub fn attach(path: &Path) -> Result<Self, Error> {
        Ok(Self {
            session: session::attach(path)?,
        })
    }

    /// Where the session file lives.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.session.path()
    }

    /// What `family` shows now.
    ///
    /// Uses the read path a target takes. A session on the null keeper answers with the genuine
    /// reading. The hook is not consulted: this is the keeper's answer, which a process gets
    /// where the hook declines.
    ///
    /// # Errors
    /// [`Error::BadArgument`] for Cpu, which has no single value it shows now, because each of its
    /// clocks scales its own consumption. [`Error::Io`] when the kernel fails to read the family's
    /// clock.
    pub fn get(&self, family: Family) -> Result<Nanos, Error> {
        let clock =
            default_timebase(family).ok_or(Error::BadArgument(error::CPU_HAS_ONE_SETTING))?;
        let header = self.session.header();
        let showing = match self.keeper() {
            Keeper::Affine => clock_now(header, clock),
            Keeper::Null => genuine_nanos(clock),
        };
        showing.ok_or_else(|| Error::Io(io::Error::other(NO_READING)))
    }

    /// How the session was set up, what each family is doing, and what went wrong with it.
    ///
    /// Reports the [fault](common::session::layout::Fault): a creator that could not set up what
    /// the environment requested publishes a session on the null keeper with no hook and the fault
    /// recorded in it.
    #[must_use]
    pub fn info(&self) -> Info {
        Info::of(self.session.header())
    }

    /// The keeper this session computes through. [`Controller::attach`] rejects an unknown tag, so
    /// the tag here always names one.
    fn keeper(&self) -> Keeper {
        Keeper::from_tag(self.session.header().keeper).unwrap_or(Keeper::Null)
    }

    /// **W1**: takes the write lock, and closes the section of a writer that died inside one.
    ///
    /// The sequence counter stays even while the transaction is open, so readers keep reading the
    /// old parameters and only other writers wait. The wait has no bound: a held lock means a live
    /// writer.
    ///
    /// # Errors
    /// [`Error::UnsupportedForKeeper`] on a null session, and [`Error::Io`] when the lock file
    /// cannot be opened, is not ours, or cannot be locked.
    pub fn begin(&self) -> Result<Transaction<'_>, Error> {
        Transaction::begin(
            self.session.header(),
            &naming::lock_path(self.session.path()),
        )
    }
}
