//! The port between the Bluetooth update service and the firmware's update controller.
//!
//! The BLE task answers the service's reads and writes by calling the [`BleOtaPort`] the
//! firmware set with [`set_ota_port`]; every call is cheap (it parses, copies and queues only),
//! because the BLE task also serves the phone app. The firmware's own task does the slow work
//! (the header and signature check, the flash writes) and wakes the BLE task with
//! [`OTA_NOTIFY`] when a STATUS notification is due.
//!
//! The BLE task also reports what happens to the bonds ([`BondEvent`]): the firmware keeps the
//! list of bonds that are trusted for updates (made under a passkey of the user's own) from them.

use core::cell::Cell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;

use super::bonds::{PeerId, StoredBond};
use super::ota_proto::{CtrlError, INFO_LEN, STATUS_LEN};
use crate::Cs;

/// The link a request came on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaLink {
    /// This connection's number: a new one for every connection since boot.
    pub conn_id: u32,
    /// The bonded peer's identity, once the link is encrypted with a stored bond or a new
    /// pairing (`None` before, or when the store holds no bond for it).
    pub peer: Option<PeerId>,
    /// The link is encrypted and authenticated.
    pub authenticated: bool,
    /// The link's ATT MTU.
    pub att_mtu: u16,
}

/// What happened to the bonds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BondEvent<'a> {
    /// A pairing completed (any outcome). `trusted_now`: it was authenticated, its bond was
    /// saved, it is not a stub, and the stack ran with a passkey other than the default.
    /// `stored`: the store's bonds after it, `None` when the store could not be read (the
    /// peer's bond is then not trusted, the others stay as they were).
    Paired {
        /// The peer's identity.
        id: PeerId,
        /// The new bond may be trusted for updates.
        trusted_now: bool,
        /// The store's bonds after the pairing.
        stored: Option<&'a [StoredBond]>,
    },
    /// The store's bonds (at start, and after any other change). Not sent when the store could
    /// not be read: the list then stays as it was (at start: nothing is trusted).
    Stored(&'a [StoredBond]),
    /// A factory reset erased every bond.
    FactoryReset,
}

/// The firmware's side of the update service.
pub trait BleOtaPort: Sync {
    /// INFO for `link`.
    fn info(&self, link: &OtaLink, out: &mut [u8; INFO_LEN]);
    /// A CTRL write from `link`: parses and queues only.
    ///
    /// # Errors
    ///
    /// The [`CtrlError`] the link gets as an ATT error.
    fn ctrl(&self, link: &OtaLink, data: &[u8]) -> Result<(), CtrlError>;
    /// A DATA write from `link`.
    fn data(&self, link: &OtaLink, data: &[u8]);
    /// The STATE `link` reads.
    fn state(&self, link: &OtaLink, out: &mut [u8; STATUS_LEN]);
    /// The next STATUS notification for `link`, if one is due.
    fn next_notify(&self, link: &OtaLink, out: &mut [u8; STATUS_LEN]) -> bool;
    /// Connection `conn_id` ended.
    fn link_down(&self, conn_id: u32);
    /// The bonds changed.
    fn bond_event(&self, e: BondEvent<'_>);
    /// The stack runs with the default passkey (it was started with it, or not started yet).
    fn boot_passkey_default(&self) -> bool;
}

static PORT: Mutex<Cs, Cell<Option<&'static dyn BleOtaPort>>> = Mutex::new(Cell::new(None));

/// Wakes the BLE task to send the due STATUS notifications ([`BleOtaPort::next_notify`]).
pub static OTA_NOTIFY: Signal<Cs, ()> = Signal::new();

/// Sets the port the service calls. Until it is set, the service reads zeros, refuses every
/// CTRL write as not now and drops DATA.
pub fn set_ota_port(p: &'static dyn BleOtaPort) {
    PORT.lock(|c| c.set(Some(p)));
}

/// The port, once set.
pub fn ota_port() -> Option<&'static dyn BleOtaPort> {
    PORT.lock(Cell::get)
}

/// Whether a pairing's bond may be trusted for updates: authenticated, saved, not a stub, and
/// made while the stack ran with a passkey of the user's own.
pub const fn trusted_now(
    authenticated: bool,
    saved: bool,
    stub: bool,
    boot_passkey_default: bool,
) -> bool {
    authenticated && saved && !stub && !boot_passkey_default
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_saved_authenticated_pairing_under_the_users_pin_is_trusted() {
        assert!(trusted_now(true, true, false, false));
        for (a, s, st, d) in [
            (false, true, false, false),
            (true, false, false, false),
            (true, true, true, false),
            (true, true, false, true),
            (false, false, true, true),
        ] {
            assert!(!trusted_now(a, s, st, d), "{a} {s} {st} {d}");
        }
    }
}
