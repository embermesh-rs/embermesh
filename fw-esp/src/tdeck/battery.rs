//! The T-Deck's battery voltage: GPIO4 (ADC1 channel 3) behind a 100k/100k divider, so the pad
//! sees half the cell voltage (a full 4.2 V cell reads 2.1 V, inside the 11 dB range).
//!
//! ADC1 belongs to the entropy source for the whole run; each reading borrows it for well under a
//! millisecond through `chip::adc1_oneshot` (which saves, restores and checks the entropy setup).
//! The task reads at start and then every [`PERIOD_SECS`] s: a discarded settling conversion and
//! [`SAMPLES`] conversions, averaged, calibrated with the eFuse curve fitting and doubled. The
//! last reading is cached for the companion protocol (`Board::battery_mv`) and the on-device UI
//! (percentage from the generic LiPo curve, as other boards without their own curve). The T-Deck
//! has no charge-status line, so whether it charges is unknown. If a lend ever could not be put
//! back (the node reset for it), the reading stays off until the next power-on
//! (`chip::adc1_oneshot::lend_faulted`).
//!
//! The conversion is plain code at the top of this file, so the host tests compile it.

use embermesh::ext::battery_curve::BATTERY_CURVE_DEFAULT;

use crate::chip::adc1_oneshot::Calibration;

/// ADC1 channel of GPIO4.
pub(crate) const CHANNEL: u8 = 3;
/// The divider's ratio: the cell voltage over the pad voltage.
pub(crate) const DIVIDER: u16 = 2;
/// Conversions averaged per reading.
pub(crate) const SAMPLES: usize = 8;
/// Seconds between readings.
pub(crate) const PERIOD_SECS: u64 = 30;
/// A cell voltage below this is no battery (or a broken reading): reported as none.
pub(crate) const MIN_CELL_MV: u16 = 1000;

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

/// Whether a reading of `pct` (`None`: no battery) goes to the log at INFO: the first one, and
/// then only when the charge moved by a percent or more since the last one logged at INFO, or the
/// battery came or went. Updates `shown` when it does (the readings come every 30 s; most only
/// repeat the last at INFO).
pub(crate) fn log_change(shown: &mut Option<Option<u8>>, pct: Option<u8>) -> bool {
    if *shown == Some(pct) {
        return false;
    }
    *shown = Some(pct);
    true
}

#[cfg(target_os = "none")]
pub use hw::{battery_task, mv, provide_pin, reading};

#[cfg(target_os = "none")]
mod hw {
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicU16, Ordering};

    use embassy_sync::blocking_mutex::Mutex;
    use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
    use embassy_time::{Duration, Timer};
    use esp_hal::analog::adc::{AdcConfig, AdcPin, Attenuation};
    use esp_hal::efuse::{AdcCalibUnit, rtc_calib_cal_code, rtc_calib_cal_mv, rtc_calib_init_code};
    use esp_hal::peripherals::{ADC1, GPIO4};
    use log::{info, warn};

    use super::{CHANNEL, PERIOD_SECS, SAMPLES, average, cell_mv, log_change, percent};
    use crate::chip::adc1_oneshot::{Calibration, lend_faulted, read_channel};

    /// The battery pad, configured analog; kept here so nothing else drives it.
    type BatteryPin = AdcPin<GPIO4<'static>, ADC1<'static>>;

    /// The pad from the board module, until the task takes it.
    static PIN: Mutex<CriticalSectionRawMutex, RefCell<Option<BatteryPin>>> =
        Mutex::new(RefCell::new(None));

    /// The last cell voltage in mV; 0 before the first reading or without a battery.
    static MV: AtomicU16 = AtomicU16::new(0);

    /// Takes GPIO4 and makes it an analog input (no pull resistors, input buffer off). The board
    /// module calls it; touches no ADC register.
    pub fn provide_pin(pin: GPIO4<'static>) {
        let pin = AdcConfig::<ADC1<'static>>::new().enable_pin(pin, Attenuation::_11dB);
        PIN.lock(|c| *c.borrow_mut() = Some(pin));
    }

    /// The last battery reading in mV, `None` before the first one, without a battery, or on a
    /// board that gave no pin.
    pub fn mv() -> Option<u16> {
        match MV.load(Ordering::Relaxed) {
            0 => None,
            mv => Some(mv),
        }
    }

    /// The last reading for the UI.
    pub fn reading() -> Option<em_ui::model::Battery> {
        mv().map(|mv| em_ui::model::Battery {
            mv,
            percent: percent(mv),
            charging: None,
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

    /// Reads the battery at start and every [`PERIOD_SECS`] s. Ends at once on a board that gave
    /// no pin, a chip without the ADC calibration, or after a lend fault since the last power-on
    /// (no reading then).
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
        loop {
            match read_channel(CHANNEL, cal.init_code, &mut raw) {
                Ok(us) => {
                    let avg = average(&raw).unwrap_or(0);
                    let mv = cell_mv(&cal, avg);
                    MV.store(mv.unwrap_or(0), Ordering::Relaxed);
                    let (lo, hi) = raw
                        .iter()
                        .fold((u16::MAX, 0), |(lo, hi), &r| (lo.min(r), hi.max(r)));
                    // INFO only when the charge moved by a percent or more (or the battery came
                    // or went); every reading at DEBUG.
                    let pct = mv.map(percent);
                    let level = if log_change(&mut shown, pct) {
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
                Err(e) => warn!("battery: no reading: {e:?}"),
            }
            Timer::after(Duration::from_secs(PERIOD_SECS)).await;
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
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
            assert!(
                !log_change(&mut shown, Some(87)),
                "the same charge every 30 s"
            );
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
        assert!((30..=60).contains(&PERIOD_SECS));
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
}
