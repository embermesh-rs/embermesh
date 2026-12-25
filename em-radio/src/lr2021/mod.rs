//! Semtech LR2021 driver.
//!
//! Behaviour follows ZephCore's Zephyr driver
//! (`patches/zephyr-new/drivers/lora/lr20xx/lr20xx_lora.c`) and its HAL
//! (`lr20xx_hal_zephyr.c`): reads as two NSS windows with a BUSY wait between
//! them and a retry when the answer is not CMD_DATA, the Rx FIFO pop in one
//! window, firmware Patch RAM after every reset, TCXO with a fall back to
//! XTAL when the 32 MHz oscillator does not start, chip-driven RF-switch
//! DIOs, point front-end calibration at the operating frequency with the
//! saturation retry, the full modem programme on every RX and TX entry, true
//! continuous RX (SetRx 0xFFFFFF), the Semtech PA tables, an airtime-scaled
//! TX timeout, and LoRa CAD with the DS Table 6-19 detPeak.
//!
//! Every byte the host clocks while reading is 0x00 (the LR2021 NOP): the
//! driver reads with `TransferInPlace` over zeroed buffers, never `Read`,
//! whose MOSI value is implementation-defined (Nordic's default 0xFF is a
//! bogus opcode to this chip).
//!
//! The RF switch is driven by the chip's own DIO5..DIO11
//! ([`RfSwitchConfig`]); MCU-driven RX/TX enable lines are not supported.

mod pram;
mod regs;
mod tables;
#[cfg(test)]
mod tests;

use embassy_futures::select::{Either, select};
use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{Operation, SpiDevice};

use crate::chip::LoRaChip;
use crate::timing::cad_timeout_ms;
use crate::types::{
    CadParams, CadTx, ChipCaps, ChipHealth, ChipInfo, Irq, LoraChipKind, LoraHwCaps, ModemConfig,
    RxMeta, RxRead,
};
use regs::*;
pub use tables::{
    BANDWIDTHS, CAD_PEAK_MAX, CAD_PEAK_MIN, DEFAULT_CAD_SYMBOLS, FREQ_RANGE_HF_HZ,
    FREQ_RANGE_LF_HZ, HF_POWER_DBM, LF_POWER_DBM, airtime_ms, cad_det_peak,
};

/// Bound on any single BUSY wait, as ZephCore's HAL: covers the post-reset
/// firmware boot. BUSY stuck high fails the operation with
/// [`Error::BusyTimeout`].
pub const BUSY_TIMEOUT_MS: u32 = 3000;

/// NRESET low time (DS §4.2 minimum 100 µs; Semtech's HAL uses 1 ms).
const RESET_PULSE_US: u32 = 1000;

/// NSS low time that wakes the chip from sleep, and the wait after SetSleep.
const SLEEP_WAKE_US: u32 = 1000;

/// Attempts at a two-window read before the answer is taken as it is.
const READ_ATTEMPTS: usize = 3;

/// Front-end calibration attempts per call while a signal on the air spoils it.
const FE_CAL_ATTEMPTS: usize = 3;

/// Wait between front-end calibration attempts.
const FE_CAL_RETRY_MS: u32 = 5;

/// Packet frequency offsets beyond this are taken as junk status bytes.
const FREQ_OFFSET_SANE_HZ: i32 = 200_000;

/// Which parameter was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    /// Outside [`FREQ_RANGE_LF_HZ`] and [`FREQ_RANGE_HF_HZ`].
    Frequency,
    /// Not one of [`BANDWIDTHS`].
    Bandwidth,
    /// Not 5..=12.
    SpreadingFactor,
    /// Not 5..=8.
    CodingRate,
    /// Outside the band's PA range or above the board's maximum.
    TxPower,
    /// Zero.
    Preamble,
    /// CAD symbol count not 1, 2, 4, 8 or 16.
    CadSymbols,
    /// The IRQ DIO is not one of DIO5..=DIO11.
    IrqDio,
    /// The board declares MCU-driven RX/TX enable lines, which this driver
    /// does not drive.
    RxTxEnablePins,
}

/// LR2021 driver error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<S> {
    /// SPI bus error.
    Spi(S),
    /// A GPIO operation failed.
    Pin,
    /// BUSY did not drop within [`BUSY_TIMEOUT_MS`].
    BusyTimeout,
    /// No LR2021 answered GetVersion: what came back instead.
    NotFound {
        /// Stat1 and stat2 of the answer window.
        stat: [u8; 2],
        /// The version bytes.
        version: [u8; 2],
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
    /// The 32 MHz oscillator did not start, on TCXO and on XTAL (GetErrors
    /// word attached).
    OscillatorFailed(u16),
    /// The chip refused CalibFE (command status attached); it is only legal
    /// outside Rx/Tx.
    FrontEndCalibrationRejected(u8),
    /// CalibFE saturated on every attempt (GetErrors word attached). The
    /// chip refuses RX at an uncalibrated frequency.
    FrontEndCalibration(u16),
    /// CAD_DONE did not arrive in time.
    CadTimeout,
    /// SetRx was issued twice and the chip still reports it is not in RX, or it does so after a
    /// change of the RX boost.
    NotReceiving,
    /// The chip was reset since [`init`](LoRaChip::init): its settings are gone.
    SettingsLost,
    /// [`read_rx`](LoRaChip::read_rx) without a preceding RX_DONE.
    NoFrame,
    /// Payload CRC error.
    Crc,
    /// LoRa header error.
    Header,
    /// Header says the payload has no CRC; MeshCore always sends one.
    HeaderWithoutCrc,
    /// RX_DONE with a length outside 1..=255.
    InvalidFrameLength(u16),
}

/// What the driver believes the chip is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Not yet probed.
    Unknown,
    /// Standby RC (also the RX/TX/CAD fallback).
    Standby,
    /// Continuous receive.
    Rx,
    /// Transmitting.
    Tx,
    /// CAD running.
    Cad,
}

