//! Low-battery policy: auto-shutdown and the low-battery alert (`app/PowerPolicy.{h,cpp}`).
//!
//! A pure state machine. The role calls [`PowerPolicy::tick`] from its housekeeping event and
//! acts on the returned [`PowerActions`] (notify the app, show the low-battery screen, schedule
//! the power-off, save the shutdown reason); none of that lives here. Both checks sample the
//! battery every 30 s and need three low readings in a row, so a TX sag cannot trigger them; both
//! skip while the board reports external power. A reading under [`NO_CELL_MV`] means "no battery".

/// Below this no Li-ion cell is running the node: no battery, not a low one.
pub const NO_CELL_MV: u16 = 2000;
/// Battery sampling period.
pub const CHECK_INTERVAL_MS: u32 = 30_000;
/// Consecutive low readings required to act.
pub const CONFIRM_COUNT: u8 = 3;
/// The alert re-arms this far above its threshold.
pub const ALERT_REARM_MV: u16 = 150;
/// Largest value `set autoshutdown` accepts.
pub const AUTO_SHUTDOWN_MAX_MV: u16 = 5000;
/// `v_battery_alert_mv` value meaning "derive from the shutdown cutoff".
pub const ALERT_MV_DEFAULT: u16 = 0xFFFF;

/// Prefs the policy reads, passed on every tick so changes apply immediately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerConfig {
    /// Shutdown cutoff in mV, 0 = off. A build without auto-shutdown passes 0.
    pub auto_shutdown_mv: u16,
    /// Alert threshold in mV: 0 = off, [`ALERT_MV_DEFAULT`] = derived.
    pub v_battery_alert_mv: u16,
    /// The alert is wanted at all (the v-contact is on).
    pub alert_enabled: bool,
}

impl PowerConfig {
    /// The alert threshold in mV, 0 = off. The default is 200 mV above the auto-shutdown cutoff,
    /// so the alert comes first; 3500 mV without a cutoff. Deviation from ZephCore: the sum
    /// saturates at `u16::MAX`, where C wraps `(uint16_t)(cutoff + 200)` (only reachable with a
    /// cutoff above 65335 mV).
    pub const fn alert_threshold_mv(&self) -> u16 {
        if self.v_battery_alert_mv != ALERT_MV_DEFAULT {
            self.v_battery_alert_mv
        } else if self.auto_shutdown_mv != 0 {
            self.auto_shutdown_mv.saturating_add(200)
        } else {
            3500
        }
    }
}

/// One battery sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatterySample {
    /// Pack voltage in mV (0 or under [`NO_CELL_MV`] = no battery).
    pub mv: u16,
    /// The board reports external power (charger, bench cable).
    pub external_power: bool,
}

/// What the role must do after a tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerActions {
    /// The alert threshold was crossed: `(mv, threshold_mv)`, once per discharge.
    pub alert: Option<(u16, u16)>,
    /// Low-battery shutdown confirmed; the policy then goes quiet ([`PowerPolicy::shutting_down`]).
    pub shutdown: bool,
}

/// Why `set autoshutdown` refused its argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoShutdownError {
    /// Not a plain decimal number.
    NotANumber,
    /// Above [`AUTO_SHUTDOWN_MAX_MV`].
    OutOfRange,
}

/// Parses the argument of `set autoshutdown`: leading spaces, digits only, trailing whitespace.
pub fn parse_auto_shutdown_mv(arg: &str) -> Result<u16, AutoShutdownError> {
    let arg = arg
        .trim_start_matches(' ')
        .trim_end_matches([' ', '\r', '\n', '\t']);
    if arg.is_empty() || !arg.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AutoShutdownError::NotANumber);
    }
    match arg.parse::<u16>() {
        Ok(v) if v <= AUTO_SHUTDOWN_MAX_MV => Ok(v),
        _ => Err(AutoShutdownError::OutOfRange),
    }
}

/// The low-battery state machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PowerPolicy {
    next_check_ms: u32,
    checked: bool,
    alert_low: u8,
    alert_latched: bool,
    shutdown_low: u8,
    shutting_down: bool,
}

impl PowerPolicy {
    /// A fresh policy; the first tick samples immediately.
    pub const fn new() -> Self {
        Self {
            next_check_ms: 0,
            checked: false,
            alert_low: 0,
            alert_latched: false,
            shutdown_low: 0,
            shutting_down: false,
        }
    }

    /// Whether a shutdown has been committed.
    pub const fn shutting_down(&self) -> bool {
        self.shutting_down
    }

    /// Whether [`tick`](Self::tick) would sample at `now_ms`.
    pub const fn due(&self, now_ms: u32) -> bool {
        !self.shutting_down
            && (!self.checked || now_ms.wrapping_sub(self.next_check_ms) >= CHECK_INTERVAL_MS)
    }

