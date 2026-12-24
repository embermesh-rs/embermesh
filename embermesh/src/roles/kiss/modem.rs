//! The KISS state machine (ZephCore `app/KissModem.{h,cpp}`): pure and host-testable.
//!
//! One call to [`KissModem::service`] is one pass of ZephCore's `KissModem::loop()`: flush the
//! output queue, decode every host byte, take one TX state step, flush, send a pending busy
//! error. The role calls it twice per wake, as `main_kiss_modem.cpp` does.
//!
//! The command set is ZephCore's, plus protocol version 2 in MeshCore 1.19's form:
//! `GetCapabilities`, the AGC reset interval (a periodic `RadioCtl::reset_agc`, 4 s steps, 0 to
//! 1020 s, 32 s at power-on), the FEM gains (through `RadioCtl::fem_state`; no current board has
//! a switchable FEM, so a request to change one answers `Unsupported`) and the boosted RX gain.
//! ZephCore 1.18.3 answers the AGC commands with `Unsupported`. The crypto commands use the modem's
//! own identity and are a signing/ECDH oracle for whoever holds the serial port (a
//! deliberate exposure, kept as in ZephCore). What is wiped: the output queue slots once flushed, the receive
//! decoder's buffer after each SETHARDWARE frame, the host read chunk, and the scratch buffers of the crypto
//! commands. Not wiped: the radio's and the console driver's own buffers, and the frame bytes in
//! the USB endpoint FIFO.
//!
//! Differences from ZephCore: REBOOT only raises a flag (the
//! `Driver` reboots after its delay, the OK reply goes out first); GET_CURRENT_RSSI is the radio
//! service's last sample or NO_CALLBACK; GET_RANDOM draws from the platform RNG (the firmware passes a health-tested one); KEY_EXCHANGE
//! with a key that is not a curve point answers INVALID_PARAM (orlp returns a value no one can
//! reproduce).

use core::fmt;

use meshcore::consts::{CIPHER_MAC_SIZE, PUB_KEY_SIZE, SIGNATURE_SIZE};
use meshcore::crypto::{encrypt_then_mac, mac_then_decrypt, sha256_into};
use meshcore::identity::{Identity, LocalIdentity};
use meshcore::kiss::{
    CMD_DATA, CMD_FULLDUPLEX, CMD_PERSISTENCE, CMD_RETURN, CMD_SETHARDWARE, CMD_SLOTTIME,
    CMD_TXDELAY, CMD_TXTAIL, DEFAULT_PERSISTENCE, DEFAULT_SLOTTIME, DEFAULT_TXDELAY,
    HW_CMD_DECRYPT_DATA, HW_CMD_ENCRYPT_DATA, HW_CMD_GET_AIRTIME, HW_CMD_GET_BATTERY,
    HW_CMD_GET_CURRENT_RSSI, HW_CMD_GET_DEVICE_NAME, HW_CMD_GET_IDENTITY, HW_CMD_GET_MCU_TEMP,
    HW_CMD_GET_NOISE_FLOOR, HW_CMD_GET_RADIO, HW_CMD_GET_RANDOM, HW_CMD_GET_SENSORS,
    HW_CMD_GET_SIGNAL_REPORT, HW_CMD_GET_STATS, HW_CMD_GET_TX_POWER, HW_CMD_GET_VERSION,
    HW_CMD_HASH, HW_CMD_IS_CHANNEL_BUSY, HW_CMD_KEY_EXCHANGE, HW_CMD_PING, HW_CMD_REBOOT,
    HW_CMD_SET_RADIO, HW_CMD_SET_SIGNAL_REPORT, HW_CMD_SET_TX_POWER, HW_CMD_SIGN_DATA,
    HW_CMD_VERIFY_SIGNATURE, HW_ERR_ENCRYPT_FAILED, HW_ERR_INVALID_LENGTH, HW_ERR_INVALID_PARAM,
    HW_ERR_MAC_FAILED, HW_ERR_NO_CALLBACK, HW_ERR_TX_BUSY, HW_ERR_UNKNOWN_CMD, HW_RESP_ERROR,
    HW_RESP_OK, HW_RESP_RX_META, HW_RESP_TX_DONE, KISS_FIRMWARE_VERSION,
    KISS_MAX_ENCODED_FRAME_SIZE, KISS_MAX_FRAME_SIZE, KISS_MAX_PACKET_SIZE, KissDecoder, encode,
    encode_hardware, hw_resp,
};
use meshcore::kiss::{
    HW_CAP_AGC_RESET, HW_CAP_FEM_RX_GAIN, HW_CAP_FEM_TX_GAIN, HW_CAP_RX_BOOSTED_GAIN,
    HW_CMD_GET_AGC_RESET_INTERVAL, HW_CMD_GET_CAPABILITIES, HW_CMD_GET_FEM_STATE,
    HW_CMD_GET_RX_BOOSTED_GAIN, HW_CMD_SET_AGC_RESET_INTERVAL, HW_CMD_SET_FEM_STATE,
    HW_CMD_SET_RX_BOOSTED_GAIN, HW_ERR_UNSUPPORTED, HW_FEM_RX_GAIN, HW_FEM_TX_GAIN,
    KISS_AGC_RESET_DEFAULT_SEC, KISS_FEM_OP_QUEUE_DEPTH, agc_reset_interval,
};
use meshcore::radio::{Radio, TxOutcome, TxStartError};
use zeroize::{Zeroize, Zeroizing};

use crate::board::{Board, TelemetryLpp};
use crate::effects::ModemConfig;
use crate::link::Console;
use crate::prefs::{
    NodePrefs, RADIO_FREQ_MAX_MHZ, RADIO_FREQ_MIN_MHZ, RadioKind, radio_bw_valid, radio_freq_valid,
};
use crate::radio_ctl::RadioCtl;
use crate::sign_guard;
use crate::tx_guard::TxGate;

