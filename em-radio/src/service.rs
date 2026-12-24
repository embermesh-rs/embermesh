//! The radio task: owns the [`LoRaChip`] and runs on the
//! high-priority `InterruptExecutor`, so DIO1 is serviced while the mesh task
//! computes.
//!
//! Behaviour follows ZephCore `LoRaRadio` with its SX126x driver:
//!
//! - **RX:** continuous receive; each RX_DONE frame goes to the RX queue,
//!   or is counted as a receive error when the queue is full or the frame is
//!   bad. HEADER_VALID latches the RX-busy gate ([`RxBusyGate`], ADR 0006).
//! - **TX:** RX-busy gate, then LBT (one CAD, unless the frame was handed over
//!   without it), then SetTx and a wait for
//!   TX_DONE bounded by [`tx_wait_budget_ms`]. Nothing on air for any reason
//!   before SetTx is a refusal, and the dispatcher re-queues:
//!   [`TxOutcome::Gated`] before the CAD (gate busy, radio not configured),
//!   [`TxOutcome::LbtRefused`] from it on (CAD busy, CAD or SetTx error).
//!   Only the second feeds the dispatcher's CAD relief. A lost transmit after SetTx
//!   (chip TIMEOUT, no TX_DONE in time, bus error) is [`TxOutcome::Failed`].
//!   The outcome is published before RX is re-entered, and `tx_active` is
//!   cleared after.
//!   The service's TX_DONE wait decides the outcome; the chip's own TX
//!   timeout ([`tx_timeout_ms`](crate::timing::tx_timeout_ms), at least
//!   10 s) is only a hardware backstop that returns the chip to standby if
//!   the host never stops it, and for short frames never fires first.
//! - **recover_rx_state:** standby, full reconfigure, fresh RX.
//! - **Configuration:** the radio is on the air only on a configuration that was asked for
//!   ([`RadioControl::set_modem_config`](crate::RadioControl::set_modem_config)); before the
//!   first request it neither receives nor transmits. One the chip fails to take is retried off
//!   the air, in bursts of 3 s with growing pauses, and after three bursts with a chip reset and
//!   a full bring-up each. Parameters the chip refuses are not retried: the last configuration
//!   that ran receives, without transmit. `transmit` checks this once more right before it hands
//!   the frame to the chip. A frame the chip has, its own CAD included, finishes on the
//!   configuration it started with, and a newer one is applied right after.
//! - **RX lost** (an RX start, DIO1 or IRQ-read error): the service stops
//!   servicing DIO1 rather than spin on it. RX is re-entered by the next
//!   transmit, reconfigure or recovery, or when the mesh task drains an empty
//!   queue (`recv_raw`, as upstream's `recvRaw` retries `startReceive`).
//! - **Noise floor:** median of 8 RSSI reads spaced one averaging window,
//!   taken only in settled idle RX, folded into a [`NoiseFloorEstimator`].
//! - **Maintenance:** the SX126x jammed-AGC reset after ten minutes without
//!   any reception and eight identical floor samples.
//!
//! - **RX duty cycle**: with `dc_wanted` and a viable
//!   [`dc_window`], RX is entered duty-cycled; the chip leaves duty cycle
//!   after every RX_DONE or TIMEOUT, so those re-enter it. A watchdog (two
//!   strikes of [`LoRaChip::dc_parked`]) restarts a chip parked on a noise
//!   preamble. A transmit, a floor sample and the CAD probe wake the chip
//!   by their own commands and re-arm duty cycle afterwards.
//! - **Adaptive CAD**: the floor sample of a quiet channel carries a
//!   calibration probe ([`LoRaChip::cad_probe`]); its ground truth is the
//!   next RX_DONE (`Packet`) or TIMEOUT (`Timeout`), else `Unresolved`.
//!   Probes never transmit. LBT uses `base + effective offset`.
//! - **Image recalibration**: the mesh task decides from the board temperature and sets
//!   `Request::RECALIBRATE`; the service runs [`LoRaChip::recalibrate`] once it is configured
//!   and not receiving a frame, and keeps the request pending until then.

use core::cell::Cell;
use core::sync::atomic::Ordering;

use core::future::pending;

use embassy_futures::select::{Either, Either3, select, select3};
use embassy_time::{Duration, Instant, Timer};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::{RxMeta, TxOutcome};

use crate::busy::RxBusyGate;
use crate::cad::{CAD_STATS_DECAY_MS, PendingOutcome};
use crate::chip::LoRaChip;
use crate::noise_floor::{self, NoiseFloorEstimator, SAMPLES_PER_TICK};
use crate::port::{CadStatus, DcFallback, RadioEvent, RadioPort, RadioShared, Request, RxFrame};
use crate::timing::{
    dc_detect_symbols, dc_off_pct, dc_watchdog_ms, dc_window, lbt_cad_symbols_for, max_payload_ms,
    time_on_air_ms,
};
use crate::types::{CadParams, CadProbe, CadTx, DcWindow, Irq, LoraHwCaps, ModemConfig, RxRead};

/// Halve the burst counters together at this many bursts (`RSSI_BURST_STATS_CAP`).
const RSSI_BURST_STATS_CAP: u32 = 8192;

/// Time the chip's RSSI needs after a receive start to read the channel.
const RSSI_START_UP: Duration = Duration::from_millis(noise_floor::CONFIRM_DELAY_MS);

/// IRQs that end a noise-floor burst: a frame on air or waiting to be read. Not HEADER_ERR, which
/// marks the end of a frame: the SX126x does not raise DIO1 for it and keeps it in the status until
/// the next good frame or transmit, so on a quiet node it would stop the samples for hours.
const BURST_STOP: Irq = Irq::RX_PROGRESS
    .difference(Irq::HEADER_ERR)
    .union(Irq::RX_DONE);

/// Slack on a probe's own RX timeout before the service gives up on its
/// terminal IRQ, ms (ZephCore: interrupt-to-work-queue latency).
const PROBE_DEADLINE_SLACK_MS: u64 = 100;

/// Consecutive parked watchdog ticks that restart duty cycle.
const DC_PARKED_STRIKES: u8 = 2;

/// Floor of the TX_DONE wait, ms (ZephCore `TX_TIMEOUT_MS`).
pub const TX_WAIT_MIN_MS: u32 = 5_000;

/// Slack on the airtime of a full-length packet within which a reception confirms a busy verdict,
/// ms.
const LBT_BUSY_RX_SLACK_MS: u32 = 100;

/// Attempts at one recalibration request before it is dropped.
const RECAL_MAX_TRIES: u8 = 3;

/// Pause after the first failed burst of attempts at a configuration, ms; doubled per burst up to
/// `RETRY_MIN_MS << RETRY_MAX_SHIFT` (32 s).
const RETRY_MIN_MS: u64 = 250;
const RETRY_MAX_SHIFT: u8 = 7;

/// How long a configuration the chip fails to take is tried again [`RETRY_PAUSE_MS`] after each
/// failure, ms, before a pause. An LR2021 refuses its front-end calibration while a strong signal
/// is on the air; measured on a busy channel, that cleared within 952 ms every time.
const BURST_MS: u64 = 3_000;
const RETRY_PAUSE_MS: u64 = 20;

/// Bursts of attempts that failed before each further one starts with a chip reset and a full
/// bring-up.
const RESET_AFTER: u8 = 3;

/// CAD detMin used with the chip's base detPeak.
pub const CAD_DET_MIN: u8 = 10;

