//! Semtech LR1110 driver (sub-GHz LoRa only; the GNSS and Wi-Fi scanners are not used).
//!
//! Command bytes are Semtech's lr11xx_driver (SWDR001); behaviour follows
//! ZephCore's Zephyr driver (`drivers/lora/lr11xx/lr11xx_lora.c`) and its HAL
//! (`lr11xx_hal_zephyr.c`): reads as two NSS windows with a BUSY wait between
//! them and a retry while the answer is not CMD_DATA, GetStatus as a bare
//! six-byte read, ClearIrq always with the full mask (a partial mask raises
//! CMD_ERROR on every LR1110 firmware), the "high ACP" register write before
//! every SetRx, SetTx and SetCad, the full modem programme on every RX and TX
//! entry, true continuous RX checked with GetStatus after entry, RX boost
//! applied only once the frequency is set, and the RX-buffer errata (a header
//! error drifts the buffer start until a standby; the buffer is cleared after
//! every frame).
//!
//! Every byte the host clocks while reading is 0x00: the driver reads with
//! `TransferInPlace` over zeroed buffers, never `Read`, whose MOSI value is
//! implementation-defined.
//!
//! The board wires the IRQ to chip DIO9. The RF switch is driven from the chip DIO5..DIO8
//! ([`RfSwitchConfig`]); MCU-driven RX/TX enable lines are not supported.

mod regs;
mod tables;
#[cfg(test)]
mod tests;

use core::ops::RangeInclusive;

use embassy_futures::select::{Either, select};
use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{Operation, SpiDevice};

use crate::chip::LoRaChip;
use crate::timing::cad_timeout_ms;
use crate::types::{
    CadParams, CadProbe, ChipCaps, ChipHealth, ChipInfo, Irq, LoraChipKind, LoraHwCaps,
    ModemConfig, RxMeta,
};
use regs::*;

/// Bound on any single BUSY wait, as ZephCore's HAL: covers the post-reset
/// firmware boot. BUSY stuck high fails the operation with
/// [`Error::BusyTimeout`].
pub const BUSY_TIMEOUT_MS: u32 = 3000;

/// NRESET low time, in microseconds: 10 ms, as ZephCore's `lr11xx_hal_reset`
/// and RadioLib (the datasheet minimum is 100 µs).
pub const RESET_PULSE_US: u32 = 10_000;

/// Wait after the NRESET release before the first command, in milliseconds
/// (firmware boot is up to 273 ms).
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

/// Lowest TX power of the high-power PA, dBm.
const MIN_POWER_DBM: i8 = -9;
/// Highest TX power of the high-power PA, dBm.
const MAX_POWER_DBM: i8 = 22;

/// NSS low time that wakes the chip from sleep, and the wait after SetSleep
/// (sleep entry takes up to 500 µs).
const SLEEP_WAKE_US: u32 = 1000;

/// Wait in warm sleep before the wake in [`LoRaChip::recalibrate`].
const RECAL_SLEEP_US: u32 = 500;

/// Settle after the recalibration, before the chip is handed back: a command
/// into a still-calibrating chip can be dropped.
const RECAL_SETTLE_MS: u32 = 10;

/// Attempts at a two-window read before the answer is taken as it is.
const READ_ATTEMPTS: usize = 3;

/// Reset-and-identify cycles in [`probe`](LoRaChip::probe), as ZephCore
/// `lr11xx_hw_init`.
const PROBE_ATTEMPTS: usize = 3;

/// Wait between probe cycles, in milliseconds.
const PROBE_RETRY_MS: u32 = 10;

/// Image calibration margin around the carrier at configure time, MHz.
const IMAGE_CAL_MARGIN_MHZ: u32 = 2;

/// Image calibration margin in [`LoRaChip::recalibrate`], MHz.
const RECAL_IMAGE_MARGIN_MHZ: u32 = 4;

/// The chip's RX buffer, bytes.
const RX_BUFFER_LEN: usize = 256;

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
    /// A GetStatus read came back all ones (stat1 0xFF, IRQ word
    /// 0xFFFFFFFF): MISO floating high, not a chip. Never acted on. Also when no chip answered
    /// behind a change of the RX boost.
    BusFault,
    /// SetRx was issued twice and the chip still reports it is not in RX.
    NotReceiving,
    /// The chip was reset since [`init`](LoRaChip::init): its settings are gone.
    SettingsLost,
    /// A read command's answer was not CMD_DATA (stat1 of the answer): the
    /// window carried the status stream, not the data. Never decoded.
    BadResponse {
        /// Stat1 of the answer.
        stat1: u8,
    },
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

/// What the driver believes the chip is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Not probed, or asleep.
    Unknown,
    /// Standby RC (also the RX/TX/CAD fallback).
    Standby,
    /// Receiving.
    Rx,
    /// Transmitting.
    Tx,
    /// CAD running.
    Cad,
}

/// GetStatus, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Status {
    /// Stat2 byte.
    stat2: u8,
    /// Raw IRQ word.
    irq: u32,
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
    hw: Option<LoraHwCaps>,
    cfg: Option<ModemConfig>,
    mode: Mode,
    sleeping: bool,
    /// RX boost the layer above asked for.
    boost_wanted: bool,
    /// RX boost as last written to the chip (off after a reset); `None` if it may not have heard it.
    boost_chip: Option<bool>,
    /// The IRQs the last `take_irq` reported, for `read_rx`.
    last_irq: Irq,
    /// The raw IRQ word the last `take_irq` read, before filtering.
    last_raw: u32,
    /// This chip did not clear the cause of its last reset at `init`: it says nothing until the next.
    cause_stuck: bool,
}

