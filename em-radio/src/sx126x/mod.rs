//! Semtech SX1261/SX1262/SX1268 driver.
//!
//! Behaviour follows ZephCore's native Zephyr driver
//! (`patches/zephyr/0003-lora-sx126x-native.patch`): FS fallback, IRQ routing
//! with PREAMBLE_DETECTED and HEADER_ERR polled rather than on DIO1, true
//! continuous RX (SetRx 0xFFFFFF), RX gain re-applied after SetRx, PA/OCP/TX
//! clamp re-asserted before every SetTx, airtime-scaled TX timeout, CAD with
//! the bandwidth-aware detPeak table, warm-sleep AGC reset, and the RSSI/AGC
//! band calibration.
//!
//! The SX126x family members all report the same version string, so
//! [`probe`](LoRaChip::probe) confirms the family from silicon and takes the
//! member ([`LoraChipKind`]) from the constructor (the board's declaration).

mod regs;
mod tables;
#[cfg(test)]
mod tests;

use embassy_futures::select::{Either, select};
use embedded_hal::digital::{InputPin, OutputPin, PinState};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::{Operation, SpiDevice};

use crate::chip::LoRaChip;
use crate::timing::{cad_timeout_ms, ldro_enabled, ms_to_steps24, tx_timeout_ms};
use crate::types::{
    CadParams, CadProbe, CadTx, ChipCaps, ChipHealth, ChipInfo, DcWindow, Irq, LoraChipKind,
    LoraHwCaps, ModemConfig, PaMode, RxMeta, RxRead,
};
use regs::*;
pub use tables::{
    BANDWIDTHS, CAD_PEAK_MAX, CAD_PEAK_MIN, DEFAULT_CAD_DET_MIN, DEFAULT_CAD_SYMBOLS, cad_det_peak,
};

/// Bound on any single BUSY wait. BUSY stuck high is a hardware fault (chip
/// absent, unpowered or hung); the operation fails with
/// [`Error::BusyTimeout`] and is not retried.
pub const BUSY_TIMEOUT_MS: u32 = 100;

/// BUSY high for longer than this means that a duty-cycled chip sleeps. After a command it is high
/// too, but only while the chip works on it.
const BUSY_SETTLE_MS: u32 = 1;

/// NRESET low time; the datasheet minimum is 100 µs.
const RESET_PULSE_US: u32 = 1000;

/// Minimum time in sleep before an NSS wake (DS §13.1.1).
const SLEEP_MIN_US: u32 = 500;

/// Lowest and highest carrier frequency accepted, in Hz.
pub const FREQ_RANGE_HZ: core::ops::RangeInclusive<u32> = 150_000_000..=960_000_000;

/// Which modem parameter was rejected.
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
    /// Outside the chip's PA range or above the board's maximum.
    TxPower,
    /// Zero, or under 12 symbols at SF5/SF6.
    Preamble,
    /// TCXO voltage the chip cannot supply.
    TcxoVoltage,
    /// CAD symbol count not 1, 2, 4, 8 or 16.
    CadSymbols,
}

/// SX126x driver error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<S> {
    /// SPI bus error.
    Spi(S),
    /// A GPIO operation failed.
    Pin,
    /// BUSY did not drop within [`BUSY_TIMEOUT_MS`].
    BusyTimeout,
    /// No SX126x answered: what was read instead.
    NotFound {
        /// GetStatus byte.
        status: u8,
        /// Version-string register contents.
        version: [u8; 16],
    },
    /// The constructor asked for a chip this driver does not handle.
    Unsupported(LoraChipKind),
    /// The board declares a different chip than the driver was built for.
    WrongChip {
        /// What the driver was constructed for.
        expected: LoraChipKind,
        /// What the board declares.
        board: LoraChipKind,
    },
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
    /// The 32 MHz oscillator did not start (device errors attached).
    OscillatorFailed(u16),
    /// CAD_DONE did not arrive in time.
    CadTimeout,
    /// DIO1 rose during CAD without CAD_DONE: the IRQs read instead.
    CadNotDone(Irq),
    /// [`read_rx`](LoRaChip::read_rx) without a preceding RX_DONE.
    NoFrame,
    /// Payload CRC error.
    Crc,
    /// Header error with no valid header (nothing new in the FIFO).
    Header,
    /// Header says the payload has no CRC; MeshCore always sends one.
    HeaderWithoutCrc,
    /// RX_DONE with zero payload length.
    EmptyFrame,
    /// A read came back with a status byte no chip sends (attached): nothing answered.
    NoAnswer(u8),
    /// The chip lost what `init` and `configure` wrote: what OCP or the packet type read instead.
    SettingsLost(u8),
}

/// What the driver believes the chip is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Not yet probed.
    Unknown,
    /// Standby (STDBY_RC) or FS after a fallback.
    Standby,
    /// Continuous receive.
    Rx,
    /// Transmitting.
    Tx,
    /// CAD running.
    Cad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RfPath {
    Off,
    Rx,
    Tx,
}

/// Placeholder for an RX/TX enable line the board does not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NoPin;

impl embedded_hal::digital::ErrorType for NoPin {
    type Error = core::convert::Infallible;
}

impl OutputPin for NoPin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// GPIOs wired to the radio.
#[derive(Debug)]
pub struct Sx126xPins<BUSY, DIO1, RST, RXEN = NoPin, TXEN = NoPin> {
    /// BUSY input.
    pub busy: BUSY,
    /// DIO1 IRQ input.
    pub dio1: DIO1,
    /// NRESET output (high = run).
    pub reset: RST,
    /// RF switch RX enable, high while receiving or running CAD.
    pub rx_en: Option<RXEN>,
    /// RF switch TX enable, high while transmitting.
    pub tx_en: Option<TXEN>,
    /// An external FEM's receive-path select (ZephCore's `lna-bypass-gpios`; the KCT8103L's CTX):
    /// high while transmitting, and in every other state high only while the LNA is switched out
    /// of the receive path ([`Sx126x::set_fem_rx_gain`]). Low routes receive through the LNA.
    /// Never the FEM's chip enable.
    pub lna_bypass: Option<TXEN>,
}

/// SX126x driver. See the module docs.
#[derive(Debug)]
pub struct Sx126x<SPI, BUSY, DIO1, RST, RXEN, TXEN, D> {
    spi: SPI,
    busy: BUSY,
    dio1: DIO1,
    reset: RST,
    rx_en: Option<RXEN>,
    tx_en: Option<TXEN>,
    lna_bypass: Option<TXEN>,
    /// The FEM's LNA is switched out of the receive path (`radio.fem.rxgain off`). Stored
    /// inverted, as ZephCore's `fem_rx_off`, so the default is the LNA in circuit.
    fem_rx_off: bool,
    /// The RF path last selected.
    rf_path: RfPath,
    delay: D,
    expected: LoraChipKind,
    info: Option<ChipInfo>,
    hw: Option<LoraHwCaps>,
    cfg: Option<ModemConfig>,
    mode: Mode,
    rx_boosted: bool,
    sensi_adjust: u8,
    last_irq: Irq,
    /// A `take_irq` read saw HEADER_VALID for the frame in flight. The service takes the
    /// header interrupt on its own (DIO1 rises there and the read clears the flag), so the
    /// frame's RX_DONE|CRC_ERR read no longer carries it; `read_rx_any` folds this back in.
    /// Cleared when the frame ends and wherever `last_irq` is reset.
    header_seen: bool,
    packet_len: Option<u8>,
    /// Packet-status reads redone after a bad status byte or a zero RSSI.
    pkt_status_retries: u32,
    /// Frames delivered with RssiPkt raw 0 after the retry. On the bench this is the chip
    /// saturating on a transmitter next to the antenna (22 dBm at a few centimetres, SNR at its
    /// ceiling), in continuous and duty-cycled RX alike; at 0 dBm the same frames read -17 dBm.
    rssi_zero: u32,
    /// SetRxDutyCycle arguments (rx, sleep in 15.625 us steps) while the driver believes the
    /// chip is cycling; `None` once the driver has left duty cycle or never entered it.
    dc_args: Option<[u8; 6]>,
    /// Times a command knocked the chip out of duty cycle and the driver restarted it.
    dc_heals: u32,
}

/// Whether a status byte (mode bits 6:4, command status bits 3:1) is a usable answer: a known
/// chip mode and not a command timeout (3), processing error (4) or execution failure (5).
fn status_ok(s: u8) -> bool {
    matches!((s >> 4) & 7, 2..=5) && !matches!((s >> 1) & 7, 3..=5)
}

/// A duty-cycle period in the chip's 15.625 us steps, as ZephCore converts it: truncating, at
/// least 1 ms (64 steps), saturated to 24 bits.
fn dc_steps(us: u32) -> u32 {
    (u64::from(us) * 64 / 1000).clamp(64, 0xFF_FFFF) as u32
}

type Res<T, S> = Result<T, Error<S>>;

