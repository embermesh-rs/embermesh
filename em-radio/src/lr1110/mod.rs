//! Semtech LR1110 driver (sub-GHz LoRa only; the GNSS and Wi-Fi scanners are not used).
//!
//! This is the public surface of the driver; the command layer is not written yet, so every
//! method that needs the chip stops at `todo!()`. The constants, the plain data types and
//! [`cad_det_peak`]'s signature are final.
//!
//! The board wires the IRQ to chip DIO9. The RF switch is driven from the chip DIO5..DIO8
//! ([`RfSwitchConfig`]); MCU-driven RX/TX enable lines are not supported.

use core::ops::RangeInclusive;

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;

use crate::chip::LoRaChip;
use crate::types::{
    CadParams, ChipCaps, ChipInfo, Irq, LoraChipKind, LoraHwCaps, ModemConfig, RxMeta,
};

/// Bound on any single BUSY wait, as ZephCore's HAL: covers the post-reset
/// firmware boot. BUSY stuck high fails the operation with
/// [`Error::BusyTimeout`].
pub const BUSY_TIMEOUT_MS: u32 = 3000;

/// NRESET low time, in microseconds.
pub const RESET_PULSE_US: u32 = 1000;

/// Wait after the NRESET release before the first command, in milliseconds.
pub const BOOT_WAIT_MS: u32 = 300;

/// Oldest firmware that accepts the LoRa sync-word command.
pub const MIN_FW_SYNC_WORD: u16 = 0x0303;

/// Oldest firmware that accepts the DIO drive-strength command.
pub const MIN_FW_DRIVE_DIO: u16 = 0x0306;

/// The `type` byte of GetVersion on an LR1110.
pub const TYPE_LR1110: u8 = 0x01;

/// Lowest CAD detection peak the driver uses.
pub const CAD_PEAK_MIN: u8 = 40;

/// Highest CAD detection peak the driver uses.
pub const CAD_PEAK_MAX: u8 = 100;

/// CAD detection minimum (`cadDetMin`) the driver programs.
pub const DEFAULT_CAD_DET_MIN: u8 = 10;

/// Supported LoRa bandwidths: Hz and the chip's register code.
pub const BANDWIDTHS: [(u32, u8); 9] = [
    (10_417, 0x08),
    (15_625, 0x01),
    (20_833, 0x09),
    (31_250, 0x02),
    (41_667, 0x0A),
    (62_500, 0x03),
    (125_000, 0x04),
    (250_000, 0x05),
    (500_000, 0x06),
];

/// Carrier frequencies the sub-GHz front end accepts, in Hz.
pub const FREQ_RANGE_HZ: RangeInclusive<u32> = 150_000_000..=960_000_000;

/// Which parameter was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// Outside [`FREQ_RANGE_HZ`].
    Frequency,
    /// Not one of [`BANDWIDTHS`].
    Bandwidth,
    /// Not 5..=12.
    SpreadingFactor,
    /// Not 5..=8.
    CodingRate,
    /// Outside the PA range or above the board's maximum.
    TxPower,
    /// Zero.
    Preamble,
    /// CAD symbol count not 1, 2, 4, 8 or 16.
    CadSymbols,
    /// The board declares MCU-driven RX/TX enable lines, which this driver
    /// does not drive.
    RxTxEnablePins,
}

/// LR1110 driver error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<S> {
    /// SPI bus error.
    Spi(S),
    /// A GPIO operation failed.
    Pin,
    /// BUSY did not drop within [`BUSY_TIMEOUT_MS`].
    BusyTimeout,
    /// No LR1110 answered GetVersion: what came back instead.
    NotFound {
        /// Stat1 of the answer.
        stat1: u8,
        /// The version bytes (hardware, type, firmware).
        version: [u8; 4],
    },
    /// The chip runs its bootloader, not the application firmware.
    Bootloader {
        /// The version bytes.
        version: [u8; 4],
    },
    /// The board declares a different chip.
    WrongChip(LoraChipKind),
    /// Operation needs a successful [`probe`](LoRaChip::probe) first.
    NotProbed,
    /// Operation needs [`init`](LoRaChip::init) first.
    NotInitialized,
    /// Operation needs [`configure`](LoRaChip::configure) first.
    NotConfigured,
    /// A parameter is out of range.
    InvalidConfig(ConfigError),
    /// TX payload empty or over 255 bytes.
    InvalidLength(usize),
    /// CAD_DONE did not arrive in time.
    CadTimeout,
    /// [`read_rx`](LoRaChip::read_rx) without a preceding RX_DONE.
    NoFrame,
    /// Payload CRC error.
    Crc,
    /// LoRa header error.
    Header,
    /// Header says the payload has no CRC; MeshCore always sends one.
    HeaderWithoutCrc,
    /// RX_DONE with a length outside 1..=255.
    InvalidFrameLength(u8),
}

/// Which chip DIOs drive the board's RF switch, and when.
///
/// Bit `i` of every mask is DIO(5 + i), DIO5..=DIO8. A DIO in `enable` is
/// driven high in each mode whose mask has its bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RfSwitchConfig {
    /// DIOs used as RF-switch lines.
    pub enable: u8,
    /// High in standby.
    pub standby: u8,
    /// High in RX.
    pub rx: u8,
    /// High in TX with the low-power PA.
    pub tx: u8,
    /// High in TX with the high-power PA.
    pub tx_hp: u8,
    /// High in TX with the high-frequency PA.
    pub tx_hf: u8,
    /// High while the GNSS scanner runs.
    pub gnss: u8,
    /// High while the Wi-Fi scanner runs.
    pub wifi: u8,
}

