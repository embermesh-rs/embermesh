//! The T-Deck's battery voltage: GPIO4 (ADC1 channel 3) behind a 100k/100k divider, so the pad
//! sees half the cell voltage (a full 4.2 V cell reads 2.1 V, inside the 11 dB range).
//!
//! ADC1 belongs to the entropy source for the whole run; each reading borrows it for well under a
//! millisecond through `chip::adc1_oneshot` (which saves, restores and checks the entropy setup).
//! A reading is a discarded settling conversion and [`SAMPLES`] conversions, averaged, calibrated
//! with the eFuse curve fitting and doubled. The published one serves the companion protocol
//! (`Board::battery_mv`) and the on-device UI (percentage from the generic LiPo curve, as other
//! boards without their own curve). The T-Deck has no charge-status line, so whether it charges is
//! unknown. If a lend ever could not be put back (the node reset for it), the reading stays off
//! until the next power-on (`chip::adc1_oneshot::lend_faulted`).
//!
//! **When it reads.** The task looks every [`TICK_MS`] whether a reading is due ([`ReadTimer`]): at
//! start, every [`PERIOD_ON_MS`] with the screen on (so "USB" comes and goes promptly), every
//! [`PERIOD_OFF_MS`] with it off, and at the first look after the screen came on. The faster
//! readings only watch for a change of the power: a reading is published ([`Publisher`]) when the
//! [`Power`] changed, else once per [`PUBLISH_MS`], so the voltage and the percentage do not
//! jitter. A change also wakes the mesh task, which hands the status to the UI and may otherwise
//! sleep for up to 10 s.
//!
//! **External power.** On USB the divider sees the charger's side, 4.40 to 4.55 V on this board,
//! which no cell reaches: a reading above [`EXTERNAL_MV`] is external power, not a charge
//! ([`Power::External`]), until one at or below [`EXTERNAL_EXIT_MV`]. The UI then shows
//! "USB" and the board reports external power to the low-battery policy. For [`SETTLE_MS`] after
//! the first reading without it the power is [`Power::Settling`] (the UI shows no charge): the
//! cell is still recovering from the charger.
//!
//! The conversion and these decisions are plain code at the top of this file, so the host tests
//! compile them.

use em_ui::model::BatterySource;
use embermesh::ext::battery_curve::BATTERY_CURVE_DEFAULT;

use crate::chip::adc1_oneshot::Calibration;

/// ADC1 channel of GPIO4.
pub(crate) const CHANNEL: u8 = 3;
/// The divider's ratio: the cell voltage over the pad voltage.
pub(crate) const DIVIDER: u16 = 2;
/// Conversions averaged per reading.
pub(crate) const SAMPLES: usize = 8;
/// How often the task looks whether a reading is due, ms: the longest a reading waits after the
/// screen came on.
pub(crate) const TICK_MS: u64 = 1_000;
/// Between readings with the screen on, ms. Each reading borrows ADC1 from the entropy source for
/// about 0.24 ms, and the next random draw then waits about 1 ms once (`chip::rng::lend`).
pub(crate) const PERIOD_ON_MS: u64 = 2_000;
/// Between readings with the screen off, ms.
pub(crate) const PERIOD_OFF_MS: u64 = 30_000;
/// A reading that changes nothing about the power is published this long after the last published
/// one, ms.
pub(crate) const PUBLISH_MS: u64 = 30_000;
/// A cell voltage below this is no battery (or a broken reading): reported as none.
pub(crate) const MIN_CELL_MV: u16 = 1000;

/// A reading above this is external power, not a cell (a Li-ion cell charges to 4.2 V).
pub(crate) const EXTERNAL_MV: u16 = 4300;
/// External power lasts until a reading at or below this, so readings around [`EXTERNAL_MV`] do
/// not flip it. A full cell just off the charger (4.2 V, 4242 mV if the ADC reads 1 % high) is
/// below it; the lowest reading seen on USB (4400 mV) is well above.
pub(crate) const EXTERNAL_EXIT_MV: u16 = 4250;
/// How long no charge is shown after external power went away, ms.
pub(crate) const SETTLE_MS: u64 = 6_000;

/// Whether `period` ms have passed at `now_ms` since `since` (`None`: never, so yes).
pub(crate) fn elapsed(since: Option<u64>, now_ms: u64, period: u64) -> bool {
    since.is_none_or(|t| now_ms.saturating_sub(t) >= period)
}