/// Silence before a jammed AGC is suspected, ms (`AGC_IDLE_RESET_MS`).
pub const AGC_IDLE_RESET_MS: u64 = 600_000;

/// Identical floor samples in a row that corroborate a jammed AGC
/// (`AGC_STUCK_RSSI_SAMPLES`).
pub const AGC_STUCK_RSSI_SAMPLES: u8 = 8;

/// How long to wait for TX_DONE: twice the airtime plus 1 s, at least
/// [`TX_WAIT_MIN_MS`] (ZephCore `txWaitBudgetMs`).
pub fn tx_wait_budget_ms(cfg: &ModemConfig, len: usize) -> u32 {
    let air = time_on_air_ms(cfg, len);
    air.saturating_mul(2)
        .saturating_add(1000)
        .max(TX_WAIT_MIN_MS)
}

/// Split a chip into the radio task and the mesh task's port.
///
/// `hw` is the board wiring for [`LoRaChip::init`]. `cfg` is what [`RadioPort`]
/// estimates airtimes with until a configuration is applied; the chip is never
/// tuned to it: the radio stays off the air until
/// [`RadioControl::set_modem_config`](crate::RadioControl::set_modem_config).
/// `shared` must not be used by another radio.
pub fn radio_split<C: LoRaChip>(
    chip: C,
    hw: LoraHwCaps,
    cfg: ModemConfig,
    shared: &'static RadioShared,
) -> (RadioService<C>, RadioPort) {
    shared.modem.lock(|m| m.set(Some(cfg)));
    shared
        .fem_rx_supported
        .store(chip.fem_rx_gain_supported(), Ordering::Release);
    let service = RadioService {
        chip,
        hw,
        cfg,
        target: None,
        ran: false,
        bursts: 0,
        burst_until: None,
        retry_at: None,
        reset: false,
        boost: None,
        shared,
        stage: Stage::Down,
        gate: RxBusyGate::new(),
        rx_armed: false,
        rx_entry: Instant::from_ticks(0),
        floor: NoiseFloorEstimator::new(),
        agc: AgcWatch::default(),
        dc_strikes: 0,
        dc_wd_at: Instant::from_ticks(0),
        dc_resume: false,
        dc_seen_wanted: false,
        probe_deadline: None,
        recal_pending: false,
        recal_tries: 0,
        // Seeded from the clock at start (a bench knob, not a security use of randomness).
        #[cfg(feature = "dmg-test")]
        dmg_rng: crate::dmg_test::Xorshift32::new(Instant::now().as_ticks() as u32),
    };
    (service, RadioPort::new(shared))
}

/// What came of applying a configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// The chip runs it.
    Yes,
    /// The chip cannot do these parameters ([`LoRaChip::is_config_refused`]).
    Refused,
    /// A bus or chip fault.
    Failed,
}

/// How far bring-up got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Probe or init failed: the chip is never touched again.
    Down,
    /// Initialised, no modem configuration applied.
    Initialised,
    /// Configured: operations are possible.
    Configured,
}

/// Evidence for the jammed-AGC reset.
#[derive(Debug, Clone, Copy, Default)]
struct AgcWatch {
    rx_shadow: u32,
    last_activity: Option<Instant>,
    rssi_last: i32,
    frozen: u8,
}

/// The radio task. Created by [`radio_split`]; spawn [`run`](Self::run) on
/// the radio executor.
#[derive(Debug)]
pub struct RadioService<C: LoRaChip> {
    chip: C,
    hw: LoraHwCaps,
    /// The configuration last applied.
    cfg: ModemConfig,
    /// The configuration to run: the last one asked for or, if the chip refused that, the last
    /// one that ran. `None` keeps the radio off the air.
    target: Option<ModemConfig>,
    /// `cfg` has run on the chip.
    ran: bool,
    /// Bursts of attempts to apply `target` that failed in a row.
    bursts: u8,
    /// End of the burst of attempts under way.
    burst_until: Option<Instant>,
    /// When to try `target` again.
    retry_at: Option<Instant>,
    /// The next attempt resets the chip and brings it up first.
    reset: bool,
    /// The RX gain last asked for: a new bring-up forgets it.
    boost: Option<bool>,
    shared: &'static RadioShared,
    stage: Stage,
    gate: RxBusyGate,
    rx_armed: bool,
    rx_entry: Instant,
    floor: NoiseFloorEstimator,
    agc: AgcWatch,
    /// Consecutive watchdog ticks that found the chip parked.
    dc_strikes: u8,
    /// Next watchdog tick.
    dc_wd_at: Instant,
    /// A floor sample left duty cycle and met a signal: continuous RX until
    /// the signal ends, then duty cycle again.
    dc_resume: bool,
    /// `dc_wanted` as of the last RX entry; a change forces a re-entry.
    dc_seen_wanted: bool,
    /// Terminal-IRQ deadline of the CAD probe whose RX is running.
    probe_deadline: Option<Instant>,
    /// A recalibration was asked for and has not run yet.
    recal_pending: bool,
    /// Failed attempts of the pending recalibration.
    recal_tries: u8,
    /// Bench feature `dmg-test`: picks the clean frames to corrupt and the bits to flip.
    #[cfg(feature = "dmg-test")]
    dmg_rng: crate::dmg_test::Xorshift32,
}

/// What a service timer fired for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tick {
    Watchdog,
    ProbeDeadline,
}

/// Wait for the earlier of the optional watchdog and probe deadlines.
async fn tick(watchdog: Option<Instant>, probe: Option<Instant>) -> Tick {
    let wd = async {
        match watchdog {
            Some(t) => Timer::at(t).await,
            None => pending().await,
        }
    };
    let dl = async {
        match probe {
            Some(t) => Timer::at(t).await,
            None => pending().await,
        }
    };
    match select(wd, dl).await {
        Either::First(()) => Tick::Watchdog,
        Either::Second(()) => Tick::ProbeDeadline,
    }
}

/// `base + level` under the driver's clamp (0 = none); `base` 0 stays 0.
fn clamp_peak(base: u8, level: i8, pmin: u8, pmax: u8) -> u8 {
    if base == 0 {
        return 0;
    }
    let mut p = i32::from(base) + i32::from(level);
    if pmin != 0 {
        p = p.max(i32::from(pmin));
    }
    if pmax != 0 {
        p = p.min(i32::from(pmax));
    }
    u8::try_from(p.clamp(0, 255)).unwrap_or(u8::MAX)
}

/// How a floor burst ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Burst {
    /// Not taken (not settled).
    Skipped,
    /// A read failed (`active` false) or a signal appeared (`active`); the
    /// reads measure no floor.
    Abandoned { active: bool },
    /// Median, last raw reading, and the highest less the lowest reading.
    Sample {
        median: i32,
        latest: i16,
        spread: u16,
    },
}

fn now_ms() -> u32 {
    // Wrapping millisecond clock; the gate uses wrapping arithmetic.
    Instant::now().as_millis() as u32
}

impl<C: LoRaChip> RadioService<C> {
    /// Probe and init, then serve DIO1 and the port's requests forever. The
    /// first configuration asked for is applied and received on.
    ///
    /// If probe or init fails, nothing more is sent to the chip and the
    /// port stays not ready.
    pub async fn run(mut self) -> ! {
        if self.bring_up().await {
            self.stage = Stage::Initialised;
            self.shared.resting.store(true, Ordering::Release);
        }
        loop {
            self.step().await;
        }
    }