/// Which chip DIOs drive the board's RF switch, and when.
///
/// Bit `i` of every mask is DIO(5 + i), DIO5..=DIO11. A DIO in `enable` is
/// driven high in each mode whose mask has its bit. The IRQ DIO is never
/// configured as a switch line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RfSwitchConfig {
    /// DIOs used as RF-switch lines.
    pub enable: u8,
    /// High in standby.
    pub standby: u8,
    /// High in sub-GHz RX.
    pub rx_lf: u8,
    /// High in 2.4 GHz RX.
    pub rx_hf: u8,
    /// High in sub-GHz TX (devicetree `rfswitch-tx`).
    pub tx_lf: u8,
    /// High in 2.4 GHz TX (devicetree `rfswitch-tx-hp`).
    pub tx_hf: u8,
}

/// LR2021 board wiring beyond [`LoraHwCaps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lr2021Config {
    /// Chip DIO wired to the MCU IRQ input, 5..=11 (devicetree `irq-dio`).
    pub irq_dio: u8,
    /// RF-switch DIOs.
    pub rf_switch: RfSwitchConfig,
    /// Start with RX boost on (devicetree `rx-boosted`).
    pub rx_boosted: bool,
}

impl Default for Lr2021Config {
    /// DIO9, no RF-switch DIOs, no boost: the devicetree binding defaults.
    fn default() -> Self {
        Self {
            irq_dio: 9,
            rf_switch: RfSwitchConfig::default(),
            rx_boosted: false,
        }
    }
}

/// GPIOs wired to the radio.
#[derive(Debug)]
pub struct Lr2021Pins<BUSY, IRQ, RST> {
    /// BUSY input.
    pub busy: BUSY,
    /// IRQ input (the chip DIO named by [`Lr2021Config::irq_dio`]).
    pub irq: IRQ,
    /// NRESET output (high = run).
    pub reset: RST,
}

/// The chip status word: GetStatus, read without side effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// Command status of the previous command (2 OK, 3 data).
    pub cmd_status: u8,
    /// Chip mode (1 STBY_RC .. 5 TX).
    pub chip_mode: u8,
    /// The chip was reset since [`init`](LoRaChip::init).
    pub was_reset: bool,
    /// Raw IRQ word.
    pub irq: u32,
}

/// The loaded firmware patch, as read back from the chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PramVersion {
    /// Patch type.
    pub pram_type: u8,
    /// Patch version.
    pub version: u8,
}

/// LR2021 driver. See the module docs.
#[derive(Debug)]
pub struct Lr2021<SPI, BUSY, IRQ, RST, D> {
    spi: SPI,
    busy: BUSY,
    irq: IRQ,
    reset: RST,
    delay: D,
    board: Lr2021Config,
    info: Option<ChipInfo>,
    hw: Option<LoraHwCaps>,
    cfg: Option<ModemConfig>,
    mode: Mode,
    sleeping: bool,
    rx_boost: bool,
    tcxo_fallback: bool,
    pram: Option<PramVersion>,
    last_irq: Irq,
    last_errors: u16,
    freq_offset_hz: Option<i32>,
    /// This chip did not clear the cause of its last reset at `init`: it says nothing until the next.
    cause_stuck: bool,
}

type Res<T, S> = Result<T, Error<S>>;

/// CAD parameters ZephCore uses for a modem configuration: 4 symbols and
/// the DS Table 6-19 detPeak. `det_min` has no LR2021 counterpart and is 0.
pub fn cad_params_for(cfg: &ModemConfig) -> CadParams {
    CadParams {
        det_peak: cad_det_peak(cfg.sf, DEFAULT_CAD_SYMBOLS),
        det_min: 0,
        symbols: DEFAULT_CAD_SYMBOLS,
    }
}

