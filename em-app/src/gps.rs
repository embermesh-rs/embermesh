//! The GPS receiver: its duty cycle, fix validation and the state everyone else reads.
//!
//! A port of ZephCore's `ZephyrGPSManager`: `OFF -> ACQUIRING -> STANDBY -> ACQUIRING ...`, a fix
//! is five consecutive solutions with at least four satellites, one validated fix per acquire
//! window, then the receiver is powered down until the next wake. The platform supplies a
//! [`GpsPort`] (UART, rail and reset pin); everything else is here and testable on the host.
//!
//! # Interface for the UI and other tasks
//!
//! * [`state`] is a [`GpsState`] snapshot: `on`, `fix`, `sats`, `lat_e6`, `lon_e6`, `alt_cm`, `utc`.
//! * [`set_on`] switches the receiver from the device (UI, button). The running role stores it in
//!   `prefs.gps_enabled` at its next step, so it survives a reboot.
//! * [`GpsHandle`] is the [`GpsLink`] a board hands to the roles ([`embermesh::board::Board::gps`]).
//!
//! # GPS guard
//!
//! Every fix passes ZephCore's GPS guard ([`embermesh::gps::guard`]) here, as in ZephCore's
//! `gnss_data_cb`: a rejected fix restarts the five-fix count, a settling one counts towards it
//! but is not the position, and only a trusted fix becomes the position and completes a
//! validated fix. The role checks the fix's time with the guard when it takes the fix.

use core::cell::RefCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embermesh::cli::{GpsFixStats, GpsInfo, GpsState as Duty};
use embermesh::gps::guard::{
    AlertAccept, DEFAULT_FENCE_M, GpsGuard, HDOP_UNKNOWN, TimeJudgement, Verdict,
};
use embermesh::gps::nmea::{Nmea, Solution, Solver};
pub use embermesh::gps::{GpsFix, GpsLink, GpsState, MIN_GPS_UTC};
use embermesh::role::MeshEvent;
use meshcore::time::TimeSource;

use crate::Cs;
use crate::signals::MESH;

/// Consecutive good solutions that make a validated fix (`GPS_GOOD_FIX_COUNT`).
const GOOD_FIXES: u8 = 5;
/// Satellites a solution needs to count as good (`GPS_MIN_SATELLITES`).
const MIN_SATS: u8 = 4;
/// The acquire window of a wake that keeps the module's state (`CONFIG_ZEPHCORE_GPS_FIX_TIMEOUT_SEC`).
const ACQUIRE_MS: u32 = 120_000;
/// The acquire window after a full power-off, the first since enabling, and a server's fixed
/// time-sync window (`CONFIG_ZEPHCORE_GPS_FIRST_FIX_TIMEOUT_SEC`, `GPS_REPEATER_SYNC_TIMEOUT_MS`).
const COLD_MS: u32 = 300_000;
/// The first window since boot must see a sentence within this long, or there is no module
/// (`GPS_PROBE_MS`).
const PROBE_MS: u32 = 10_000;
/// An always-on receiver hands a fix to the roles this often (the acquire window).
const PROMOTE_MS: u32 = ACQUIRE_MS;
/// A GPS-set clock keeps a phone's time sync out this long (`gps_has_time_sync`).
const SYNCED_MS: u32 = 2 * 60 * 60 * 1000;

/// What the board's receiver can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpsCaps {
    /// Standby keeps the module's state (backup supply, a standby pin) so the next wake is a hot
    /// start. Without it every standby is a full power-off and the wake gets the long window.
    pub standby_keeps_state: bool,
}

/// The receiver's UART, supply rail and reset pin.
///
/// The UART is open exactly while a [`GpsRx`] exists (it borrows the port), so a board can build
/// its buffered UART from the port's own pins and buffer without self-references.
#[allow(async_fn_in_trait)] // only implemented by a board, used in one spawned task
pub trait GpsPort {
    /// The open UART.
    type Rx<'a>: GpsRx
    where
        Self: 'a;
    /// Powers the module (rail on, reset pulsed and released) and opens the UART.
    async fn power_on(&mut self) -> Self::Rx<'_>;
    /// Cuts the rail and holds the module in reset. Called with no [`GpsRx`] alive; harmless when
    /// the module is already off.
    fn power_off(&mut self);
}

/// The open receiver UART.
#[allow(async_fn_in_trait)] // see GpsPort
pub trait GpsRx {
    /// Waits for bytes and reads up to `buf.len()` of them; 0 on an error. Cancel safe: bytes that
    /// arrive while it is not polled are kept in the UART's ring buffer.
    async fn read(&mut self, buf: &mut [u8]) -> usize;
}

/// What the core wants done to the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hw {
    On,
    Off,
}

/// Everything the task, the roles and the UI share. Under [`SHARED`]'s lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shared {
    // Requests, written by handles.
    want_on: bool,
    interval_s: u32,
    standby_max_s: u32,
    server: bool,
    fresh: bool,
    ui_toggle: Option<bool>,
    /// `gps once` switched the receiver on for one window: switch it off again after a fix or
    /// a window without one.
    once_off: bool,
    /// The cold-start window in milliseconds (`gps firstfix`); 0 = no limit.
    first_fix_ms: u32,
    // Published by the core.
    available: bool,
    duty: Duty,
    sats: u8,
    fix: bool,
    have_pos: bool,
    lat_ndeg: i64,
    lon_ndeg: i64,
    alt_cm: i32,
    utc: u32,
    last_fix_ms: Option<u32>,
    next_wake_ms: u32,
    /// When the current acquire window began.
    acq_since_ms: u32,
    /// The current window has validated a fix already (time to first fix is taken once).
    window_fixed: bool,
    /// `gps fix_stats`: the last and the longest time to first fix (ms), and the runs of
    /// windows with and without a fix.
    ttff_last_ms: u32,
    ttff_max_ms: u32,
    fix_run: u32,
    miss_run: u32,
    synced_at: Option<u32>,
    pending: Option<GpsFix>,
    /// The GPS guard (`gps guard`, `gps fence`, `gps ref`).
    guard: GpsGuard,
    /// When the position and `utc` (the last trusted fix) were taken, for `gps guard accept`.
    pos_at_ms: u32,
    ok: u32,
    bad: u32,
    power_on: u32,
    power_off: u32,
}

impl Shared {
    pub(crate) const fn new() -> Self {
        Self {
            want_on: false,
            interval_s: 0,
            standby_max_s: 0,
            server: false,
            fresh: false,
            ui_toggle: None,
            once_off: false,
            first_fix_ms: COLD_MS,
            available: false,
            duty: Duty::Off,
            sats: 0,
            fix: false,
            have_pos: false,
            lat_ndeg: 0,
            lon_ndeg: 0,
            alt_cm: 0,
            utc: 0,
            last_fix_ms: None,
            next_wake_ms: 0,
            acq_since_ms: 0,
            window_fixed: false,
            ttff_last_ms: 0,
            ttff_max_ms: 0,
            fix_run: 0,
            miss_run: 0,
            synced_at: None,
            pending: None,
            guard: GpsGuard::new(0, DEFAULT_FENCE_M),
            pos_at_ms: 0,
            ok: 0,
            bad: 0,
            power_on: 0,
            power_off: 0,
        }
    }
}

fn is_due(now: u32, t: u32) -> bool {
    now.wrapping_sub(t) as i32 >= 0
}

/// The duty-cycle state machine and the NMEA path. Owned by the task; every method works on the
/// shared state it is handed (locked by the caller), so the host tests need no executor.
#[derive(Clone, Debug)]
pub(crate) struct Core {
    caps: GpsCaps,
    nmea: Nmea,
    solver: Solver,
    /// The receiver is switched on (powered or in standby).
    on: bool,
    /// The interval the machine runs with (follows `Shared::interval_s` at the next service).
    interval_s: u32,
    good: u8,
    first_fix: bool,
    first_used: bool,
    standby_off: bool,
    /// Window timeout while acquiring, wake while in standby.
    deadline: Option<u32>,
    probe_pending: bool,
    probe_at: Option<u32>,
    probe_base: u32,
    last_promote: Option<u32>,
}

impl Core {
    pub(crate) const fn new(caps: GpsCaps) -> Self {
        Self {
            caps,
            nmea: Nmea::new(),
            solver: Solver::new(),
            on: false,
            interval_s: 0,
            good: 0,
            first_fix: false,
            first_used: false,
            standby_off: false,
            deadline: None,
            probe_pending: true,
            probe_at: None,
            probe_base: 0,
            last_promote: None,
        }
    }

