//! What a node with an extension does when it fails at start after start.
//!
//! The platform counts the unclean starts in a row: a crash, a watchdog reset or a hang before
//! the node has run well for a minute. A repeater without an extension stops in the fault console
//! early. One with an extension gets more tries, because the extension is the likely cause and
//! can be put right without the owner: first by the extension itself, then by the role, which
//! leaves it out.
//!
//! These numbers are the only place to change that. Each is the count carried into a start. They
//! hold for every image with an extension, also while the owner has switched it off.
//!
//! Whoever can crash the node can bring about both the rollback and the start without the
//! extension. So neither may weaken a security rule: see [`ROLL_BACK_AT`] and [`LEAVE_OUT_AT`].

/// From this count on the extension should undo what it changed last, for example go back to its
/// earlier state. This is its own business: it gets the count in
/// [`RepeaterExt::early_boot`](super::RepeaterExt::early_boot), and the role does nothing.
///
/// An attacker who can crash the node can cause it. A rollback must never lower a replay floor, a
/// revocation or a key version: keep those apart from what is rolled back.
pub const ROLL_BACK_AT: u8 = 3;

/// From this count on the role runs without the extension until the next start, however long that
/// takes: a node that then runs well does not start again by itself.
///
/// An attacker who can crash the node can cause this too, so an extension must not be the only
/// thing that enforces a security rule.
pub const LEAVE_OUT_AT: u8 = 4;

/// From this count on the node stays in the fault console, off the air: it fails without the
/// extension too.
pub const FAULT_CONSOLE_AT: u8 = 5;

const _: () = assert!(
    0 < ROLL_BACK_AT && ROLL_BACK_AT < LEAVE_OUT_AT && LEAVE_OUT_AT < FAULT_CONSOLE_AT,
    "each step needs a start of its own"
);

/// How the node starts, as the platform tells the role before anything of the role runs: a normal
/// start after a number of failed ones, or a start for an update.
///
/// One byte, because a firmware without an extension still carries it in the state of its boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Start(u8);

/// Why the role leaves the extension out of a start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LeftOut {
    /// It does not. The all-zero value, for the role's static.
    No = 0,
    /// The node failed at too many starts in a row ([`LEAVE_OUT_AT`]).
    Crashes,
    /// The start is for an update ([`Start::UPDATE`]).
    Update,
}

impl Start {
    /// A start only to take a firmware update (`start ota` on the ESP32-S3). The extension stays
    /// out of it, whatever the count: an update must be able to replace one that crashes.
    pub const UPDATE: Self = Self(u8::MAX);

    /// A normal start, after `unclean` failed ones in a row.
    pub const fn after(unclean: u8) -> Self {
        // The highest value is `UPDATE`; no limit is near it.
        Self(if unclean == u8::MAX {
            u8::MAX - 1
        } else {
            unclean
        })
    }

    /// The unclean starts in a row before this one; `None` in a start for an update.
    pub const fn unclean(self) -> Option<u8> {
        if self.0 == Self::UPDATE.0 {
            None
        } else {
            Some(self.0)
        }
    }

    /// Whether the role leaves the extension out of this start, and why.
    pub const fn left_out(self) -> LeftOut {
        match self.unclean() {
            Some(n) if n >= LEAVE_OUT_AT => LeftOut::Crashes,
            Some(_) => LeftOut::No,
            None => LeftOut::Update,
        }
    }
}
