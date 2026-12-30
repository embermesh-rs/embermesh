//! The AXP2101 power chip of the LilyGo T-Beam Supreme (feature `axp2101`), which feeds the LoRa
//! radio: set up at boot ([`init`]), asked for the battery voltage every [`PERIOD_SECS`] s
//! ([`battery_task`]), and told to switch the radio's rail off before deep sleep
//! ([`radio_rail_off`]). What is written to it is in `pure::axp2101`, the bus in `pure::soft_i2c`.
//!
//! The bus is bit-banged on two open-drain pins at up to 100 kHz. A transaction blocks for under
//! half a millisecond and never awaits in the middle, so there is none open when the chip goes
//! into light sleep (its idle hook runs only when no task does), and between transactions both
//! lines are released and nothing holds a wake lock. The radio's interrupts may stretch a bit,
//! which I2C allows.
//!
//! The boot, the battery task and the power-off all run on the thread executor (or before it), so
//! one never interrupts another. The bus sits in [`PMU`], and each user takes it out for its
//! transactions: nobody can use it at the same time, and no lock is held while the bus runs.

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU16, Ordering};

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Timer};
use esp_hal::delay::Delay;
use esp_hal::gpio::{AnyPin, DriveMode, Flex, InputConfig, OutputConfig, Pull};
use log::{info, warn};

use crate::pure::axp2101::{self, InitError};
use crate::pure::battery_adc::PERIOD_SECS;
use crate::pure::soft_i2c::{I2cError, Lines, SoftI2c};

/// Half a bit time, microseconds (at most 100 kHz).
const HALF_BIT_US: u32 = 5;
/// The pause before the set-up is tried again, milliseconds.
const RETRY_PAUSE_MS: u32 = 5;

/// The PMU's SDA and SCL as open-drain pins with their input buffers on.
struct Pins {
    sda: Flex<'static>,
    scl: Flex<'static>,
    delay: Delay,
}

impl Pins {
    /// Takes the two pins, released. The chip's pull-ups come on top of the board's, as with the
    /// Arduino driver of the reference firmwares.
    fn new(sda: AnyPin<'static>, scl: AnyPin<'static>) -> Self {
        let open_drain = |pin| {
            let mut pin = Flex::new(pin);
            // High first, so the pad never pulls the line low on the way.
            pin.set_high();
            pin.apply_output_config(
                &OutputConfig::default()
                    .with_drive_mode(DriveMode::OpenDrain)
                    .with_pull(Pull::Up),
            );
            pin.apply_input_config(&InputConfig::default().with_pull(Pull::Up));
            pin.set_input_enable(true);
            pin.set_output_enable(true);
            pin
        };
        Self {
            sda: open_drain(sda),
            scl: open_drain(scl),
            delay: Delay::new(),
        }
    }
}

impl Lines for Pins {
    fn set_sda(&mut self, released: bool) {
        self.sda.set_level(released.into());
    }

    fn set_scl(&mut self, released: bool) {
        self.scl.set_level(released.into());
    }

    fn sda(&mut self) -> bool {
        self.sda.is_high()
    }

    fn scl(&mut self) -> bool {
        self.scl.is_high()
    }

    fn half_bit(&mut self) {
        self.delay.delay_micros(HALF_BIT_US);
    }
}

/// The PMU's bus.
type Bus = SoftI2c<Pins>;

/// The bus, once [`init`] has found an AXP2101, set up or not ([`InitError::keeps_bus`]); `None`
/// before that, without that chip (which is then left alone for the whole run), and while a user
/// has it.
static PMU: Mutex<CriticalSectionRawMutex, RefCell<Option<Bus>>> = Mutex::new(RefCell::new(None));

/// What [`init`] found, for [`log_boot`].
static RESULT: Mutex<CriticalSectionRawMutex, Cell<Option<Result<(), InitError>>>> =
    Mutex::new(Cell::new(None));

/// The last battery voltage in mV; 0 before the first reading or without a battery.
static MV: AtomicU16 = AtomicU16::new(0);

/// Sets the PMU up ([`axp2101::init_with_retry`]): the radio's rail on, the unused ones off,
/// the charger. For the board module's `take`, before the logger is up. A chip that is not an
/// AXP2101 is never written to; when every attempt fails, the boot goes on and the radio fails
/// its probe like any missing one. If the plan was begun, the bus is kept: [`battery_task`] tries
/// the set-up again and [`radio_rail_off`] works. The KISS modem has no battery task, so there a
/// half done set-up stays until the next boot. The caller waits for the rail to settle.
pub fn init(sda: AnyPin<'static>, scl: AnyPin<'static>) {
    let mut bus = SoftI2c::new(Pins::new(sda, scl), axp2101::ADDR);
    let delay = Delay::new();
    let result = axp2101::init_with_retry(&mut bus, || delay.delay_millis(RETRY_PAUSE_MS));
    if result.map_or_else(InitError::keeps_bus, |()| true) {
        PMU.lock(|p| p.replace(Some(bus)));
    }
    RESULT.lock(|r| r.set(Some(result)));
}

