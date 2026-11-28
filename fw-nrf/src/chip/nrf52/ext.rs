//! The external flash (`/ext`) of the nRF52840 boards that have one: the QSPI part with feature
//! `qspi`, nothing without it.

use super::QspiParts;
use crate::RoleKind;

/// The `/ext` device type: the QSPI flash with feature `qspi`.
#[cfg(feature = "qspi")]
pub type ExtStore = super::qspi::QspiExt;

/// The `/ext` device type of an image without the `qspi` feature: no value exists, so no QSPI driver
/// and no second littlefs volume is built.
#[cfg(not(feature = "qspi"))]
pub use no_ext::NoExt as ExtStore;

#[cfg(not(feature = "qspi"))]
mod no_ext {
    use em_app::storage::{BlockDevice, FlashFault};

    /// A flash that cannot exist: the `/ext` slot of a board without external flash.
    #[derive(Debug)]
    pub enum NoExt {}

    impl BlockDevice for NoExt {
        const BLOCK_SIZE: usize = 4096;
        const BLOCK_COUNT: usize = 1;
        const READ_SIZE: usize = 1;
        const PROG_SIZE: usize = 1;

        fn power_down(&mut self) {
            match *self {}
        }

        fn read(&mut self, _off: u32, _buf: &mut [u8]) -> Result<(), FlashFault> {
            match *self {}
        }

        fn write(&mut self, _off: u32, _data: &[u8]) -> Result<(), FlashFault> {
            match *self {}
        }

        fn erase(&mut self, _off: u32, _len: u32) -> Result<(), FlashFault> {
            match *self {}
        }
    }
}

/// The peripheral and pins `/ext` needs.
pub type ExtParts = QspiParts;

/// Opens `/ext`: only for the companion (XIAO); a repeater puts the flash into deep power-down.
/// `None` if the board has no flash, the part does not answer, or the role does not use it.
#[cfg(feature = "qspi")]
pub fn open(p: Option<ExtParts>, kind: RoleKind) -> Option<ExtStore> {
    use log::{error, warn};

    match p {
        Some(parts) => match ExtStore::new(parts, super::irq::Irqs) {
            Ok(mut q) if kind == RoleKind::Companion => {
                q.set_kick(crate::chip::wdt::kick);
                Some(q)
            }
            Ok(mut q) => {
                if q.power_down().is_err() {
                    warn!("QSPI: deep power-down failed");
                }
                None
            }
            Err(e) => {
                error!("QSPI init failed: {e:?}; /ext is absent");
                None
            }
        },
        None => None,
    }
}

/// Without the feature the boards that reach here have no QSPI (checked by `ext_flash_needs_qspi`).
#[cfg(not(feature = "qspi"))]
pub fn open(p: Option<ExtParts>, _kind: RoleKind) -> Option<ExtStore> {
    let _ = p;
    None
}
