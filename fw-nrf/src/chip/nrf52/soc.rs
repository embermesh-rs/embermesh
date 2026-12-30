//! The register-level boot code of the nRF52840, called by the shared `chip::boot` and `lib.rs`
//! (the facade's `soc`).
//!
//! `GPREGRET2` holds the unclean-boot marker; `GPREGRET` belongs to the Adafruit bootloader and is
//! written only to request the UF2 drive (0x57) or the bootloader's OTA mode (0xA8: BLE OTA DFU,
//! or the GFSK radio DFU of the GDFU bootloader).

use embassy_nrf::gpio::Level;
use embassy_nrf::pac;
use embassy_nrf::pac::gpio::vals::{Dir, Input, Pull, Sense};
use embassy_nrf::pac::power::regs::{Gpregret, Gpregret2, Resetreas};
use embermesh::cli::DfuSupport;

use crate::board::{BoardSpec, WakePin};
use crate::chip::BootRequest;

/// Adafruit UF2 bootloader: `GPREGRET` value that starts the UF2 drive.
const DFU_MAGIC_UF2: u32 = 0x57;
/// Adafruit bootloader: `GPREGRET` value that starts the BLE OTA DFU mode.
const DFU_MAGIC_OTA: u32 = 0xA8;

/// What `start dfu` does: reboot into the UF2 bootloader.
pub const DFU: DfuSupport = DfuSupport::Nrf52;
/// Whether `start ota` reboots into the bootloader's OTA DFU mode (`NrfBoard::ota_start`):
/// yes, the Adafruit bootloader of every nRF52 board has it (the GDFU bootloader takes the
/// same request).
pub const OTA_REBOOT: bool = true;
/// Whether `get pwrmgt.*` is supported (ZephCore: nRF52 only).
pub const PWRMGT: bool = true;
/// The RESETREAS bit table of this chip, for `pure::reset::reset_reason_text`.
pub const RESET_LABELS: &[(&str, u32)] = crate::pure::reset::NRF52_LABELS;
/// The reset reason text for this chip's RESETREAS.
pub fn reset_text(
    reason: u32,
    panic: Option<crate::pure::panic_mark::PanicMark>,
) -> heapless::String<{ crate::pure::reset::REASON_LEN }> {
    crate::pure::reset::reset_reason_text(RESET_LABELS, reason, panic)
}
/// The RESETREAS classes of this chip, for `PanicMark::carried_from`.
pub const RESET_CLASSES: crate::pure::panic_mark::ResetClasses =
    crate::pure::panic_mark::NRF52_CLASSES;

/// Before `embassy_nrf::init`: nothing on the nRF52.
pub fn pre_init(_spec: &BoardSpec) {}

/// After `embassy_nrf::init`: nothing on the nRF52.
pub fn post_init(_spec: &BoardSpec) {}

/// Reads and clears RESETREAS.
pub fn take_resetreas() -> u32 {
    let power = pac::POWER;
    let reason = power.resetreas().read().0;
    power.resetreas().write_value(Resetreas(reason));
    reason
}

/// The unclean-boot marker byte (`GPREGRET2`). A power-on or brown-out reset clears it.
pub fn marker_read() -> u8 {
    // The register is 8 bits wide; the upper bits read as zero.
    (pac::POWER.gpregret2().read().0 & 0xFF) as u8
}

/// The UF2 bootloader's version token (`get bootloader.ver`, and the GDFU check of `start ota`),
/// read from its flash image. Scans [`embermesh::bootloader::UF2_INFO_READ_LEN`] bytes at
/// [`embermesh::bootloader::UF2_INFO_START`] (0xFB000..0xFE01F, inside the bootloader's flash and
/// the nRF52840's 1 MB). Call it once at boot and keep the result; the string lives in flash, so
/// it is `'static`.
#[allow(unsafe_code)] // One bounded read of the bootloader's flash, see the SAFETY comment.
pub fn bootloader_version() -> Option<&'static str> {
    use embermesh::bootloader::{UF2_INFO_READ_LEN, UF2_INFO_START, uf2_version};
    // SAFETY: this assumes an nRF52840 (1 MB flash): the range ends at 0xFE01F, which would fault
    // on a 512 KB part. It is mapped, readable flash. The flash ACL and BPROT block only writes
    // and erases, not reads, so protecting the bootloader does not stop this. It is never written
    // while the app runs (the bootloader owns it, away from the app, bonds and /lfs), and `u8` has
    // no alignment or validity requirement.
    let region =
        unsafe { core::slice::from_raw_parts(UF2_INFO_START as *const u8, UF2_INFO_READ_LEN) };
    uf2_version(region)
}

