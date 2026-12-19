//! The PA fan of the LilyGo T-Beam 1W: the thermistor next to the PA and the fan's on/off
//! decision.
//!
//! The board has a Murata NCP18XH103F03RB (10 kΩ at 25 °C, B = 3380 K) between 3.3 V and GPIO14,
//! with 10 kΩ from GPIO14 to ground, so the pad voltage rises with the temperature
//! ([`ntc_temp_dc`]). It reads the PCB next to the PA, not the PA's die. The fan (GPIO41, high =
//! on) is on or off only.
//!
//! [`Fan`] decides the fan's level, as upstream MeshCore's T-Beam 1W variant does with one
//! difference: a transmission runs the fan only on a warm board.
//!
//! - `on` and `off` force the level (`off` even with a bad reading: the user asked for it).
//! - A safety floor no setting changes: from [`CRITICAL_ON_DC`] (65 °C) on, the fan runs in every
//!   mode, `off` included, and whatever `lo` and `hi` are, until the reading falls below
//!   [`CRITICAL_OFF_DC`] (60 °C). It acts only on a plausible reading, so `off` with no reading
//!   keeps the fan off (MeshCore's behaviour). It never stops a transmission.
//! - `auto`: a thermal hysteresis, on at or above `hi`, off below `lo` (defaults 36 and 30 °C).
//!   A transmission that starts while the board reads at or above `lo` (or warms past `lo` while
//!   it is on the air) runs the fan for as long as it lasts and [`TX_COOLDOWN_MS`] after it ends;
//!   a transmission on a cool board leaves the fan alone. A transmission never changes the
//!   hysteresis state. A missing or implausible reading (no reading yet, 0 mV or the supply,
//!   outside -20 to 120 °C) runs the fan: a broken sensor must not let the PA overheat.
//!
//! MeshCore runs the fan for every transmission and 15 s after it, whatever the temperature.

/// The thermistor and its divider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NtcSpec {
    /// The divider's supply, mV (the thermistor's top end).
    pub vcc_mv: u16,
    /// The fixed resistor from the pad to ground, Ω.
    pub r_fixed_ohm: u32,
    /// The thermistor at 25 °C, Ω.
    pub r25_ohm: u32,
    /// The thermistor's B constant, K.
    pub beta_k: u16,
}

/// The T-Beam 1W's NCP18XH103F03RB behind 10 kΩ, on 3.3 V.
pub const TBEAM_1W_NTC: NtcSpec = NtcSpec {
    vcc_mv: 3300,
    r_fixed_ohm: 10_000,
    r25_ohm: 10_000,
    beta_k: 3380,
};

/// The coldest reading taken as real, tenths of °C (MeshCore's -20 °C).
pub const MIN_PLAUSIBLE_DC: i16 = -200;
/// The hottest reading taken as real, tenths of °C (MeshCore's 120 °C).
pub const MAX_PLAUSIBLE_DC: i16 = 1200;
/// How long the fan keeps running after a transmission that ran it, ms (MeshCore's
/// `FAN_TX_COOLDOWN_MS`).
pub const TX_COOLDOWN_MS: u64 = 15_000;
/// The PCB temperature from which the fan runs in every mode, tenths of °C. Fixed in the
/// firmware: no setting changes it.
pub const CRITICAL_ON_DC: i16 = 650;
/// The reading below which the safety floor lets go, tenths of °C (the hysteresis).
pub const CRITICAL_OFF_DC: i16 = 600;
const _: () = assert!(CRITICAL_OFF_DC < CRITICAL_ON_DC && CRITICAL_ON_DC < MAX_PLAUSIBLE_DC);
/// Consecutive readings of eight identical raw samples after which the reading is taken as
/// stuck ([`StuckGuard`]).
pub const STUCK_READINGS: u8 = 3;
/// How often the thermistor is read, ms (MeshCore polls every second).
pub const POLL_MS: u64 = 1_000;

/// 0 °C in kelvin.
const ZERO_C_K: f32 = 273.15;
/// 25 °C in kelvin.
const T25_K: f32 = 298.15;