    /// The soonest time something is due, if anything is.
    pub(crate) fn next_deadline(&self, now: u32) -> Option<u32> {
        match (self.deadline, self.probe_at) {
            (Some(a), Some(b)) => Some(
                if (a.wrapping_sub(now) as i32) <= (b.wrapping_sub(now) as i32) {
                    a
                } else {
                    b
                },
            ),
            (a, b) => a.or(b),
        }
    }

    /// The acquire window; `None` is no limit (`gps firstfix 0`, cold windows only).
    fn window_ms(&self, sh: &Shared) -> Option<u32> {
        if sh.server {
            Some(COLD_MS)
        } else if self.standby_off || (!self.first_fix && !self.first_used) {
            (sh.first_fix_ms != 0).then_some(sh.first_fix_ms)
        } else {
            Some(ACQUIRE_MS)
        }
    }

    fn start_acquiring(&mut self, sh: &mut Shared, now: u32) -> Hw {
        sh.duty = Duty::Acquiring;
        sh.acq_since_ms = now;
        sh.window_fixed = false;
        self.good = 0;
        self.nmea.reset_line();
        self.solver.clear();
        if self.probe_pending {
            self.probe_pending = false;
            self.probe_base = self.nmea.accepted();
            self.probe_at = Some(now.wrapping_add(PROBE_MS));
        }
        self.deadline = self
            .window_ms(sh)
            .filter(|_| self.interval_s != 0)
            .map(|w| now.wrapping_add(w));
        sh.power_on += 1;
        Hw::On
    }

    fn go_standby(&mut self, sh: &mut Shared, now: u32) -> Hw {
        sh.duty = Duty::Standby;
        self.good = 0;
        self.first_used = true;
        self.probe_at = None;
        self.standby_off = !self.caps.standby_keeps_state || self.interval_s > sh.standby_max_s;
        let ms = self.interval_s.saturating_mul(1000);
        self.deadline = Some(now.wrapping_add(ms));
        sh.next_wake_ms = now.wrapping_add(ms);
        sh.power_off += 1;
        Hw::Off
    }

    fn disable(&mut self, sh: &mut Shared) -> Hw {
        // A switch-off before the probe ran must not use up the boot probe.
        if self.probe_at.take().is_some() {
            self.probe_pending = true;
        }
        self.on = false;
        self.deadline = None;
        self.good = 0;
        self.first_fix = false;
        self.first_used = false;
        self.standby_off = false;
        self.last_promote = None;
        sh.duty = Duty::Off;
        sh.sats = 0;
        sh.fix = false;
        sh.synced_at = None;
        sh.power_off += 1;
        Hw::Off
    }

    /// Applies what handles asked for and what came due. At most one hardware action per call;
    /// the task calls again until it returns `None`.
    pub(crate) fn service(&mut self, sh: &mut Shared, now: u32) -> Option<Hw> {
        sh.ok = self.nmea.accepted();
        sh.bad = self.nmea.bad_checksums();
        let want = sh.want_on && sh.available;
        if want != self.on {
            if want {
                self.on = true;
                self.interval_s = sh.interval_s;
                return Some(self.start_acquiring(sh, now));
            }
            return Some(self.disable(sh));
        }
        if !self.on {
            return None;
        }
        if sh.interval_s != self.interval_s {
            self.interval_s = sh.interval_s;
            match sh.duty {
                Duty::Acquiring if self.interval_s == 0 => self.deadline = None,
                Duty::Acquiring => {
                    if self.deadline.is_none() {
                        self.deadline = self.window_ms(sh).map(|w| now.wrapping_add(w));
                    }
                }
                Duty::Standby if self.interval_s == 0 => {
                    return Some(self.start_acquiring(sh, now));
                }
                Duty::Standby => {
                    let ms = self.interval_s.saturating_mul(1000);
                    self.deadline = Some(now.wrapping_add(ms));
                    sh.next_wake_ms = now.wrapping_add(ms);
                }
                _ => {}
            }
        }
        if core::mem::take(&mut sh.fresh) {
            match sh.duty {
                Duty::Standby => return Some(self.start_acquiring(sh, now)),
                Duty::Acquiring if self.interval_s != 0 => {
                    self.deadline = self.window_ms(sh).map(|w| now.wrapping_add(w));
                }
                _ => {}
            }
        }
        if self.probe_at.is_some_and(|t| is_due(now, t)) {
            self.probe_at = None;
            if self.nmea.accepted() == self.probe_base {
                // No sentence: there is no module. Off, and not available until the next boot.
                sh.available = false;
                return Some(self.disable(sh));
            }
        }
        if self.deadline.is_some_and(|t| is_due(now, t)) {
            self.deadline = None;
            return match sh.duty {
                Duty::Standby => Some(self.start_acquiring(sh, now)),
                Duty::Acquiring => {
                    // A window with no validated fix.
                    if !sh.window_fixed {
                        sh.fix_run = 0;
                        sh.miss_run = sh.miss_run.saturating_add(1);
                    }
                    // `gps once` is over, fix or not.
                    if core::mem::take(&mut sh.once_off) {
                        sh.want_on = false;
                    }
                    Some(self.go_standby(sh, now))
                }
                _ => None,
            };
        }
        None
    }

    /// Feeds received bytes; the hardware action if a validated fix ended the window, and whether
    /// a fix was posted for the roles.
    pub(crate) fn on_bytes(
        &mut self,
        sh: &mut Shared,
        now: u32,
        bytes: &[u8],
    ) -> (Option<Hw>, bool) {
        let mut out = (None, false);
        for &b in bytes {
            if sh.duty != Duty::Acquiring {
                break;
            }
            let Some(sol) = self.nmea.feed(b).and_then(|s| self.solver.push(s)) else {
                continue;
            };
            let (hw, posted) = self.on_solution(sh, now, &sol);
            out.1 |= posted;
            if hw.is_some() {
                out.0 = hw;
                break;
            }
        }
        sh.ok = self.nmea.accepted();
        sh.bad = self.nmea.bad_checksums();
        out
    }

    fn on_solution(&mut self, sh: &mut Shared, now: u32, s: &Solution) -> (Option<Hw>, bool) {
        if !s.fix {
            sh.sats = s.sats;
            sh.fix = false;
            self.good = 0;
            sh.guard.no_fix(u32::from(s.sats));
            return (None, false);
        }
        // Zephyr's NMEA layer, which feeds ZephCore, publishes a fix only for a GGA and an RMC
        // of the same second, and drops a GGA whose HDOP does not parse: such a fix never
        // reaches ZephCore's guard or its fix count, so here it neither counts nor restarts.
        if !s.paired || s.hdop10 == HDOP_UNKNOWN {
            return (None, false);
        }
        // (0, 0) is a GGA/RMC mix-up, never a position; the guard does not see it either.
        if s.lat_ndeg == 0 && s.lon_ndeg == 0 {
            sh.fix = false;
            self.good = 0;
            return (None, false);
        }
        // The guard: each GPS second counts once; without a date the time of day tells them
        // apart.
        let verdict = sh.guard.check_fix(
            s.lat_ndeg as f64 / 1e9,
            s.lon_ndeg as f64 / 1e9,
            u32::from(s.sats),
            s.hdop10,
            s.utc.or(s.tod).unwrap_or(0),
            now,
        );
        if verdict == Verdict::Reject {
            self.good = 0;
            return (None, false);
        }
        let trusted = verdict == Verdict::Trusted;
        // Only a trusted fix is the position, its satellites and its time (ZephCore's
        // `current_pos` and `current_utc`); a fix without a date has no time (0).
        if trusted {
            sh.fix = true;
            sh.sats = s.sats;
            sh.have_pos = true;
            sh.lat_ndeg = s.lat_ndeg;
            sh.lon_ndeg = s.lon_ndeg;
            sh.alt_cm = s.alt_cm;
            sh.pos_at_ms = now;
            sh.utc = s.utc.unwrap_or(0);
        }
        if s.sats < MIN_SATS {
            self.good = 0;
            return (None, false);
        }
        // A settling fix still counts; validation waits for a trusted one.
        self.good = self.good.saturating_add(1);
        if self.good < GOOD_FIXES || !trusted {
            return (None, false);
        }
        // Validated.
        if !sh.window_fixed {
            sh.window_fixed = true;
            let ttff = now.wrapping_sub(sh.acq_since_ms);
            sh.ttff_last_ms = ttff;
            sh.ttff_max_ms = sh.ttff_max_ms.max(ttff);
            sh.fix_run = sh.fix_run.saturating_add(1);
            sh.miss_run = 0;
        }
        // `gps once`: the one fix is in; the service call after this switches the receiver off.
        sh.want_on &= !core::mem::take(&mut sh.once_off);
        let first_ever = !self.first_fix;
        self.first_fix = true;
        self.good = 0;
        sh.last_fix_ms = Some(now);
        // The clock and `synced_at` follow once the role has taken the time (`note_gps_time`).
        let post = |sh: &mut Shared| {
            sh.pending = Some(GpsFix {
                lat_ndeg: s.lat_ndeg,
                lon_ndeg: s.lon_ndeg,
                alt_cm: s.alt_cm,
                sats: s.sats,
                utc: s.utc,
                at_ms: now,
                approved: None,
            });
        };
        if self.interval_s != 0 {
            // One fix per window, then standby.
            self.deadline = None;
            post(sh);
            return (Some(self.go_standby(sh, now)), true);
        }
        // Always on: keep streaming; hand a fix over at most once per window, the first at once.
        let promote = first_ever
            || self
                .last_promote
                .is_none_or(|t| now.wrapping_sub(t) >= PROMOTE_MS);
        if promote {
            self.last_promote = Some(now);
            post(sh);
        }
        (None, promote)
    }
}

