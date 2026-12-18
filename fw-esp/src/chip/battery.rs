//! The battery voltage of the boards with a divider on GPIO1 (ADC1 channel 0): the Heltec WiFi
//! LoRa 32 V3, V4 and V4-R8 ([`BoardSpec::battery`](crate::board::BoardSpec::battery)). The
//! T-Deck has its own (`tdeck::battery`).
//!
//! ADC1 belongs to the entropy source for the whole run; each reading borrows it for well under
//! a millisecond through `chip::adc1_oneshot`, which saves, restores and checks the entropy
//! setup and tells `rng` how long ADC1 was away (see those modules). The task reads at start and
//! then every [`PERIOD_SECS`] s: it switches the divider on through GPIO37 (boards that have the
//! line), waits [`SETTLE_MS`], takes a settling conversion and [`SAMPLES`] conversions, and
//! switches the divider off. The conversion to millivolts is MeshCore's
//! (`pure::battery_adc`). The last value is cached for `Board::battery_mv`.
//!
//! GPIO37 is driven only on a board whose spec says it has the line: on the V4-R8 it is an
//! octal PSRAM pad and never touched. If a lend ever could not be put back (the node reset for
//! it), the reading stays off until the next power-on (`adc1_oneshot::lend_faulted`).

use core::sync::atomic::{AtomicU16, Ordering};

use embassy_time::{Duration, Timer};
use esp_hal::analog::adc::{AdcConfig, AdcPin, Attenuation};
use esp_hal::gpio::{AnyPin, Flex, InputConfig, Level, OutputConfig, Pull};
use esp_hal::peripherals::{ADC1, GPIO1};
use log::{info, warn};

use super::adc1_oneshot::{efuse_calibration, lend_faulted, read_channel};
use crate::pure::battery_adc::{
    AdcCtrl, BatterySpec, CHANNEL, PERIOD_SECS, SAMPLES, SETTLE_MS, cell_mv, ctrl_level_high,
    mean_raw10, probe_active_high,
};

/// The pins of a board's battery divider.
pub struct BatteryHw {
    /// GPIO1, configured analog (no pull resistors, input buffer off); kept here so nothing else
    /// drives it.
    pin: AdcPin<GPIO1<'static>, ADC1<'static>>,
    /// The ADC control line (GPIO37), on a board whose [`BatterySpec`] has one.
    ctrl: Option<AnyPin<'static>>,
}

impl BatteryHw {
    /// Takes GPIO1 and, if the board has the line, its ADC control pin. Touches no ADC register
    /// and drives nothing yet.
    pub fn new(pin: GPIO1<'static>, ctrl: Option<AnyPin<'static>>) -> Self {
        Self {
            pin: AdcConfig::<ADC1<'static>>::new().enable_pin(pin, Attenuation::_11dB),
            ctrl,
        }
    }
}

impl core::fmt::Debug for BatteryHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BatteryHw")
            .field("ctrl", &self.ctrl.is_some())
            .finish_non_exhaustive()
    }
}

/// The last cell voltage in mV; 0 before the first reading or without a battery.
static MV: AtomicU16 = AtomicU16::new(0);

/// The last battery reading in mV, `None` before the first one, without a battery, or on a board
/// without the divider.
pub fn mv() -> Option<u16> {
    match MV.load(Ordering::Relaxed) {
        0 => None,
        mv => Some(mv),
    }
}

/// The divider's switch: GPIO37 as an output, or nothing.
struct Switch {
    pin: Option<Flex<'static>>,
    active_high: bool,
}

