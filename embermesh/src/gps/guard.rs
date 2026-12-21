//! The GPS guard: anti-spoofing checks on GPS fixes and GPS time.
//!
//! A port of ZephCore 1.18.3's `helpers/gps_guard.{h,cpp}` (upstream MeshCore's `GPS_GUARD`,
//! `src/helpers/sensors/GpsGuard.h`), with the clock, the build day and the region passed in so it
//! runs on the host. A spoofed GPS can move a fixed node anywhere and push its clock into the
//! future, which breaks timestamps and replay protection until the clock is set by hand; the guard
//! keeps an implausible fix from becoming the position and an implausible GPS time from setting
//! the clock.
//!
//! * [`GpsGuard::check_fix`]: the satellites, the HDOP, the optional region box, the fence around
//!   a reference position, the jump speed from the last trusted fix, and [`STABLE_FIXES`]
//!   consecutive fixes within [`STABLE_M`] of each other.
//! * [`GpsGuard::accept_time`]: GPS time only while a trusted fix is current, inside
//!   `[build day - 1 day, + 10 years]`, and once the clock is plausible only a step of up to
//!   [`TIME_MAX_STEP`] seconds; after the first accepted sync only one the size of clock drift.
//! * A GPS time that disagrees with the clock by the same offset for [`ALERT_MIN`] minutes raises
//!   an alert; [`GpsGuard::accept_alerted_time`] (`gps guard accept`) clears it.
//!
//! The constants, the arithmetic (the haversine in `f32` on differences taken in `f64`, as
//! ZephCore does for the nRF52840's single-precision FPU) and the status text are ZephCore's.
//!
//! Hardening over ZephCore, invisible to an honest receiver and to every oracle vector:
//! * a NaN coordinate or distance rejects a fix (ZephCore's `>` comparisons let it pass), and a
//!   reference that is not a position on the Earth is no reference (the fence is off);
//! * a fix counts towards [`STABLE_FIXES`] only [`STABLE_MIN_MS`] after the last one that did,
//!   so a burst of fixes with made-up timestamps cannot make a position trusted in one second;
//! * a GPS time is judged ([`GpsGuard::judge_time`]) without changing anything, and the verdict
//!   is recorded ([`GpsGuard::record_time`]) once the clock really took it;
//! * the drift budget is also checked against a fixed anchor (the first GPS time taken after a
//!   manual set or an accepted alert, kept up to [`WALK_ANCHOR_MS`]), so GPS times that each
//!   step within the drift allowed since the last one cannot walk the clock away a few seconds
//!   at a time (ZephCore re-anchors on every accepted time);
//! * a GPS time taken while the clock was unset (outside the plausible window) is not vouched
//!   for ([`GpsGuard::is_time_vouched`]) until the clock is set by hand or the mesh agrees with
//!   it: the roles then do not anchor their replay floor or what they sign to it, and send no
//!   automatic adverts;
//! * an unset clock takes a GPS time only up to two years after the build
//!   ([`GpsGuard::max_unset_epoch`], the mesh bootstrap ceiling), not ten: with no clock to
//!   compare against, a spoofed time years ahead would otherwise be taken.

use core::fmt::{self, Write};

use crate::cli::util::write_fixed;

/// Fewer satellites reject a fix (`GPS_GUARD_MIN_SATS`).
pub const MIN_SATS: u32 = 4;
/// A larger HDOP, in tenths, rejects a fix (`GPS_GUARD_MAX_HDOP10`, HDOP 4.0).
pub const MAX_HDOP10: u8 = 40;
/// Consecutive consistent fixes that make a fix trusted (`GPS_GUARD_STABLE_FIXES`).
pub const STABLE_FIXES: u8 = 5;
/// Consecutive fixes further apart than this, metres, restart the count (`GPS_GUARD_STABLE_M`).
pub const STABLE_M: u32 = 100;
/// A faster move from the last trusted fix rejects a fix, km/h (`GPS_GUARD_MAX_SPEED_KMH`).
pub const MAX_SPEED_KMH: u32 = 250;
/// The largest step a GPS time may make to a plausible clock, seconds (`GPS_GUARD_TIME_MAX_STEP`).
pub const TIME_MAX_STEP: i32 = 600;
/// The drift allowed after a sync: this many seconds ... (`GPS_GUARD_TIME_DRIFT_BASE`)
pub const TIME_DRIFT_BASE: u64 = 5;
/// ... plus this many parts per million of the time since it (`GPS_GUARD_TIME_DRIFT_PPM`).
pub const TIME_DRIFT_PPM: u64 = 100;
/// Minutes of a steady GPS-clock disagreement that raise the alert (`GPS_GUARD_ALERT_MIN`).
pub const ALERT_MIN: u32 = 60;
/// Seconds the disagreement may vary and still count as the same (`GPS_GUARD_ALERT_TOLERANCE`).
pub const ALERT_TOLERANCE: i32 = 60;
/// A trusted fix is current this long, milliseconds (`GPS_GUARD_TRUSTED_MS`).
pub const TRUSTED_MS: u32 = 5000;
/// The largest fence, metres: half the Earth's circumference (`GPS_GUARD_FENCE_MAX_M`).
pub const FENCE_MAX_M: u32 = 20_000_000;
/// The fence when the prefs hold none (`CONFIG_ZEPHCORE_GPS_GUARD_FENCE_M`).
pub const DEFAULT_FENCE_M: u32 = 1000;
/// The drift anchor of the walk check moves to the time then taken once it is this old,
/// milliseconds (a day: the 32-bit millisecond clock wraps after 49 days).
pub const WALK_ANCHOR_MS: u32 = 86_400_000;
/// The HDOP of a fix that reported none (`GPS_GUARD_HDOP_UNKNOWN`).
pub const HDOP_UNKNOWN: u8 = 255;
/// A fix counts towards [`STABLE_FIXES`] only this long, milliseconds, after the last one that
/// did (EmberMesh: receivers report once a second; ZephCore counts by GPS second alone).
pub const STABLE_MIN_MS: u32 = 900;

/// What [`GpsGuard::check_fix`] makes of a fix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Implausible: not stored, and the stable count starts over.
    Reject,
    /// Plausible, but the stable count is not reached yet: not stored.
    Settle,
    /// Store it.
    Trusted,
}

/// What `gps guard accept` found (`gps_guard_accept`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertAccept {
    /// The alerted GPS time was taken; the clock is set from it.
    Accepted,
    /// There is no time alert (`-ENOENT`).
    NoAlert,
    /// No current trusted fix with the alerted offset (`-EAGAIN`).
    NoFix,
}

/// Why a fix was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FixWhy {
    Coord,
    Sats,
    Hdop,
    Region,
    Fence,
    Jump,
}

impl FixWhy {
    const fn text(self) -> &'static str {
        match self {
            Self::Coord => "coord",
            Self::Sats => "sats",
            Self::Hdop => "hdop",
            Self::Region => "region",
            Self::Fence => "fence",
            Self::Jump => "jump",
        }
    }
}

/// The fix half of the status (`_fix_status`), kept as data and written on demand.
#[derive(Clone, Copy, Debug, PartialEq)]
enum FixStatus {
    /// `no fix`: nothing yet, or the guard was switched back on.
    None,
    /// `no fix <n>sat`: the receiver has no fix.
    NoFix(u32),
    /// `rej <why>[ <d>km]`, with the distance in metres when there was one.
    Rejected(FixWhy, f64),
    /// `settle <n>/5`.
    Settle(u8),
    /// `ok <n>sat`.
    Ok(u32),
}

/// Why a GPS time was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimeWhy {
    NoFix,
    Range,
    Step,
}

impl TimeWhy {
    const fn text(self) -> &'static str {
        match self {
            Self::NoFix => "nofix",
            Self::Range => "range",
            Self::Step => "step",
        }
    }
}

