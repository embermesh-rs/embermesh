//! The mesh task's side of the radio.
//!
//! [`RadioPort`] implements the synchronous [`meshcore::radio::Radio`] over
//! [`RadioShared`]: an RX channel, a TX hand-off buffer, a request word and
//! atomics. It never blocks and never touches the chip; every chip access
//! is a request that the [`RadioService`](crate::service::RadioService)
//! carries out on the radio executor. [`RadioControl`] is the CLI/role handle
//! for settings that are not part of the `Radio` trait.
//!
//! State the service publishes is one service step old when read here. The
//! decisions that need it fresh (the RX-busy gate before a transmit) are
//! taken again by the service, which reports a refusal as
//! [`TxOutcome::Gated`].

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, AtomicI16, AtomicI32, AtomicU8, AtomicU32, Ordering};

use bitflags::bitflags;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::{Radio, RadioStats, RxMeta, TxOutcome, TxStartError};

use crate::cad::{CadConfig, CadState};
use crate::lbt::LbtCounters;
use crate::time_on_air_ms;
use crate::timing::{LBT_CAD_SYMBOLS_MIN, lbt_cad_symbols_for, lbt_slot_ms};
use crate::types::{CadParams, ModemConfig};

/// `RadioShared::last_rssi_inst` before any sample was taken.
pub(crate) const NO_RSSI: i16 = i16::MIN;

/// Frames buffered between the radio service and the mesh task (ZephCore
/// `RX_RING_SIZE`). When full, a new frame is dropped and counted as a
/// receive error.
pub const RX_QUEUE_LEN: usize = 8;

/// Default cadence of noise-floor samples, ms
/// (`CONFIG_ZEPHCORE_NOISE_FLOOR_INTERVAL_MS`).
pub const NOISE_FLOOR_INTERVAL_MS: u32 = 15_000;

/// Retry delay after a noise-floor sample was blocked (busy channel, TX,
/// not in RX), ms (`NOISE_FLOOR_RETRY_MS`).
pub const NOISE_FLOOR_RETRY_MS: u32 = 5_000;

/// Blocked samples in a row before standing down to the next full interval
/// (`NOISE_FLOOR_MAX_RETRIES`).
pub const NOISE_FLOOR_MAX_RETRIES: u8 = 2;

// The chip buffer and the mesh buffer are the same size.
const _: () = assert!(MAX_TRANS_UNIT == 255);

type Cs = CriticalSectionRawMutex;

bitflags! {
    /// What the radio service tells the mesh task.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct RadioEvent: u8 {
        /// A frame (or a receive error) arrived; drain with `recv_raw`.
        const RX = 1 << 0;
        /// A transmission concluded; collect with `take_send_outcome`.
        const TX_DONE = 1 << 1;
        /// A transmission started (the chip is on air); drives the TX LED.
        /// Always followed by [`TX_DONE`](Self::TX_DONE).
        const TX_START = 1 << 2;
    }
}

/// How the radio service wakes the mesh task.
///
/// em-app implements this for its `MeshSignals`, mapping [`RadioEvent::RX`]
/// to `MeshEvent::LORA_RX` and [`RadioEvent::TX_DONE`] to
/// `MeshEvent::TX_DONE`; [`RadioEvent::TX_START`] only lights the TX LED.
/// Called from the radio executor, so it must be
/// cheap and must not block (an accumulating
/// `Signal<CriticalSectionRawMutex, _>` is the intended shape).
pub trait RadioWake: Sync {
    /// Raise `ev` for the mesh task.
    fn wake(&self, ev: RadioEvent);
}

bitflags! {
    /// Work the port asks of the service. Requests coalesce.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub(crate) struct Request: u32 {
        const TX = 1 << 0;
        const RECOVER = 1 << 1;
        const RECONFIGURE = 1 << 2;
        const GATE_POLL = 1 << 3;
        const NOISE_SAMPLE = 1 << 4;
        const MAINTENANCE = 1 << 5;
        const REARM = 1 << 6;
        const RX_GAIN = 1 << 7;
        const SLEEP = 1 << 8;
        const RECALIBRATE = 1 << 9;
        const AGC_RESET = 1 << 10;
        const FEM_RX = 1 << 11;
    }
}

/// One received frame in the RX queue.
pub(crate) struct RxFrame {
    pub(crate) data: [u8; MAX_TRANS_UNIT],
    pub(crate) meta: RxMeta,
}

/// The frame handed to the service by `start_send_raw` or `start_send_raw_no_lbt`.
pub(crate) struct TxFrame {
    pub(crate) data: [u8; MAX_TRANS_UNIT],
    pub(crate) len: usize,
    /// Check the channel (CAD) before sending; the receive gate applies either way.
    pub(crate) lbt: bool,
}

/// The RX queue and the TX frame, kept apart from [`RadioShared`] so that they live in their own
/// all-zero `static` (`.bss`): inside `RadioShared`, which holds a `&dyn` and nonzero defaults,
/// their 2.6 KB of zeros would sit in the flash initialiser image.
///
/// One per radio, in a `static`:
///
/// ```ignore
/// static RADIO_BUFS: RadioBufs = RadioBufs::new();
/// ```
pub struct RadioBufs {
    pub(crate) rx: Channel<Cs, RxFrame, RX_QUEUE_LEN>,
    pub(crate) tx: Mutex<Cs, RefCell<TxFrame>>,
}

impl RadioBufs {
    /// Empty queue and frame. Every byte is zero.
    pub const fn new() -> Self {
        Self {
            rx: Channel::new(),
            tx: Mutex::new(RefCell::new(TxFrame {
                data: [0; MAX_TRANS_UNIT],
                len: 0,
                // False keeps every byte zero; each send sets it.
                lbt: false,
            })),
        }
    }
}

impl Default for RadioBufs {
    fn default() -> Self {
        Self::new()
    }
}

struct DamagedInner {
    full: bool,
    data: [u8; MAX_TRANS_UNIT],
    meta: RxMeta,
}

/// A one-frame side slot for frames whose payload CRC failed. A companion attaches one with
/// [`RadioControl::attach_damaged`] and turns capture on; the frame never enters the RX queue.
///
/// One per radio, in a `static`; every byte is zero, so it lives in `.bss`:
///
/// ```ignore
/// static DAMAGED: DamagedSlot = DamagedSlot::new();
/// ```
pub struct DamagedSlot {
    inner: Mutex<Cs, RefCell<DamagedInner>>,
}

impl DamagedSlot {
    /// An empty slot. Every byte is zero.
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(RefCell::new(DamagedInner {
                full: false,
                data: [0; MAX_TRANS_UNIT],
                meta: RxMeta {
                    len: 0,
                    snr_q4: 0,
                    rssi_dbm: 0,
                },
            })),
        }
    }

    /// Stores a frame; `false` when the slot is still full (the frame is dropped).
    pub(crate) fn put(&self, data: &[u8; MAX_TRANS_UNIT], meta: RxMeta) -> bool {
        self.inner.lock(|c| {
            let mut s = c.borrow_mut();
            if s.full {
                return false;
            }
            s.data = *data;
            s.meta = meta;
            s.full = true;
            true
        })
    }

    fn take(&self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        self.inner.lock(|c| {
            let mut s = c.borrow_mut();
            if !s.full {
                return None;
            }
            s.full = false;
            *buf = s.data;
            Some(s.meta)
        })
    }
}

impl Default for DamagedSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for DamagedSlot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DamagedSlot").finish_non_exhaustive()
    }
}

/// Why RX duty cycle was wanted but continuous RX is in use (ZephCore logs this once, on
/// change; the service logs it once and publishes it for `get radio.active`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DcFallback {
    /// No fallback: duty cycle is not wanted, or it is running.
    #[default]
    None,
    /// The preamble is too short for a guaranteed catch (or the bandwidth is 0).
    PreambleTooShort,
    /// The wake time exceeds the deaf budget.
    WakeOverBudget,
    /// The chip has no duty-cycle RX.
    ChipUnsupported,
}

/// Why the service last reset the radio chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RadioFault {
    /// It never did.
    #[default]
    None,
    /// The chip did not answer, at boot or later.
    NoAnswer,
    /// The chip had lost its settings or left receive: it was reset behind the driver's back.
    ChipReset,
    /// DIO1 announced events, but no IRQ could be read.
    NoIrq,
    /// Calibration CADs did not finish.
    Cad,
    /// Receive could not be started.
    RxStart,
    /// The chip kept failing to take its settings.
    Settings,
    /// Transmits failed in a row, although the chip looked sound.
    Transmit,
}

