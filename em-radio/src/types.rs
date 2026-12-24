//! Chip-independent radio types shared by every driver.

use bitflags::bitflags;

/// LoRa modem parameters, as the mesh configures them.
///
/// `cr` is the coding-rate denominator (5..=8 for 4/5..4/8), `sync_word` the
/// one-byte LoRa sync word in the RadioLib / MeshCore convention (`0x12` is
/// MeshCore's private network, `0x34` LoRaWAN public).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModemConfig {
    /// Carrier frequency in Hz.
    pub freq_hz: u32,
    /// Bandwidth in Hz (one of the chip's discrete values, e.g. 62_500).
    pub bw_hz: u32,
    /// Spreading factor, 5..=12.
    pub sf: u8,
    /// Coding-rate denominator, 5..=8 (4/5 .. 4/8).
    pub cr: u8,
    /// Requested TX power in dBm.
    pub tx_power_dbm: i8,
    /// One-byte LoRa sync word.
    pub sync_word: u8,
    /// Preamble length in symbols.
    pub preamble_len: u16,
}

/// CAD (channel activity detection) thresholds for one CAD run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CadParams {
    /// Correlation peak threshold (`cadDetPeak`).
    pub det_peak: u8,
    /// Minimum correlation floor (`cadDetMin`).
    pub det_min: u8,
    /// Number of symbols to correlate over: 1, 2, 4, 8 or 16.
    pub symbols: u8,
}

/// Result of a successful [`LoRaChip::probe`](crate::LoRaChip::probe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipInfo {
    /// Chip family member, as identified (or as declared by the board when
    /// the silicon cannot tell members apart; see the driver docs).
    pub kind: LoraChipKind,
    /// Silicon/firmware version as reported by the chip.
    pub version: u16,
}

/// LoRa transceiver families the drivers know about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoraChipKind {
    /// Semtech SX1261 (low-power PA, up to +14/+15 dBm).
    Sx1261,
    /// Semtech SX1262 (high-power PA, up to +22 dBm).
    Sx1262,
    /// Semtech SX1268 (high-power PA, 410-810 MHz).
    Sx1268,
    /// Semtech LR2021 (separate driver).
    Lr2021,
    /// Semtech LR1110 (separate driver).
    Lr1110,
}

bitflags! {
    /// Chip-independent interrupt flags.
    ///
    /// Bit positions are this crate's own and do not match any chip
    /// register; drivers translate.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct Irq: u16 {
        /// Transmission finished.
        const TX_DONE = 1 << 0;
        /// A frame was received (check `CRC_ERR` / `HEADER_ERR` alongside).
        const RX_DONE = 1 << 1;
        /// A preamble was detected (fires on noise and foreign traffic).
        const PREAMBLE_DETECTED = 1 << 2;
        /// The sync word matched.
        const SYNC_WORD_VALID = 1 << 3;
        /// A valid explicit header was decoded: a real frame is arriving.
        const HEADER_VALID = 1 << 4;
        /// The explicit header failed its CRC.
        const HEADER_ERR = 1 << 5;
        /// The payload failed its CRC.
        const CRC_ERR = 1 << 6;
        /// A CAD run completed.
        const CAD_DONE = 1 << 7;
        /// The completed CAD run detected LoRa activity.
        const CAD_DETECTED = 1 << 8;
        /// An RX or TX timeout expired.
        const TIMEOUT = 1 << 9;
    }
}

impl Irq {
    /// Events that end the reception of the frame in flight.
    pub const RX_TERMINAL: Irq = Irq::RX_DONE.union(Irq::CRC_ERR).union(Irq::TIMEOUT);
    /// Sticky reception-progress bits; cleared together when the RX-busy gate
    /// releases a stuck state.
    pub const RX_PROGRESS: Irq = Irq::PREAMBLE_DETECTED
        .union(Irq::SYNC_WORD_VALID)
        .union(Irq::HEADER_VALID)
        .union(Irq::HEADER_ERR);
}

/// Answer of [`LoRaChip::check`](crate::LoRaChip::check).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipHealth {
    /// The chip answers and holds its settings, as far as the driver can tell.
    Good,
    /// The driver has no check.
    Unsupported,
    /// Nothing answers: the bus reads zeros, ones or a state no chip has.
    NoAnswer,
    /// A chip answers, but not as it was left: it lost its settings or is not receiving.
    Reset,
}

