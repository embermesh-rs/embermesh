//! The ESP32-S3 chip layer.
//!
//! `ble` (the TrouBLE host over esp-radio's controller), `boot` (reset reason, panic marker,
//! halts), `flash` (the bond and `/lfs` windows and the inactive OTA slot on esp-storage), `ota`
//! (the OTA slot writer, activation, boot check and confirmation), `radio` and `spi` (the SX126x on
//! SPI2 and its interrupt executor; with feature `tdeck-ui`, `shared_spi`: SPI2 shared with the
//! T-Deck's display), `retained` (RTC RAM clock, marker and OTA request), `rng` (the TRNG
//! entropy source), `battery` (the Heltec and T-Beam 1W battery dividers on ADC1), `adc2_oneshot`
//! (the T-Beam 1W's PA thermistor on ADC2), `temp` (MCU temperature), `pmu` (the T-Beam Supreme's power
//! chip, feature `axp2101`), `wdt` (TIMG1 watchdog), `wired` (the wired link on
//! the USB-Serial-JTAG or UART0) and `efuse` (the embedded PSRAM guard).
//!
//! `unsafe` stays confined to the places that need it, each with a `SAFETY` comment: the BLE
//! statics (`ble`), the RTC RAM block (`retained`), the halts that take the low-power controller
//! back (`boot`), the ROM calls of the temperature sensor (`temp`) and of the entropy checks
//! (`rng`, `adc1_oneshot`, `adc2_oneshot`, and `entropy_probe` in `dev-stats` builds), the PSRAM heap region (`psram`), the
//! stack painting and scan of the T-Deck's System info (`sysmem`), and
//! [`hold_pin`], which takes a pin back for the power-off.

pub mod adc1_oneshot;
// The PA thermistor's reading on ADC2 (the T-Beam 1W's fan, feature `pa-fan`).
#[cfg(feature = "pa-fan")]
pub mod adc2_oneshot;
pub mod battery;
pub mod ble;
pub mod boot;
pub mod efuse;
#[cfg(feature = "dev-stats")]
pub mod entropy_probe;
pub mod flash;
pub mod ota;
// The T-Beam Supreme's power chip.
#[cfg(feature = "axp2101")]
pub mod pmu;
pub mod psram;
pub mod radio;
pub mod retained;
pub mod rng;
#[cfg(feature = "tdeck-ui")]
pub mod shared_spi;
pub mod spi;
#[cfg(feature = "tdeck-ui")]
pub mod sysmem;
pub mod temp;
pub mod wdt;
pub mod wired;

use esp_hal::gpio::{AnyPin, Level, Output, OutputConfig};
use esp_hal::peripherals::{
    ADC1, BT, FLASH, FROM_CPU_INTR0, FROM_CPU_INTR1, FROM_CPU_INTR2, LPWR, PSRAM, RNG, RSA, SHA,
    TIMG0, TIMG1, UART0, USB_DEVICE, WIFI,
};

