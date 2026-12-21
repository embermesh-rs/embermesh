//! The WisBlock environment sensors on the I2C bus (feature `env-sensors`): a RAK1901 (SHTC3) and a
//! RAK1906 (BME680), either, both or neither.
//!
//! [`env_task`] probes both sensors once at boot, then measures each sensor it found every
//! [`ENV_PERIOD`] and publishes the readings in [`ENV`]; the roles' synchronous
//! `Board::query_sensors` reads them through [`snapshot`] and never touches the bus. Slot 0 is the
//! SHTC3 and slot 1 the BME680, ZephCore's probe order (`embermesh::environment`). A failed
//! measurement keeps the slot's previous reading, which ages out of the telemetry after
//! `ENV_MAX_AGE_MS`.
//!
//! Every bus operation (one probe, one measurement) runs on a TWIM built for it and dropped right
//! after, under a time limit. Between measurements the TWIM is off. The `embassy-nrf` TWIM future
//! does not stop its transfer when it is dropped (its `Drop` only disables the peripheral), so
//! when the limit cuts an operation short, [`on_bus`] triggers `TASKS_STOP` itself and waits a
//! bounded time for `EVENTS_STOPPED` before the driver is dropped, then [`recover_bus`] clocks a
//! sensor that still holds SDA low out of its byte and ends with a STOP condition.
//!
//! nRF52840 erratum 89 (a static ~400 uA through a disabled TWIM while GPIOTE is in use) needs no
//! workaround here: nrfx's `nrf52_errata_89()` (`nrf52_erratas.h`, in `nrf-sdc-sys`) lists it for
//! the nRF52840 only on its engineering-sample variant (0x00), not on production silicon.
//!
//! The data read from the sensors is untrusted: `em-sensors` checks CRCs and chip IDs and its
//! decoding never panics.
//!
//! Peripherals: TWISPI0 (as TWIM0), on the pins the board names (RAK4631: SDA P0.13, SCL P0.14; Wio Tracker
//! L1, the Grove header: SDA P1.12, SCL P1.11).
//! SPIM2 is the radio's and SPIM3 the display's; nothing else uses instance 0.

use core::cell::Cell;
use core::fmt;

use em_sensors::bme680::Bme680;
use em_sensors::shtc3;
use embassy_nrf::Peri;
use embassy_nrf::gpio::{AnyPin, Flex, OutputDrive, Pull};
use embassy_nrf::peripherals::TWISPI0;
use embassy_nrf::twim::{self, Twim};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Delay, Duration, Instant, Timer, with_timeout};
use embermesh::environment::{EnvReading, EnvSlot, EnvSnapshot};
use log::{info, warn};

use super::irq::Irqs;

/// How often the sensors are measured.
pub const ENV_PERIOD: Duration = Duration::from_secs(60);

/// Limit for an SHTC3 probe or measurement (a measurement takes about 15 ms at 100 kHz).
const SHTC3_LIMIT: Duration = Duration::from_millis(50);
/// Limit for a BME680 probe (its soft reset alone waits 10 ms, then 43 bytes of calibration).
const BME680_PROBE_LIMIT: Duration = Duration::from_millis(100);
/// Limit for a BME680 measurement (oversampling plus the 150 ms heater, then up to five polls
/// 10 ms apart).
const BME680_MEASURE_LIMIT: Duration = Duration::from_millis(400);

/// The TWIM's RAM copy buffer for writes from flash: `em-sensors` writes at most 16 bytes at once.
const TX_BYTES: usize = 16;

/// How often (in CPU cycles: 100 us at 64 MHz), and how many times, a timed-out transfer is
/// checked for `EVENTS_STOPPED`.
const STOP_POLL_CYCLES: u32 = 6_400;
/// At most 1 ms in all: a STOP finishes within one byte time at 100 kHz unless a device holds
/// the clock low, and then no wait helps.
const STOP_POLLS: u32 = 10;

/// Half an I2C clock period at 100 kHz, in CPU cycles (5 us at 64 MHz).
const HALF_CLOCK_CYCLES: u32 = 320;

/// The SHTC3's slot.
const SLOT_SHTC3: usize = 0;
/// The BME680's slot.
const SLOT_BME680: usize = 1;