impl RadioFault {
    /// Plain text for the CLI and the log.
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NoAnswer => "no answer",
            Self::ChipReset => "chip reset",
            Self::NoIrq => "no irq",
            Self::Cad => "cad",
            Self::RxStart => "rx start",
            Self::Settings => "settings",
            Self::Transmit => "tx",
        }
    }

    pub(crate) const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::NoAnswer,
            2 => Self::ChipReset,
            3 => Self::NoIrq,
            4 => Self::Cad,
            5 => Self::RxStart,
            6 => Self::Settings,
            7 => Self::Transmit,
            _ => Self::None,
        }
    }
}

impl DcFallback {
    /// Plain text for the log line (`Debug` output is compiled out of release firmware).
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::PreambleTooShort => "preamble too short",
            Self::WakeOverBudget => "wake time over the deaf budget",
            Self::ChipUnsupported => "chip has no duty-cycle RX",
        }
    }

    pub(crate) const fn to_u8(self) -> u8 {
        self as u8
    }

    pub(crate) const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::PreambleTooShort,
            2 => Self::WakeOverBudget,
            3 => Self::ChipUnsupported,
            _ => Self::None,
        }
    }
}

/// LBT/CAD counters and the parameters of the last CAD run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CadStatus {
    /// Parameters of the last pre-TX CAD; `None` before the first.
    pub last_params: Option<CadParams>,
    /// Pre-TX CAD runs.
    pub runs: u32,
    /// Runs that found the channel busy.
    pub busy: u32,
    /// Runs that failed (chip error or CAD timeout).
    pub errors: u32,
}

/// State shared by [`RadioPort`], [`RadioControl`] and the radio service.
///
/// One per radio, in a `static`:
///
/// ```ignore
/// static RADIO_BUFS: RadioBufs = RadioBufs::new();
/// static RADIO: RadioShared = RadioShared::new(&MESH_SIGNALS, &RADIO_BUFS);
/// ```
///
/// The RX queue ([`RX_QUEUE_LEN`] full frames) and the TX frame are in [`RadioBufs`].
pub struct RadioShared {
    pub(crate) mesh: &'static dyn RadioWake,
    pub(crate) wake: Signal<Cs, ()>,
    pub(crate) requests: AtomicU32,
    pub(crate) bufs: &'static RadioBufs,
    pub(crate) outcome: Mutex<Cs, Cell<Option<TxOutcome>>>,
    pub(crate) modem: Mutex<Cs, Cell<Option<ModemConfig>>>,
    pub(crate) pending_modem: Mutex<Cs, Cell<Option<ModemConfig>>>,
    pub(crate) pending_boost: Mutex<Cs, Cell<Option<bool>>>,
    /// The FEM RX gain to apply (`radio.fem.rxgain`), taken by the service.
    pub(crate) pending_fem_rx: Mutex<Cs, Cell<Option<bool>>>,
    /// The chip's board wires the FEM's receive-path select (set by `radio_split`).
    pub(crate) fem_rx_supported: AtomicBool,
    /// The FEM RX gain last asked for: the LNA in the receive path. On at power-on.
    pub(crate) fem_rx_on: AtomicBool,
    pub(crate) cad_override: Mutex<Cs, Cell<Option<CadParams>>>,
    pub(crate) cad_status: Mutex<Cs, Cell<CadStatus>>,
    /// Adaptive CAD state; the lock is never held across an `.await`.
    pub(crate) cad: Mutex<Cs, RefCell<CadState>>,
    /// Requested symbols of the pre-TX CAD (4, 8 or 16); `lbt_cad_symbols_for` caps it per SF.
    pub(crate) cad_symbols: AtomicU8,
    /// The last reception that ended, written before `rx_end_seq`. One cell, so the pair in it is
    /// always of one reception. `last_rx_start_ms` and `last_rx_end_ms` read it apart: when another
    /// reception ends between the two calls, each answers for its own.
    pub(crate) last_rx: Mutex<Cs, Cell<LastRx>>,
    /// Receptions ended, good or bad, wrapping.
    pub(crate) rx_end_seq: AtomicU32,
    pub(crate) lbt: Mutex<Cs, Cell<LbtCounters>>,
    /// Until when (wrapping ms) a reception still vouches for the last busy verdict; 0 = not
    /// armed.
    pub(crate) lbt_busy_until: AtomicU32,
    /// Interval between noise-floor/probe measurements, ms; 0 = [`NOISE_FLOOR_INTERVAL_MS`].
    pub(crate) measure_interval_ms: AtomicU32,
    /// RX duty cycle wanted (applied at the next RX entry).
    pub(crate) dc_wanted: AtomicBool,
    /// RX duty cycle in effect.
    pub(crate) dc_active: AtomicBool,
    /// Duty-cycle restarts (watchdog and heals).
    pub(crate) dc_restarts: AtomicU32,
    /// DIO1 events with duty cycle running that read back empty; RX was re-entered (a diagnostic).
    pub(crate) dc_empty_reads: AtomicU32,
    /// The chip's own duty-cycle heal count, as of the last RX entry (a diagnostic).
    pub(crate) dc_heals: AtomicU32,
    /// Share of time the receiver is asleep in the running duty cycle, percent (0 when
    /// continuous; a diagnostic).
    pub(crate) dc_off_pct: AtomicU8,
    /// [`DcFallback`] as a `u8`.
    pub(crate) dc_fallback: AtomicU8,
    pub(crate) ready: AtomicBool,
    /// The service has nothing on the air and nothing to do until its next retry or request, so
    /// the CPU may sleep although the radio is not ready.
    pub(crate) resting: AtomicBool,
    /// The chip was put to sleep for power-off ([`RadioControl::sleep`] has completed).
    pub(crate) slept: AtomicBool,
    pub(crate) tx_active: AtomicBool,
    pub(crate) in_recv: AtomicBool,
    pub(crate) rx_busy: AtomicBool,
    pub(crate) noise_floor: AtomicI32,
    /// Latest instantaneous RSSI taken for the noise floor, dBm; [`NO_RSSI`] until the first.
    pub(crate) last_rssi_inst: AtomicI16,
    /// Millisecond stamp (wrapping) of `last_rssi_inst`.
    pub(crate) last_rssi_inst_ms: AtomicU32,
    pub(crate) threshold: AtomicI32,
    pub(crate) floor_requested: AtomicU32,
    pub(crate) floor_landed: AtomicU32,
    pub(crate) recv: AtomicU32,
    pub(crate) recv_errors: AtomicU32,
    pub(crate) sent: AtomicU32,
    /// The transmit gate: frames are accepted only while true. False until a role opens it
    /// ("no preset = no transmit"); receive is never gated.
    pub(crate) tx_open: AtomicBool,
    /// The chip refused the last configuration asked for and runs an older one: nothing is
    /// transmitted until a configuration asked for is applied. Counted with the gate's refusals.
    pub(crate) cfg_refused: AtomicBool,
    /// Chip resets since boot, the one at boot not counted.
    pub(crate) restarts: AtomicU32,
    /// [`RadioFault`] behind the last of them, as a `u8`.
    pub(crate) last_fault: AtomicU8,
    /// Frames refused by the gate.
    pub(crate) tx_blocked: AtomicU32,
    /// Chip diagnostics, see `LoRaChip::rx_diag`.
    pub(crate) pkt_status_retries: AtomicU32,
    pub(crate) rssi_zero: AtomicU32,
    /// The configured chip recalibrates on temperature drift (`ChipCaps::image_cal_on_temp`),
    /// published by the service when it applies a configuration.
    pub(crate) image_cal: AtomicBool,
    /// Recalibrations run since boot.
    pub(crate) recals: AtomicU32,
    /// Recalibration attempts the chip failed.
    pub(crate) recal_failures: AtomicU32,
    /// The companion's damaged-frame slot, once attached.
    pub(crate) dmg_slot: Mutex<Cs, Cell<Option<&'static DamagedSlot>>>,
    /// Capture of payload-CRC-failed frames wanted (needs an attached slot).
    pub(crate) dmg_capture: AtomicBool,
    /// Damaged frames stored in the slot.
    pub(crate) dmg_captured: AtomicU32,
    /// Damaged frames dropped because the slot was full.
    pub(crate) dmg_dropped: AtomicU32,
    /// Percent of clean frames the `dmg-test` bench feature corrupts.
    #[cfg(feature = "dmg-test")]
    pub(crate) dmg_test_pct: AtomicU8,
    /// Clean frames the `dmg-test` bench feature corrupted (not real errors).
    #[cfg(feature = "dmg-test")]
    pub(crate) dmg_test_injected: AtomicU32,
}