/// The time half of the status (`_time_status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimeStatus {
    /// `-`: none yet.
    None,
    /// `rej <why>[ <step>s]`.
    Rejected(TimeWhy, i32),
    /// `ok <+offset>s`.
    Ok(i32),
    /// `ok manual`: taken by `gps guard accept`.
    OkManual,
}

/// What [`GpsGuard::judge_time`] or [`GpsGuard::judge_alerted_time`] found, for
/// [`GpsGuard::record_time`] to record once the clock is set (or at once, for a refusal).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeJudgement {
    kind: Judged,
    /// The clock was outside the plausible window (unset): a time taken is not vouched for.
    unset: bool,
    /// Taken: GPS minus clock, seconds. Refused: the step that was too large, or 0.
    secs: i32,
    /// The GPS time judged.
    time: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Judged {
    /// The guard is off: nothing to record.
    Off,
    /// Take it; it anchors the drift budget.
    Take,
    /// Take it: `gps guard accept`.
    TakeManual,
    /// Refuse it.
    Refuse(TimeWhy),
}

impl TimeJudgement {
    /// The time may set the clock.
    pub const fn is_take(&self) -> bool {
        !matches!(self.kind, Judged::Refuse(..))
    }

    /// Recorded once the clock took it, it leaves the clock's time not vouched for: a GPS time
    /// on an unset clock, other than the operator's accepted one.
    pub const fn leaves_unvouched(&self) -> bool {
        self.unset && matches!(self.kind, Judged::Take | Judged::Off)
    }
}

/// A latitude and longitude box, degrees.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Region {
    lat_min: f64,
    lat_max: f64,
    lon_min: f64,
    lon_max: f64,
}

/// The guard's settings and state (`GpsGuard`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpsGuard {
    min_epoch: u32,
    enabled: bool,
    ref_lat: f64,
    ref_lon: f64,
    /// The reference is a position on the Earth (and not 0, 0): the fence applies.
    ref_valid: bool,
    fence_m: u32,
    region: Option<Region>,

    have_trusted: bool,
    last_trusted_ms: u32,
    last_trusted_lat: f64,
    last_trusted_lon: f64,
    cand_lat: f64,
    cand_lon: f64,
    cand_time: u32,
    /// When the last fix that counted towards the stable count came, milliseconds.
    cand_counted_ms: u32,
    stable_count: u8,
    fix_status: FixStatus,

    time_status: TimeStatus,
    time_accepted: bool,
    last_time_accept_ms: u32,
    /// The walk check's anchor: a GPS time taken (the clock's target, not what a slewing clock
    /// shows) and when, milliseconds; `walk_anchored` false for none.
    walk_anchored: bool,
    walk_time: u32,
    walk_ms: u32,
    /// The clock holds a GPS time taken while it was unset, not yet vouched for.
    unvouched: bool,
    time_disagree: bool,
    time_disagree_offset: i32,
    time_disagree_since_ms: u32,
    time_alert: bool,
}

impl Default for GpsGuard {
    fn default() -> Self {
        Self::new(0, DEFAULT_FENCE_M)
    }
}

/// The earliest plausible GPS time for a build day: the day before it.
const fn min_epoch(build_epoch: u32) -> u32 {
    build_epoch.saturating_sub(86_400)
}

impl GpsGuard {
    /// A guard, on, for a firmware built on `build_epoch` (UNIX seconds), with a fence of
    /// `fence_m` metres (0 = off) and no reference.
    pub const fn new(build_epoch: u32, fence_m: u32) -> Self {
        Self {
            min_epoch: min_epoch(build_epoch),
            enabled: true,
            ref_lat: 0.0,
            ref_lon: 0.0,
            ref_valid: false,
            fence_m,
            region: None,
            have_trusted: false,
            last_trusted_ms: 0,
            last_trusted_lat: 0.0,
            last_trusted_lon: 0.0,
            cand_lat: 0.0,
            cand_lon: 0.0,
            cand_time: 0,
            cand_counted_ms: 0,
            stable_count: 0,
            fix_status: FixStatus::None,
            time_status: TimeStatus::None,
            time_accepted: false,
            last_time_accept_ms: 0,
            walk_anchored: false,
            walk_time: 0,
            walk_ms: 0,
            unvouched: false,
            time_disagree: false,
            time_disagree_offset: 0,
            time_disagree_since_ms: 0,
            time_alert: false,
        }
    }

    /// Sets the build day the time window starts from (UNIX seconds).
    pub fn set_build_epoch(&mut self, build_epoch: u32) {
        self.min_epoch = min_epoch(build_epoch);
    }

    /// The great-circle distance in metres (haversine). The differences are taken in `f64`, the
    /// trigonometry in `f32` (the nRF52840's FPU is single precision): still sub-metre at fence
    /// distances.
    pub fn distance_m(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
        const R: f32 = 6_371_000.0;
        const D2R: f32 = 0.017_453_292;
        let dlat = (lat2 - lat1) as f32 * D2R;
        let dlon = (lon2 - lon1) as f32 * D2R;
        let s1 = libm::sinf(dlat / 2.0);
        let s2 = libm::sinf(dlon / 2.0);
        let mut a =
            s1 * s1 + libm::cosf(lat1 as f32 * D2R) * libm::cosf(lat2 as f32 * D2R) * s2 * s2;
        if a > 1.0 {
            a = 1.0;
        }
        2.0 * f64::from(R) * f64::from(libm::atan2f(libm::sqrtf(a), libm::sqrtf(1.0 - a)))
    }

    /// Rejects fixes outside this box from now on. ZephCore sets it from its build
    /// configuration only; no EmberMesh image sets one.
    pub fn set_region(&mut self, lat_min: f64, lat_max: f64, lon_min: f64, lon_max: f64) {
        self.region = Some(Region {
            lat_min,
            lat_max,
            lon_min,
            lon_max,
        });
    }

    /// Switches the guard on or off (`gps guard on|off`). A change starts it over: fresh stable
    /// fixes, no alert.
    pub fn set_enabled(&mut self, enabled: bool) {
        if enabled == self.enabled {
            return;
        }
        self.enabled = enabled;
        self.have_trusted = false;
        self.stable_count = 0;
        self.time_accepted = false;
        self.walk_anchored = false;
        self.time_disagree = false;
        self.time_alert = false;
        self.fix_status = FixStatus::None;
        self.time_status = TimeStatus::None;
    }