    /// Milliseconds until the next sample, 0 when due, `None` once shutting down.
    pub const fn ms_until_next_check(&self, now_ms: u32) -> Option<u32> {
        if self.shutting_down {
            None
        } else if !self.checked {
            Some(0)
        } else {
            let elapsed = now_ms.wrapping_sub(self.next_check_ms);
            Some(CHECK_INTERVAL_MS.saturating_sub(elapsed))
        }
    }

    /// The alert threshold changed: arm it again.
    pub fn rearm_alert(&mut self) {
        self.alert_latched = false;
        self.alert_low = 0;
    }

    /// `set autoshutdown` changed the cutoff: restart the confirmation count.
    pub fn reset_shutdown_count(&mut self) {
        self.shutdown_low = 0;
    }

    /// Housekeeping tick. Self-throttled to one sample per 30 s; `sample` is only called when a
    /// reading is due, so the ADC is not touched otherwise.
    pub fn tick(
        &mut self,
        now_ms: u32,
        cfg: &PowerConfig,
        sample: impl FnOnce() -> BatterySample,
    ) -> PowerActions {
        let mut out = PowerActions::default();
        if !self.due(now_ms) {
            return out;
        }
        self.checked = true;
        self.next_check_ms = now_ms;

        let s = sample();
        if s.mv < NO_CELL_MV {
            self.alert_low = 0;
            self.shutdown_low = 0;
            return out;
        }
        let on_battery = !s.external_power;
        out.alert = self.check_alert(s.mv, on_battery, cfg);
        out.shutdown = self.check_shutdown(s.mv, on_battery, cfg);
        out
    }

    fn check_alert(&mut self, mv: u16, on_battery: bool, cfg: &PowerConfig) -> Option<(u16, u16)> {
        let thresh = cfg.alert_threshold_mv();
        if thresh == 0 || !cfg.alert_enabled {
            return None;
        }
        if !on_battery || u32::from(mv) >= u32::from(thresh) + u32::from(ALERT_REARM_MV) {
            self.rearm_alert();
            return None;
        }
        if mv >= thresh {
            self.alert_low = 0;
            return None;
        }
        if self.alert_latched {
            return None;
        }
        self.alert_low += 1;
        if self.alert_low < CONFIRM_COUNT {
            return None;
        }
        self.alert_latched = true;
        Some((mv, thresh))
    }