impl RadioShared {
    /// Shared state that wakes the mesh task through `mesh`, with its frame buffers in `bufs`.
    pub const fn new(mesh: &'static dyn RadioWake, bufs: &'static RadioBufs) -> Self {
        Self {
            mesh,
            wake: Signal::new(),
            requests: AtomicU32::new(0),
            bufs,
            outcome: Mutex::new(Cell::new(None)),
            modem: Mutex::new(Cell::new(None)),
            pending_modem: Mutex::new(Cell::new(None)),
            pending_boost: Mutex::new(Cell::new(None)),
            pending_fem_rx: Mutex::new(Cell::new(None)),
            fem_rx_supported: AtomicBool::new(false),
            fem_rx_on: AtomicBool::new(true),
            cad_override: Mutex::new(Cell::new(None)),
            cad_status: Mutex::new(Cell::new(CadStatus {
                last_params: None,
                runs: 0,
                busy: 0,
                errors: 0,
            })),
            cad: Mutex::new(RefCell::new(CadState::new())),
            cad_symbols: AtomicU8::new(LBT_CAD_SYMBOLS_MIN),
            last_rx: Mutex::new(Cell::new(LastRx {
                start_ms: 0,
                end_ms: 0,
            })),
            rx_end_seq: AtomicU32::new(0),
            lbt: Mutex::new(Cell::new(LbtCounters {
                clear: 0,
                busy: 0,
                busy_rx: 0,
                err: 0,
                gate: 0,
            })),
            lbt_busy_until: AtomicU32::new(0),
            measure_interval_ms: AtomicU32::new(NOISE_FLOOR_INTERVAL_MS),
            dc_wanted: AtomicBool::new(false),
            dc_active: AtomicBool::new(false),
            dc_restarts: AtomicU32::new(0),
            dc_empty_reads: AtomicU32::new(0),
            dc_heals: AtomicU32::new(0),
            dc_off_pct: AtomicU8::new(0),
            dc_fallback: AtomicU8::new(0),
            ready: AtomicBool::new(false),
            resting: AtomicBool::new(false),
            slept: AtomicBool::new(false),
            tx_active: AtomicBool::new(false),
            in_recv: AtomicBool::new(false),
            rx_busy: AtomicBool::new(false),
            noise_floor: AtomicI32::new(0),
            last_rssi_inst: AtomicI16::new(NO_RSSI),
            last_rssi_inst_ms: AtomicU32::new(0),
            threshold: AtomicI32::new(0),
            floor_requested: AtomicU32::new(0),
            floor_landed: AtomicU32::new(0),
            recv: AtomicU32::new(0),
            recv_errors: AtomicU32::new(0),
            sent: AtomicU32::new(0),
            tx_open: AtomicBool::new(false),
            cfg_refused: AtomicBool::new(false),
            restarts: AtomicU32::new(0),
            last_fault: AtomicU8::new(0),
            tx_blocked: AtomicU32::new(0),
            pkt_status_retries: AtomicU32::new(0),
            rssi_zero: AtomicU32::new(0),
            image_cal: AtomicBool::new(false),
            recals: AtomicU32::new(0),
            recal_failures: AtomicU32::new(0),
            dmg_slot: Mutex::new(Cell::new(None)),
            dmg_capture: AtomicBool::new(false),
            dmg_captured: AtomicU32::new(0),
            dmg_dropped: AtomicU32::new(0),
            #[cfg(feature = "dmg-test")]
            dmg_test_pct: AtomicU8::new(crate::dmg_test::DEFAULT_PCT),
            #[cfg(feature = "dmg-test")]
            dmg_test_injected: AtomicU32::new(0),
        }
    }

    /// Publishes an instantaneous RSSI sample taken at `now`.
    pub(crate) fn publish_rssi_inst(&self, rssi: i16, now: Instant) {
        // Stamp first: a reader that sees the value then sees a stamp at least as new.
        // Truncation is the wrapping millisecond stamp compared with `wrapping_sub`.
        self.last_rssi_inst_ms
            .store(now.as_millis() as u32, Ordering::Relaxed);
        // `NO_RSSI` is reserved for "none": a real reading never reaches it.
        self.last_rssi_inst
            .store(rssi.max(NO_RSSI + 1), Ordering::Release);
    }

    /// Updates the listen-before-talk counters.
    pub(crate) fn count_lbt(&self, f: impl FnOnce(&mut LbtCounters)) {
        self.lbt.lock(|c| {
            let mut v = c.get();
            f(&mut v);
            c.set(v);
        });
    }

    /// A reception ended at `now` (wrapping ms). Its start is not known yet; see
    /// [`note_rx_start`](Self::note_rx_start).
    pub(crate) fn note_rx_end(&self, now: u32) {
        // Counted once per busy verdict, and only within its window.
        let until = self.lbt_busy_until.load(Ordering::Acquire);
        if until != 0
            && self
                .lbt_busy_until
                .compare_exchange(until, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            && not_after(now, until)
        {
            self.count_lbt(|c| c.busy_rx = c.busy_rx.wrapping_add(1));
        }
        // Time before sequence: a reader that sees the new sequence sees its time.
        self.last_rx.lock(|c| {
            c.set(LastRx {
                start_ms: 0,
                end_ms: now.max(1),
            });
        });
        self.rx_end_seq.fetch_add(1, Ordering::AcqRel);
    }

    /// The reception that ended at `now`, already noted, carried a clean frame of `len` bytes: it
    /// began its airtime earlier. This is not another reception, so the sequence stays.
    pub(crate) fn note_rx_start(&self, now: u32, len: u8) {
        let Some(cfg) = self.modem().filter(|_| len != 0) else {
            return;
        };
        let start = now.wrapping_sub(time_on_air_ms(&cfg, usize::from(len)));
        self.last_rx.lock(|c| {
            c.set(LastRx {
                start_ms: start.max(1),
                ..c.get()
            });
        });
    }

    /// The channel check found the channel busy: a reception ending within `window_ms` of `now`
    /// confirms it.
    pub(crate) fn note_lbt_busy(&self, now: u32, window_ms: u32) {
        self.count_lbt(|c| c.busy = c.busy.wrapping_add(1));
        self.lbt_busy_until
            .store(now.wrapping_add(window_ms).max(1), Ordering::Release);
    }

    pub(crate) fn request(&self, r: Request) {
        self.requests.fetch_or(r.bits(), Ordering::AcqRel);
        self.wake.signal(());
    }

    pub(crate) fn take_requests(&self) -> Request {
        Request::from_bits_truncate(self.requests.swap(0, Ordering::AcqRel))
    }

    pub(crate) fn modem(&self) -> Option<ModemConfig> {
        self.modem.lock(Cell::get)
    }

    /// Width of a listen-before-talk slot for the modem in force; 0 before one is configured.
    fn lbt_slot_ms(&self) -> u32 {
        self.modem().map_or(0, |cfg| {
            lbt_slot_ms(cfg.sf, cfg.bw_hz, self.cad_symbols.load(Ordering::Relaxed))
        })
    }

    /// Whether a configuration was asked for that is not the one applied: refused, or not taken
    /// up yet.
    pub(crate) fn off_request(&self) -> bool {
        self.cfg_refused.load(Ordering::Acquire) || self.pending_modem.lock(|p| p.get().is_some())
    }

    /// The measurement interval in force: `measure_interval_ms`, or
    /// [`NOISE_FLOOR_INTERVAL_MS`] when it is 0.
    pub(crate) fn measure_interval(&self) -> u32 {
        match self.measure_interval_ms.load(Ordering::Relaxed) {
            0 => NOISE_FLOOR_INTERVAL_MS,
            ms => ms,
        }
    }
}

impl core::fmt::Debug for RadioShared {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RadioShared")
            .field("ready", &self.ready.load(Ordering::Relaxed))
            .field("tx_active", &self.tx_active.load(Ordering::Relaxed))
            .field("in_recv", &self.in_recv.load(Ordering::Relaxed))
            .field("rx_queued", &self.bufs.rx.len())
            .finish_non_exhaustive()
    }
}

/// SNR demodulation floor per SF7..=SF12, dB (`lora_snr_threshold`).
const SNR_THRESHOLD_DB: [f32; 6] = [-7.5, -10.0, -12.5, -15.0, -17.5, -20.0];

/// Noise-floor sample bookkeeping, in the mesh clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FloorSchedule {
    /// Deadline of the next sample; `None` before the first (due now).
    next: Option<u32>,
    /// Blocked attempts in a row.
    retries: u8,
    /// The request in flight: sequence number and when it was made.
    in_flight: Option<(u32, u32)>,
    seq: u32,
}