/// Logs what [`init`] found.
pub fn log_boot() {
    match RESULT.lock(Cell::get) {
        Some(Ok(())) => info!("pmu: AXP2101 set up, radio rail on"),
        Some(Err(e)) => warn!("pmu: AXP2101 not set up, the radio may have no power: {e}"),
        None => {}
    }
}

/// Whether [`init`] found the PMU and kept its bus, set up or not.
pub fn found() -> bool {
    PMU.lock(|p| p.borrow().is_some())
}

/// Whether [`init`] set the PMU up.
fn set_up_at_boot() -> bool {
    matches!(RESULT.lock(Cell::get), Some(Ok(())))
}

/// Runs `f` on the bus, or returns `None` when there is no PMU (or another user has the
/// bus, which the module's rule excludes).
fn with_bus<T>(f: impl FnOnce(&mut Bus) -> T) -> Option<T> {
    let mut bus = PMU.lock(RefCell::take)?;
    let out = f(&mut bus);
    PMU.lock(|p| p.replace(Some(bus)));
    Some(out)
}

/// Switches the radio's rail off, for the power-off: with the radio asleep, its lines held
/// low, and deep sleep next. Works in a critical section (the bus and its waits need no
/// interrupt), tries twice and then gives up: the radio then sleeps with its rail on. The next
/// boot's [`init`] switches the rail on again.
pub fn radio_rail_off() {
    // Nothing is left to report an error to: the log is no longer read.
    let _ = with_bus(axp2101::radio_off);
}

/// The last battery reading in mV, `None` before the first one or without a battery.
pub fn battery_mv() -> Option<u16> {
    match MV.load(Ordering::Relaxed) {
        0 => None,
        mv => Some(mv),
    }
}

/// Reads the battery voltage, once more after a bus error.
fn read_battery() -> Option<Result<Option<u16>, I2cError>> {
    with_bus(|bus| axp2101::battery_mv(bus).or_else(|_| axp2101::battery_mv(bus)))
}

/// One reading at boot, in mV, for the low-battery mode; `None` without a battery or a PMU, when
/// the PMU was not set up (its measurement may be off), or after bus errors.
pub fn read_now() -> Option<u16> {
    if !set_up_at_boot() {
        return None;
    }
    let mv = read_battery()?.ok()??;
    MV.store(mv, Ordering::Relaxed);
    Some(mv)
}

/// Reads the battery at start and every [`PERIOD_SECS`] s. Without a battery, or when the PMU
/// does not answer, there is no reading. After a set-up that failed at boot, the whole plan is
/// applied again before each reading until it succeeds once; there is no reading before that.
#[embassy_executor::task]
pub async fn battery_task() {
    // The value last logged at INFO (`None`: nothing logged yet) and whether the last read failed.
    let mut shown: Option<Option<u16>> = None;
    let mut failing = false;
    let mut set_up = set_up_at_boot();
    loop {
        // A failure is not logged again: `log_boot` has reported the failed set-up.
        match with_bus(|bus| axp2101::finish_init(bus, &mut set_up)) {
            Some(true) => info!("pmu: AXP2101 set up on a later try"),
            Some(false) => {}
            None => return,
        }
        if !set_up {
            Timer::after(Duration::from_secs(PERIOD_SECS)).await;
            continue;
        }
        match read_battery() {
            Some(Ok(mv)) => {
                failing = false;
                MV.store(mv.unwrap_or(0), Ordering::Relaxed);
                // INFO when the reading moved by 50 mV or more since the last one logged at INFO,
                // or the battery came or went (as `chip::battery`).
                let moved = match (shown, mv) {
                    (Some(Some(a)), Some(b)) => a.abs_diff(b) >= 50,
                    (Some(a), b) => a != b,
                    (None, _) => true,
                };
                if moved {
                    shown = Some(mv);
                    match mv {
                        Some(mv) => info!("battery: {mv} mV"),
                        None => info!("battery: none"),
                    }
                }
            }
            Some(Err(e)) => {
                MV.store(0, Ordering::Relaxed);
                if !failing {
                    failing = true;
                    warn!("battery: no answer from the PMU: {e:?}");
                }
            }
            None => return,
        }
        Timer::after(Duration::from_secs(PERIOD_SECS)).await;
    }
}