impl Switch {
    /// Takes the control line, if any, and parks it at the inactive level. A [`AdcCtrl::Probe`]
    /// line is read once as a plain input first (MeshCore's V3 detection).
    fn new(ctrl: AdcCtrl, pin: Option<AnyPin<'static>>) -> Self {
        let (Some(pin), true) = (pin, ctrl != AdcCtrl::None) else {
            return Self {
                pin: None,
                active_high: true,
            };
        };
        let mut flex = Flex::new(pin);
        let active_high = match ctrl {
            AdcCtrl::Probe => {
                // No pull, as MeshCore's `pinMode(INPUT)`: esp-hal leaves the pad's pull
                // resistors as reset or the bootloader left them.
                flex.apply_input_config(&InputConfig::default().with_pull(Pull::None));
                flex.set_input_enable(true);
                let high = flex.is_high();
                flex.set_input_enable(false);
                probe_active_high(high)
            }
            _ => true,
        };
        flex.apply_output_config(&OutputConfig::default());
        let off = Level::from(ctrl_level_high(active_high, false));
        flex.set_level(off);
        flex.set_output_enable(true);
        Self {
            pin: Some(flex),
            active_high,
        }
    }

    /// Drives the line to the reading (`true`) or the idle level.
    fn set(&mut self, reading: bool) {
        if let Some(pin) = self.pin.as_mut() {
            pin.set_level(Level::from(ctrl_level_high(self.active_high, reading)));
        }
    }
}

/// Reads the battery at start and every [`PERIOD_SECS`] s. Ends at once on a chip without the
/// ADC calibration, or after a lend fault since the last power-on (no reading then).
#[embassy_executor::task]
pub async fn battery_task(spec: BatterySpec, hw: BatteryHw) {
    let BatteryHw { pin: _pin, ctrl } = hw;
    if lend_faulted() {
        warn!("battery: off until the next power-on (ADC1 was not given back cleanly)");
        return;
    }
    let Some(cal) = efuse_calibration() else {
        warn!("battery: no ADC calibration in eFuse; no battery reading");
        return;
    };
    let mut switch = Switch::new(spec.ctrl, ctrl);
    info!(
        "battery: ADC1 init code {}, control line {:?}, active {}",
        cal.init_code,
        spec.ctrl,
        if switch.active_high { "high" } else { "low" }
    );
    let mut raw = [0u16; SAMPLES];
    // The value last logged at INFO (`None`: no battery, or nothing logged yet).
    let mut shown: Option<Option<u16>> = None;
    loop {
        switch.set(true);
        Timer::after(Duration::from_millis(SETTLE_MS)).await;
        let result = read_channel(CHANNEL, cal.init_code, &mut raw);
        switch.set(false);
        match result {
            Ok(us) => {
                let mv = cell_mv(&spec, &raw);
                MV.store(mv.unwrap_or(0), Ordering::Relaxed);
                let raw10 = mean_raw10(&raw).unwrap_or(0);
                // The calibrated pad voltage, only for comparison with MeshCore's scale.
                let sum: u32 = raw.iter().map(|&r| u32::from(r)).sum();
                let pad = cal.pad_mv(u16::try_from(sum / SAMPLES as u32).unwrap_or(u16::MAX));
                // INFO when the reading moved by 50 mV or more since the last one logged at
                // INFO, or the battery came or went; every reading at DEBUG.
                let moved = match (shown, mv) {
                    (None, _) => true,
                    (Some(Some(a)), Some(b)) => a.abs_diff(b) >= 50,
                    (Some(a), b) => a != b,
                };
                if moved {
                    shown = Some(mv);
                }
                let level = if moved {
                    log::Level::Info
                } else {
                    log::Level::Debug
                };
                match mv {
                    Some(mv) => log::log!(
                        level,
                        "battery: {mv} mV (raw10 {raw10}, pad {pad} mV), ADC1 lent {us} us"
                    ),
                    None => log::log!(
                        level,
                        "battery: none (raw10 {raw10}, pad {pad} mV), ADC1 lent {us} us"
                    ),
                }
            }
            Err(e) => warn!("battery: no reading: {e:?}"),
        }
        Timer::after(Duration::from_secs(PERIOD_SECS)).await;
    }
}
