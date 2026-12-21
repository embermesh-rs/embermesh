//! GPS: what the roles and the on-screen UI see of a receiver.
//!
//! The receiver itself (UART, power rail, duty cycle) lives in the platform crates; this module is
//! the sync, `no_std` contract between it and the roles:
//!
//! * [`nmea`] reads `GGA` and `RMC` sentences.
//! * [`GpsLink`] is the receiver as the roles see it, reached through
//!   [`Board::gps`](crate::board::Board::gps). A board without a GPS returns `None` there and
//!   every GPS command answers as ZephCore does without one.
//! * [`poll`] is the one place a role takes a validated fix: it sets the wall clock
//!   ([`TimeSource::Gps`], a trusted source) and hands back what the role has to anchor and store.
//! * [`GpsState`] is the plain snapshot the UI reads.
//! * [`guard`] is ZephCore 1.18.3's GPS guard (`gps guard`, `gps fence`, `gps ref`): the receiver
//!   checks every fix with it, [`poll`] every GPS time.

use core::fmt;

use meshcore::time::TimeSource;

use self::guard::{AlertAccept, GpsGuard, TimeJudgement};

use crate::cli::GpsInfo;
use crate::role::Sys;

pub mod guard;
pub mod nmea;

/// The earliest UNIX time a GPS fix may set the clock to (2025-01-01). A receiver that reports a
/// date a GPS week-number rollover (about 19.7 years) behind, or its own power-on default, is
/// refused rather than followed.
pub const MIN_GPS_UTC: u32 = 1_735_689_600;

/// A snapshot for the UI and for anything else that only looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpsState {
    /// The receiver is switched on (powered, or asleep between fixes of the duty cycle).
    pub on: bool,
    /// The last solution was a satellite fix.
    pub fix: bool,
    /// Satellites used in the last solution.
    pub sats: u8,
    /// Last known latitude in micro-degrees (0 until the first fix).
    pub lat_e6: i32,
    /// Last known longitude in micro-degrees (0 until the first fix).
    pub lon_e6: i32,
    /// Last known altitude in centimetres.
    pub alt_cm: i32,
    /// UNIX seconds of the last fix (0 until the first one).
    pub utc: u32,
}

/// A validated fix, waiting for a role to take it (five good solutions in a row).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpsFix {
    /// Latitude in nano-degrees.
    pub lat_ndeg: i64,
    /// Longitude in nano-degrees.
    pub lon_ndeg: i64,
    /// Altitude in centimetres.
    pub alt_cm: i32,
    /// Satellites used.
    pub sats: u8,
    /// UNIX seconds at `at_ms`, if the receiver gave a date.
    pub utc: Option<u32>,
    /// The millisecond clock when the fix was validated, to age `utc` by the time it queued.
    pub at_ms: u32,
    /// The operator confirmed this time with `gps guard accept`: the guard's judgement of it,
    /// recorded once the clock has taken the time ([`poll`]).
    pub approved: Option<TimeJudgement>,
}