    fn check_shutdown(&mut self, mv: u16, on_battery: bool, cfg: &PowerConfig) -> bool {
        let cutoff = cfg.auto_shutdown_mv;
        if cutoff == 0 || mv >= cutoff || !on_battery {
            // Never cut a node on a bench cable or a charger.
            self.shutdown_low = 0;
            return false;
        }
        self.shutdown_low += 1;
        if self.shutdown_low < CONFIRM_COUNT {
            return false;
        }
        self.shutting_down = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: PowerConfig = PowerConfig {
        auto_shutdown_mv: 3300,
        v_battery_alert_mv: ALERT_MV_DEFAULT,
        alert_enabled: true,
    };

    fn batt(mv: u16) -> BatterySample {
        BatterySample {
            mv,
            external_power: false,
        }
    }

    /// Runs one 30 s tick at step `i`.
    fn step(p: &mut PowerPolicy, i: u32, cfg: &PowerConfig, s: BatterySample) -> PowerActions {
        p.tick(i * CHECK_INTERVAL_MS, cfg, || s)
    }

    #[test]
    fn threshold_derivation() {
        assert_eq!(CFG.alert_threshold_mv(), 3500);
        let none = PowerConfig {
            auto_shutdown_mv: 0,
            ..CFG
        };
        assert_eq!(none.alert_threshold_mv(), 3500);
        let off = PowerConfig {
            v_battery_alert_mv: 0,
            ..CFG
        };
        assert_eq!(off.alert_threshold_mv(), 0);
        let set = PowerConfig {
            v_battery_alert_mv: 3600,
            ..CFG
        };
        assert_eq!(set.alert_threshold_mv(), 3600);
        let big = PowerConfig {
            auto_shutdown_mv: 65_500,
            ..CFG
        };
        assert_eq!(big.alert_threshold_mv(), u16::MAX);
    }

    #[test]
    fn throttle_and_wrap() {
        let mut p = PowerPolicy::new();
        let mut calls = 0;
        let t0 = u32::MAX - 10_000;
        p.tick(t0, &CFG, || {
            calls += 1;
            batt(4000)
        });
        p.tick(t0.wrapping_add(29_999), &CFG, || {
            calls += 1;
            batt(4000)
        });
        assert_eq!(calls, 1);
        assert_eq!(p.ms_until_next_check(t0.wrapping_add(10_000)), Some(20_000));
        p.tick(t0.wrapping_add(30_000), &CFG, || {
            calls += 1;
            batt(4000)
        });
        assert_eq!(calls, 2);
    }

    #[test]
    fn shutdown_needs_three_consecutive_low_readings() {
        let mut p = PowerPolicy::new();
        assert!(!step(&mut p, 0, &CFG, batt(3200)).shutdown);
        assert!(!step(&mut p, 1, &CFG, batt(3200)).shutdown);
        assert!(!step(&mut p, 2, &CFG, batt(3400)).shutdown); // recovered: count resets
        assert!(!step(&mut p, 3, &CFG, batt(3200)).shutdown);
        assert!(!step(&mut p, 4, &CFG, batt(3200)).shutdown);
        assert!(step(&mut p, 5, &CFG, batt(3200)).shutdown);
        assert!(p.shutting_down());
        assert_eq!(step(&mut p, 6, &CFG, batt(3000)), PowerActions::default());
        assert_eq!(p.ms_until_next_check(0), None);
    }

    #[test]
    fn external_power_and_no_cell_never_shut_down() {
        let mut p = PowerPolicy::new();
        for i in 0..6 {
            let ext = BatterySample {
                mv: 3000,
                external_power: true,
            };
            assert!(!step(&mut p, i, &CFG, ext).shutdown);
        }
        for i in 6..12 {
            assert_eq!(step(&mut p, i, &CFG, batt(0)), PowerActions::default());
            assert_eq!(
                step(&mut p, i + 100, &CFG, batt(NO_CELL_MV - 1)),
                PowerActions::default()
            );
        }
        let off = PowerConfig {
            auto_shutdown_mv: 0,
            ..CFG
        };
        for i in 200..210 {
            assert!(!step(&mut p, i, &off, batt(2500)).shutdown);
        }
    }

    #[test]
    fn alert_fires_once_per_discharge_and_rearms() {
        let cfg = PowerConfig {
            auto_shutdown_mv: 0,
            ..CFG
        }; // threshold 3500
        let mut p = PowerPolicy::new();
        assert_eq!(step(&mut p, 0, &cfg, batt(3490)).alert, None);
        assert_eq!(step(&mut p, 1, &cfg, batt(3490)).alert, None);
        assert_eq!(step(&mut p, 2, &cfg, batt(3490)).alert, Some((3490, 3500)));
        assert_eq!(step(&mut p, 3, &cfg, batt(3400)).alert, None); // latched
        assert_eq!(step(&mut p, 4, &cfg, batt(3600)).alert, None); // inside hysteresis: still latched
        for i in 5..8 {
            let a = step(&mut p, i, &cfg, batt(3490)).alert;
            assert_eq!(a, None);
        }
        assert_eq!(step(&mut p, 8, &cfg, batt(3650)).alert, None); // re-arms
        step(&mut p, 9, &cfg, batt(3490));
        step(&mut p, 10, &cfg, batt(3490));
        assert_eq!(step(&mut p, 11, &cfg, batt(3490)).alert, Some((3490, 3500)));
    }

    #[test]
    fn alert_disabled_or_charging_is_silent() {
        let mut p = PowerPolicy::new();
        let off = PowerConfig {
            alert_enabled: false,
            ..CFG
        };
        for i in 0..5 {
            assert_eq!(step(&mut p, i, &off, batt(3400)).alert, None);
        }
        let ext = BatterySample {
            mv: 3400,
            external_power: true,
        };
        for i in 5..10 {
            assert_eq!(step(&mut p, i, &CFG, ext).alert, None);
        }
    }

    #[test]
    fn auto_shutdown_argument_parsing() {
        assert_eq!(parse_auto_shutdown_mv("3300"), Ok(3300));
        assert_eq!(parse_auto_shutdown_mv("  0 \r\n"), Ok(0));
        assert_eq!(parse_auto_shutdown_mv("5000"), Ok(5000));
        assert_eq!(
            parse_auto_shutdown_mv("5001"),
            Err(AutoShutdownError::OutOfRange)
        );
        assert_eq!(
            parse_auto_shutdown_mv("99999999999"),
            Err(AutoShutdownError::OutOfRange)
        );
        assert_eq!(
            parse_auto_shutdown_mv(""),
            Err(AutoShutdownError::NotANumber)
        );
        assert_eq!(
            parse_auto_shutdown_mv("-1"),
            Err(AutoShutdownError::NotANumber)
        );
        assert_eq!(
            parse_auto_shutdown_mv("12x"),
            Err(AutoShutdownError::NotANumber)
        );
        assert_eq!(
            parse_auto_shutdown_mv("1 2"),
            Err(AutoShutdownError::NotANumber)
        );
    }
}