/// Encoded frames the output queue holds (`KISS_TX_FRAME_QUEUE_DEPTH`).
const QUEUE_DEPTH: usize = 2;
/// Bytes read from the host per `Console::read`.
pub(super) const READ_CHUNK: usize = 64;
/// Most reads per [`KissModem::service`] pass, so one pass does a bounded amount of work however
/// fast the host writes (the role runs `service` twice per wake and polls again if input may
/// remain, see [`KissModem::input_may_remain`]).
pub(super) const MAX_READS_PER_PASS: usize = 16;
/// Highest TX power the host can set (`MIN(power, 30)`), as ZephCore: not the board's cap. The
/// radio adapter clamps what it applies to the cap (`BuildDefaults::max_tx_power_dbm`).
const MAX_TX_POWER_DBM: u8 = 30;

/// The TX state machine states (`KissModem::TxState`); all-zero is `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum TxState {
    Idle = 0,
    WaitClear,
    SlotWait,
    Delay,
    Sending,
    DonePending,
}

/// A FEM request waiting for its reply (`FemOp`): FEM replies leave in request order, and a
/// Set waits for a transmission to end. All-zero is a Set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum FemOpKind {
    Set = 0,
    Get,
    /// An error reply; the code is in `value`.
    Error,
}

#[derive(Clone, Copy, Debug)]
struct FemOp {
    kind: FemOpKind,
    /// Set: the gains to change.
    apply: u8,
    /// Set: their new values. Error: the error code.
    value: u8,
    /// Set: the gains were changed, the reply is still to be queued.
    applied: bool,
}

impl FemOp {
    const EMPTY: Self = Self {
        kind: FemOpKind::Set,
        apply: 0,
        value: 0,
        applied: false,
    };
}

/// What the host last set with SET_RADIO / SET_TX_POWER (`_config`); zeros until set.
#[derive(Clone, Copy, Debug, Default)]
struct RadioConfig {
    freq_hz: u32,
    bw_hz: u32,
    sf: u8,
    cr: u8,
    tx_power: u8,
}

/// What one modem call may touch.
pub struct KissIo<'a, R: Radio> {
    /// The radio.
    pub radio: &'a mut R,
    /// The host byte stream (USB CDC).
    pub host: &'a mut dyn Console,
    /// Radio settings (SET_RADIO, current RSSI).
    pub ctl: &'a mut dyn RadioCtl,
    /// Battery, MCU temperature, manufacturer.
    pub board: &'a mut dyn Board,
    /// Random bytes for CSMA and GET_RANDOM.
    pub rng: &'a mut dyn meshcore::rng::Rng,
    /// The modem's own identity (`/kiss/_main.id`).
    pub id: &'a LocalIdentity,
    /// RAM-only prefs.
    pub prefs: &'a mut NodePrefs,
    /// The wrapping ms clock.
    pub now_ms: u32,
}

/// Everything but the receive decoder, so a decoded frame (which borrows the decoder) can be
/// handled with `&mut` access to the rest.
struct Core {
    pending_tx: [u8; KISS_MAX_PACKET_SIZE],
    pending_len: u8,
    has_pending_tx: bool,
    txdelay: u8,
    persistence: u8,
    slottime: u8,
    txtail: u8,
    fullduplex: u8,
    tx_state: TxState,
    tx_timer: u32,
    csma_start: u32,
    config: RadioConfig,
    signal_report: bool,
    bw_max_khz: f32,
    /// The radio, see [`radio_bw_valid`] and [`radio_freq_valid`].
    radio: RadioKind,
    out: [[u8; KISS_MAX_ENCODED_FRAME_SIZE]; QUEUE_DEPTH],
    out_len: [u16; QUEUE_DEPTH],
    out_written: [u16; QUEUE_DEPTH],
    out_head: u8,
    out_tail: u8,
    out_count: u8,
    busy_error_pending: bool,
    tx_done_pending: bool,
    tx_done_result: u8,
    reboot_requested: bool,
    /// The last pass stopped at [`MAX_READS_PER_PASS`] with input possibly left.
    more_input: bool,
    /// The AGC reset interval in seconds (`_agc_reset_interval_sec`); 0 is off.
    agc_interval_s: u16,
    /// When the next AGC reset is due; `None` until the first pass arms it.
    next_agc_ms: Option<u32>,
    /// FEM requests waiting for their reply, a ring from `fem_head`.
    fem_ops: [FemOp; KISS_FEM_OP_QUEUE_DEPTH],
    fem_head: u8,
    fem_count: u8,
}

/// The KISS modem state: decoder, pending TX, parameters, TX state machine and the output
/// queue. All-zero is the initial state (`new` is `const`); [`init_defaults`](Self::init_defaults)
/// sets ZephCore's constructor defaults.
pub struct KissModem {
    rx: KissDecoder,
    core: Core,
}

impl fmt::Debug for KissModem {
    /// State only: the queues can hold signatures and shared secrets, never printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KissModem")
            .field("tx_state", &self.core.tx_state)
            .field("has_pending_tx", &self.core.has_pending_tx)
            .field("queued_frames", &self.core.out_count)
            .finish_non_exhaustive()
    }
}

impl KissModem {
    /// A modem in its all-zero initial state.
    pub const fn new() -> Self {
        Self {
            rx: KissDecoder::new(),
            core: Core {
                pending_tx: [0; KISS_MAX_PACKET_SIZE],
                pending_len: 0,
                has_pending_tx: false,
                txdelay: 0,
                persistence: 0,
                slottime: 0,
                txtail: 0,
                fullduplex: 0,
                tx_state: TxState::Idle,
                tx_timer: 0,
                csma_start: 0,
                config: RadioConfig {
                    freq_hz: 0,
                    bw_hz: 0,
                    sf: 0,
                    cr: 0,
                    tx_power: 0,
                },
                signal_report: false,
                bw_max_khz: 0.0,
                radio: RadioKind::Sx126x,
                out: [[0; KISS_MAX_ENCODED_FRAME_SIZE]; QUEUE_DEPTH],
                out_len: [0; QUEUE_DEPTH],
                out_written: [0; QUEUE_DEPTH],
                out_head: 0,
                out_tail: 0,
                out_count: 0,
                busy_error_pending: false,
                tx_done_pending: false,
                tx_done_result: 0,
                reboot_requested: false,
                more_input: false,
                agc_interval_s: 0,
                next_agc_ms: None,
                fem_ops: [FemOp::EMPTY; KISS_FEM_OP_QUEUE_DEPTH],
                fem_head: 0,
                fem_count: 0,
            },
        }
    }

