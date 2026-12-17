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

use core::fmt;

use meshcore::time::TimeSource;

use crate::cli::GpsInfo;
use crate::role::Sys;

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
}

/// Takes the pending fix and the device's switch from the board's GPS, if there is one. A fix with
/// a plausible UTC (not before [`MIN_GPS_UTC`] or `build_epoch`, the firmware's build day) sets the wall clock with [`TimeSource::Gps`].
pub fn poll(sys: &mut Sys<'_>, build_epoch: u32) -> GpsPoll {
    let Some(g) = sys.board.gps() else {
        return GpsPoll::default();
    };
    let toggled = g.take_ui_toggle();
    let Some(f) = g.take_fix() else {
        return GpsPoll { fix: None, toggled };
    };
    let now_ms = sys.env.ms.millis();
    // The fix waited in a queue: age its time by that.
    let before = sys.env.rtc.now();
    let clock = f
        .utc
        .map(|u| u.saturating_add(now_ms.wrapping_sub(f.at_ms) / 1000))
        // Not before the firmware's build day either: `time` and the app refuse that, and a
        // slew to such a time would run for years.
        .filter(|&t| t >= MIN_GPS_UTC && t >= build_epoch)
        .and_then(|t| {
            sys.env
                .rtc
                .set(t, TimeSource::Gps)
                .ok()
                // The fix's time, not the clock's: an earlier one is slewed to, and the clock
                // shows it only once the slew is done.
                .map(|()| t)
        });
    GpsPoll {
        fix: Some(AppliedFix {
            lat: f.lat_ndeg as f64 / 1e9,
            lon: f.lon_ndeg as f64 / 1e9,
            clock,
            step_secs: clock.map_or(0, |c| i64::from(c) - i64::from(before)),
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

    #[test]
    fn poll_without_a_receiver_is_empty() {
        let mut rig = crate::testkit::Rig::new();
        let mut sys = rig.sys();
        assert_eq!(poll(&mut sys, 0), GpsPoll::default());
    }
}