/// The mesh task's radio: `meshcore::radio::Radio` over [`RadioShared`].
/// Created by [`radio_split`](crate::radio_split).
#[derive(Debug)]
pub struct RadioPort {
    shared: &'static RadioShared,
    last_rssi: f32,
    last_snr: f32,
    floor: FloorSchedule,
}

impl RadioPort {
    pub(crate) fn new(shared: &'static RadioShared) -> Self {
        Self {
            shared,
            last_rssi: 0.0,
            last_snr: 0.0,
            floor: FloorSchedule::default(),
        }
    }

    /// A control handle for the CLI and roles.
    pub fn control(&self) -> RadioControl {
        RadioControl {
            shared: self.shared,
        }
    }

    /// Hands `frame` to the service; `lbt`: with the channel check.
    fn start_send(&mut self, frame: &[u8], lbt: bool) -> Result<(), TxStartError> {
        let s = self.shared;
        if frame.len() > MAX_TRANS_UNIT {
            return Err(TxStartError::TooLong);
        }
        // The single choke point of every transmission (adverts, floods, repeats, replies, KISS
        // data): a closed gate drops the frame. It is counted, never queued for later.
        if !s.tx_open.load(Ordering::Acquire) || s.cfg_refused.load(Ordering::Acquire) {
            s.tx_blocked.fetch_add(1, Ordering::Relaxed);
            return Err(TxStartError::Blocked);
        }
        if !s.ready.load(Ordering::Acquire) {
            s.count_lbt(|c| c.gate = c.gate.wrapping_add(1));
            return Err(TxStartError::NotReady);
        }
        if s.tx_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            s.count_lbt(|c| c.gate = c.gate.wrapping_add(1));
            return Err(TxStartError::Busy);
        }
        // An uncollected outcome belongs to the previous frame.
        s.outcome.lock(|o| o.set(None));
        s.bufs.tx.lock(|t| {
            let mut t = t.borrow_mut();
            t.data[..frame.len()].copy_from_slice(frame);
            t.len = frame.len();
            t.lbt = lbt;
        });
        s.request(Request::TX);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn shared_requests_for_test(&self) -> Request {
        Request::from_bits_truncate(self.shared.requests.load(Ordering::Acquire))
    }

    /// The next sample deadline, counting a sample that has landed since
    /// the last [`maintenance`](Radio::maintenance) call.
    fn floor_next(&self) -> Option<u32> {
        match self.floor.in_flight {
            Some((seq, at)) if self.shared.floor_landed.load(Ordering::Acquire) == seq => {
                Some(at.wrapping_add(self.shared.measure_interval()))
            }
            _ => self.floor.next,
        }
    }
}

/// Time from `now` to `deadline` on a wrapping millisecond clock; 0 once
/// passed.
fn until(now: u32, deadline: u32) -> u32 {
    let d = deadline.wrapping_sub(now);
    if d > u32::MAX / 2 { 0 } else { d }
}

/// When the last reception began and ended, in wrapping milliseconds. 0 = not known; a time that
/// falls on 0 is kept as 1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LastRx {
    /// The end less the airtime of the decoded frame; 0 until that frame has been read from the chip,
    /// and after a CRC or header error.
    pub(crate) start_ms: u32,
    pub(crate) end_ms: u32,
}

/// Whether `now` is at or before `deadline` on a wrapping millisecond clock.
fn not_after(now: u32, deadline: u32) -> bool {
    deadline.wrapping_sub(now) <= u32::MAX / 2
}

impl Radio for RadioPort {
    /// Drains one frame. With the queue empty and the radio ready, idle and
    /// out of RX (an RX start or DIO1 failure), asks the service to re-enter
    /// RX, as upstream `RadioLibWrapper::recvRaw` retries `startReceive`.
    fn recv_raw(&mut self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        let s = self.shared;
        let Ok(frame) = s.bufs.rx.try_receive() else {
            if s.ready.load(Ordering::Acquire)
                && !s.in_recv.load(Ordering::Acquire)
                && !s.tx_active.load(Ordering::Acquire)
            {
                s.request(Request::REARM);
            }
            return None;
        };
        let len = usize::from(frame.meta.len);
        buf[..len].copy_from_slice(&frame.data[..len]);
        self.last_rssi = f32::from(frame.meta.rssi_dbm);
        self.last_snr = f32::from(frame.meta.snr_q4) / 4.0;
        Some(frame.meta)
    }

    fn est_airtime_ms(&self, len: usize) -> u32 {
        self.shared
            .modem()
            .map_or(0, |cfg| time_on_air_ms(&cfg, len))
    }

    fn packet_score(&self, snr: f32, len: usize) -> f32 {
        let Some(cfg) = self.shared.modem() else {
            return 0.0;
        };
        let Some(&threshold) = SNR_THRESHOLD_DB.get(usize::from(cfg.sf.wrapping_sub(7))) else {
            return 0.0;
        };
        if snr < threshold {
            return 0.0;
        }
        let success_rate = (snr - threshold) / 10.0;
        let collision_penalty = 1.0 - (len as f32 / 256.0);
        (success_rate * collision_penalty).clamp(0.0, 1.0)
    }

    fn start_send_raw(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        self.start_send(frame, true)
    }

    /// As [`start_send_raw`](Radio::start_send_raw) without the CAD. The transmit gate and the
    /// receive gate still apply.
    fn start_send_raw_no_lbt(&mut self, frame: &[u8]) -> Result<(), TxStartError> {
        self.start_send(frame, false)
    }

    fn lbt_slot_ms(&self) -> u32 {
        self.shared.lbt_slot_ms()
    }

    fn rx_end_seq(&self) -> u32 {
        self.shared.rx_end_seq.load(Ordering::Acquire)
    }

    fn last_rx_end_ms(&self) -> u32 {
        self.shared.last_rx.lock(Cell::get).end_ms
    }

    fn last_rx_start_ms(&self) -> u32 {
        self.shared.last_rx.lock(Cell::get).start_ms
    }

    fn take_send_outcome(&mut self) -> Option<TxOutcome> {
        let out = self.shared.outcome.lock(Cell::take)?;
        // Counted when collected, as upstream's isSendComplete does.
        if matches!(out, TxOutcome::Sent { .. }) {
            self.shared.sent.fetch_add(1, Ordering::Relaxed);
        }
        Some(out)
    }

    fn is_tx_active(&self) -> bool {
        self.shared.tx_active.load(Ordering::Acquire)
    }

    fn on_send_finished(&mut self) {}

    fn is_in_recv_mode(&self) -> bool {
        self.shared.in_recv.load(Ordering::Acquire)
    }

    /// The service's last RX-busy verdict, and a request for a fresh one.
    fn is_receiving(&mut self) -> bool {
        let s = self.shared;
        if !s.in_recv.load(Ordering::Acquire) || s.tx_active.load(Ordering::Acquire) {
            return false;
        }
        let busy = s.rx_busy.load(Ordering::Acquire);
        s.request(Request::GATE_POLL);
        busy
    }

    fn is_radio_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    /// Clears the published RX state at once, so the caller's next gate
    /// check sees the fresh RX the service is about to enter.
    fn recover_rx_state(&mut self) {
        let s = self.shared;
        s.in_recv.store(false, Ordering::Release);
        s.rx_busy.store(false, Ordering::Release);
        s.request(Request::RECOVER);
    }

    fn noise_floor(&self) -> i16 {
        let f = self.shared.noise_floor.load(Ordering::Relaxed);
        i16::try_from(f).unwrap_or(0)
    }

    /// Sets the interference threshold used by
    /// [`is_receiving`](Radio::is_receiving); 0 disables that check. The
    /// samples themselves are taken from [`maintenance`](Radio::maintenance).
    fn trigger_noise_floor_calibrate(&mut self, threshold: i16) {
        self.shared
            .threshold
            .store(i32::from(threshold), Ordering::Relaxed);
    }

    fn last_rssi(&self) -> f32 {
        self.last_rssi
    }

    fn last_snr(&self) -> f32 {
        self.last_snr
    }

    fn ms_until_maintenance(&self, now: u32) -> Option<u32> {
        Some(self.floor_next().map_or(0, |next| until(now, next)))
    }