    /// The constructor defaults of ZephCore's `KissModem` (TXDELAY 50, persistence 63, slot time
    /// 10, tail 0, half duplex, signal report on, radio config zero) and `bw_max_khz`, the upper
    /// bound SET_RADIO accepts (`ZC_RADIO_BW_MAX_KHZ`); then [`reset`](Self::reset).
    pub fn init_defaults(&mut self, bw_max_khz: f32, radio: RadioKind) {
        let c = &mut self.core;
        c.txdelay = DEFAULT_TXDELAY;
        c.persistence = DEFAULT_PERSISTENCE;
        c.slottime = DEFAULT_SLOTTIME;
        c.txtail = 0;
        c.fullduplex = 0;
        c.tx_timer = 0;
        c.csma_start = 0;
        c.config = RadioConfig::default();
        c.signal_report = true;
        c.bw_max_khz = bw_max_khz;
        c.radio = radio;
        c.reboot_requested = false;
        c.agc_interval_s = KISS_AGC_RESET_DEFAULT_SEC;
        self.reset();
    }

    /// ZephCore `begin()`: drops a partial frame, the pending TX and the output queue.
    pub fn reset(&mut self) {
        self.rx.reset();
        let c = &mut self.core;
        c.has_pending_tx = false;
        c.tx_state = TxState::Idle;
        c.fem_head = 0;
        c.fem_count = 0;
        // The first pass arms the next AGC reset one interval ahead (`begin()`).
        c.next_agc_ms = None;
        c.reset_output_queue();
    }

    /// ZephCore `loop()`: flush, decode host bytes, process TX, flush, busy error.
    ///
    /// Difference from ZephCore: host input is not read while the output queue is full (the host
    /// waits in the USB buffer instead of having its replies dropped), and at most
    /// [`MAX_READS_PER_PASS`] reads are decoded per pass.
    pub fn service<R: Radio>(&mut self, io: &mut KissIo<'_, R>) {
        self.core.try_flush(&mut *io.host);
        let mut buf = [0u8; READ_CHUNK];
        self.core.more_input = false;
        for pass in 0..MAX_READS_PER_PASS {
            if usize::from(self.core.out_count) >= QUEUE_DEPTH {
                break;
            }
            let n = io.host.read(&mut buf).min(buf.len());
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                if let Some(frame) = self.rx.push(b) {
                    let hardware = frame.command() == CMD_SETHARDWARE;
                    self.core.process_frame(io, frame.type_byte, frame.data);
                    if hardware {
                        self.rx.wipe();
                    }
                }
            }
            self.core.more_input = pass + 1 == MAX_READS_PER_PASS;
        }
        buf.zeroize();
        self.core.process_tx(io);
        self.core.process_fem_ops(io);
        self.core.maybe_reset_agc(io);
        self.core.try_flush(&mut *io.host);
        self.core.queue_pending_busy_error(&mut *io.host);
    }

    /// A packet came from the radio: queue DATA, then RX_META when signal report is on.
    pub fn on_packet_received<R: Radio>(
        &mut self,
        snr_q4: i8,
        rssi: i8,
        pkt: &[u8],
        io: &mut KissIo<'_, R>,
    ) {
        let c = &mut self.core;
        if c.queue(&mut *io.host, None, CMD_DATA, pkt, true) && c.signal_report {
            let meta = [snr_q4.cast_unsigned(), rssi.cast_unsigned()];
            c.hw(&mut *io.host, HW_RESP_RX_META, &meta, true);
        }
    }

    /// Whether the host output queue is full (stop reading the radio).
    pub fn host_output_backed_up(&self) -> bool {
        self.core.backed_up()
    }

    /// Ms until the next AGC reset, `Some(0)` when due (or not yet armed); `None` while it is
    /// off, or held back by a transmission or by host output (their own events wake the role).
    pub fn ms_until_agc_reset(&self, now_ms: u32) -> Option<u32> {
        let c = &self.core;
        if c.agc_interval_s == 0 || c.tx_state != TxState::Idle || c.backed_up() {
            return None;
        }
        Some(c.next_agc_ms.map_or(0, |t| {
            u32::try_from(t.wrapping_sub(now_ms).cast_signed().max(0)).unwrap_or(0)
        }))
    }

    /// The AGC reset interval in seconds (0 is off).
    pub fn agc_reset_interval_secs(&self) -> u16 {
        self.core.agc_interval_s
    }

    /// Whether the last [`service`](Self::service) pass stopped at its read cap, so host input
    /// may still be waiting: service again soon.
    pub fn input_may_remain(&self) -> bool {
        self.core.more_input
    }

    /// Whether a TX is in flight.
    pub fn is_actually_transmitting(&self) -> bool {
        self.core.tx_state == TxState::Sending
    }

    /// Ms until the TX state machine needs service; `None` waits on an event (the radio's
    /// TX-done, or host output space). `Some(0)` is due now.
    pub fn ms_until_next_tx<R: Radio>(&self, now_ms: u32, radio: &R) -> Option<u32> {
        let c = &self.core;
        let elapsed = now_ms.wrapping_sub(c.tx_timer);
        let wait = match c.tx_state {
            TxState::WaitClear => {
                let slot = if c.slottime == 0 {
                    10
                } else {
                    u32::from(c.slottime) * 10
                };
                return Some(slot - elapsed % slot);
            }
            TxState::SlotWait => u32::from(c.slottime) * 10,
            TxState::Delay => u32::from(c.txdelay) * 10,
            TxState::Sending => {
                let wait = timeout_of(radio.est_airtime_ms(usize::from(c.pending_len)));
                if elapsed >= wait {
                    // The radio is still concluding; its TX-done event follows.
                    return None;
                }
                wait
            }
            TxState::Idle | TxState::DonePending => {
                return (c.has_pending_tx && c.tx_state == TxState::Idle).then_some(0);
            }
        };
        Some(wait.saturating_sub(elapsed))
    }

    /// `(txdelay, persistence, slottime, txtail, fullduplex)`.
    #[cfg(test)]
    pub(super) fn params(&self) -> (u8, u8, u8, u8, u8) {
        let c = &self.core;
        (c.txdelay, c.persistence, c.slottime, c.txtail, c.fullduplex)
    }

    /// Whether every output slot is all zero (nothing left behind after a flush).
    #[cfg(test)]
    pub(super) fn output_is_wiped(&self) -> bool {
        self.core.out.iter().all(|s| s.iter().all(|&b| b == 0))
    }

    /// Whether the host asked for a reboot (clears the request).
    pub fn take_reboot(&mut self) -> bool {
        core::mem::take(&mut self.core.reboot_requested)
    }
}