impl<SPI, BUSY, IRQ, RST, D> Lr2021<SPI, BUSY, IRQ, RST, D>
where
    SPI: SpiDevice,
    BUSY: Wait,
    IRQ: Wait,
    RST: OutputPin,
    D: DelayNs,
{
    /// A driver for the LR2021 on `spi`. Touches nothing until
    /// [`probe`](LoRaChip::probe).
    pub fn new(spi: SPI, pins: Lr2021Pins<BUSY, IRQ, RST>, delay: D, board: Lr2021Config) -> Self {
        Self {
            spi,
            busy: pins.busy,
            irq: pins.irq,
            reset: pins.reset,
            delay,
            board,
            info: None,
            hw: None,
            cfg: None,
            mode: Mode::Unknown,
            sleeping: false,
            rx_boost: board.rx_boosted,
            tcxo_fallback: false,
            pram: None,
            last_irq: Irq::empty(),
            last_errors: 0,
            freq_offset_hz: None,
            cause_stuck: false,
        }
    }

    /// What the driver believes the chip is doing.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The probe result, once probed.
    pub fn info(&self) -> Option<ChipInfo> {
        self.info
    }

    /// The modem configuration last applied.
    pub fn config(&self) -> Option<&ModemConfig> {
        self.cfg.as_ref()
    }

    /// The firmware patch the last [`init`](LoRaChip::init) loaded, if the
    /// chip runs firmware 1.24 and took it.
    pub fn pram_version(&self) -> Option<PramVersion> {
        self.pram
    }

    /// Whether the last init fell back from the declared TCXO to XTAL.
    pub fn tcxo_fallback(&self) -> bool {
        self.tcxo_fallback
    }

    /// The GetErrors word read when an IRQ last reported a chip or command
    /// error (it is cleared on the chip then).
    pub fn last_errors(&self) -> u16 {
        self.last_errors
    }

    /// Carrier frequency offset of the last frame read, if plausible.
    pub fn last_freq_offset_hz(&self) -> Option<i32> {
        self.freq_offset_hz
    }

    /// Whether RX boost is selected.
    pub fn rx_boost(&self) -> bool {
        self.rx_boost
    }

    /// Select RX boost (mode 7) or none. Applied now while receiving, else
    /// on the next RX entry. An error if the chip does not answer then that it receives: it may not
    /// have heard it, and only an RX entry writes it again.
    pub async fn set_rx_boost(&mut self, enable: bool) -> Res<(), SPI::Error> {
        if self.rx_boost == enable {
            return Ok(());
        }
        self.rx_boost = enable;
        if let (Some(cfg), Mode::Rx) = (self.cfg, self.mode) {
            self.set_rx_path(cfg.freq_hz).await?;
            if self.get_status().await?.chip_mode != CHIP_MODE_RX {
                return Err(Error::NotReceiving);
            }
        }
        Ok(())
    }

    /// Read GetErrors.
    pub async fn errors(&mut self) -> Res<u16, SPI::Error> {
        self.ensure_probed()?;
        self.get_errors().await
    }

    /// Read the status word (no side effects on the chip).
    pub async fn status(&mut self) -> Res<Status, SPI::Error> {
        self.ensure_probed()?;
        self.get_status().await
    }

    /// Redo the temperature-dependent calibrations: retention sleep, full
    /// Calibrate, RX boost re-applied, front-end calibration at the
    /// configured frequency. Leaves the chip in standby; the caller must
    /// restart RX. Port of `lr20xx_recalibrate_locked`. An error if the chip was reset since `init`:
    /// it says so while it takes the sleep command, and the wake overwrites the cause.
    pub async fn recalibrate(&mut self) -> Res<(), SPI::Error> {
        self.ensure_init()?;
        self.ready().await?;
        let [op_hi, op_lo] = SET_SLEEP.to_be_bytes();
        // The two stat bytes come out behind it.
        let mut w = [op_hi, op_lo, SLEEP_RETENTION, 0, 0, 0, 0];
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
        self.standby_rc().await?;
        self.command(CALIBRATE, &[CALIBRATE_ALL]).await?;
        if self.rx_boost {
            self.set_rx_path(self.cfg.map_or(0, |c| c.freq_hz)).await?;
        }
        if let Some(cfg) = self.cfg {
            self.calibrate_front_end(cfg.freq_hz).await?;
        }
        Ok(())
    }

    /// Give the bus and pins back.
    pub fn release(self) -> (SPI, Lr2021Pins<BUSY, IRQ, RST>, D) {
        (
            self.spi,
            Lr2021Pins {
                busy: self.busy,
                irq: self.irq,
                reset: self.reset,
            },
            self.delay,
        )
    }

    // --- preconditions -------------------------------------------------

    fn ensure_probed(&self) -> Res<ChipInfo, SPI::Error> {
        self.info.ok_or(Error::NotProbed)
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

    async fn command(&mut self, op: u16, args: &[u8]) -> Res<(), SPI::Error> {
        self.ready().await?;
        self.spi
            .transaction(&mut [Operation::Write(&op.to_be_bytes()), Operation::Write(args)])
            .await
            .map_err(Error::Spi)
    }

    /// Command in one NSS window; after BUSY, the answer in a second:
    /// two stat bytes, then `out`. Re-issued while the stat does not report
    /// CMD_DATA (BUSY sampled before it rose), then taken as it is.
    async fn read(&mut self, op: u16, args: &[u8], out: &mut [u8]) -> Res<[u8; 2], SPI::Error> {
        let mut stat = [0u8; 2];
        for _ in 0..READ_ATTEMPTS {
            self.command(op, args).await?;
            self.wait_busy().await?;
            stat = [0; 2];
            out.fill(0);
            self.spi
                .transaction(&mut [
                    Operation::TransferInPlace(&mut stat),
                    Operation::TransferInPlace(out),
                ])
                .await
                .map_err(Error::Spi)?;
            if tables::cmd_status(stat[0]) == CMD_STATUS_DATA {
                break;
            }
        }
        Ok(stat)
    }

    async fn read_u16(&mut self, op: u16) -> Res<u16, SPI::Error> {
        let mut b = [0u8; 2];
        self.read(op, &[], &mut b).await?;
        Ok(u16::from_be_bytes(b))
    }

    async fn read_regmem32(&mut self, addr: u32) -> Res<u32, SPI::Error> {
        let [_, a2, a1, a0] = addr.to_be_bytes();
        let mut b = [0u8; 4];
        self.read(READ_REGMEM32, &[a2, a1, a0, 1], &mut b).await?;
        Ok(u32::from_be_bytes(b))
    }

    async fn get_status(&mut self) -> Res<Status, SPI::Error> {
        self.ready().await?;
        let mut b = [0u8; 6];
        self.spi
            .transaction(&mut [Operation::TransferInPlace(&mut b)])
            .await
            .map_err(Error::Spi)?;
        Ok(Status {
            cmd_status: tables::cmd_status(b[0]),
            chip_mode: tables::chip_mode(b[1]),
            was_reset: self.was_reset(b[1]),
            irq: u32::from_be_bytes([b[2], b[3], b[4], b[5]]),
        })
    }

    /// Whether a stat2 byte says that the chip was reset since `init`.
    fn was_reset(&self, stat2: u8) -> bool {
        !self.cause_stuck && tables::was_reset(stat2)
    }

    /// Clears the cause of the last reset, so that the next one shows. On a chip where that does not
    /// work (tried twice) the cause is ignored: the node would restart its radio for ever.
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

    /// An error if the chip was reset since `init`. For right before it may go on air by itself.
    /// One bad answer can be a glitch: it is asked again.
    async fn verify_not_reset(&mut self) -> Res<(), SPI::Error> {
        for _ in 0..2 {
            if !self.get_status().await?.was_reset {
                return Ok(());
            }
        }
        Err(Error::SettingsLost)
    }

    async fn get_errors(&mut self) -> Res<u16, SPI::Error> {
        self.read_u16(GET_ERRORS).await
    }

    async fn clear_errors(&mut self) -> Res<(), SPI::Error> {
        self.command(CLEAR_ERRORS, &[]).await
    }

    async fn clear_irq_raw(&mut self, raw: u32) -> Res<(), SPI::Error> {
        self.command(CLEAR_IRQ, &raw.to_be_bytes()).await
    }

    async fn reset_pulse(&mut self) -> Res<(), SPI::Error> {
        self.reset.set_low().map_err(|_| Error::Pin)?;
        self.delay.delay_us(RESET_PULSE_US).await;
        self.reset.set_high().map_err(|_| Error::Pin)?;
        self.sleeping = false;
        self.wait_busy().await
    }

    // --- chip operations -------------------------------------------------

    /// The TX staging shared by both TX paths: standby, clear errors and
    /// IRQs, the TX modem programme, packet length, then clear and write the
    /// Tx FIFO. Sends nothing.
    async fn stage_tx(&mut self, cfg: &ModemConfig, data: &[u8]) -> Res<(), SPI::Error> {
        let len = match u8::try_from(data.len()) {
            Ok(n) if n > 0 => n,
            _ => return Err(Error::InvalidLength(data.len())),
        };
        self.standby_rc().await?;
        self.clear_errors().await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.apply_modem(cfg, true).await?;
        self.set_packet_params(cfg.preamble_len, len).await?;
        // The Tx FIFO appends and Tx reads from its head: bytes a Tx timeout
        // or an abort left unsent would go out in place of this packet.
        // Cleared before every write (ZephCore 1.18.3).
        self.command(CLEAR_TX_FIFO, &[]).await?;
        self.ready().await?;
        self.spi
            .transaction(&mut [
                Operation::Write(&WRITE_TX_FIFO.to_be_bytes()),
                Operation::Write(data),
            ])
            .await
            .map_err(Error::Spi)
    }

    async fn standby_rc(&mut self) -> Res<(), SPI::Error> {
        self.command(SET_STANDBY, &[STANDBY_RC]).await?;
        self.mode = Mode::Standby;
        Ok(())
    }

    async fn set_rx_path(&mut self, freq_hz: u32) -> Res<(), SPI::Error> {
        let boost = if self.rx_boost {
            RX_BOOST_MAX
        } else {
            RX_BOOST_OFF
        };
        self.command(SET_RX_PATH, &[tables::rx_path(freq_hz), boost])
            .await
    }

    async fn set_packet_params(&mut self, preamble: u16, len: u8) -> Res<(), SPI::Error> {
        self.command(SET_LORA_PACKET_PARAMS, &tables::packet_args(preamble, len))
            .await
    }

    /// Load the Patch RAM when the chip runs the firmware it is for, then
    /// confirm the magic word. Best effort: a chip that does not take it
    /// runs unpatched ([`pram_version`](Self::pram_version) is `None`).
    async fn load_pram(&mut self, fw: u16) -> Res<(), SPI::Error> {
        self.pram = None;
        if fw != PRAM_FW_VERSION {
            return Ok(());
        }
        let mut block = [0u8; 4 * REGMEM_MAX_WORDS];
        let mut addr = PRAM_BASE;
        for words in pram::PRAM_LR2021.chunks(REGMEM_MAX_WORDS) {
            let bytes = &mut block[..4 * words.len()];
            for (dst, w) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                *dst = w.to_be_bytes();
            }
            let [_, a2, a1, a0] = addr.to_be_bytes();
            self.ready().await?;
            self.spi
                .transaction(&mut [
                    Operation::Write(&WRITE_REGMEM32.to_be_bytes()),
                    Operation::Write(&[a2, a1, a0]),
                    Operation::Write(bytes),
                ])
                .await
                .map_err(Error::Spi)?;
            addr += 4 * words.len() as u32;
        }
        self.command(ENABLE_PRAM, &[0]).await?;
        // The magic word last: it shows that the chip still has the patch.
        let tv = self.read_regmem32(PRAM_TYPE_VERSION_ADDR).await?;
        if self.read_regmem32(PRAM_MAGIC_ADDR).await? == PRAM_MAGIC {
            let [_, pram_type, version, _] = tv.to_be_bytes();
            self.pram = Some(PramVersion { pram_type, version });
        }
        Ok(())
    }

    /// RF-switch DIOs: function, then the modes each one is high in.
    async fn configure_rf_switch(&mut self) -> Res<(), SPI::Error> {
        let sw = self.board.rf_switch;
        for i in 0..7u8 {
            let bit = 1 << i;
            let dio = 5 + i;
            if sw.enable & bit == 0 || dio == self.board.irq_dio {
                continue;
            }
            self.command(
                SET_DIO_FUNCTION,
                &[dio, (DIO_FUNC_RF_SWITCH << 4) | DIO_DRIVE_NONE],
            )
            .await?;
            let modes = [sw.standby, sw.rx_lf, sw.tx_lf, sw.rx_hf, sw.tx_hf]
                .iter()
                .enumerate()
                .filter(|(_, m)| *m & bit != 0)
                .fold(0u8, |acc, (n, _)| acc | (1 << n));
            self.command(SET_DIO_RF_SWITCH_CFG, &[dio, modes]).await?;
        }
        Ok(())
    }

    /// CalibFE at the operating frequency (see
    /// [`tables::front_end_cal_args`]), retried while the chip refuses the
    /// command (whatever its error bits) or reports RSSI saturation: both come
    /// from a signal on the air during the calibration, and pass once it is
    /// over. A refused try lasts about as long as that signal, so there are few
    /// tries here; the radio service repeats the whole configuration, and can
    /// serve its requests in between. Needs standby. An error at once if the chip was reset since
    /// `init`.
    async fn calibrate_front_end(&mut self, freq_hz: u32) -> Res<(), SPI::Error> {
        let args = tables::front_end_cal_args(freq_hz);
        let mut failure = Error::FrontEndCalibration(0);
        for attempt in 0..FE_CAL_ATTEMPTS {
            if attempt > 0 {
                self.delay.delay_ms(FE_CAL_RETRY_MS).await;
            }
            self.clear_errors().await?;
            self.command(CALIBRATE_FRONT_END, &args).await?;
            // Status first: it reports the previous command, CalibFE.
            let st = self.get_status().await?;
            if st.was_reset {
                // Its TCXO is off with the rest of its settings: no matter of a signal on the air.
                self.verify_not_reset().await?;
            }
            let errors = self.get_errors().await?;
            failure = if st.cmd_status != CMD_STATUS_OK && st.cmd_status != CMD_STATUS_DATA {
                Error::FrontEndCalibrationRejected(st.cmd_status)
            } else if errors & ERR_SRC_SATURATION_CALIB != 0 {
                Error::FrontEndCalibration(errors)
            } else {
                return Ok(());
            };
        }
        Err(failure)
    }

    /// Standby, then the modem programme ZephCore issues on every RX and TX
    /// entry (`lr20xx_apply_modem_config`). With `tx`, the PA as well.
    async fn apply_modem(&mut self, cfg: &ModemConfig, tx: bool) -> Res<(), SPI::Error> {
        let bw = tables::bw_code(cfg.bw_hz).ok_or(Error::InvalidConfig(ConfigError::Bandwidth))?;
        self.standby_rc().await?;
        self.command(SET_PACKET_TYPE, &[PACKET_TYPE_LORA]).await?;
        self.command(SET_RF_FREQ, &cfg.freq_hz.to_be_bytes())
            .await?;
        self.set_rx_path(cfg.freq_hz).await?;
        self.command(
            SET_LORA_MODULATION_PARAMS,
            &tables::modulation_args(cfg, bw),
        )
        .await?;
        self.set_packet_params(cfg.preamble_len, 0xFF).await?;
        self.command(SET_LORA_SYNCWORD, &[cfg.sync_word]).await?;
        if tx {
            // DS §7.4.3: SetPaConfig before SetTxParams.
            let pa = tables::pa_setting(cfg.tx_power_dbm, cfg.freq_hz);
            self.command(SET_PA_CFG, &pa.pa_cfg).await?;
            self.command(SET_TX_PARAMS, &[pa.half_power.to_be_bytes()[0], RAMP_48_US])
                .await?;
        }
        let [m3, m2, m1, m0] = DIO_IRQ_MASK.to_be_bytes();
        self.command(SET_DIO_IRQ_CFG, &[self.board.irq_dio, m3, m2, m1, m0])
            .await
    }

    fn validate(&self, hw: &LoraHwCaps, cfg: &ModemConfig) -> Result<(), ConfigError> {
        if !FREQ_RANGE_LF_HZ.contains(&cfg.freq_hz) && !FREQ_RANGE_HF_HZ.contains(&cfg.freq_hz) {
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
        let (lo, hi) = tables::power_range(cfg.freq_hz);
        if cfg.tx_power_dbm < lo || cfg.tx_power_dbm > hi.min(hw.max_power_dbm) {
            return Err(ConfigError::TxPower);
        }
        if cfg.preamble_len == 0 {
            return Err(ConfigError::Preamble);
        }
        Ok(())
    }

    /// The body of `read_rx` and `read_rx_any`. With `damaged` false a payload CRC error is an
    /// error; with it true a frame with a payload CRC error and a valid header is read and
    /// returned as damaged. The RX FIFO is cleared on every error after RX_DONE and after a
    /// damaged read, so the next frame reads aligned.
    ///
    /// With `damaged` false this is the earlier `read_rx`: the same checks in the same order,
    /// the same SPI traffic and the same error values, plus one `CLEAR_RX_FIFO` after a bad
    /// length or a failed SPI or busy wait while reading the frame, where nothing was cleared
    /// before (that clear's own failure is ignored, so the error returned is unchanged).
    async fn read_rx_inner(
        &mut self,
        buf: &mut [u8; 255],
        damaged: bool,
    ) -> Result<RxRead, Error<SPI::Error>> {
        self.ensure_configured()?;
        let irq = core::mem::take(&mut self.last_irq);
        if !irq.contains(Irq::RX_DONE) {
            return Err(Error::NoFrame);
        }
        let read = self.read_fifo_frame(buf, irq, damaged).await;
        match read {
            Ok(RxRead::Clean(_)) => {}
            // A damaged frame, or a rejection that was always followed by a clear: a failed
            // clear is the error, as before (a damaged frame is then not delivered).
            Ok(RxRead::Damaged(_)) | Err(Error::Crc | Error::Header | Error::HeaderWithoutCrc) => {
                self.command(CLEAR_RX_FIFO, &[]).await?;
            }
            // A clear added on these paths; its failure does not hide the first error.
            Err(_) => {
                let _ = self.command(CLEAR_RX_FIFO, &[]).await;
            }
        }
        read
    }

    /// Reads the announced frame; the caller clears the FIFO on anything but a clean frame.
    async fn read_fifo_frame(
        &mut self,
        buf: &mut [u8; 255],
        irq: Irq,
        damaged: bool,
    ) -> Result<RxRead, Error<SPI::Error>> {
        let crc_err = irq.contains(Irq::CRC_ERR);
        if crc_err && !(damaged && !irq.contains(Irq::HEADER_ERR)) {
            return Err(Error::Crc);
        }
        if irq.contains(Irq::HEADER_ERR) {
            return Err(Error::Header);
        }
        let len16 = self.read_u16(GET_RX_PACKET_LENGTH).await?;
        let len = match u8::try_from(len16) {
            Ok(n) if n > 0 => n,
            _ => return Err(Error::InvalidFrameLength(len16)),
        };
        let mut st = [0u8; 9];
        self.read(GET_LORA_PACKET_STATUS, &[], &mut st).await?;
        if st[0] & (1 << 4) == 0 {
            return Err(if crc_err {
                Error::Crc
            } else {
                Error::HeaderWithoutCrc
            });
        }
        let frame = &mut buf[..usize::from(len)];
        frame.fill(0);
        self.ready().await?;
        self.spi
            .transaction(&mut [
                Operation::Write(&READ_RX_FIFO.to_be_bytes()),
                Operation::TransferInPlace(frame),
            ])
            .await
            .map_err(Error::Spi)?;

        let snr_raw = i8::from_be_bytes([st[2]]);
        let rssi_pkt = -i16::from(st[3]);
        let rssi_signal = -i16::from(st[4]);
        let snr_db = (i16::from(snr_raw) + 2) >> 2;
        let rssi_dbm = if snr_db < 0 && rssi_signal > rssi_pkt {
            rssi_signal
        } else {
            rssi_pkt
        };
        let off = tables::freq_offset_hz([st[6], st[7], st[8]]);
        self.freq_offset_hz = (off.abs() <= FREQ_OFFSET_SANE_HZ).then_some(off);
        let meta = RxMeta {
            len,
            snr_q4: snr_raw,
            rssi_dbm,
        };
        Ok(if crc_err {
            RxRead::Damaged(meta)
        } else {
            RxRead::Clean(meta)
        })
    }
}

impl<SPI, BUSY, IRQ, RST, D> LoRaChip for Lr2021<SPI, BUSY, IRQ, RST, D>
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
            Error::BusyTimeout => ChipHealth::NoAnswer,
            _ => ChipHealth::Good,
        }
    }

    async fn reset(&mut self) -> Result<(), Self::Error> {
        self.mode = Mode::Unknown;
        self.reset_pulse().await
    }

    /// Reset pulse (a GPIO, not a bus write), then GetVersion only. Fails
    /// with [`Error::NotFound`] unless the answer window reports CMD_DATA
    /// and a defined, awake chip mode. Any firmware version is accepted
    /// (ZephCore logs, does not refuse, versions other than 1.24).
    async fn probe(&mut self) -> Result<ChipInfo, Self::Error> {
        self.info = None;
        self.hw = None;
        self.cfg = None;
        self.mode = Mode::Unknown;
        self.reset_pulse().await?;
        let mut version = [0u8; 2];
        let stat = self.read(GET_VERSION, &[], &mut version).await?;
        let mode = tables::chip_mode(stat[1]);
        if tables::cmd_status(stat[0]) != CMD_STATUS_DATA
            || !(CHIP_MODE_STBY_RC..=CHIP_MODE_TX).contains(&mode)
        {
            return Err(Error::NotFound { stat, version });
        }
        let info = ChipInfo {
            kind: LoraChipKind::Lr2021,
            version: u16::from_be_bytes(version),
        };
        self.info = Some(info);
        self.mode = Mode::Standby;
        Ok(info)
    }

    /// Reset, Patch RAM, TCXO (falling back to XTAL once if HF_XOSC does
    /// not start), RF-switch and IRQ DIOs, STDBY_RC fallback, full
    /// Calibrate, LoRa packet type. Port of `lr20xx_hw_init`.
    /// `regulator_dcdc` and `dio2_rf_switch` are ignored: ZephCore runs the
    /// LR2021 on its LDO and switches RF from the chip DIOs.
    async fn init(&mut self, hw: &LoraHwCaps) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        if hw.chip != LoraChipKind::Lr2021 {
            return Err(Error::WrongChip(hw.chip));
        }
        if !(5..=11).contains(&self.board.irq_dio) {
            return Err(Error::InvalidConfig(ConfigError::IrqDio));
        }
        if hw.rx_tx_enable_pins {
            return Err(Error::InvalidConfig(ConfigError::RxTxEnablePins));
        }
        self.hw = None;
        self.cfg = None;
        self.tcxo_fallback = false;
        let irq_dio = self.board.irq_dio;
        let pull = if irq_dio == 5 {
            DIO_DRIVE_PULL_UP
        } else {
            DIO_DRIVE_PULL_DOWN
        };

        let errors = loop {
            self.mode = Mode::Unknown;
            self.reset_pulse().await?;
            // First, so that a reset during `init` shows as well.
            self.clear_reset_cause().await?;
            let fw = self.read_u16(GET_VERSION).await?;
            self.load_pram(fw).await?;
            if self.pram.is_none() {
                // Not refused by the chip, but lost.
                self.verify_not_reset().await?;
            }
            // Again, in case starting the patch counts as a reset.
            self.clear_reset_cause().await?;
            let tcxo = hw.tcxo.filter(|_| !self.tcxo_fallback);
            if let Some(t) = tcxo {
                let [p3, p2, p1, p0] = tables::tcxo_start_periods(t.startup_us).to_be_bytes();
                self.command(
                    SET_TCXO_MODE,
                    &[tables::tcxo_voltage_code(t.mv), p3, p2, p1, p0],
                )
                .await?;
            }
            self.configure_rf_switch().await?;
            self.command(SET_DIO_FUNCTION, &[irq_dio, (DIO_FUNC_IRQ << 4) | pull])
                .await?;
            self.command(SET_RX_TX_FALLBACK_MODE, &[FALLBACK_STDBY_RC])
                .await?;
            self.clear_errors().await?;
            self.clear_irq_raw(IRQ_ALL).await?;
            self.command(CALIBRATE, &[CALIBRATE_ALL]).await?;
            self.mode = Mode::Standby;
            let errors = self.get_errors().await?;
            if errors & ERR_HF_XOSC_START != 0 && tcxo.is_some() {
                // A board declaring a TCXO that carries a crystal.
                self.tcxo_fallback = true;
                continue;
            }
            break errors;
        };
        if errors & ERR_HF_XOSC_START != 0 {
            return Err(Error::OscillatorFailed(errors));
        }
        self.command(SET_PACKET_TYPE, &[PACKET_TYPE_LORA]).await?;
        self.clear_errors().await?;
        self.rx_boost = self.board.rx_boosted;
        self.last_irq = Irq::empty();
        self.hw = Some(*hw);
        Ok(())
    }

    /// Standby and front-end calibration at the new frequency (as
    /// `lr20xx_lora_config`), then the RX modem programme so CAD works
    /// before the first RX entry. An error if the chip was reset since `init`: it takes all this, but
    /// runs without what `init` set.
    async fn configure(&mut self, cfg: &ModemConfig) -> Result<(), Self::Error> {
        let hw = self.ensure_init()?;
        self.validate(&hw, cfg).map_err(Error::InvalidConfig)?;
        self.cfg = None;
        self.standby_rc().await?;
        self.calibrate_front_end(cfg.freq_hz).await?;
        self.apply_modem(cfg, false).await?;
        self.verify_not_reset().await?;
        self.cfg = Some(*cfg);
        Ok(())
    }

    /// Port of `lr20xx_start_rx`: standby, clear IRQs and the RX FIFO, the
    /// modem programme (payload length back to 255: in explicit-header RX it
    /// is a filter), SetRx 0xFFFFFF, clear IRQs. A chip that is then not in RX gets all of it once
    /// more, unless it was reset since `init`.
    async fn start_rx_continuous(&mut self) -> Result<(), Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        for _ in 0..2 {
            self.standby_rc().await?;
            self.clear_irq_raw(IRQ_ALL).await?;
            self.command(CLEAR_RX_FIFO, &[]).await?;
            self.apply_modem(&cfg, false).await?;
            let [_, t2, t1, t0] = RX_CONTINUOUS.to_be_bytes();
            self.command(SET_RX, &[t2, t1, t0]).await?;
            self.clear_irq_raw(IRQ_ALL).await?;
            self.mode = Mode::Rx;
            self.last_irq = Irq::empty();
            let st = self.get_status().await?;
            if st.was_reset {
                self.verify_not_reset().await?;
            }
            if st.chip_mode == CHIP_MODE_RX {
                return Ok(());
            }
        }
        // Not receiving: do not leave the driver claiming RX.
        self.mode = Mode::Unknown;
        Err(Error::NotReceiving)
    }

    async fn wait_dio1(&mut self) -> Result<(), Self::Error> {
        self.irq.wait_for_high().await.map_err(|_| Error::Pin)
    }

    /// GetAndClearIrqStatus. A chip or command error is read into
    /// [`last_errors`](Lr2021::last_errors) and cleared (it latches and
    /// would hold the IRQ line). A CRC or header error without RX_DONE
    /// drops the RX FIFO so the next frame reads aligned.
    async fn take_irq(&mut self) -> Result<Irq, Self::Error> {
        self.ensure_probed()?;
        let mut b = [0u8; 4];
        self.read(GET_AND_CLEAR_IRQ, &[], &mut b).await?;
        let raw = match u32::from_be_bytes(b) {
            // No chip has every IRQ at once: a floating bus, not a frame or a TX_DONE.
            u32::MAX => 0,
            raw => raw,
        };
        if raw & (IRQ_ERROR | IRQ_CMD_ERROR) != 0 {
            self.last_errors = self.get_errors().await?;
            self.clear_errors().await?;
        }
        let irq = tables::irq_from_raw(raw);
        match self.mode {
            Mode::Tx if irq.intersects(Irq::TX_DONE | Irq::TIMEOUT) => self.mode = Mode::Standby,
            Mode::Cad if irq.contains(Irq::CAD_DONE) => self.mode = Mode::Standby,
            Mode::Rx
                if irq.intersects(Irq::CRC_ERR | Irq::HEADER_ERR)
                    && !irq.contains(Irq::RX_DONE) =>
            {
                self.command(CLEAR_RX_FIFO, &[]).await?;
            }
            _ => {}
        }
        self.last_irq = irq;
        Ok(irq)
    }

    async fn irq_status(&mut self) -> Result<Irq, Self::Error> {
        self.ensure_probed()?;
        Ok(tables::irq_from_raw(self.get_status().await?.irq))
    }

    async fn clear_irq(&mut self, irq: Irq) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        let raw = tables::irq_to_raw(irq);
        if raw != 0 {
            self.clear_irq_raw(raw).await?;
        }
        Ok(())
    }

    /// Port of the RX_DONE branch of ZephCore's IRQ handler. A frame with
    /// CRC or header error, or whose header announces no CRC, is rejected
    /// and the RX FIFO dropped. Packet RSSI, or the signal RSSI when the SNR
    /// is negative and the signal reads stronger.
    async fn read_rx(&mut self, buf: &mut [u8; 255]) -> Result<RxMeta, Self::Error> {
        match self.read_rx_inner(buf, false).await? {
            RxRead::Clean(m) | RxRead::Damaged(m) => Ok(m),
        }
    }

    /// As `read_rx`, but a frame with a payload CRC error and a valid header is read out of the
    /// FIFO and returned as damaged. The FIFO content after a CRC error is not verified on
    /// silicon yet.
    async fn read_rx_any(&mut self, buf: &mut [u8; 255]) -> Result<RxRead, Self::Error> {
        self.read_rx_inner(buf, true).await
    }

    /// Port of `lr20xx_lora_cad` / `lr20xx_do_cad` (CAD only, exit to
    /// STDBY_RC). `det_peak` 0 selects the DS Table 6-19 base; `det_min` is
    /// unused on this chip.
    ///
    /// ZephCore switches the LoRa side detectors off around CAD. This driver never
    /// enables them (it sends no side-detector command, and the chip resets with
    /// them off), so neither `cad` nor `cad_then_tx` has anything to disable.
    async fn cad(&mut self, p: &CadParams) -> Result<bool, Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        if ![1, 2, 4, 8, 16].contains(&p.symbols) {
            return Err(Error::InvalidConfig(ConfigError::CadSymbols));
        }
        let peak = if p.det_peak == 0 {
            cad_det_peak(cfg.sf, p.symbols)
        } else {
            p.det_peak
        };
        let timeout = cad_timeout_ms(cfg.sf, cfg.bw_hz, p.symbols);
        if self.mode != Mode::Standby {
            self.standby_rc().await?;
        }
        self.command(
            SET_LORA_CAD_PARAMS,
            &[p.symbols, CAD_PNR_DELTA, CAD_EXIT_STANDBY, 0, 0, 0, peak],
        )
        .await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.verify_not_reset().await?;
        self.command(SET_LORA_CAD, &[]).await?;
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

    /// Port of the host-CAD path of `lr20xx_lora_send_async`: standby,
    /// clear errors and IRQs, the TX modem programme, packet length, clear
    /// and write the Tx FIFO, clear errors and IRQs, SetTx with airtime +25%
    /// +500 ms (at least 5 s).
    async fn start_tx(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        self.stage_tx(&cfg, data).await?;
        self.clear_errors().await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.last_irq = Irq::empty();
        let [_, t2, t1, t0] = tables::tx_timeout_steps(&cfg, data.len()).to_be_bytes();
        self.verify_not_reset().await?;
        self.command(SET_TX, &[t2, t1, t0]).await?;
        self.mode = Mode::Tx;
        Ok(())
    }

    /// Chip-side CAD then TX (ZephCore `lr20xx_lora_send_async` CAD-to-TX
    /// path): stage the frame, arm CAD with exit mode TX and a timeout of
    /// airtime +25% +50 ms, then wait for CAD_DONE. Clear: the chip is
    /// already transmitting. Detected: it fell back to STDBY_RC.
    async fn cad_then_tx(&mut self, p: &CadParams, data: &[u8]) -> Result<CadTx, Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        if ![1, 2, 4, 8, 16].contains(&p.symbols) {
            return Err(Error::InvalidConfig(ConfigError::CadSymbols));
        }
        let air = airtime_ms(&cfg, data.len());
        let tx_ms = u64::from(air) + u64::from(air / 4) + CAD_LBT_TX_MARGIN_MS;
        let steps = tx_ms * CAD_LBT_STEPS_PER_MS;
        if steps > CAD_LBT_MAX_STEPS {
            return Ok(CadTx::Unsupported);
        }
        let peak = if p.det_peak == 0 {
            cad_det_peak(cfg.sf, p.symbols)
        } else {
            p.det_peak
        };
        let timeout = cad_timeout_ms(cfg.sf, cfg.bw_hz, p.symbols);
        self.stage_tx(&cfg, data).await?;
        // `steps` fits 24 bits (checked above).
        let [.., t2, t1, t0] = steps.to_be_bytes();
        self.command(
            SET_LORA_CAD_PARAMS,
            &[p.symbols, CAD_PNR_DELTA, CAD_EXIT_TX, t2, t1, t0, peak],
        )
        .await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.verify_not_reset().await?;
        self.command(SET_LORA_CAD, &[]).await?;
        self.mode = Mode::Cad;

        for _ in 0..3 {
            match select(self.irq.wait_for_high(), self.delay.delay_ms(timeout)).await {
                Either::First(r) => r.map_err(|_| Error::Pin)?,
                Either::Second(()) => break,
            }
            // Not `take_irq`, which clears what it reads: a CAD_DONE lost to one bad answer would
            // leave a short frame on the air to its end, unseen, and it would be sent again.
            let raw = self.get_status().await?.irq;
            if raw == 0 || raw == u32::MAX {
                // The line is high, so this is no answer. Asked again at once.
                continue;
            }
            let mut irq = tables::irq_from_raw(raw);
            if irq.contains(Irq::CAD_DONE) {
                // All but the end of the transmission, which a short frame may have reached already.
                // An error left behind would hold the line high while the frame is on the air.
                self.clear_irq_raw(raw & IRQ_ALL & !(IRQ_TX_DONE | IRQ_TIMEOUT))
                    .await?;
            } else {
                // Something else raised the line: cleared, with its error word.
                irq = self.take_irq().await?;
            }
            if irq.contains(Irq::CAD_DONE) {
                if irq.contains(Irq::CAD_DETECTED) {
                    self.mode = Mode::Standby;
                    return Ok(CadTx::Busy);
                }
                self.mode = Mode::Tx;
                self.last_irq = Irq::empty();
                return Ok(CadTx::Started);
            }
        }
        self.standby_rc().await?;
        Err(Error::CadTimeout)
    }

    async fn standby(&mut self) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        self.standby_rc().await
    }

    async fn rssi_inst(&mut self) -> Result<i16, Self::Error> {
        self.ensure_probed()?;
        let mut b = [0u8; 2];
        self.read(GET_RSSI_INST, &[], &mut b).await?;
        Ok(-i16::from(b[0]))
    }

    async fn set_rx_boosted(&mut self, on: bool) -> Result<(), Self::Error> {
        self.set_rx_boost(on).await
    }

    /// SetSleep with no retention and no 32 kHz clock. NRESET is then held low (ZephCore holds every
    /// radio in reset at power-off), so [`probe`](LoRaChip::probe) is required before the chip is
    /// used again. Held low as well if the chip does not take the command or was never found (the
    /// error says so): it must not draw power while the node is off.
    async fn sleep(&mut self) -> Result<(), Self::Error> {
        let told = match self.ensure_probed() {
            Ok(_) => self.command(SET_SLEEP, &[SLEEP_NONE, 0, 0, 0, 0]).await,
            Err(e) => Err(e),
        };
        self.mode = Mode::Unknown;
        self.hw = None;
        self.cfg = None;
        self.info = None;
        self.reset.set_low().map_err(|_| Error::Pin)?;
        told
    }

    /// Forwards to the inherent [`recalibrate`](Lr2021::recalibrate).
    async fn recalibrate(&mut self) -> Result<(), Self::Error> {
        Lr2021::recalibrate(self).await
    }

    /// GetStatus, a bare read: the chip mode must be RX while the driver receives, the test
    /// ZephCore's `lr20xx_rx_confirmed_live` makes, and likewise after an RX entry that failed. The
    /// status must not name a reset either, in any mode. A silent bus reads as mode 0 or 7. The
    /// chip's settings have no readback here.
    async fn check(&mut self) -> Result<ChipHealth, Self::Error> {
        self.ensure_init()?;
        let st = self.get_status().await?;
        let idle = !matches!(self.mode, Mode::Rx | Mode::Unknown);
        Ok(match st.chip_mode {
            CHIP_MODE_STBY_RC..=CHIP_MODE_TX if st.was_reset => ChipHealth::Reset,
            CHIP_MODE_RX => ChipHealth::Good,
            CHIP_MODE_STBY_RC..=CHIP_MODE_TX if idle => ChipHealth::Good,
            CHIP_MODE_STBY_RC..=CHIP_MODE_TX => ChipHealth::Reset,
            _ => ChipHealth::NoAnswer,
        })
    }

    /// No jammed-AGC fault on this part; drift is handled by
    /// [`recalibrate`](Lr2021::recalibrate) (`image_cal_on_temp`).
    fn cad_base_peak(&self, symbols: u8) -> u8 {
        self.cfg.map_or(0, |c| cad_det_peak(c.sf, symbols))
    }

    fn caps(&self) -> ChipCaps {
        ChipCaps {
            needs_agc_reset: false,
            image_cal_on_temp: true,
            cad_base_peak: self.cad_base_peak(DEFAULT_CAD_SYMBOLS),
            ..ChipCaps::default()
        }
    }
}