/// LR1110 board wiring beyond [`LoraHwCaps`]. The IRQ is always on DIO9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lr1110Config {
    /// RF-switch DIOs.
    pub rf_switch: RfSwitchConfig,
    /// Start with RX boost on.
    pub rx_boosted: bool,
    /// High-power PA duty cycle (`paDutyCycle`).
    pub pa_duty_cycle: u8,
    /// High-power PA size (`hpMax`).
    pub pa_hp_sel: u8,
}

/// GPIOs wired to the radio.
#[derive(Debug)]
pub struct Lr1110Pins<BUSY, IRQ, RST> {
    /// BUSY input.
    pub busy: BUSY,
    /// IRQ input (chip DIO9).
    pub irq: IRQ,
    /// NRESET output (high = run).
    pub reset: RST,
}

/// What GetVersion reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lr1110Version {
    /// Hardware version.
    pub hw: u8,
    /// Use case (`type`) byte.
    pub use_case: u8,
    /// Firmware version, major then minor.
    pub fw: u16,
}

/// LR1110 driver. See the module docs.
#[derive(Debug)]
pub struct Lr1110<SPI, BUSY, IRQ, RST, D> {
    spi: SPI,
    busy: BUSY,
    irq: IRQ,
    reset: RST,
    delay: D,
    board: Lr1110Config,
    version: Option<Lr1110Version>,
    last_errors: u16,
}

/// CAD detection peak for a spreading factor, bandwidth and symbol count (port of ZephCore's
/// `lr11xx_cad_detect_peak`).
pub fn cad_det_peak(sf: u8, bw_hz: u32, symbols: u8) -> u8 {
    let _ = (sf, bw_hz, symbols);
    todo!("LR1110 CAD peak table")
}

impl<SPI, BUSY, IRQ, RST, D> Lr1110<SPI, BUSY, IRQ, RST, D>
where
    SPI: SpiDevice,
    BUSY: Wait,
    IRQ: Wait,
    RST: OutputPin,
    D: DelayNs,
{
    /// A driver for the LR1110 on `spi`. Touches nothing until
    /// [`probe`](LoRaChip::probe).
    pub fn new(spi: SPI, pins: Lr1110Pins<BUSY, IRQ, RST>, delay: D, board: Lr1110Config) -> Self {
        Self {
            spi,
            busy: pins.busy,
            irq: pins.irq,
            reset: pins.reset,
            delay,
            board,
            version: None,
            last_errors: 0,
        }
    }

    /// The version the last successful probe read.
    pub fn version(&self) -> Option<Lr1110Version> {
        self.version
    }

    /// The error word the last [`errors`](Self::errors) call read.
    pub fn last_errors(&self) -> u16 {
        self.last_errors
    }

    /// Reads and clears the chip's error word (GetErrors, ClearErrors).
    pub async fn errors(&mut self) -> Result<u16, Error<SPI::Error>> {
        let _ = (&mut self.spi, &mut self.busy, &mut self.delay, self.board);
        todo!("LR1110 GetErrors")
    }

    /// Give the bus and pins back.
    pub fn release(self) -> (SPI, Lr1110Pins<BUSY, IRQ, RST>, D) {
        (
            self.spi,
            Lr1110Pins {
                busy: self.busy,
                irq: self.irq,
                reset: self.reset,
            },
            self.delay,
        )
    }
}

impl<SPI, BUSY, IRQ, RST, D> LoRaChip for Lr1110<SPI, BUSY, IRQ, RST, D>
where
    SPI: SpiDevice,
    BUSY: Wait,
    IRQ: Wait,
    RST: OutputPin,
    D: DelayNs,
{
    type Error = Error<SPI::Error>;

    async fn probe(&mut self) -> Result<ChipInfo, Self::Error> {
        todo!("LR1110 probe")
    }

    async fn init(&mut self, _hw: &LoraHwCaps) -> Result<(), Self::Error> {
        todo!("LR1110 init")
    }

    async fn configure(&mut self, _cfg: &ModemConfig) -> Result<(), Self::Error> {
        todo!("LR1110 configure")
    }

    async fn start_rx_continuous(&mut self) -> Result<(), Self::Error> {
        todo!("LR1110 start_rx_continuous")
    }

    async fn wait_dio1(&mut self) -> Result<(), Self::Error> {
        todo!("LR1110 wait_dio1")
    }

    async fn take_irq(&mut self) -> Result<Irq, Self::Error> {
        todo!("LR1110 take_irq")
    }

    async fn irq_status(&mut self) -> Result<Irq, Self::Error> {
        todo!("LR1110 irq_status")
    }

    async fn clear_irq(&mut self, _irq: Irq) -> Result<(), Self::Error> {
        todo!("LR1110 clear_irq")
    }

    async fn read_rx(&mut self, _buf: &mut [u8; 255]) -> Result<RxMeta, Self::Error> {
        todo!("LR1110 read_rx")
    }

    async fn cad(&mut self, _p: &CadParams) -> Result<bool, Self::Error> {
        todo!("LR1110 cad")
    }

    async fn start_tx(&mut self, _data: &[u8]) -> Result<(), Self::Error> {
        todo!("LR1110 start_tx")
    }

    async fn standby(&mut self) -> Result<(), Self::Error> {
        todo!("LR1110 standby")
    }

    async fn rssi_inst(&mut self) -> Result<i16, Self::Error> {
        todo!("LR1110 rssi_inst")
    }

    fn caps(&self) -> ChipCaps {
        ChipCaps {
            cad_peak_min: CAD_PEAK_MIN,
            cad_peak_max: CAD_PEAK_MAX,
            ..ChipCaps::default()
        }
    }
}
