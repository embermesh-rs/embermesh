//! No external flash on the nRF54L15 boards (the XIAO nRF54L15 has no `qspi_lfs` node): `/ext`
//! is a type with no value, and [`open`] always answers `None`.

use crate::RoleKind;

/// The `/ext` device type: none (em-app's uninhabited `NoExt`).
pub type ExtStore = em_app::storage::NoExt;

/// What a board would hand over for `/ext`: nothing can be built, so `Some` never happens.
pub type ExtParts = core::convert::Infallible;

/// Opens `/ext`: never on this chip.
pub fn open(p: Option<ExtParts>, _kind: RoleKind) -> Option<ExtStore> {
    match p {
        Some(never) => match never {},
        None => None,
    }
}
