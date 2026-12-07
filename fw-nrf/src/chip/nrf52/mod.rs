//! The nRF52840 half of the chip layer: everything that is specific to this SoC (interrupt table,
//! MPSL peripherals, the RNG, SAADC, the MPU stack guard, USB, QSPI, the on-chip register code in
//! [`soc`]). The shared modules of [`crate::chip`] reach it only through the facade names.

use embassy_nrf::Peri;
use embassy_nrf::gpio::AnyPin;
use embassy_nrf::peripherals::{
    NVMC, PPI_CH17, PPI_CH18, PPI_CH19, PPI_CH20, PPI_CH21, PPI_CH22, PPI_CH23, PPI_CH24, PPI_CH25,
    PPI_CH26, PPI_CH27, PPI_CH28, PPI_CH29, PPI_CH30, PPI_CH31, QSPI, RNG, RTC0, SAADC, TEMP,
    TIMER0, WDT,
};

pub use ext::{ExtParts, ExtStore};
pub use wired::WiredParts;

#[cfg(feature = "rs232-bridge")]
pub mod bridge_uart;
#[cfg(feature = "env-sensors")]
pub mod env_i2c;
pub mod ext;
#[cfg(feature = "gps")]
pub mod gps;
#[allow(unsafe_code)] // Interrupt binding and the radio executor's handler.
pub mod irq;
pub mod layout;
pub mod mpsl;
#[allow(unsafe_code)] // MPU register access and stack reads.
pub mod mpu_guard;
#[cfg(feature = "qspi")]
pub mod qspi;
pub mod rng;
pub mod saadc;
pub mod soc;
#[cfg(feature = "epd")]
pub mod ssd1681;
pub mod st7735;
pub mod uicr;
#[allow(unsafe_code)]
// The `CLOCK_POWER` handler is an `unsafe fn` by embassy-nrf's `Handler` contract.
pub mod usbpower;
pub mod wired;

/// The SPIM the LoRa radio's bus runs on, as the board chose it. Every nRF52840 board uses SPIM2
/// (SPIM3 is the display's).
#[derive(Debug)]
pub enum LoraSpi {
    /// SPIM2.
    Spim2(Peri<'static, embassy_nrf::peripherals::SPI2>),
}

impl LoraSpi {
    /// Starts the SPIM on `sck`, `miso` and `mosi` with `cfg`.
    pub fn into_spim(
        self,
        sck: Peri<'static, AnyPin>,
        miso: Peri<'static, AnyPin>,
        mosi: Peri<'static, AnyPin>,
        cfg: embassy_nrf::spim::Config,
    ) -> embassy_nrf::spim::Spim<'static> {
        match self {
            Self::Spim2(p) => embassy_nrf::spim::Spim::new(p, irq::Irqs, sck, miso, mosi, cfg),
        }
    }
}
/// The flash controller (for the MPSL timeslot flash).
pub type FlashPeri = NVMC;
/// The watchdog.
pub type WdtPeri = WDT;
/// The random number generator.
pub type RngPeri = RNG;
/// The flash driver the fault console uses while MPSL is not running.
pub type RawFlash = embassy_nrf::nvmc::Nvmc<'static>;

/// The watchdog registers.
pub const WDT_REGS: embassy_nrf::pac::wdt::Wdt = embassy_nrf::pac::WDT;

/// Wraps the flash controller as the fault console's raw flash.
pub fn raw_flash(p: Peri<'static, FlashPeri>) -> RawFlash {
    embassy_nrf::nvmc::Nvmc::new(p)
}

/// Logs the chip's identity line at boot (the UICR NFC pin word).
pub fn boot_banner() {
    log::info!("UICR NFCPINS={:#010x}", uicr::nfcpins_raw());
}

/// The QSPI peripheral and its six pins (XIAO and T-Echo; the pins differ per board, so they are
/// type-erased), and the JEDEC id the part must answer with.
pub struct QspiParts {
    /// The peripheral.
    pub qspi: Peri<'static, QSPI>,
    /// SCK.
    pub sck: Peri<'static, AnyPin>,
    /// CSN.
    pub csn: Peri<'static, AnyPin>,
    /// IO0.
    pub io0: Peri<'static, AnyPin>,
    /// IO1.
    pub io1: Peri<'static, AnyPin>,
    /// IO2.
    pub io2: Peri<'static, AnyPin>,
    /// IO3.
    pub io3: Peri<'static, AnyPin>,
    /// The JEDEC ids accepted; the part is never written if it answers with another.
    pub jedec: &'static [[u8; 3]],
}