/// The natural logarithm of a positive, finite, normal `x`: the exponent times ln 2 plus
/// `ln(m)` of the mantissa `m` in [1, 2), as `2 atanh((m - 1) / (m + 1))` to the ninth power
/// (error below 2e-6 there). `core` has no `ln` without `std`.
fn ln(x: f32) -> f32 {
    let bits = x.to_bits();
    let exp = ((bits >> 23) & 0xFF) as i32 - 127;
    let m = f32::from_bits((bits & 0x007F_FFFF) | 0x3F80_0000);
    let z = (m - 1.0) / (m + 1.0);
    let z2 = z * z;
    let series =
        z * (2.0 + z2 * (2.0 / 3.0 + z2 * (2.0 / 5.0 + z2 * (2.0 / 7.0 + z2 * (2.0 / 9.0)))));
    exp as f32 * core::f32::consts::LN_2 + series
}

/// The temperature in tenths of °C for a pad voltage of `mv`, by the B-parameter equation, or
/// `None` for no plausible reading: 0 mV or at or above the supply (an open or shorted divider,
/// or a failed conversion), or outside [`MIN_PLAUSIBLE_DC`] to [`MAX_PLAUSIBLE_DC`].
pub fn ntc_temp_dc(spec: &NtcSpec, mv: u16) -> Option<i16> {
    if mv == 0 || mv >= spec.vcc_mv || spec.r25_ohm == 0 || spec.beta_k == 0 {
        return None;
    }
    // vcc -> NTC -> pad -> r_fixed -> GND: r_ntc = r_fixed * (vcc - v) / v.
    let v = f32::from(mv);
    let r = spec.r_fixed_ohm as f32 * (f32::from(spec.vcc_mv) - v) / v;
    let ratio = r / spec.r25_ohm as f32;
    if !(ratio.is_normal() && ratio > 0.0) {
        return None;
    }
    let inv_t = 1.0 / T25_K + ln(ratio) / f32::from(spec.beta_k);
    if !(inv_t.is_normal() && inv_t > 0.0) {
        return None;
    }
    let dc = (1.0 / inv_t - ZERO_C_K) * 10.0;
    // Round half away from zero (no `round` in `core`).
    let dc = if dc < 0.0 { dc - 0.5 } else { dc + 0.5 };
    if !(f32::from(MIN_PLAUSIBLE_DC)..=f32::from(MAX_PLAUSIBLE_DC)).contains(&dc) {
        return None;
    }
    Some(dc as i16)
}

/// Detects an input that does not move: a pad on a test bus or a stuck converter reads one code
/// every time. A real 12-bit conversion of a 5 kΩ source has noise of a few codes, so eight
/// identical samples in one reading are rare; one such reading is not taken as stuck (a quiet
/// board could give it now and then), [`STUCK_READINGS`] in a row with the same code are. The
/// error is on the safe side: a falsely "stuck" reading only runs the fan until the next
/// reading that varies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StuckGuard {
    /// The code of the flat readings so far, and how many in a row.
    flat: Option<(u16, u8)>,
}

impl StuckGuard {
    /// A guard that has seen no reading.
    pub const fn new() -> Self {
        Self { flat: None }
    }

    /// Takes the raw samples of one reading; returns false when the input is stuck.
    pub fn accept(&mut self, raw: &[u16]) -> bool {
        let code = match raw {
            [first, rest @ ..] if raw.len() > 1 && rest.iter().all(|r| r == first) => *first,
            _ => {
                self.flat = None;
                return true;
            }
        };
        let n = match self.flat {
            Some((c, n)) if c == code => n.saturating_add(1),
            _ => 1,
        };
        self.flat = Some((code, n));
        n < STUCK_READINGS
    }
}

/// The fan's mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FanMode {
    /// The temperature (and a warm transmission) decide.
    #[default]
    Auto,
    /// Always on.
    On,
    /// Always off.
    Off,
}

impl FanMode {
    /// The mode stored in the prefs (`NodePrefs::fan_mode`: 0 auto, 1 on, 2 off; anything else
    /// is auto).
    pub const fn from_pref(v: u8) -> Self {
        match v {
            1 => Self::On,
            2 => Self::Off,
            _ => Self::Auto,
        }
    }
}

/// The fan's settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FanConfig {
    /// The mode.
    pub mode: FanMode,
    /// Off below this, °C.
    pub lo_c: u8,
    /// On at or above this, °C.
    pub hi_c: u8,
}