    /// Requests a noise-floor sample when due (ZephCore
    /// `triggerNoiseFloorCalibrate` scheduling) and the receiver hygiene
    /// pass (`radioMaintenance`).
    fn maintenance(&mut self, now: u32) {
        if let Some((seq, at)) = self.floor.in_flight
            && self.shared.floor_landed.load(Ordering::Acquire) == seq
        {
            // The sample in flight landed: a full interval from its request.
            self.floor.next = Some(at.wrapping_add(self.shared.measure_interval()));
            self.floor.retries = 0;
            self.floor.in_flight = None;
        }
        let due = self.floor.next.is_none_or(|n| until(now, n) == 0);
        let mut req = Request::MAINTENANCE;
        if due {
            if self.floor.retries >= NOISE_FLOOR_MAX_RETRIES {
                self.floor.retries = 0;
                self.floor.in_flight = None;
                self.floor.next = Some(now.wrapping_add(self.shared.measure_interval()));
            } else {
                // Counted as blocked until the service reports it landed.
                self.floor.retries += 1;
                self.floor.next = Some(now.wrapping_add(NOISE_FLOOR_RETRY_MS));
                self.floor.seq = self.floor.seq.wrapping_add(1);
                self.floor.in_flight = Some((self.floor.seq, now));
                self.shared
                    .floor_requested
                    .store(self.floor.seq, Ordering::Release);
                req |= Request::NOISE_SAMPLE;
            }
        }
        self.shared.request(req);
    }

    fn stats(&self) -> RadioStats {
        let s = self.shared;
        RadioStats {
            recv: s.recv.load(Ordering::Relaxed),
            sent: s.sent.load(Ordering::Relaxed),
            recv_errors: s.recv_errors.load(Ordering::Relaxed),
        }
    }
}

/// Radio settings outside the `Radio` trait, for the CLI and roles
/// (`Sys::radio`). Cheap to copy; every method returns at once.
#[derive(Debug, Clone, Copy)]
pub struct RadioControl {
    shared: &'static RadioShared,
}

impl RadioControl {
    /// Reconfigure the modem. Applied by the service after a frame the chip already has; RX is
    /// re-entered afterwards. From this call on no frame is handed to the chip on any other
    /// configuration: one accepted but not handed over yet goes out on `cfg`. A frame that was
    /// handed over, for the chip's own CAD and transmit ([`LoRaChip::cad_then_tx`]) or by
    /// [`LoRaChip::start_tx`], finishes on the configuration it started with.
    ///
    /// [`LoRaChip::cad_then_tx`]: crate::LoRaChip::cad_then_tx
    /// [`LoRaChip::start_tx`]: crate::LoRaChip::start_tx
    ///
    /// If the chip fails to take `cfg`, the radio stays off the air and the service keeps trying;
    /// `start_send_raw` answers [`TxStartError::NotReady`] meanwhile. If the chip refused the
    /// parameters themselves, the last configuration that ran receives and `start_send_raw`
    /// answers [`TxStartError::Blocked`] until a later configuration is applied. Either way
    /// [`in_force`](Self::in_force) is false.
    pub fn set_modem_config(&self, cfg: ModemConfig) {
        self.shared.pending_modem.lock(|p| p.set(Some(cfg)));
        self.shared.request(Request::RECONFIGURE);
    }

    /// Opens or closes the transmit gate. While closed, `start_send_raw` refuses every frame with
    /// [`TxStartError::Blocked`] and counts it in [`tx_blocked`](Self::tx_blocked); receive is
    /// unaffected. The gate starts closed.
    pub fn set_tx_open(&self, open: bool) {
        self.shared
            .tx_open
            .store(open && !crate::TX_LOCKED, Ordering::Release);
    }

    /// Whether the transmit gate is open.
    pub fn tx_open(&self) -> bool {
        self.shared.tx_open.load(Ordering::Acquire)
    }

    /// Whether the radio is not at rest: the service has not brought the chip up yet (or has put
    /// it to sleep) or is applying a configuration, a frame is being sent, or the receive gate has
    /// seen a frame or a busy channel in progress. A platform that sleeps its CPU between events keeps awake while this is true.
    pub fn is_busy(&self) -> bool {
        let s = self.shared;
        !(s.ready.load(Ordering::Acquire) || s.resting.load(Ordering::Acquire))
            || s.tx_active.load(Ordering::Acquire)
            || s.rx_busy.load(Ordering::Acquire)
    }

    /// Times the service reset the radio chip since boot to get it working (the reset at boot is
    /// not counted), and why it last had to.
    pub fn restarts(&self) -> (u32, RadioFault) {
        (
            self.shared.restarts.load(Ordering::Relaxed),
            RadioFault::from_u8(self.shared.last_fault.load(Ordering::Relaxed)),
        )
    }

    /// Frames refused by the closed gate since boot.
    pub fn tx_blocked(&self) -> u32 {
        self.shared.tx_blocked.load(Ordering::Relaxed)
    }

    /// Chip diagnostics `(packet-status retries, frames with RSSI raw 0)` since boot.
    pub fn rx_diag(&self) -> (u32, u32) {
        (
            self.shared.pkt_status_retries.load(Ordering::Relaxed),
            self.shared.rssi_zero.load(Ordering::Relaxed),
        )
    }

    /// The modem configuration last applied (the one given to
    /// [`radio_split`](crate::radio_split) before the first), for estimates. See
    /// [`running_config`](Self::running_config) for what the chip runs now.
    pub fn modem_config(&self) -> Option<ModemConfig> {
        self.shared.modem()
    }

    /// The modem configuration the chip runs, `None` while it runs none.
    pub fn running_config(&self) -> Option<ModemConfig> {
        let ready = self.shared.ready.load(Ordering::Acquire);
        self.shared.modem().filter(|_| ready)
    }