impl core::fmt::Debug for QspiParts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("QspiParts")
            .field("jedec", &self.jedec)
            .finish_non_exhaustive()
    }
}

/// The peripherals MPSL owns.
#[derive(Debug)]
pub struct MpslParts {
    /// RTC0.
    pub rtc0: Peri<'static, RTC0>,
    /// TIMER0.
    pub timer0: Peri<'static, TIMER0>,
    /// TEMP (MPSL reads the temperature).
    pub temp: Peri<'static, TEMP>,
    /// PPI channel 19.
    pub ppi_ch19: Peri<'static, PPI_CH19>,
    /// PPI channel 30.
    pub ppi_ch30: Peri<'static, PPI_CH30>,
    /// PPI channel 31.
    pub ppi_ch31: Peri<'static, PPI_CH31>,
}

/// The PPI channels the SoftDevice Controller uses.
#[derive(Debug)]
pub struct SdcParts {
    /// PPI channel 17.
    pub ppi_ch17: Peri<'static, PPI_CH17>,
    /// PPI channel 18.
    pub ppi_ch18: Peri<'static, PPI_CH18>,
    /// PPI channel 20.
    pub ppi_ch20: Peri<'static, PPI_CH20>,
    /// PPI channel 21.
    pub ppi_ch21: Peri<'static, PPI_CH21>,
    /// PPI channel 22.
    pub ppi_ch22: Peri<'static, PPI_CH22>,
    /// PPI channel 23.
    pub ppi_ch23: Peri<'static, PPI_CH23>,
    /// PPI channel 24.
    pub ppi_ch24: Peri<'static, PPI_CH24>,
    /// PPI channel 25.
    pub ppi_ch25: Peri<'static, PPI_CH25>,
    /// PPI channel 26.
    pub ppi_ch26: Peri<'static, PPI_CH26>,
    /// PPI channel 27.
    pub ppi_ch27: Peri<'static, PPI_CH27>,
    /// PPI channel 28.
    pub ppi_ch28: Peri<'static, PPI_CH28>,
    /// PPI channel 29.
    pub ppi_ch29: Peri<'static, PPI_CH29>,
}

/// Chip peripherals left over after the board took its pins (MPSL, SDC, USB, RNG, flash, SAADC,
/// WDT, QSPI).
#[derive(Debug)]
pub struct ChipParts {
    /// What MPSL owns.
    pub mpsl: MpslParts,
    /// What the SoftDevice Controller owns (companion builds).
    pub sdc: SdcParts,
    /// The flash controller, for the MPSL timeslot flash.
    pub flash: Peri<'static, FlashPeri>,
    /// The random number generator.
    pub rng: Peri<'static, RngPeri>,
    /// The watchdog.
    pub wdt: Peri<'static, WdtPeri>,
    /// The ADC (battery).
    pub saadc: Peri<'static, SAADC>,
    /// The wired link (USB).
    pub wired: WiredParts,
    /// The external flash, if the board has one.
    pub ext: Option<ExtParts>,
}

/// Builds a [`ChipParts`] from the fields of a partly moved `embassy_nrf::Peripherals`; the board
/// module has already taken its pins out of `$p`. `$ext` is the `Option<ExtParts>`, `$wired` the
/// [`WiredParts`].
macro_rules! chip_parts {
    ($p:ident, $ext:expr, $wired:expr) => {
        $crate::chip::ChipParts {
            mpsl: $crate::chip::MpslParts {
                rtc0: $p.RTC0,
                timer0: $p.TIMER0,
                temp: $p.TEMP,
                ppi_ch19: $p.PPI_CH19,
                ppi_ch30: $p.PPI_CH30,
                ppi_ch31: $p.PPI_CH31,
            },
            sdc: $crate::chip::SdcParts {
                ppi_ch17: $p.PPI_CH17,
                ppi_ch18: $p.PPI_CH18,
                ppi_ch20: $p.PPI_CH20,
                ppi_ch21: $p.PPI_CH21,
                ppi_ch22: $p.PPI_CH22,
                ppi_ch23: $p.PPI_CH23,
                ppi_ch24: $p.PPI_CH24,
                ppi_ch25: $p.PPI_CH25,
                ppi_ch26: $p.PPI_CH26,
                ppi_ch27: $p.PPI_CH27,
                ppi_ch28: $p.PPI_CH28,
                ppi_ch29: $p.PPI_CH29,
            },
            flash: $p.NVMC,
            rng: $p.RNG,
            wdt: $p.WDT,
            saadc: $p.SAADC,
            wired: $wired,
            ext: $ext,
        }
    };
}
pub(crate) use chip_parts;