    /// The guard is on.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Sets the fence's centre, degrees; 0, 0 is none and turns the fence off, and so does a
    /// centre that is not a position on the Earth (not finite, or out of range). `gps ref` shows
    /// it as given either way.
    pub fn set_reference(&mut self, lat: f64, lon: f64) {
        self.ref_lat = lat;
        self.ref_lon = lon;
        self.ref_valid = (lat != 0.0 || lon != 0.0)
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon);
    }

    /// The fence's centre, degrees (`gps ref`).
    pub const fn reference(&self) -> (f64, f64) {
        (self.ref_lat, self.ref_lon)
    }

    /// Sets the fence radius, metres; 0 = off (`gps fence <m>`).
    pub fn set_fence(&mut self, metres: u32) {
        self.fence_m = metres;
    }

    /// The fence radius, metres (`gps fence`).
    pub const fn fence(&self) -> u32 {
        self.fence_m
    }

    /// A GPS time has disagreed with the clock by the same offset for an hour or more.
    pub const fn is_time_alert(&self) -> bool {
        self.time_alert
    }

    /// The earliest plausible GPS time: the build day less one day.
    pub const fn min_epoch(&self) -> u32 {
        self.min_epoch
    }

    /// The latest plausible GPS time: ten years after [`min_epoch`](Self::min_epoch).
    pub const fn max_epoch(&self) -> u32 {
        self.min_epoch.wrapping_add(10 * 365 * 86_400)
    }

    /// The latest GPS time an unset clock takes: the build day plus
    /// [`BOOTSTRAP_MAX_AHEAD_SECS`](crate::ext::timesync::BOOTSTRAP_MAX_AHEAD_SECS) (two years),
    /// the ceiling of the mesh time sync's bootstrap step.
    pub const fn max_unset_epoch(&self) -> u32 {
        self.min_epoch
            .saturating_add(86_400)
            .saturating_add(crate::ext::timesync::BOOTSTRAP_MAX_AHEAD_SECS as u32)
    }

    /// A trusted fix arrived within [`TRUSTED_MS`] of `now_ms`.
    pub fn trusted_fix_is_current(&self, now_ms: u32) -> bool {
        self.have_trusted && now_ms.wrapping_sub(self.last_trusted_ms) <= TRUSTED_MS
    }

    /// Checks a fix: `lat`, `lon` in degrees, `hdop10` in tenths ([`HDOP_UNKNOWN`] = none),
    /// `gps_time` the fix's UNIX time (each GPS second is counted once), `now_ms` a wrapping
    /// millisecond clock. With the guard off every fix is trusted.
    pub fn check_fix(
        &mut self,
        lat: f64,
        lon: f64,
        sats: u32,
        hdop10: u8,
        gps_time: u32,
        now_ms: u32,
    ) -> Verdict {
        if !self.enabled {
            return Verdict::Trusted;
        }
        let mut dist = 0.0;
        // `contains` rejects a NaN too, which ZephCore's comparisons let pass.
        let off_earth = !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon);
        let why = if off_earth {
            // Not on Earth: a garbled sentence that still passed its checksum.
            Some(FixWhy::Coord)
        } else {
            None
        };
        let why = why.or_else(|| {
            if sats < MIN_SATS {
                Some(FixWhy::Sats)
            } else if hdop10 == HDOP_UNKNOWN || hdop10 > MAX_HDOP10 {
                Some(FixWhy::Hdop)
            } else if self.region.is_some_and(|r| {
                lat < r.lat_min || lat > r.lat_max || lon < r.lon_min || lon > r.lon_max
            }) {
                Some(FixWhy::Region)
            } else if self.fence_m > 0 && self.ref_valid && {
                dist = Self::distance_m(self.ref_lat, self.ref_lon, lat, lon);
                beyond(dist, f64::from(self.fence_m))
            } {
                Some(FixWhy::Fence)
            } else if self.have_trusted {
                dist = Self::distance_m(self.last_trusted_lat, self.last_trusted_lon, lat, lon);
                let secs = (f64::from(now_ms.wrapping_sub(self.last_trusted_ms)) / 1000.0).max(1.0);
                beyond(dist / secs, f64::from(MAX_SPEED_KMH) / 3.6).then_some(FixWhy::Jump)
            } else {
                None
            }
        });
        if let Some(why) = why {
            self.stable_count = 0;
            self.fix_status = FixStatus::Rejected(why, dist);
            return Verdict::Reject;
        }

        if !self.have_trusted || self.stable_count < STABLE_FIXES {
            // Consecutive fixes within STABLE_M of the previous one, each GPS second counted once.
            if self.stable_count > 0
                && beyond(
                    Self::distance_m(self.cand_lat, self.cand_lon, lat, lon),
                    f64::from(STABLE_M),
                )
            {
                self.stable_count = 0;
            }
            // Each GPS second once (ZephCore), and no faster than the receiver's rate.
            let counts = self.stable_count == 0
                || (gps_time != self.cand_time
                    && now_ms.wrapping_sub(self.cand_counted_ms) >= STABLE_MIN_MS);
            if counts && self.stable_count < 255 {
                self.stable_count += 1;
                self.cand_counted_ms = now_ms;
            }
            self.cand_lat = lat;
            self.cand_lon = lon;
            self.cand_time = gps_time;
            if self.stable_count < STABLE_FIXES {
                self.fix_status = FixStatus::Settle(self.stable_count);
                return Verdict::Settle;
            }
        }

        self.have_trusted = true;
        self.last_trusted_ms = now_ms;
        self.last_trusted_lat = lat;
        self.last_trusted_lon = lon;
        self.fix_status = FixStatus::Ok(sats);
        Verdict::Trusted
    }

    /// The receiver has no fix: the stable count starts over.
    pub fn no_fix(&mut self, sats: u32) {
        self.stable_count = 0;
        self.fix_status = FixStatus::NoFix(sats);
    }

    fn track_time_disagreement(&mut self, offset: i32, now_ms: u32) {
        let diff = offset.wrapping_sub(self.time_disagree_offset);
        if !self.time_disagree || !(-ALERT_TOLERANCE..=ALERT_TOLERANCE).contains(&diff) {
            self.time_disagree = true;
            self.time_disagree_offset = offset;
            self.time_disagree_since_ms = now_ms;
            self.time_alert = false;
            return;
        }
        if !self.time_alert
            && now_ms.wrapping_sub(self.time_disagree_since_ms) >= ALERT_MIN * 60_000
        {
            self.time_alert = true;
        }
    }

    /// Checks a GPS time (`gps_time`) against the clock (`clock_time`, UNIX seconds) and records
    /// the verdict at once (ZephCore's `acceptTime`). True: take it. With the guard off every
    /// time is taken.
    pub fn accept_time(&mut self, gps_time: u32, clock_time: u32, now_ms: u32) -> bool {
        let j = self.judge_time(gps_time, clock_time, now_ms);
        self.record_time(j, now_ms);
        j.is_take()
    }

    /// Judges a GPS time against the clock as [`accept_time`](Self::accept_time) does, without
    /// changing anything: record the result with [`record_time`](Self::record_time), a time to
    /// take once the clock has taken it.
    pub fn judge_time(&self, gps_time: u32, clock_time: u32, now_ms: u32) -> TimeJudgement {
        let offset = gps_time.wrapping_sub(clock_time) as i32;
        let unset = !self.plausible(clock_time);
        let judged = |kind, secs| TimeJudgement {
            kind,
            unset,
            secs,
            time: gps_time,
        };
        if !self.enabled {
            return judged(Judged::Off, offset);
        }
        let mut step = 0i32;
        let why = if !self.trusted_fix_is_current(now_ms) {
            Some(TimeWhy::NoFix)
        } else if !self.plausible(gps_time) || (unset && gps_time > self.max_unset_epoch()) {
            // An unset clock has nothing to check a step against: only up to two years on.
            Some(TimeWhy::Range)
        } else if !unset {
            // A clock outside the plausible window counts as unset: GPS sets it.
            step = offset;
            let limit = if self.time_accepted {
                drift_limit(now_ms.wrapping_sub(self.last_time_accept_ms))
            } else {
                TIME_MAX_STEP
            };
            let walked = self.walk_beyond(gps_time, now_ms);
            (step > limit || step < -limit || walked).then_some(TimeWhy::Step)
        } else {
            None
        };
        match why {
            None => judged(Judged::Take, offset),
            Some(why) => judged(Judged::Refuse(why), step),
        }
    }

    /// `t` lies in the plausible window, [`min_epoch`](Self::min_epoch) to
    /// [`max_epoch`](Self::max_epoch).
    fn plausible(&self, t: u32) -> bool {
        t >= self.min_epoch() && t <= self.max_epoch()
    }

    /// How far `gps_time` is from the walk anchor carried forward to `now_ms`, seconds, and the
    /// drift allowed over that time; `None` with no anchor.
    fn walk(&self, gps_time: u32, now_ms: u32) -> Option<(i32, i32)> {
        let since = now_ms.wrapping_sub(self.walk_ms);
        self.walk_anchored.then(|| {
            let expected = self.walk_time.wrapping_add(since / 1000);
            (gps_time.wrapping_sub(expected) as i32, drift_limit(since))
        })
    }

    /// `gps_time` has walked off the anchor by more than the drift allowed since it. Further off
    /// than another [`TIME_MAX_STEP`] cannot be a walk (each step was checked): the anchor is
    /// stale (the millisecond clock wrapped while no GPS time came), and it is not held against
    /// the time; recording it re-anchors.
    fn walk_beyond(&self, gps_time: u32, now_ms: u32) -> bool {
        self.walk(gps_time, now_ms).is_some_and(|(off, limit)| {
            let off = off.unsigned_abs();
            off > limit.unsigned_abs() && off <= (limit + TIME_MAX_STEP).unsigned_abs()
        })
    }

    /// Records a judgement: a refusal (its status and the disagreement that may raise the
    /// alert), or a time the clock took (the drift anchor; any alert is over).
    pub fn record_time(&mut self, j: TimeJudgement, now_ms: u32) {
        match j.kind {
            Judged::Off => self.unvouched |= j.unset,
            Judged::Refuse(why) => {
                self.time_status = TimeStatus::Rejected(why, j.secs);
                if j.secs != 0 {
                    self.track_time_disagreement(j.secs, now_ms);
                }
            }
            Judged::Take | Judged::TakeManual => {
                self.time_status = if j.kind == Judged::Take {
                    TimeStatus::Ok(j.secs)
                } else {
                    TimeStatus::OkManual
                };
                // Every accepted sync anchors the drift budget.
                self.time_disagree = false;
                self.time_alert = false;
                self.time_accepted = true;
                self.last_time_accept_ms = now_ms;
                // The walk anchor stays, unless there is none, it is a day old, the time was
                // taken without the walk check (the clock was unset, or the anchor stale) or the
                // operator accepted it.
                let keep = j.kind == Judged::Take
                    && now_ms.wrapping_sub(self.walk_ms) < WALK_ANCHOR_MS
                    && self
                        .walk(j.time, now_ms)
                        .is_some_and(|(off, limit)| off.unsigned_abs() <= limit.unsigned_abs());
                if !keep {
                    self.walk_anchored = true;
                    self.walk_time = j.time;
                    self.walk_ms = now_ms;
                }
                // A time set on an unset clock waits to be vouched for; the operator's is.
                self.unvouched = j.kind == Judged::Take && (j.unset || self.unvouched);
            }
        }
    }

    /// Another source set the clock: the drift anchors and any alert go, and the clock is
    /// vouched for.
    pub fn clock_set_manually(&mut self) {
        self.time_accepted = false;
        self.walk_anchored = false;
        self.unvouched = false;
        self.time_disagree = false;
        self.time_alert = false;
    }

    /// The mesh agrees with the GPS time the clock took: it is vouched for.
    pub fn vouch_time(&mut self) {
        self.unvouched = false;
    }

    /// The clock was restored at boot (a warm reset) to a GPS time that was not vouched for
    /// before the reset: it still is not.
    pub fn mark_unvouched(&mut self) {
        self.unvouched = true;
    }

    /// The clock's GPS time is vouched for: no GPS time was taken while it was unset since it
    /// was last set by hand, an alert accepted or the mesh agreed ([`vouch_time`](Self::vouch_time)).
    pub const fn is_time_vouched(&self) -> bool {
        !self.unvouched
    }

    /// The operator confirms the alerted GPS time; `offset` is GPS minus clock. True: the caller
    /// writes `gps_time` to the clock now (ZephCore's `acceptAlertedTime`, recorded at once).
    pub fn accept_alerted_time(&mut self, offset: i32, gps_time: u32, now_ms: u32) -> bool {
        match self.judge_alerted_time(offset, gps_time, now_ms) {
            Some(j) => {
                self.record_time(j, now_ms);
                true
            }
            None => false,
        }
    }

    /// Judges a queued GPS time: `approved`, the judgement of a `gps guard accept`, stands while
    /// the alert it answered does; once the alert is over (a manual clock set ends it) or with
    /// none, the time is judged afresh as [`judge_time`](Self::judge_time) does.
    pub fn judge_queued_time(
        &self,
        approved: Option<TimeJudgement>,
        gps_time: u32,
        clock_time: u32,
        now_ms: u32,
    ) -> TimeJudgement {
        match approved {
            Some(j) if self.time_alert => j,
            _ => self.judge_time(gps_time, clock_time, now_ms),
        }
    }

    /// Judges `gps guard accept` as [`accept_alerted_time`](Self::accept_alerted_time) does,
    /// without changing anything: `Some` to take it, recorded with
    /// [`record_time`](Self::record_time) once the clock has.
    pub fn judge_alerted_time(
        &self,
        offset: i32,
        gps_time: u32,
        now_ms: u32,
    ) -> Option<TimeJudgement> {
        let diff = offset.wrapping_sub(self.time_disagree_offset);
        if !self.time_alert || !self.trusted_fix_is_current(now_ms) {
            return None;
        }
        if !(-ALERT_TOLERANCE..=ALERT_TOLERANCE).contains(&diff) {
            return None;
        }
        if !self.plausible(gps_time) {
            return None;
        }
        Some(TimeJudgement {
            kind: Judged::TakeManual,
            unset: false,
            secs: offset,
            time: gps_time,
        })
    }

    /// Writes the status after `gps guard`'s `> `: `ok 7sat time ok +1s`, `settle 2/5 time wait`,
    /// `rej fence 3.2km time -`, `... ALERT gps-clk +3600s 75m`, or `off`.
    pub fn format_status(&self, out: &mut dyn Write, now_ms: u32) -> fmt::Result {
        if !self.enabled {
            return out.write_str("off");
        }
        match self.fix_status {
            FixStatus::None => out.write_str("no fix")?,
            FixStatus::NoFix(sats) => write!(out, "no fix {sats}sat")?,
            FixStatus::Rejected(why, dist) => {
                write!(out, "rej {}", why.text())?;
                if dist > 0.0 {
                    out.write_char(' ')?;
                    write_fixed(out, dist / 1000.0, 1)?;
                    out.write_str("km")?;
                }
            }
            FixStatus::Settle(n) => write!(out, "settle {n}/{STABLE_FIXES}")?,
            FixStatus::Ok(sats) => write!(out, "ok {sats}sat")?,
        }
        out.write_str(" time ")?;
        // An accepted time is shown as current only while its trusted fix is.
        match self.time_status {
            TimeStatus::Ok(_) | TimeStatus::OkManual if !self.trusted_fix_is_current(now_ms) => {
                out.write_str("wait")?;
            }
            TimeStatus::None => out.write_str("-")?,
            TimeStatus::Rejected(why, 0) => write!(out, "rej {}", why.text())?,
            TimeStatus::Rejected(why, step) => write!(out, "rej {} {step}s", why.text())?,
            TimeStatus::Ok(offset) => write!(out, "ok {offset:+}s")?,
            TimeStatus::OkManual => out.write_str("ok manual")?,
        }
        if self.time_alert {
            let minutes = now_ms.wrapping_sub(self.time_disagree_since_ms) / 60_000;
            write!(
                out,
                " ALERT gps-clk {:+}s {minutes}m",
                self.time_disagree_offset
            )?;
        }
        Ok(())
    }
}

