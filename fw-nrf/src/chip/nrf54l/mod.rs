//! The nRF54L15 half of the chip layer: the interrupt table and radio executor
//! on `SWI01`, the MPSL and SDC peripherals, CRACEN, SAADC, the `MSPLIM` stack guard, the UARTE20
//! wired link, and the on-chip register code in [`soc`]. The shared modules of [`crate::chip`]
//! reach it only through the facade names, which match the nRF52 half's.
//!
//! The image runs secure (`nrf54l15-app-s`): MPSL, CRACEN, RRAMC, TAMPC and the reset and power
//! registers are secure-only.

use embassy_nrf::Peri;
use embassy_nrf::gpio::AnyPin;
use embassy_nrf::peripherals::{
    CRACEN, GRTC_CH7, GRTC_CH8, GRTC_CH9, GRTC_CH10, GRTC_CH11, PPI00_CH1, PPI00_CH3, PPI10_CH0,
    PPI10_CH1, PPI10_CH2, PPI10_CH3, PPI10_CH4, PPI10_CH5, PPI10_CH6, PPI10_CH7, PPI10_CH8,
    PPI10_CH9, PPI10_CH10, PPI10_CH11, PPI20_CH1, PPIB00_CH1, PPIB00_CH2, PPIB00_CH3, PPIB10_CH1,
    PPIB10_CH2, PPIB10_CH3, PPIB11_CH0, PPIB21_CH0, RRAMC, SAADC, SERIAL00, SERIAL22, TEMP,
    TIMER10, TIMER20, WDT1,
};

pub use ext::{ExtParts, ExtStore};
pub use wired::WiredParts;

pub mod ext;
#[allow(unsafe_code)] // Interrupt binding and the radio executor's handler.
pub mod irq;
pub mod layout;
pub mod mpsl;
#[allow(unsafe_code)] // MSPLIM, SCB.CCR and stack reads.
pub mod mpu_guard;
pub mod rng;
pub mod saadc;
#[allow(unsafe_code)] // The re-reset record and three registers without a PAC name.
pub mod soc;
/// The TFT driver is chip-independent (embedded-hal); only its `Panel` type is used here, by
/// `BoardSpec::display` (always `None` on this chip: feature `display` is nRF52-only).
#[path = "../nrf52/st7735.rs"]
pub mod st7735;
pub mod wired;

/// The SPIM the LoRa radio's bus runs on, as the board chose it.
#[derive(Debug)]
pub enum LoraSpi {
    /// SPIM00 (`SERIAL00`), on the XIAO's own SPI pins (port P2).
    Spim00(Peri<'static, SERIAL00>),
    /// SPIM22 (`SERIAL22`), for a radio wired to port P1. Its core clock is 16 MHz, so 8 MHz is
    /// its fastest bus clock.
    Spim22(Peri<'static, SERIAL22>),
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
            Self::Spim00(p) => embassy_nrf::spim::Spim::new(p, irq::Irqs, sck, miso, mosi, cfg),
            Self::Spim22(p) => embassy_nrf::spim::Spim::new(p, irq::Irqs, sck, miso, mosi, cfg),
        }
    }
}
/// The RRAM controller (for the MPSL timeslot flash).
pub type FlashPeri = RRAMC;
/// The watchdog (WDT30; embassy-nrf names it `WDT1` in secure builds).
pub type WdtPeri = WDT1;
/// The random number generator.
pub type RngPeri = CRACEN;
/// The flash driver the fault console uses while MPSL is not running (16-byte lines, emulated
/// 4 KiB erase).
pub type RawFlash = embassy_nrf::rramc::Rramc<'static, embassy_nrf::rramc::Unbuffered>;

/// The watchdog registers (WDT30).
pub const WDT_REGS: embassy_nrf::pac::wdt::Wdt = embassy_nrf::pac::WDT30;

/// Wraps the RRAM controller as the fault console's raw flash.
pub fn raw_flash(p: Peri<'static, FlashPeri>) -> RawFlash {
    embassy_nrf::rramc::Rramc::new(p)
}

/// Logs the chip's identity line at boot (FICR.INFO.PART and VARIANT).
pub fn boot_banner() {
    let info = embassy_nrf::pac::FICR.info();
    log::info!(
        "FICR part={:#x} variant={:#010x}",
        info.part().read().0,
        info.variant().read().0
    );
}

/// The peripherals MPSL owns (as spike S10).
#[derive(Debug)]
pub struct MpslParts {
    /// GRTC compare channel 7.
    pub grtc_ch7: Peri<'static, GRTC_CH7>,
    /// GRTC compare channel 8.
    pub grtc_ch8: Peri<'static, GRTC_CH8>,
    /// GRTC compare channel 9.
    pub grtc_ch9: Peri<'static, GRTC_CH9>,
    /// GRTC compare channel 10.
    pub grtc_ch10: Peri<'static, GRTC_CH10>,
    /// GRTC compare channel 11.
    pub grtc_ch11: Peri<'static, GRTC_CH11>,
    /// TIMER10.
    pub timer10: Peri<'static, TIMER10>,
    /// TIMER20.
    pub timer20: Peri<'static, TIMER20>,
    /// TEMP (MPSL reads the temperature).
    pub temp: Peri<'static, TEMP>,
    /// DPPIC10 channel 0.
    pub ppi10_ch0: Peri<'static, PPI10_CH0>,
    /// DPPIC20 channel 1.
    pub ppi20_ch1: Peri<'static, PPI20_CH1>,
    /// PPIB11 channel 0.
    pub ppib11_ch0: Peri<'static, PPIB11_CH0>,
    /// PPIB21 channel 0.
    pub ppib21_ch0: Peri<'static, PPIB21_CH0>,
}