    /// Chip reset, probe and init; the chip is then unconfigured. False if it failed.
    async fn bring_up(&mut self) -> bool {
        if self.chip.probe().await.is_err() || self.chip.init(&self.hw).await.is_err() {
            return false;
        }
        if let Some(on) = self.boost {
            let _ = self.chip.set_rx_boosted(on).await;
        }
        true
    }

    /// One wait for DIO1 or a request, and its handling.
    async fn step(&mut self) {
        let shared = self.shared;
        if self.rx_armed {
            let watchdog = (shared.dc_active.load(Ordering::Acquire) || self.dc_resume)
                .then_some(self.dc_wd_at);
            // All arms are cancel-safe: the IRQ stays pending on the chip,
            // the request bits stay set and the deadlines are absolute.
            match select3(
                self.chip.wait_dio1(),
                shared.wake.wait(),
                tick(watchdog, self.probe_deadline),
            )
            .await
            {
                Either3::First(Ok(())) => self.service_irq().await,
                Either3::First(Err(_)) => self.leave_rx(),
                Either3::Second(()) => {}
                Either3::Third(Tick::Watchdog) => self.watchdog().await,
                Either3::Third(Tick::ProbeDeadline) => self.probe_deadline_hit().await,
            }
        } else if let Either::Second(_) =
            select(shared.wake.wait(), tick(self.retry_at, None)).await
        {
            self.pursue().await;
        }
        self.handle(shared.take_requests()).await;
    }

    /// Recovery or a new configuration first, so that a frame already accepted
    /// goes out on the configuration last asked for.
    async fn handle(&mut self, req: Request) {
        if req.intersects(Request::RECOVER | Request::RECONFIGURE) {
            self.reconfigure(req.contains(Request::RECOVER)).await;
        }
        if req.contains(Request::TX) {
            self.transmit().await;
        }
        if req.contains(Request::RX_GAIN) {
            self.apply_rx_gain().await;
        }
        if req.contains(Request::FEM_RX) {
            self.apply_fem_rx_gain();
        }
        // A changed duty-cycle wish forces a re-entry (`set_rx_duty_cycle`).
        let dc_changed = self.shared.dc_wanted.load(Ordering::Acquire) != self.dc_seen_wanted;
        if req.contains(Request::REARM) && (!self.rx_armed || dc_changed) {
            self.enter_rx().await;
        }
        if req.contains(Request::GATE_POLL) {
            self.busy_now().await;
        }
        if req.contains(Request::NOISE_SAMPLE) {
            self.sample_noise_floor().await;
        }
        if req.contains(Request::MAINTENANCE) {
            self.cad_decay();
            self.maintenance().await;
        }
        if req.contains(Request::AGC_RESET) {
            self.requested_agc_reset().await;
        }
        if req.contains(Request::RECALIBRATE) {
            self.recal_pending = true;
        }
        if self.recal_pending {
            self.try_recalibrate().await;
        }
        if req.contains(Request::SLEEP) {
            self.power_down().await;
        }
    }

    /// Runs a pending recalibration if the radio is configured, the chip wants it and no frame
    /// is arriving; otherwise it stays pending and the next request (maintenance comes about
    /// every 15 s) retries. The chip ends in standby; a failure re-applies the configuration,
    /// as recovery does.
    async fn try_recalibrate(&mut self) {
        if self.stage != Stage::Configured {
            return;
        }
        if !self.chip.caps().image_cal_on_temp {
            // Nothing to do on this chip: drop the request.
            self.recal_pending = false;
            return;
        }
        if self.receiving_now().await {
            return;
        }
        self.leave_rx();
        let ok = self.chip.recalibrate().await.is_ok();
        if ok {
            self.enter_rx().await;
            self.recal_pending = false;
            self.recal_tries = 0;
            self.shared.recals.fetch_add(1, Ordering::Relaxed);
        } else {
            // The chip may be asleep or half calibrated: configure it afresh (the next command
            // wakes it).
            self.pursue().await;
            self.shared.recal_failures.fetch_add(1, Ordering::Relaxed);
            // Keep the request for the next one, a bounded number of times: the driver has
            // already moved its baseline, so a dropped request would not come again.
            self.recal_tries += 1;
            if self.recal_tries >= RECAL_MAX_TRIES {
                self.recal_pending = false;
                self.recal_tries = 0;
            }
        }
    }

    /// Apply the pending RX gain selection. A chip that fails keeps its
    /// previous setting; nothing else depends on it.
    async fn apply_rx_gain(&mut self) {
        let Some(on) = self.shared.pending_boost.lock(Cell::take) else {
            return;
        };
        self.boost = Some(on);
        if self.stage != Stage::Down {
            let _ = self.chip.set_rx_boosted(on).await;
        }
    }

    /// Apply the pending FEM RX gain. A GPIO only, so it is applied in any stage: the driver
    /// keeps it for the next path change when the chip is not receiving.
    fn apply_fem_rx_gain(&mut self) {
        if let Some(on) = self.shared.pending_fem_rx.lock(Cell::take) {
            self.chip.set_fem_rx_gain(on);
        }
    }

    /// Sleep the chip for good: not ready, out of RX, never touched again.
    async fn power_down(&mut self) {
        let was_up = self.stage != Stage::Down;
        self.leave_rx();
        self.stage = Stage::Down;
        self.retry_at = None;
        self.shared.ready.store(false, Ordering::Release);
        self.shared.resting.store(false, Ordering::Release);
        if was_up {
            let _ = self.chip.sleep().await;
        }
        self.shared.slept.store(true, Ordering::Release);
    }

    // --- RX ---------------------------------------------------------------

    /// Whether duty-cycle RX is running (or was, until a read ended it).
    fn dc_active_now(&self) -> bool {
        self.shared.dc_active.load(Ordering::Acquire) || self.dc_resume
    }

    async fn service_irq(&mut self) {
        let irq = match self.chip.take_irq().await {
            // DIO1 high with nothing to read is a broken bus: stop servicing
            // DIO1 rather than spin on it, until recover_rx_state.
            // With duty cycle running, an empty read is a chip caught between states (asleep,
            // or answering with a status the driver could not trust): the frame, if any, is
            // gone, but the receiver must not be: re-enter RX and count it.
            Ok(irq) if irq.is_empty() && self.dc_active_now() => {
                self.shared.dc_empty_reads.fetch_add(1, Ordering::Relaxed);
                self.enter_rx().await;
                return;
            }
            Ok(irq) if irq.is_empty() => return self.leave_rx(),
            Ok(irq) => irq,
            Err(_) => return self.leave_rx(),
        };
        let now = now_ms();
        self.gate.on_irq(irq, now);
        // Every end of a reception, good or bad, before the frame reaches the RX queue. A header
        // error next to a valid header is left over from an earlier frame.
        let rx_ended = irq.intersects(Irq::RX_DONE | Irq::CRC_ERR)
            || (irq.contains(Irq::HEADER_ERR) && !irq.contains(Irq::HEADER_VALID));
        if rx_ended {
            self.shared.note_rx_end(now);
        }
        // The SX126x leaves duty cycle after a packet or a timeout.
        let was_dc = self.shared.dc_active.load(Ordering::Acquire) || self.dc_resume;
        let timed_out = irq.contains(Irq::TIMEOUT);
        let probing = self.probe_deadline.is_some();
        // Ground truth for a probe: anything that proves a transmitter was
        // there, a CRC or header error as much as a clean frame (ZephCore's
        // `cad_rx_state` on the SX126x resolves PACKET on RX_DONE or CRC_ERR; a
        // header error alone does not count there).
        if irq.intersects(Irq::RX_DONE | Irq::CRC_ERR) {
            self.resolve_probe(PendingOutcome::Packet);
        } else if timed_out {
            self.resolve_probe(PendingOutcome::Timeout);
        }
        if irq.contains(Irq::RX_DONE) {
            self.receive().await;
        }
        if timed_out && was_dc && !probing {
            self.shared.dc_restarts.fetch_add(1, Ordering::Relaxed);
        }
        // Continuous RX has no timeout of its own; re-arm. A resolved probe
        // ends its single RX: back to the normal mode.
        let probe_over = probing && self.probe_deadline.is_none();
        if timed_out || probe_over || (was_dc && irq.intersects(Irq::RX_TERMINAL)) {
            self.enter_rx().await;
        }
        self.shared
            .rx_busy
            .store(self.gate.is_latched(), Ordering::Release);
        // A deferred transmit waits for any reception to end; `receive` wakes for the others.
        if rx_ended && !irq.contains(Irq::RX_DONE) {
            self.shared.mesh.wake(RadioEvent::RX);
        }
    }