/// Default [`FanConfig::lo_c`], °C.
pub const DEFAULT_LO_C: u8 = 30;
/// Default [`FanConfig::hi_c`], °C.
pub const DEFAULT_HI_C: u8 = 36;
/// Highest [`FanConfig::hi_c`], °C.
pub const MAX_HI_C: u8 = 120;
/// Highest [`FanConfig::lo_c`], °C.
pub const MAX_LO_C: u8 = 100;

impl FanConfig {
    /// Auto, 30 to 36 °C.
    pub const DEFAULT: Self = Self {
        mode: FanMode::Auto,
        lo_c: DEFAULT_LO_C,
        hi_c: DEFAULT_HI_C,
    };

    /// The settings from the prefs' values; thresholds out of range or out of order are the
    /// defaults (the prefs' sanitiser does the same).
    pub const fn from_prefs(mode: u8, lo_c: u8, hi_c: u8) -> Self {
        let ok = lo_c <= MAX_LO_C && hi_c > lo_c && hi_c <= MAX_HI_C;
        Self {
            mode: FanMode::from_pref(mode),
            lo_c: if ok { lo_c } else { DEFAULT_LO_C },
            hi_c: if ok { hi_c } else { DEFAULT_HI_C },
        }
    }

    /// The settings packed into a word (for an atomic): mode, lo, hi in bytes 0 to 2.
    pub const fn pack(self) -> u32 {
        let mode = match self.mode {
            FanMode::Auto => 0u32,
            FanMode::On => 1,
            FanMode::Off => 2,
        };
        mode | (self.lo_c as u32) << 8 | (self.hi_c as u32) << 16
    }

    /// The settings of a [`pack`](Self::pack)ed word.
    pub const fn unpack(w: u32) -> Self {
        Self::from_prefs(w as u8, (w >> 8) as u8, (w >> 16) as u8)
    }
}

impl Default for FanConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The fan's decision state. Times are milliseconds of a monotonic clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fan {
    /// The last reading, tenths of °C; `None` for no plausible one (or none yet).
    temp_dc: Option<i16>,
    /// The hysteresis state of `auto`.
    thermal_on: bool,
    /// The safety floor holds the fan on (any mode).
    critical: bool,
    /// A transmission is on the air.
    tx_active: bool,
    /// The transmission on the air runs the fan (it started, or got, warm).
    tx_boost: bool,
    /// The fan runs until then after a warm transmission ended.
    cooldown_until_ms: Option<u64>,
    /// The fan's level.
    on: bool,
}

impl Default for Fan {
    fn default() -> Self {
        Self::new()
    }
}

impl Fan {
    /// The state at boot: no reading yet, so the fan runs (until the first reading in `auto`).
    pub const fn new() -> Self {
        Self {
            temp_dc: None,
            thermal_on: false,
            critical: false,
            tx_active: false,
            tx_boost: false,
            cooldown_until_ms: None,
            on: true,
        }
    }

    /// Whether the fan runs.
    pub const fn is_on(&self) -> bool {
        self.on
    }

    /// The last reading, tenths of °C, `None` for no plausible one.
    pub const fn temp_dc(&self) -> Option<i16> {
        self.temp_dc
    }

    /// Whether the last reading is at or above `lo`, or missing (a missing reading counts as warm).
    fn warm(&self, cfg: &FanConfig) -> bool {
        self.temp_dc
            .is_none_or(|t| i32::from(t) >= i32::from(cfg.lo_c) * 10)
    }

    /// Whether a warm transmission (on the air, or in its cooldown at `now_ms`) runs the fan.
    fn tx_cooling(&mut self, now_ms: u64) -> bool {
        if self.tx_active && self.tx_boost {
            return true;
        }
        match self.cooldown_until_ms {
            Some(until) if now_ms < until => true,
            Some(_) => {
                self.cooldown_until_ms = None;
                false
            }
            None => false,
        }
    }

    /// Recomputes the level at `now_ms` and returns it.
    fn decide(&mut self, cfg: &FanConfig, now_ms: u64) -> bool {
        let cooling = self.tx_cooling(now_ms);
        // The safety floor: a plausible reading only; no reading leaves `off` off.
        if let Some(t) = self.temp_dc {
            if t >= CRITICAL_ON_DC {
                self.critical = true;
            } else if t < CRITICAL_OFF_DC {
                self.critical = false;
            }
        }
        self.on = match cfg.mode {
            _ if self.critical => true,
            FanMode::On => true,
            FanMode::Off => false,
            FanMode::Auto => match self.temp_dc {
                None => true,
                Some(t) => {
                    let t = i32::from(t);
                    if t >= i32::from(cfg.hi_c) * 10 {
                        self.thermal_on = true;
                    } else if t < i32::from(cfg.lo_c) * 10 {
                        self.thermal_on = false;
                    }
                    self.thermal_on || cooling
                }
            },
        };
        self.on
    }