/// The receiver as the roles see it. Every method takes `&self`: the implementation keeps its state
/// where its own task and the UI can reach it too.
pub trait GpsLink {
    /// A receiver is there: it came up and, once it was switched on, sent sentences. `false` makes
    /// every GPS command answer "not found".
    fn available(&self) -> bool;
    /// Switched on (requested; the duty cycle may have it asleep).
    fn enabled(&self) -> bool;
    /// Switches the receiver on or off. Does not touch the prefs.
    fn set_enabled(&self, on: bool);
    /// The snapshot for the UI.
    fn state(&self) -> GpsState;
    /// The duty-cycle facts for the CLI at `now_ms`.
    fn info(&self, now_ms: u32) -> GpsInfo;
    /// Wakes a sleeping receiver or extends the current search window (`gps sync`).
    fn request_fresh_fix(&self);
    /// The duty interval in force, seconds (0 = always on).
    fn poll_interval_s(&self) -> u32;
    /// Starts one acquisition (`gps once`): switches a receiver that is off on until its next
    /// fix or the end of the window, wakes one in standby. False if it cannot.
    fn start_once(&self) -> bool {
        false
    }
    /// Sets the first-fix window, seconds, 0 = no limit.
    fn set_first_fix_timeout_s(&self, _sec: u32) {}
    /// The fix statistics for `gps fix_stats`.
    fn fix_stats(&self) -> crate::cli::GpsFixStats {
        crate::cli::GpsFixStats::default()
    }
    /// Applies a duty interval live (the caller has clamped it).
    fn set_poll_interval_s(&self, sec: u32);
    /// Sets the longest standby that keeps the module's state; a longer one is a full power-off.
    fn set_standby_max_s(&self, sec: u32);
    /// Applies the settings that come from the prefs at boot. `server` selects the fixed 5-minute
    /// time-sync window of a repeater, room server or sensor.
    fn configure(&self, interval_s: u32, standby_max_s: u32, server: bool, enabled: bool);
    /// Writes `gps diag`'s receiver line.
    fn format_diag(&self, out: &mut dyn fmt::Write, now_ms: u32);
    /// A fix set the clock less than two hours ago: a phone's time sync is then ignored.
    fn time_synced(&self, now_ms: u32) -> bool;
    /// The validated fix, once.
    fn take_fix(&self) -> Option<GpsFix>;
    /// A switch made on the device (the UI or a button), once, for the role to put in its prefs.
    fn take_ui_toggle(&self) -> Option<bool>;
    /// Runs `f` on the receiver's GPS guard; false, without running it, when there is none.
    fn with_guard(&self, _f: &mut dyn FnMut(&mut GpsGuard)) -> bool {
        false
    }
    /// The GPS guard's judgement of a validated fix's GPS time against the clock (`clock`, UNIX
    /// seconds; `now_ms` the millisecond clock; `build_epoch` the firmware's build day), without
    /// changing anything ([`GpsGuard::judge_queued_time`]): `approved`, the fix's
    /// [`GpsFix::approved`], stands only while its alert does. Without a guard, `approved`.
    fn guard_judge_time(
        &self,
        approved: Option<TimeJudgement>,
        _gps_time: u32,
        _clock: u32,
        _now_ms: u32,
        _build_epoch: u32,
    ) -> Option<TimeJudgement> {
        approved
    }
    /// What became of a validated fix's GPS time ([`poll`]), called when the clock took it
    /// (`taken`) or the GPS guard refused it (a phone's time sync is taken again). The guard's
    /// judgement `j`, if any, is recorded in the guard: a refusal, or the time the clock took
    /// (the drift anchors). `corroborated`: the mesh agrees with the time taken, which vouches
    /// for it. Returns whether the clock's GPS time is vouched for
    /// ([`GpsGuard::is_time_vouched`]); only then is a phone's time sync ignored for a while.
    fn note_gps_time(
        &self,
        _j: Option<TimeJudgement>,
        _taken: bool,
        _corroborated: bool,
        _now_ms: u32,
    ) -> bool {
        true
    }
    /// The clock's GPS time is vouched for ([`GpsGuard::is_time_vouched`]); true without a
    /// guard.
    fn time_vouched(&self) -> bool {
        true
    }
    /// `gps guard accept`: judges the alerted GPS time of the current trusted fix. On
    /// [`AlertAccept::Accepted`] that fix is pending again, [`approved`](GpsFix::approved), for
    /// the role's next [`poll`] to set the clock and record it in the guard.
    fn guard_accept_alert(&self, _clock: u32, _now_ms: u32, _build_epoch: u32) -> AlertAccept {
        AlertAccept::NoAlert
    }
}

/// Applies the GPS settings of freshly loaded prefs (`apply_boot_prefs` and the companion's boot
/// in ZephCore): the duty cycle, the first-fix window and the GPS guard. A server (repeater, room
/// server, sensor) wants the fixed time-sync window and fences around its configured position;
/// a companion has no fence centre, its position follows the GPS.
pub fn apply_boot_prefs(g: &dyn GpsLink, p: &crate::prefs::NodePrefs, server: bool) {
    g.configure(
        p.gps_interval,
        p.gps_standby_max,
        server,
        p.gps_enabled != 0,
    );
    // `gps firstfix`: -1 keeps the built-in cold-start window.
    if let Ok(first_fix) = u32::try_from(p.gps_first_fix) {
        g.set_first_fix_timeout_s(first_fix);
    }
    g.with_guard(&mut |guard| {
        guard.set_enabled(p.gps_guard != 0);
        // -1 keeps the build default.
        if let Ok(m) = u32::try_from(p.gps_fence) {
            guard.set_fence(m);
        }
        if server {
            guard.set_reference(p.node_lat, p.node_lon);
        }
    });
}

/// The clock holds a GPS time set while it was unset that is not vouched for yet (see
/// [`AppliedFix::vouched`]): a repeater, room server or sensor then holds its automatic adverts.
/// Only images with a GPS have a guard (feature `gps-guard`); elsewhere this is false.
#[inline]
pub fn time_unvouched(board: &dyn crate::board::Board) -> bool {
    #[cfg(any(test, feature = "gps-guard"))]
    return board.gps().is_some_and(|g| !g.time_vouched());
    #[cfg(not(any(test, feature = "gps-guard")))]
    {
        let _ = board;
        false
    }
}

/// Tells the mesh time sync `ts` whether the clock holds a GPS time not vouched for
/// ([`time_unvouched`]), so it counts only senders heard before that time towards vouching for
/// it and how long the automatic adverts are held (`MeshTimeSync::note_gps_unvouched`;
/// `clock` is the wall clock now). The roles call it every step, after [`poll`]: that
/// covers a GPS time just set and one restored at boot. Returns the state.
pub fn track_unvouched(
    board: &dyn crate::board::Board,
    ts: &mut crate::ext::timesync::MeshTimeSync,
    now_ms: u32,
    clock: u32,
) -> bool {
    let unvouched = time_unvouched(board);
    if unvouched {
        ts.note_gps_unvouched(now_ms, clock);
    } else {
        ts.note_gps_vouched();
    }
    unvouched
}