type Res<T, S> = Result<T, Error<S>>;

/// CAD detection peak for a spreading factor, bandwidth and symbol count (port of ZephCore's
/// `lr11xx_cad_detect_peak`): Semtech's per-bandwidth table for 125 kHz and up, ZephCore's
/// measured row below, one count off for 4..=7 symbols and two for 8 or more. An SF outside
/// 5..=12 reads as SF9.
pub fn cad_det_peak(sf: u8, bw_hz: u32, symbols: u8) -> u8 {
    tables::cad_det_peak(sf, bw_hz, symbols)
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
            hw: None,
            cfg: None,
            mode: Mode::Unknown,
            sleeping: false,
            boost_wanted: board.rx_boosted,
            boost_chip: None,
            last_irq: Irq::empty(),
            last_raw: 0,
            cause_stuck: false,
        }
    }

    /// The version the last successful probe read.
    pub fn version(&self) -> Option<Lr1110Version> {
        self.version
    }

    /// The error word last read from the chip: by [`errors`](Self::errors), at the end of
    /// [`init`](LoRaChip::init) (the errors init itself raised), or when an IRQ reported ERROR.
    pub fn last_errors(&self) -> u16 {
        self.last_errors
    }

    /// Reads and clears the chip's error word (GetErrors, ClearErrors).
    pub async fn errors(&mut self) -> Result<u16, Error<SPI::Error>> {
        self.ensure_probed()?;
        let e = self.get_errors().await?;
        self.clear_errors().await?;
        self.last_errors = e;
        Ok(e)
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

    // --- preconditions -------------------------------------------------

    fn ensure_probed(&self) -> Res<Lr1110Version, SPI::Error> {
        self.version.ok_or(Error::NotProbed)
    }

    fn ensure_init(&self) -> Res<LoraHwCaps, SPI::Error> {
        self.ensure_probed()?;
        self.hw.ok_or(Error::NotInitialized)
    }

    fn ensure_configured(&self) -> Res<(LoraHwCaps, ModemConfig), SPI::Error> {
        let hw = self.ensure_init()?;
        let cfg = self.cfg.ok_or(Error::NotConfigured)?;
        Ok((hw, cfg))
    }

    // --- bus primitives --------------------------------------------------

    async fn wait_busy(&mut self) -> Res<(), SPI::Error> {
        match select(
            self.busy.wait_for_low(),
            self.delay.delay_ms(BUSY_TIMEOUT_MS),
        )
        .await
        {
            Either::First(r) => r.map_err(|_| Error::Pin),
            Either::Second(()) => Err(Error::BusyTimeout),
        }
    }

    /// Wake a sleeping chip with a clockless NSS pulse, then wait for BUSY.
    async fn ready(&mut self) -> Res<(), SPI::Error> {
        if self.sleeping {
            self.spi
                .transaction(&mut [Operation::DelayNs(SLEEP_WAKE_US * 1000)])
                .await
                .map_err(Error::Spi)?;
            self.sleeping = false;
        }
        self.wait_busy().await
    }

    /// One command in one NSS window: opcode, then `args`.
    async fn command(&mut self, op: u16, args: &[u8]) -> Res<(), SPI::Error> {
        self.ready().await?;
        self.spi
            .transaction(&mut [Operation::Write(&op.to_be_bytes()), Operation::Write(args)])
            .await
            .map_err(Error::Spi)
    }

    /// Command in one NSS window; after BUSY, the answer in a second: one
    /// stat1 byte, then `out`. Re-issued while stat1 does not report CMD_DATA
    /// (BUSY sampled before it rose, so the window carried the status stream),
    /// then taken as it is. Returns the last stat1.
    async fn read(&mut self, op: u16, args: &[u8], out: &mut [u8]) -> Res<u8, SPI::Error> {
        let mut stat1 = [0u8; 1];
        for _ in 0..READ_ATTEMPTS {
            self.command(op, args).await?;
            self.wait_busy().await?;
            stat1 = [0];
            out.fill(0);
            self.spi
                .transaction(&mut [
                    Operation::TransferInPlace(&mut stat1),
                    Operation::TransferInPlace(out),
                ])
                .await
                .map_err(Error::Spi)?;
            if tables::cmd_status(stat1[0]) == CMD_STATUS_DATA {
                break;
            }
        }
        Ok(stat1[0])
    }

    /// GetStatus: a bare six-byte read (stat1, stat2, IRQ word), no opcode
    /// (`lr11xx_system_get_status`).
    async fn get_status(&mut self) -> Res<Status, SPI::Error> {
        self.ready().await?;
        let mut b = [0u8; 6];
        self.spi
            .transaction(&mut [Operation::TransferInPlace(&mut b)])
            .await
            .map_err(Error::Spi)?;
        let irq = u32::from_be_bytes([b[2], b[3], b[4], b[5]]);
        // A floating MISO would read as every IRQ at once (a spurious
        // TX_DONE, RX_DONE, ...): a bus fault, not a status.
        if b[0] == 0xFF && irq == u32::MAX {
            return Err(Error::BusFault);
        }
        Ok(Status { stat2: b[1], irq })
    }

    /// Whether a stat2 byte says that the chip was reset since `init`.
    fn was_reset(&self, stat2: u8) -> bool {
        !self.cause_stuck && tables::was_reset(stat2)
    }

    /// Clears the cause of the last reset, so that the next one shows. Known from Semtech's driver
    /// only. On a chip where it does not work (tried twice) the cause is ignored: the node would
    /// restart its radio for ever.
    async fn clear_reset_cause(&mut self) -> Res<(), SPI::Error> {
        let known = core::mem::take(&mut self.cause_stuck);
        for _ in 0..2 {
            self.command(GET_STATUS, &[]).await?;
            match self.verify_not_reset().await {
                Err(Error::SettingsLost) => {}
                told => return told,
            }
        }
        self.cause_stuck = true;
        if !known {
            log::warn!("radio chip: the cause of its last reset does not clear, ignored");
        }
        Ok(())
    }

    /// An error if the chip was reset since `init`. For right before it goes on air or listens to
    /// the channel. One bad answer can be a glitch: it is asked again.
    async fn verify_not_reset(&mut self) -> Res<(), SPI::Error> {
        let mut told = Error::SettingsLost;
        for _ in 0..2 {
            told = match self.get_status().await {
                Ok(st) if !self.was_reset(st.stat2) => return Ok(()),
                Ok(_) => Error::SettingsLost,
                Err(Error::BusFault) => Error::BusFault,
                Err(e) => return Err(e),
            };
        }
        Err(told)
    }

    async fn get_errors(&mut self) -> Res<u16, SPI::Error> {
        let mut b = [0u8; 2];
        let stat1 = self.read(GET_ERRORS, &[], &mut b).await?;
        if tables::cmd_status(stat1) != CMD_STATUS_DATA {
            return Err(Error::BadResponse { stat1 });
        }
        Ok(u16::from_be_bytes(b))
    }

    async fn clear_errors(&mut self) -> Res<(), SPI::Error> {
        self.command(CLEAR_ERRORS, &[]).await
    }

    async fn clear_irq_raw(&mut self, raw: u32) -> Res<(), SPI::Error> {
        self.command(CLEAR_IRQ, &raw.to_be_bytes()).await
    }

    async fn standby_rc(&mut self) -> Res<(), SPI::Error> {
        self.command(SET_STANDBY, &[STANDBY_RC]).await?;
        self.mode = Mode::Standby;
        Ok(())
    }

    /// SetSleep. The chip does not drive BUSY low in sleep: no BUSY wait, the
    /// next command wakes it with an NSS pulse first. An error if the chip was reset since `init`:
    /// it says so while it takes the command, and the wake overwrites the cause.
    async fn set_sleep(&mut self, warm: bool) -> Res<(), SPI::Error> {
        self.ready().await?;
        let [op_hi, op_lo] = SET_SLEEP.to_be_bytes();
        let [a, b, c, d, e] = tables::sleep_args(warm);
        // Stat1 and stat2 come out behind it.
        let mut w = [op_hi, op_lo, a, b, c, d, e];
        self.spi
            .transaction(&mut [Operation::TransferInPlace(&mut w)])
            .await
            .map_err(Error::Spi)?;
        self.sleeping = true;
        self.mode = Mode::Unknown;
        self.delay.delay_us(SLEEP_WAKE_US).await;
        if self.was_reset(w[1]) {
            return Err(Error::SettingsLost);
        }
        Ok(())
    }

    /// The high-ACP errata write: clear bit 30 of register 0x00F30054.
    async fn high_acp_workaround(&mut self) -> Res<(), SPI::Error> {
        self.command(WRITE_REGMEM32_MASK, &tables::high_acp_args())
            .await
    }

    /// SetRx with the errata write before it, as Semtech's
    /// `lr11xx_radio_set_rx_with_timeout_in_rtc_step`.
    async fn set_rx(&mut self, steps: u32) -> Res<(), SPI::Error> {
        self.high_acp_workaround().await?;
        self.command(SET_RX, &tables::be24(steps)).await?;
        self.mode = Mode::Rx;
        Ok(())
    }

    async fn set_packet_params(&mut self, preamble: u16, len: u8) -> Res<(), SPI::Error> {
        self.command(SET_PACKET_PARAMS, &tables::packet_args(preamble, len))
            .await
    }

    /// Taken for set only if a chip answers right after it.
    async fn set_rx_boosted_raw(&mut self, on: bool) -> Res<(), SPI::Error> {
        self.boost_chip = None;
        self.command(SET_RX_BOOSTED, &[u8::from(on)]).await?;
        if let Ok(st) = self.get_status().await
            && (CHIP_MODE_STBY_RC..=CHIP_MODE_TX).contains(&tables::chip_mode(st.stat2))
        {
            self.boost_chip = Some(on);
        }
        Ok(())
    }

    /// NRESET pulse, firmware boot wait, BUSY.
    async fn reset_pulse(&mut self) -> Res<(), SPI::Error> {
        self.mode = Mode::Unknown;
        self.reset.set_low().map_err(|_| Error::Pin)?;
        self.delay.delay_us(RESET_PULSE_US).await;
        self.reset.set_high().map_err(|_| Error::Pin)?;
        self.sleeping = false;
        self.delay.delay_ms(BOOT_WAIT_MS).await;
        self.wait_busy().await
    }

    // --- chip operations -------------------------------------------------

    /// Reset, then GetVersion twice (the second answer is kept: the first
    /// after a reset may be stale) and GetStatus for the from-flash bit. Reads
    /// only.
    async fn identify(&mut self) -> Res<Lr1110Version, SPI::Error> {
        self.reset_pulse().await?;
        let mut version = [0u8; 4];
        self.read(GET_VERSION, &[], &mut version).await?;
        let stat1 = self.read(GET_VERSION, &[], &mut version).await?;
        if tables::cmd_status(stat1) != CMD_STATUS_DATA {
            return Err(Error::NotFound { stat1, version });
        }
        let status = self.get_status().await?;
        if version[1] == TYPE_BOOTLOADER || !tables::runs_from_flash(status.stat2) {
            return Err(Error::Bootloader { version });
        }
        if version[1] != TYPE_LR1110 {
            return Err(Error::NotFound { stat1, version });
        }
        self.mode = Mode::Standby;
        Ok(Lr1110Version {
            hw: version[0],
            use_case: version[1],
            fw: u16::from_be_bytes([version[2], version[3]]),
        })
    }

    /// The chip setup after a reset (ZephCore `lr11xx_hw_init` without its
    /// reset): errors latched at reset cleared, TCXO, regulator, RF switch,
    /// DIO drive in sleep where the firmware has it, full calibration, STDBY_RC
    /// fallback, LoRa, init errors read and cleared, IRQs cleared. RX boost is
    /// not written here: SetRxBoosted before a frequency raises CMD_ERROR.
    async fn init_chip(&mut self, hw: &LoraHwCaps) -> Res<(), SPI::Error> {
        let fw = self.ensure_probed()?.fw;
        // First, so that a reset during the rest of `init` shows as well.
        self.clear_reset_cause().await?;
        // A TCXO board latches HF_XOSC_START at reset, before it knows of the
        // TCXO; cleared so the check below sees only this init's errors.
        self.get_errors().await?;
        self.clear_errors().await?;
        if let Some(t) = hw.tcxo {
            self.command(SET_TCXO_MODE, &tables::tcxo_args(t.mv, t.startup_us))
                .await?;
        }
        let reg = if hw.regulator_dcdc {
            REG_MODE_DCDC
        } else {
            REG_MODE_LDO
        };
        self.command(SET_REG_MODE, &[reg]).await?;
        self.command(
            SET_DIO_AS_RF_SWITCH,
            &tables::rf_switch_args(&self.board.rf_switch),
        )
        .await?;
        if fw >= MIN_FW_DRIVE_DIO {
            self.command(DRIVE_DIO_IN_SLEEP_MODE, &[0x01]).await?;
        }
        self.command(CALIBRATE, &[CALIBRATE_ALL]).await?;
        self.command(SET_RX_TX_FALLBACK_MODE, &[FALLBACK_STDBY_RC])
            .await?;
        self.command(SET_PACKET_TYPE, &[PACKET_TYPE_LORA]).await?;
        self.last_errors = self.get_errors().await?;
        self.clear_errors().await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.boost_chip = Some(false);
        self.mode = Mode::Standby;
        self.last_irq = Irq::empty();
        self.last_raw = 0;
        Ok(())
    }

    /// The modem programme ZephCore issues on every RX and TX entry
    /// (`lr11xx_apply_modem_config`); payload length 255. With `tx`, the PA
    /// before the power (the power is read against the selected PA).
    async fn apply_modem(&mut self, cfg: &ModemConfig, tx: bool) -> Res<(), SPI::Error> {
        let bw = tables::bw_code(cfg.bw_hz).ok_or(Error::InvalidConfig(ConfigError::Bandwidth))?;
        self.command(SET_RF_FREQUENCY, &cfg.freq_hz.to_be_bytes())
            .await?;
        self.command(SET_MODULATION_PARAMS, &tables::modulation_args(cfg, bw))
            .await?;
        self.set_packet_params(cfg.preamble_len, 0xFF).await?;
        self.command(SET_LORA_SYNC_WORD, &[cfg.sync_word]).await?;
        if tx {
            let pa = tables::pa_config_args(self.board.pa_duty_cycle, self.board.pa_hp_sel);
            self.command(SET_PA_CONFIG, &pa).await?;
            self.command(SET_TX_PARAMS, &tables::tx_params_args(cfg.tx_power_dbm))
                .await?;
        }
        let [a, b, c, d] = DIO_IRQ_MASK.to_be_bytes();
        self.command(SET_DIO_IRQ_PARAMS, &[a, b, c, d, 0, 0, 0, 0])
            .await
    }

    /// Whether the chip says that it receives. An error if it was reset since `init`.
    async fn receives(&mut self) -> Res<bool, SPI::Error> {
        let stat2 = self.get_status().await?.stat2;
        if self.was_reset(stat2) {
            self.verify_not_reset().await?;
        }
        Ok(tables::chip_mode(stat2) == CHIP_MODE_RX)
    }

    /// Continuous RX from a configured chip (ZephCore `lr11xx_rx_start`):
    /// clear IRQs, SetRx 0xFFFFFF, then GetStatus; a chip not in RX gets one
    /// full re-entry (standby, modem programme, clear, SetRx).
    async fn restart_rx(&mut self, cfg: &ModemConfig) -> Res<(), SPI::Error> {
        self.clear_irq_raw(IRQ_ALL).await?;
        self.set_rx(RX_CONTINUOUS).await?;
        if !self.receives().await? {
            self.standby_rc().await?;
            self.apply_modem(cfg, false).await?;
            self.clear_irq_raw(IRQ_ALL).await?;
            self.set_rx(RX_CONTINUOUS).await?;
            if !self.receives().await? {
                // Not receiving: do not leave the driver claiming RX.
                self.mode = Mode::Unknown;
                return Err(Error::NotReceiving);
            }
        }
        Ok(())
    }

    /// After a frame or a reception error (ZephCore `lr11xx_rx_read` tail):
    /// a standby when the raw IRQ had a header error (it drifts the buffer
    /// start until one), the RX buffer cleared (its base shifts per frame
    /// otherwise), back to RX.
    async fn after_frame(&mut self, cfg: &ModemConfig) -> Res<(), SPI::Error> {
        if self.last_raw & IRQ_HEADER_ERROR != 0 {
            self.standby_rc().await?;
        }
        self.command(CLEAR_RX_BUFFER, &[]).await?;
        self.restart_rx(cfg).await
    }

    /// Reads the frame behind the last RX_DONE. Lengths and offsets from the
    /// chip are bounds-checked: the length must be 1..=255 and the frame must
    /// lie inside the 256-byte RX buffer, else [`Error::InvalidFrameLength`].
    async fn read_frame(&mut self, buf: &mut [u8; 255], irq: Irq) -> Res<RxMeta, SPI::Error> {
        if irq.contains(Irq::CRC_ERR) {
            return Err(Error::Crc);
        }
        if irq.contains(Irq::HEADER_ERR) {
            return Err(Error::Header);
        }
        let mut info = [0u8; 1];
        let stat1 = self.read(GET_LORA_RX_HEADER_INFOS, &[], &mut info).await?;
        // A stale window carries the status stream, not the header bits.
        if tables::cmd_status(stat1) != CMD_STATUS_DATA {
            return Err(Error::InvalidFrameLength(0));
        }
        if info[0] & RX_HEADER_CRC_ON == 0 {
            return Err(Error::HeaderWithoutCrc);
        }
        let mut bs = [0u8; 2];
        let stat1 = self.read(GET_RX_BUFFER_STATUS, &[], &mut bs).await?;
        let [len, start] = bs;
        // An answer that is not CMD_DATA carries the status stream, not the
        // length and offset: never read the buffer on it.
        if tables::cmd_status(stat1) != CMD_STATUS_DATA
            || len == 0
            || usize::from(start) + usize::from(len) > RX_BUFFER_LEN
        {
            return Err(Error::InvalidFrameLength(len));
        }
        let mut ps = [0u8; 3];
        let stat1 = self.read(GET_PACKET_STATUS, &[], &mut ps).await?;
        if tables::cmd_status(stat1) != CMD_STATUS_DATA {
            return Err(Error::InvalidFrameLength(len));
        }
        let (rssi_dbm, snr_q4) = tables::packet_status(ps);
        let frame = &mut buf[..usize::from(len)];
        let stat1 = self.read(READ_BUFFER8, &[start, len], frame).await?;
        if tables::cmd_status(stat1) != CMD_STATUS_DATA {
            return Err(Error::InvalidFrameLength(len));
        }
        Ok(RxMeta {
            len,
            snr_q4,
            rssi_dbm,
        })
    }

    fn validate(hw: &LoraHwCaps, cfg: &ModemConfig) -> Result<(), ConfigError> {
        if !FREQ_RANGE_HZ.contains(&cfg.freq_hz) {
            return Err(ConfigError::Frequency);
        }
        if tables::bw_code(cfg.bw_hz).is_none() {
            return Err(ConfigError::Bandwidth);
        }
        if !(5..=12).contains(&cfg.sf) {
            return Err(ConfigError::SpreadingFactor);
        }
        if !(5..=8).contains(&cfg.cr) {
            return Err(ConfigError::CodingRate);
        }
        if cfg.tx_power_dbm < MIN_POWER_DBM
            || cfg.tx_power_dbm > MAX_POWER_DBM.min(hw.max_power_dbm)
        {
            return Err(ConfigError::TxPower);
        }
        if cfg.preamble_len == 0 {
            return Err(ConfigError::Preamble);
        }
        Ok(())
    }

    /// Standby, image calibration ±2 MHz around the carrier, RX modem
    /// programme.
    async fn configure_chip(&mut self, cfg: &ModemConfig) -> Res<(), SPI::Error> {
        self.command(
            CALIBRATE_IMAGE,
            &tables::calib_image_args(cfg.freq_hz, IMAGE_CAL_MARGIN_MHZ),
        )
        .await?;
        self.apply_modem(cfg, false).await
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

    fn is_config_refused(e: &Self::Error) -> bool {
        matches!(e, Error::InvalidConfig(_))
    }

    fn error_health(e: &Self::Error) -> ChipHealth {
        match e {
            Error::SettingsLost => ChipHealth::Reset,
            // As ZephCore's `lr11xx_hardware_reset`: only a reset frees a chip whose BUSY stuck.
            Error::BusyTimeout | Error::BusFault | Error::BadResponse { .. } => {
                ChipHealth::NoAnswer
            }
            _ => ChipHealth::Good,
        }
    }

    async fn reset(&mut self) -> Result<(), Self::Error> {
        self.reset_pulse().await
    }

    /// Reset pulse (a GPIO, not a bus write), then GetVersion twice and
    /// GetStatus, reads only. Up to three such cycles, 10 ms apart, while
    /// nothing answers; a bootloader or another chip type ends it at once. [`Error::NotFound`] unless the answer reports
    /// CMD_DATA and the LR1110 type; [`Error::Bootloader`] for a chip in its
    /// bootloader (type 0xDF, or stat2 not running from flash). Any
    /// application firmware is accepted; below [`MIN_FW_SYNC_WORD`] the
    /// chip cannot take the private sync word (logged by the caller).
    async fn probe(&mut self) -> Result<ChipInfo, Self::Error> {
        self.version = None;
        self.hw = None;
        self.cfg = None;
        let mut attempt = 1;
        let v = loop {
            match self.identify().await {
                Ok(v) => break v,
                // The chip answered, and is not one we can use: no retry.
                Err(e @ Error::Bootloader { .. }) => return Err(e),
                Err(e @ Error::NotFound { stat1, .. })
                    if tables::cmd_status(stat1) == CMD_STATUS_DATA =>
                {
                    return Err(e);
                }
                Err(e) if attempt >= PROBE_ATTEMPTS => return Err(e),
                Err(_) => {
                    attempt += 1;
                    self.delay.delay_ms(PROBE_RETRY_MS).await;
                }
            }
        };
        self.version = Some(v);
        Ok(ChipInfo {
            kind: LoraChipKind::Lr1110,
            version: v.fw,
        })
    }

    /// The init sequence of ZephCore `lr11xx_hw_init` on the probed chip (no
    /// second reset). [`last_errors`](Lr1110::last_errors) holds the errors the
    /// calibration raised.
    async fn init(&mut self, hw: &LoraHwCaps) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        if hw.chip != LoraChipKind::Lr1110 {
            return Err(Error::WrongChip(hw.chip));
        }
        if hw.rx_tx_enable_pins {
            return Err(Error::InvalidConfig(ConfigError::RxTxEnablePins));
        }
        self.hw = None;
        self.cfg = None;
        self.init_chip(hw).await?;
        self.boost_wanted = self.board.rx_boosted;
        self.hw = Some(*hw);
        Ok(())
    }

    /// Validates, then standby, image calibration ±2 MHz and the RX modem
    /// programme (so CAD works before the first RX). An invalid configuration
    /// sends nothing and keeps the previous one. An error if the chip was reset since `init`: it
    /// takes all this, but runs without what `init` set.
    async fn configure(&mut self, cfg: &ModemConfig) -> Result<(), Self::Error> {
        let hw = self.ensure_init()?;
        Self::validate(&hw, cfg).map_err(Error::InvalidConfig)?;
        self.cfg = None;
        self.standby_rc().await?;
        self.configure_chip(cfg).await?;
        self.verify_not_reset().await?;
        self.cfg = Some(*cfg);
        Ok(())
    }

    /// ZephCore `lr11xx_rx_prepare` then `lr11xx_rx_start`: standby, clear
    /// IRQs, the RX modem programme, RX boost if the chip's setting differs
    /// from the wanted one, then clear, SetRx 0xFFFFFF and the GetStatus check.
    async fn start_rx_continuous(&mut self) -> Result<(), Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        if self.mode != Mode::Standby {
            self.standby_rc().await?;
        }
        self.clear_irq_raw(IRQ_ALL).await?;
        self.apply_modem(&cfg, false).await?;
        if self.boost_chip != Some(self.boost_wanted) {
            self.set_rx_boosted_raw(self.boost_wanted).await?;
        }
        self.last_irq = Irq::empty();
        self.last_raw = 0;
        self.restart_rx(&cfg).await
    }

    async fn wait_dio1(&mut self) -> Result<(), Self::Error> {
        self.irq.wait_for_high().await.map_err(|_| Error::Pin)
    }

    /// GetStatus, then ClearIrq with the full mask whatever was read
    /// (ZephCore `lr11xx_irq_get`). ERROR reads the error word into
    /// [`last_errors`](Lr1110::last_errors) and clears it; CMD_ERROR is
    /// ignored. A header error with a valid header latched is dropped. In RX,
    /// a CRC or header error without RX_DONE clears the RX buffer and re-enters
    /// RX.
    async fn take_irq(&mut self) -> Result<Irq, Self::Error> {
        self.ensure_probed()?;
        let st = self.get_status().await;
        self.clear_irq_raw(IRQ_ALL).await?;
        let raw = st?.irq;
        if raw & IRQ_ERROR != 0 {
            self.last_errors = self.get_errors().await?;
            self.clear_errors().await?;
        }
        let irq = tables::irq_from_raw(tables::suppress_header_error(raw));
        self.last_raw = raw;
        self.last_irq = irq;
        match self.mode {
            Mode::Tx if irq.intersects(Irq::TX_DONE | Irq::TIMEOUT) => self.mode = Mode::Standby,
            Mode::Cad if irq.contains(Irq::CAD_DONE) => self.mode = Mode::Standby,
            // Only a single RX (after a CAD probe) times out.
            Mode::Rx if irq.contains(Irq::TIMEOUT) => self.mode = Mode::Standby,
            Mode::Rx
                if irq.intersects(Irq::CRC_ERR | Irq::HEADER_ERR)
                    && !irq.contains(Irq::RX_DONE) =>
            {
                if let Some(cfg) = self.cfg {
                    self.after_frame(&cfg).await?;
                }
            }
            _ => {}
        }
        Ok(irq)
    }

    /// The raw IRQ word from GetStatus, nothing cleared.
    async fn irq_status(&mut self) -> Result<Irq, Self::Error> {
        self.ensure_probed()?;
        Ok(tables::irq_from_raw(self.get_status().await?.irq))
    }

    /// ClearIrq of the given bits, CMD_ERROR included (a mask without it
    /// raises it).
    async fn clear_irq(&mut self, irq: Irq) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        if irq.is_empty() {
            return Ok(());
        }
        self.clear_irq_raw(tables::irq_to_raw(irq) | IRQ_CMD_ERROR)
            .await
    }

    /// Port of ZephCore `lr11xx_rx_read`: CRC and header errors rejected, a
    /// header without the CRC flag rejected, then length and start offset
    /// (checked), packet status (packet RSSI, SNR in quarter dB) and the
    /// payload. Whatever the outcome: a standby after a header error, the RX
    /// buffer cleared, back to continuous RX.
    async fn read_rx(&mut self, buf: &mut [u8; 255]) -> Result<RxMeta, Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        let irq = core::mem::take(&mut self.last_irq);
        if !irq.contains(Irq::RX_DONE) {
            return Err(Error::NoFrame);
        }
        let read = self.read_frame(buf, irq).await;
        let cleanup = self.after_frame(&cfg).await;
        let meta = read?;
        match cleanup {
            // The frame is whole, and every check finds the reset behind it.
            Ok(()) | Err(Error::SettingsLost) => Ok(meta),
            Err(e) => Err(e),
        }
    }

    /// Port of ZephCore `lr11xx_cad_start` (CAD only, exit to STDBY_RC; the
    /// chip's CAD-to-RX exit left it deaf in the field). `det_peak` 0 selects
    /// [`cad_det_peak`], `det_min` 0 selects [`DEFAULT_CAD_DET_MIN`].
    async fn cad(&mut self, p: &CadParams) -> Result<bool, Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        if ![1, 2, 4, 8, 16].contains(&p.symbols) {
            return Err(Error::InvalidConfig(ConfigError::CadSymbols));
        }
        let peak = if p.det_peak == 0 {
            cad_det_peak(cfg.sf, cfg.bw_hz, p.symbols)
        } else {
            p.det_peak
        };
        let min = if p.det_min == 0 {
            DEFAULT_CAD_DET_MIN
        } else {
            p.det_min
        };
        let timeout = cad_timeout_ms(cfg.sf, cfg.bw_hz, p.symbols);
        self.standby_rc().await?;
        self.command(
            SET_CAD_PARAMS,
            &tables::cad_params_args(p.symbols, peak, min),
        )
        .await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.high_acp_workaround().await?;
        self.verify_not_reset().await?;
        self.command(SET_CAD, &[]).await?;
        self.mode = Mode::Cad;

        // A status without CAD_DONE is re-waited, a bounded number of times.
        for _ in 0..3 {
            match select(self.irq.wait_for_high(), self.delay.delay_ms(timeout)).await {
                Either::First(r) => r.map_err(|_| Error::Pin)?,
                Either::Second(()) => break,
            }
            let irq = self.take_irq().await?;
            if irq.contains(Irq::CAD_DONE) {
                return Ok(irq.contains(Irq::CAD_DETECTED));
            }
        }
        self.standby_rc().await?;
        Err(Error::CadTimeout)
    }

    /// One CAD; on detection a single RX of `rx_timeout_ms` (payload length
    /// back to 255), armed with a plain SetRx as ZephCore's
    /// `lr11xx_zc_cad_rx_arm`.
    async fn cad_probe(
        &mut self,
        p: &CadParams,
        rx_timeout_ms: u32,
    ) -> Result<CadProbe, Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        if !self.cad(p).await? {
            return Ok(CadProbe::Free);
        }
        self.set_packet_params(cfg.preamble_len, 0xFF).await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.last_irq = Irq::empty();
        self.last_raw = 0;
        // 0 would be a single RX without timeout, 0xFFFFFF continuous RX.
        let steps = tables::ms_to_rtc_steps24(rx_timeout_ms).clamp(1, RX_CONTINUOUS - 1);
        self.set_rx(steps).await?;
        Ok(CadProbe::Busy)
    }

    /// Port of ZephCore `lr11xx_tx_start`: standby, the TX modem programme,
    /// packet length, payload, clear IRQs, SetTx with airtime +25% +500 ms (at
    /// least 10 s).
    async fn start_tx(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        let len = match u8::try_from(data.len()) {
            Ok(n) if n > 0 => n,
            _ => return Err(Error::InvalidLength(data.len())),
        };
        self.standby_rc().await?;
        self.apply_modem(&cfg, true).await?;
        self.set_packet_params(cfg.preamble_len, len).await?;
        self.ready().await?;
        self.spi
            .transaction(&mut [
                Operation::Write(&WRITE_BUFFER8.to_be_bytes()),
                Operation::Write(data),
            ])
            .await
            .map_err(Error::Spi)?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.last_irq = Irq::empty();
        self.last_raw = 0;
        self.high_acp_workaround().await?;
        let steps = tables::tx_timeout_steps(&cfg, data.len());
        self.verify_not_reset().await?;
        self.command(SET_TX, &tables::be24(steps)).await?;
        self.mode = Mode::Tx;
        Ok(())
    }

    async fn standby(&mut self) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        self.standby_rc().await
    }

    async fn rssi_inst(&mut self) -> Result<i16, Self::Error> {
        self.ensure_probed()?;
        let mut b = [0u8; 1];
        let stat1 = self.read(GET_RSSI_INST, &[], &mut b).await?;
        if tables::cmd_status(stat1) != CMD_STATUS_DATA {
            return Err(Error::BadResponse { stat1 });
        }
        Ok(tables::rssi_dbm(b[0]))
    }

    /// While receiving, SetRxBoosted at once, then ClearIrq (the command
    /// raises a spurious CMD_ERROR); otherwise on the next RX entry, where the
    /// frequency is set (ZephCore `lr11xx_set_rx_boost`). An error if the chip may not have heard
    /// it: the next RX entry writes it again.
    async fn set_rx_boosted(&mut self, on: bool) -> Result<(), Self::Error> {
        self.boost_wanted = on;
        if self.mode == Mode::Rx && self.boost_chip != Some(on) {
            self.set_rx_boosted_raw(on).await?;
            self.clear_irq_raw(IRQ_ALL).await?;
            if self.boost_chip.is_none() {
                return Err(Error::BusFault);
            }
        }
        Ok(())
    }

    /// SetSleep, cold start. NRESET is then held low (ZephCore holds every radio in reset at
    /// power-off), so [`probe`](LoRaChip::probe) is required before the chip is used again. Held low
    /// as well if the chip does not take the command or was never found (the error says so): it must
    /// not draw power while the node is off.
    async fn sleep(&mut self) -> Result<(), Self::Error> {
        let told = match self.ensure_probed() {
            Ok(_) => self.set_sleep(false).await,
            Err(e) => Err(e),
        };
        self.mode = Mode::Unknown;
        self.hw = None;
        self.cfg = None;
        self.version = None;
        self.reset.set_low().map_err(|_| Error::Pin)?;
        match told {
            // It sleeps all the same.
            Err(Error::SettingsLost) => Ok(()),
            told => told,
        }
    }

    /// Port of ZephCore `lr11xx_recalibrate_locked`: warm sleep, wake,
    /// standby, full calibration (which resets the image calibration), image
    /// calibration ±4 MHz around the carrier, a settle, RX boost re-applied if
    /// wanted, IRQs cleared. Leaves the chip in standby.
    async fn recalibrate(&mut self) -> Result<(), Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        self.set_sleep(true).await?;
        self.delay.delay_us(RECAL_SLEEP_US).await;
        self.standby_rc().await?;
        self.command(CALIBRATE, &[CALIBRATE_ALL]).await?;
        self.command(
            CALIBRATE_IMAGE,
            &tables::calib_image_args(cfg.freq_hz, RECAL_IMAGE_MARGIN_MHZ),
        )
        .await?;
        self.delay.delay_ms(RECAL_SETTLE_MS).await;
        if self.boost_wanted {
            self.set_rx_boosted_raw(true).await?;
        }
        self.clear_irq_raw(IRQ_ALL).await?;
        self.mode = Mode::Standby;
        Ok(())
    }

    /// GetStatus, a bare read: the chip mode must be RX while the driver receives, the test
    /// ZephCore's `lr11xx_rx_start` makes, and likewise after an RX entry that failed. The status
    /// must not name a reset either, in any mode. A silent bus reads as mode 0 or 7. The chip's
    /// settings have no readback here.
    async fn check(&mut self) -> Result<ChipHealth, Self::Error> {
        self.ensure_init()?;
        let stat2 = self.get_status().await?.stat2;
        let idle = !matches!(self.mode, Mode::Rx | Mode::Unknown);
        Ok(match tables::chip_mode(stat2) {
            CHIP_MODE_STBY_RC..=CHIP_MODE_TX if self.was_reset(stat2) => ChipHealth::Reset,
            CHIP_MODE_RX => ChipHealth::Good,
            CHIP_MODE_STBY_RC..=CHIP_MODE_TX if idle => ChipHealth::Good,
            CHIP_MODE_STBY_RC..=CHIP_MODE_TX => ChipHealth::Reset,
            _ => ChipHealth::NoAnswer,
        })
    }

    /// No jammed-AGC fault on this part; drift is handled by
    /// [`recalibrate`](LoRaChip::recalibrate). No RX duty cycle.
    fn cad_base_peak(&self, symbols: u8) -> u8 {
        self.cfg.map_or(0, |c| cad_det_peak(c.sf, c.bw_hz, symbols))
    }

    fn caps(&self) -> ChipCaps {
        ChipCaps {
            needs_agc_reset: false,
            image_cal_on_temp: true,
            cad_base_peak: self.cad_base_peak(tables::DEFAULT_CAD_SYMBOLS),
            cad_peak_min: CAD_PEAK_MIN,
            cad_peak_max: CAD_PEAK_MAX,
            dc_wake_us: 0,
        }
    }
}