impl Default for KissModem {
    fn default() -> Self {
        Self::new()
    }
}

/// `est * KISS_TX_TIMEOUT_FACTOR` (`3/2`, evaluated left to right).
fn timeout_of(est_ms: u32) -> u32 {
    est_ms.saturating_mul(3) / 2
}

impl Core {
    /// `isHostOutputBackedUp`.
    fn backed_up(&self) -> bool {
        self.out_count > 0 || self.busy_error_pending || self.tx_done_pending
    }

    /// `maybeResetAgc`: once the interval has passed, with no transmission and no host output
    /// waiting, asks the radio for an AGC reset.
    fn maybe_reset_agc<R: Radio>(&mut self, io: &mut KissIo<'_, R>) {
        if self.agc_interval_s == 0 || self.tx_state != TxState::Idle || self.backed_up() {
            return;
        }
        let period = u32::from(self.agc_interval_s) * 1000;
        let now = io.now_ms;
        let next = *self.next_agc_ms.get_or_insert(now.wrapping_add(period));
        if now.wrapping_sub(next).cast_signed() >= 0 {
            io.ctl.reset_agc();
            self.next_agc_ms = Some(now.wrapping_add(period));
        }
    }

    /// `enqueueFemOp`: more than [`KISS_FEM_OP_QUEUE_DEPTH`] waiting answers `TxBusy` at once.
    fn enqueue_fem<R: Radio>(&mut self, io: &mut KissIo<'_, R>, op: FemOp) {
        if usize::from(self.fem_count) >= KISS_FEM_OP_QUEUE_DEPTH {
            return self.error(&mut *io.host, HW_ERR_TX_BUSY);
        }
        let at =
            (usize::from(self.fem_head) + usize::from(self.fem_count)) % KISS_FEM_OP_QUEUE_DEPTH;
        self.fem_ops[at] = op;
        self.fem_count += 1;
        self.process_fem_ops(io);
    }

    /// `processFemOps`: answers the FEM requests in order. A Set waits until a transmission
    /// has ended (and its TX_DONE is queued); it is all or nothing, so a gain the board cannot
    /// switch answers `Unsupported` and changes nothing. A reply that finds no room in the
    /// output queue waits for the next pass.
    fn process_fem_ops<R: Radio>(&mut self, io: &mut KissIo<'_, R>) {
        while self.fem_count > 0 {
            let head = usize::from(self.fem_head);
            let mut op = self.fem_ops[head];
            if op.kind == FemOpKind::Error {
                if !self.hw(&mut *io.host, HW_RESP_ERROR, &[op.value], false) {
                    return;
                }
            } else {
                if op.kind == FemOpKind::Set && !op.applied {
                    if matches!(self.tx_state, TxState::Sending | TxState::DonePending) {
                        return;
                    }
                    let (caps, _) = io.ctl.fem_state();
                    if op.apply & !caps != 0 {
                        op.kind = FemOpKind::Error;
                        op.value = HW_ERR_UNSUPPORTED;
                        self.fem_ops[head] = op;
                        continue;
                    }
                    for bit in [HW_FEM_RX_GAIN, HW_FEM_TX_GAIN] {
                        if op.apply & bit != 0 {
                            io.ctl.set_fem_gain(bit, op.value & bit != 0);
                        }
                    }
                    op.applied = true;
                    self.fem_ops[head] = op;
                }
                // The state read back, so a gain that failed to change shows its real value.
                let (caps, values) = io.ctl.fem_state();
                if !self.hw(
                    &mut *io.host,
                    hw_resp(HW_CMD_GET_FEM_STATE),
                    &[caps, values],
                    false,
                ) {
                    return;
                }
            }
            self.fem_head = ((head + 1) % KISS_FEM_OP_QUEUE_DEPTH) as u8;
            self.fem_count -= 1;
        }
    }

    fn reset_output_queue(&mut self) {
        // Frames may hold secrets: wipe, not just forget.
        for slot in &mut self.out {
            slot.zeroize();
        }
        self.out_len = [0; QUEUE_DEPTH];
        self.out_written = [0; QUEUE_DEPTH];
        self.out_head = 0;
        self.out_tail = 0;
        self.out_count = 0;
        self.busy_error_pending = false;
        self.tx_done_pending = false;
        self.tx_done_result = 0;
    }

    fn pop_frame(&mut self) {
        let h = usize::from(self.out_head);
        let len = usize::from(self.out_len[h]).min(KISS_MAX_ENCODED_FRAME_SIZE);
        // Signatures, shared secrets and decrypted data leave no copy behind.
        self.out[h][..len].zeroize();
        self.out_head = (self.out_head + 1) % QUEUE_DEPTH as u8;
        self.out_count -= 1;
    }