    /// Whether the chip runs the configuration last asked for. While false, nothing is
    /// transmitted.
    pub fn in_force(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire) && !self.shared.off_request()
    }

    /// Override the pre-TX CAD parameters; `None` returns to the chip's
    /// defaults for the modem configuration. Used from the next transmit.
    pub fn set_cad_params(&self, params: Option<CadParams>) {
        self.shared.cad_override.lock(|c| c.set(params));
    }

    /// Select boosted (`true`) or power-saving RX gain. Applied by the service
    /// when it next runs, in RX or not; a chip that cannot boost ignores it.
    pub fn set_rx_boosted_gain(&self, on: bool) {
        self.shared.pending_boost.lock(|b| b.set(Some(on)));
        self.shared.request(Request::RX_GAIN);
    }

    /// Route receive through the external FEM's LNA (`true`) or around it (`false`), ZephCore's
    /// `setFemRxEnable`. Returns whether the board can; where it cannot, nothing is sent to the
    /// service. Applied by the service when it next runs (a GPIO, at once while receiving);
    /// transmit is unaffected.
    pub fn set_fem_rx_gain(&self, on: bool) -> bool {
        if !self.shared.fem_rx_supported.load(Ordering::Acquire) {
            return false;
        }
        self.shared.fem_rx_on.store(on, Ordering::Release);
        self.shared.pending_fem_rx.lock(|b| b.set(Some(on)));
        self.shared.request(Request::FEM_RX);
        true
    }

    /// The FEM RX gain in force (the LNA in the receive path), or `None` on a board without a
    /// switchable FEM receive path.
    pub fn fem_rx_gain(&self) -> Option<bool> {
        self.shared
            .fem_rx_supported
            .load(Ordering::Acquire)
            .then(|| self.shared.fem_rx_on.load(Ordering::Acquire))
    }

    /// Put the chip to sleep for power-off. The radio is not ready afterwards
    /// and the service never touches the chip again: only a reset brings it
    /// back. Call it once the last frame is out.
    pub fn sleep(&self) {
        self.shared.request(Request::SLEEP);
    }

    /// Whether [`sleep`](Self::sleep) has completed: the chip sleeps and NRESET is held low.
    pub fn is_slept(&self) -> bool {
        self.shared.slept.load(Ordering::Acquire)
    }

    /// The latest instantaneous RSSI sample (dBm) taken for the noise floor, or `None` before the
    /// first. It is as old as the sampling cadence; see
    /// [`last_rssi_inst_age`](Self::last_rssi_inst_age).
    pub fn last_rssi_inst(&self) -> Option<i16> {
        match self.shared.last_rssi_inst.load(Ordering::Acquire) {
            NO_RSSI => None,
            v => Some(v),
        }
    }

    /// How long ago the sample behind [`last_rssi_inst`](Self::last_rssi_inst) was taken, or
    /// `None` before the first (accurate to 49 days).
    pub fn last_rssi_inst_age(&self) -> Option<Duration> {
        self.last_rssi_inst()?;
        let then = self.shared.last_rssi_inst_ms.load(Ordering::Relaxed);
        let ms = (Instant::now().as_millis() as u32).wrapping_sub(then);
        Some(Duration::from_millis(u64::from(ms)))
    }

    /// LBT/CAD counters and the parameters last used.
    pub fn cad_status(&self) -> CadStatus {
        self.shared.cad_status.lock(Cell::get)
    }

    /// Listen-before-talk outcome counters since boot or the last
    /// [`reset_lbt_counters`](Self::reset_lbt_counters); print them with
    /// [`format_lbt_counters`](crate::format_lbt_counters).
    pub fn lbt_counters(&self) -> LbtCounters {
        self.shared.lbt.lock(Cell::get)
    }

    /// Clears the listen-before-talk counters.
    pub fn reset_lbt_counters(&self) {
        // Together, so that a busy verdict of the radio task cannot come in between: it would lose
        // its count but keep its window, and the next reception would confirm nothing.
        self.shared.lbt.lock(|c| {
            self.shared.lbt_busy_until.store(0, Ordering::Release);
            c.set(LbtCounters::default());
        });
    }

    /// Width of one listen-before-talk slot in ms: one CAD plus the turnaround to transmit; 0
    /// before a modem is configured.
    pub fn lbt_slot_ms(&self) -> u32 {
        self.shared.lbt_slot_ms()
    }

    /// Symbols of the pre-TX CAD at the current SF; 0 without CAD (or not configured yet).
    pub fn lbt_cad_symbols(&self) -> u8 {
        if self.cad_offset_base().1 == 0 {
            return 0;
        }
        let want = self.shared.cad_symbols.load(Ordering::Relaxed);
        self.shared
            .modem()
            .map_or(0, |cfg| lbt_cad_symbols_for(want, cfg.sf))
    }

    /// Requests a pre-TX CAD of `n` symbols (4, 8 or 16; capped per SF), until a reboot. `false`,
    /// with nothing changed, for another count or without CAD. The service reconfigures the radio
    /// and the CAD probe statistics start afresh. For bench use.
    pub fn set_lbt_cad_symbols(&self, n: u8) -> bool {
        if !matches!(n, 4 | 8 | 16) || self.cad_offset_base().1 == 0 {
            return false;
        }
        self.shared.cad_symbols.store(n, Ordering::Relaxed);
        self.cad_reset_stats();
        // A recovery is a full reconfigure on the service's own configuration, so it cannot undo
        // a modem change that is still pending or being applied.
        self.shared.request(Request::RECOVER);
        true
    }

    /// Applies the CAD prefs synchronously; returns `(offset, base)` for the prefs read-back
    /// (ZephCore `applyCadPrefs`). Base 0 means the radio is not configured yet. Also sets
    /// the measurement interval from `probe_interval_s` (15 s when probing is off).
    pub fn set_cad_config(&self, c: CadConfig) -> (i8, u8) {
        let ms = if c.probe_interval_s == 0 {
            NOISE_FLOOR_INTERVAL_MS
        } else {
            u32::from(c.probe_interval_s) * 1000
        };
        self.shared.measure_interval_ms.store(ms, Ordering::Relaxed);
        self.shared.cad.lock(|s| {
            let mut s = s.borrow_mut();
            s.prefs = c;
            s.probe_interval_s = c.probe_interval_s;
            s.ctl
                .configure(c.auto, c.offset, c.busycap_pct, c.stored_base);
            (s.ctl.offset(), s.ctl.hw().base)
        })
    }

    /// The configured CAD offset and the base peak (0 = radio not configured).
    pub fn cad_offset_base(&self) -> (i8, u8) {
        self.shared.cad.lock(|s| {
            let s = s.borrow();
            (s.ctl.offset(), s.ctl.hw().base)
        })
    }

    /// The node's own TX is being refused: one step less sensitive. `false` at the top of the
    /// window.
    pub fn cad_relax_on_tx_starvation(&self) -> bool {
        self.shared
            .cad
            .lock(|s| s.borrow_mut().ctl.relax_on_tx_starvation())
    }

    /// Clears the per-level CAD statistics and any pending probe.
    pub fn cad_reset_stats(&self) {
        self.shared.cad.lock(|s| s.borrow_mut().ctl.reset_stats());
    }

    /// A temporary radio override is up; see `CadController::begin_visit`.
    pub fn cad_begin_visit(&self, new_preset: bool) {
        self.shared
            .cad
            .lock(|s| s.borrow_mut().ctl.begin_visit(new_preset));
    }

    /// The temporary override ended.
    pub fn cad_end_visit(&self) {
        self.shared.cad.lock(|s| s.borrow_mut().ctl.end_visit());
    }

    /// ZephCore `LoRaRadio::formatCadStatus`, byte for byte ("cad n/a" when base 0;
    /// "(bursts r/b/a/d)" only when `cap >= 200`; " probe:n/a" when the chip cannot probe).
    /// Output is cut to `cap - 1` bytes like `snprintf`. The state is copied out under the
    /// lock and formatted outside it. Returns false when `out` fails.
    pub fn format_cad_status(&self, out: &mut dyn core::fmt::Write, cap: usize) -> bool {
        let state = self.shared.cad.lock(|s| s.borrow().clone());
        crate::cad::format_cad_status(&state, out, cap)
    }

    /// Wanted RX mode; applied at the next RX entry (a REARM forces one).
    pub fn set_rx_duty_cycle(&self, on: bool) {
        self.shared.dc_wanted.store(on, Ordering::Release);
        self.shared.request(Request::REARM);
    }

    /// Whether the chip is actually in RX duty cycle.
    pub fn rx_duty_cycle_active(&self) -> bool {
        self.shared.dc_active.load(Ordering::Acquire)
    }

    /// Why duty cycle is wanted but not running, as of the last RX entry.
    pub fn rx_duty_cycle_fallback(&self) -> DcFallback {
        DcFallback::from_u8(self.shared.dc_fallback.load(Ordering::Relaxed))
    }

    /// Whether the radio recalibrates on a board-temperature drift (the configured chip
    /// supports it).
    pub fn image_cal_supported(&self) -> bool {
        self.shared.image_cal.load(Ordering::Acquire)
    }

    /// Asks for a recalibration. The service runs it when it is configured and not receiving a
    /// frame, and keeps it pending until then.
    pub fn recalibrate(&self) {
        self.shared.request(Request::RECALIBRATE);
    }

    /// Asks for one AGC reset now (the KISS modem's periodic reset, MeshCore 1.19
    /// `resetAGC`). The service runs it on a chip that needs AGC resets, once configured and
    /// not while a frame is arriving (then it is dropped: the next period asks again), and
    /// re-enters RX.
    pub fn reset_agc(&self) {
        self.shared.request(Request::AGC_RESET);
    }

    /// Recalibration attempts the chip failed since boot.
    pub fn recal_failures(&self) -> u32 {
        self.shared.recal_failures.load(Ordering::Relaxed)
    }

    /// Recalibrations run since boot.
    pub fn recal_count(&self) -> u32 {
        self.shared.recals.load(Ordering::Relaxed)
    }

    /// Duty-cycle restarts since boot.
    pub fn dc_restarts(&self) -> u32 {
        self.shared.dc_restarts.load(Ordering::Relaxed)
    }

    /// DIO1 events that read back empty while duty cycle ran; RX was re-entered each time.
    pub fn dc_empty_reads(&self) -> u32 {
        self.shared.dc_empty_reads.load(Ordering::Relaxed)
    }

    /// Duty cycles the chip lost and re-armed by itself since boot, as of the last RX entry
    /// (a diagnostic; 0 on a chip without duty cycle).
    pub fn dc_heals(&self) -> u32 {
        self.shared.dc_heals.load(Ordering::Relaxed)
    }

    /// The share of time the receiver sleeps in the running duty cycle, in percent; 0 in
    /// continuous RX (a diagnostic).
    pub fn dc_off_pct(&self) -> u8 {
        self.shared.dc_off_pct.load(Ordering::Relaxed)
    }

    /// Attaches the slot that receives frames whose payload CRC failed. Capture stays off until
    /// [`set_damaged_capture`](Self::set_damaged_capture).
    pub fn attach_damaged(&self, slot: &'static DamagedSlot) {
        self.shared.dmg_slot.lock(|s| s.set(Some(slot)));
    }

    /// Turns damaged-frame capture on or off. Returns `false` when no slot is attached (nothing
    /// is captured then).
    pub fn set_damaged_capture(&self, on: bool) -> bool {
        let attached = self.shared.dmg_slot.lock(|s| s.get().is_some());
        self.shared
            .dmg_capture
            .store(on && attached, Ordering::Release);
        attached
    }

    /// Takes the stored damaged frame, if any, into `buf` (bytes past `len` are not meaningful).
    pub fn take_damaged(&self, buf: &mut [u8; MAX_TRANS_UNIT]) -> Option<RxMeta> {
        self.shared.dmg_slot.lock(Cell::get)?.take(buf)
    }

    /// Bench feature `dmg-test`: sets the share of clean frames corrupted (percent, capped at
    /// 100) when `pct` is given, and returns `(percent, frames corrupted so far)`. `None` in an
    /// image built without the feature.
    #[must_use]
    pub fn dmg_test(&self, pct: Option<u8>) -> Option<(u8, u32)> {
        #[cfg(feature = "dmg-test")]
        {
            if let Some(p) = pct {
                self.shared
                    .dmg_test_pct
                    .store(p.min(100), Ordering::Relaxed);
            }
            Some((
                self.shared.dmg_test_pct.load(Ordering::Relaxed),
                self.shared.dmg_test_injected.load(Ordering::Relaxed),
            ))
        }
        #[cfg(not(feature = "dmg-test"))]
        {
            let _ = pct;
            None
        }
    }

    /// `(captured, dropped)`: damaged frames stored, and dropped because the slot was full.
    pub fn damaged_stats(&self) -> (u32, u32) {
        (
            self.shared.dmg_captured.load(Ordering::Relaxed),
            self.shared.dmg_dropped.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::timing::preamble_len_for_sf;
    use std::boxed::Box;

    struct NoWake;
    impl RadioWake for NoWake {
        fn wake(&self, _ev: RadioEvent) {}
    }
    static NO_WAKE: NoWake = NoWake;

    fn cfg(sf: u8) -> ModemConfig {
        ModemConfig {
            freq_hz: 869_618_000,
            bw_hz: 62_500,
            sf,
            cr: 5,
            tx_power_dbm: 22,
            sync_word: 0x12,
            preamble_len: preamble_len_for_sf(sf),
        }
    }

    fn port(modem: Option<ModemConfig>) -> RadioPort {
        let shared: &'static RadioShared = Box::leak(Box::new(RadioShared::new(
            &NO_WAKE,
            Box::leak(Box::default()),
        )));
        shared.modem.lock(|m| m.set(modem));
        // Tests exercise the port with the transmit gate open; the gate has its own tests.
        shared.tx_open.store(true, Ordering::Release);
        RadioPort::new(shared)
    }

    #[test]
    fn closed_gate_refuses_counts_and_never_queues() {
        let mut p = port(Some(cfg(8)));
        p.shared.ready.store(true, Ordering::Release);
        let ctl = p.control();
        ctl.set_tx_open(false);
        assert!(!ctl.tx_open());
        assert_eq!(p.start_send_raw(&[1, 2]), Err(TxStartError::Blocked));
        assert_eq!(p.start_send_raw(&[3]), Err(TxStartError::Blocked));
        assert_eq!(ctl.tx_blocked(), 2);
        // Nothing was handed to the service: no TX request, not busy, no stats.
        assert_eq!(p.shared.take_requests(), Request::empty());
        assert!(!p.is_tx_active());
        assert_eq!(p.stats().sent, 0);
        // Opening the gate does not replay the dropped frames.
        ctl.set_tx_open(true);
        assert_eq!(p.shared.take_requests(), Request::empty());
        assert_eq!(p.start_send_raw(&[4]), Ok(()));
        assert_eq!(ctl.tx_blocked(), 2);
    }

    #[cfg(feature = "tx-lock")]
    #[test]
    fn a_locked_gate_never_opens() {
        let shared: &'static RadioShared = Box::leak(Box::new(RadioShared::new(
            &NO_WAKE,
            Box::leak(Box::default()),
        )));
        shared.ready.store(true, Ordering::Release);
        let mut p = RadioPort::new(shared);
        let ctl = p.control();
        ctl.set_tx_open(true);
        assert!(!ctl.tx_open());
        assert_eq!(p.start_send_raw(&[1]), Err(TxStartError::Blocked));
        assert_eq!(ctl.tx_blocked(), 1);
        assert_eq!(p.shared.take_requests(), Request::empty());
    }

    #[test]
    fn a_new_shared_starts_closed_and_receive_is_unaffected() {
        let shared: &'static RadioShared = Box::leak(Box::new(RadioShared::new(
            &NO_WAKE,
            Box::leak(Box::default()),
        )));
        shared.ready.store(true, Ordering::Release);
        let mut p = RadioPort::new(shared);
        assert!(!p.control().tx_open());
        assert_eq!(p.start_send_raw(&[1]), Err(TxStartError::Blocked));
        let mut buf = [0u8; MAX_TRANS_UNIT];
        assert_eq!(p.recv_raw(&mut buf), None);
    }

    #[test]
    fn packet_score_follows_zephcore() {
        let p = port(Some(cfg(8)));
        // SF8 threshold -10 dB: (snr + 10) / 10 * (1 - len / 256).
        assert_eq!(p.packet_score(-10.5, 10), 0.0);
        assert_eq!(p.packet_score(-10.0, 0), 0.0);
        assert!((p.packet_score(0.0, 128) - 0.5).abs() < 1e-6);
        assert_eq!(p.packet_score(30.0, 0), 1.0);
        // Outside SF7..=12, or no modem: 0.
        assert_eq!(port(Some(cfg(6))).packet_score(10.0, 10), 0.0);
        assert_eq!(port(None).packet_score(10.0, 10), 0.0);
    }

    #[test]
    fn airtime_uses_active_config() {
        let p = port(Some(cfg(8)));
        assert_eq!(p.est_airtime_ms(1), 201);
        assert_eq!(port(None).est_airtime_ms(1), 0);
    }

    #[test]
    fn send_refusals() {
        let mut p = port(Some(cfg(8)));
        assert_eq!(
            p.start_send_raw(&[0; MAX_TRANS_UNIT + 1]),
            Err(TxStartError::TooLong)
        );
        assert_eq!(p.start_send_raw(&[1, 2]), Err(TxStartError::NotReady));
        p.shared.ready.store(true, Ordering::Release);
        assert_eq!(p.start_send_raw(&[1, 2]), Ok(()));
        assert!(p.is_tx_active());
        assert_eq!(p.start_send_raw(&[1, 2]), Err(TxStartError::Busy));
        assert_eq!(p.shared.take_requests(), Request::TX);
        assert_eq!(p.shared.bufs.tx.lock(|t| t.borrow().len), 2);
    }

    #[test]
    fn is_receiving_gated_by_mode_and_requests_poll() {
        let mut p = port(Some(cfg(8)));
        p.shared.rx_busy.store(true, Ordering::Release);
        // Not in RX: never busy, no poll.
        assert!(!p.is_receiving());
        assert_eq!(p.shared.take_requests(), Request::empty());
        p.shared.in_recv.store(true, Ordering::Release);
        assert!(p.is_receiving());
        assert_eq!(p.shared.take_requests(), Request::GATE_POLL);
        // Recovery clears the published state at once.
        p.recover_rx_state();
        assert!(!p.is_receiving());
        assert!(!p.is_in_recv_mode());
        assert_eq!(p.shared.take_requests(), Request::RECOVER);
    }

    #[test]
    fn control_is_busy_until_ready_and_while_sending_or_receiving() {
        let p = port(Some(cfg(8)));
        let ctl = p.control();
        // Not brought up yet.
        assert!(ctl.is_busy());
        p.shared.ready.store(true, Ordering::Release);
        assert!(!ctl.is_busy());
        p.shared.tx_active.store(true, Ordering::Release);
        assert!(ctl.is_busy());
        p.shared.tx_active.store(false, Ordering::Release);
        p.shared.rx_busy.store(true, Ordering::Release);
        assert!(ctl.is_busy());
        p.shared.rx_busy.store(false, Ordering::Release);
        assert!(!ctl.is_busy());
        // Put to sleep for power-off: not ready again.
        p.shared.ready.store(false, Ordering::Release);
        assert!(ctl.is_busy());
    }

    #[test]
    fn empty_recv_requests_rearm_only_when_idle_out_of_rx() {
        let mut p = port(Some(cfg(8)));
        let mut buf = [0u8; MAX_TRANS_UNIT];
        // Not ready: nothing to re-arm.
        assert_eq!(p.recv_raw(&mut buf), None);
        assert_eq!(p.shared.take_requests(), Request::empty());
        p.shared.ready.store(true, Ordering::Release);
        assert_eq!(p.recv_raw(&mut buf), None);
        assert_eq!(p.shared.take_requests(), Request::REARM);
        // In RX, or transmitting: no request.
        p.shared.in_recv.store(true, Ordering::Release);
        assert_eq!(p.recv_raw(&mut buf), None);
        p.shared.in_recv.store(false, Ordering::Release);
        p.shared.tx_active.store(true, Ordering::Release);
        assert_eq!(p.recv_raw(&mut buf), None);
        assert_eq!(p.shared.take_requests(), Request::empty());
    }

    #[test]
    fn deadline_arithmetic_wraps() {
        assert_eq!(until(100, 150), 50);
        assert_eq!(until(150, 100), 0);
        assert_eq!(until(u32::MAX - 5, 10), 16);
        assert_eq!(until(10, u32::MAX - 5), 0);
    }

    #[test]
    fn noise_floor_schedule_retries_then_stands_down() {
        let mut p = port(Some(cfg(8)));
        assert_eq!(p.ms_until_maintenance(0), Some(0));
        p.maintenance(1000);
        assert_eq!(
            p.shared.take_requests(),
            Request::MAINTENANCE | Request::NOISE_SAMPLE
        );
        // Not landed: retried after NOISE_FLOOR_RETRY_MS.
        assert_eq!(p.ms_until_maintenance(1000), Some(NOISE_FLOOR_RETRY_MS));
        p.maintenance(3000);
        assert_eq!(p.shared.take_requests(), Request::MAINTENANCE);
        p.maintenance(6000);
        assert_eq!(
            p.shared.take_requests(),
            Request::MAINTENANCE | Request::NOISE_SAMPLE
        );
        // Two blocked in a row: stand down a full interval, no request.
        p.maintenance(11_000);
        assert_eq!(p.shared.take_requests(), Request::MAINTENANCE);
        assert_eq!(
            p.ms_until_maintenance(11_000),
            Some(NOISE_FLOOR_INTERVAL_MS)
        );
    }

    #[test]
    fn noise_floor_schedule_landed_sample() {
        let mut p = port(Some(cfg(8)));
        p.maintenance(1000);
        assert_eq!(
            p.shared.take_requests(),
            Request::MAINTENANCE | Request::NOISE_SAMPLE
        );
        let seq = p.shared.floor_requested.load(Ordering::Acquire);
        p.shared.floor_landed.store(seq, Ordering::Release);
        // A full interval from the request, visible before the next pass.
        assert_eq!(
            p.ms_until_maintenance(2000),
            Some(NOISE_FLOOR_INTERVAL_MS - 1000)
        );
        p.maintenance(2000);
        assert_eq!(p.shared.take_requests(), Request::MAINTENANCE);
        assert_eq!(p.floor.retries, 0);
        assert_eq!(p.ms_until_maintenance(16_000), Some(0));
    }

    #[test]
    fn control_round_trip() {
        let p = port(Some(cfg(8)));
        let c = p.control();
        assert_eq!(c.modem_config(), Some(cfg(8)));
        c.set_modem_config(cfg(10));
        assert_eq!(p.shared.take_requests(), Request::RECONFIGURE);
        assert_eq!(p.shared.pending_modem.lock(Cell::get), Some(cfg(10)));
        // Not applied until the service does it.
        assert_eq!(c.modem_config(), Some(cfg(8)));
        let cp = CadParams {
            det_peak: 20,
            det_min: 10,
            symbols: 4,
        };
        c.set_cad_params(Some(cp));
        assert_eq!(p.shared.cad_override.lock(Cell::get), Some(cp));
        assert_eq!(c.cad_status(), CadStatus::default());
    }

    #[test]
    fn a_send_carries_its_lbt_choice_and_both_pass_the_tx_gate() {
        let mut p = port(Some(cfg(8)));
        p.shared.ready.store(true, Ordering::Release);
        let handed = |p: &RadioPort| p.shared.bufs.tx.lock(|t| t.borrow().lbt);
        assert_eq!(p.start_send_raw(&[1]), Ok(()));
        assert!(handed(&p));
        assert_eq!(p.start_send_raw_no_lbt(&[1]), Err(TxStartError::Busy));
        assert!(handed(&p), "a refused send changes nothing");
        assert_eq!(p.control().lbt_counters().gate, 1);
        p.shared.tx_active.store(false, Ordering::Release);
        assert_eq!(p.start_send_raw_no_lbt(&[1]), Ok(()));
        assert!(!handed(&p));
        p.shared.tx_active.store(false, Ordering::Release);
        p.control().set_tx_open(false);
        assert_eq!(p.start_send_raw_no_lbt(&[1]), Err(TxStartError::Blocked));
        assert_eq!(
            p.start_send_raw_no_lbt(&[0; MAX_TRANS_UNIT + 1]),
            Err(TxStartError::TooLong)
        );
        assert_eq!(p.control().lbt_counters().gate, 1);
    }

    #[test]
    fn busy_window_survives_the_clock_wrap() {
        let p = port(Some(cfg(8)));
        let s = p.shared;
        let busy_rx = || p.control().lbt_counters().busy_rx;
        // Armed just before the wrap, received just after it, inside the window.
        s.note_lbt_busy(u32::MAX - 10, 100);
        s.note_rx_end(50);
        assert_eq!(busy_rx(), 1);
        // The last millisecond of the window counts, the next does not.
        s.note_lbt_busy(u32::MAX - 10, 100);
        s.note_rx_end(89);
        assert_eq!(busy_rx(), 2);
        s.note_lbt_busy(u32::MAX - 10, 100);
        s.note_rx_end(90);
        assert_eq!(busy_rx(), 2);
        // An expired window is disarmed, not left for a later wrap.
        assert_eq!(s.lbt_busy_until.load(Ordering::Acquire), 0);
        // A deadline that lands on 0 stays armed.
        s.note_lbt_busy(u32::MAX - 99, 100);
        assert_eq!(s.lbt_busy_until.load(Ordering::Acquire), 1);
        // A reset disarms.
        p.control().reset_lbt_counters();
        s.note_rx_end(0);
        assert_eq!(p.control().lbt_counters(), LbtCounters::default());
        assert_eq!((p.last_rx_end_ms(), p.rx_end_seq()), (1, 4));
        // The sequence wraps.
        s.rx_end_seq.store(u32::MAX, Ordering::Release);
        s.note_rx_end(7);
        assert_eq!((p.last_rx_end_ms(), p.rx_end_seq()), (7, 0));
    }

    #[test]
    fn reception_start_is_the_end_less_the_airtime() {
        let p = port(Some(cfg(8)));
        let s = p.shared;
        let stamps = || (p.last_rx_start_ms(), p.last_rx_end_ms());
        assert_eq!(stamps(), (0, 0));
        let air = |len| p.est_airtime_ms(len);
        s.note_rx_end(100_000);
        s.note_rx_start(100_000, 40);
        assert_eq!(stamps(), (100_000 - air(40), 100_000));
        s.note_rx_end(200_000);
        s.note_rx_start(200_000, 255);
        assert_eq!(stamps(), (200_000 - air(255), 200_000));
        // An error, or a frame of no length, replaces the start of the frame before it.
        s.note_rx_end(200_100);
        assert_eq!(stamps(), (0, 200_100));
        s.note_rx_end(200_200);
        s.note_rx_start(200_200, 40);
        s.note_rx_end(200_300);
        s.note_rx_start(200_300, 0);
        assert_eq!(stamps(), (0, 200_300));
        // A start on 0 reads 1, and one before the clock's wrap stays before it.
        s.note_rx_end(air(40));
        s.note_rx_start(air(40), 40);
        assert_eq!(stamps(), (1, air(40)));
        s.note_rx_end(0);
        s.note_rx_start(0, 40);
        assert_eq!(stamps(), (0u32.wrapping_sub(air(40)), 1));
        // No modem, no airtime.
        let p = port(None);
        p.shared.note_rx_end(100_000);
        p.shared.note_rx_start(100_000, 40);
        assert_eq!((p.last_rx_start_ms(), p.last_rx_end_ms()), (0, 100_000));
    }

    #[test]
    fn slot_and_symbols_without_a_modem() {
        let p = port(None);
        assert_eq!(p.lbt_slot_ms(), 0);
        assert_eq!(p.control().lbt_cad_symbols(), 0);
        assert!(!p.control().set_lbt_cad_symbols(4));
        assert_eq!(p.shared.take_requests(), Request::empty());
        assert_eq!(port(Some(cfg(8))).lbt_slot_ms(), 20);
    }
}