/// The shared state.
pub(crate) static SHARED: Mutex<Cs, RefCell<Shared>> = Mutex::new(RefCell::new(Shared::new()));
/// Wakes the task when a handle changed a request.
static WAKE: Signal<Cs, ()> = Signal::new();

/// The guard's clock time is not vouched for: a copy, renewed ([`sync_unvouched`]) wherever the
/// guard's state can change, that the retained clock reads without the lock (the panic handler
/// stores the clock too).
static UNVOUCHED: AtomicBool = AtomicBool::new(false);

fn with<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    SHARED.lock(|c| f(&mut c.borrow_mut()))
}

/// Renews [`UNVOUCHED`] from the guard.
fn sync_unvouched(s: &Shared) {
    UNVOUCHED.store(!s.guard.is_time_vouched(), Ordering::Relaxed);
}

/// The clock holds a time restored at boot from a retained block marked not vouched for, and no
/// guard holds that state for it: set by `crate::clock::restore_slew` before it sets the clock,
/// so the retained block it rewrites keeps the mark. `crate::clock::trust_restored` hands it to
/// the board's guard, if there is one; without a guard it stays until the clock is set by hand
/// ([`note_clock_source`]). It is apart from [`UNVOUCHED`] because the boot code renews that from
/// a guard that does not know the restored state yet (`sync_unvouched`).
static RESTORED_UNVOUCHED: AtomicBool = AtomicBool::new(false);

/// The clock holds a GPS time set on an unset clock that is not vouched for yet (or is about to:
/// see `guard_judge_time`), or restored from a block marked so ([`RESTORED_UNVOUCHED`]).
/// Lock-free, for the retained clock (`crate::clock::encode_now`).
pub fn time_unvouched() -> bool {
    UNVOUCHED.load(Ordering::Relaxed) || RESTORED_UNVOUCHED.load(Ordering::Relaxed)
}

/// Records whether the time restored at boot is vouched for ([`RESTORED_UNVOUCHED`]).
pub(crate) fn set_restored_unvouched(unvouched: bool) {
    RESTORED_UNVOUCHED.store(unvouched, Ordering::Relaxed);
}

/// Hands an unvouched restored time to the board's guard: the guard holds it from now on, and
/// [`UNVOUCHED`] with it, before the restored mark is dropped, so [`time_unvouched`] never reads
/// false in between.
pub(crate) fn hand_restored_to_guard(g: &dyn GpsLink) {
    g.with_guard(&mut GpsGuard::mark_unvouched);
    UNVOUCHED.store(true, Ordering::Relaxed);
    set_restored_unvouched(false);
}

/// The wall clock accepted a set from `src` (`crate::clock::RetainedSink`). A set by hand (the
/// CLI's `time` or `clock sync`, the app) vouches for the time, so it ends an unvouched restored
/// time that no guard holds. Other sources leave it, as they leave a guard's.
pub(crate) fn note_clock_source(src: TimeSource) {
    if src == TimeSource::Manual {
        set_restored_unvouched(false);
    }
}

fn ms() -> u32 {
    // The wrapping millisecond clock the mesh uses.
    Instant::now().as_millis() as u32
}

/// The snapshot for the UI. Cheap; call it as often as needed.
pub fn state() -> GpsState {
    with(|s| state_of(s))
}

fn state_of(s: &Shared) -> GpsState {
    GpsState {
        on: s.want_on && s.available,
        fix: s.fix,
        sats: s.sats,
        lat_e6: embermesh::gps::ndeg_to_e6(s.lat_ndeg),
        lon_e6: embermesh::gps::ndeg_to_e6(s.lon_ndeg),
        alt_cm: s.alt_cm,
        utc: s.utc,
    }
}

/// What the UI shows of the receiver, all read under one lock so that a fix that lands meanwhile
/// cannot pair a position with another fix's time.
#[cfg(feature = "ui")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiSnapshot {
    /// A module answered, or was not switched on yet ([`GpsLink::available`]).
    pub available: bool,
    /// The state, as [`state`] gives it.
    pub state: GpsState,
    /// When the stored position was measured, on the wrapping millisecond clock the mesh uses (the
    /// uptime in ms, 32 bits); `None` while there is no position. It is the time of the last
    /// trusted fix, which `last_fix_ms` is not: that one is set only by a validated fix.
    pub pos_at_ms: Option<u32>,
}

/// The receiver as the UI shows it, in one read.
#[cfg(feature = "ui")]
pub fn ui_snapshot() -> UiSnapshot {
    with(|s| UiSnapshot {
        available: s.available,
        state: state_of(s),
        pos_at_ms: s.have_pos.then_some(s.pos_at_ms),
    })
}

/// Switches the receiver on or off from the device (a page, a button). The role stores the
/// switch in `prefs.gps_enabled` at its next step.
pub fn set_on(on: bool) {
    ui_switch(on);
    MESH.raise(MeshEvent::GPS);
}

fn ui_switch(on: bool) {
    with(|s| {
        if s.available {
            s.want_on = on;
            s.ui_toggle = Some(on);
        }
    });
    WAKE.signal(());
}

/// [`set_on`] with the opposite of the current switch.
pub fn toggle() {
    set_on(!state().on);
}

/// The receiver as the roles see it ([`GpsLink`] over the shared state).
#[derive(Clone, Copy, Debug, Default)]
pub struct GpsHandle;

