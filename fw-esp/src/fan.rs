//! The PA fan of the LilyGo T-Beam 1W: the task that reads the thermistor next to the PA and
//! drives the fan (GPIO41, high = on), the settings the mesh loop hands over, and the state that
//! `get fan` reports.
//!
//! The decision is [`crate::pure::fan::Fan`]'s. The task wakes once a second to read the
//! thermistor ([`POLL_MS`]), at every start and end of a transmission (`em_app::TX_STARTS` and
//! `TX_BOARD_CHANGED`, raised by the radio's interrupt executor; a transmission that started and
//! ended between two wakes is still counted), and when the settings change ([`note_prefs`], from
//! the mesh loop after every step). The reading borrows ADC2 from the entropy source
//! (`chip::adc2_oneshot`); until the first reading, without the eFuse calibration, or after a
//! lend fault, there is no reading and the fan runs (unless its mode is `off`). A reading whose
//! eight raw samples are identical, three readings in a row, counts as no reading too (a pad on
//! a test bus or a stuck converter). From 65 C the fan runs in every mode (the safety floor,
//! [`crate::pure::fan`]).
//!
//! The fan output keeps its level through light sleep (the digital pads stay powered, as the
//! other boards' RF switch and LED lines do), and the task's one-second timer wakes the chip to
//! read the thermistor. Deep sleep (`poweroff`) holds the fan off at the pad (the board's
//! `off_pins`).

use core::cell::Cell;
use core::sync::atomic::{AtomicU32, Ordering};

use em_app::{TX_BOARD_CHANGED, TX_LED, TX_STARTS};
use embassy_futures::select::select3;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embermesh::board::FanStatus;
use esp_hal::analog::adc::{AdcConfig, AdcPin, Attenuation};
use esp_hal::gpio::{Level, Output};
use esp_hal::peripherals::{ADC2, GPIO14};
use log::{info, warn};

use crate::chip::adc1_oneshot::lend_faulted;
use crate::chip::adc2_oneshot::{self, Calibration};
use crate::pure::fan::{Fan, FanConfig, NtcSpec, POLL_MS, StuckGuard, ntc_temp_dc};

/// ADC2 channel of GPIO14.
const NTC_CHANNEL: u8 = 3;
/// Conversions averaged per reading (MeshCore's eight).
const SAMPLES: usize = 8;

/// The fan's output and the thermistor's pad.
pub struct FanHw {
    /// GPIO41, created at the boot level (on: no reading yet).
    fan: Output<'static>,
    /// GPIO14, configured analog (no pull resistors, input buffer off); held so nothing else
    /// drives it.
    _ntc: AdcPin<GPIO14<'static>, ADC2<'static>>,
}

impl FanHw {
    /// Takes the fan's output and the thermistor's pad. Touches no ADC register.
    pub fn new(fan: Output<'static>, ntc: GPIO14<'static>) -> Self {
        Self {
            fan,
            _ntc: AdcConfig::<ADC2<'static>>::new().enable_pin(ntc, Attenuation::_11dB),
        }
    }
}

impl core::fmt::Debug for FanHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FanHw").finish_non_exhaustive()
    }
}

/// The settings, [`FanConfig::pack`]ed; auto with the default thresholds until the mesh loop
/// hands over the stored ones.
static CONFIG: AtomicU32 = AtomicU32::new(FanConfig::DEFAULT.pack());
/// The settings changed.
static CONFIG_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// What the task last decided, for `get fan`; `None` before its first pass.
static STATUS: Mutex<CriticalSectionRawMutex, Cell<Option<FanStatus>>> =
    Mutex::new(Cell::new(None));

/// Hands the stored settings (`NodePrefs::fan_mode`, `fan_lo`, `fan_hi`) to the task; wakes it
/// when they changed.
pub fn note_prefs(mode: u8, lo_c: u8, hi_c: u8) {
    let w = FanConfig::from_prefs(mode, lo_c, hi_c).pack();
    if CONFIG.swap(w, Ordering::Relaxed) != w {
        CONFIG_CHANGED.signal(());
    }
}

/// The fan's state for `get fan`: before the task's first pass, no reading and the fan on (its
/// boot level).
pub fn status() -> FanStatus {
    STATUS.lock(Cell::get).unwrap_or(FanStatus {
        temp_dc: None,
        on: true,
        cooldown_s: 0,
    })
}

/// One thermistor reading in tenths of °C, `None` for no plausible one, or for an input that
/// reads one code every time ([`StuckGuard`]).
fn read(spec: &NtcSpec, cal: Option<&Calibration>, stuck: &mut StuckGuard) -> Option<i16> {
    let cal = cal?;
    let mut raw = [0u16; SAMPLES];
    match adc2_oneshot::read_channel(NTC_CHANNEL, cal.init_code, &mut raw) {
        Ok(_) if !stuck.accept(&raw) => None,
        Ok(_) => adc2_oneshot::reading_mv(cal, &raw).and_then(|mv| ntc_temp_dc(spec, mv)),
        Err(_) => None,
    }
}

/// Runs the fan for the whole run; see the module notes.
#[embassy_executor::task]
pub async fn fan_task(spec: NtcSpec, hw: FanHw) {
    let FanHw { mut fan, _ntc } = hw;
    let cal = if lend_faulted() {
        warn!(
            "fan: no PA temperature until the next power-on (the SAR ADC was not given back cleanly); the fan runs in auto"
        );
        None
    } else {
        let c = adc2_oneshot::efuse_calibration();
        if c.is_none() {
            warn!("fan: no ADC2 calibration in eFuse; no PA temperature, the fan runs in auto");
        }
        c
    };
    let mut state = Fan::new();
    let mut stuck = StuckGuard::new();
    let mut seen_tx = TX_STARTS.load(Ordering::Acquire);
    let mut next_poll = Instant::now();
    let mut shown: Option<(bool, bool)> = None;
    loop {
        let now = Instant::now();
        let ms = now.as_millis();
        let cfg = FanConfig::unpack(CONFIG.load(Ordering::Relaxed));
        // A transmission that started since the last pass, and its end if it is over already.
        // The count first, then the level (the radio stores the level before it counts): a new
        // count comes with a level that is already visible, or with one that is over again.
        let starts = TX_STARTS.load(Ordering::Acquire);
        let started = starts != seen_tx;
        seen_tx = starts;
        let on_air = TX_LED.load(Ordering::Acquire);
        let mut on = state.tx_pass(&cfg, started, on_air, ms);
        if now >= next_poll {
            next_poll = now + Duration::from_millis(POLL_MS);
            on = state.reading(&cfg, read(&spec, cal.as_ref(), &mut stuck), ms);
        }
        fan.set_level(if on { Level::High } else { Level::Low });
        let temp_dc = state.temp_dc();
        STATUS.lock(|c| {
            c.set(Some(FanStatus {
                temp_dc,
                on,
                cooldown_s: state.cooldown_s(ms),
            }))
        });
        let now_shown = (on, temp_dc.is_some());
        if shown != Some(now_shown) {
            shown = Some(now_shown);
            match temp_dc {
                Some(t) => info!(
                    "fan: {} ({}{}.{} C)",
                    if on { "on" } else { "off" },
                    if t < 0 { "-" } else { "" },
                    t.unsigned_abs() / 10,
                    t.unsigned_abs() % 10
                ),
                None => warn!(
                    "fan: {}, no plausible PA temperature",
                    if on { "on" } else { "off" }
                ),
            }
        }
        select3(
            Timer::at(next_poll),
            TX_BOARD_CHANGED.wait(),
            CONFIG_CHANGED.wait(),
        )
        .await;
    }
}