    /// A new thermistor reading at `now_ms` (`None`: no plausible reading). Returns the level.
    pub fn reading(&mut self, cfg: &FanConfig, temp_dc: Option<i16>, now_ms: u64) -> bool {
        self.temp_dc = temp_dc;
        // A transmission on the air that warmed past `lo` runs the fan from now on.
        if self.tx_active && cfg.mode == FanMode::Auto && self.warm(cfg) {
            self.tx_boost = true;
        }
        self.decide(cfg, now_ms)
    }

    /// The settings changed (or time passed) at `now_ms`: the level for them. Returns it.
    pub fn update(&mut self, cfg: &FanConfig, now_ms: u64) -> bool {
        self.decide(cfg, now_ms)
    }

    /// One pass of the fan task at `now_ms`: `started` is whether the transmission count moved
    /// since the last pass, `on_air` the TX level read after the count. The level decides
    /// whether a transmission is on the air, so a start whose level is not yet visible is
    /// picked up on the pass that sees it, and one that is over already still gets its end (and
    /// cooldown). Returns the level.
    pub fn tx_pass(&mut self, cfg: &FanConfig, started: bool, on_air: bool, now_ms: u64) -> bool {
        if started || (on_air && !self.tx_active) {
            self.tx_start(cfg, now_ms);
        }
        if !on_air {
            self.tx_end(cfg, now_ms);
        }
        self.decide(cfg, now_ms)
    }

    /// A transmission started at `now_ms`. It runs the fan in `auto` when the board is warm.
    /// Returns the level.
    pub fn tx_start(&mut self, cfg: &FanConfig, now_ms: u64) -> bool {
        self.tx_active = true;
        self.tx_boost = cfg.mode == FanMode::Auto && self.warm(cfg);
        self.decide(cfg, now_ms)
    }

    /// The transmission ended at `now_ms`: one that ran the fan keeps it running for
    /// [`TX_COOLDOWN_MS`]. Returns the level.
    pub fn tx_end(&mut self, cfg: &FanConfig, now_ms: u64) -> bool {
        if self.tx_active && self.tx_boost {
            self.cooldown_until_ms = Some(now_ms.saturating_add(TX_COOLDOWN_MS));
        }
        self.tx_active = false;
        self.tx_boost = false;
        self.decide(cfg, now_ms)
    }

    /// Seconds left of the transmission cooldown at `now_ms`, rounded up: the whole cooldown
    /// while a warm transmission is on the air, 0 when none runs.
    pub fn cooldown_s(&self, now_ms: u64) -> u16 {
        if self.tx_active && self.tx_boost {
            return TX_COOLDOWN_MS.div_ceil(1000) as u16;
        }
        match self.cooldown_until_ms {
            Some(until) if until > now_ms => (until - now_ms).div_ceil(1000) as u16,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    const AUTO: FanConfig = FanConfig::DEFAULT;

    /// The pad voltage at `t_c` °C, from the B equation in `f64`.
    fn mv_at(t_c: f64) -> u16 {
        let r = 10_000.0 * (3380.0 * (1.0 / (t_c + 273.15) - 1.0 / 298.15)).exp();
        (3300.0 * 10_000.0 / (10_000.0 + r)).round() as u16
    }

    #[test]
    fn ln_matches_std() {
        let mut x = 1e-3f32;
        while x < 1e3 {
            let want = f64::from(x).ln();
            let got = f64::from(ln(x));
            assert!((got - want).abs() < 4e-6, "ln({x}) = {got}, want {want}");
            x *= 1.037;
        }
        assert_eq!(ln(1.0), 0.0);
    }

    #[test]
    fn the_divider_midpoint_is_25_c() {
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, 1650), Some(250));
    }