/// Decides when a reading is due. Times are ms since boot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReadTimer {
    /// The last reading, taken or missed.
    last_ms: Option<u64>,
    /// The screen was on at the last look.
    screen_on: bool,
}

impl ReadTimer {
    /// Whether to read now. A `true` counts as the reading, so one that then fails is not tried
    /// again before the next period.
    pub(crate) fn due(&mut self, now_ms: u64, screen_on: bool) -> bool {
        let came_on = screen_on && !self.screen_on;
        self.screen_on = screen_on;
        let period = if screen_on {
            PERIOD_ON_MS
        } else {
            PERIOD_OFF_MS
        };
        let due = came_on || elapsed(self.last_ms, now_ms, period);
        if due {
            self.last_ms = Some(now_ms);
        }
        due
    }
}

/// What to do with a reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Publish {
    /// Keep showing the last published one.
    Keep,
    /// Publish it: the last published one is [`PUBLISH_MS`] old.
    Refresh,
    /// Publish it, and show it at once: the [`Power`] changed.
    Changed,
}

/// Decides which readings are published.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Publisher {
    /// The last published reading's power and time (ms since boot).
    last: Option<(Power, u64)>,
}

impl Publisher {
    /// What to do with a reading of `power` taken at `now_ms`.
    pub(crate) fn offer(&mut self, power: Power, now_ms: u64) -> Publish {
        let what = match self.last {
            Some((p, _)) if p != power => Publish::Changed,
            None => Publish::Changed,
            Some((_, at)) if elapsed(Some(at), now_ms, PUBLISH_MS) => Publish::Refresh,
            Some(_) => return Publish::Keep,
        };
        self.last = Some((power, now_ms));
        what
    }
}

/// What a reading says about the power.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Power {
    /// No reading, or no battery.
    None,
    /// The cell's voltage: a charge.
    Cell,
    /// External power (USB): the reading is not a charge.
    External,
    /// External power just went away: the cell's voltage, but not yet a fair charge.
    Settling,
}

impl Power {
    /// The UI's view: `None` without a reading.
    pub(crate) fn source(self) -> Option<BatterySource> {
        match self {
            Power::None => None,
            Power::Cell => Some(BatterySource::Cell),
            Power::External => Some(BatterySource::External),
            Power::Settling => Some(BatterySource::Settling),
        }
    }
}

/// Turns the readings into [`Power`], timing the settling after external power.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PowerTracker {
    /// The last reading was external power.
    external: bool,
    /// The first reading after external power went away (ms since boot), while settling.
    settling_from: Option<u64>,
}

impl PowerTracker {
    /// The power for the cell voltage `mv` (`None`: no battery) read at `now_ms` (ms since boot).
    /// `None` changes nothing for the readings after it: the settling runs on by the clock.
    pub(crate) fn update(&mut self, mv: Option<u16>, now_ms: u64) -> Power {
        let Some(mv) = mv else {
            return Power::None;
        };
        let limit = if self.external {
            EXTERNAL_EXIT_MV
        } else {
            EXTERNAL_MV
        };
        let was_external = core::mem::replace(&mut self.external, mv > limit);
        if self.external {
            self.settling_from = None;
            return Power::External;
        }
        if was_external {
            self.settling_from = Some(now_ms);
        }
        if elapsed(self.settling_from, now_ms, SETTLE_MS) {
            self.settling_from = None;
            Power::Cell
        } else {
            Power::Settling
        }
    }
}

/// The rounded mean of `raw`, `None` when empty.
pub(crate) fn average(raw: &[u16]) -> Option<u16> {
    let n = u32::try_from(raw.len()).ok().filter(|&n| n > 0)?;
    let sum: u32 = raw.iter().map(|&r| u32::from(r)).sum();
    u16::try_from((sum + n / 2) / n).ok()
}

/// The cell voltage in mV for the averaged raw reading `raw`, or `None` below [`MIN_CELL_MV`].
pub(crate) fn cell_mv(cal: &Calibration, raw: u16) -> Option<u16> {
    let mv = cal.pad_mv(raw).saturating_mul(DIVIDER);
    (mv >= MIN_CELL_MV).then_some(mv)
}

/// The charge in percent for a cell at `mv` (the generic LiPo curve).
pub(crate) fn percent(mv: u16) -> u8 {
    BATTERY_CURVE_DEFAULT.percent(mv)
}