/// The chip peripherals left after the board module took its pins.
pub struct ChipParts {
    /// The SPI flash (esp-storage): the bond and `/lfs` windows.
    pub flash: FLASH<'static>,
    /// The random number generator.
    pub rng: RNG<'static>,
    /// ADC1: held by the TRNG entropy source for the whole run.
    pub adc1: ADC1<'static>,
    /// The Bluetooth controller (companion).
    pub bt: BT<'static>,
    /// The WiFi radio (observer).
    pub wifi: WIFI<'static>,
    /// The SHA accelerator (the observer's TLS).
    pub sha: SHA<'static>,
    /// The RSA accelerator (the observer's TLS).
    pub rsa: RSA<'static>,
    /// The USB-Serial-JTAG (the wired link on most boards).
    pub usb: USB_DEVICE<'static>,
    /// UART0 (the wired link on a board with a USB-to-UART bridge, the Heltec V3).
    pub uart0: UART0<'static>,
    /// Timer group 0: timer 0 drives the esp-rtos scheduler and the embassy time driver.
    /// [`crate::start_scheduler`] takes it (`None` afterwards).
    pub timg0: Option<TIMG0<'static>>,
    /// Timer group 1: its main watchdog.
    pub timg1: TIMG1<'static>,
    /// Software interrupt 0: the esp-rtos scheduler's. [`crate::start_scheduler`] takes it
    /// (`None` afterwards).
    pub sw_int0: Option<FROM_CPU_INTR0<'static>>,
    /// Software interrupt 1: the radio's interrupt executor.
    pub sw_int1: FROM_CPU_INTR1<'static>,
    /// Software interrupt 2: the interrupt executor of the wired link on UART0
    /// (`wired::start`; `None` once taken).
    pub sw_int2: Option<FROM_CPU_INTR2<'static>>,
    /// The low-power controller: the light-sleep idle hook takes it in [`crate::start_scheduler`]
    /// (feature `light-sleep`; `None` afterwards); deep sleep and the download-mode request use
    /// the registers directly.
    pub lpwr: Option<LPWR<'static>>,
    /// The PSRAM. [`crate::early_init`] takes it for the heap in the `psram` builds (`None`
    /// afterwards).
    pub psram: Option<PSRAM<'static>>,
    /// DMA channel 0: the shared SPI2 of the `tdeck-ui` builds (`chip::shared_spi`).
    #[cfg(feature = "tdeck-ui")]
    pub dma_ch0: esp_hal::peripherals::DMA_CH0<'static>,
}

impl core::fmt::Debug for ChipParts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ChipParts").finish_non_exhaustive()
    }
}

/// Builds a [`ChipParts`] from the HAL's `Peripherals` `$p`, after the board module has taken its
/// pins out of it.
macro_rules! chip_parts {
    ($p:ident) => {
        $crate::chip::ChipParts {
            flash: $p.FLASH,
            rng: $p.RNG,
            adc1: $p.ADC1,
            bt: $p.BT,
            wifi: $p.WIFI,
            sha: $p.SHA,
            rsa: $p.RSA,
            usb: $p.USB_DEVICE,
            uart0: $p.UART0,
            timg0: Some($p.TIMG0),
            timg1: $p.TIMG1,
            sw_int0: Some($p.FROM_CPU_INTR0),
            sw_int1: $p.FROM_CPU_INTR1,
            sw_int2: Some($p.FROM_CPU_INTR2),
            lpwr: Some($p.LPWR),
            psram: Some($p.PSRAM),
            #[cfg(feature = "tdeck-ui")]
            dma_ch0: $p.DMA_CH0,
        }
    };
}
pub(crate) use chip_parts;

/// Drives GPIO `gpio` to `level` and holds the pad there through deep sleep. The hold lasts until
/// the next boot configures the pin (esp-hal releases a pad's hold then), so the radio comes back
/// after the wake.
///
/// For the way into deep sleep only (the power-off, and the hibernation on a low battery), after
/// the driver that owned the pin (the radio's NRESET) has stopped for good or before it has run.
///
/// # Panics
///
/// If the chip has no GPIO `gpio` (a board-description bug).
#[allow(unsafe_code)] // Takes the pin back from its stopped driver, see the SAFETY comment.
pub fn hold_pin(gpio: u8, level: Level) {
    // SAFETY: only `hold_for_sleep` calls this, with the thread executor blocked for good and deep
    // sleep as the next step. In the power-off the radio has confirmed its sleep (or the wait for
    // it ran out); in the hibernation, at boot, the radio executor has not been started. The pin's
    // old driver (the radio's) is never used again, and if the radio executor still ran, the
    // held pad would ignore it.
    let pin = unsafe { AnyPin::steal(gpio) };
    let mut out = Output::new(pin, level, OutputConfig::default());
    out.set_pad_hold(true);
}