    #[test]
    fn temperatures_round_trip_through_the_divider() {
        for t in (-15..=105).step_by(5) {
            let mv = mv_at(f64::from(t));
            let dc = ntc_temp_dc(&TBEAM_1W_NTC, mv).expect("plausible");
            // The pad's 1 mV steps and the rounding: within 0.3 °C over this range.
            assert!(
                (i32::from(dc) - t * 10).abs() <= 3,
                "{t} °C: {mv} mV -> {dc}"
            );
        }
        // The voltage rises with the temperature.
        let mut last = i16::MIN;
        for mv in (mv_at(-19.0)..mv_at(119.0)).step_by(10) {
            let dc = ntc_temp_dc(&TBEAM_1W_NTC, mv).expect("plausible");
            assert!(dc >= last, "{mv} mV");
            last = dc;
        }
    }

    #[test]
    fn implausible_readings_are_none() {
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, 0), None);
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, 3300), None);
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, u16::MAX), None);
        // An open thermistor reads near 0 V (far below -20 °C), a shorted one near the supply.
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, 1), None);
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, mv_at(-25.0)), None);
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, 3299), None);
        assert_eq!(ntc_temp_dc(&TBEAM_1W_NTC, mv_at(125.0)), None);
        assert!(ntc_temp_dc(&TBEAM_1W_NTC, mv_at(-19.0)).is_some());
        assert!(ntc_temp_dc(&TBEAM_1W_NTC, mv_at(119.0)).is_some());
        // A degenerate spec never divides by zero.
        let bad = NtcSpec {
            beta_k: 0,
            ..TBEAM_1W_NTC
        };
        assert_eq!(ntc_temp_dc(&bad, 1650), None);
    }

    #[test]
    fn config_from_prefs_falls_back_on_bad_thresholds() {
        assert_eq!(FanConfig::from_prefs(0, 30, 36), AUTO);
        assert_eq!(FanConfig::from_prefs(1, 20, 50).mode, FanMode::On);
        assert_eq!(FanConfig::from_prefs(2, 20, 50).mode, FanMode::Off);
        assert_eq!(FanConfig::from_prefs(9, 20, 50).mode, FanMode::Auto);
        for (lo, hi) in [(40, 40), (50, 40), (101, 110), (20, 121), (0, 0)] {
            let c = FanConfig::from_prefs(0, lo, hi);
            assert_eq!((c.lo_c, c.hi_c), (30, 36), "{lo}..{hi}");
        }
        for c in [
            AUTO,
            FanConfig::from_prefs(1, 0, 120),
            FanConfig::from_prefs(2, 100, 101),
        ] {
            assert_eq!(FanConfig::unpack(c.pack()), c);
        }
    }

    #[test]
    fn auto_follows_the_hysteresis() {
        let mut f = Fan::new();
        assert!(f.is_on(), "on at boot until a reading");
        assert!(!f.reading(&AUTO, Some(250), 0));
        assert!(!f.reading(&AUTO, Some(359), 1_000));
        assert!(f.reading(&AUTO, Some(360), 2_000), "on at hi");
        assert!(
            f.reading(&AUTO, Some(330), 3_000),
            "stays on between lo and hi"
        );
        assert!(f.reading(&AUTO, Some(300), 4_000), "still on at lo");
        assert!(!f.reading(&AUTO, Some(299), 5_000), "off below lo");
        assert!(
            !f.reading(&AUTO, Some(330), 6_000),
            "stays off between lo and hi"
        );
    }

    #[test]
    fn a_transmission_on_a_cool_board_leaves_the_fan_off() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(250), 0);
        assert!(!f.tx_start(&AUTO, 100));
        assert!(!f.reading(&AUTO, Some(280), 1_000));
        assert!(!f.tx_end(&AUTO, 1_500));
        assert_eq!(f.cooldown_s(1_500), 0);
        assert!(!f.reading(&AUTO, Some(280), 2_000));
    }

    #[test]
    fn a_warm_transmission_runs_the_fan_through_its_cooldown() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(310), 0);
        assert!(!f.is_on(), "between lo and hi, rising: off");
        assert!(f.tx_start(&AUTO, 1_000), "warm: on for the transmission");
        assert_eq!(f.cooldown_s(1_000), 15);
        assert!(f.tx_end(&AUTO, 2_000));
        assert_eq!(f.cooldown_s(2_000), 15);
        assert_eq!(f.cooldown_s(2_001), 15);
        assert_eq!(f.cooldown_s(16_000), 1);
        assert!(f.reading(&AUTO, Some(310), 16_999));
        assert!(!f.reading(&AUTO, Some(310), 17_000), "cooldown over");
        assert_eq!(f.cooldown_s(17_000), 0);
        // The transmission did not latch the hysteresis: still off between lo and hi.
        assert!(!f.reading(&AUTO, Some(350), 30_000));
    }

    #[test]
    fn a_transmission_that_warms_past_lo_runs_the_fan() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(290), 0);
        assert!(!f.tx_start(&AUTO, 100));
        assert!(
            f.reading(&AUTO, Some(300), 1_000),
            "warmed past lo on the air"
        );
        assert!(f.tx_end(&AUTO, 1_500));
        assert!(f.update(&AUTO, 16_499));
        assert!(!f.update(&AUTO, 16_500));
    }

    #[test]
    fn a_new_warm_transmission_restarts_the_cooldown() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(320), 0);
        f.tx_start(&AUTO, 0);
        f.tx_end(&AUTO, 1_000);
        f.tx_start(&AUTO, 10_000);
        f.tx_end(&AUTO, 11_000);
        assert!(f.update(&AUTO, 25_999));
        assert!(!f.update(&AUTO, 26_000));
    }

    #[test]
    fn a_cool_transmission_keeps_a_running_cooldown() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(320), 0);
        f.tx_start(&AUTO, 0);
        f.tx_end(&AUTO, 1_000);
        f.reading(&AUTO, Some(280), 2_000);
        assert!(f.is_on(), "cooldown runs even after the board cooled");
        assert!(f.tx_start(&AUTO, 3_000));
        assert!(f.tx_end(&AUTO, 4_000));
        assert!(
            !f.update(&AUTO, 16_000),
            "the cool transmission did not extend it"
        );
    }

    #[test]
    fn a_bad_reading_runs_the_fan_in_auto() {
        let mut f = Fan::new();
        assert!(!f.reading(&AUTO, Some(250), 0));
        assert!(f.reading(&AUTO, None, 1_000));
        assert!(f.tx_start(&AUTO, 1_100), "a missing reading counts as warm");
        f.tx_end(&AUTO, 1_200);
        assert!(
            f.reading(&AUTO, Some(250), 2_000),
            "the cooldown of that transmission"
        );
        assert!(!f.update(&AUTO, 16_200));
    }

    #[test]
    fn on_and_off_override_everything() {
        let on = FanConfig {
            mode: FanMode::On,
            ..AUTO
        };
        let off = FanConfig {
            mode: FanMode::Off,
            ..AUTO
        };
        let mut f = Fan::new();
        assert!(f.reading(&on, Some(200), 0));
        assert!(f.tx_end(&on, 100));
        assert!(!f.reading(&off, Some(500), 1_000));
        assert!(!f.reading(&off, None, 2_000), "off even with a bad reading");
        assert!(!f.tx_start(&off, 2_100));
        assert!(!f.tx_end(&off, 2_200));
        assert_eq!(f.cooldown_s(2_200), 0, "no boost in off");
        // Back to auto: the reading decides at once.
        assert!(f.update(&AUTO, 3_000), "the last reading was bad");
        assert!(!f.reading(&AUTO, Some(250), 4_000));
    }

    #[test]
    fn the_thresholds_follow_the_config() {
        let cfg = FanConfig::from_prefs(0, 40, 50);
        let mut f = Fan::new();
        assert!(!f.reading(&cfg, Some(390), 0));
        assert!(!f.tx_start(&cfg, 10), "below this lo: cool");
        f.tx_end(&cfg, 20);
        assert!(!f.reading(&cfg, Some(450), 500));
        assert!(f.tx_start(&cfg, 600), "at or above this lo: warm");
        f.tx_end(&cfg, 700);
        assert!(f.reading(&cfg, Some(500), 1_000));
        assert!(!f.reading(&cfg, Some(399), 16_000));
    }

    #[test]
    fn the_clock_never_overflows() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(320), 0);
        f.tx_start(&AUTO, u64::MAX - 1);
        assert!(f.tx_end(&AUTO, u64::MAX - 1));
        // The cooldown saturates at the end of the clock.
        assert_eq!(f.cooldown_s(u64::MAX - 1), 1);
        assert!(f.update(&AUTO, u64::MAX - 1));
        assert_eq!(f.cooldown_s(u64::MAX), 0);
        assert!(!f.update(&AUTO, u64::MAX));
    }

    const OFF: FanConfig = FanConfig {
        mode: FanMode::Off,
        ..FanConfig::DEFAULT
    };

    #[test]
    fn the_safety_floor_runs_the_fan_in_every_mode() {
        let high_auto = FanConfig::from_prefs(0, 100, 120);
        for cfg in [
            high_auto,
            OFF,
            FanConfig::from_prefs(2, 100, 120),
            FanConfig::from_prefs(1, 0, 120),
        ] {
            let mut f = Fan::new();
            assert_eq!(f.reading(&cfg, Some(649), 0), cfg.mode == FanMode::On);
            assert!(f.reading(&cfg, Some(650), 1_000), "{cfg:?}: on at 65 C");
            assert!(
                f.reading(&cfg, Some(620), 2_000),
                "held through the hysteresis"
            );
            assert!(f.reading(&cfg, Some(600), 3_000), "still held at 60 C");
            assert!(
                f.update(&cfg, 4_000),
                "a settings change does not release it"
            );
            let released = f.reading(&cfg, Some(599), 5_000);
            assert_eq!(
                released,
                cfg.mode == FanMode::On,
                "{cfg:?}: released below 60 C"
            );
        }
    }

    #[test]
    fn the_safety_floor_ignores_no_reading_in_off() {
        let mut f = Fan::new();
        assert!(!f.reading(&OFF, None, 0), "off stays off without a reading");
        assert!(f.reading(&OFF, Some(700), 1_000));
        // The reading is lost while the floor holds: it keeps holding.
        assert!(f.reading(&OFF, None, 2_000));
        assert!(!f.reading(&OFF, Some(550), 3_000));
    }

    #[test]
    fn the_safety_floor_keeps_the_auto_hysteresis_apart() {
        let mut f = Fan::new();
        assert!(f.reading(&AUTO, Some(700), 0));
        // Below 60 C but above hi: auto's own state keeps the fan on.
        assert!(f.reading(&AUTO, Some(400), 1_000));
        assert!(!f.reading(&AUTO, Some(290), 2_000));
    }

    #[test]
    fn stuck_guard_needs_identical_samples_in_a_row() {
        let mut g = StuckGuard::new();
        let flat = [1800u16; 8];
        let mut noisy = flat;
        noisy[3] = 1801;
        assert!(g.accept(&noisy));
        assert!(g.accept(&flat));
        assert!(g.accept(&flat));
        assert!(!g.accept(&flat), "the third flat reading in a row");
        assert!(!g.accept(&flat));
        assert!(g.accept(&noisy), "a varying reading clears it");
        assert!(g.accept(&flat), "and the count starts again");
        // A different flat code restarts the count.
        assert!(g.accept(&[1700u16; 8]));
        assert!(g.accept(&[1700u16; 8]));
        assert!(g.accept(&[1800u16; 8]));
        // Too few samples to judge, and none.
        assert!(g.accept(&[5]));
        assert!(g.accept(&[]));
    }

    #[test]
    fn a_start_seen_before_its_level_is_not_lost() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(400), 0);
        // The count moved, the level reads over: a short warm TX ran the fan's cooldown.
        assert!(f.tx_pass(&AUTO, true, false, 100));
        assert_eq!(f.cooldown_s(100), 15);
        // Cool board: the same pattern leaves the fan alone.
        let mut c = Fan::new();
        c.reading(&AUTO, Some(250), 0);
        assert!(!c.tx_pass(&AUTO, true, false, 100));
        assert_eq!(c.cooldown_s(100), 0);
    }

    #[test]
    fn the_level_alone_starts_a_transmission() {
        let mut f = Fan::new();
        f.reading(&AUTO, Some(320), 0);
        // The level is seen on a pass whose count did not move: still a transmission.
        assert!(f.tx_pass(&AUTO, false, true, 100));
        assert_eq!(f.cooldown_s(100), 15, "warm: boosted while on the air");
        assert!(
            f.tx_pass(&AUTO, false, true, 200),
            "stays on while on the air"
        );
        assert!(
            f.tx_pass(&AUTO, false, false, 300),
            "cooldown after the end"
        );
        assert!(!f.tx_pass(&AUTO, false, false, 15_400));
        // Idle passes change nothing.
        let mut c = Fan::new();
        c.reading(&AUTO, Some(250), 0);
        assert!(!c.tx_pass(&AUTO, false, false, 100));
        assert!(!c.tx_pass(&AUTO, false, true, 200), "cool TX: no fan");
    }
}
