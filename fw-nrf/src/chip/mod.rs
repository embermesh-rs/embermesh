//! The chip layer: the modules shared by every chip, and a
//! facade that selects the chip's own half by Cargo feature and re-exports the same names.
//!
//! Shared here: the BLE host glue (`ble`), reset reasons and the panic and fault handlers
//! (`boot`), the MPSL flash bridge and its regions (`flash`), the HFXO arbiter (`hfxo`), the LoRa
//! radio (`radio`), the retained RAM block (`retained`), the SPI wrapper (`spi`), the MCU
//! temperature (`temp`) and the watchdog (`wdt`). Per chip (`nrf52/`, `nrf54l/`): `irq`, `soc`
//! (the only register-level boot code), `mpsl`, `rng`, `saadc`, `mpu_guard`, `wired`, `ext`,
//! `layout`, and on the nRF52 the board peripherals (QSPI, GPS, displays).
//!
//! `unsafe` is confined to the modules that need it, each with `SAFETY` comments: interrupt
//! binding and the radio executor handler (`irq`), the stack guard (`mpu_guard`), the two bounded
//! reads of the bootloader's flash (`nrf52::soc::{bootloader_version, gdfu_bootloader}`), the nRF54L
//! re-reset record and its unnamed registers (`nrf54l::soc`), the nRF52 SAADC's power cycle
//! (`nrf52::saadc`), the retained RAM block (`retained`), the panic and fault handlers (`boot`),
//! the MPSL and SoftDevice Controller FFI (`mpsl`, `flash`, `temp`).

#[cfg(all(feature = "nrf52840", feature = "nrf54l15"))]
compile_error!("features `nrf52840` and `nrf54l15` are mutually exclusive: pick one chip");
#[cfg(not(any(feature = "nrf52840", feature = "nrf54l15")))]
compile_error!("no chip selected: enable exactly one of the features `nrf52840` and `nrf54l15`");

#[cfg(all(feature = "nrf54l15", feature = "display"))]
compile_error!("feature `display` needs the nRF52840 (`nrf54l15` has no display driver)");
#[cfg(all(feature = "nrf54l15", feature = "epd"))]
compile_error!("feature `epd` needs the nRF52840 (`nrf54l15` has no display driver)");
#[cfg(all(feature = "nrf54l15", feature = "gps"))]
compile_error!("feature `gps` needs the nRF52840 (the GPS driver is not ported to `nrf54l15`)");
#[cfg(all(feature = "nrf54l15", feature = "button-debug"))]
compile_error!("feature `button-debug` needs the nRF52840 (it streams over USB)");
#[cfg(all(feature = "nrf54l15", feature = "off-after-unplug"))]
compile_error!("feature `off-after-unplug` needs the nRF52840 (it watches the USB VBUS)");
#[cfg(all(feature = "nrf54l15", feature = "qspi"))]
compile_error!("feature `qspi` needs the nRF52840 (no nRF54L board has external flash)");
#[cfg(all(feature = "nrf54l15", feature = "dev-stats"))]
compile_error!(
    "feature `dev-stats` is not ported to `nrf54l15` yet (its power line reads nRF52 registers)"
);
#[cfg(all(feature = "nrf52840", feature = "uart-companion"))]
compile_error!("feature `uart-companion` needs the nRF54L15 (the nRF52 companion is on USB)");
#[cfg(all(feature = "nrf52840", feature = "lr2021"))]
compile_error!("feature `lr2021` needs the nRF54L15 (no nRF52840 board carries an LR2021 yet)");
#[cfg(all(feature = "nrf54l15", feature = "lr1110"))]
compile_error!("feature `lr1110` needs the nRF52840 (no nRF54L15 board carries an LR1110)");
#[cfg(all(feature = "lr1110", feature = "lr2021"))]
compile_error!("features `lr1110` and `lr2021` are mutually exclusive: pick one radio driver");
#[cfg(all(feature = "nrf54l15", feature = "rs232-bridge"))]
compile_error!(
    "feature `rs232-bridge` needs the nRF52840 (on the XIAO nRF54L15, D6 and D7 are on port P2, which only the LoRa SPI's SERIAL00 reaches)"
);
#[cfg(all(feature = "gps", feature = "rs232-bridge"))]
compile_error!("features `gps` and `rs232-bridge` do not go together: both use UARTE0");
#[cfg(all(feature = "nrf54l15", feature = "env-sensors"))]
compile_error!(
    "feature `env-sensors` needs the nRF52840 (the sensor task runs on TWIM0 of the WisBlock core)"
);
#[cfg(all(feature = "nrf52840", feature = "rtt"))]
compile_error!("feature `rtt` needs the nRF54L15 (the nRF52 images log over USB)");

#[allow(unsafe_code)] // One `Send` assertion for the BLE statics.
pub mod ble;
#[allow(unsafe_code)] // `HardFault` is an `unsafe fn` by cortex-m-rt's contract.
pub mod boot;
#[allow(unsafe_code)] // Blocking MPSL flash bridge: FFI and a hand-made waker.
pub mod flash;
pub mod hfxo;
pub mod radio;
#[allow(unsafe_code)] // The one reviewed unsafe block: volatile access to `.uninit.em_retained`.
pub mod retained;
#[cfg(feature = "rtt")]
#[allow(unsafe_code)] // `rtt_init!` writes the RTT control block, a `static mut`.
pub mod rtt;
pub mod spi;
pub mod temp;
pub mod wdt;

#[cfg(feature = "nrf52840")]
mod nrf52;
#[cfg(feature = "nrf52840")]
pub(crate) use nrf52::chip_parts;
#[cfg(feature = "nrf52840")]
pub use nrf52::*;

#[cfg(feature = "nrf54l15")]
mod nrf54l;
#[cfg(feature = "nrf54l15")]
pub(crate) use nrf54l::chip_parts;
#[cfg(feature = "nrf54l15")]
pub use nrf54l::*;

/// What the bootloader is asked for on the next reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootRequest {
    /// The UF2 drive.
    Uf2,
    /// The BLE OTA DFU mode.
    BleOta,
}