impl GpsLink for GpsHandle {
    fn available(&self) -> bool {
        with(|s| s.available)
    }
    fn enabled(&self) -> bool {
        with(|s| s.want_on)
    }
    fn set_enabled(&self, on: bool) {
        with(|s| {
            s.want_on = on;
            s.once_off = false;
        });
        WAKE.signal(());
    }
    fn start_once(&self) -> bool {
        let started = with(|s| {
            if !s.available {
                return false;
            }
            if s.want_on {
                // Already on: wake it or extend the window.
                s.fresh = true;
            } else {
                s.want_on = true;
                s.once_off = true;
            }
            true
        });
        WAKE.signal(());
        started
    }
    fn set_first_fix_timeout_s(&self, sec: u32) {
        with(|s| s.first_fix_ms = sec.saturating_mul(1000));
        WAKE.signal(());
    }
    fn fix_stats(&self) -> GpsFixStats {
        with(|s| GpsFixStats {
            last_ttff_ms: s.ttff_last_ms,
            max_ttff_ms: s.ttff_max_ms,
            consecutive_fixes: s.fix_run,
            consecutive_misses: s.miss_run,
        })
    }
    fn state(&self) -> GpsState {
        state()
    }
    fn info(&self, now_ms: u32) -> GpsInfo {
        with(|s| GpsInfo {
            state: s.duty,
            satellites: u32::from(s.sats),
            last_fix_age_s: s
                .last_fix_ms
                .map_or(u32::MAX, |t| now_ms.wrapping_sub(t) / 1000),
            next_search_s: if s.duty == Duty::Standby {
                let left = s.next_wake_ms.wrapping_sub(now_ms) as i32;
                u32::try_from(left / 1000).unwrap_or(0)
            } else {
                0
            },
            acquiring_s: if s.duty == Duty::Acquiring {
                now_ms.wrapping_sub(s.acq_since_ms) / 1000
            } else {
                0
            },
            fix_live: s.duty == Duty::Acquiring
                && s.last_fix_ms
                    .is_some_and(|t| now_ms.wrapping_sub(t) <= 2000),
            position_ndeg: s.have_pos.then_some((s.lat_ndeg, s.lon_ndeg)),
        })
    }
    fn request_fresh_fix(&self) {
        with(|s| s.fresh = true);
        WAKE.signal(());
    }
    fn poll_interval_s(&self) -> u32 {
        with(|s| s.interval_s)
    }
    fn set_poll_interval_s(&self, sec: u32) {
        with(|s| s.interval_s = sec);
        WAKE.signal(());
    }
    fn set_standby_max_s(&self, sec: u32) {
        with(|s| s.standby_max_s = sec);
    }
    fn configure(&self, interval_s: u32, standby_max_s: u32, server: bool, enabled: bool) {
        with(|s| {
            s.interval_s = interval_s;
            s.standby_max_s = standby_max_s;
            s.server = server;
            s.want_on = enabled;
        });
        WAKE.signal(());
    }
    fn format_diag(&self, out: &mut dyn fmt::Write, now_ms: u32) {
        let s = with(|s| *s);
        let _ = write!(
            out,
            "en:{} ok:{} sat:{} fix:{} fa:",
            u8::from(s.duty == Duty::Acquiring),
            s.ok,
            s.sats,
            u8::from(s.fix)
        );
        match s.last_fix_ms {
            Some(t) => {
                let _ = write!(out, "{}", now_ms.wrapping_sub(t));
            }
            None => {
                let _ = out.write_str("never");
            }
        }
        let _ = write!(out, " bc:{} sc:{} bad:{}", s.power_on, s.power_off, s.bad);
    }
    fn time_synced(&self, now_ms: u32) -> bool {
        with(|s| {
            s.synced_at
                .is_some_and(|t| now_ms.wrapping_sub(t) < SYNCED_MS)
        })
    }
    fn take_fix(&self) -> Option<GpsFix> {
        with(|s| s.pending.take())
    }
    fn take_ui_toggle(&self) -> Option<bool> {
        with(|s| s.ui_toggle.take())
    }
    fn with_guard(&self, f: &mut dyn FnMut(&mut GpsGuard)) -> bool {
        with(|s| {
            f(&mut s.guard);
            sync_unvouched(s);
        });
        true
    }
    fn guard_judge_time(
        &self,
        approved: Option<TimeJudgement>,
        gps_time: u32,
        clock: u32,
        now_ms: u32,
        build_epoch: u32,
    ) -> Option<TimeJudgement> {
        let j = with(|s| {
            s.guard.set_build_epoch(build_epoch);
            s.guard.judge_queued_time(approved, gps_time, clock, now_ms)
        });
        // The clock takes the time before the guard records it, and the retained clock stores
        // it then: mark it not vouched for already, so a reset in between keeps that.
        if j.leaves_unvouched() {
            UNVOUCHED.store(true, Ordering::Relaxed);
        }
        Some(j)
    }
    fn note_gps_time(
        &self,
        j: Option<TimeJudgement>,
        taken: bool,
        corroborated: bool,
        now_ms: u32,
    ) -> bool {
        with(|s| {
            if let Some(j) = j {
                s.guard.record_time(j, now_ms);
            }
            if corroborated {
                s.guard.vouch_time();
            }
            let vouched = s.guard.is_time_vouched();
            sync_unvouched(s);
            // A time not vouched for does not hold off the phone's, which may vouch for it.
            note_time(s, taken && vouched, now_ms);
            vouched
        })
    }
    fn time_vouched(&self) -> bool {
        // The roles ask every step: this also renews the copy after a time judged but not
        // taken (`guard_judge_time` marked it early).
        with(|s| {
            sync_unvouched(s);
            s.guard.is_time_vouched()
        })
    }
    fn guard_accept_alert(&self, clock: u32, now_ms: u32, build_epoch: u32) -> AlertAccept {
        let r = with(|s| accept_alert(s, clock, now_ms, build_epoch));
        if r == AlertAccept::Accepted {
            MESH.raise(MeshEvent::GPS);
        }
        r
    }
}

/// `gps_process_event`'s `gps_time_synced`: set once the clock has taken a GPS time, cleared
/// when the guard refused one (another source may set the clock meanwhile).
fn note_time(s: &mut Shared, taken: bool, now_ms: u32) {
    s.synced_at = taken.then_some(now_ms);
}

/// `gps_guard_accept`: the current trusted fix's time, aged to now, if it carries the alerted
/// offset; then the fix goes to the role again, approved, to set the clock, and the guard records
/// the accept once the clock has taken it.
fn accept_alert(s: &mut Shared, clock: u32, now_ms: u32, build_epoch: u32) -> AlertAccept {
    s.guard.set_build_epoch(build_epoch);
    if !s.guard.is_time_alert() {
        return AlertAccept::NoAlert;
    }
    // `utc` was taken with the position, at `pos_at_ms`; 0 when that fix had no date.
    let gps_time = if s.have_pos && s.utc != 0 {
        s.utc
            .saturating_add(now_ms.wrapping_sub(s.pos_at_ms) / 1000)
    } else {
        0
    };
    let offset = gps_time.wrapping_sub(clock) as i32;
    let judged = (gps_time != 0)
        .then(|| s.guard.judge_alerted_time(offset, gps_time, now_ms))
        .flatten();
    let Some(j) = judged else {
        return AlertAccept::NoFix;
    };
    // No new fix came: `last_fix_ms` (the fix's age, `gps fix`'s live fix) stays.
    s.pending = Some(GpsFix {
        lat_ndeg: s.lat_ndeg,
        lon_ndeg: s.lon_ndeg,
        alt_cm: s.alt_cm,
        sats: s.sats,
        utc: Some(gps_time),
        at_ms: now_ms,
        approved: Some(j),
    });
    AlertAccept::Accepted
}

/// Marks the receiver present. Call before [`run`] (or on its start): a board without one never
/// does, and every GPS command then answers "not found".
pub fn mark_present() {
    with(|s| s.available = true);
}

/// The longest the task sleeps with nothing due.
const IDLE: Duration = Duration::from_secs(3600);

/// How long until the core's next deadline.
fn wait_for(core: &Core) -> Duration {
    let now = ms();
    core.next_deadline(now).map_or(IDLE, |t| {
        Duration::from_millis(u64::from(t.wrapping_sub(now).min(i32::MAX as u32)))
    })
}

/// The GPS task: drives `port` by the duty cycle and publishes fixes. Never returns.
pub async fn run<P: GpsPort>(mut port: P, caps: GpsCaps) -> ! {
    mark_present();
    let mut core = Core::new(caps);
    loop {
        // Unpowered (off or in standby): wait for a reason to power on.
        let hw = loop {
            let now = ms();
            if let Some(hw) = with(|s| core.service(s, now)) {
                break hw;
            }
            let _ =
                embassy_futures::select::select(Timer::after(wait_for(&core)), WAKE.wait()).await;
        };
        match hw {
            Hw::Off => port.power_off(),
            Hw::On => powered(&mut port, &mut core).await,
        }
    }
}

/// One powered stretch: from power-on until the core says off.
async fn powered<P: GpsPort>(port: &mut P, core: &mut Core) {
    {
        let mut rx = port.power_on().await;
        let mut buf = [0u8; 64];
        loop {
            let now = ms();
            match with(|s| core.service(s, now)) {
                Some(Hw::Off) => break,
                // Already powered: nothing to do for a second power-on.
                Some(Hw::On) => continue,
                None => {}
            }
            match select3(rx.read(&mut buf), Timer::after(wait_for(core)), WAKE.wait()).await {
                Either3::First(n) => {
                    let (hw, posted) = with(|s| core.on_bytes(s, ms(), &buf[..n]));
                    if posted {
                        MESH.raise(MeshEvent::GPS);
                    }
                    if hw == Some(Hw::Off) {
                        break;
                    }
                    if n == 0 {
                        // A UART error: do not spin on it.
                        Timer::after(Duration::from_millis(50)).await;
                    }
                }
                Either3::Second(()) | Either3::Third(()) => {}
            }
        }
    }
    port.power_off();
}