/// What a board gives the sensor task.
pub struct EnvI2cHw {
    /// TWISPI0, used as TWIM0.
    pub twim: Peri<'static, TWISPI0>,
    /// SDA.
    pub sda: Peri<'static, AnyPin>,
    /// SCL.
    pub scl: Peri<'static, AnyPin>,
}

impl fmt::Debug for EnvI2cHw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvI2cHw").finish_non_exhaustive()
    }
}

/// The last published readings.
static ENV: Mutex<CriticalSectionRawMutex, Cell<EnvSnapshot>> =
    Mutex::new(Cell::new([EnvSlot::EMPTY; 2]));

/// The sensors found and their last good readings (all slots empty until the task has probed).
pub fn snapshot() -> EnvSnapshot {
    ENV.lock(Cell::get)
}

/// Why a bus operation gave no result.
enum Fail {
    /// The operation ran past its limit.
    Timeout,
    /// The sensor driver's error.
    Sensor(em_sensors::Error<twim::Error>),
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fail::Timeout => f.write_str("timeout"),
            Fail::Sensor(e) => fmt::Display::fmt(e, f),
        }
    }
}

/// Runs `op` on a TWIM built for it (100 kHz, internal pull-ups), within `limit`, then drops the
/// TWIM (which disables it). On a timeout the transfer is stopped first and the bus recovered.
async fn on_bus<R>(
    hw: &mut EnvI2cHw,
    tx: &mut [u8; TX_BYTES],
    limit: Duration,
    op: impl AsyncFnOnce(&mut Twim<'_>, &mut Delay) -> Result<R, em_sensors::Error<twim::Error>>,
) -> Result<R, Fail> {
    let mut cfg = twim::Config::default();
    cfg.frequency = twim::Frequency::K100;
    cfg.sda_pullup = true;
    cfg.scl_pullup = true;
    let mut bus = Twim::new(
        hw.twim.reborrow(),
        Irqs,
        hw.sda.reborrow(),
        hw.scl.reborrow(),
        cfg,
        tx,
    );
    let r = with_timeout(limit, op(&mut bus, &mut Delay)).await;
    match r {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(Fail::Sensor(e)),
        Err(_) => {
            // The transfer may still be running: stop it while the driver (and so the buffers
            // the TWIM's DMA points at) is still alive, then free the bus.
            stop_transfer();
            drop(bus);
            if !recover_bus(hw) {
                warn!("env: SDA still held low after bus recovery");
            }
            Err(Fail::Timeout)
        }
    }
}

/// Triggers TWIM0's `TASKS_STOP` and waits up to 1 ms for `EVENTS_STOPPED`. The vendored driver
/// has no stop call, so this writes the registers through the PAC, as `power_stats` reads them.
/// Only called while this task's `Twim` owns TWIM0. A busy wait, not a timer: the cut-short
/// future's buffers were in this task's state, which an awaiting future here could reuse while
/// the DMA still writes.
fn stop_transfer() {
    let r = embassy_nrf::pac::TWIM0;
    // A STOPPED left over from an earlier transfer must not end the wait early.
    r.events_stopped().write_value(0);
    r.tasks_stop().write_value(1);
    for _ in 0..STOP_POLLS {
        if r.events_stopped().read() != 0 {
            r.events_stopped().write_value(0);
            return;
        }
        cortex_m::asm::delay(STOP_POLL_CYCLES);
    }
}

/// Frees a bus a device holds after a transfer was cut short (the I2C bus-clear procedure): SCL
/// and SDA as open-drain GPIOs with pull-ups, up to nine clock pulses until SDA reads high, then a
/// STOP condition. The pins are disconnected again afterwards. Returns whether SDA is released.
fn recover_bus(hw: &mut EnvI2cHw) -> bool {
    let half = || cortex_m::asm::delay(HALF_CLOCK_CYCLES);
    let mut scl = Flex::new(hw.scl.reborrow());
    let mut sda = Flex::new(hw.sda.reborrow());
    scl.set_high();
    sda.set_high();
    scl.set_as_input_output(Pull::Up, OutputDrive::Standard0Disconnect1);
    sda.set_as_input_output(Pull::Up, OutputDrive::Standard0Disconnect1);
    half();
    for _ in 0..9 {
        if sda.is_high() {
            break;
        }
        scl.set_low();
        half();
        scl.set_high();
        half();
    }
    // STOP: SDA rises while SCL is high.
    scl.set_low();
    half();
    sda.set_low();
    half();
    scl.set_high();
    half();
    sda.set_high();
    half();
    let released = sda.is_high();
    scl.set_as_disconnected();
    sda.set_as_disconnected();
    released
}

/// An SHTC3 measurement as a slot reading.
fn from_shtc3(r: shtc3::Shtc3Reading) -> EnvReading {
    EnvReading {
        temperature_c: Some(r.temperature_c),
        humidity_pct: Some(r.humidity_pct),
        ..EnvReading::default()
    }
}

/// A BME680 measurement as a slot reading (pressure in hPa).
fn from_bme680(r: em_sensors::bme680::Bme680Reading) -> EnvReading {
    EnvReading {
        temperature_c: Some(r.temperature_c),
        humidity_pct: Some(r.humidity_pct),
        pressure_hpa: Some(r.pressure_pa as f32 / 100.0),
        gas_ohm: r.gas_ohm,
    }
}

/// Logs a measurement's outcome when it differs from the previous one (`ok` holds that).
fn note(ok: &mut bool, name: &str, r: &Result<EnvReading, Fail>) {
    match r {
        Ok(_) if !*ok => {
            info!("env: {name} reading again");
            *ok = true;
        }
        Err(e) if *ok => {
            warn!("env: {name} read failed: {e}");
            *ok = false;
        }
        _ => {}
    }
}

/// Probes the sensors, then measures the ones found every [`ENV_PERIOD`]. Never returns; with no
/// sensor on the bus it leaves the TWIM off and waits forever.
#[embassy_executor::task]
pub async fn env_task(mut hw: EnvI2cHw) -> ! {
    let mut tx = [0u8; TX_BYTES];
    let mut snap: EnvSnapshot = [EnvSlot::EMPTY; 2];

    let shtc3_found = match on_bus(&mut hw, &mut tx, SHTC3_LIMIT, async |i2c, d| {
        shtc3::probe(i2c, d).await
    })
    .await
    {
        Ok(()) => true,
        Err(e) => {
            info!("env: no SHTC3 ({e})");
            false
        }
    };
    let bme680 = match on_bus(&mut hw, &mut tx, BME680_PROBE_LIMIT, async |i2c, d| {
        Bme680::probe(i2c, d).await
    })
    .await
    {
        Ok(dev) => Some(dev),
        Err(e) => {
            info!("env: no BME680 ({e})");
            None
        }
    };
    snap[SLOT_SHTC3].present = shtc3_found;
    snap[SLOT_BME680].present = bme680.is_some();
    ENV.lock(|c| c.set(snap));

    if !shtc3_found && bme680.is_none() {
        info!("env: no sensor on the I2C bus, sampling off");
        loop {
            core::future::pending::<()>().await;
        }
    }
    if shtc3_found {
        info!("env: SHTC3 found");
    }
    if let Some(dev) = &bme680 {
        info!("env: BME680 found at {:#04x}", dev.addr);
    }

    // The outcome of each sensor's last measurement, for logging changes only.
    let mut ok = [true; 2];
    loop {
        if shtc3_found {
            let r = on_bus(&mut hw, &mut tx, SHTC3_LIMIT, async |i2c, d| {
                shtc3::measure(i2c, d).await
            })
            .await
            .map(from_shtc3);
            note(&mut ok[SLOT_SHTC3], "SHTC3", &r);
            if let Ok(reading) = r {
                snap[SLOT_SHTC3].last = Some((reading, Instant::now().as_millis()));
            }
        }
        if let Some(dev) = &bme680 {
            let r = on_bus(&mut hw, &mut tx, BME680_MEASURE_LIMIT, async |i2c, d| {
                dev.measure(i2c, d).await
            })
            .await
            .map(from_bme680);
            note(&mut ok[SLOT_BME680], "BME680", &r);
            if let Ok(reading) = r {
                snap[SLOT_BME680].last = Some((reading, Instant::now().as_millis()));
            }
        }
        ENV.lock(|c| c.set(snap));
        Timer::after(ENV_PERIOD).await;
    }
}