/// The PPI channels and bridges the SoftDevice Controller uses.
#[derive(Debug)]
#[allow(missing_docs)] // One field per channel, named after it.
pub struct SdcParts {
    pub ppi00_ch1: Peri<'static, PPI00_CH1>,
    pub ppi00_ch3: Peri<'static, PPI00_CH3>,
    pub ppi10_ch1: Peri<'static, PPI10_CH1>,
    pub ppi10_ch2: Peri<'static, PPI10_CH2>,
    pub ppi10_ch3: Peri<'static, PPI10_CH3>,
    pub ppi10_ch4: Peri<'static, PPI10_CH4>,
    pub ppi10_ch5: Peri<'static, PPI10_CH5>,
    pub ppi10_ch6: Peri<'static, PPI10_CH6>,
    pub ppi10_ch7: Peri<'static, PPI10_CH7>,
    pub ppi10_ch8: Peri<'static, PPI10_CH8>,
    pub ppi10_ch9: Peri<'static, PPI10_CH9>,
    pub ppi10_ch10: Peri<'static, PPI10_CH10>,
    pub ppi10_ch11: Peri<'static, PPI10_CH11>,
    pub ppib00_ch1: Peri<'static, PPIB00_CH1>,
    pub ppib00_ch2: Peri<'static, PPIB00_CH2>,
    pub ppib00_ch3: Peri<'static, PPIB00_CH3>,
    pub ppib10_ch1: Peri<'static, PPIB10_CH1>,
    pub ppib10_ch2: Peri<'static, PPIB10_CH2>,
    pub ppib10_ch3: Peri<'static, PPIB10_CH3>,
}

/// Chip peripherals left over after the board took its pins (MPSL, SDC, UARTE20, CRACEN, RRAMC,
/// SAADC, WDT30).
#[derive(Debug)]
pub struct ChipParts {
    /// What MPSL owns.
    pub mpsl: MpslParts,
    /// What the SoftDevice Controller owns (companion builds).
    pub sdc: SdcParts,
    /// The RRAM controller, for the MPSL timeslot flash.
    pub flash: Peri<'static, FlashPeri>,
    /// CRACEN.
    pub rng: Peri<'static, RngPeri>,
    /// The watchdog.
    pub wdt: Peri<'static, WdtPeri>,
    /// The ADC (battery).
    pub saadc: Peri<'static, SAADC>,
    /// The wired link (UARTE20).
    pub wired: WiredParts,
    /// The external flash: never on this chip.
    pub ext: Option<ExtParts>,
}

/// Builds a [`ChipParts`] from the fields of a partly moved `embassy_nrf::Peripherals`; the board
/// module has already taken its pins out of `$p`. `$ext` is the `Option<ExtParts>` (always
/// `None`), `$wired` the [`WiredParts`].
macro_rules! chip_parts {
    ($p:ident, $ext:expr, $wired:expr) => {
        $crate::chip::ChipParts {
            mpsl: $crate::chip::MpslParts {
                grtc_ch7: $p.GRTC_CH7,
                grtc_ch8: $p.GRTC_CH8,
                grtc_ch9: $p.GRTC_CH9,
                grtc_ch10: $p.GRTC_CH10,
                grtc_ch11: $p.GRTC_CH11,
                timer10: $p.TIMER10,
                timer20: $p.TIMER20,
                temp: $p.TEMP,
                ppi10_ch0: $p.PPI10_CH0,
                ppi20_ch1: $p.PPI20_CH1,
                ppib11_ch0: $p.PPIB11_CH0,
                ppib21_ch0: $p.PPIB21_CH0,
            },
            sdc: $crate::chip::SdcParts {
                ppi00_ch1: $p.PPI00_CH1,
                ppi00_ch3: $p.PPI00_CH3,
                ppi10_ch1: $p.PPI10_CH1,
                ppi10_ch2: $p.PPI10_CH2,
                ppi10_ch3: $p.PPI10_CH3,
                ppi10_ch4: $p.PPI10_CH4,
                ppi10_ch5: $p.PPI10_CH5,
                ppi10_ch6: $p.PPI10_CH6,
                ppi10_ch7: $p.PPI10_CH7,
                ppi10_ch8: $p.PPI10_CH8,
                ppi10_ch9: $p.PPI10_CH9,
                ppi10_ch10: $p.PPI10_CH10,
                ppi10_ch11: $p.PPI10_CH11,
                ppib00_ch1: $p.PPIB00_CH1,
                ppib00_ch2: $p.PPIB00_CH2,
                ppib00_ch3: $p.PPIB00_CH3,
                ppib10_ch1: $p.PPIB10_CH1,
                ppib10_ch2: $p.PPIB10_CH2,
                ppib10_ch3: $p.PPIB10_CH3,
            },
            flash: $p.RRAMC,
            rng: $p.CRACEN,
            wdt: $p.WDT1,
            saadc: $p.SAADC,
            wired: $wired,
            ext: $ext,
        }
    };
}
pub(crate) use chip_parts;