/// The drift allowed `elapsed_ms` after a sync, seconds: [`TIME_DRIFT_BASE`] plus
/// [`TIME_DRIFT_PPM`], at most [`TIME_MAX_STEP`].
fn drift_limit(elapsed_ms: u32) -> i32 {
    let drift = TIME_DRIFT_BASE + u64::from(elapsed_ms / 1000) * TIME_DRIFT_PPM / 1_000_000;
    if drift < TIME_MAX_STEP as u64 {
        drift as i32
    } else {
        TIME_MAX_STEP
    }
}

/// `value > limit`, and a NaN too: a distance or speed that cannot be measured rejects.
fn beyond(value: f64, limit: f64) -> bool {
    value > limit || value.is_nan()
}

#[cfg(test)]
mod tests {
    use std::string::String;

    use super::*;

    // UNIT-GPSGUARD-001 to 006 follow ZephCore's own unit tests (`tests/unit/gps_guard_tests.cpp`
    // at the root of the ZephCore 1.19.1 repository, e6da09f, beside `zephcore/`), with expected
    // values worked out from `zephcore/helpers/gps_guard.cpp`; then the edges they leave out.
    const BUILD: u32 = 1_790_000_000;
    const T0: u32 = BUILD + 30 * 86_400;
    const LAT: f64 = 47.5;
    const LON: f64 = 19.05;