#[cfg(test)]
mod tests {
    extern crate std;
    use std::string::String;
    use std::vec::Vec;

    use super::*;

    const T1: GpsCaps = GpsCaps {
        standby_keeps_state: false,
    };
    const HOT: GpsCaps = GpsCaps {
        standby_keeps_state: true,
    };

    fn sentence(body: &str) -> Vec<u8> {
        let cs = body.bytes().fold(0u8, |a, c| a ^ c);
        std::format!("${body}*{cs:02X}\r\n").into_bytes()
    }

    /// One second of receiver output: RMC then GGA. `date` is ddmmyy.
    fn epoch(sec: u32, q: u8, sats: u8, date: &str) -> Vec<u8> {
        let t = std::format!("1200{:02}.00", sec % 60);
        let mut v = sentence(&std::format!(
            "GNRMC,{t},{},4807.038,N,01131.000,E,0,0,{date},,,A",
            if q == 0 { 'V' } else { 'A' }
        ));
        v.extend(sentence(&std::format!(
            "GNGGA,{t},4807.038,N,01131.000,E,{q},{sats:02},0.9,545.4,M,46.9,M,,"
        )));
        v
    }

    struct Rig {
        core: Core,
        sh: Shared,
        now: u32,
        sec: u32,
    }

    impl Rig {
        fn new(caps: GpsCaps) -> Self {
            let mut sh = Shared::new();
            sh.available = true;
            sh.interval_s = 300;
            sh.standby_max_s = 3600;
            let mut core = Core::new(caps);
            // Most tests are about the duty cycle: no boot probe unless a test asks for it.
            core.probe_pending = false;
            Self {
                core,
                sh,
                now: 1000,
                sec: 0,
            }
        }
        fn service(&mut self) -> Vec<Hw> {
            let mut v = Vec::new();
            while let Some(h) = self.core.service(&mut self.sh, self.now) {
                v.push(h);
            }
            v
        }
        fn advance(&mut self, ms: u32) -> Vec<Hw> {
            self.now = self.now.wrapping_add(ms);
            self.service()
        }
        /// `n` seconds of epochs; returns the hardware actions and whether a fix was posted.
        fn feed(&mut self, n: u32, q: u8, sats: u8, date: &str) -> (Vec<Hw>, bool) {
            let (mut hw, mut posted) = (Vec::new(), false);
            for _ in 0..n {
                self.now = self.now.wrapping_add(1000);
                self.sec += 1;
                let (h, p) =
                    self.core
                        .on_bytes(&mut self.sh, self.now, &epoch(self.sec, q, sats, date));
                hw.extend(h);
                posted |= p;
            }
            (hw, posted)
        }
        fn on(&mut self) -> Vec<Hw> {
            self.sh.want_on = true;
            self.service()
        }
    }

    #[test]
    fn enabling_powers_on_and_a_fix_ends_the_window() {
        let mut r = Rig::new(T1);
        assert_eq!(r.service(), []);
        assert_eq!(r.on(), [Hw::On]);
        assert_eq!(r.sh.duty, Duty::Acquiring);
        // Four good solutions are not enough; the fifth validates the fix.
        let (hw, posted) = r.feed(4, 1, 8, "251126");
        assert!(hw.is_empty() && !posted, "{hw:?}");
        let (hw, posted) = r.feed(1, 1, 8, "251126");
        assert_eq!(hw, [Hw::Off]);
        assert!(posted);
        assert_eq!(r.sh.duty, Duty::Standby);
        let f = r.sh.pending.expect("fix");
        assert_eq!(
            (f.lat_ndeg, f.lon_ndeg, f.sats),
            (48_117_300_000, 11_516_666_667, 8)
        );
        assert_eq!(f.utc, Some(1_795_564_800 + 12 * 3600 + 5));
        assert!(r.sh.fix && r.sh.have_pos && r.sh.last_fix_ms.is_some());
        // The clock is the role's to set (`gps::poll`), which then reports it.
        assert!(r.sh.synced_at.is_none());
        // Standby lasts the interval, then it acquires again; the position stays known.
        assert_eq!(r.advance(299_000), []);
        assert_eq!(r.advance(1_000), [Hw::On]);
        assert!(r.sh.have_pos);
    }

    #[test]
    fn gps_once_switches_off_after_the_fix() {
        let mut r = Rig::new(T1);
        // As `start_once` does with the receiver off.
        r.sh.want_on = true;
        r.sh.once_off = true;
        assert_eq!(r.service(), [Hw::On]);
        let (hw, posted) = r.feed(5, 1, 8, "251126");
        assert_eq!(hw, [Hw::Off]);
        assert!(posted);
        // The request is spent and so is the switch; the service call powers the module down.
        assert!(!r.sh.once_off && !r.sh.want_on);
        assert_eq!(r.service(), [Hw::Off]);
        assert_eq!(r.sh.duty, Duty::Off);
        assert!(r.sh.have_pos, "the position stays known");
    }

    #[test]
    fn gps_once_switches_off_after_a_window_without_a_fix() {
        let mut r = Rig::new(T1);
        r.sh.want_on = true;
        r.sh.once_off = true;
        assert_eq!(r.service(), [Hw::On]);
        assert_eq!(r.advance(300_000), [Hw::Off, Hw::Off]);
        assert!(!r.sh.once_off && !r.sh.want_on);
        assert_eq!(r.sh.duty, Duty::Off);
        // A receiver the user switched on stays on after its windows.
        let mut r = Rig::new(T1);
        r.on();
        assert_eq!(r.advance(300_000), [Hw::Off]);
        assert!(r.sh.want_on && r.sh.duty == Duty::Standby);
    }

    #[test]
    fn fix_stats_count_windows_and_times_to_first_fix() {
        let mut r = Rig::new(T1);
        r.on();
        assert_eq!((r.sh.ttff_max_ms, r.sh.fix_run, r.sh.miss_run), (0, 0, 0));
        // A window with no fix.
        assert_eq!(r.advance(300_000), [Hw::Off]);
        assert_eq!((r.sh.fix_run, r.sh.miss_run), (0, 1));
        // The next one finds a fix after about five seconds.
        assert_eq!(r.advance(300_000), [Hw::On]);
        let (hw, _) = r.feed(5, 1, 8, "251126");
        assert_eq!(hw, [Hw::Off]);
        assert_eq!((r.sh.fix_run, r.sh.miss_run), (1, 0));
        assert_eq!(r.sh.ttff_last_ms, 5000);
        assert_eq!(r.sh.ttff_max_ms, 5000);
        // Then a miss again; the times stay, the runs restart.
        assert_eq!(r.advance(300_000), [Hw::On]);
        assert_eq!(r.advance(300_000), [Hw::Off]);
        assert_eq!((r.sh.fix_run, r.sh.miss_run), (0, 1));
        assert_eq!((r.sh.ttff_last_ms, r.sh.ttff_max_ms), (5000, 5000));
        // A slower fix raises the maximum only.
        assert_eq!(r.advance(300_000), [Hw::On]);
        r.feed(10, 0, 0, "251126");
        let (hw, _) = r.feed(5, 1, 8, "251126");
        assert_eq!(hw, [Hw::Off]);
        assert_eq!((r.sh.ttff_last_ms, r.sh.ttff_max_ms), (15_000, 15_000));
        assert_eq!(r.sh.fix_run, 1);
    }