/// Which GDFU bootloader is installed (`start gdfu.proxy`): scans the bootloader's 48 KB of flash,
/// so only when the command asks.
#[allow(unsafe_code)] // One bounded read of the bootloader's flash, see the SAFETY comment.
pub fn gdfu_bootloader() -> embermesh::bootloader::GdfuBootloader {
    use embermesh::bootloader::{BOOTLOADER_LEN, BOOTLOADER_START, gdfu_bootloader};
    // SAFETY: as in `bootloader_version`: mapped, readable flash of an nRF52840, from 0xF4000 to
    // its end at 0x100000, which nothing writes while the app runs, read as plain `u8`s.
    let region =
        unsafe { core::slice::from_raw_parts(BOOTLOADER_START as *const u8, BOOTLOADER_LEN) };
    gdfu_bootloader(region)
}

/// `FICR.DEVICEADDR[0]`: the target ID the GDFU bootloader beacons (the low 32 bits of the BLE
/// identity address).
pub fn gdfu_target_id() -> u32 {
    pac::FICR.deviceaddr(0).read()
}

/// Writes the marker byte to `GPREGRET2`.
pub fn marker_write(v: u8) {
    pac::POWER.gpregret2().write_value(Gpregret2(u32::from(v)));
}

/// Clears a stale bootloader request (as ZephCore's `clearBootloaderMagic`).
pub fn clear_boot_request() {
    pac::POWER.gpregret().write_value(Gpregret(0));
}

/// Asks the bootloader for the UF2 drive or the BLE OTA mode on the next reset.
pub fn arm_boot_request(r: BootRequest) {
    let magic = match r {
        BootRequest::Uf2 => DFU_MAGIC_UF2,
        BootRequest::BleOta => DFU_MAGIC_OTA,
    };
    pac::POWER.gpregret().write_value(Gpregret(magic));
}

/// Enters System OFF; only a reset or the `wake` pin going active (low, or high with `WakePin::active_high`) gets out (the chip then resets).
pub fn system_off(wake: Option<WakePin>) -> ! {
    if let Some(w) = wake {
        let port = if w.port == 0 { pac::P0 } else { pac::P1 };
        port.pin_cnf(usize::from(w.pin)).write(|c| {
            c.set_dir(Dir::Input);
            c.set_input(Input::Connect);
            if w.active_high {
                c.set_pull(Pull::Disabled);
                c.set_sense(Sense::High);
            } else {
                c.set_pull(Pull::Pullup);
                c.set_sense(Sense::Low);
            }
        });
        // A latch left by an earlier press (the PORT event used it) must not count as a wake.
        port.latch().write(|l| l.0 = 1 << w.pin);
    }
    pac::POWER.systemoff().write(|w| w.set_systemoff(true));
    loop {
        cortex_m::asm::wfe();
    }
}

/// Whether the pin reads low.
pub fn pin_is_low(port: u8, pin: u8) -> bool {
    let port = if port == 0 { pac::P0 } else { pac::P1 };
    (port.in_().read().0 >> pin) & 1 == 0
}

/// Drives a pin that `embassy-nrf` does not expose to `level` through the registers (the NFC
/// pins P0.09 and P0.10: exposing them as `Peri`s needs the `nfc-pins-as-gpio` feature, which
/// also writes UICR, and the firmware leaves UICR as the bootloader set it). If UICR still has
/// the pins as NFC antenna inputs, the write has no effect, which is harmless.
pub fn drive_raw(port: u8, pin: u8, level: Level) {
    let p = if port == 0 { pac::P0 } else { pac::P1 };
    p.pin_cnf(usize::from(pin)).write(|c| {
        c.set_dir(Dir::Output);
        c.set_input(Input::Disconnect);
    });
    match level {
        Level::High => p.outset().write(|w| w.0 = 1 << pin),
        Level::Low => p.outclr().write(|w| w.0 = 1 << pin),
    }
}

/// Turns on the pull-up of `port`.`pin` and keeps the rest of its configuration. For a UART RX
/// pin after the driver set it up: the HAL leaves it without a pull, so an unconnected line
/// would float and read as noise (ZephCore's `bias-pull-up`).
#[cfg(feature = "rs232-bridge")]
pub fn pull_up_raw(port: u8, pin: u8) {
    let p = if port == 0 { pac::P0 } else { pac::P1 };
    p.pin_cnf(usize::from(pin))
        .modify(|c| c.set_pull(Pull::Pullup));
}

/// Whether USB power is present (`POWER.USBREGSTATUS.VBUSDETECT`).
pub fn external_power() -> Option<bool> {
    Some(pac::POWER.usbregstatus().read().vbusdetect())
}
