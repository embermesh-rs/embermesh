//! The battery voltage of the boards with a divider on an ADC1 pad: the Heltec WiFi LoRa 32 V3, V4
//! and V4-R8 (GPIO1, ADC1 channel 0) and the LilyGo T-Beam 1W (GPIO4, channel 3)
//! ([`BoardSpec::battery`](crate::board::BoardSpec::battery)). The T-Deck has its own
//! (`tdeck::battery`).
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
use esp_hal::peripherals::{ADC1, GPIO1, GPIO4};
use log::{info, warn};

use super::adc1_oneshot::{Calibration, ReadError, efuse_calibration, lend_faulted, read_channel};
use crate::pure::battery_adc::{
    AdcCtrl, BatterySpec, PERIOD_SECS, SAMPLES, SETTLE_MS, cell_mv, ctrl_level_high, mean_raw10,
    probe_active_high,
};

/// The pins of a board's battery divider.
pub struct BatteryHw {
    /// GPIO1 (the Heltec boards) or GPIO4 (the T-Beam 1W), configured analog (no pull
    /// resistors, input buffer off); held so nothing else drives it.
    _gpio1: Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    /// See `_gpio1`.
    _gpio4: Option<AdcPin<GPIO4<'static>, ADC1<'static>>>,
    /// The ADC control line (GPIO37), on a board whose [`BatterySpec`] has one.
    ctrl: Option<AnyPin<'static>>,
}

impl BatteryHw {
    /// Takes GPIO1 and, if the board has the line, its ADC control pin. Touches no ADC register
    /// and drives nothing yet.
    pub fn new(pin: GPIO1<'static>, ctrl: Option<AnyPin<'static>>) -> Self {
        Self {
            _gpio1: Some(AdcConfig::<ADC1<'static>>::new().enable_pin(pin, Attenuation::_11dB)),
            _gpio4: None,
            ctrl,
        }
    }

    /// Takes GPIO4, a divider without a control line. Touches no ADC register and drives
    /// nothing.
    pub fn new_gpio4(pin: GPIO4<'static>) -> Self {
        Self {
            _gpio1: None,
            _gpio4: Some(AdcConfig::<ADC1<'static>>::new().enable_pin(pin, Attenuation::_11dB)),
            ctrl: None,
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

/// One reading.
struct Reading {
    /// The battery in mV, `None` without one.
    mv: Option<u16>,
    /// The mean of the samples in 10 bits, for the log.
    raw10: u16,
    /// The calibrated pad voltage in mV, only for comparison with MeshCore's scale.
    pad: u16,
    /// How long ADC1 was borrowed, in µs.
    lent_us: u32,
}

/// Reads a board's battery divider: once at boot for the low-battery mode ([`Reader::read_now`]),
/// then for [`battery_task`].
pub struct Reader {
    spec: BatterySpec,
    cal: Calibration,
    switch: Switch,
    /// Held so nothing else drives the pads, see [`BatteryHw`].
    _gpio1: Option<AdcPin<GPIO1<'static>, ADC1<'static>>>,
    _gpio4: Option<AdcPin<GPIO4<'static>, ADC1<'static>>>,
}

impl core::fmt::Debug for Reader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Reader")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl Reader {
    /// The reader of `hw`; `None` on a chip without the ADC calibration, or after a lend fault
    /// since the last power-on (no reading then).
    pub fn new(spec: BatterySpec, hw: BatteryHw) -> Option<Self> {
        let BatteryHw {
            _gpio1,
            _gpio4,
            ctrl,
        } = hw;
        if lend_faulted() {
            warn!("battery: off until the next power-on (ADC1 was not given back cleanly)");
            return None;
        }
        let Some(cal) = efuse_calibration() else {
            warn!("battery: no ADC calibration in eFuse; no battery reading");
            return None;
        };
        let switch = Switch::new(spec.ctrl, ctrl);
        info!(
            "battery: ADC1 init code {}, control line {:?}, active {}",
            cal.init_code,
            spec.ctrl,
            if switch.active_high { "high" } else { "low" }
        );
        Some(Self {
            spec,
            cal,
            switch,
            _gpio1,
            _gpio4,
        })
    }

    /// Switches the divider on, waits for it to settle and takes a reading.
    async fn read(&mut self) -> Result<Reading, ReadError> {
        self.switch.set(true);
        Timer::after(Duration::from_millis(SETTLE_MS)).await;
        self.sample()
    }

    /// With the divider on and settled: borrows ADC1 for the samples, switches the divider off and
    /// caches the result for [`mv`]. One copy for the task and the boot reading.
    #[inline(never)]
    fn sample(&mut self) -> Result<Reading, ReadError> {
        let mut raw = [0u16; SAMPLES];
        let result = read_channel(self.spec.channel, self.cal.init_code, &mut raw);
        self.switch.set(false);
        // A failed reading is no reading: the last one, kept, would count again as a new one.
        let lent_us = result.inspect_err(|_| MV.store(0, Ordering::Relaxed))?;
        let mv = cell_mv(&self.spec, &raw);
        MV.store(mv.unwrap_or(0), Ordering::Relaxed);
        let sum: u32 = raw.iter().map(|&r| u32::from(r)).sum();
        Ok(Reading {
            mv,
            raw10: mean_raw10(&raw).unwrap_or(0),
            pad: self
                .cal
                .pad_mv(u16::try_from(sum / SAMPLES as u32).unwrap_or(u16::MAX)),
            lent_us,
        })
    }

    /// One reading at boot, in mV; `None` without a battery or when the reading failed. Blocks for
    /// [`SETTLE_MS`]: only for the boot, before the radio executor starts.
    #[cfg(feature = "low-battery")]
    pub fn read_now(&mut self) -> Option<u16> {
        self.switch.set(true);
        embassy_time::block_for(Duration::from_millis(SETTLE_MS));
        match self.sample() {
            Ok(r) => r.mv,
            Err(e) => {
                warn!("battery: no reading: {e:?}");
                None
            }
        }
    }
}

/// Reads the battery at start and every [`PERIOD_SECS`] s.
#[embassy_executor::task]
pub async fn battery_task(mut reader: Reader) {
    // The value last logged at INFO (`None`: no battery, or nothing logged yet).
    let mut shown: Option<Option<u16>> = None;
    loop {
        match reader.read().await {
            Ok(Reading {
                mv,
                raw10,
                pad,
                lent_us: us,
            }) => {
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