/// Someone set the clock by hand (the CLI's `time` or `clock sync`, the app): the GPS guard's
/// drift anchor no longer describes it, and an alert about it is over
/// (`gps_guard_clock_set_manually`). Other sources (the mesh time sync, the GPS itself) leave the
/// anchor alone, so whoever can nudge the mesh time cannot reopen the guard's 10-minute window.
/// Only images with a GPS have a guard (feature `gps-guard`); elsewhere this does nothing.
#[inline]
pub fn note_clock_set(board: &dyn crate::board::Board, src: TimeSource) {
    #[cfg(any(test, feature = "gps-guard"))]
    if src == TimeSource::Manual
        && let Some(g) = board.gps()
    {
        g.with_guard(&mut GpsGuard::clock_set_manually);
    }
    #[cfg(not(any(test, feature = "gps-guard")))]
    let _ = (board, src);
}

/// What a role applies after [`poll`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GpsPoll {
    /// A new fix: its position in degrees, and the wall clock if the fix set it.
    pub fix: Option<AppliedFix>,
    /// The device's own on/off switch changed: put it in `prefs.gps_enabled` and save.
    pub toggled: Option<bool>,
}

/// A validated fix as a role uses it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AppliedFix {
    /// Latitude in degrees.
    pub lat: f64,
    /// Longitude in degrees.
    pub lon: f64,
    /// The time (UNIX seconds) the fix set the wall clock to; `None` if the fix carried no usable
    /// time. The clock shows it at once unless it was earlier than the time shown, which the
    /// clock slews back to. A role that has a replay floor anchors it here, and arms the mesh time sync's
    /// suppression: GPS is a trusted source, like a manual set.
    pub clock: Option<u32>,
    /// How far that set is from the time the clock showed before, seconds. Positive: the clock
    /// stepped forward by that much. Negative: the clock slews back, and has not moved yet.
    /// 0 without `clock`.
    pub step_secs: i64,
    /// The clock's GPS time is vouched for (false without `clock`): it was not set on an unset
    /// clock, or since then
    /// a manual set, an accepted alert or the mesh agreed with it. Until then a role keeps it
    /// out of its replay floor and what it signs, sends no automatic advert
    /// ([`time_unvouched`]), and does not hold off the mesh time sync.
    pub vouched: bool,
}

/// The mesh vouches for a GPS time set on an unset clock when its consensus lies within this
/// many seconds of it (the GPS guard's own first step, 10 minutes).
pub const VOUCH_TOL_SECS: u32 = 600;

/// Takes the pending fix and the device's switch from the board's GPS, if there is one. A fix with
/// a plausible UTC (not before [`MIN_GPS_UTC`] or the firmware's build day, `ts`'s) sets the
/// wall clock with [`TimeSource::Gps`]; the mesh time sync `ts` may vouch for it.
pub fn poll(sys: &mut Sys<'_>, ts: &crate::ext::timesync::MeshTimeSync) -> GpsPoll {
    let build_epoch = ts.build_epoch();
    let Some(g) = sys.board.gps() else {
        return GpsPoll::default();
    };
    let toggled = g.take_ui_toggle();
    let Some(f) = g.take_fix() else {
        return GpsPoll { fix: None, toggled };
    };
    let now_ms = sys.env.ms.millis();
    let before = sys.env.rtc.now();
    // The fix waited in a queue: age its time by that. Not before the firmware's build day:
    // `time` and the app refuse that, and a slew to such a time would run for years. This comes
    // before the guard, whose window opens a day earlier, so the guard never anchors on a time
    // the clock does not take.
    let time = f
        .utc
        .map(|u| u.saturating_add(now_ms.wrapping_sub(f.at_ms) / 1000))
        .filter(|&t| t >= MIN_GPS_UTC && t >= build_epoch);
    // The GPS guard: a current trusted fix, a plausible time, a step no larger than drift; a
    // time the operator accepted was judged already, and that holds while the alert does (a
    // `time` typed after `gps guard accept` ends it, and the time is judged again). Judged
    // without changing anything, recorded below once the clock has taken it (a refusal at
    // once). Only images with a GPS have one.
    #[cfg(any(test, feature = "gps-guard"))]
    let judgement =
        time.and_then(|t| g.guard_judge_time(f.approved, t, before, now_ms, build_epoch));
    #[cfg(not(any(test, feature = "gps-guard")))]
    let judgement: Option<TimeJudgement> = None;
    let refused = judgement.is_some_and(|j| !j.is_take());
    let clock = time.filter(|_| !refused).and_then(|t| {
        sys.env
            .rtc
            .set(t, TimeSource::Gps)
            .ok()
            // The fix's time, not the clock's: an earlier one is slewed to, and the clock
            // shows it only once the slew is done.
            .map(|()| t)
    });
    // A time set on an unset clock is vouched for once the mesh agrees with it: a majority of
    // long-tenured senders, and never past the bootstrap ceiling.
    #[cfg(any(test, feature = "gps-guard"))]
    let corroborated = clock.is_some_and(|t| ts.vouches_for_gps(now_ms, t, VOUCH_TOL_SECS));
    #[cfg(not(any(test, feature = "gps-guard")))]
    let corroborated = false;
    let noted = (clock.is_some() || refused)
        && g.note_gps_time(judgement, clock.is_some(), corroborated, now_ms);
    let vouched = noted && clock.is_some();
    GpsPoll {
        fix: Some(AppliedFix {
            lat: f.lat_ndeg as f64 / 1e9,
            lon: f.lon_ndeg as f64 / 1e9,
            clock,
            step_secs: clock.map_or(0, |c| i64::from(c) - i64::from(before)),
            vouched,
        }),
        toggled,
    }
}