/// Whether a published reading of `pct` (`None`: no battery) goes to the log at INFO: the first
/// one, and then only when the charge moved by a percent or more since the last one logged at
/// INFO, or the battery came or went. Updates `shown` when it does. Readings that are not
/// published are not asked about, so the log is as quiet as the display.
pub(crate) fn log_change(shown: &mut Option<Option<u8>>, pct: Option<u8>) -> bool {
    if *shown == Some(pct) {
        return false;
    }
    *shown = Some(pct);
    true
}

#[cfg(target_os = "none")]
pub use hw::{battery_task, external, mv, provide_pin, reading};

#[cfg(target_os = "none")]
mod hw {
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicU8, AtomicU16, Ordering};

    use embassy_sync::blocking_mutex::Mutex;
    use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
    use embassy_time::{Instant, Timer};
    use embermesh::role::MeshEvent;
    use esp_hal::analog::adc::{AdcConfig, AdcPin, Attenuation};
    use esp_hal::efuse::{AdcCalibUnit, rtc_calib_cal_code, rtc_calib_cal_mv, rtc_calib_init_code};
    use esp_hal::peripherals::{ADC1, GPIO4};
    use log::{info, warn};

    use super::{
        CHANNEL, PUBLISH_MS, Power, PowerTracker, Publish, Publisher, ReadTimer, SAMPLES, TICK_MS,
        average, cell_mv, elapsed, log_change, percent,
    };
    use crate::chip::adc1_oneshot::{Calibration, lend_faulted, read_channel};

    /// The battery pad, configured analog; kept here so nothing else drives it.
    type BatteryPin = AdcPin<GPIO4<'static>, ADC1<'static>>;

    /// The pad from the board module, until the task takes it.
    static PIN: Mutex<CriticalSectionRawMutex, RefCell<Option<BatteryPin>>> =
        Mutex::new(RefCell::new(None));

    /// The published cell voltage in mV; 0 before the first reading or without a battery.
    static MV: AtomicU16 = AtomicU16::new(0);
    /// The published reading's [`Power`], as its index in [`POWERS`].
    static POWER: AtomicU8 = AtomicU8::new(0);
    const POWERS: [Power; 4] = [Power::None, Power::Cell, Power::External, Power::Settling];

    fn power() -> Power {
        POWERS
            .get(usize::from(POWER.load(Ordering::Relaxed)))
            .copied()
            .unwrap_or(Power::None)
    }

    /// Whether external power (USB) is present, `None` before the first reading or without a
    /// battery reading.
    pub fn external() -> Option<bool> {
        match power() {
            Power::None => None,
            p => Some(p == Power::External),
        }
    }

    /// Takes GPIO4 and makes it an analog input (no pull resistors, input buffer off). The board
    /// module calls it; touches no ADC register.
    pub fn provide_pin(pin: GPIO4<'static>) {
        let pin = AdcConfig::<ADC1<'static>>::new().enable_pin(pin, Attenuation::_11dB);
        PIN.lock(|c| *c.borrow_mut() = Some(pin));
    }

    /// The published battery reading in mV, `None` before the first one, without a battery, or on a
    /// board that gave no pin.
    pub fn mv() -> Option<u16> {
        match MV.load(Ordering::Relaxed) {
            0 => None,
            mv => Some(mv),
        }
    }

    /// The published reading for the UI.
    pub fn reading() -> Option<em_ui::model::Battery> {
        let source = power().source()?;
        mv().map(|mv| em_ui::model::Battery {
            mv,
            percent: percent(mv),
            charging: None,
            source,
        })
    }

    /// The eFuse calibration of ADC1 at 11 dB, `None` on a chip without one.
    fn calibration() -> Option<Calibration> {
        Calibration::from_efuse(
            rtc_calib_init_code(AdcCalibUnit::ADC1, Attenuation::_11dB),
            rtc_calib_cal_code(AdcCalibUnit::ADC1, Attenuation::_11dB),
            rtc_calib_cal_mv(AdcCalibUnit::ADC1, Attenuation::_11dB),
        )
    }

    /// Reads the battery at start and whenever [`ReadTimer`] says so. Ends at once on a board that
    /// gave no pin, a chip without the ADC calibration, or after a lend fault since the last
    /// power-on (no reading then).
    #[embassy_executor::task]
    pub async fn battery_task() {
        let Some(_pin) = PIN.lock(|c| c.borrow_mut().take()) else {
            return;
        };
        if lend_faulted() {
            warn!("battery: off until the next power-on (ADC1 was not given back cleanly)");
            return;
        }
        let Some(cal) = calibration() else {
            warn!("battery: no ADC calibration in eFuse; no battery reading");
            return;
        };
        info!("battery: ADC1 init code {}", cal.init_code);
        let mut raw = [0u16; SAMPLES];
        // The charge last logged at INFO (`None`: no battery, or nothing logged yet).
        let mut shown: Option<Option<u8>> = None;
        let mut timer = ReadTimer::default();
        let mut tracker = PowerTracker::default();
        let mut publisher = Publisher::default();
        // When a missed reading was last logged as a warning.
        let mut warned: Option<u64> = None;
        loop {
            let now = Instant::now().as_millis();
            if timer.due(now, crate::tdeck::screen_on()) {
                match read_channel(CHANNEL, cal.init_code, &mut raw) {
                    Ok(us) => {
                        let avg = average(&raw).unwrap_or(0);
                        let mv = cell_mv(&cal, avg);
                        let p = tracker.update(mv, now);
                        let what = publisher.offer(p, now);
                        if what != Publish::Keep {
                            MV.store(mv.unwrap_or(0), Ordering::Relaxed);
                            let at = POWERS.iter().position(|&q| q == p).unwrap_or(0);
                            POWER.store(u8::try_from(at).unwrap_or(0), Ordering::Relaxed);
                        }
                        if what == Publish::Changed {
                            // The mesh task hands the status to the UI; idle, it may sleep 10 s.
                            em_app::MESH.raise(MeshEvent::TIMER);
                        }
                        let (lo, hi) = raw
                            .iter()
                            .fold((u16::MAX, 0), |(lo, hi), &r| (lo.min(r), hi.max(r)));
                        // INFO only when the published charge moved by a percent or more (or the
                        // battery came or went); every reading at DEBUG.
                        let pct = mv.map(percent);
                        let level = if what != Publish::Keep && log_change(&mut shown, pct) {
                            log::Level::Info
                        } else {
                            log::Level::Debug
                        };
                        match (mv, pct) {
                            (Some(mv), Some(pct)) => log::log!(
                                level,
                                "battery: {mv} mV ({pct} %), raw {avg} ({lo}..{hi}), ADC1 lent {us} us"
                            ),
                            _ => log::log!(
                                level,
                                "battery: none (raw {avg}, {lo}..{hi}), ADC1 lent {us} us"
                            ),
                        }
                    }
                    // At most one warning per PUBLISH_MS, however often it reads.
                    Err(e) if elapsed(warned, now, PUBLISH_MS) => {
                        warned = Some(now);
                        warn!("battery: no reading: {e:?}");
                    }
                    Err(_) => {}
                }
            }
            Timer::after_millis(TICK_MS).await;
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    /// A typical eFuse reference point at 11 dB: 850 mV reads 1000.
    fn cal() -> Calibration {
        Calibration::from_efuse(Some(1900), Some(1000), 850).expect("valid")
    }

    #[test]
    fn only_a_changed_charge_is_logged_at_info() {
        let mut shown = None;
        assert!(log_change(&mut shown, Some(87)), "the first reading");
        for _ in 0..10 {
            assert!(!log_change(&mut shown, Some(87)), "the same charge again");
        }
        assert!(log_change(&mut shown, Some(86)), "a percent less");
        assert!(log_change(&mut shown, Some(87)), "and back");
        assert!(log_change(&mut shown, None), "the battery went");
        assert!(!log_change(&mut shown, None));
        assert!(log_change(&mut shown, Some(0)), "it came back, empty");
        assert!(log_change(&mut shown, Some(100)));
        let mut first_none = None;
        assert!(
            log_change(&mut first_none, None),
            "no battery at start is logged once"
        );
        assert!(!log_change(&mut first_none, None));
    }

    #[test]
    fn average_rounds_and_handles_empty() {
        assert_eq!(average(&[]), None);
        assert_eq!(average(&[7]), Some(7));
        assert_eq!(average(&[1, 2]), Some(2));
        assert_eq!(average(&[1, 1, 2]), Some(1));
        assert_eq!(average(&[0xFFF; SAMPLES]), Some(0xFFF));
        assert_eq!(average(&[u16::MAX; 64]), Some(u16::MAX));
    }

    /// The smallest raw reading whose cell voltage is at least `mv`.
    fn raw_for(c: &Calibration, mv: u16) -> u16 {
        (0..=0xFFFu16)
            .find(|&r| c.pad_mv(r) * DIVIDER >= mv)
            .expect("in range")
    }

    #[test]
    fn full_cell_reads_about_4200_mv_and_100_percent() {
        let c = cal();
        let mv = cell_mv(&c, raw_for(&c, 4200)).expect("a battery");
        // One raw step is about 0.85 mV at the pad, 1.7 mV at the cell.
        assert!((4200..=4204).contains(&mv), "{mv}");
        assert_eq!(percent(mv), 100);
    }

    #[test]
    fn reads_gpio4_often_enough() {
        assert_eq!(CHANNEL, 3);
        // USB comes and goes on the screen within about 2 s; the screen off keeps the slow rate.
        assert_eq!(PERIOD_ON_MS, 2_000);
        assert_eq!(PERIOD_OFF_MS, 30_000);
        assert_eq!(TICK_MS, 1_000);
    }

    #[test]
    fn the_divider_doubles_the_pad_voltage() {
        let c = cal();
        for raw in [1500u16, 2000, 2400, 3000] {
            assert_eq!(cell_mv(&c, raw), Some(c.pad_mv(raw) * DIVIDER));
        }
    }

    #[test]
    fn mid_and_empty_cells() {
        let c = cal();
        // About 3.72 V (50 % on the generic curve) at the pad's 1.86 V.
        let raw = raw_for(&c, 3720);
        let mv = cell_mv(&c, raw).expect("a battery");
        assert!((3715..=3730).contains(&mv), "{mv}");
        assert!((49..=51).contains(&percent(mv)), "{}", percent(mv));
        // At or below 3.1 V the curve says empty.
        assert_eq!(percent(3100), 0);
        assert_eq!(percent(3000), 0);
    }

    #[test]
    fn no_battery_is_none() {
        let c = cal();
        assert_eq!(cell_mv(&c, 0), None);
        assert_eq!(cell_mv(&c, 100), None);
        let edge = raw_for(&c, MIN_CELL_MV);
        assert!(cell_mv(&c, edge).is_some());
        assert_eq!(cell_mv(&c, edge - 1), None);
    }

    #[test]
    fn full_scale_does_not_overflow() {
        let c = cal();
        let mv = cell_mv(&c, 0xFFF).expect("a reading");
        assert!(mv > 6000, "{mv}");
        assert_eq!(percent(mv), 100);
    }

    #[test]
    fn a_reading_is_due_at_start_and_then_by_the_screen() {
        for on in [true, false] {
            let period = if on { PERIOD_ON_MS } else { PERIOD_OFF_MS };
            let mut t = ReadTimer::default();
            assert!(t.due(7, on), "at start");
            assert!(!t.due(7, on));
            assert!(!t.due(7 + period - 1, on));
            assert!(t.due(7 + period, on));
            // The period runs from the last reading, not from a grid.
            assert!(!t.due(7 + 2 * period - 1, on));
            assert!(t.due(7 + 2 * period + 500, on));
            assert!(!t.due(7 + 3 * period + 499, on));
        }
    }

    #[test]
    fn the_screen_coming_on_reads_at_the_next_look() {
        let mut t = ReadTimer::default();
        assert!(t.due(0, false));
        assert!(!t.due(1_000, false));
        assert!(t.due(2_000, true), "came on");
        assert!(!t.due(3_000, true), "once");
        assert!(t.due(4_000, true));
        // Going off reads nothing extra, and the slow period counts from the last reading.
        assert!(!t.due(5_000, false));
        assert!(!t.due(33_999, false));
        assert!(t.due(34_000, false));
        // Straight after a reading too.
        assert!(t.due(34_001, true));
    }

    #[test]
    fn a_reading_is_published_on_a_change_or_after_the_hold() {
        let mut p = Publisher::default();
        assert_eq!(p.offer(Power::Cell, 100), Publish::Changed, "the first");
        assert_eq!(p.offer(Power::Cell, 2_100), Publish::Keep);
        assert_eq!(p.offer(Power::Cell, 100 + PUBLISH_MS - 1), Publish::Keep);
        assert_eq!(p.offer(Power::Cell, 100 + PUBLISH_MS), Publish::Refresh);
        // The hold runs from the last published one.
        let t = 100 + PUBLISH_MS;
        assert_eq!(p.offer(Power::Cell, t + PUBLISH_MS - 1), Publish::Keep);
        // Any change at once, also to and from no battery, and the hold restarts there.
        let mut t = t + PUBLISH_MS - 1;
        for power in [Power::External, Power::Settling, Power::None, Power::Cell] {
            t += 1;
            assert_eq!(p.offer(power, t), Publish::Changed, "{power:?}");
            assert_eq!(p.offer(power, t), Publish::Keep, "{power:?}");
        }
        assert_eq!(p.offer(Power::Cell, t + PUBLISH_MS - 1), Publish::Keep);
        assert_eq!(p.offer(Power::Cell, t + PUBLISH_MS), Publish::Refresh);
    }

    /// Runs the task's decisions on its ticks from `start` to `end` with the screen on; `volts`
    /// is the divider's reading at a time. Returns the published readings.
    fn run(start: u64, end: u64, volts: impl Fn(u64) -> u16) -> Vec<(u64, Power, u16)> {
        let mut timer = ReadTimer::default();
        let mut tracker = PowerTracker::default();
        let mut publisher = Publisher::default();
        let mut out = Vec::new();
        let mut now = start;
        while now < end {
            if timer.due(now, true) {
                let mv = volts(now);
                let p = tracker.update(Some(mv), now);
                if publisher.offer(p, now) != Publish::Keep {
                    out.push((now, p, mv));
                }
            }
            now += TICK_MS;
        }
        out
    }

    #[test]
    fn a_plug_and_an_unplug_show_within_a_period_whenever_they_happen() {
        const PLUG: u64 = 40_000;
        const UNPLUG: u64 = 70_000;
        for start in 0..PERIOD_ON_MS {
            let shown = run(start, 90_000, |t| {
                if (PLUG..UNPLUG).contains(&t) {
                    4_480
                } else {
                    4_000
                }
            });
            let first = |p: Power, from: u64| {
                shown
                    .iter()
                    .find(|&&(t, q, _)| t >= from && q == p)
                    .map(|&(t, ..)| t)
                    .expect("shown")
            };
            let usb = first(Power::External, PLUG);
            let gone = first(Power::Settling, UNPLUG);
            assert!(usb - PLUG < PERIOD_ON_MS, "start {start}: plug {usb}");
            assert!(gone - UNPLUG < PERIOD_ON_MS, "start {start}: unplug {gone}");
            assert_eq!(first(Power::Cell, gone), gone + SETTLE_MS, "start {start}");
        }
    }

    #[test]
    fn a_jittering_cell_is_published_every_30_s_only() {
        // Readings that differ every time.
        let shown = run(0, 120_000, |t| 3_900 + (t / 1_000 % 7) as u16);
        let times: Vec<u64> = shown.iter().map(|&(t, ..)| t).collect();
        assert_eq!(times, [0, 30_000, 60_000, 90_000]);
    }

    #[test]
    fn usb_reads_as_external_power_then_settles() {
        let mut t = PowerTracker::default();
        assert_eq!(t.update(Some(4_050), 0), Power::Cell, "on battery at boot");
        assert_eq!(
            t.update(Some(4_300), 2_000),
            Power::Cell,
            "the edge is still a cell"
        );
        assert_eq!(t.update(Some(4_301), 4_000), Power::External);
        assert_eq!(t.update(Some(4_480), 60_000), Power::External);
        // Unplugged: settles for SETTLE_MS from the first reading without it, then the cell.
        let from = 62_000;
        assert_eq!(t.update(Some(4_120), from), Power::Settling);
        assert_eq!(t.update(Some(4_110), from + 1), Power::Settling);
        assert_eq!(
            t.update(Some(4_100), from + SETTLE_MS - 1),
            Power::Settling,
            "however many readings"
        );
        assert_eq!(t.update(Some(4_095), from + SETTLE_MS), Power::Cell);
        assert_eq!(t.update(Some(4_090), from + SETTLE_MS + 1), Power::Cell);
    }

    #[test]
    fn settling_ends_at_the_first_reading_after_its_time() {
        // The screen went off: the next reading comes 30 s later.
        let mut t = PowerTracker::default();
        assert_eq!(t.update(Some(4_500), 0), Power::External);
        assert_eq!(t.update(Some(4_100), 30_000), Power::Settling);
        assert_eq!(t.update(Some(4_100), 60_000), Power::Cell);
    }

    #[test]
    fn external_power_has_hysteresis() {
        let mut t = PowerTracker::default();
        // Below the entry, above the exit: a cell stays a cell.
        assert_eq!(t.update(Some(EXTERNAL_EXIT_MV + 1), 0), Power::Cell);
        assert_eq!(t.update(Some(EXTERNAL_MV), 0), Power::Cell);
        // Once external, readings around the entry do not flip it.
        assert_eq!(t.update(Some(EXTERNAL_MV + 1), 0), Power::External);
        for mv in [EXTERNAL_MV, EXTERNAL_MV + 1, EXTERNAL_EXIT_MV + 1] {
            assert_eq!(t.update(Some(mv), 0), Power::External, "{mv}");
        }
        // No battery reading does not end it.
        assert_eq!(t.update(None, 0), Power::None);
        assert_eq!(t.update(Some(EXTERNAL_EXIT_MV + 1), 0), Power::External);
        // At the exit it ends, and the entry counts again, also while settling.
        assert_eq!(t.update(Some(EXTERNAL_EXIT_MV), 0), Power::Settling);
        assert_eq!(t.update(Some(EXTERNAL_MV), 1), Power::Settling);
        assert_eq!(t.update(Some(EXTERNAL_MV), SETTLE_MS), Power::Cell);
        // A full cell just off the charger, read 1 % high, ends it.
        assert_eq!(t.update(Some(4_500), 10_000), Power::External);
        assert_eq!(t.update(Some(4_242), 12_000), Power::Settling);
    }

    #[test]
    fn plugging_in_again_while_settling_restarts_the_time() {
        let mut t = PowerTracker::default();
        assert_eq!(t.update(Some(4_500), 0), Power::External);
        assert_eq!(t.update(Some(4_100), 2_000), Power::Settling);
        assert_eq!(t.update(Some(4_500), 4_000), Power::External);
        assert_eq!(t.update(Some(4_100), 6_000), Power::Settling);
        assert_eq!(
            t.update(Some(4_100), 2_000 + SETTLE_MS),
            Power::Settling,
            "not the first time's end"
        );
        assert_eq!(
            t.update(Some(4_100), 6_000 + SETTLE_MS - 1),
            Power::Settling
        );
        assert_eq!(t.update(Some(4_100), 6_000 + SETTLE_MS), Power::Cell);
    }

    #[test]
    fn a_missed_reading_neither_ends_nor_extends_the_settling() {
        // Missed while settling: the time runs on, and ends when it would have.
        let mut t = PowerTracker::default();
        assert_eq!(t.update(None, 0), Power::None);
        assert_eq!(t.update(Some(4_500), 1_000), Power::External);
        assert_eq!(t.update(Some(3_900), 2_000), Power::Settling);
        assert_eq!(t.update(None, 4_000), Power::None);
        assert_eq!(
            t.update(Some(3_900), 2_000 + SETTLE_MS - 1),
            Power::Settling
        );
        assert_eq!(t.update(Some(3_900), 2_000 + SETTLE_MS), Power::Cell);
        // Missed just as external power went away: settling starts at the first reading after.
        assert_eq!(t.update(Some(4_500), 20_000), Power::External);
        assert_eq!(t.update(None, 22_000), Power::None);
        assert_eq!(t.update(Some(3_900), 40_000), Power::Settling);
        // Missed when the settling was to end: the next reading is the cell.
        assert_eq!(t.update(None, 40_000 + SETTLE_MS), Power::None);
        assert_eq!(t.update(Some(3_900), 42_000 + SETTLE_MS), Power::Cell);
    }

    #[test]
    fn the_ui_shows_each_power() {
        assert_eq!(Power::None.source(), None);
        assert_eq!(Power::Cell.source(), Some(BatterySource::Cell));
        assert_eq!(Power::External.source(), Some(BatterySource::External));
        assert_eq!(Power::Settling.source(), Some(BatterySource::Settling));
    }

    #[test]
    fn external_power_threshold_is_above_any_cell() {
        // A full cell is 100 % well below the threshold; the USB readings seen are above it.
        assert_eq!(percent(4_190), 100);
        assert!(EXTERNAL_MV > 4_200);
        assert!(EXTERNAL_MV < 4_400);
    }
}