    /// `tryFlushFrames`: writes what the host has room for; true when the queue is empty.
    fn try_flush(&mut self, host: &mut dyn Console) -> bool {
        while self.out_count > 0 {
            let idx = usize::from(self.out_head);
            let frame_len = self.out_len[idx];
            let mut written = self.out_written[idx];
            if written >= frame_len {
                self.pop_frame();
                continue;
            }
            let room = host.write_room();
            if room == 0 {
                return false;
            }
            let remaining = frame_len - written;
            // `room.min(..)` is at most `remaining`, a u16.
            let chunk = u16::try_from(room.min(usize::from(remaining))).unwrap_or(remaining);
            let (from, to) = (usize::from(written), usize::from(written + chunk));
            host.write(&self.out[idx][from..to]);
            written += chunk;
            self.out_written[idx] = written;
            if written < frame_len {
                return false;
            }
            self.pop_frame();
        }
        true
    }

    /// `queueFrame` / `queueHardwareFrame`: encodes into the next slot, then tries to flush.
    /// `hw` is the SetHardware sub-command, `None` for a plain frame of `type_byte`.
    fn queue(
        &mut self,
        host: &mut dyn Console,
        hw: Option<u8>,
        type_byte: u8,
        data: &[u8],
        mark_busy_error: bool,
    ) -> bool {
        if hw.is_some() && data.len() > KISS_MAX_FRAME_SIZE {
            return false;
        }
        if usize::from(self.out_count) >= QUEUE_DEPTH && !self.try_flush(host) {
            if mark_busy_error {
                self.busy_error_pending = true;
            }
            return false;
        }
        let idx = usize::from(self.out_tail);
        let n = match hw {
            Some(sub) => encode_hardware(sub, data, &mut self.out[idx]),
            None => encode(type_byte, data, &mut self.out[idx]),
        };
        if n == 0 {
            self.out[idx].zeroize();
            return false;
        }
        // `n` is at most KISS_MAX_ENCODED_FRAME_SIZE (1030).
        self.out_len[idx] = u16::try_from(n).unwrap_or(u16::MAX);
        self.out_written[idx] = 0;
        self.out_tail = (self.out_tail + 1) % QUEUE_DEPTH as u8;
        self.out_count += 1;
        self.try_flush(host);
        true
    }

    /// `queueHardwareFrame`.
    fn hw(&mut self, host: &mut dyn Console, sub: u8, data: &[u8], mark_busy_error: bool) -> bool {
        self.queue(host, Some(sub), CMD_SETHARDWARE, data, mark_busy_error)
    }

    /// `writeHardwareFrame`.
    fn reply(&mut self, host: &mut dyn Console, sub: u8, data: &[u8]) {
        self.hw(host, sub, data, true);
    }

    /// `writeHardwareError`.
    fn error(&mut self, host: &mut dyn Console, code: u8) {
        self.reply(host, HW_RESP_ERROR, &[code]);
    }

    fn queue_pending_busy_error(&mut self, host: &mut dyn Console) -> bool {
        if !self.busy_error_pending {
            return true;
        }
        if !self.hw(host, HW_RESP_ERROR, &[HW_ERR_TX_BUSY], false) {
            return false;
        }
        self.busy_error_pending = false;
        true
    }

    fn queue_pending_tx_done(&mut self, host: &mut dyn Console) -> bool {
        if !self.tx_done_pending {
            return true;
        }
        let result = [self.tx_done_result];
        if !self.hw(host, HW_RESP_TX_DONE, &result, false) {
            return false;
        }
        self.tx_done_pending = false;
        true
    }

    fn set_tx_done_pending(&mut self, result: u8) {
        self.tx_done_result = result;
        self.tx_done_pending = true;
        self.tx_state = TxState::DonePending;
    }

    /// `processFrame`.
    fn process_frame<R: Radio>(&mut self, io: &mut KissIo<'_, R>, type_byte: u8, data: &[u8]) {
        if type_byte == CMD_RETURN {
            return;
        }
        let port = (type_byte >> 4) & 0x0F;
        let cmd = type_byte & 0x0F;
        if port != 0 {
            return;
        }
        let first = data.first().copied();
        match cmd {
            CMD_DATA => {
                if !data.is_empty() && data.len() <= KISS_MAX_PACKET_SIZE && !self.has_pending_tx {
                    self.pending_tx[..data.len()].copy_from_slice(data);
                    // At most 255 (checked above).
                    self.pending_len = u8::try_from(data.len()).unwrap_or(u8::MAX);
                    self.has_pending_tx = true;
                } else if self.has_pending_tx {
                    self.error(&mut *io.host, HW_ERR_TX_BUSY);
                }
            }
            CMD_TXDELAY => self.txdelay = first.unwrap_or(self.txdelay),
            CMD_PERSISTENCE => self.persistence = first.unwrap_or(self.persistence),
            CMD_SLOTTIME => self.slottime = first.unwrap_or(self.slottime),
            CMD_TXTAIL => self.txtail = first.unwrap_or(self.txtail),
            CMD_FULLDUPLEX => self.fullduplex = first.unwrap_or(self.fullduplex),
            CMD_SETHARDWARE => {
                if let Some((&sub, rest)) = data.split_first() {
                    self.handle_hardware(io, sub, rest);
                }
            }
            _ => {}
        }
    }