/// What a chip needs from the layer above, beyond the common trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChipCaps {
    /// The chip can jam its AGC and needs a periodic reset on silence.
    pub needs_agc_reset: bool,
    /// Image calibration should be re-run when the temperature drifts.
    pub image_cal_on_temp: bool,
    /// [`LoRaChip::check`](crate::LoRaChip::check) reads back a setting that a chip reset loses.
    /// Without that, only the chip's own word, its status, tells that it was reset and then put back
    /// into receive.
    pub check_reads_settings: bool,
    /// Base CAD detection peak for the current modem configuration, from
    /// which adaptive CAD offsets are applied, for a 4-symbol CAD (other lengths:
    /// [`LoRaChip::cad_base_peak`](crate::LoRaChip::cad_base_peak)). 0 when not configured.
    pub cad_base_peak: u8,
    /// Driver clamp on the adaptive CAD peak, lower bound; 0 = none.
    pub cad_peak_min: u8,
    /// Driver clamp on the adaptive CAD peak, upper bound; 0 = none.
    pub cad_peak_max: u8,
    /// Time the chip needs to wake from duty-cycle sleep, in microseconds;
    /// 0 = no RX duty cycle. SX126x: 1500 + TCXO startup.
    pub dc_wake_us: u32,
}

/// One RX duty-cycle window: receive for `rx_us`, then sleep for `sleep_us`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DcWindow {
    /// Open-receiver period in microseconds.
    pub rx_us: u32,
    /// Sleep period in microseconds.
    pub sleep_us: u32,
}

/// Result of a calibration CAD probe ([`LoRaChip::cad_probe`](crate::LoRaChip::cad_probe)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CadProbe {
    /// No activity; the chip is back in standby.
    Free,
    /// Activity: the chip is now in single RX with its timeout armed.
    Busy,
    /// The chip cannot probe.
    Unsupported,
}

/// Result of a chip-side CAD-then-TX ([`LoRaChip::cad_then_tx`](crate::LoRaChip::cad_then_tx)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CadTx {
    /// Channel busy: nothing sent, chip in standby (frame may remain in the TX FIFO).
    Busy,
    /// Channel clear: the chip is transmitting; TX_DONE or TIMEOUT follows on DIO1.
    Started,
    /// Not available for this chip or frame (over the timeout ceiling); no command was sent.
    Unsupported,
}

/// TCXO supplied by the radio's DIO3 pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tcxo {
    /// Supply voltage in millivolts (SX126x: 1600, 1700, 1800, 2200, 2400,
    /// 2700, 3000 or 3300).
    pub mv: u16,
    /// Time the TCXO needs to stabilise after power-up, in microseconds.
    pub startup_us: u32,
}

/// How the SX126x power amplifier is configured for a requested TX power.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PaMode {
    /// The measured-optimal table for a bare chip into 50 ohm (every board but one).
    #[default]
    Table,
    /// The board has an external PA behind the chip: fixed paDutyCycle and hpMax, and
    /// the power byte steps with the requested dBm.
    External,
}

/// Board wiring of the LoRa radio.
///
/// Lives in `em-radio` because [`LoRaChip::init`](crate::LoRaChip::init)
/// consumes it; `embermesh::board::BoardCaps` is expected to embed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoraHwCaps {
    /// Chip the board carries.
    pub chip: LoraChipKind,
    /// TCXO on DIO3, if fitted.
    pub tcxo: Option<Tcxo>,
    /// DIO2 drives the RF switch's TX side.
    pub dio2_rf_switch: bool,
    /// The board has MCU-driven RX/TX enable lines (passed to the driver).
    pub rx_tx_enable_pins: bool,
    /// Highest TX power the board's front end allows, in dBm.
    pub max_power_dbm: i8,
    /// The radio's DC-DC regulator is populated (otherwise LDO).
    pub regulator_dcdc: bool,
    /// How the PA is configured; [`PaMode::Table`] unless an external PA follows the chip.
    pub pa_mode: PaMode,
}

/// A frame read from the chip by [`LoRaChip::read_rx_any`](crate::LoRaChip::read_rx_any).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxRead {
    /// A frame that passed its CRC.
    Clean(RxMeta),
    /// A frame whose header was valid but whose payload CRC failed. The bytes may be damaged.
    Damaged(RxMeta),
}

/// Metadata of one received frame: the mesh core's own type, so a frame
/// passes from [`LoRaChip::read_rx`](crate::LoRaChip::read_rx) to
/// `meshcore::radio::Radio::recv_raw` unchanged.
pub use meshcore::radio::RxMeta;