    async fn receive(&mut self) {
        let s = self.shared;
        let mut frame = RxFrame {
            data: [0; MAX_TRANS_UNIT],
            meta: RxMeta::default(),
        };
        // Damaged frames are read only while capture is on and a slot is attached; otherwise
        // this is the plain `read_rx` path.
        let slot = if s.dmg_capture.load(Ordering::Acquire) {
            s.dmg_slot.lock(Cell::get)
        } else {
            None
        };
        let read = match slot {
            None => self.chip.read_rx(&mut frame.data).await.map(RxRead::Clean),
            Some(_) => self.chip.read_rx_any(&mut frame.data).await,
        };
        let (retries, zero) = self.chip.rx_diag();
        s.pkt_status_retries.store(retries, Ordering::Relaxed);
        s.rssi_zero.store(zero, Ordering::Relaxed);
        match read {
            Ok(RxRead::Damaged(meta)) => {
                // The frame failed its CRC: it counts as a receive error as before, never
                // enters the RX queue, and goes to the side slot if that has room.
                s.recv_errors.fetch_add(1, Ordering::Relaxed);
                if slot.is_some_and(|slot| slot.put(&frame.data, meta)) {
                    s.dmg_captured.fetch_add(1, Ordering::Relaxed);
                } else {
                    s.dmg_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            Ok(RxRead::Clean(meta)) => {
                frame.meta = meta;
                // Bench feature `dmg-test`: with capture on, a share of clean frames is
                // corrupted and diverted as a real CRC failure would be. Counted apart from
                // `recv_errors`, which stays for real errors.
                #[cfg(feature = "dmg-test")]
                if let Some(slot) = slot
                    && crate::dmg_test::roll(
                        &mut self.dmg_rng,
                        s.dmg_test_pct.load(Ordering::Relaxed),
                    )
                {
                    let len = usize::from(meta.len).min(frame.data.len());
                    crate::dmg_test::corrupt(&mut self.dmg_rng, &mut frame.data[..len]);
                    s.dmg_test_injected.fetch_add(1, Ordering::Relaxed);
                    if slot.put(&frame.data, meta) {
                        s.dmg_captured.fetch_add(1, Ordering::Relaxed);
                    } else {
                        s.dmg_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    s.mesh.wake(RadioEvent::RX);
                    return;
                }
                // Full queue: the new frame is dropped (ZephCore's ring keeps
                // the producer off the consumer's index).
                let counter = if s.bufs.rx.try_send(frame).is_ok() {
                    &s.recv
                } else {
                    &s.recv_errors
                };
                counter.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                s.recv_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        // Errors too: a deferred transmit waits for any reception to end.
        s.mesh.wake(RadioEvent::RX);
    }

    /// The duty-cycle window for this RX entry, or `None` for continuous RX;
    /// publishes why when duty cycle was wanted but is not viable.
    fn dc_plan(&mut self) -> Option<DcWindow> {
        let s = self.shared;
        let wanted = s.dc_wanted.load(Ordering::Acquire);
        self.dc_seen_wanted = wanted;
        let mut why = DcFallback::None;
        let mut plan = None;
        if wanted {
            let wake = self.chip.caps().dc_wake_us;
            if wake == 0 {
                why = DcFallback::ChipUnsupported;
            } else {
                plan = dc_window(&self.cfg, wake);
                if plan.is_none() {
                    let d = u32::from(dc_detect_symbols(self.cfg.sf));
                    why = if self.cfg.bw_hz == 0 || u32::from(self.cfg.preamble_len) <= 2 * d + 1 {
                        DcFallback::PreambleTooShort
                    } else {
                        DcFallback::WakeOverBudget
                    };
                }
            }
        }
        // Log a change of reason once (ZephCore logs on change too), not at every RX entry.
        if s.dc_fallback.swap(why.to_u8(), Ordering::Relaxed) != why.to_u8()
            && why != DcFallback::None
        {
            log::info!(
                "rxduty: wanted but continuous RX is in use ({})",
                why.label()
            );
        }
        plan
    }

    /// Enter RX with a fresh gate: duty-cycled when wanted and viable, else
    /// continuous. False (and out of RX) on error.
    async fn enter_rx(&mut self) -> bool {
        // Whatever probe RX was running ends here.
        self.resolve_probe(PendingOutcome::Unresolved);
        self.gate.reset();
        self.shared.rx_busy.store(false, Ordering::Release);
        self.shared.dc_active.store(false, Ordering::Release);
        self.dc_resume = false;
        self.dc_strikes = 0;
        if self.stage != Stage::Configured {
            self.leave_rx();
            return false;
        }
        let planned = self.dc_plan();
        let wake_us = self.chip.caps().dc_wake_us;
        self.shared
            .dc_heals
            .store(self.chip.dc_heals(), Ordering::Relaxed);
        let off_pct = planned.as_ref().map_or(0, |w| dc_off_pct(w, wake_us));
        self.shared
            .dc_off_pct
            .store(u8::try_from(off_pct).unwrap_or(100), Ordering::Relaxed);
        let entered = match &planned {
            Some(w) => self.chip.start_rx_duty_cycle(w).await,
            None => self.chip.start_rx_continuous().await.map(|()| false),
        };
        match entered {
            Ok(cycling) => {
                if cycling {
                    self.shared.dc_active.store(true, Ordering::Release);
                    self.arm_watchdog();
                } else if planned.is_some() {
                    // The chip took the window request but runs continuous RX.
                    self.shared
                        .dc_fallback
                        .store(DcFallback::ChipUnsupported.to_u8(), Ordering::Relaxed);
                }
                self.rx_armed = true;
                self.rx_entry = Instant::now();
                self.shared.in_recv.store(true, Ordering::Release);
                true
            }
            Err(_) => {
                self.leave_rx();
                false
            }
        }
    }

    fn arm_watchdog(&mut self) {
        let ms = u64::from(dc_watchdog_ms(&self.cfg));
        self.dc_wd_at = Instant::now() + Duration::from_millis(ms);
    }

    /// The probe's terminal IRQ did not come by its deadline. A frame in
    /// flight (the HEADER_VALID latch; the probe RX has no preamble timer, so
    /// the chip timeout stops at the header) is waited for up to the payload
    /// bound; otherwise the sample is withdrawn.
    async fn probe_deadline_hit(&mut self) {
        if self.gate.latched_busy(now_ms()) == Some(true) {
            let deadline =
                Instant::now() + Duration::from_millis(u64::from(self.gate.payload_ms()));
            self.probe_deadline = Some(deadline);
            let ms = i64::try_from(deadline.as_millis()).unwrap_or(i64::MAX);
            self.shared.cad.lock(|c| {
                let mut c = c.borrow_mut();
                if let Some(level) = c.ctl.pending_level() {
                    c.ctl.set_pending(level, ms);
                }
            });
            return;
        }
        self.resolve_probe(PendingOutcome::Unresolved);
        self.enter_rx().await;
    }

    /// The watchdog period elapsed (duty cycle, or waiting to resume it).
    async fn watchdog(&mut self) {
        self.arm_watchdog();
        if !self.shared.dc_active.load(Ordering::Acquire) {
            // A floor sample met a signal: resume duty cycle once it is gone.
            if self.dc_resume && !self.receiving_now().await {
                self.enter_rx().await;
            }
            return;
        }
        if self.gate.is_latched() {
            self.dc_strikes = 0;
            return;
        }
        match self.chip.dc_parked().await {
            Ok(true) => {
                self.dc_strikes += 1;
                if self.dc_strikes >= DC_PARKED_STRIKES {
                    self.shared.dc_restarts.fetch_add(1, Ordering::Relaxed);
                    self.enter_rx().await;
                }
            }
            _ => self.dc_strikes = 0,
        }
    }

    /// Book the pending probe's ground truth and adapt. A no-op without a probe.
    fn resolve_probe(&mut self, outcome: PendingOutcome) {
        if self.probe_deadline.take().is_none() {
            return;
        }
        self.shared.cad.lock(|c| {
            let mut c = c.borrow_mut();
            c.ctl.resolve_pending(outcome);
            c.ctl.adapt();
        });
    }

    fn leave_rx(&mut self) {
        self.resolve_probe(PendingOutcome::Unresolved);
        self.shared.dc_active.store(false, Ordering::Release);
        self.dc_resume = false;
        self.rx_armed = false;
        self.shared.in_recv.store(false, Ordering::Release);
        self.shared.rx_busy.store(false, Ordering::Release);
    }

    /// Whether a frame is arriving. Not the RSSI interference check: noise must not keep the floor
    /// from following it, nor the receiver from being looked after.
    async fn receiving_now(&mut self) -> bool {
        self.look().await.0
    }

    /// Whether a transmit has to wait: a frame is arriving, or the RSSI interference check says so.
    async fn busy_now(&mut self) -> bool {
        // Before the look for a frame, which would miss one that starts during the wait.
        self.await_rssi_start_up().await;
        self.look().await.1
    }

    /// Whether a frame is arriving, and whether a transmit has to wait, for that or for the RSSI
    /// interference check (ZephCore `isReceiving`). Publishes the second for the port at every
    /// look: with nothing to send, the port does not ask, and the CPU stays awake for as long as
    /// an old busy verdict stands.
    async fn look(&mut self) -> (bool, bool) {
        let receiving = self.frame_arriving().await;
        let busy = receiving || self.rx_armed && self.channel_active().await;
        self.shared.rx_busy.store(busy, Ordering::Release);
        (receiving, busy)
    }

    /// Whether a frame is arriving, or has arrived and is not yet taken, with a fresh chip read
    /// (ZephCore `isReceivingPacket`).
    async fn frame_arriving(&mut self) -> bool {
        if !self.rx_armed {
            return false;
        }
        let now = now_ms();
        match self.gate.latched_busy(now) {
            Some(busy) => busy,
            None => match self.chip.irq_status().await {
                Ok(status) => {
                    let v = self.gate.evaluate(status, now);
                    if !v.clear.is_empty() {
                        // A failed clear leaves the bit; the next evaluation
                        // releases it again.
                        let _ = self.chip.clear_irq(v.clear).await;
                    }
                    v.busy || status.contains(Irq::RX_DONE)
                }
                // Conservative: an unreadable status may hide a frame.
                Err(_) => true,
            },
        }
    }

    /// Waits out what is left of [`RSSI_START_UP`] if [`channel_active`](Self::channel_active) is
    /// about to read the RSSI: until then any channel reads quiet, and every transmit would pass.
    async fn await_rssi_start_up(&mut self) {
        if !self.rx_armed
            || self.shared.threshold.load(Ordering::Relaxed) == 0
            || self.shared.dc_active.load(Ordering::Acquire)
        {
            return;
        }
        let left = (self.rx_entry + RSSI_START_UP).saturating_duration_since(Instant::now());
        if left > Duration::from_ticks(0) {
            Timer::after(left).await;
        }
    }

    /// RSSI above floor + threshold (ZephCore `isChannelActive`); off while
    /// the threshold is 0.
    async fn channel_active(&mut self) -> bool {
        let threshold = self.shared.threshold.load(Ordering::Relaxed);
        // A sleeping duty-cycled chip cannot be read; it is not mid-packet either.
        if threshold == 0 || self.shared.dc_active.load(Ordering::Acquire) {
            return false;
        }
        match self.chip.rssi_inst().await {
            Ok(rssi) => i32::from(rssi) > self.floor.floor() + threshold,
            Err(_) => false,
        }
    }

    // --- TX ---------------------------------------------------------------

    async fn transmit(&mut self) {
        let mut data = [0u8; MAX_TRANS_UNIT];
        let (len, lbt) = self.shared.bufs.tx.lock(|t| {
            let t = t.borrow();
            data[..t.len].copy_from_slice(&t.data[..t.len]);
            (t.len, t.lbt)
        });
        if len == 0 {
            // No retry can send it.
            return self.finish(TxOutcome::Failed, false).await;
        }
        // Final gate before leaving RX. The mesh task only sees the last published verdict, so
        // this is the first read of the chip and stands for the dispatcher's own final gate.
        //
        // Then the last word before the chip, whatever the port accepted and whichever way the
        // frame goes out: back to the queue unless the chip runs what was last asked for.
        if (self.rx_armed && self.busy_now().await) || !self.on_request() {
            self.lbt_gated();
            return self.finish(TxOutcome::Gated, false).await;
        }

        self.leave_rx();
        let started = if lbt {
            self.start_after_cad(&data[..len]).await
        } else {
            // Not a clear channel: nobody looked.
            self.start_plain(&data[..len]).await
        };
        if let Err(outcome) = started {
            return self.finish(outcome, true).await;
        }
        self.gate.reset();
        // 0 means "never", so a real stamp of 0 is stored as 1.
        self.shared
            .last_tx_start_ms
            .store(now_ms().max(1), Ordering::Relaxed);
        self.shared.mesh.wake(RadioEvent::TX_START);
        let started = Instant::now();
        let budget = u64::from(tx_wait_budget_ms(&self.cfg, len));
        let deadline = started + Duration::from_millis(budget);
        let sent = loop {
            match select(self.chip.wait_dio1(), Timer::at(deadline)).await {
                Either::First(Ok(())) => match self.chip.take_irq().await {
                    Ok(irq) if irq.contains(Irq::TX_DONE) => break true,
                    Ok(irq) if irq.is_empty() || irq.contains(Irq::TIMEOUT) => break false,
                    // Anything else is not this transmit's end.
                    Ok(_) => {}
                    Err(_) => break false,
                },
                Either::First(Err(_)) | Either::Second(()) => break false,
            }
        };
        let outcome = if sent {
            let ms = Instant::now()
                .saturating_duration_since(started)
                .as_millis();
            TxOutcome::Sent {
                airtime_ms: u32::try_from(ms).unwrap_or(u32::MAX),
            }
        } else {
            let _ = self.chip.standby().await;
            TxOutcome::Failed
        };
        self.finish(outcome, true).await
    }

    /// Listen before talk, then start the transmission: chip-side CAD then TX where the chip offers
    /// it, else one host CAD (which leaves the chip in standby) and a separate TX start. Books the
    /// verdict; an error is the outcome of a frame that did not go on air (chip in standby).
    async fn start_after_cad(&mut self, data: &[u8]) -> Result<(), TxOutcome> {
        let params = self.cad_params();
        let cad = match self.chip.cad_then_tx(&params, data).await {
            Ok(CadTx::Started) => Ok((false, true)),
            Ok(CadTx::Unsupported) if C::HOST_LBT => {
                self.chip.cad(&params).await.map(|busy| (busy, false))
            }
            Ok(CadTx::Busy | CadTx::Unsupported) => Ok((true, false)),
            Err(e) => {
                let _ = self.chip.standby().await;
                Err(e)
            }
        };
        self.record_cad(params, &cad.as_ref().map(|&(busy, _)| busy));
        let on_air = match cad {
            Ok((true, _)) => {
                let window =
                    time_on_air_ms(&self.cfg, MAX_TRANS_UNIT).saturating_add(LBT_BUSY_RX_SLACK_MS);
                self.shared.note_lbt_busy(now_ms(), window);
                return Err(TxOutcome::LbtRefused);
            }
            Ok((false, on_air)) => on_air,
            Err(_) => {
                self.lbt_error();
                return Err(TxOutcome::LbtRefused);
            }
        };
        if C::HOST_LBT && !on_air {
            // Asked again: a new configuration may have come during the CAD.
            if !self.on_request() {
                self.lbt_gated();
                return Err(TxOutcome::Gated);
            }
            self.start_plain(data).await?;
        }
        self.shared.count_lbt(|c| c.clear = c.clear.wrapping_add(1));
        Ok(())
    }

    /// Starts the transmission without a channel check. A failure leaves the chip in standby.
    async fn start_plain(&mut self, data: &[u8]) -> Result<(), TxOutcome> {
        if self.chip.start_tx(data).await.is_err() {
            let _ = self.chip.standby().await;
            self.lbt_error();
            return Err(TxOutcome::LbtRefused);
        }
        Ok(())
    }

    fn lbt_error(&self) {
        self.shared.count_lbt(|c| c.err = c.err.wrapping_add(1));
    }

    fn lbt_gated(&self) {
        self.shared.count_lbt(|c| c.gate = c.gate.wrapping_add(1));
    }

    /// Publish the outcome, optionally re-enter RX, then end the transmit.
    async fn finish(&mut self, outcome: TxOutcome, rearm: bool) {
        let s = self.shared;
        s.outcome.lock(|o| o.set(Some(outcome)));
        if rearm {
            self.enter_rx().await;
        }
        s.tx_active.store(false, Ordering::Release);
        s.mesh.wake(RadioEvent::TX_DONE);
    }

    /// LBT parameters: the override, else the adaptive peak.
    fn cad_params(&self) -> CadParams {
        if let Some(p) = self.shared.cad_override.lock(Cell::get) {
            return p;
        }
        let (base, pmin, pmax, offset, symbols) = self.shared.cad.lock(|c| {
            let c = c.borrow();
            let h = c.ctl.hw();
            (h.base, h.pmin, h.pmax, c.ctl.effective_offset(), c.symbols)
        });
        let det_peak = if base == 0 {
            self.chip.cad_base_peak(symbols)
        } else {
            clamp_peak(base, offset, pmin, pmax)
        };
        CadParams {
            det_peak,
            det_min: CAD_DET_MIN,
            symbols,
        }
    }

    fn record_cad<E>(&self, params: CadParams, result: &Result<bool, E>) {
        self.shared.cad_status.lock(|c| {
            let mut st: CadStatus = c.get();
            st.last_params = Some(params);
            st.runs = st.runs.wrapping_add(1);
            match result {
                Ok(true) => st.busy = st.busy.wrapping_add(1),
                Ok(false) => {}
                Err(_) => st.errors = st.errors.wrapping_add(1),
            }
            c.set(st);
        });
    }

    // --- configuration ------------------------------------------------------

    /// Whether the chip runs the configuration last asked for: the condition of every transmit.
    fn on_request(&self) -> bool {
        self.stage == Stage::Configured
            && self.target == Some(self.cfg)
            && !self.shared.off_request()
    }

    /// Configure the chip; on success the configuration is published and the
    /// radio is ready. Leaves the chip in standby, out of RX.
    async fn apply(&mut self, cfg: &ModemConfig) -> Applied {
        let s = self.shared;
        // The chip's error is reduced here: held across an await it costs code size.
        let result = match self.chip.configure(cfg).await {
            Ok(()) => Applied::Yes,
            Err(e) if C::is_config_refused(&e) => Applied::Refused,
            Err(_) => Applied::Failed,
        };
        let ok = result == Applied::Yes;
        if ok {
            self.cfg = *cfg;
            self.gate.set_modem(cfg);
            s.modem.lock(|m| m.set(Some(*cfg)));
            self.stage = Stage::Configured;
            self.anchor_cad();
        } else {
            self.stage = Stage::Initialised;
        }
        s.image_cal
            .store(ok && self.chip.caps().image_cal_on_temp, Ordering::Release);
        s.ready.store(ok, Ordering::Release);
        result
    }

    /// Copy the CAD length, the chip's CAD base for it and its clamps into the shadow; on a base
    /// change keep the peak, not the offset (ZephCore's base-table change).
    fn anchor_cad(&mut self) {
        let caps = self.chip.caps();
        let want = self.shared.cad_symbols.load(Ordering::Relaxed);
        let symbols = lbt_cad_symbols_for(want, self.cfg.sf);
        let base = self.chip.cad_base_peak(symbols);
        self.shared.cad.lock(|c| {
            let mut c = c.borrow_mut();
            let old = c.ctl.hw().base;
            let hw = c.ctl.hw_mut();
            // Only a change of the clamps re-derives support, so an
            // Unsupported answer from the chip is remembered.
            let clamps_changed = (hw.pmin, hw.pmax) != (caps.cad_peak_min, caps.cad_peak_max);
            hw.base = base;
            hw.pmin = caps.cad_peak_min;
            hw.pmax = caps.cad_peak_max;
            if clamps_changed {
                c.probe_supported = caps.cad_peak_min != 0 || caps.cad_peak_max != 0;
            }
            let symbols_changed = c.symbols != symbols;
            if symbols_changed {
                // The statistics belong to one CAD length.
                c.symbols = symbols;
                c.ctl.reset_stats();
            }
            if old != base {
                let p = c.prefs;
                let from = if old == 0 {
                    // First configuration: the prefs were applied against base 0,
                    // so the persisted base is still the one to re-anchor from.
                    p.stored_base
                } else if symbols_changed {
                    // Another CAD length needs another peak for the same sensitivity, so here
                    // the offset stays.
                    base
                } else {
                    old
                };
                let offset = c.ctl.offset();
                c.ctl.configure(p.auto, offset, p.busycap_pct, from);
            }
        });
    }

    /// A configuration asked for, or (`recover`) ZephCore `recoverRxState`: out of RX, full
    /// reconfigure, fresh RX. A recovery while a retry is due leaves it to the retry.
    async fn reconfigure(&mut self, recover: bool) {
        let s = self.shared;
        let new = s.pending_modem.lock(Cell::take);
        if self.stage == Stage::Down || (new.is_none() && (!recover || self.retry_at.is_some())) {
            return;
        }
        if new.is_some() {
            self.target = new;
            self.bursts = 0;
            self.burst_until = None;
            // Not ready first: the port must not accept a frame between the two.
            s.ready.store(false, Ordering::Release);
            s.cfg_refused.store(false, Ordering::Release);
        }
        // `configure` begins with a standby, so a recovery needs none of its own.
        self.pursue().await;
    }

    /// Applies `target` and enters RX. After a bus or chip fault the radio stays off the air
    /// until the next try; it never falls back to another configuration to transmit on.
    async fn pursue(&mut self) {
        let s = self.shared;
        s.ready.store(false, Ordering::Release);
        s.resting.store(false, Ordering::Release);
        self.retry_at = None;
        self.leave_rx();
        while let Some(cfg) = self.target {
            let end = *self
                .burst_until
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(BURST_MS));
            if self.reset {
                self.reset = !self.bring_up().await;
            }
            let applied = if self.reset {
                Applied::Failed
            } else {
                self.apply(&cfg).await
            };
            match applied {
                Applied::Yes => {
                    self.ran = true;
                    self.bursts = 0;
                    self.burst_until = None;
                    self.enter_rx().await;
                    return;
                }
                Applied::Refused => {
                    // Receive on the last configuration that ran, if any; `cfg_refused` keeps
                    // transmit off, as it is not what was asked for.
                    s.cfg_refused.store(true, Ordering::Release);
                    self.target = (self.ran && self.cfg != cfg).then_some(self.cfg);
                    log::warn!("radio settings refused, transmit off");
                }
                Applied::Failed => {
                    let now = Instant::now();
                    let mut ms = RETRY_PAUSE_MS;
                    if now >= end {
                        if self.bursts == 0 {
                            log::warn!("radio settings not applied, retrying");
                        }
                        ms = RETRY_MIN_MS << self.bursts.min(RETRY_MAX_SHIFT);
                        self.bursts = self.bursts.saturating_add(1);
                        self.reset |= self.bursts >= RESET_AFTER;
                        self.burst_until = None;
                    }
                    self.retry_at = Some(now + Duration::from_millis(ms));
                    break;
                }
            }
        }
        s.resting.store(true, Ordering::Release);
    }

    // --- noise floor and maintenance ---------------------------------------

    async fn sample_noise_floor(&mut self) {
        let seq = self.shared.floor_requested.load(Ordering::Acquire);
        // A probe RX is running on a signal: no floor from it.
        if self.stage != Stage::Configured || !self.rx_armed || self.probe_deadline.is_some() {
            return;
        }
        // No signal energy in the floor.
        if self.receiving_now().await {
            return;
        }
        let from_dc = self.shared.dc_active.load(Ordering::Acquire);
        let burst = self.floor_burst(from_dc).await;
        let mut probed = false;
        match burst {
            Burst::Sample {
                median: rssi,
                latest,
                spread,
            } => {
                // A live front end dithers; a desensitised one reads the same value, however low.
                if rssi == self.agc.rssi_last {
                    self.agc.frozen = self.agc.frozen.saturating_add(1);
                } else {
                    self.agc.rssi_last = rssi;
                    self.agc.frozen = 0;
                }
                // Judged against the floor before this sample is folded in.
                let quiet = self.floor.is_quiet(rssi);
                let floor_min = noise_floor::floor_min_dbm(self.cfg.bw_hz);
                // A reading below the thermal noise is not one of the channel. It does not count as
                // landed, so the port asks again soon.
                if rssi >= floor_min {
                    self.book_burst(spread);
                    // The last raw reading (before the sort) is the freshest instantaneous sample.
                    self.shared.publish_rssi_inst(latest, Instant::now());
                    self.shared.floor_landed.store(seq, Ordering::Release);
                    self.floor.update(rssi, floor_min);
                    self.shared
                        .noise_floor
                        .store(self.floor.floor(), Ordering::Relaxed);
                    probed = self.maybe_probe(quiet).await;
                }
            }
            Burst::Abandoned { active: true } if from_dc => {
                // A signal on air: stay in continuous RX until it is over.
                self.dc_resume = true;
                self.arm_watchdog();
                return;
            }
            Burst::Skipped | Burst::Abandoned { .. } => {}
        }
        // The floor sample woke the chip: restore duty cycle.
        if from_dc && !probed {
            // A frame may have started since the burst: do not abort it.
            if self.receiving_now().await {
                self.dc_resume = true;
                self.arm_watchdog();
                return;
            }
            self.enter_rx().await;
        }
    }

    /// [`rssi_burst`](Self::rssi_burst), and a second one [`RSSI_START_UP`] later in its place
    /// if the first reads suspiciously low ([`NoiseFloorEstimator::wants_confirm`]): most starts of
    /// the receiver are the chip's own and not known here.
    async fn floor_burst(&mut self, mut from_dc: bool) -> Burst {
        let mut again = false;
        loop {
            let burst = self.rssi_burst(from_dc).await;
            match burst {
                Burst::Sample { median, .. } if !again && self.floor.wants_confirm(median) => {}
                _ => return burst,
            }
            // A frame that arrives meanwhile is latched in the status, which stops the second burst.
            Timer::after(RSSI_START_UP).await;
            again = true;
            from_dc = false;
        }
    }

    /// Eight RSSI reads one averaging window apart, from settled continuous
    /// RX. From duty cycle the chip is first switched to continuous RX and
    /// given the settle time, at least [`RSSI_START_UP`]. Stops at a signal.
    /// Books its reads; [`book_burst`](Self::book_burst) books a burst that counts.
    async fn rssi_burst(&mut self, from_dc: bool) -> Burst {
        let bw = self.cfg.bw_hz;
        let settle = Duration::from_micros(u64::from(noise_floor::rssi_settle_delay_us(bw)));
        if from_dc {
            self.shared.dc_active.store(false, Ordering::Release);
            if self.chip.start_rx_continuous().await.is_err() {
                self.leave_rx();
                return Burst::Abandoned { active: false };
            }
            self.rx_entry = Instant::now();
            let settle = settle.max(RSSI_START_UP);
            Timer::after(settle).await;
        } else if Instant::now().saturating_duration_since(self.rx_entry) < settle {
            return Burst::Skipped;
        }
        let window = Duration::from_micros(u64::from(noise_floor::rssi_avg_window_us(bw)));
        let mut samples = [0i16; SAMPLES_PER_TICK];
        let mut got = 0u32;
        let mut active = false;
        let mut failed = false;
        for (i, s) in samples.iter_mut().enumerate() {
            if i > 0 {
                Timer::after(window).await;
            }
            // A preamble or header mid-burst: the reads measure a signal.
            match self.chip.irq_status().await {
                Ok(st) if !st.intersects(BURST_STOP) => {}
                _ => {
                    active = true;
                    break;
                }
            }
            match self.chip.rssi_inst().await {
                Ok(rssi) => *s = rssi,
                Err(_) => {
                    failed = true;
                    break;
                }
            }
            got += 1;
        }
        let done = !active && !failed;
        let latest = samples[SAMPLES_PER_TICK - 1];
        let median = if done {
            noise_floor::sort_and_median(&mut samples)
        } else {
            0
        };
        self.shared.cad.lock(|c| {
            let b = &mut c.borrow_mut().bursts;
            b.reads_ok = b.reads_ok.wrapping_add(got);
            if !done {
                if failed {
                    b.reads_busy = b.reads_busy.wrapping_add(1);
                }
                b.abandoned = b.abandoned.wrapping_add(1);
            }
        });
        if done {
            // Sorted, so the ends are the extremes.
            let spread = samples[SAMPLES_PER_TICK - 1].abs_diff(samples[0]);
            Burst::Sample {
                median,
                latest,
                spread,
            }
        } else {
            Burst::Abandoned { active }
        }
    }

    /// Books a burst that was folded into the floor. All counters are halved together.
    fn book_burst(&self, spread: u16) {
        self.shared.cad.lock(|c| {
            let b = &mut c.borrow_mut().bursts;
            b.bursts += 1;
            b.spread_sum = b.spread_sum.wrapping_add(u32::from(spread));
            if spread == 0 {
                b.degenerate += 1;
            }
            if b.bursts >= RSSI_BURST_STATS_CAP {
                b.bursts >>= 1;
                b.spread_sum >>= 1;
                b.degenerate >>= 1;
                b.reads_ok >>= 1;
                b.reads_busy >>= 1;
                b.abandoned >>= 1;
                b.dc_blocked >>= 1;
            }
        });
    }

    /// ZephCore `cadMaintenance` probe step, riding on a fresh quiet floor
    /// sample. True when the chip is left in a mode that needs no re-arm
    /// (the probe RX, or an RX already re-entered).
    async fn maybe_probe(&mut self, quiet: bool) -> bool {
        if !quiet || self.stage != Stage::Configured {
            return false;
        }
        let eligible = self.shared.cad.lock(|c| {
            let c = c.borrow();
            c.probe_interval_s != 0
                && c.probe_supported
                && !c.ctl.visiting()
                && !c.ctl.has_pending()
                && c.ctl.hw().base != 0
        });
        // The burst is old; a probe must never cost a reception.
        if !eligible || self.busy_now().await {
            return false;
        }
        let (level, params) = self.shared.cad.lock(|c| {
            let mut c = c.borrow_mut();
            let level = c.ctl.pick_probe_level();
            let h = *c.ctl.hw();
            let p = CadParams {
                det_peak: clamp_peak(h.base, level, h.pmin, h.pmax),
                det_min: CAD_DET_MIN,
                symbols: c.symbols,
            };
            (level, p)
        });
        let timeout_ms = max_payload_ms(self.cfg.sf, self.cfg.bw_hz);
        match self.chip.cad_probe(&params, timeout_ms).await {
            Ok(CadProbe::Free) => {
                self.shared.cad.lock(|c| {
                    let mut c = c.borrow_mut();
                    c.ctl.record_probe(level, false);
                    c.ctl.adapt();
                });
                self.enter_rx().await;
            }
            Ok(CadProbe::Busy) => {
                // The chip's own RX timeout starts now; the service waits for
                // its terminal IRQ a little longer than that.
                let deadline = Instant::now()
                    + Duration::from_millis(u64::from(timeout_ms) + PROBE_DEADLINE_SLACK_MS);
                self.shared.cad.lock(|c| {
                    let mut c = c.borrow_mut();
                    c.ctl.record_probe(level, true);
                    c.ctl.set_pending(
                        level,
                        i64::try_from(deadline.as_millis()).unwrap_or(i64::MAX),
                    );
                });
                self.probe_deadline = Some(deadline);
                self.rx_entry = Instant::now();
                // The probe RX must run to its terminal IRQ: no duty-cycle
                // watchdog resume while it does.
                self.dc_resume = false;
                // The chip is already in RX on the signal it found; re-entering
                // would destroy the reception being measured.
                self.gate.reset();
            }
            Ok(CadProbe::Unsupported) => {
                self.shared
                    .cad
                    .lock(|c| c.borrow_mut().probe_supported = false);
                self.enter_rx().await;
            }
            Err(_) => {
                self.enter_rx().await;
            }
        }
        true
    }

    /// Halve the CAD statistics every [`CAD_STATS_DECAY_MS`] (ZephCore
    /// `cadMaintenance`, so only while probing and not visiting).
    fn cad_decay(&self) {
        let now = now_ms();
        self.shared.cad.lock(|c| {
            let mut c = c.borrow_mut();
            if c.probe_interval_s == 0 || c.ctl.visiting() {
                return;
            }
            match c.last_decay_ms {
                None => c.last_decay_ms = Some(now),
                Some(t) if now.wrapping_sub(t) > CAD_STATS_DECAY_MS => {
                    c.ctl.decay_stats();
                    c.last_decay_ms = Some(now);
                }
                Some(_) => {}
            }
        });
    }

    /// An AGC reset the port asked for ([`RadioControl::reset_agc`](crate::RadioControl::reset_agc)): skipped unless the radio
    /// is configured, the chip needs AGC resets and no frame is arriving. Counts as activity, so
    /// the idle reset below waits its full silence again.
    async fn requested_agc_reset(&mut self) {
        if self.stage != Stage::Configured
            || !self.chip.caps().needs_agc_reset
            || self.receiving_now().await
        {
            return;
        }
        self.reset_agc_and_rearm(Instant::now()).await;
    }

    /// Resets the AGC and re-enters RX; `now` counts as activity. Shared by the idle reset and
    /// the requested one, so the chip sequence is compiled once.
    #[inline(never)]
    async fn reset_agc_and_rearm(&mut self, now: Instant) {
        self.leave_rx();
        // Leaves the chip out of RX by contract.
        if self.chip.agc_reset().await.is_ok() {
            self.enter_rx().await;
        } else {
            // Perhaps half calibrated: configure it afresh.
            self.pursue().await;
        }
        self.agc.last_activity = Some(now);
    }

    /// ZephCore `radioMaintenance` / `agcIdleMaintenance`.
    async fn maintenance(&mut self) {
        if self.stage != Stage::Configured || self.receiving_now().await {
            return;
        }
        if !self.chip.caps().needs_agc_reset {
            return;
        }
        let s = self.shared;
        // Errored frames are proof of life too: RF reached the demodulator.
        let total = s
            .recv
            .load(Ordering::Relaxed)
            .wrapping_add(s.recv_errors.load(Ordering::Relaxed));
        let now = Instant::now();
        match self.agc.last_activity {
            Some(since) if total == self.agc.rx_shadow => {
                let silent = now.saturating_duration_since(since);
                if silent >= Duration::from_millis(AGC_IDLE_RESET_MS)
                    && self.agc.frozen >= AGC_STUCK_RSSI_SAMPLES
                {
                    self.reset_agc_and_rearm(now).await;
                }
            }
            _ => {
                self.agc.rx_shadow = total;
                self.agc.last_activity = Some(now);
            }
        }
    }
}

#[cfg(test)]
mod tests;