    fn status(g: &GpsGuard, now_ms: u32) -> String {
        let mut s = String::new();
        g.format_status(&mut s, now_ms).unwrap();
        s
    }

    /// Five consistent fixes, one per second; the last verdict.
    fn settle(g: &mut GpsGuard, now_ms: &mut u32, t: &mut u32) -> Verdict {
        settle_at(g, now_ms, t, LAT, LON)
    }

    fn settle_at(g: &mut GpsGuard, now_ms: &mut u32, t: &mut u32, lat: f64, lon: f64) -> Verdict {
        let mut v = Verdict::Reject;
        for _ in 0..STABLE_FIXES {
            v = g.check_fix(lat, lon, 8, 12, *t, *now_ms);
            *t = t.wrapping_add(1);
            *now_ms = now_ms.wrapping_add(1000);
        }
        v
    }

    #[test]
    fn unit_gpsguard_001_settle() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (mut now, mut t) = (1000u32, T0);
        for _ in 1..STABLE_FIXES {
            assert_eq!(g.check_fix(LAT, LON, 8, 12, t, now), Verdict::Settle);
            // GGA and RMC of one second: counted once.
            assert_eq!(g.check_fix(LAT, LON, 8, 12, t, now), Verdict::Settle);
            t += 1;
            now += 1000;
        }
        assert_eq!(status(&g, now), "settle 4/5 time -");
        assert_eq!(g.check_fix(LAT, LON, 8, 12, t, now), Verdict::Trusted);
        assert_eq!(status(&g, now), "ok 8sat time -");
        // Trusted: the next fix passes at once.
        assert_eq!(
            g.check_fix(LAT, LON + 0.0001, 8, 12, t + 1, now + 1000),
            Verdict::Trusted
        );
        // A fix more than 100 m from the candidate restarts the count before trust.
        let mut h = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        assert_eq!(h.check_fix(LAT, LON, 8, 12, t, now), Verdict::Settle);
        t += 1;
        now += 1000;
        assert_eq!(h.check_fix(LAT + 0.01, LON, 8, 12, t, now), Verdict::Settle);
        assert_eq!(status(&h, now), "settle 1/5 time -");
    }

    #[test]
    fn unit_gpsguard_002_reject() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (mut now, mut t) = (1000u32, T0);
        assert_eq!(g.check_fix(100.67, LON, 8, 12, t, now), Verdict::Reject);
        assert_eq!(status(&g, now), "rej coord time -");
        assert_eq!(g.check_fix(LAT, 181.65, 8, 12, t, now), Verdict::Reject);
        // The edges are on Earth.
        assert_eq!(g.check_fix(-90.0, -180.0, 8, 12, t, now), Verdict::Settle);
        assert_eq!(g.check_fix(LAT, LON, 3, 12, t, now), Verdict::Reject);
        assert_eq!(status(&g, now), "rej sats time -");
        assert_eq!(g.check_fix(LAT, LON, 8, 41, t, now), Verdict::Reject);
        assert_eq!(
            g.check_fix(LAT, LON, 8, HDOP_UNKNOWN, t, now),
            Verdict::Reject
        );
        assert_eq!(status(&g, now), "rej hdop time -");
        assert_eq!(g.check_fix(LAT, LON, 8, 40, t, now), Verdict::Settle);

        g.set_region(45.0, 49.0, 16.0, 23.0);
        assert_eq!(g.check_fix(51.5, -0.1, 8, 12, t, now), Verdict::Reject);
        assert_eq!(status(&g, now), "rej region time -");

        // The fence: only with a reference; 0 = off.
        g.set_reference(LAT, LON);
        assert_eq!(g.check_fix(LAT + 0.02, LON, 8, 12, t, now), Verdict::Reject);
        assert_eq!(status(&g, now), "rej fence 2.2km time -");
        g.set_fence(0);
        assert_eq!(g.check_fix(LAT + 0.02, LON, 8, 12, t, now), Verdict::Settle);
        g.set_fence(1000);

        // A jump: 0.9 km (inside the fence) in 1 s from the last trusted fix.
        assert_eq!(settle(&mut g, &mut now, &mut t), Verdict::Trusted);
        assert_eq!(
            g.check_fix(LAT + 0.008, LON, 8, 12, t, now),
            Verdict::Reject
        );
        assert_eq!(status(&g, now), "rej jump 0.9km time -");
        // After a rejection the count starts over, even when trusted before.
        assert_eq!(
            g.check_fix(LAT, LON, 8, 12, t + 1, now + 1000),
            Verdict::Settle
        );
        g.no_fix(2);
        assert_eq!(status(&g, now), "no fix 2sat time -");
    }

    #[test]
    fn unit_gpsguard_003_time() {
        let mut g = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        assert!(!g.accept_time(t, 0, now)); // no trusted fix
        assert_eq!(settle(&mut g, &mut now, &mut t), Verdict::Trusted);
        now -= 1000;
        assert!(!g.accept_time(BUILD - 2 * 86_400, 0, now)); // before the build
        assert_eq!(status(&g, now), "ok 8sat time rej range");
        assert!(g.accept_time(t, 0, now)); // unset clock: any step
        assert_eq!(status(&g, now), std::format!("ok 8sat time ok +{t}s"));

        // After the first sync: drift only (5 s + 100 ppm).
        let mut h = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut h, &mut now, &mut t);
        now -= 1000;
        assert!(!h.accept_time(t, t - 601, now)); // over 10 min off a plausible clock
        assert!(h.accept_time(t, t - 600, now));
        assert!(!h.accept_time(t, t - 6, now)); // 6 s > 5 s right after
        assert!(h.accept_time(t, t - 5, now));
        assert_eq!(status(&h, now), "ok 8sat time ok +5s");
        // A clock outside the plausible window counts as unset.
        assert!(h.accept_time(t, BUILD + 20 * 365 * 86_400, now));
        // No current trusted fix: an old "ok" reads "wait".
        assert_eq!(status(&h, now + TRUSTED_MS + 1), "ok 8sat time wait");
        assert!(!h.accept_time(t, t, now + TRUSTED_MS + 1));
        assert_eq!(status(&h, now + TRUSTED_MS + 1), "ok 8sat time rej nofix");
        // A manual clock set drops the anchor: 10 min allowed again.
        h.clock_set_manually();
        assert!(h.accept_time(t, t - 500, now));
    }

    #[test]
    fn unit_gpsguard_004_alert() {
        let mut g = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        now -= 1000;
        assert!(g.accept_time(t, t, now));
        let off = 3600i32;
        for min in 0..=ALERT_MIN {
            // A fresh trusted fix every minute, an hour ahead of the clock.
            now += 60_000;
            t += 60;
            assert_eq!(g.check_fix(LAT, LON, 8, 12, t, now), Verdict::Trusted);
            assert!(!g.accept_time(t + off as u32, t, now));
            assert_eq!(g.is_time_alert(), min >= ALERT_MIN);
        }
        assert_eq!(
            status(&g, now),
            "ok 8sat time rej step 3600s ALERT gps-clk +3600s 60m"
        );
        assert!(!g.accept_alerted_time(off + 61, t + off as u32, now)); // not the alerted offset
        assert!(!g.accept_alerted_time(off, t + off as u32, now + TRUSTED_MS + 1)); // stale fix
        assert!(g.accept_alerted_time(off, t + off as u32, now));
        assert!(!g.is_time_alert());
        assert_eq!(status(&g, now), "ok 8sat time ok manual");
        // A changing offset never alerts.
        let mut h = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut h, &mut now, &mut t);
        now -= 1000;
        h.accept_time(t, t, now);
        for min in 0..2 * ALERT_MIN {
            now += 60_000;
            t += 60;
            h.check_fix(LAT, LON, 8, 12, t, now);
            h.accept_time(t + 1000 + (min % 2) * 200, t, now);
        }
        assert!(!h.is_time_alert());
    }

    #[test]
    fn unit_gpsguard_005_off() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (now, t) = (1000u32, T0);
        g.set_enabled(false);
        assert_eq!(
            g.check_fix(0.5, 0.5, 1, HDOP_UNKNOWN, t, now),
            Verdict::Trusted
        );
        assert!(g.accept_time(1, t, now));
        assert_eq!(status(&g, now), "off");
        g.set_enabled(true);
        assert_eq!(status(&g, now), "no fix time -");
        assert_eq!(g.check_fix(LAT, LON, 8, 12, t, now), Verdict::Settle);
    }

    #[test]
    fn unit_gpsguard_006_distance() {
        // Budapest to Vienna.
        let d = GpsGuard::distance_m(47.4979, 19.0402, 48.2082, 16.3738);
        assert!(d > 213_000.0 && d < 216_000.0, "{d}");
        assert_eq!(GpsGuard::distance_m(LAT, LON, LAT, LON), 0.0);
    }

    #[test]
    fn distance_edges() {
        // Across the date line: the haversine of a 359.98 degree longitude difference is the
        // short way round, 0.02 degrees on the equator.
        let d = GpsGuard::distance_m(0.0, 179.99, 0.0, -179.99);
        let short = GpsGuard::distance_m(0.0, 0.0, 0.0, 0.02);
        assert!(d < 2_300.0 && (d - short).abs() < 20.0, "{d} {short}");
        // Over the pole: 0.2 degrees of arc.
        let pole = GpsGuard::distance_m(89.9, 0.0, 89.9, 180.0);
        assert!((pole - 22_239.0).abs() < 20.0, "{pole}");
        // Antipodes: half the circumference, the largest fence, never more.
        let far = GpsGuard::distance_m(0.0, 0.0, 0.0, 180.0);
        assert!((far - 20_015_087.0).abs() < 50.0, "{far}");
        assert!(far > f64::from(FENCE_MAX_M));
        // Symmetric and never negative.
        let (a, b) = (
            GpsGuard::distance_m(LAT, LON, 48.2, 16.4),
            GpsGuard::distance_m(48.2, 16.4, LAT, LON),
        );
        assert!((a - b).abs() < 1.0 && a > 0.0);
        // 100 m north, the stable radius, to within a metre.
        let hundred = GpsGuard::distance_m(LAT, LON, LAT + 0.000_899_3, LON);
        assert!((hundred - 100.0).abs() < 1.0, "{hundred}");
    }

    #[test]
    fn fence_needs_a_reference_and_a_radius() {
        let (now, t) = (1000u32, T0);
        // No reference: no fence, however far.
        let mut g = GpsGuard::new(BUILD, 1000);
        assert_eq!(g.check_fix(-33.9, 151.2, 8, 12, t, now), Verdict::Settle);
        // A reference with only one coordinate set still counts.
        let mut g = GpsGuard::new(BUILD, 1000);
        g.set_reference(0.0, LON);
        assert_eq!(g.check_fix(LAT, LON, 8, 12, t, now), Verdict::Reject);
        // Exactly on the fence passes; the comparison is strictly greater.
        let mut g = GpsGuard::new(BUILD, 1000);
        g.set_reference(LAT, LON);
        let edge = GpsGuard::distance_m(LAT, LON, LAT + 0.008_99, LON);
        g.set_fence(edge as u32 + 1);
        assert_eq!(
            g.check_fix(LAT + 0.008_99, LON, 8, 12, t, now),
            Verdict::Settle
        );
        g.set_fence(edge as u32 - 1);
        assert_eq!(
            g.check_fix(LAT + 0.008_99, LON, 8, 12, t, now),
            Verdict::Reject
        );
        // The largest fence takes in the whole Earth but the antipode.
        g.set_fence(FENCE_MAX_M);
        assert_eq!(
            g.check_fix(-LAT, LON - 179.0, 8, 12, t, now),
            Verdict::Settle
        );
        assert_eq!(g.fence(), FENCE_MAX_M);
        assert_eq!(g.reference(), (LAT, LON));
    }

    #[test]
    fn coordinates_outside_the_earth_reject_first() {
        let (now, t) = (1000u32, T0);
        let mut g = GpsGuard::new(BUILD, 1000);
        for (lat, lon) in [
            (90.000_001, 0.0),
            (-90.1, 0.0),
            (0.0, 180.1),
            (0.0, -180.000_1),
        ] {
            assert_eq!(
                g.check_fix(lat, lon, 0, HDOP_UNKNOWN, t, now),
                Verdict::Reject
            );
            assert_eq!(status(&g, now), "rej coord time -");
        }
        assert_eq!(g.check_fix(90.0, 180.0, 8, 12, t, now), Verdict::Settle);
        // HDOP: 4.0 passes, 4.1 does not; the satellites come first.
        assert_eq!(g.check_fix(LAT, LON, 4, 40, t, now), Verdict::Settle);
        assert_eq!(g.check_fix(LAT, LON, 3, 41, t, now), Verdict::Reject);
        assert_eq!(status(&g, now), "rej sats time -");
    }

    #[test]
    fn the_millisecond_clock_wraps() {
        // Settle across the wrap of the 32-bit clock: a 1 s gap stays 1 s.
        let mut g = GpsGuard::new(BUILD, 0);
        let mut now = u32::MAX - 2500;
        let mut t = T0;
        assert_eq!(settle(&mut g, &mut now, &mut t), Verdict::Trusted);
        now = now.wrapping_sub(1000);
        assert!(g.trusted_fix_is_current(now.wrapping_add(TRUSTED_MS)));
        assert!(!g.trusted_fix_is_current(now.wrapping_add(TRUSTED_MS + 1)));
        // 50 m in 1 s across the wrap is no jump.
        assert_eq!(
            g.check_fix(LAT + 0.000_45, LON, 8, 12, t, now.wrapping_add(1000)),
            Verdict::Trusted
        );
        // The time window and the alert age wrap too.
        assert!(g.accept_time(t, t - 3, now.wrapping_add(1000)));
        assert_eq!(status(&g, now.wrapping_add(1000)), "ok 8sat time ok +3s");
    }

    #[test]
    fn a_jump_is_judged_by_speed_with_at_least_a_second() {
        let mut g = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        // 60 m in the same millisecond counts as 60 m/s: under 69.4 m/s.
        let last = now - 1000;
        assert_eq!(
            g.check_fix(LAT + 0.000_54, LON, 8, 12, t, last),
            Verdict::Trusted
        );
        // 10 km after 200 s: 50 m/s, fine; after 100 s: 100 m/s, a jump.
        let mut h = g;
        assert_eq!(
            h.check_fix(LAT + 0.09, LON, 8, 12, t + 200, last + 200_000),
            Verdict::Trusted
        );
        assert_eq!(
            g.check_fix(LAT + 0.09, LON, 8, 12, t + 100, last + 100_000),
            Verdict::Reject
        );
        assert_eq!(status(&g, last + 100_000), "rej jump 9.9km time -");
    }

    #[test]
    fn the_stable_count_saturates() {
        let mut g = GpsGuard::new(BUILD, 0);
        // Never trusted while the fixes hop more than 100 m: the count restarts at 1 each time.
        for i in 0..300u32 {
            let lat = LAT + f64::from(i % 2) * 0.01;
            assert_eq!(
                g.check_fix(lat, LON, 8, 12, T0 + i, i * 1000),
                Verdict::Settle
            );
        }
        assert_eq!(status(&g, 0), "settle 1/5 time -");
    }

    #[test]
    fn time_window_and_drift_budget_edges() {
        let mut g = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        now -= 1000;
        // The window: the build day less a day up to ten years on, both ends in.
        let (lo, hi) = (g.min_epoch(), g.max_epoch());
        assert_eq!(lo, BUILD - 86_400);
        assert_eq!(hi, lo + 10 * 365 * 86_400);
        assert!(g.accept_time(lo, 0, now));
        g.clock_set_manually();
        assert!(!g.accept_time(lo - 1, 0, now));
        // An unset clock takes a time only up to two years after the build day.
        let top = g.max_unset_epoch();
        assert_eq!(top, BUILD + 730 * 86_400);
        assert!(g.accept_time(top, 0, now));
        g.clock_set_manually();
        assert!(!g.accept_time(top + 1, 0, now));
        assert_eq!(status(&g, now), "ok 8sat time rej range");
        assert!(!g.accept_time(hi, 0, now));
        // A clock in the window takes one up to ten years on.
        assert!(g.accept_time(hi, hi - 1, now));
        g.clock_set_manually();
        assert!(!g.accept_time(hi + 1, hi, now));
        assert_eq!(status(&g, now), "ok 8sat time rej range");
        // Drift: 5 s plus 100 ppm of the time since the last sync, at most 10 min.
        assert!(g.accept_time(t, t, now));
        // 10 000 s later: 5 + 1 = 6 s allowed.
        let later = now + 10_000_000;
        g.check_fix(LAT, LON, 8, 12, t + 10_000, later);
        assert!(!g.accept_time(t + 7, t, later));
        assert_eq!(status(&g, later), "ok 8sat time rej step 7s");
        assert!(g.accept_time(t - 6, t, later));
        assert_eq!(status(&g, later), "ok 8sat time ok -6s");
        // 4 000 000 s on (the longest the 32-bit millisecond clock spans): 5 + 400 s. The
        // 600 s cap is never reached by drift.
        let much_later = later.wrapping_add(4_000_000_000);
        g.check_fix(LAT, LON, 8, 12, t + 20_000, much_later);
        assert!(!g.accept_time(t + 406, t, much_later));
        assert!(g.accept_time(t + 405, t, much_later));
    }

    #[test]
    fn alert_tolerance_and_restart() {
        let mut g = GpsGuard::new(BUILD, 0);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        now -= 1000;
        assert!(g.accept_time(t, t, now));
        // An offset that drifts by up to 60 s still counts as the same one.
        assert!(!g.accept_time(t + 3600, t, now));
        now += 30 * 60_000;
        g.check_fix(LAT, LON, 8, 12, t, now);
        assert!(!g.accept_time(t + 3660, t, now));
        now += 30 * 60_000;
        g.check_fix(LAT, LON, 8, 12, t, now);
        assert!(!g.accept_time(t + 3540, t, now));
        assert!(g.is_time_alert());
        assert_eq!(
            status(&g, now),
            "ok 8sat time rej step 3540s ALERT gps-clk +3600s 60m"
        );
        // Accept: within 60 s of the alerted offset, inside the window, with a current fix.
        assert!(!g.accept_alerted_time(3600, g.max_epoch() + 1, now));
        assert!(g.accept_alerted_time(3540, t + 3540, now));
        // No alert now: a second accept fails.
        assert!(!g.accept_alerted_time(3540, t + 3540, now));
        // A negative offset alerts with its sign.
        assert!(!g.accept_time(t - 3600, t + 3600 + 3600, now));
        now += 60 * 60_000;
        g.check_fix(LAT, LON, 8, 12, t, now);
        assert!(!g.accept_time(t - 3600, t + 3600 + 3600, now));
        assert!(status(&g, now).ends_with("ALERT gps-clk -10800s 60m"));
        // A manual clock set clears it.
        g.clock_set_manually();
        assert!(!g.is_time_alert());
        assert!(!status(&g, now).contains("ALERT"));
        // Off and on again clears everything.
        g.set_enabled(false);
        g.set_enabled(true);
        assert_eq!(status(&g, now), "no fix time -");
    }

    #[test]
    fn nan_fails_closed() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (now, t) = (1000u32, T0);
        for (lat, lon) in [(f64::NAN, LON), (LAT, f64::NAN), (f64::INFINITY, LON)] {
            assert_eq!(g.check_fix(lat, lon, 8, 12, t, now), Verdict::Reject);
            assert_eq!(status(&g, now), "rej coord time -");
        }
        assert!(beyond(f64::NAN, 1.0) && beyond(2.0, 1.0));
        assert!(!beyond(1.0, 1.0) && !beyond(0.5, 1.0));
    }

    #[test]
    fn a_reference_off_the_earth_is_none() {
        // Out of range or not finite: shown as given, but no fence; a good one fences again.
        for (lat, lon) in [
            (95.0, 19.0),
            (47.0, 181.0),
            (f64::NAN, 19.0),
            (47.0, f64::INFINITY),
        ] {
            let mut g = GpsGuard::new(BUILD, 1000);
            g.set_reference(lat, lon);
            assert_eq!(g.reference().0.to_bits(), lat.to_bits());
            assert_eq!(
                g.check_fix(LAT, LON, 8, 12, T0, 1000),
                Verdict::Settle,
                "{lat} {lon}"
            );
            g.set_reference(LAT + 1.0, LON);
            assert_eq!(g.check_fix(LAT, LON, 8, 12, T0, 1000), Verdict::Reject);
            assert_eq!(status(&g, 1000), "rej fence 111.2km time -");
        }
    }

    #[test]
    fn a_burst_of_fixes_does_not_settle_at_once() {
        let mut g = GpsGuard::new(BUILD, 1000);
        // Ten fixes with ten made-up GPS seconds in 100 ms: one counts.
        for i in 0..10 {
            assert_eq!(
                g.check_fix(LAT, LON, 8, 12, T0 + i, 1000 + i * 10),
                Verdict::Settle
            );
        }
        assert_eq!(status(&g, 1100), "settle 1/5 time -");
        // 900 ms after the last counted one, the next counts; 899 ms does not.
        assert_eq!(g.check_fix(LAT, LON, 8, 12, T0 + 20, 1899), Verdict::Settle);
        assert_eq!(status(&g, 1899), "settle 1/5 time -");
        g.check_fix(LAT, LON, 8, 12, T0 + 21, 1900);
        assert_eq!(status(&g, 1900), "settle 2/5 time -");
    }

    #[test]
    fn judging_a_time_changes_nothing_until_recorded() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        let before = g;
        let take = g.judge_time(t, t - 30, now);
        let refuse = g.judge_time(t, t - 3600, now);
        assert!(take.is_take() && !refuse.is_take());
        assert_eq!(g, before);
        g.record_time(refuse, now);
        assert_eq!(status(&g, now), "ok 8sat time rej step 3600s");
        g.record_time(take, now);
        assert_eq!(status(&g, now), "ok 8sat time ok +30s");
        // Off: a judgement to take, and nothing to record but a time set on an unset clock,
        // which is not vouched for even with the guard off.
        let mut off = GpsGuard::new(BUILD, 1000);
        off.set_enabled(false);
        let j = off.judge_time(T0, T0 - 1, 3);
        let before = off;
        off.record_time(j, 3);
        assert!(j.is_take() && off == before);
        let j = off.judge_time(1, 2, 3);
        off.record_time(j, 3);
        assert!(j.is_take() && !off.is_time_vouched());
        // The alerted time: judged, then recorded as `ok manual`.
        assert_eq!(g.judge_alerted_time(3600, t, now), None);
    }

    /// One more fix a second after the last, at the same place: the trusted fix stays current.
    fn tick(g: &mut GpsGuard, now: &mut u32, t: &mut u32, secs: u32) {
        *now = now.wrapping_add(secs * 1000);
        *t = t.wrapping_add(secs);
        assert_eq!(g.check_fix(LAT, LON, 8, 12, *t, *now), Verdict::Trusted);
    }

    #[test]
    fn a_walk_of_a_few_seconds_a_fix_is_refused() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        tick(&mut g, &mut now, &mut t, 1);
        // The first time anchors both budgets; the clock then shows what it took.
        assert!(g.accept_time(t, t, now));
        let mut clock = t;
        // A minute later each GPS time is 5 s ahead of the clock: within the 5 s plus 100 ppm
        // since the last sync (ZephCore takes every one, 5 s a minute, 300 s an hour), but only
        // the first is within the drift since the anchor.
        tick(&mut g, &mut now, &mut t, 60);
        clock += 60;
        assert!(g.accept_time(t + 5, clock, now));
        clock = t + 5;
        assert_eq!(status(&g, now), "ok 8sat time ok +5s");
        for _ in 0..10 {
            tick(&mut g, &mut now, &mut t, 60);
            clock += 60;
            let walked = t + 5 + (clock - t);
            assert!(!g.accept_time(walked, clock, now));
            assert_eq!(status(&g, now), "ok 8sat time rej step 5s");
        }
        // The true time is taken again.
        tick(&mut g, &mut now, &mut t, 60);
        clock += 60;
        assert!(g.accept_time(t, clock, now));
        // A manual set starts a new anchor: the next 5 s step is taken.
        g.clock_set_manually();
        assert!(g.accept_time(t, t, now));
        tick(&mut g, &mut now, &mut t, 60);
        assert!(g.accept_time(t + 5, t, now));
    }

    #[test]
    fn a_backward_slew_is_no_walk() {
        // The clock runs 30 s ahead; GPS sets it back, and it slews there (1 s in 12) instead
        // of stepping. The walk anchor is the time taken, not what the slewing clock shows.
        let mut g = GpsGuard::new(BUILD, 1000);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        tick(&mut g, &mut now, &mut t, 1);
        let mut clock = crate::clock::ClockSlew::new();
        let up = |now: u32| u64::from(now);
        clock.step(u64::from(t + 30) * 1000, up(now));
        let shown = |c: &crate::clock::ClockSlew, now: u32| (c.now_ms(up(now)) / 1000) as u32;
        assert!(g.accept_time(t, shown(&clock, now), now));
        assert!(clock.set(t, up(now), true));
        // While the lead lasts, the step from the clock shown is ZephCore's check: refused
        // until the clock is within 5 s, which the slew needs about 5 minutes for.
        let mut taken = 0;
        for _ in 0..60 {
            tick(&mut g, &mut now, &mut t, 10);
            if g.accept_time(t, shown(&clock, now), now) {
                clock.set(t, up(now), true);
                taken += 1;
            }
        }
        // After the slew every honest time is taken: none is held against the time shown when
        // the anchor was set.
        assert!(taken >= 25, "{taken}");
        for _ in 0..60 {
            tick(&mut g, &mut now, &mut t, 60);
            assert!(
                g.accept_time(t, shown(&clock, now), now),
                "{}",
                status(&g, now)
            );
            clock.set(t, up(now), true);
        }
    }

    #[test]
    fn the_walk_anchor_moves_on_after_a_day_and_when_stale() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        tick(&mut g, &mut now, &mut t, 1);
        assert!(g.accept_time(t, t, now));
        // A day on, 9 s of real drift is within 5 s + 8.64 s: taken, and the anchor moves.
        tick(&mut g, &mut now, &mut t, 86_400);
        assert!(g.accept_time(t, t - 9, now));
        tick(&mut g, &mut now, &mut t, 60);
        assert!(g.accept_time(t + 5, t, now));
        // The anchor far off (the millisecond clock wrapped without a GPS time): not a walk.
        let mut g2 = g;
        g2.walk_time = g2.walk_time.wrapping_sub(5000);
        tick(&mut g2, &mut now, &mut t, 1);
        assert!(g2.accept_time(t + 5, t + 5, now));
        tick(&mut g2, &mut now, &mut t, 60);
        assert!(!g2.accept_time(t + 15, t + 5, now));
    }

    #[test]
    fn a_time_set_on_an_unset_clock_waits_to_be_vouched_for() {
        let mut g = GpsGuard::new(BUILD, 1000);
        let (mut now, mut t) = (1000u32, T0);
        settle(&mut g, &mut now, &mut t);
        tick(&mut g, &mut now, &mut t, 1);
        assert!(g.is_time_vouched());
        // Any time in the window sets an unset clock: no step limit, as in ZephCore.
        assert!(g.accept_time(t + 86_400 * 365, 0, now));
        assert!(!g.is_time_vouched());
        let year_on = t + 86_400 * 365;
        assert_eq!(status(&g, now), std::format!("ok 8sat time ok +{year_on}s"));
        // A later GPS time judged against that clock does not vouch for it.
        tick(&mut g, &mut now, &mut t, 1);
        assert!(g.accept_time(t + 86_400 * 365, t + 86_400 * 365 - 1, now));
        assert!(!g.is_time_vouched());
        // The mesh agrees, or the clock is set by hand: vouched for.
        g.vouch_time();
        assert!(g.is_time_vouched());
        assert!(g.accept_time(t, 1, now));
        assert!(!g.is_time_vouched());
        g.clock_set_manually();
        assert!(g.is_time_vouched());
    }

    #[test]
    fn rejected_without_a_distance_has_no_km() {
        let mut g = GpsGuard::new(BUILD, 1000);
        g.set_reference(LAT, LON);
        // A fix exactly at the reference passes the fence with distance 0.
        assert_eq!(g.check_fix(LAT, LON, 8, 12, T0, 0), Verdict::Settle);
        // Far away: the km with one decimal, rounded as printf's `%.1f`.
        assert_eq!(g.check_fix(-LAT, -LON, 8, 12, T0, 0), Verdict::Reject);
        let s = status(&g, 0);
        assert!(
            s.starts_with("rej fence ") && s.ends_with("km time -"),
            "{s}"
        );
        assert_eq!(g.check_fix(LAT, LON, 2, 12, T0, 0), Verdict::Reject);
        assert_eq!(status(&g, 0), "rej sats time -");
    }

    #[test]
    fn small_writer_truncates_as_the_caller_decides() {
        // ZephCore truncates to its buffer; here the caller's capped writer does, and the guard
        // only reports the writer's error.
        struct Eight(String);
        impl Write for Eight {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                let room = 7usize.saturating_sub(self.0.len());
                self.0.push_str(&s[..s.len().min(room)]);
                Ok(())
            }
        }
        let mut g = GpsGuard::new(BUILD, 1000);
        g.check_fix(LAT, LON, 8, 12, T0, 0);
        let mut w = Eight(String::new());
        g.format_status(&mut w, 0).unwrap();
        assert_eq!(w.0, "settle ");
    }
}