/// CAD parameters ZephCore uses for a modem configuration: 4 symbols,
/// detMin 10, detPeak from [`cad_det_peak`].
pub fn cad_params_for(cfg: &ModemConfig) -> CadParams {
    CadParams {
        det_peak: cad_det_peak(cfg.sf, cfg.bw_hz, DEFAULT_CAD_SYMBOLS),
        det_min: DEFAULT_CAD_DET_MIN,
        symbols: DEFAULT_CAD_SYMBOLS,
    }
}

impl<SPI, BUSY, DIO1, RST, RXEN, TXEN, D> Sx126x<SPI, BUSY, DIO1, RST, RXEN, TXEN, D>
where
    SPI: SpiDevice,
    BUSY: Wait + InputPin,
    DIO1: Wait,
    RST: OutputPin,
    RXEN: OutputPin,
    TXEN: OutputPin,
    D: DelayNs,
{
    /// A driver for an `expected` chip on `spi`. Touches nothing until
    /// [`probe`](LoRaChip::probe).
    pub fn new(
        spi: SPI,
        pins: Sx126xPins<BUSY, DIO1, RST, RXEN, TXEN>,
        delay: D,
        expected: LoraChipKind,
    ) -> Self {
        Self {
            spi,
            busy: pins.busy,
            dio1: pins.dio1,
            reset: pins.reset,
            rx_en: pins.rx_en,
            tx_en: pins.tx_en,
            lna_bypass: pins.lna_bypass,
            fem_rx_off: false,
            rf_path: RfPath::Off,
            delay,
            expected,
            info: None,
            hw: None,
            cfg: None,
            mode: Mode::Unknown,
            rx_boosted: true,
            sensi_adjust: tables::agc_band_cal(0xFFFF_FFFF).sensi_adjust,
            last_irq: Irq::empty(),
            header_seen: false,
            packet_len: None,
            pkt_status_retries: 0,
            rssi_zero: 0,
            dc_args: None,
            dc_heals: 0,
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

    /// Whether boosted RX gain is selected (default on, as MeshCore's
    /// `SX126X_RX_BOOSTED_GAIN`).
    pub fn rx_boosted_gain(&self) -> bool {
        self.rx_boosted
    }

    /// Select boosted (true) or power-saving RX gain. Applied now if the chip
    /// is initialised, and after every SetRx.
    pub async fn set_rx_boosted_gain(&mut self, boosted: bool) -> Res<(), SPI::Error> {
        self.rx_boosted = boosted;
        if self.hw.is_some() {
            let woke = self.dc_wake(false).await?;
            self.write_rx_gain().await?;
            self.dc_resume(woke).await?;
        }
        Ok(())
    }

    /// Read the device-error register (Table 13-85).
    pub async fn device_errors(&mut self) -> Res<u16, SPI::Error> {
        self.ensure_probed()?;
        let woke = self.dc_wake(false).await?;
        let mut b = [0u8; 2];
        self.read_command(GET_DEVICE_ERRORS, &mut b).await?;
        self.dc_resume(woke).await?;
        Ok(u16::from_be_bytes(b))
    }

    /// Read the GetStatus byte (chip mode in bits 6:4, command status 3:1).
    pub async fn status(&mut self) -> Res<u8, SPI::Error> {
        self.ensure_probed()?;
        let woke = self.dc_wake(false).await?;
        let status = self.get_status().await?;
        self.dc_resume(woke).await?;
        Ok(status)
    }

    /// Give the bus and pins back.
    pub fn release(self) -> (SPI, Sx126xPins<BUSY, DIO1, RST, RXEN, TXEN>, D) {
        (
            self.spi,
            Sx126xPins {
                busy: self.busy,
                dio1: self.dio1,
                reset: self.reset,
                rx_en: self.rx_en,
                tx_en: self.tx_en,
                lna_bypass: self.lna_bypass,
            },
            self.delay,
        )
    }

    // --- preconditions -------------------------------------------------

    fn ensure_probed(&self) -> Res<ChipInfo, SPI::Error> {
        self.info.ok_or(Error::NotProbed)
    }

    fn ensure_init(&self) -> Res<(ChipInfo, LoraHwCaps), SPI::Error> {
        let info = self.ensure_probed()?;
        let hw = self.hw.ok_or(Error::NotInitialized)?;
        Ok((info, hw))
    }

    fn ensure_configured(&self) -> Res<(ChipInfo, ModemConfig), SPI::Error> {
        let (info, _) = self.ensure_init()?;
        let cfg = self.cfg.ok_or(Error::NotConfigured)?;
        Ok((info, cfg))
    }

    // --- bus primitives --------------------------------------------------

    async fn wait_busy(&mut self) -> Res<(), SPI::Error> {
        if self.busy_falls(BUSY_TIMEOUT_MS).await? {
            Ok(())
        } else {
            Err(Error::BusyTimeout)
        }
    }

    /// Whether BUSY is low, or falls within `ms`.
    async fn busy_falls(&mut self, ms: u32) -> Res<bool, SPI::Error> {
        match select(self.busy.wait_for_low(), self.delay.delay_ms(ms)).await {
            Either::First(r) => r.map(|()| true).map_err(|_| Error::Pin),
            Either::Second(()) => Ok(false),
        }
    }

    async fn command(&mut self, op: u8, args: &[u8]) -> Res<(), SPI::Error> {
        self.wait_busy().await?;
        self.spi
            .transaction(&mut [Operation::Write(&[op]), Operation::Write(args)])
            .await
            .map_err(Error::Spi)
    }

    /// Several commands in order. One await for all of them: each await of its own costs flash.
    async fn commands(&mut self, list: &[(u8, &[u8])]) -> Res<(), SPI::Error> {
        for (op, args) in list {
            self.command(*op, args).await?;
        }
        Ok(())
    }

    /// Opcode, NOP (status byte), then `out`.
    async fn read_command(&mut self, op: u8, out: &mut [u8]) -> Res<(), SPI::Error> {
        self.wait_busy().await?;
        self.spi
            .transaction(&mut [Operation::Write(&[op, 0x00]), Operation::Read(out)])
            .await
            .map_err(Error::Spi)
    }

    /// The body of `read_rx` and `read_rx_any`. With `damaged` false a payload CRC error is an
    /// error; with it true the frame is read when the header was valid, announced a payload CRC
    /// and the length is non-zero.
    async fn read_rx_inner(
        &mut self,
        buf: &mut [u8; 255],
        damaged: bool,
    ) -> Result<RxRead, Error<SPI::Error>> {
        self.ensure_configured()?;
        self.dc_wake(false).await?;
        let mut irq = core::mem::take(&mut self.last_irq);
        if !irq.contains(Irq::RX_DONE) {
            return Err(Error::NoFrame);
        }
        // The frame ends here: its header memory does not carry over to the next one. Only the
        // damaged-capable read uses it, so `read_rx` sees exactly what `take_irq` returned.
        if core::mem::take(&mut self.header_seen) && damaged {
            irq |= Irq::HEADER_VALID;
        }
        let [len, offset] = self.read_checked::<2>(GET_RX_BUFFER_STATUS, false).await?;
        let ps = self.read_checked::<3>(GET_PACKET_STATUS, len != 0).await?;
        if len != 0 && ps[0] == 0 {
            self.rssi_zero = self.rssi_zero.wrapping_add(1);
        }
        let crc_err = irq.contains(Irq::CRC_ERR);
        if crc_err && !(damaged && irq.contains(Irq::HEADER_VALID) && len != 0) {
            return Err(Error::Crc);
        }
        if irq.contains(Irq::HEADER_ERR) && !irq.contains(Irq::HEADER_VALID) {
            return Err(Error::Header);
        }
        if len == 0 {
            return Err(Error::EmptyFrame);
        }
        if self.read_register(REG_LORA_RX_HEADER_CRC).await? & LORA_RX_HEADER_CRC_ON == 0 {
            return Err(if crc_err {
                Error::Crc
            } else {
                Error::HeaderWithoutCrc
            });
        }
        self.wait_busy().await?;
        self.spi
            .transaction(&mut [
                Operation::Write(&[READ_BUFFER, offset, 0x00]),
                Operation::Read(&mut buf[..usize::from(len)]),
            ])
            .await
            .map_err(Error::Spi)?;
        let meta = RxMeta {
            len,
            snr_q4: i8::from_be_bytes([ps[1]]),
            rssi_dbm: -(i16::from(ps[0]) / 2),
        };
        Ok(if crc_err {
            RxRead::Damaged(meta)
        } else {
            RxRead::Clean(meta)
        })
    }

    /// `read_command` that also checks the status byte clocked out with the NOP: a read that
    /// landed while the chip was busy or in the wrong mode is repeated once. `zero_bad` also
    /// counts `out[0] == 0` as bad (RssiPkt of 0 beside a received frame).
    async fn read_checked<const N: usize>(
        &mut self,
        op: u8,
        zero_bad: bool,
    ) -> Res<[u8; N], SPI::Error> {
        let mut out = [0u8; N];
        for attempt in 0..2 {
            let mut b = [0u8; 4];
            self.wait_busy().await?;
            self.spi
                .transaction(&mut [Operation::Write(&[op]), Operation::Read(&mut b[..=N])])
                .await
                .map_err(Error::Spi)?;
            out.copy_from_slice(&b[1..=N]);
            if attempt == 0 && (!status_ok(b[0]) || (zero_bad && out[0] == 0)) {
                self.pkt_status_retries = self.pkt_status_retries.wrapping_add(1);
                continue;
            }
            break;
        }
        Ok(out)
    }

    async fn get_status(&mut self) -> Res<u8, SPI::Error> {
        self.wait_busy().await?;
        let mut s = [0u8; 1];
        self.spi
            .transaction(&mut [Operation::Write(&[GET_STATUS]), Operation::Read(&mut s)])
            .await
            .map_err(Error::Spi)?;
        Ok(s[0])
    }

    /// Read `out.len()` registers from `addr` (diagnostics; reads only).
    pub async fn read_registers(&mut self, addr: u16, out: &mut [u8]) -> Res<(), SPI::Error> {
        self.ensure_probed()?;
        let woke = self.dc_wake(false).await?;
        self.read_registers_unchecked(addr, out).await?;
        self.dc_resume(woke).await
    }

    /// Returns the status byte, which the chip clocks out behind the opcode of every command
    /// (as `read_checked` uses it; RadioLib takes the same byte, `statusPos` 1).
    async fn read_registers_unchecked(&mut self, addr: u16, out: &mut [u8]) -> Res<u8, SPI::Error> {
        self.wait_busy().await?;
        let [hi, lo] = addr.to_be_bytes();
        let mut head = [READ_REGISTER, hi, lo, 0x00];
        self.spi
            .transaction(&mut [Operation::TransferInPlace(&mut head), Operation::Read(out)])
            .await
            .map_err(Error::Spi)?;
        Ok(head[1])
    }

    /// Reads registers that are written back changed: an error unless the chip answered, so that
    /// the zeros or ones of a silent bus never end up in a register. One bad answer can be a
    /// glitch: the read is repeated once. Returns the good answer's status byte.
    async fn read_answered(&mut self, addr: u16, out: &mut [u8]) -> Res<u8, SPI::Error> {
        let mut again = true;
        loop {
            let status = self.read_registers_unchecked(addr, out).await?;
            if tables::is_valid_chip_mode(tables::status_chip_mode(status)) {
                return Ok(status);
            }
            if !core::mem::take(&mut again) {
                return Err(Error::NoAnswer(status));
            }
        }
    }

    async fn read_register(&mut self, addr: u16) -> Res<u8, SPI::Error> {
        let mut b = [0u8; 1];
        self.read_registers(addr, &mut b).await?;
        Ok(b[0])
    }

    async fn write_registers(&mut self, addr: u16, data: &[u8]) -> Res<(), SPI::Error> {
        let [hi, lo] = addr.to_be_bytes();
        self.wait_busy().await?;
        self.spi
            .transaction(&mut [
                Operation::Write(&[WRITE_REGISTER, hi, lo]),
                Operation::Write(data),
            ])
            .await
            .map_err(Error::Spi)
    }

    async fn write_register(&mut self, addr: u16, value: u8) -> Res<(), SPI::Error> {
        self.write_registers(addr, &[value]).await
    }

    async fn update_register(&mut self, addr: u16, clear: u8, set: u8) -> Res<(), SPI::Error> {
        // Not generic over a closure: each closure type was its own async state machine.
        let mut v = [0u8; 1];
        self.read_answered(addr, &mut v).await?;
        self.write_register(addr, (v[0] & !clear) | set).await
    }

    async fn clear_irq_raw(&mut self, raw: u16) -> Res<(), SPI::Error> {
        self.command(CLEAR_IRQ_STATUS, &raw.to_be_bytes()).await
    }

    async fn irq_raw(&mut self) -> Res<u16, SPI::Error> {
        self.wait_busy().await?;
        let mut b = [0u8; 3];
        self.spi
            .transaction(&mut [Operation::Write(&[GET_IRQ_STATUS]), Operation::Read(&mut b)])
            .await
            .map_err(Error::Spi)?;
        let [status, hi, lo] = b;
        let raw = u16::from_be_bytes([hi, lo]);
        // IRQs a chip can have are taken whatever the status says: a lost TX_DONE or frame would
        // be worse. No IRQ, or bits no chip sets, count only with a status a chip can send:
        // otherwise a silent bus would pass for an idle channel.
        let sound = raw != 0 && raw & !IRQ_ALL == 0;
        if sound || tables::is_valid_chip_mode(tables::status_chip_mode(status)) {
            Ok(raw & IRQ_ALL)
        } else {
            Err(Error::NoAnswer(status))
        }
    }

    // --- duty cycle ------------------------------------------------------

    /// Whether the chip is in its duty-cycle sleep phase: BUSY high, and not just because of the
    /// command before.
    async fn asleep(&mut self) -> Res<bool, SPI::Error> {
        Ok(!self.busy_falls(BUSY_SETTLE_MS).await?)
    }

    /// Entry-point wake for duty-cycle mode.
    ///
    /// `leave` (callers that reconfigure or command the chip): a raw SetStandby(RC) goes out
    /// without waiting for BUSY. It wakes a sleeping chip (NSS edge) or stops an awake one, so
    /// the chip cannot fall asleep again between this and the caller's commands (each would
    /// stall to the next RX window, and SetSleep/Calibrate are only valid from standby). BUSY is
    /// then awaited, the mode is Standby and duty cycle is no longer tracked.
    ///
    /// Not `leave` (reads and register writes): a sleeping chip is woken with a bare NSS edge (raw
    /// GetStatus) and BUSY awaited, but duty cycle stays tracked: the chip is now in STBY_RC, and
    /// [`dc_resume`](Self::dc_resume) restarts the cycle. An awake chip is left alone. True only for
    /// a chip that is in STBY_RC: in any other state it was awake after all, perhaps with a frame
    /// that a restart of the cycle would cut off.
    async fn dc_wake(&mut self, leave: bool) -> Res<bool, SPI::Error> {
        if self.dc_args.is_none() {
            return Ok(false);
        }
        if leave {
            self.spi
                .transaction(&mut [Operation::Write(&[SET_STANDBY, STANDBY_RC])])
                .await
                .map_err(Error::Spi)?;
            self.wait_busy().await?;
            // A chip that was already waking itself may have dropped the raw one.
            self.standby_rc().await?;
            self.dc_args = None;
        } else if self.asleep().await? {
            self.spi
                .transaction(&mut [Operation::Write(&[GET_STATUS, 0x00])])
                .await
                .map_err(Error::Spi)?;
            let status = self.get_status().await?;
            if tables::status_chip_mode(status) == MODE_STBY_RC {
                self.mode = Mode::Standby;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// After a read-only wake, put the chip back into its cycle at once rather than leave it in
    /// STBY_RC (no RX) until a read notices.
    async fn dc_resume(&mut self, woke: bool) -> Res<(), SPI::Error> {
        match self.dc_args {
            Some(args) if woke => self.dc_rearm(args).await,
            _ => Ok(()),
        }
    }

    /// GetIrqStatus with the status byte: `None` when BUSY stays high (the chip sleeps; a sleeping chip cannot be mid-packet, and talking to it would wake
    /// it). A chip that was waking answers garbage (0xFF, 0x00): the status must be RX or
    /// STBY_RC and not a command error, else BUSY is awaited and the read repeated once; a
    /// second bad answer is `None`. FS is accepted too, but only with a terminal IRQ (RX_DONE,
    /// CRC_ERR or TIMEOUT) pending: `init` sets the fallback mode to FS, so that is where a
    /// duty-cycled chip sits after a packet or a timeout (status 0xC4 with RX_DONE).
    async fn dc_irq_read(&mut self) -> Res<Option<(u8, u16)>, SPI::Error> {
        for attempt in 0..2 {
            if self.asleep().await? {
                return Ok(None);
            }
            let mut b = [0u8; 3];
            self.spi
                .transaction(&mut [Operation::Write(&[GET_IRQ_STATUS]), Operation::Read(&mut b)])
                .await
                .map_err(Error::Spi)?;
            let mode = (b[0] >> 4) & 7;
            let raw = u16::from_be_bytes([b[1], b[2]]);
            let terminal = raw & (IRQ_RX_DONE | IRQ_CRC_ERR | IRQ_TIMEOUT) != 0;
            if status_ok(b[0])
                && (matches!(mode, MODE_STBY_RC | MODE_RX) || (mode == MODE_FS && terminal))
            {
                return Ok(Some((b[0], raw)));
            }
            if attempt == 0 {
                self.wait_busy().await?;
            }
        }
        Ok(None)
    }

    /// Restart the cycle: clear stale IRQs (a leftover PREAMBLE_DETECTED or HEADER_ERR would
    /// read as a parked chip, a leftover HEADER_VALID keeps DIO1 high), then StopTimerOnPreamble
    /// and SetRxDutyCycle again.
    async fn dc_rearm(&mut self, args: [u8; 6]) -> Res<(), SPI::Error> {
        self.reset_irq_state();
        self.commands(&[
            (CLEAR_IRQ_STATUS, &IRQ_ALL.to_be_bytes()),
            (SET_STOP_RX_TIMER_ON_PREAMBLE, &[0x01]),
            (SET_RX_DUTY_CYCLE, &args),
        ])
        .await?;
        self.mode = Mode::Rx;
        Ok(())
    }

    /// Judge a duty-cycle read. A terminal IRQ means the chip left duty cycle by itself, into
    /// the fallback mode (FS) or STBY_RC (the driver stops tracking it). A header error without a valid header is a noise detect: the
    /// cycle is restarted now. A STBY_RC status with no terminal IRQ means a command beat the
    /// chip into sleep and its NSS edge aborted the cycle: restarted too, and counted in
    /// `dc_heals`. Returns whether it restarted (the read is then not trustworthy).
    async fn dc_settle(&mut self, status: u8, raw: u16) -> Res<bool, SPI::Error> {
        let Some(args) = self.dc_args else {
            return Ok(false);
        };
        if raw & (IRQ_RX_DONE | IRQ_CRC_ERR | IRQ_TIMEOUT) != 0 {
            self.dc_args = None;
            self.mode = Mode::Standby;
            return Ok(false);
        }
        if raw & (IRQ_HEADER_ERR | IRQ_HEADER_VALID) == IRQ_HEADER_ERR {
            // Latched until read, so a real packet may have started since the noise: clear the
            // flag only. The watchdog recovers a chip parked in RX, the heal one in STBY_RC.
            self.clear_irq_raw(IRQ_HEADER_ERR).await?;
        }
        if (status >> 4) & 7 != MODE_STBY_RC {
            return Ok(false);
        }
        self.dc_heals = self.dc_heals.wrapping_add(1);
        self.dc_rearm(args).await?;
        Ok(true)
    }

    // --- pins ------------------------------------------------------------

    async fn reset_pulse(&mut self) -> Res<(), SPI::Error> {
        self.reset.set_low().map_err(|_| Error::Pin)?;
        self.delay.delay_us(RESET_PULSE_US).await;
        self.reset.set_high().map_err(|_| Error::Pin)
    }

    fn set_rf_path(&mut self, path: RfPath) -> Res<(), SPI::Error> {
        let rx = PinState::from(path == RfPath::Rx);
        let tx = PinState::from(path == RfPath::Tx);
        if let Some(p) = self.rx_en.as_mut() {
            p.set_state(rx).map_err(|_| Error::Pin)?;
        }
        if let Some(p) = self.tx_en.as_mut() {
            p.set_state(tx).map_err(|_| Error::Pin)?;
        }
        self.rf_path = path;
        self.drive_lna_bypass()
    }

    /// Drives the FEM's receive-path select as ZephCore does, `tx || fem_rx_off`, whatever the
    /// chip enable does.
    fn drive_lna_bypass(&mut self) -> Res<(), SPI::Error> {
        let high = self.rf_path == RfPath::Tx || self.fem_rx_off;
        if let Some(p) = self.lna_bypass.as_mut() {
            p.set_state(PinState::from(high)).map_err(|_| Error::Pin)?;
        }
        Ok(())
    }

    /// Whether the board wires the FEM's receive-path select, so the FEM's LNA can be switched
    /// out of the receive path.
    pub fn fem_rx_gain_supported(&self) -> bool {
        self.lna_bypass.is_some()
    }

    /// Routes receive through the FEM's LNA (`true`, the default) or around it through its
    /// bypass path (`false`), ZephCore's `sx126x_set_fem_rx_enable`. Returns false and changes no
    /// pin on a board without the line (the choice is still kept). Applied at once while
    /// receiving; in TX the line stays high, and every later path change applies it. A bare
    /// GPIO: no SPI.
    pub fn set_fem_rx_gain(&mut self, on: bool) -> bool {
        self.fem_rx_off = !on;
        if self.lna_bypass.is_none() {
            return false;
        }
        if self.rf_path == RfPath::Rx {
            // An `OutputPin` on the MCU does not fail; a failure leaves the line for the next
            // path change.
            let _ = self.drive_lna_bypass();
        }
        true
    }

    /// Whether the FEM's LNA is in the receive path (the last [`set_fem_rx_gain`](Self::set_fem_rx_gain)).
    pub fn fem_rx_gain(&self) -> bool {
        !self.fem_rx_off
    }

    // --- chip operations -------------------------------------------------

    /// Forget the IRQs of the frame in flight, including a remembered valid header.
    fn reset_irq_state(&mut self) {
        self.last_irq = Irq::empty();
        self.header_seen = false;
    }

    async fn standby_rc(&mut self) -> Res<(), SPI::Error> {
        self.command(SET_STANDBY, &[STANDBY_RC]).await?;
        self.header_seen = false;
        self.mode = Mode::Standby;
        Ok(())
    }

    /// Calibrates the blocks in `blocks`. From STDBY_RC only (DS §13.1.12).
    async fn calibrate(&mut self, blocks: u8) -> Res<(), SPI::Error> {
        self.command(CALIBRATE, &[blocks]).await?;
        self.wait_busy().await
    }

    /// Calibrates `blocks` and, once configured, the image rejection, then writes again what a
    /// calibration may reset: the AGC band tunes, the retention list with the strong-signal fix,
    /// the DIO2 switch role and the RX gain.
    async fn calibrate_and_restore(&mut self, blocks: u8) -> Res<(), SPI::Error> {
        let (_, hw) = self.ensure_init()?;
        self.calibrate(blocks).await?;
        // The writes below succeed on a silent bus and on a reset chip too.
        self.verify_packet_type().await?;
        if let Some(cfg) = self.cfg {
            self.calibrate_image(cfg.freq_hz).await?;
            self.apply_agc_band_cal(cfg.freq_hz).await?;
        }
        self.install_retention_list().await?;
        if hw.dio2_rf_switch {
            self.command(SET_DIO2_AS_RF_SWITCH_CTRL, &[0x01]).await?;
        }
        self.write_rx_gain().await
    }

    async fn calibrate_image(&mut self, freq_hz: u32) -> Res<(), SPI::Error> {
        self.command(CALIBRATE_IMAGE, &tables::image_cal_band(freq_hz))
            .await?;
        self.wait_busy().await
    }

    /// Write the whole list of registers that the chip keeps across a warm sleep. Not added to what
    /// is there: the list is empty after a reset, and one misread would put a wrong list back.
    async fn install_retention_list(&mut self) -> Res<(), SPI::Error> {
        // One SX1262 was measured to keep OCP across warm sleep by itself, in the AGC reset and in a
        // duty cycle, as ZephCore says. On a chip where that is wrong, `check` would take every
        // duty-cycled chip for a reset one.
        let three = [REG_RX_GAIN, REG_TX_MODULATION, REG_OCP, 0];
        let four = [
            REG_RX_GAIN,
            REG_TX_MODULATION,
            REG_RX_STRONG_SIGNAL,
            REG_OCP,
        ];
        let (count, regs) = if self.expected == LoraChipKind::Sx1262 {
            (4, four)
        } else {
            (3, three)
        };
        let mut list = [0u8; 1 + 2 * MAX_RETENTION_REGS];
        list[0] = count;
        for (slot, reg) in list[1..].as_chunks_mut::<2>().0.iter_mut().zip(regs) {
            *slot = reg.to_be_bytes();
        }
        self.write_registers(REG_RETENTION_LIST, &list).await?;
        // Set again after it: the list restores it on wake, but a fresh chip or a calibration
        // leaves it clear.
        self.apply_rx_strong_signal_fix().await
    }

    /// SX1262 receive fix for strong nearby signals: clear the undocumented register 0x08A3
    /// (ZephCore 1.19.2 `sx126x_apply_heltec_rx_patch`). The gain then steps down next to a strong
    /// transmitter and recovers, instead of locking at its minimum or overloading the receiver.
    /// Applied with the retention list at init and after a calibration, and at the end of
    /// `configure`, while awake and before the warm sleep.
    ///
    /// The bench feature `rx-fix-8b5` has the earlier fix instead, to compare the two: bit 0 of
    /// 0x08B5 set, its other bits untouched (ZephCore 1.19.0, upstream MeshCore
    /// `SX126X_REGISTER_PATCH`).
    async fn apply_rx_strong_signal_fix(&mut self) -> Res<(), SPI::Error> {
        if self.expected != LoraChipKind::Sx1262 {
            return Ok(());
        }
        #[cfg(not(feature = "rx-fix-8b5"))]
        return self.write_register(REG_RX_STRONG_SIGNAL, 0x00).await;
        #[cfg(feature = "rx-fix-8b5")]
        return self.update_register(REG_RX_STRONG_SIGNAL, 0, 0x01).await;
    }

    async fn apply_agc_band_cal(&mut self, freq_hz: u32) -> Res<(), SPI::Error> {
        let cal = tables::agc_band_cal(freq_hz);
        self.sensi_adjust = cal.sensi_adjust;
        self.update_register(REG_AGC_RSSI_MEAS_CAL_H, 0x1F, cal.rssi_meas_cal_h & 0x1F)
            .await?;
        let [l_hi, l_lo] = REG_AGC_RSSI_MEAS_CAL_L.to_be_bytes();
        let [g_hi, g_lo] = REG_AGC_GFORST_POWTHR.to_be_bytes();
        self.commands(&[
            (WRITE_REGISTER, &[l_hi, l_lo, cal.rssi_meas_cal_l]),
            (WRITE_REGISTER, &[g_hi, g_lo, cal.gforst_powthr]),
        ])
        .await?;
        self.write_registers(REG_AGC_GAIN_TUNE_1_2, &cal.gain_tune)
            .await
    }

    /// The WriteRegister arguments that set the RX gain.
    fn rx_gain_args(&self) -> [u8; 3] {
        let [hi, lo] = REG_RX_GAIN.to_be_bytes();
        let v = tables::rx_gain_byte(self.sensi_adjust, self.rx_boosted);
        [hi, lo, v]
    }

    async fn write_rx_gain(&mut self) -> Res<(), SPI::Error> {
        self.command(WRITE_REGISTER, &self.rx_gain_args()).await
    }

    /// DS §15.1: modulation quality workaround, bit 2 of 0x0889 clear at
    /// 500 kHz, set otherwise.
    async fn apply_tx_modulation_workaround(&mut self, bw_hz: u32) -> Res<(), SPI::Error> {
        self.update_register(
            REG_TX_MODULATION,
            0x04,
            if bw_hz == 500_000 { 0 } else { 0x04 },
        )
        .await
    }

    /// Programs the PA for `dbm`; with `hold` SetTxParams asks for the chip's lowest power
    /// instead. Returns the power byte SetTxParams needs for `dbm` with this PA configuration,
    /// which is not the requested dBm.
    async fn apply_pa(&mut self, kind: LoraChipKind, dbm: i8, hold: bool) -> Res<i8, SPI::Error> {
        let (mode, max_dbm) = self
            .hw
            .map_or((PaMode::Table, i8::MAX), |h| (h.pa_mode, h.max_power_dbm));
        let pa = tables::pa_setting_for(kind, dbm, mode, max_dbm);
        let (power, ramp) = if hold {
            (tables::power_range(kind).0, RAMP_40_US)
        } else {
            (pa.power, RAMP_800_US)
        };
        let [ocp_hi, ocp_lo] = REG_OCP.to_be_bytes();
        self.commands(&[
            (
                SET_PA_CONFIG,
                &[pa.duty_cycle, pa.hp_max, pa.device_sel, PA_LUT],
            ),
            // The HP PA needs 140 mA. SetPaConfig sets that by itself on the SX1262 (0x38, as
            // measured), so this is only for certain. Either way OCP says nothing about an
            // earlier reset from here on.
            (WRITE_REGISTER, &[ocp_hi, ocp_lo, pa.ocp]),
            (SET_TX_PARAMS, &[power.to_be_bytes()[0], ramp]),
        ])
        .await?;
        Ok(pa.power)
    }

    /// Packet parameters for RX, from standby. Also when a full-length frame left the length
    /// right but the chip may still be transmitting it.
    async fn rx_packet_params(&mut self, preamble: u16) -> Res<(), SPI::Error> {
        if self.packet_len == Some(0xFF) && self.mode != Mode::Tx {
            return Ok(());
        }
        if self.mode != Mode::Standby {
            self.standby_rc().await?;
        }
        self.set_packet_params(preamble, 0xFF).await
    }

    /// An error unless OCP is as `init` left it: a chip reset since then has lost its TCXO, RF
    /// switch and IRQ routing too. A wrong value is read once more before it counts. As in
    /// `check`, STBY_XOSC is no answer: a bus stuck at the OCP value reads as it.
    async fn verify_ocp(&mut self, kind: LoraChipKind) -> Res<(), SPI::Error> {
        let mut ocp = [0u8; 1];
        let mut last = Error::NotConfigured;
        for _ in 0..2 {
            let status = self.read_answered(REG_OCP, &mut ocp).await?;
            if tables::status_chip_mode(status) == MODE_STBY_XOSC {
                last = Error::NoAnswer(status);
            } else if ocp[0] == tables::pa_setting(kind, 0).ocp {
                return Ok(());
            } else {
                last = Error::SettingsLost(ocp[0]);
            }
        }
        Err(last)
    }

    /// An error unless the chip answers and is set to LoRa. A reset puts it back to GFSK, and only
    /// `init` and `configure` set the type, so this finds a reset that a transmit has hidden from
    /// OCP, and on the SX1261 too, whose OCP is the reset value. No byte a bus can stick at is both
    /// this type and a valid status. A bad answer is read once more before it counts.
    async fn verify_packet_type(&mut self) -> Res<(), SPI::Error> {
        let mut again = true;
        loop {
            self.wait_busy().await?;
            let mut b = [0u8; 2];
            self.spi
                .transaction(&mut [
                    Operation::Write(&[GET_PACKET_TYPE]),
                    Operation::Read(&mut b),
                ])
                .await
                .map_err(Error::Spi)?;
            let [status, kind] = b;
            let answered = tables::is_valid_chip_mode(tables::status_chip_mode(status));
            if answered && kind == PACKET_TYPE_LORA {
                return Ok(());
            }
            if !core::mem::take(&mut again) {
                return Err(if answered && kind == PACKET_TYPE_GFSK {
                    Error::SettingsLost(kind)
                } else {
                    Error::NoAnswer(status)
                });
            }
        }
    }

    /// An error if the chip does not answer meanwhile, asked twice. `packet_len` is then unknown: a
    /// length taken for set would have the receiver drop every longer frame until the next transmit.
    async fn set_packet_params(&mut self, preamble: u16, len: u8) -> Res<(), SPI::Error> {
        let [p_hi, p_lo] = preamble.to_be_bytes();
        self.packet_len = None;
        let mut again = true;
        loop {
            // Explicit header, CRC on, standard IQ.
            let mut w = [SET_PACKET_PARAMS, p_hi, p_lo, 0x00, len, 0x01, 0x00];
            self.wait_busy().await?;
            self.spi
                .transaction(&mut [Operation::TransferInPlace(&mut w)])
                .await
                .map_err(Error::Spi)?;
            // The status byte comes out behind the opcode.
            let status = w[1];
            if tables::is_valid_chip_mode(tables::status_chip_mode(status)) {
                self.packet_len = Some(len);
                return Ok(());
            }
            if !core::mem::take(&mut again) {
                return Err(Error::NoAnswer(status));
            }
        }
    }
}

impl<SPI, BUSY, DIO1, RST, RXEN, TXEN, D> Sx126x<SPI, BUSY, DIO1, RST, RXEN, TXEN, D>
where
    SPI: SpiDevice,
    BUSY: Wait + InputPin,
    DIO1: Wait,
    RST: OutputPin,
    RXEN: OutputPin,
    TXEN: OutputPin,
    D: DelayNs,
{
    /// One CAD: `true` when activity was detected. With `CAD_ONLY` the chip is left in standby
    /// either way; with `CAD_LBT` it is transmitting when nothing was detected, and the RF path
    /// is still the receive one.
    async fn cad_run(&mut self, p: &CadParams, exit: u8) -> Res<bool, SPI::Error> {
        let (_, cfg) = self.ensure_configured()?;
        self.dc_wake(true).await?;
        let Some(symbols) = tables::cad_symbols_code(p.symbols) else {
            return Err(Error::InvalidConfig(ConfigError::CadSymbols));
        };
        let timeout = cad_timeout_ms(cfg.sf, cfg.bw_hz, p.symbols);
        self.standby_rc().await?;
        self.commands(&[
            (
                SET_CAD_PARAMS,
                &[symbols, p.det_peak, p.det_min, exit, 0, 0, 0],
            ),
            (CLEAR_IRQ_STATUS, &IRQ_ALL.to_be_bytes()),
        ])
        .await?;
        // The last command before the chip may go on air by itself. If it is reset after this, it
        // has forgotten the exit into TX as well.
        self.verify_packet_type().await?;
        self.set_rf_path(RfPath::Rx)?;
        self.command(SET_CAD, &[]).await?;
        // From here on `CAD_LBT` may be transmitting. As `Tx`, `take_irq` leaves the RF path
        // alone at CAD_DONE and a later RX entry does not take the chip for idle.
        self.mode = if exit == CAD_LBT { Mode::Tx } else { Mode::Cad };

        // IRQs were cleared before SetCad, so the one DIO1 edge must be
        // CAD_DONE; anything else is an error, not a reason to wait again.
        let irq = match select(self.dio1.wait_for_high(), self.delay.delay_ms(timeout)).await {
            Either::First(r) => {
                r.map_err(|_| Error::Pin)?;
                Some(self.take_irq().await?)
            }
            Either::Second(()) => None,
        };
        if let Some(irq) = irq
            && irq.contains(Irq::CAD_DONE)
        {
            return Ok(irq.contains(Irq::CAD_DETECTED));
        }
        self.set_rf_path(RfPath::Off)?;
        self.standby_rc().await?;
        Err(irq.map_or(Error::CadTimeout, Error::CadNotDone))
    }

    /// Transmit `data`, after a CAD when `cad` is given. `false`: the CAD found activity,
    /// nothing was sent and the chip is in STDBY_RC. One function for both, as a second one
    /// would double the state machine in flash.
    ///
    /// `CAD_ONLY` ends in STDBY_RC, which switches a DIO3-supplied TCXO off, so a SetTx after it
    /// waits the board's whole start-up time while the verdict ages. `CAD_LBT` goes from a clear
    /// CAD to TX with the oscillator running. The chip starts that TX before the MCU can move a
    /// board's RX/TX enable or FEM lines, so it runs at the chip's lowest power and only holds
    /// the oscillator: it is stopped into STDBY_XOSC, the RF path and the real power are set,
    /// and an explicit SetTx sends the frame from its start.
    ///
    /// That SetTx also re-programs the chip's timeout, which a CAD exit does not after
    /// SetRxDutyCycle, and sends the frame (after the start-up time) if the chip stayed in
    /// standby.
    async fn tx_inner(&mut self, cad: Option<&CadParams>, data: &[u8]) -> Res<bool, SPI::Error> {
        let (info, cfg) = self.ensure_configured()?;
        self.dc_wake(true).await?;
        let len = match u8::try_from(data.len()) {
            Ok(n) if n > 0 => n,
            _ => return Err(Error::InvalidLength(data.len())),
        };
        self.set_rf_path(RfPath::Off)?;
        self.standby_rc().await?;
        self.set_packet_params(cfg.preamble_len, len).await?;
        self.wait_busy().await?;
        self.spi
            .transaction(&mut [
                Operation::Write(&[WRITE_BUFFER, 0x00]),
                Operation::Write(data),
            ])
            .await
            .map_err(Error::Spi)?;
        // Re-assert PA, OCP and power: the chip keeps them in retention RAM,
        // which a disturbed bus can corrupt silently.
        let power = self
            .apply_pa(info.kind, cfg.tx_power_dbm, cad.is_some())
            .await?;
        if info.kind != LoraChipKind::Sx1261 {
            // DS §15.2: TX clamp workaround for the high-power PA.
            self.update_register(REG_TX_CLAMP_CFG, 0, 0x1E).await?;
        }
        self.apply_tx_modulation_workaround(cfg.bw_hz).await?;
        if let Some(p) = cad {
            let busy = self.cad_run(p, CAD_LBT).await?;
            // Clear: end the low-power start before any RF line moves, with the oscillator kept.
            // Busy: the chip is in STDBY_RC by itself; this makes sure of it.
            let standby = if busy { STANDBY_RC } else { STANDBY_XOSC };
            self.command(SET_STANDBY, &[standby]).await?;
            if busy {
                self.mode = Mode::Standby;
                self.set_rf_path(RfPath::Off)?;
                return Ok(false);
            }
        }
        self.set_rf_path(RfPath::Tx)?;
        self.reset_irq_state();
        let steps = ms_to_steps24(tx_timeout_ms(&cfg, data.len()));
        let [_, t2, t1, t0] = steps.to_be_bytes();
        let head: [(u8, &[u8]); 2] = [
            (SET_TX_PARAMS, &[power.to_be_bytes()[0], RAMP_800_US]),
            (CLEAR_IRQ_STATUS, &IRQ_ALL.to_be_bytes()),
        ];
        // Without a CAD the power is already set.
        self.commands(&head[usize::from(cad.is_none())..]).await?;
        // A chip reset by now would send on settings of its own.
        self.verify_packet_type().await?;
        self.command(SET_TX, &[t2, t1, t0]).await?;
        self.mode = Mode::Tx;
        Ok(true)
    }
}

impl<SPI, BUSY, DIO1, RST, RXEN, TXEN, D> LoRaChip for Sx126x<SPI, BUSY, DIO1, RST, RXEN, TXEN, D>
where
    SPI: SpiDevice,
    BUSY: Wait + InputPin,
    DIO1: Wait,
    RST: OutputPin,
    RXEN: OutputPin,
    TXEN: OutputPin,
    D: DelayNs,
{
    type Error = Error<SPI::Error>;

    const HOST_LBT: bool = false;

    fn is_config_refused(e: &Self::Error) -> bool {
        matches!(e, Error::InvalidConfig(_))
    }

    fn error_health(e: &Self::Error) -> ChipHealth {
        match e {
            Error::NoAnswer(_) | Error::BusyTimeout => ChipHealth::NoAnswer,
            Error::SettingsLost(_) => ChipHealth::Reset,
            _ => ChipHealth::Good,
        }
    }

    async fn reset(&mut self) -> Result<(), Self::Error> {
        self.mode = Mode::Unknown;
        self.dc_args = None;
        self.reset_pulse().await?;
        // The chip may have been sending until now.
        self.set_rf_path(RfPath::Off)
    }

    /// Reset pulse (a GPIO, not a bus write), then GetStatus and the version
    /// string register only. Fails with [`Error::NotFound`] unless the string
    /// names an SX126x and the status reports a defined chip mode.
    async fn probe(&mut self) -> Result<ChipInfo, Self::Error> {
        if matches!(self.expected, LoraChipKind::Lr2021 | LoraChipKind::Lr1110) {
            return Err(Error::Unsupported(self.expected));
        }
        self.info = None;
        self.hw = None;
        self.cfg = None;
        self.mode = Mode::Unknown;
        self.dc_args = None;
        self.set_rf_path(RfPath::Off)?;
        self.reset_pulse().await?;
        let status = self.get_status().await?;
        let mut version = [0u8; 16];
        self.read_registers_unchecked(REG_VERSION_STRING, &mut version)
            .await?;
        let mode = tables::status_chip_mode(status);
        if !tables::is_sx126x_version(&version) || !tables::is_valid_chip_mode(mode) {
            return Err(Error::NotFound { status, version });
        }
        let info = ChipInfo {
            kind: self.expected,
            version: tables::version_from_string(&version),
        };
        self.info = Some(info);
        self.mode = Mode::Standby;
        Ok(info)
    }

    async fn init(&mut self, hw: &LoraHwCaps) -> Result<(), Self::Error> {
        let info = self.ensure_probed()?;
        self.dc_wake(true).await?;
        if hw.chip != info.kind {
            return Err(Error::WrongChip {
                expected: info.kind,
                board: hw.chip,
            });
        }
        let tcxo = match hw.tcxo {
            Some(t) => Some((
                tables::tcxo_voltage_code(t.mv)
                    .ok_or(Error::InvalidConfig(ConfigError::TcxoVoltage))?,
                // 15.625 µs steps, rounded up, saturated to 24 bits.
                (u64::from(t.startup_us) * 64).div_ceil(1000).min(0xFF_FFFF) as u32,
            )),
            None => None,
        };
        self.hw = None;
        self.cfg = None;

        self.standby_rc().await?;
        let reg = if hw.regulator_dcdc {
            REGULATOR_DCDC
        } else {
            REGULATOR_LDO
        };
        let [ocp_hi, ocp_lo] = REG_OCP.to_be_bytes();
        let ocp = tables::pa_setting(info.kind, 0).ocp;
        self.commands(&[
            // First, so that `configure` finds it gone if the chip is reset anywhere after it.
            (WRITE_REGISTER, &[ocp_hi, ocp_lo, ocp]),
            (SET_REGULATOR_MODE, &[reg]),
        ])
        .await?;
        if let Some((code, steps)) = tcxo {
            // XOSC_START_ERR is set at POR on TCXO boards: clear, enable the
            // TCXO, recalibrate everything against it, then check.
            let [_, s2, s1, s0] = steps.to_be_bytes();
            self.commands(&[
                (CLEAR_DEVICE_ERRORS, &[0x00, 0x00]),
                (SET_DIO3_AS_TCXO_CTRL, &[code, s2, s1, s0]),
            ])
            .await?;
            self.calibrate(CALIBRATE_ALL).await?;
            let errors = self.device_errors().await?;
            if errors & ERR_XOSC_START != 0 {
                return Err(Error::OscillatorFailed(errors));
            }
        }
        self.commands(&[
            (SET_BUFFER_BASE_ADDRESS, &[0x00, 0x00]),
            (SET_PACKET_TYPE, &[PACKET_TYPE_LORA]),
        ])
        .await?;
        if hw.dio2_rf_switch {
            self.command(SET_DIO2_AS_RF_SWITCH_CTRL, &[0x01]).await?;
        }
        let [m_hi, m_lo] = IRQ_MASK.to_be_bytes();
        let [d_hi, d_lo] = DIO1_MASK.to_be_bytes();
        self.commands(&[
            (SET_RX_TX_FALLBACK_MODE, &[FALLBACK_FS]),
            (SET_DIO_IRQ_PARAMS, &[m_hi, m_lo, d_hi, d_lo, 0, 0, 0, 0]),
        ])
        .await?;
        self.install_retention_list().await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.set_rf_path(RfPath::Off)?;
        self.hw = Some(*hw);
        Ok(())
    }

    async fn configure(&mut self, cfg: &ModemConfig) -> Result<(), Self::Error> {
        let (info, hw) = self.ensure_init()?;
        let invalid = |e| Err(Error::InvalidConfig(e));
        if !FREQ_RANGE_HZ.contains(&cfg.freq_hz) {
            return invalid(ConfigError::Frequency);
        }
        let Some(bw) = tables::bw_code(cfg.bw_hz) else {
            return invalid(ConfigError::Bandwidth);
        };
        if !(5..=12).contains(&cfg.sf) {
            return invalid(ConfigError::SpreadingFactor);
        }
        if !(5..=8).contains(&cfg.cr) {
            return invalid(ConfigError::CodingRate);
        }
        let (lo, hi) = tables::power_range(info.kind);
        if cfg.tx_power_dbm < lo || cfg.tx_power_dbm > hi.min(hw.max_power_dbm) {
            return invalid(ConfigError::TxPower);
        }
        if cfg.preamble_len == 0 || (cfg.sf <= 6 && cfg.preamble_len < 12) {
            return invalid(ConfigError::Preamble);
        }

        self.dc_wake(true).await?;
        self.cfg = None;
        self.set_rf_path(RfPath::Off)?;
        self.standby_rc().await?;
        // `init` has set the type already: other than LoRa, the chip was reset since. On the SX1261
        // only this shows it, as OCP has the reset value there.
        self.verify_packet_type().await?;
        self.command(SET_PACKET_TYPE, &[PACKET_TYPE_LORA]).await?;
        self.calibrate_image(cfg.freq_hz).await?;
        self.command(
            SET_RF_FREQUENCY,
            &tables::rf_freq_word(cfg.freq_hz).to_be_bytes(),
        )
        .await?;
        self.apply_agc_band_cal(cfg.freq_hz).await?;
        let ldro = u8::from(ldro_enabled(cfg.sf, cfg.bw_hz));
        self.command(SET_MODULATION_PARAMS, &[cfg.sf, bw, cfg.cr - 4, ldro])
            .await?;
        self.apply_tx_modulation_workaround(cfg.bw_hz).await?;
        self.write_registers(
            REG_LORA_SYNC_WORD_MSB,
            &tables::sync_word_regs(cfg.sync_word),
        )
        .await?;
        self.set_packet_params(cfg.preamble_len, 0xFF).await?;
        // DS §15.4: with standard IQ, bit 2 of 0x0736 must be set.
        self.update_register(REG_IQ_POLARITY, 0, 0x04).await?;
        // Every write succeeds on a silent bus and on a reset chip too: only a readback tells. OCP
        // has to be read before SetPaConfig, which sets it. The packet type shows a reset since the
        // top of this function.
        self.verify_ocp(info.kind).await?;
        self.apply_pa(info.kind, cfg.tx_power_dbm, false).await?;
        self.write_rx_gain().await?;
        self.apply_rx_strong_signal_fix().await?;
        self.verify_packet_type().await?;
        self.cfg = Some(*cfg);
        Ok(())
    }

    async fn start_rx_continuous(&mut self) -> Result<(), Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        self.dc_wake(true).await?;
        self.rx_packet_params(cfg.preamble_len).await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.reset_irq_state();
        self.set_rf_path(RfPath::Rx)?;
        let [_, t2, t1, t0] = RX_CONTINUOUS.to_be_bytes();
        self.mode = Mode::Rx;
        self.commands(&[
            (SET_RX, &[t2, t1, t0]),
            // Known gain state for the next frame (cheap insurance; DS §9.6
            // documents the loss on warm-start wake only).
            (WRITE_REGISTER, &self.rx_gain_args()),
        ])
        .await
    }

    async fn wait_dio1(&mut self) -> Result<(), Self::Error> {
        self.dio1.wait_for_high().await.map_err(|_| Error::Pin)
    }

    async fn take_irq(&mut self) -> Result<Irq, Self::Error> {
        self.ensure_probed()?;
        let raw = if self.dc_args.is_some() {
            match self.dc_irq_read().await? {
                Some((status, raw)) => {
                    if self.dc_settle(status, raw).await? {
                        return Ok(Irq::empty());
                    }
                    raw
                }
                None => return Ok(Irq::empty()),
            }
        } else {
            self.irq_raw().await?
        };
        if raw != 0 {
            self.clear_irq_raw(raw).await?;
        }
        let irq = tables::irq_from_raw(raw);
        match self.mode {
            Mode::Tx if irq.intersects(Irq::TX_DONE | Irq::TIMEOUT) => {
                self.mode = Mode::Standby;
                self.set_rf_path(RfPath::Off)?;
            }
            Mode::Cad if irq.contains(Irq::CAD_DONE) => {
                self.mode = Mode::Standby;
                self.set_rf_path(RfPath::Off)?;
            }
            _ => {}
        }
        self.last_irq = irq;
        // Remember a valid header across the reads that precede the frame's terminal event.
        // HEADER_ERR alone never sets it. A TIMEOUT ends the frame without a read.
        if irq.contains(Irq::TIMEOUT) {
            self.header_seen = false;
        } else if irq.contains(Irq::HEADER_VALID) {
            self.header_seen = true;
        }
        Ok(irq)
    }

    async fn irq_status(&mut self) -> Result<Irq, Self::Error> {
        self.ensure_probed()?;
        if self.dc_args.is_some() {
            // BUSY high: the chip sleeps between windows and cannot be mid-packet
            // (StopTimerOnPreamble keeps it awake once a preamble is seen). No SPI.
            let Some((status, raw)) = self.dc_irq_read().await? else {
                return Ok(Irq::empty());
            };
            if self.dc_settle(status, raw).await? {
                return Ok(Irq::empty());
            }
            return Ok(tables::irq_from_raw(raw));
        }
        Ok(tables::irq_from_raw(self.irq_raw().await?))
    }

    async fn clear_irq(&mut self, irq: Irq) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        let woke = self.dc_wake(false).await?;
        let raw = tables::irq_to_raw(irq);
        if raw != 0 {
            self.clear_irq_raw(raw).await?;
        }
        self.dc_resume(woke).await?;
        Ok(())
    }

    async fn read_rx(&mut self, buf: &mut [u8; 255]) -> Result<RxMeta, Self::Error> {
        match self.read_rx_inner(buf, false).await? {
            RxRead::Clean(m) | RxRead::Damaged(m) => Ok(m),
        }
    }

    /// As `read_rx`, but a frame whose header was valid and announced a payload CRC, and whose
    /// payload CRC failed, is read out and returned as damaged. The chip leaves the received
    /// bytes in its buffer after a CRC mismatch.
    async fn read_rx_any(&mut self, buf: &mut [u8; 255]) -> Result<RxRead, Self::Error> {
        self.read_rx_inner(buf, true).await
    }

    fn rx_diag(&self) -> (u32, u32) {
        (self.pkt_status_retries, self.rssi_zero)
    }

    async fn cad(&mut self, p: &CadParams) -> Result<bool, Self::Error> {
        self.cad_run(p, CAD_ONLY).await
    }

    /// On an error the chip may be transmitting or in STDBY_XOSC: the caller must call
    /// [`standby`](LoRaChip::standby), as the service does.
    async fn cad_then_tx(&mut self, p: &CadParams, data: &[u8]) -> Result<CadTx, Self::Error> {
        Ok(if self.tx_inner(Some(p), data).await? {
            CadTx::Started
        } else {
            CadTx::Busy
        })
    }

    async fn start_tx(&mut self, data: &[u8]) -> Result<(), Self::Error> {
        self.tx_inner(None, data).await.map(|_| ())
    }

    async fn cad_probe(
        &mut self,
        p: &CadParams,
        rx_timeout_ms: u32,
    ) -> Result<CadProbe, Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        self.dc_wake(true).await?;
        if self.packet_len != Some(0xFF) {
            self.standby_rc().await?;
            self.set_packet_params(cfg.preamble_len, 0xFF).await?;
        }
        if !self.cad_run(p, CAD_ONLY).await? {
            return Ok(CadProbe::Free);
        }
        // CAD_ONLY left the chip in standby: arm the follow-on single RX ourselves, so a
        // terminal IRQ (RX_DONE, CRC_ERR or TIMEOUT) is guaranteed.
        self.reset_irq_state();
        self.set_rf_path(RfPath::Rx)?;
        // StopTimerOnPreamble (set by a duty-cycle entry) would stop this timeout on a false
        // preamble; 0 steps would mean no timeout at all.
        let [_, t2, t1, t0] = ms_to_steps24(rx_timeout_ms).max(1).to_be_bytes();
        self.commands(&[
            (SET_STOP_RX_TIMER_ON_PREAMBLE, &[0x00]),
            (SET_RX, &[t2, t1, t0]),
        ])
        .await?;
        self.mode = Mode::Rx;
        Ok(CadProbe::Busy)
    }

    async fn start_rx_duty_cycle(&mut self, w: &DcWindow) -> Result<bool, Self::Error> {
        let (_, cfg) = self.ensure_configured()?;
        self.dc_wake(true).await?;
        self.rx_packet_params(cfg.preamble_len).await?;
        self.clear_irq_raw(IRQ_ALL).await?;
        self.reset_irq_state();
        self.set_rf_path(RfPath::Rx)?;
        // The gain goes in before the cycle starts (ZephCore). The retention list that keeps it
        // across the chip-internal sleep->RX wakes was installed by `init` and survives them.
        let gain = self.rx_gain_args();
        let [_, r2, r1, r0] = dc_steps(w.rx_us).to_be_bytes();
        let [_, s2, s1, s0] = dc_steps(w.sleep_us).to_be_bytes();
        let args = [r2, r1, r0, s2, s1, s0];
        self.commands(&[
            (WRITE_REGISTER, &gain),
            (SET_STOP_RX_TIMER_ON_PREAMBLE, &[0x01]),
            (SET_RX_DUTY_CYCLE, &args),
        ])
        .await?;
        self.mode = Mode::Rx;
        self.dc_args = Some(args);
        Ok(true)
    }

    async fn dc_parked(&mut self) -> Result<bool, Self::Error> {
        self.ensure_probed()?;
        if self.dc_args.is_none() {
            return Ok(false);
        }
        let Some((status, raw)) = self.dc_irq_read().await? else {
            return Ok(false);
        };
        if self.dc_settle(status, raw).await? {
            return Ok(false);
        }
        Ok((status >> 4) & 7 == MODE_RX
            && raw & IRQ_PREAMBLE_DETECTED != 0
            && raw & IRQ_HEADER_VALID == 0)
    }

    fn dc_heals(&self) -> u32 {
        self.dc_heals
    }

    async fn standby(&mut self) -> Result<(), Self::Error> {
        self.ensure_probed()?;
        self.dc_wake(true).await?;
        self.set_rf_path(RfPath::Off)?;
        self.standby_rc().await
    }

    async fn rssi_inst(&mut self) -> Result<i16, Self::Error> {
        self.ensure_probed()?;
        let woke = self.dc_wake(false).await?;
        let mut b = [0u8; 1];
        self.read_command(GET_RSSI_INST, &mut b).await?;
        self.dc_resume(woke).await?;
        Ok(-(i16::from(b[0]) / 2))
    }

    /// Warm sleep (resets the analog front end), NSS wake, full calibration,
    /// then everything calibration resets: image calibration and the AGC
    /// band tunes for the configured frequency, the retention list, the DIO2
    /// switch role and the RX gain. Leaves the chip in standby.
    async fn agc_reset(&mut self) -> Result<(), Self::Error> {
        self.ensure_init()?;
        self.dc_wake(true).await?;
        self.set_rf_path(RfPath::Off)?;
        self.command(SET_SLEEP, &[SLEEP_WARM_START]).await?;
        self.mode = Mode::Unknown;
        self.delay.delay_us(SLEEP_MIN_US).await;
        // BUSY is high in sleep: wake with a bare NSS edge, not a waited
        // command.
        self.spi
            .transaction(&mut [Operation::Write(&[GET_STATUS, 0x00])])
            .await
            .map_err(Error::Spi)?;
        self.wait_busy().await?;
        self.mode = Mode::Standby;
        self.header_seen = false;
        self.calibrate_and_restore(CALIBRATE_ALL).await
    }

    /// ZephCore `sx126x_recalibrate`: the 64 kHz RC oscillator (the duty-cycle sleep timer) and the
    /// image rejection, both of which drift with temperature. No sleep. Leaves the chip in standby.
    async fn recalibrate(&mut self) -> Result<(), Self::Error> {
        self.ensure_configured()?;
        self.dc_wake(true).await?;
        self.set_rf_path(RfPath::Off)?;
        self.standby_rc().await?;
        self.calibrate_and_restore(CALIBRATE_RC64K).await
    }

    async fn set_rx_boosted(&mut self, on: bool) -> Result<(), Self::Error> {
        self.set_rx_boosted_gain(on).await
    }

    /// Two reads: the status byte must name a chip mode, OCP must hold what `init` wrote, and the
    /// packet type must be LoRa. A cold reset puts OCP back to 60 mA (0x18, ZephCore
    /// `sx126x_hal_configure_tx_params`), which on the SX1262 and SX1268 is not our 0x38. A transmit
    /// that fails halfway may have written OCP again since; the packet type stays GFSK then. In
    /// continuous RX the chip must also report RX: a reset chip sits in STBY_RC. A sleeping chip
    /// is woken and put back into its cycle, as by any other read.
    async fn check(&mut self) -> Result<ChipHealth, Self::Error> {
        let (info, _) = self.ensure_init()?;
        let woke = self.dc_wake(false).await?;
        let mut ocp = [0u8; 1];
        let status = self.read_registers_unchecked(REG_OCP, &mut ocp).await?;
        let lora = self.verify_packet_type().await;
        self.dc_resume(woke).await?;
        let mode = tables::status_chip_mode(status);
        // The driver uses STBY_XOSC only within a transmit; a bus stuck at the OCP value reads as it.
        let expected = if self.mode == Mode::Rx && self.dc_args.is_none() {
            mode == MODE_RX
        } else {
            mode != MODE_STBY_XOSC
        };
        if !tables::is_valid_chip_mode(mode) {
            return Ok(ChipHealth::NoAnswer);
        }
        if !expected || ocp[0] != tables::pa_setting(info.kind, 0).ocp {
            return Ok(ChipHealth::Reset);
        }
        match lora {
            Err(Error::SettingsLost(_)) => Ok(ChipHealth::Reset),
            r => r.map(|()| ChipHealth::Good),
        }
    }

    fn fem_rx_gain_supported(&self) -> bool {
        Sx126x::fem_rx_gain_supported(self)
    }

    fn set_fem_rx_gain(&mut self, on: bool) -> bool {
        Sx126x::set_fem_rx_gain(self, on)
    }

    /// Cold-start sleep (SetSleep 0x00, DS §13.1.1): no retention, wake only by
    /// NSS or reset. The driver forgets `init` and `configure`, so the chip
    /// must be probed and initialised again before any use. NRESET is then
    /// held low (ZephCore holds the radio in reset too: nothing, not even a
    /// stray NSS edge, wakes it), so [`probe`](LoRaChip::probe) is required
    /// before the chip is used again. Held low as well if the chip does not take the command or was
    /// never found (the error says so): it must not draw power while the node is off.
    async fn sleep(&mut self) -> Result<(), Self::Error> {
        let path = self.set_rf_path(RfPath::Off);
        let told = async {
            self.ensure_probed()?;
            self.dc_wake(true).await?;
            self.command(SET_SLEEP, &[SLEEP_COLD_START]).await
        }
        .await;
        self.header_seen = false;
        self.mode = Mode::Unknown;
        self.dc_args = None;
        self.hw = None;
        self.cfg = None;
        self.packet_len = None;
        self.info = None;
        self.reset.set_low().map_err(|_| Error::Pin)?;
        told.and(path)
    }

    fn cad_base_peak(&self, symbols: u8) -> u8 {
        self.cfg.map_or(0, |c| cad_det_peak(c.sf, c.bw_hz, symbols))
    }

    fn caps(&self) -> ChipCaps {
        ChipCaps {
            needs_agc_reset: true,
            image_cal_on_temp: true,
            cad_base_peak: self.cad_base_peak(DEFAULT_CAD_SYMBOLS),
            // SX126X_CAD_PEAK_MIN / SX126X_CAD_PEAK_MAX (ZephCore patch 0003).
            cad_peak_min: 12,
            cad_peak_max: 48,
            dc_wake_us: 1500 + self.hw.and_then(|h| h.tcxo).map_or(0, |t| t.startup_us),
        }
    }
}