    #[test]
    fn first_fix_timeout_sets_the_cold_window() {
        let mut r = Rig::new(T1);
        r.sh.first_fix_ms = 60_000;
        r.on();
        assert_eq!(r.advance(59_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
        // No limit: it acquires until it has a fix.
        let mut r = Rig::new(T1);
        r.sh.first_fix_ms = 0;
        r.on();
        assert_eq!(r.advance(3_600_000), []);
        assert_eq!(r.sh.duty, Duty::Acquiring);
        let (hw, _) = r.feed(5, 1, 8, "251126");
        assert_eq!(hw, [Hw::Off]);
        // A server keeps its fixed time-sync window.
        let mut r = Rig::new(T1);
        r.sh.server = true;
        r.sh.first_fix_ms = 0;
        r.on();
        assert_eq!(r.advance(299_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
    }

    #[test]
    fn needs_satellites_and_consecutive_good_solutions() {
        let mut r = Rig::new(T1);
        r.on();
        // Three satellites never validate, however long.
        let (hw, posted) = r.feed(20, 1, 3, "251126");
        assert!(hw.is_empty() && !posted);
        // The guard rejects them: not the position, and not what the receiver reports.
        assert!(!r.sh.fix && r.sh.sats == 0);
        // A gap resets the count: four good, one without a fix, four good.
        r.feed(4, 1, 8, "251126");
        r.feed(2, 0, 0, "251126");
        let (hw, posted) = r.feed(4, 1, 8, "251126");
        assert!(hw.is_empty() && !posted);
        assert!(!r.sh.fix);
        // No fix at all: not a fix, no position is invented.
        let mut r = Rig::new(T1);
        r.on();
        r.feed(30, 0, 0, "251126");
        assert!(!r.sh.fix && !r.sh.have_pos && r.sh.pending.is_none());
    }

    #[test]
    fn a_window_without_a_fix_times_out_into_standby() {
        // T1: no state-keeping standby, so the cold window every time.
        let mut r = Rig::new(T1);
        r.on();
        assert_eq!(r.advance(299_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
        assert_eq!(r.sh.duty, Duty::Standby);
        assert_eq!(r.advance(300_000), [Hw::On]);
        assert_eq!(r.advance(299_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);

        // A hot-start board: the first window is long, the next ones the normal 120 s.
        let mut r = Rig::new(HOT);
        r.on();
        assert_eq!(r.advance(300_000), [Hw::Off]);
        assert_eq!(r.advance(300_000), [Hw::On]);
        assert_eq!(r.advance(119_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
        // An interval over the standby limit is a full power-off: the long window again.
        let mut r = Rig::new(HOT);
        r.sh.interval_s = 7200;
        r.on();
        assert_eq!(r.advance(300_000), [Hw::Off]);
        assert_eq!(r.advance(7_200_000), [Hw::On]);
        assert_eq!(r.advance(299_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
    }

    #[test]
    fn a_server_uses_the_five_minute_window() {
        let mut r = Rig::new(HOT);
        r.sh.server = true;
        r.on();
        assert_eq!(r.advance(300_000), [Hw::Off]);
        assert_eq!(r.advance(300_000), [Hw::On]);
        assert_eq!(r.advance(299_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
    }

    #[test]
    fn always_on_never_sleeps_and_promotes_once_per_window() {
        let mut r = Rig::new(T1);
        r.sh.interval_s = 0;
        r.on();
        let (hw, posted) = r.feed(7, 1, 8, "251126");
        assert!(
            hw.is_empty() && posted,
            "the first fix is handed over at once"
        );
        assert_eq!(r.advance(3_600_000), []);
        assert!(r.sh.pending.take().is_some());
        r.core.last_promote = Some(r.now);
        let (hw, posted) = r.feed(60, 1, 8, "251126");
        assert!(hw.is_empty() && !posted, "not again within the window");
        let (_, posted) = r.feed(70, 1, 8, "251126");
        assert!(posted, "again after it");
        assert_eq!(r.sh.duty, Duty::Acquiring);
        // Back to a duty cycle: the open window gets its timeout.
        r.sh.interval_s = 300;
        r.service();
        assert_eq!(r.advance(300_000), [Hw::Off]);
    }

    #[test]
    fn no_sentences_means_no_module() {
        let mut r = Rig::new(T1);
        r.core.probe_pending = true;
        r.on();
        assert_eq!(r.advance(9_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
        assert!(!r.sh.available);
        assert_eq!(r.sh.duty, Duty::Off);
        // Asking again does nothing: not available until the next boot.
        r.sh.want_on = false;
        r.service();
        r.sh.want_on = true;
        assert_eq!(r.service(), []);
    }

    #[test]
    fn a_module_that_talks_passes_the_probe() {
        let mut r = Rig::new(T1);
        r.core.probe_pending = true;
        r.on();
        r.feed(3, 0, 0, "251126");
        assert_eq!(r.advance(10_000), []);
        assert!(r.sh.available);
        assert_eq!(r.core.probe_at, None);
        // Switched off before the probe could run: the next window probes again.
        let mut r = Rig::new(T1);
        r.core.probe_pending = true;
        r.on();
        r.advance(5_000);
        r.sh.want_on = false;
        assert_eq!(r.service(), [Hw::Off]);
        r.sh.want_on = true;
        assert_eq!(r.service(), [Hw::On]);
        assert!(r.core.probe_at.is_some());
    }

    #[test]
    fn switching_off_clears_the_search_but_keeps_the_position() {
        let mut r = Rig::new(HOT);
        r.on();
        r.feed(7, 1, 8, "251126");
        assert!(r.sh.have_pos);
        r.sh.want_on = false;
        assert_eq!(r.service(), [Hw::Off]);
        assert_eq!((r.sh.duty, r.sh.sats, r.sh.fix), (Duty::Off, 0, false));
        assert!(r.sh.have_pos, "the last known position stays for telemetry");
        assert_eq!(r.sh.synced_at, None);
        // On again: the first-fix window applies again.
        r.sh.want_on = true;
        assert_eq!(r.service(), [Hw::On]);
        assert_eq!(r.advance(299_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
    }

    #[test]
    fn a_fresh_fix_request_wakes_standby_or_extends_the_window() {
        let mut r = Rig::new(HOT);
        r.on();
        r.advance(300_000);
        assert_eq!(r.sh.duty, Duty::Standby);
        r.sh.fresh = true;
        assert_eq!(r.service(), [Hw::On]);
        // In an open window it restarts the timeout.
        r.advance(100_000);
        r.sh.fresh = true;
        assert_eq!(r.service(), []);
        assert_eq!(r.advance(119_999), []);
        assert_eq!(r.advance(1), [Hw::Off]);
        // Not while off.
        let mut r = Rig::new(HOT);
        r.sh.fresh = true;
        assert_eq!(r.service(), []);
    }

    #[test]
    fn interval_changes_apply_live() {
        let mut r = Rig::new(HOT);
        r.on();
        r.advance(300_000); // standby
        r.sh.interval_s = 60;
        assert_eq!(r.service(), []);
        assert_eq!(r.advance(60_000), [Hw::On]);
        // 0 in standby wakes at once.
        r.advance(120_000);
        assert_eq!(r.sh.duty, Duty::Standby);
        r.sh.interval_s = 0;
        assert_eq!(r.service(), [Hw::On]);
        assert_eq!(r.core.deadline, None);
    }

    /// One second at the position `lat` (`ddmm.mmmm`) with HDOP `hdop` (empty: none).
    fn epoch_at(sec: u32, lat: &str, hdop: &str) -> Vec<u8> {
        let t = std::format!("1200{:02}.00", sec % 60);
        let mut v = sentence(&std::format!(
            "GNRMC,{t},A,{lat},N,01131.000,E,0,0,251126,,,A"
        ));
        v.extend(sentence(&std::format!(
            "GNGGA,{t},{lat},N,01131.000,E,1,08,{hdop},545.4,M,46.9,M,,"
        )));
        v
    }

    impl Rig {
        fn feed_at(&mut self, n: u32, lat: &str, hdop: &str) -> (Vec<Hw>, bool) {
            let (mut hw, mut posted) = (Vec::new(), false);
            for _ in 0..n {
                self.now = self.now.wrapping_add(1000);
                self.sec += 1;
                let bytes = epoch_at(self.sec, lat, hdop);
                let (h, p) = self.core.on_bytes(&mut self.sh, self.now, &bytes);
                hw.extend(h);
                posted |= p;
            }
            (hw, posted)
        }
    }

    #[test]
    fn the_guard_keeps_an_implausible_fix_from_validating() {
        // HDOP over 4.0: never a fix, never a position.
        let mut r = Rig::new(T1);
        r.on();
        let (hw, posted) = r.feed_at(10, "4807.038", "4.1");
        assert!(hw.is_empty() && !posted && !r.sh.have_pos);
        assert_eq!(status(&r), "rej hdop time -");
        // 4.0 passes, truncated as Zephyr does (4.09 is 4.0).
        let (hw, posted) = r.feed_at(5, "4807.038", "4.09");
        assert!(posted && hw == [Hw::Off] && r.sh.have_pos);
    }

    fn status(r: &Rig) -> String {
        let mut st = String::new();
        r.sh.guard.format_status(&mut st, r.now).unwrap();
        st
    }

    #[test]
    fn a_fix_zephyr_would_not_publish_neither_counts_nor_restarts() {
        let mut r = Rig::new(T1);
        r.on();
        r.feed_at(3, "4807.038", "0.9");
        assert_eq!(status(&r), "settle 3/5 time -");
        // A GGA whose HDOP does not parse, and an RMC alone: ignored, the count goes on.
        r.feed_at(2, "4807.038", "");
        r.now += 1000;
        r.sec += 1;
        let t = std::format!("1200{:02}.00", r.sec % 60);
        let rmc = sentence(&std::format!(
            "GNRMC,{t},A,4807.038,N,01131.000,E,0,0,251126,,,A"
        ));
        r.core.on_bytes(&mut r.sh, r.now, &rmc);
        assert_eq!(status(&r), "settle 3/5 time -");
        assert!(!r.sh.have_pos && r.sh.sats == 0);
        let (_, posted) = r.feed_at(2, "4807.038", "0.9");
        assert!(posted && r.sh.have_pos);
    }

    #[test]
    fn a_rejected_fix_is_not_what_the_receiver_reports() {
        let mut r = Rig::new(T1);
        r.sh.interval_s = 0;
        r.on();
        r.feed_at(5, "4807.038", "0.9");
        assert!(r.sh.fix && r.sh.sats == 8);
        let (lat, utc) = (r.sh.lat_ndeg, r.sh.utc);
        // A jump of 2 km in a second: rejected; the position, satellites and time stay.
        r.feed_at(1, "4808.120", "0.9");
        assert_eq!(
            status(&r).split(' ').take(2).collect::<Vec<_>>(),
            ["rej", "jump"]
        );
        assert_eq!((r.sh.lat_ndeg, r.sh.utc, r.sh.sats), (lat, utc, 8));
    }

    #[test]
    fn the_fence_holds_a_server_to_its_position() {
        let mut r = Rig::new(T1);
        r.sh.server = true;
        // The configured position: 48.1173, 11.516667; the fix 2 km north is outside 1000 m.
        r.sh.guard.set_reference(48.1173, 11.516_666_667);
        r.on();
        let (_, posted) = r.feed_at(10, "4808.120", "0.9");
        assert!(!posted && !r.sh.have_pos);
        let mut st = String::new();
        r.sh.guard.format_status(&mut st, r.now).unwrap();
        assert_eq!(st, "rej fence 2.0km time -");
        // At the configured position it settles, then validates; a wider fence lets the other in.
        let (_, posted) = r.feed_at(5, "4807.038", "0.9");
        assert!(posted && r.sh.have_pos);
        let mut r2 = Rig::new(T1);
        r2.sh.guard.set_reference(48.1173, 11.516_666_667);
        r2.sh.guard.set_fence(5000);
        r2.on();
        assert!(r2.feed_at(5, "4808.120", "0.9").1);
        // Off: every fix is trusted at once.
        let mut r3 = Rig::new(T1);
        r3.sh.guard.set_reference(48.1173, 11.516_666_667);
        r3.sh.guard.set_enabled(false);
        r3.on();
        assert!(r3.feed_at(5, "4808.120", "9.9").1);
    }

    #[test]
    fn the_time_of_the_position_follows_trusted_fixes_only() {
        let mut r = Rig::new(T1);
        r.sh.server = true;
        r.sh.guard.set_reference(48.1173, 11.516_666_667);
        r.on();
        assert!(!r.sh.have_pos);
        // A trusted fix (at the reference) is the position, and its time is when it came.
        // Until the guard trusts the fixes (the fifth at the reference) there is no position.
        r.feed_at(4, "4807.038", "0.9");
        assert!(!r.sh.have_pos && r.sh.pos_at_ms == 0);
        r.feed_at(1, "4807.038", "0.9");
        assert!(r.sh.have_pos);
        let (lat, trusted_at) = (r.sh.lat_ndeg, r.sh.pos_at_ms);
        assert_eq!(trusted_at, r.now, "the time of the fifth epoch");
        // One 2 km away is rejected by the fence: neither the position nor its time moves.
        r.feed_at(1, "4808.120", "0.9");
        assert!(r.now != trusted_at, "the clock went on");
        assert_eq!((r.sh.lat_ndeg, r.sh.pos_at_ms), (lat, trusted_at));
        // More epochs that the guard does not trust do not move it either.
        r.feed_at(3, "4808.120", "0.9");
        assert_eq!((r.sh.lat_ndeg, r.sh.pos_at_ms), (lat, trusted_at));
    }

    #[test]
    fn a_settling_fix_counts_but_validation_waits_for_trust() {
        let mut r = Rig::new(T1);
        r.on();
        // Four fixes, then a hop of 2 km: the guard's count restarts at 1, the receiver's goes
        // on; validation comes at the fifth fix at the new place, not before.
        r.feed_at(4, "4807.038", "0.9");
        let (_, posted) = r.feed_at(4, "4808.120", "0.9");
        assert!(!posted && !r.sh.have_pos);
        let (_, posted) = r.feed_at(1, "4808.120", "0.9");
        assert!(posted && r.sh.have_pos);
    }

    /// What `gps::poll` does with a validated fix's GPS time, on the receiver's guard: judged,
    /// then recorded (the clock "takes" every time it is offered here) and reported.
    fn offer_time(sh: &mut Shared, gps_time: u32, clock: u32, now: u32, build: u32) -> bool {
        sh.guard.set_build_epoch(build);
        let j = sh.guard.judge_time(gps_time, clock, now);
        sh.guard.record_time(j, now);
        note_time(sh, j.is_take(), now);
        j.is_take()
    }

    #[test]
    fn the_guard_checks_the_time_and_an_alert_can_be_accepted() {
        const BUILD: u32 = 1_795_478_400;
        let mut r = Rig::new(T1);
        r.sh.interval_s = 0; // always on: fixes keep coming
        r.on();
        r.feed_at(5, "4807.038", "0.9");
        let f = r.sh.pending.take().expect("fix");
        let t = f.utc.expect("utc");
        assert!(offer_time(&mut r.sh, t, t - 3, r.now, BUILD));
        assert!(r.sh.synced_at.is_some());
        // The clock an hour behind: past the drift budget, so refused, and a phone may set the
        // clock again; the fixes after it do not mark it synced again.
        assert!(!offer_time(&mut r.sh, t, t - 3600, r.now, BUILD));
        assert!(r.sh.synced_at.is_none());
        r.feed_at(30, "4807.038", "0.9");
        assert!(r.sh.synced_at.is_none());
        // No alert yet.
        assert_eq!(
            accept_alert(&mut r.sh, t - 3600, r.now, BUILD),
            AlertAccept::NoAlert
        );
        // An hour of the same offset raises the alert.
        let clock = t - 3600;
        for _ in 0..60 {
            r.feed_at(60, "4807.038", "0.9");
            let utc = r.sh.utc;
            assert!(!offer_time(&mut r.sh, utc, clock + (utc - t), r.now, BUILD));
        }
        assert!(r.sh.guard.is_time_alert());
        // A stale fix cannot be accepted.
        let later = r.now + 6000;
        let clock_now = clock + (r.sh.utc - t);
        assert_eq!(
            accept_alert(&mut r.sh, clock_now + 6, later, BUILD),
            AlertAccept::NoFix
        );
        // A current one can: it goes to the role again, approved, with the time aged to now;
        // the guard records it only when the role's clock has taken it. No new fix came, so
        // the last fix keeps its age (`gps fix` does not show the old position as live).
        let before = r.sh.guard;
        let fix_ms = r.sh.last_fix_ms;
        r.now += 4000;
        let clock_now = clock_now + 4;
        assert_eq!(
            accept_alert(&mut r.sh, clock_now, r.now, BUILD),
            AlertAccept::Accepted
        );
        assert_eq!(r.sh.guard, before);
        assert_eq!(r.sh.last_fix_ms, fix_ms);
        let f = r.sh.pending.expect("approved fix");
        let j = f.approved.expect("judged");
        assert!(j.is_take() && f.utc == Some(r.sh.utc + 4));
        r.sh.guard.record_time(j, r.now);
        assert!(!r.sh.guard.is_time_alert());
        assert!(status(&r).ends_with("time ok manual"), "{}", status(&r));
    }

    #[test]
    fn an_accept_never_ages_a_time_from_another_fix() {
        const BUILD: u32 = 1_795_478_400;
        let mut r = Rig::new(T1);
        r.sh.interval_s = 0;
        r.on();
        r.feed_at(5, "4807.038", "0.9");
        let t = r.sh.utc;
        let clock = t - 3600;
        for _ in 0..61 {
            r.feed_at(60, "4807.038", "0.9");
            let utc = r.sh.utc;
            offer_time(&mut r.sh, utc, clock + (utc - t), r.now, BUILD);
        }
        assert!(r.sh.guard.is_time_alert());
        // The latest trusted fix came without a date: no time to accept, not an old one aged.
        r.now += 1000;
        r.sec += 1;
        let tt = std::format!("1200{:02}.00", r.sec % 60);
        let mut b = sentence(&std::format!(
            "GNRMC,{tt},A,4807.038,N,01131.000,E,0,0,,,,A"
        ));
        b.extend(sentence(&std::format!(
            "GNGGA,{tt},4807.038,N,01131.000,E,1,08,0.9,545.4,M,46.9,M,,"
        )));
        r.core.on_bytes(&mut r.sh, r.now, &b);
        assert_eq!(r.sh.utc, 0);
        assert_eq!(
            accept_alert(&mut r.sh, clock + 3700, r.now, BUILD),
            AlertAccept::NoFix
        );
    }

    #[test]
    fn a_validated_fix_does_not_mark_the_clock_synced_by_itself() {
        let mut r = Rig::new(T1);
        r.on();
        r.feed(8, 1, 8, "251126");
        assert!(r.sh.pending.is_some() && r.sh.synced_at.is_none());
        // The role took its time.
        note_time(&mut r.sh, true, r.now);
        assert_eq!(r.sh.synced_at, Some(r.now));
        note_time(&mut r.sh, false, r.now);
        assert_eq!(r.sh.synced_at, None);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn the_snapshot_has_state_availability_and_the_time_of_the_position_together() {
        let _statics = crate::lock_statics();
        with(|s| *s = Shared::new());
        let snap = ui_snapshot();
        assert_eq!((snap.available, snap.pos_at_ms), (false, None));
        assert_eq!(snap.state, state());
        with(|s| {
            s.pos_at_ms = 123;
            s.available = true;
            s.want_on = true;
        });
        let snap = ui_snapshot();
        assert_eq!(snap.pos_at_ms, None, "a time alone is not a position");
        assert!(snap.available && snap.state.on);
        with(|s| s.have_pos = true);
        assert_eq!(ui_snapshot().pos_at_ms, Some(123));
        // Switching the receiver off leaves the position, and so its time.
        with(|s| s.want_on = false);
        let snap = ui_snapshot();
        assert_eq!((snap.state.on, snap.pos_at_ms), (false, Some(123)));
        with(|s| *s = Shared::new());
    }

    #[test]
    fn the_handle_reports_what_the_core_published() {
        // The statics are shared with the retained clock's tests (`crate::clock`).
        let _statics = crate::lock_statics();
        let h = GpsHandle;
        with(|s| *s = Shared::new());
        set_restored_unvouched(false);
        assert!(!h.available());
        assert_eq!(state(), GpsState::default());
        mark_present();
        h.configure(300, 3600, false, true);
        assert!(h.available() && h.enabled() && state().on);
        assert_eq!(h.poll_interval_s(), 300);
        with(|s| {
            s.duty = Duty::Standby;
            s.next_wake_ms = 10_000;
            s.have_pos = true;
            s.lat_ndeg = -33_854_666_667;
            s.lon_ndeg = 151_209_300_000;
            s.alt_cm = 1234;
            s.utc = 7;
            s.fix = true;
            s.sats = 9;
            s.last_fix_ms = Some(4_000);
        });
        let i = h.info(6_000);
        assert_eq!(
            (i.state, i.satellites, i.last_fix_age_s, i.next_search_s),
            (Duty::Standby, 9, 2, 4)
        );
        assert_eq!(i.position_ndeg, Some((-33_854_666_667, 151_209_300_000)));
        let st = state();
        assert_eq!(
            (st.lat_e6, st.lon_e6, st.alt_cm, st.utc, st.sats),
            (-33_854_667, 151_209_300, 1234, 7, 9)
        );
        // Past its wake time the standby countdown is 0, not wrapped.
        assert_eq!(h.info(20_000).next_search_s, 0);
        // Live only while acquiring with a fix at most 2000 ms old (milliseconds, not seconds).
        assert!(!i.fix_live && i.acquiring_s == 0, "standby");
        with(|s| {
            s.duty = Duty::Acquiring;
            s.acq_since_ms = 1_000;
        });
        let live = h.info(6_000);
        assert!(live.fix_live && live.acquiring_s == 5);
        assert!(!h.info(6_001).fix_live, "2001 ms old");
        with(|s| s.duty = Duty::Standby);
        // Time sync lasts two hours.
        with(|s| s.synced_at = Some(1_000));
        assert!(h.time_synced(1_000 + SYNCED_MS - 1));
        assert!(!h.time_synced(1_000 + SYNCED_MS));
        // A GPS time set on an unset clock is not vouched for: a phone may still set the
        // clock, until the mesh agrees (or the clock is set by hand).
        with(|s| {
            s.guard.set_enabled(false);
            s.guard.set_build_epoch(1_790_000_000);
        });
        let unset = with(|s| s.guard.judge_time(1_800_000_000, 0, 0));
        assert!(!h.note_gps_time(Some(unset), true, false, 2_000));
        assert!(!h.time_synced(2_000));
        assert!(h.note_gps_time(None, true, true, 2_000));
        assert!(h.time_synced(2_000));
        // The retained clock's copy of the state: vouched for now. A GPS time about to set an
        // unset clock marks it at once, before the clock stores the time.
        assert!(h.time_vouched() && !time_unvouched());
        let j = h.guard_judge_time(None, 1_800_000_000, 0, 2_000, 1_790_000_000);
        assert!(j.is_some_and(|j| j.is_take()));
        assert!(time_unvouched());
        let block = crate::clock::encode_now(1_800_000_000);
        assert_eq!(
            crate::clock::decode_vouched(block),
            Some((1_800_000_000, false))
        );
        // Not taken after all: the copy follows the guard again at the next look.
        assert!(h.time_vouched() && !time_unvouched());
        // A warm reset restores an unvouched time: the role anchors nothing and the guard holds
        // it as not vouched for, until it is (here by hand).
        let r = crate::clock::Restored {
            shown: 1_800_000_000,
            target: None,
            vouched: false,
        };
        let mut role = crate::clock::tests::TrustLog::default();
        assert!(!crate::clock::trust_restored(
            &mut role,
            Some(&h),
            r,
            1_800_000_000,
            2_000
        ));
        assert_eq!(role.trusted, None);
        assert!(!h.time_vouched() && time_unvouched());
        h.with_guard(&mut GpsGuard::clock_set_manually);
        assert!(h.time_vouched() && !time_unvouched());
        with(|s| s.guard.set_enabled(true));
        // The UI's switch is reported once.
        ui_switch(false);
        assert!(!h.enabled());
        assert_eq!(h.take_ui_toggle(), Some(false));
        assert_eq!(h.take_ui_toggle(), None);
        // The UI glue (`set_on`, `toggle`) switches the receiver and queues the prefs update.
        toggle();
        assert!(state().on && h.enabled());
        assert_eq!(h.take_ui_toggle(), Some(true));
        set_on(false);
        assert!(!state().on);
        assert_eq!(h.take_ui_toggle(), Some(false));
        // A fix is handed over once.
        with(|s| s.pending = Some(GpsFix::default()));
        assert!(h.take_fix().is_some() && h.take_fix().is_none());
        let mut d = String::new();
        h.format_diag(&mut d, 6_000);
        assert!(d.starts_with("en:0 ok:") && d.contains("fa:2000 "), "{d}");
        with(|s| s.last_fix_ms = None);
        let mut d = String::new();
        h.format_diag(&mut d, 6_000);
        assert!(d.contains("fa:never"), "{d}");
    }
}