    /// `handleHardwareCommand` and the handlers it dispatches to.
    fn handle_hardware<R: Radio>(&mut self, io: &mut KissIo<'_, R>, sub: u8, data: &[u8]) {
        let len = data.len();
        match sub {
            HW_CMD_GET_IDENTITY => {
                let key = io.id.identity().pub_key;
                self.reply(&mut *io.host, hw_resp(sub), &key);
            }
            HW_CMD_GET_RANDOM => {
                let Some(&n) = data.first() else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                };
                if !(1..=64).contains(&n) {
                    return self.error(&mut *io.host, HW_ERR_INVALID_PARAM);
                }
                let mut buf = Zeroizing::new([0u8; 64]);
                let out = &mut buf[..usize::from(n)];
                io.rng.fill_bytes(out);
                self.reply(&mut *io.host, hw_resp(sub), out);
            }
            HW_CMD_VERIFY_SIGNATURE => {
                if len < PUB_KEY_SIZE + SIGNATURE_SIZE + 1 {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                }
                let (key, rest) = data.split_at(PUB_KEY_SIZE);
                let (sig, msg) = rest.split_at(SIGNATURE_SIZE);
                let ok = match (key.try_into(), sig.try_into()) {
                    (Ok(k), Ok(s)) => Identity::new(k).verify(s, msg),
                    _ => false,
                };
                self.reply(&mut *io.host, hw_resp(sub), &[u8::from(ok)]);
            }
            HW_CMD_SIGN_DATA => {
                if len < 1 {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                }
                if sign_guard::is_reserved(data) {
                    return self.error(&mut *io.host, HW_ERR_INVALID_PARAM);
                }
                let sig = Zeroizing::new(io.id.sign(data));
                self.reply(&mut *io.host, hw_resp(sub), &sig[..]);
            }
            HW_CMD_ENCRYPT_DATA => {
                if len < PUB_KEY_SIZE + 1 {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                }
                let (key, plain) = data.split_at(PUB_KEY_SIZE);
                // ZephCore 1.18.3 (`Utils::encrypt`): at most a packet payload of plaintext;
                // anything longer is ENCRYPT_FAILED.
                if plain.len() > meshcore::consts::MAX_PACKET_PAYLOAD {
                    return self.error(&mut *io.host, HW_ERR_ENCRYPT_FAILED);
                }
                let mut buf = Zeroizing::new([0u8; KISS_MAX_FRAME_SIZE]);
                let n = key
                    .try_into()
                    .map_or(0, |k| encrypt_then_mac(k, &mut buf[..], plain));
                if n > 0 {
                    self.reply(&mut *io.host, hw_resp(sub), &buf[..n]);
                } else {
                    self.error(&mut *io.host, HW_ERR_ENCRYPT_FAILED);
                }
            }
            HW_CMD_DECRYPT_DATA => {
                if len < PUB_KEY_SIZE + CIPHER_MAC_SIZE + 1 {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                }
                let (key, cipher) = data.split_at(PUB_KEY_SIZE);
                let mut buf = Zeroizing::new([0u8; KISS_MAX_FRAME_SIZE]);
                let n = key
                    .try_into()
                    .ok()
                    .and_then(|k| mac_then_decrypt(k, &mut buf[..], cipher))
                    .unwrap_or(0);
                if n > 0 {
                    self.reply(&mut *io.host, hw_resp(sub), &buf[..n]);
                } else {
                    self.error(&mut *io.host, HW_ERR_MAC_FAILED);
                }
            }
            HW_CMD_KEY_EXCHANGE => {
                if len < PUB_KEY_SIZE {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                }
                let secret = data[..PUB_KEY_SIZE]
                    .try_into()
                    .ok()
                    .and_then(|k| io.id.shared_secret(k));
                match secret {
                    Some(s) => self.reply(&mut *io.host, hw_resp(sub), s.as_bytes()),
                    None => self.error(&mut *io.host, HW_ERR_INVALID_PARAM),
                }
            }
            HW_CMD_HASH => {
                if len < 1 {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                }
                let mut h = [0u8; 32];
                sha256_into(&mut h, &[data]);
                self.reply(&mut *io.host, hw_resp(sub), &h);
            }
            HW_CMD_SET_RADIO => self.handle_set_radio(io, data),
            HW_CMD_SET_TX_POWER => {
                let Some(&p) = data.first() else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                };
                self.config.tx_power = p;
                // The radio clamps to the board's limit when it next configures TX.
                let dbm = i8::try_from(p.min(MAX_TX_POWER_DBM)).unwrap_or(i8::MAX);
                io.prefs.tx_power_dbm = dbm;
                io.ctl.set_tx_power(dbm);
                self.reply(&mut *io.host, HW_RESP_OK, &[]);
            }
            HW_CMD_GET_RADIO => {
                let c = self.config;
                let mut b = [0u8; 10];
                b[..4].copy_from_slice(&c.freq_hz.to_le_bytes());
                b[4..8].copy_from_slice(&c.bw_hz.to_le_bytes());
                b[8] = c.sf;
                b[9] = c.cr;
                self.reply(&mut *io.host, hw_resp(sub), &b);
            }
            HW_CMD_GET_TX_POWER => {
                let p = self.config.tx_power;
                self.reply(&mut *io.host, hw_resp(sub), &[p]);
            }
            HW_CMD_GET_VERSION => {
                self.reply(&mut *io.host, hw_resp(sub), &[KISS_FIRMWARE_VERSION, 0]);
            }
            HW_CMD_GET_CURRENT_RSSI => match io.ctl.current_rssi() {
                Some(r) => {
                    let b = i8::try_from(r.clamp(i16::from(i8::MIN), i16::from(i8::MAX)))
                        .unwrap_or(i8::MIN);
                    self.reply(&mut *io.host, hw_resp(sub), &[b.cast_unsigned()]);
                }
                None => self.error(&mut *io.host, HW_ERR_NO_CALLBACK),
            },
            HW_CMD_IS_CHANNEL_BUSY => {
                let busy = u8::from(io.radio.is_receiving());
                self.reply(&mut *io.host, hw_resp(sub), &[busy]);
            }
            HW_CMD_GET_AIRTIME => {
                let Some(&l) = data.first() else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                };
                let at = io.radio.est_airtime_ms(usize::from(l));
                self.reply(&mut *io.host, hw_resp(sub), &at.to_le_bytes());
            }
            HW_CMD_GET_NOISE_FLOOR => {
                let nf = io.radio.noise_floor();
                self.reply(&mut *io.host, hw_resp(sub), &nf.to_le_bytes());
            }
            HW_CMD_GET_STATS => {
                let s = io.radio.stats();
                let mut b = [0u8; 12];
                b[..4].copy_from_slice(&s.recv.to_le_bytes());
                b[4..8].copy_from_slice(&s.sent.to_le_bytes());
                b[8..].copy_from_slice(&s.recv_errors.to_le_bytes());
                self.reply(&mut *io.host, hw_resp(sub), &b);
            }
            HW_CMD_GET_BATTERY => {
                let mv = io.board.battery_mv().unwrap_or(0);
                self.reply(&mut *io.host, hw_resp(sub), &mv.to_le_bytes());
            }
            HW_CMD_PING => self.reply(&mut *io.host, hw_resp(sub), &[]),
            HW_CMD_GET_SENSORS => {
                let Some(&perm) = data.first() else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                };
                let mut lpp = TelemetryLpp::new();
                if io.board.query_sensors(perm, &mut lpp) {
                    self.reply(&mut *io.host, hw_resp(sub), lpp.as_bytes());
                } else {
                    self.reply(&mut *io.host, hw_resp(sub), &[]);
                }
            }
            HW_CMD_GET_MCU_TEMP => match io.board.mcu_temperature_c() {
                Some(t) if !t.is_nan() => {
                    // Truncates toward zero, as the C cast does.
                    let tenths = (t * 10.0) as i16;
                    self.reply(&mut *io.host, hw_resp(sub), &tenths.to_le_bytes());
                }
                _ => self.error(&mut *io.host, HW_ERR_NO_CALLBACK),
            },
            HW_CMD_REBOOT => {
                // OK first; the Driver reboots after its delay so the reply can leave.
                self.reply(&mut *io.host, HW_RESP_OK, &[]);
                self.reboot_requested = true;
            }
            HW_CMD_GET_DEVICE_NAME => {
                let name = io.board.manufacturer();
                self.reply(&mut *io.host, hw_resp(sub), name.as_bytes());
            }
            HW_CMD_SET_SIGNAL_REPORT => {
                let Some(&v) = data.first() else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                };
                self.signal_report = v != 0;
                let on = u8::from(self.signal_report);
                self.reply(&mut *io.host, hw_resp(HW_CMD_GET_SIGNAL_REPORT), &[on]);
            }
            HW_CMD_GET_SIGNAL_REPORT => {
                let on = u8::from(self.signal_report);
                self.reply(&mut *io.host, hw_resp(sub), &[on]);
            }
            HW_CMD_GET_CAPABILITIES => {
                let (fem, _) = io.ctl.fem_state();
                let mut caps = HW_CAP_AGC_RESET;
                if fem & HW_FEM_RX_GAIN != 0 {
                    caps |= HW_CAP_FEM_RX_GAIN;
                }
                if fem & HW_FEM_TX_GAIN != 0 {
                    caps |= HW_CAP_FEM_TX_GAIN;
                }
                if io.ctl.rx_boosted_gain_supported() {
                    caps |= HW_CAP_RX_BOOSTED_GAIN;
                }
                self.reply(&mut *io.host, hw_resp(sub), &caps.to_le_bytes());
            }
            HW_CMD_SET_AGC_RESET_INTERVAL => {
                let [lo, hi, ..] = *data else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                };
                let Some(secs) = agc_reset_interval(u16::from_le_bytes([lo, hi])) else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_PARAM);
                };
                self.agc_interval_s = secs;
                self.next_agc_ms = Some(io.now_ms.wrapping_add(u32::from(secs) * 1000));
                let resp = hw_resp(HW_CMD_GET_AGC_RESET_INTERVAL);
                self.reply(&mut *io.host, resp, &secs.to_le_bytes());
            }
            HW_CMD_GET_AGC_RESET_INTERVAL => {
                let secs = self.agc_interval_s;
                self.reply(&mut *io.host, hw_resp(sub), &secs.to_le_bytes());
            }
            HW_CMD_SET_FEM_STATE => {
                let op = match *data {
                    [apply, value, ..] => FemOp {
                        kind: FemOpKind::Set,
                        apply,
                        value,
                        applied: false,
                    },
                    _ => FemOp {
                        kind: FemOpKind::Error,
                        value: HW_ERR_INVALID_LENGTH,
                        ..FemOp::EMPTY
                    },
                };
                self.enqueue_fem(io, op);
            }
            HW_CMD_GET_FEM_STATE => {
                let op = FemOp {
                    kind: FemOpKind::Get,
                    ..FemOp::EMPTY
                };
                self.enqueue_fem(io, op);
            }
            HW_CMD_SET_RX_BOOSTED_GAIN => {
                let Some(&v) = data.first() else {
                    return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
                };
                if !io.ctl.rx_boosted_gain_supported() {
                    return self.error(&mut *io.host, HW_ERR_UNSUPPORTED);
                }
                // Some radios restart the receiver to apply it: never during a transmission,
                // nor while received frames wait for the host.
                if self.tx_state == TxState::Sending || self.backed_up() {
                    return self.error(&mut *io.host, HW_ERR_TX_BUSY);
                }
                let on = v != 0;
                io.ctl.set_rx_boosted_gain(on);
                io.prefs.rx_boost = u8::from(on);
                let resp = hw_resp(HW_CMD_GET_RX_BOOSTED_GAIN);
                self.reply(&mut *io.host, resp, &[u8::from(on)]);
            }
            HW_CMD_GET_RX_BOOSTED_GAIN => {
                if !io.ctl.rx_boosted_gain_supported() {
                    return self.error(&mut *io.host, HW_ERR_UNSUPPORTED);
                }
                let on = u8::from(io.prefs.rx_boost != 0);
                self.reply(&mut *io.host, hw_resp(sub), &[on]);
            }
            _ => self.error(&mut *io.host, HW_ERR_UNKNOWN_CMD),
        }
    }

    /// `handleSetRadio`, with ZephCore's range check.
    fn handle_set_radio<R: Radio>(&mut self, io: &mut KissIo<'_, R>, data: &[u8]) {
        let [f0, f1, f2, f3, b0, b1, b2, b3, sf, cr, ..] = *data else {
            return self.error(&mut *io.host, HW_ERR_INVALID_LENGTH);
        };
        let freq_hz = u32::from_le_bytes([f0, f1, f2, f3]);
        let bw_hz = u32::from_le_bytes([b0, b1, b2, b3]);
        let mhz = freq_hz as f32 / 1_000_000.0;
        let khz = bw_hz as f32 / 1000.0;
        // The same checks as ZephCore (the bandwidth must be one the radio has), and the
        // frequency must be one the radio has too.
        if mhz < RADIO_FREQ_MIN_MHZ
            || mhz > RADIO_FREQ_MAX_MHZ
            || !radio_freq_valid(mhz, self.radio)
            || !radio_bw_valid(khz, self.bw_max_khz, self.radio)
            || !(5..=12).contains(&sf)
            || !(5..=8).contains(&cr)
        {
            return self.error(&mut *io.host, HW_ERR_INVALID_PARAM);
        }
        self.config.freq_hz = freq_hz;
        self.config.bw_hz = bw_hz;
        self.config.sf = sf;
        self.config.cr = cr;
        io.prefs.freq = mhz;
        io.prefs.bw = khz;
        io.prefs.sf = sf;
        io.prefs.cr = cr;
        io.ctl.set_modem(ModemConfig {
            freq_mhz: mhz,
            bw_khz: khz,
            sf,
            cr,
        });
        // SET_RADIO is applied at once: the host chose the preset, so transmit is on.
        io.ctl.set_tx_gate(TxGate::Open);
        self.reply(&mut *io.host, HW_RESP_OK, &[]);
    }

    /// The LBT / busy-radio retry of ZephCore: back to CSMA until the wait-clear bound, then
    /// TX_DONE(0).
    fn tx_refused<R: Radio>(&mut self, io: &mut KissIo<'_, R>) {
        let bound = timeout_of(io.radio.est_airtime_ms(KISS_MAX_PACKET_SIZE));
        if io.now_ms.wrapping_sub(self.csma_start) < bound {
            self.tx_timer = io.now_ms;
            self.tx_state = TxState::SlotWait;
        } else {
            self.set_tx_done_pending(0x00);
        }
    }

    /// `processTx`: one state step.
    fn process_tx<R: Radio>(&mut self, io: &mut KissIo<'_, R>) {
        let now = io.now_ms;
        match self.tx_state {
            TxState::Idle => {
                if self.has_pending_tx {
                    self.csma_start = now;
                    self.tx_timer = now;
                    self.tx_state = if self.fullduplex != 0 {
                        TxState::Delay
                    } else {
                        TxState::WaitClear
                    };
                }
            }
            TxState::WaitClear => {
                if !io.radio.is_receiving() {
                    let mut r = [0u8; 1];
                    io.rng.fill_bytes(&mut r);
                    self.tx_timer = now;
                    self.tx_state = if r[0] <= self.persistence {
                        TxState::Delay
                    } else {
                        TxState::SlotWait
                    };
                } else if now.wrapping_sub(self.tx_timer)
                    >= timeout_of(io.radio.est_airtime_ms(KISS_MAX_PACKET_SIZE))
                {
                    self.tx_timer = now;
                    self.tx_state = TxState::Delay;
                }
            }
            TxState::SlotWait => {
                if now.wrapping_sub(self.tx_timer) >= u32::from(self.slottime) * 10 {
                    self.tx_timer = now;
                    self.tx_state = TxState::WaitClear;
                }
            }
            TxState::Delay => {
                if now.wrapping_sub(self.tx_timer) >= u32::from(self.txdelay) * 10 {
                    let len = usize::from(self.pending_len);
                    match io.radio.start_send_raw(&self.pending_tx[..len]) {
                        Ok(()) => {
                            self.tx_timer = now;
                            self.tx_state = TxState::Sending;
                        }
                        // The transmit guard is closed (no SET_RADIO yet): nothing will change
                        // by waiting, so report the failure now (TX_DONE 0) and drop the frame.
                        Err(TxStartError::Blocked) => self.set_tx_done_pending(0x00),
                        Err(_) => self.tx_refused(io),
                    }
                }
            }
            TxState::Sending => {
                // As Dispatcher::loop(): time out only once the radio has concluded; `is_tx_active`
                // is read first because completion is published before it drops.
                let active = io.radio.is_tx_active();
                match io.radio.take_send_outcome() {
                    Some(TxOutcome::Sent { .. }) => {
                        io.radio.on_send_finished();
                        self.set_tx_done_pending(0x01);
                    }
                    Some(TxOutcome::Failed) => {
                        io.radio.on_send_finished();
                        self.set_tx_done_pending(0x00);
                    }
                    Some(TxOutcome::LbtRefused | TxOutcome::Gated) => {
                        // The radio refused after the start: nothing went out.
                        io.radio.on_send_finished();
                        self.tx_refused(io);
                    }
                    None => {
                        let limit =
                            timeout_of(io.radio.est_airtime_ms(usize::from(self.pending_len)));
                        if !active && now.wrapping_sub(self.tx_timer) >= limit {
                            io.radio.on_send_finished();
                            self.set_tx_done_pending(0x00);
                        }
                    }
                }
            }
            TxState::DonePending => {
                if self.queue_pending_tx_done(&mut *io.host) {
                    self.has_pending_tx = false;
                    self.tx_state = TxState::Idle;
                }
            }
        }
    }
}