/// `TELEM_PERM_LOCATION`: the requester may see the position.
pub const TELEM_PERM_LOCATION: u8 = 0x02;

/// What `ZephyrSensorManager::querySensors` adds for the GPS: with `TELEM_PERM_LOCATION` and the
/// GPS on, the last known position when there has been a real fix (never the 0, 0 of a receiver
/// that has not found one), and a request for a fresher fix so the next one is current.
pub fn append_location(
    g: &dyn GpsLink,
    perm_mask: u8,
    out: &mut crate::board::TelemetryLpp,
) -> bool {
    if perm_mask & TELEM_PERM_LOCATION == 0 || !g.enabled() {
        return false;
    }
    let added = g.info(0).position_ndeg.is_some_and(|(la, lo)| {
        let alt_m = g.state().alt_cm as f32 / 100.0;
        out.add_gps(1, ndeg_to_deg_f32(la), ndeg_to_deg_f32(lo), alt_m)
            .is_ok()
    });
    g.request_fresh_fix();
    added
}

/// Degrees as an `f32` from nano-degrees (truncated to 1e-5 degree, 1 m, which is what an `f32`
/// holds at 180 degrees anyway). Integer arithmetic until the last step: no soft-float `f64`.
pub fn ndeg_to_deg_f32(n: i64) -> f32 {
    (n / 10_000) as i32 as f32 / 100_000.0
}

/// Micro-degrees from nano-degrees, rounded to nearest.
pub fn ndeg_to_e6(n: i64) -> i32 {
    let r = if n >= 0 { 500 } else { -500 };
    ((n + r) / 1000) as i32
}

/// The `CliHost` methods that need the GPS, for a host with a `sys: &mut Sys` field.
macro_rules! gps_cli_host {
    () => {
        fn gps_detected(&self) -> bool {
            self.sys.board.gps().is_some_and(|g| g.available())
        }
        fn gps_enabled(&self) -> bool {
            self.sys.board.gps().is_some_and(|g| g.enabled())
        }
        fn gps_info(&self) -> Option<$crate::cli::GpsInfo> {
            let now = ::meshcore::time::MillisClock::millis(self.sys.env.ms);
            self.sys.board.gps().map(|g| g.info(now))
        }
        fn sensor_position(&self) -> (f64, f64) {
            let p = self.sys.board.gps().and_then(|g| g.info(0).position_ndeg);
            p.map_or((0.0, 0.0), |(la, lo)| (la as f64 / 1e9, lo as f64 / 1e9))
        }
        fn gps_request_fresh_fix(&mut self) {
            if let Some(g) = self.sys.board.gps() {
                g.request_fresh_fix();
            }
        }
        fn gps_start_once(&mut self) -> bool {
            self.sys.board.gps().is_some_and(|g| g.start_once())
        }
        fn gps_set_first_fix_timeout_sec(&mut self, sec: u32) {
            if let Some(g) = self.sys.board.gps() {
                g.set_first_fix_timeout_s(sec);
            }
        }
        fn gps_fix_stats(&self) -> $crate::cli::GpsFixStats {
            self.sys
                .board
                .gps()
                .map_or_else(Default::default, |g| g.fix_stats())
        }
        fn gps_format_diagnostics(&mut self, out: &mut dyn ::core::fmt::Write, _cap: usize) {
            let now = ::meshcore::time::MillisClock::millis(self.sys.env.ms);
            if let Some(g) = self.sys.board.gps() {
                g.format_diag(out, now);
            }
        }
        fn gps_diag_report(&mut self, out: &mut dyn ::core::fmt::Write, _cap: usize) {
            // No module configuration to report: the receiver streams NMEA with no handshake.
            let _ = out.write_str("no module configuration");
        }
        fn gps_set_standby_max_sec(&mut self, sec: u32) {
            if let Some(g) = self.sys.board.gps() {
                g.set_standby_max_s(sec);
            }
        }
        fn gps_set_poll_interval_sec(&mut self, sec: u32) {
            if let Some(g) = self.sys.board.gps() {
                g.set_poll_interval_s(sec);
            }
        }
        fn gps_poll_interval_sec(&self) -> u32 {
            self.sys.board.gps().map_or(0, |g| g.poll_interval_s())
        }
        // The GPS guard's commands (feature `gps-guard`, the images with a GPS).
        #[cfg(any(test, feature = "gps-guard"))]
        fn gps_guard(&mut self, f: &mut dyn FnMut(&mut $crate::gps::guard::GpsGuard)) -> bool {
            self.sys.board.gps().is_some_and(|g| g.with_guard(f))
        }
        #[cfg(any(test, feature = "gps-guard"))]
        fn gps_guard_status(&mut self, out: &mut dyn ::core::fmt::Write) {
            let now = ::meshcore::time::MillisClock::millis(self.sys.env.ms);
            if let Some(g) = self.sys.board.gps() {
                g.with_guard(&mut |guard| {
                    let _ = guard.format_status(out, now);
                });
            }
        }
        #[cfg(any(test, feature = "gps-guard"))]
        fn gps_guard_accept(&mut self) -> $crate::gps::guard::AlertAccept {
            let now = ::meshcore::time::MillisClock::millis(self.sys.env.ms);
            let (clock, build) = (self.clock_now(), self.build_epoch());
            self.sys
                .board
                .gps()
                .map_or($crate::gps::guard::AlertAccept::NoAlert, |g| {
                    g.guard_accept_alert(clock, now, build)
                })
        }
        fn sensor_num_settings(&self) -> usize {
            usize::from(self.gps_detected())
        }
        fn sensor_setting_name(&self, i: usize) -> Option<&str> {
            (i == 0 && self.gps_detected()).then_some("gps")
        }
        fn sensor_setting_value(&self, i: usize) -> Option<$crate::cli::SettingValue> {
            (i == 0 && self.gps_detected()).then(|| $crate::gps::on_off_text(self.gps_enabled()))
        }
        fn sensor_setting_by_key(&self, key: &str) -> Option<$crate::cli::SettingValue> {
            (key == "gps" && self.gps_detected())
                .then(|| $crate::gps::on_off_text(self.gps_enabled()))
        }
        fn sensor_set_setting(&mut self, key: &str, value: &str) -> bool {
            match self.sys.board.gps() {
                Some(g) if key == "gps" && g.available() => {
                    g.set_enabled(value.starts_with('1'));
                    true
                }
                _ => false,
            }
        }
    };
}
pub(crate) use gps_cli_host;

/// `1` or `0`, as a sensor setting value. Always inlined: the call sites are three, and an
/// out-of-line copy with its own `push` costs more than they do.
#[inline(always)]
pub fn on_off_text(on: bool) -> crate::cli::SettingValue {
    let mut s = crate::cli::SettingValue::new();
    let _ = s.push(if on { '1' } else { '0' });
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degrees_f32_from_nano_degrees() {
        assert_eq!(ndeg_to_deg_f32(0), 0.0);
        assert_eq!(ndeg_to_deg_f32(48_117_300_000), 48.1173);
        assert_eq!(ndeg_to_deg_f32(-33_854_666_667), -33.85466);
        assert_eq!(ndeg_to_deg_f32(-180_000_000_000), -180.0);
        assert_eq!(ndeg_to_deg_f32(180_000_000_000), 180.0);
        assert_eq!(ndeg_to_deg_f32(9_999), 0.0);
    }

    #[test]
    fn micro_degrees_round_to_nearest() {
        assert_eq!(ndeg_to_e6(0), 0);
        assert_eq!(ndeg_to_e6(48_117_300_000), 48_117_300);
        assert_eq!(ndeg_to_e6(499), 0);
        assert_eq!(ndeg_to_e6(500), 1);
        assert_eq!(ndeg_to_e6(-499), 0);
        assert_eq!(ndeg_to_e6(-500), -1);
        assert_eq!(ndeg_to_e6(-180_000_000_000), -180_000_000);
        assert_eq!(ndeg_to_e6(180_000_000_000), 180_000_000);
    }

    #[test]
    fn on_off_text_values() {
        assert_eq!(on_off_text(true).as_str(), "1");
        assert_eq!(on_off_text(false).as_str(), "0");
    }

    #[test]
    fn append_location_needs_permission_power_and_a_real_fix() {
        use crate::cli::{GpsInfo, GpsState as Duty};
        use crate::testkit::FakeGps;
        let g = FakeGps::default();
        let mut lpp = crate::board::TelemetryLpp::new();
        // Off: nothing, and no request to the receiver.
        assert!(!append_location(&g, TELEM_PERM_LOCATION, &mut lpp));
        assert_eq!(g.fresh.get(), 0);
        g.enabled.set(true);
        // On, no permission: nothing.
        assert!(!append_location(&g, 0x05, &mut lpp));
        assert_eq!(g.fresh.get(), 0);
        // On with permission, but never a fix: no position, and a fresher fix is asked for.
        assert!(!append_location(&g, TELEM_PERM_LOCATION, &mut lpp));
        assert!(lpp.is_empty());
        assert_eq!(g.fresh.get(), 1);
        g.info.set(Some(GpsInfo {
            state: Duty::Standby,
            satellites: 0,
            last_fix_age_s: 0,
            next_search_s: 0,
            acquiring_s: 0,
            fix_live: false,
            position_ndeg: Some((1_000_000_000, -2_000_000_000)),
        }));
        assert!(append_location(&g, TELEM_PERM_LOCATION, &mut lpp));
        // Channel 1, type GPS, 9 bytes.
        assert_eq!(lpp.len(), 11);
        assert_eq!(&lpp.as_bytes()[..2], &[1, 136]);
        assert_eq!(g.fresh.get(), 2);
    }

    /// A rig whose board has a GPS with a guard built on `BUILD`, a trusted fix just now (5 s
    /// of fixes, one a second) and the clock at `T`.
    fn guarded_rig() -> crate::testkit::Rig {
        let mut rig = crate::testkit::Rig::new();
        let g = crate::testkit::FakeGps::default();
        let mut guard = GpsGuard::new(BUILD, 1000);
        for i in 0..guard::STABLE_FIXES {
            guard.check_fix(
                47.5,
                19.05,
                8,
                12,
                T + u32::from(i),
                NOW - 4000 + 1000 * u32::from(i),
            );
        }
        assert!(guard.trusted_fix_is_current(NOW));
        *g.guard.borrow_mut() = Some(guard);
        rig.board.gps = Some(g);
        rig.clock.0.set(NOW);
        rig.rtc.0 = T;
        rig
    }

    const BUILD: u32 = 1_790_000_000;
    const T: u32 = BUILD + 86_400;
    /// A mesh time sync for firmware built on `BUILD`, that has heard nobody.
    const TS: crate::ext::timesync::MeshTimeSync =
        crate::ext::timesync::MeshTimeSync::new(false).with_build_epoch(BUILD);
    const NOW: u32 = 10_000;

    fn gps(rig: &crate::testkit::Rig) -> &crate::testkit::FakeGps {
        rig.board.gps.as_ref().expect("gps")
    }

    fn pending(rig: &crate::testkit::Rig, utc: u32, approved: Option<TimeJudgement>) {
        gps(rig).fix.set(Some(GpsFix {
            lat_ndeg: 47_500_000_000,
            lon_ndeg: 19_050_000_000,
            utc: Some(utc),
            at_ms: NOW,
            approved,
            ..GpsFix::default()
        }));
    }

    fn guard(rig: &crate::testkit::Rig) -> GpsGuard {
        gps(rig).guard.borrow().expect("guard")
    }

    fn guard_status(rig: &crate::testkit::Rig) -> std::string::String {
        let mut s = std::string::String::new();
        let _ = guard(rig).format_status(&mut s, NOW);
        s
    }

    fn polled_clock(rig: &mut crate::testkit::Rig) -> Option<u32> {
        poll(&mut rig.sys(), &TS).fix.and_then(|f| f.clock)
    }

    #[test]
    fn poll_lets_the_guard_refuse_a_time_but_takes_the_position() {
        let mut rig = guarded_rig();
        gps(&rig).synced.set(true);
        // An hour ahead of a plausible clock: refused, the clock stays, the position is taken,
        // and a phone may set the clock again.
        pending(&rig, T + 3600, None);
        let p = poll(&mut rig.sys(), &TS);
        let fix = p.fix.expect("fix");
        assert_eq!((fix.lat, fix.clock), (47.5, None));
        assert_eq!(rig.rtc.0, T);
        assert_eq!(guard_status(&rig), "ok 8sat time rej step 3600s");
        assert!(!gps(&rig).synced.get());
        // Within ten minutes: taken, and only now the GPS holds the clock.
        pending(&rig, T + 30, None);
        assert_eq!(polled_clock(&mut rig), Some(T + 30));
        assert_eq!(guard_status(&rig), "ok 8sat time ok +30s");
        assert!(gps(&rig).synced.get());
    }

    #[test]
    fn a_refused_time_stays_refused_for_the_fixes_after_it() {
        let mut rig = guarded_rig();
        // The same spoofed hour, fix after fix: never taken, never marked as synced.
        for _ in 0..5 {
            pending(&rig, T + 3600, None);
            assert_eq!(polled_clock(&mut rig), None);
            assert!(!gps(&rig).synced.get());
        }
        assert_eq!(rig.rtc.0, T);
    }

    #[test]
    fn a_time_before_the_build_day_never_reaches_the_guard() {
        // The guard's window opens a day before the build; the clock never takes such a time,
        // so the guard must not anchor on it either.
        let mut rig = guarded_rig();
        rig.rtc.0 = 0;
        pending(&rig, BUILD - 3600, None);
        assert_eq!(polled_clock(&mut rig), None);
        assert_eq!(guard_status(&rig), "ok 8sat time -");
        assert!(!gps(&rig).synced.get());
    }

    #[test]
    fn the_guard_records_a_time_only_once_the_clock_took_it() {
        struct Refusing;
        impl meshcore::time::RtcClock for Refusing {
            fn now(&self) -> u32 {
                T
            }
            fn set(&mut self, _t: u32, _src: TimeSource) -> Result<(), meshcore::time::ClockError> {
                Err(meshcore::time::ClockError::Unsupported)
            }
        }
        let mut rig = guarded_rig();
        pending(&rig, T + 30, None);
        let before = guard(&rig);
        let mut rtc = Refusing;
        let crate::testkit::Rig {
            clock,
            rng,
            link,
            console,
            board,
            radio,
            ..
        } = &mut rig;
        let mut sys = Sys {
            env: meshcore::dispatcher::Env {
                ms: clock,
                rtc: &mut rtc,
                rng,
            },
            link,
            console,
            board,
            radio,
        };
        assert_eq!(poll(&mut sys, &TS).fix.and_then(|f| f.clock), None);
        assert_eq!(guard(&rig), before);
        assert!(!gps(&rig).synced.get());
    }

    /// A guarded rig an hour on, its clock an hour behind the GPS for that hour (the alert is
    /// up), and the current fix queued as `gps guard accept` judged it.
    fn approved_rig() -> crate::testkit::Rig {
        let mut rig = guarded_rig();
        let mut g = guard(&rig);
        g.accept_time(T + 3600, T, NOW);
        g.check_fix(47.5, 19.05, 8, 12, T + 3600, NOW + 3_600_000);
        g.accept_time(T + 7200, T + 3600, NOW + 3_600_000);
        assert!(g.is_time_alert());
        rig.clock.0.set(NOW + 3_600_000);
        rig.rtc.0 = T + 3600;
        let j = g.judge_alerted_time(3600, T + 7200, NOW + 3_600_000);
        assert!(j.is_some());
        *gps(&rig).guard.borrow_mut() = Some(g);
        gps(&rig).fix.set(Some(GpsFix {
            utc: Some(T + 7200),
            at_ms: NOW + 3_600_000,
            approved: j,
            ..GpsFix::default()
        }));
        rig
    }

    fn status_later(rig: &crate::testkit::Rig) -> std::string::String {
        let mut s = std::string::String::new();
        let _ = guard(rig).format_status(&mut s, NOW + 3_600_000);
        s
    }

    #[test]
    fn poll_takes_an_approved_time_and_records_it() {
        // Judged at the CLI (`gps guard accept`), taken at the next poll.
        let mut rig = approved_rig();
        assert!(guard(&rig).is_time_alert());
        assert_eq!(polled_clock(&mut rig), Some(T + 7200));
        assert_eq!(rig.rtc.0, T + 7200);
        assert_eq!(status_later(&rig), "ok 8sat time ok manual");
        assert!(gps(&rig).synced.get());
    }

    #[test]
    fn a_manual_clock_set_after_an_accept_has_the_time_judged_again() {
        // `gps guard accept` then `time` before the next poll: the operator's clock stands, and
        // the queued GPS time is judged against it as any other.
        let mut rig = approved_rig();
        note_clock_set(&rig.board, TimeSource::Manual);
        assert_eq!(polled_clock(&mut rig), None);
        assert_eq!(rig.rtc.0, T + 3600);
        assert_eq!(status_later(&rig), "ok 8sat time rej step 3600s");
        assert!(!gps(&rig).synced.get());
        // Set by hand to within ten minutes of the GPS: taken, as an ordinary GPS time.
        let mut rig = approved_rig();
        rig.rtc.0 = T + 7200 - 10;
        note_clock_set(&rig.board, TimeSource::Manual);
        assert_eq!(polled_clock(&mut rig), Some(T + 7200));
        assert_eq!(status_later(&rig), "ok 8sat time ok +10s");
    }

    /// A mesh time sync for `BUILD` that has heard six senders agreeing with `t` at `NOW`, with
    /// the tenure a GPS vouch needs (three adverts each over more than 6 h, the last 100 s ago).
    fn mesh_agreeing_with(t: u32) -> crate::ext::timesync::MeshTimeSync {
        let mut ts = TS;
        for (back_s, back_ms) in [(21_700, 21_700_000), (10_000, 10_000_000), (100, 100_000)] {
            for i in 1..=6u8 {
                ts.note_advert(&[i; 32], t - back_s, 0, NOW.wrapping_sub(back_ms));
            }
        }
        ts
    }

    #[test]
    fn a_time_set_on_an_unset_clock_is_vouched_for_by_the_mesh_or_an_operator() {
        let mut rig = guarded_rig();
        // The clock lost its time: any time in the window sets it, but is not vouched for,
        // and a phone may still set the clock.
        rig.rtc.0 = 0;
        pending(&rig, T, None);
        let f = poll(&mut rig.sys(), &TS).fix.expect("fix");
        assert_eq!((f.clock, f.vouched), (Some(T), false));
        assert!(!gps(&rig).synced.get());
        // Later GPS times agree with the clock it set: still not vouched for.
        pending(&rig, T, None);
        let f = poll(&mut rig.sys(), &TS).fix.expect("fix");
        assert_eq!((f.clock, f.vouched), (Some(T), false));
        // A mesh that disagrees (an hour off) does not vouch; one within 10 minutes does.
        pending(&rig, T, None);
        let f = poll(&mut rig.sys(), &mesh_agreeing_with(T + 3600)).fix;
        assert_eq!(f.map(|f| f.vouched), Some(false));
        // Six fresh keys with only the hour of tenure a mesh step needs (a Sybil after a reboot)
        // do not vouch, though they agree.
        let mut sybil = TS;
        for (back_s, back_ms) in [(3700, 3_700_000), (100, 100_000)] {
            for i in 1..=6u8 {
                sybil.note_advert(&[i; 32], T - back_s, 0, NOW.wrapping_sub(back_ms));
            }
        }
        assert!(sybil.corroborates(NOW, T, VOUCH_TOL_SECS));
        pending(&rig, T, None);
        let f = poll(&mut rig.sys(), &sybil).fix;
        assert_eq!(f.map(|f| f.vouched), Some(false));
        pending(&rig, T, None);
        let f = poll(&mut rig.sys(), &mesh_agreeing_with(T + 590)).fix;
        assert_eq!(f.map(|f| f.vouched), Some(true));
        assert!(gps(&rig).synced.get());
        // An operator's clock set vouches too.
        let mut rig = guarded_rig();
        rig.rtc.0 = 0;
        pending(&rig, T, None);
        assert_eq!(
            poll(&mut rig.sys(), &TS).fix.map(|f| f.vouched),
            Some(false)
        );
        note_clock_set(&rig.board, TimeSource::Manual);
        pending(&rig, T, None);
        assert_eq!(poll(&mut rig.sys(), &TS).fix.map(|f| f.vouched), Some(true));
        // A refused time vouches for nothing.
        pending(&rig, T + 3600, None);
        assert_eq!(
            poll(&mut rig.sys(), &TS).fix.map(|f| (f.clock, f.vouched)),
            Some((None, false))
        );
    }

    #[test]
    fn only_a_manual_clock_set_drops_the_guard_anchor() {
        let mut rig = guarded_rig();
        pending(&rig, T + 3, None);
        assert!(polled_clock(&mut rig).is_some());
        // Right after a sync only drift is allowed: 60 s more is refused ...
        pending(&rig, T + 63, None);
        assert!(polled_clock(&mut rig).is_none());
        // ... a GPS or mesh set keeps the anchor, a manual set (CLI, app) drops it: 10 minutes
        // again.
        for src in [
            TimeSource::Gps,
            TimeSource::MeshConsensus,
            TimeSource::ClockReboot,
        ] {
            note_clock_set(&rig.board, src);
            pending(&rig, T + 63, None);
            assert!(polled_clock(&mut rig).is_none(), "{src:?}");
        }
        note_clock_set(&rig.board, TimeSource::Manual);
        pending(&rig, T + 63, None);
        assert_eq!(polled_clock(&mut rig), Some(T + 63));
        // A board without a GPS: nothing to tell.
        note_clock_set(&crate::testkit::FakeBoard::default(), TimeSource::Manual);
    }

    #[test]
    fn the_sync_learns_when_the_clock_holds_an_unvouched_gps_time() {
        use crate::ext::timesync::MeshTimeSync;
        let mut ts = MeshTimeSync::new(false);
        let mut board = crate::testkit::FakeBoard::default();
        // No GPS: nothing is unvouched.
        assert!(!track_unvouched(&board, &mut ts, 1_000, 1));
        assert_eq!(ts.gps_set_at(), None);
        board.gps = Some(crate::testkit::FakeGps::unvouched());
        assert!(track_unvouched(&board, &mut ts, 2_000, 2));
        assert!(ts.gps_set_at() == Some(2));
        // The first time is kept.
        assert!(track_unvouched(&board, &mut ts, 9_000, 9));
        assert!(ts.gps_set_at() == Some(2));
        // Vouched for: over.
        note_clock_set(&board, TimeSource::Manual);
        assert!(!track_unvouched(&board, &mut ts, 10_000, 10));
        assert_eq!(ts.gps_set_at(), None);
    }

    #[test]
    fn boot_prefs_configure_the_guard() {
        let rig = guarded_rig();
        let g = rig.board.gps.as_ref().expect("gps");
        let mut p = crate::prefs::NodePrefs::repeater(&crate::prefs::BuildDefaults::default());
        p.node_lat = 47.25;
        p.node_lon = -1.5;
        p.gps_guard = 0;
        p.gps_fence = 250;
        apply_boot_prefs(g, &p, true);
        let guard = g.guard.borrow().expect("guard");
        assert!(!guard.is_enabled());
        assert_eq!((guard.fence(), guard.reference()), (250, (47.25, -1.5)));
        // A companion has no centre; -1 keeps the build's fence.
        *g.guard.borrow_mut() = Some(GpsGuard::new(BUILD, 1000));
        p.gps_guard = 1;
        p.gps_fence = -1;
        apply_boot_prefs(g, &p, false);
        let guard = g.guard.borrow().expect("guard");
        assert!(guard.is_enabled());
        assert_eq!((guard.fence(), guard.reference()), (1000, (0.0, 0.0)));
        assert!(g.enabled.get());
    }

    #[test]
    fn poll_without_a_receiver_is_empty() {
        let mut rig = crate::testkit::Rig::new();
        let mut sys = rig.sys();
        assert_eq!(
            poll(&mut sys, &crate::ext::timesync::MeshTimeSync::new(false)),
            GpsPoll::default()
        );
    }
}
