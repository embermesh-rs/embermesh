//! Hardware bring-up image, Seeed SenseCAP T1000-E (nRF52840, LR1110, AG3335 GNSS). Dev only,
//! never shipped. Flash it first on a new board: it reports over the USB CDC console, every
//! 5 s, whether the radio, battery, GPS and button work.
//!
//! **Nothing transmits.** The LR1110 is probed, initialised and configured on the lab channel
//! (913.8 MHz, 500 kHz, SF11, CR 4/5, sync word 0x12), and only listens (an instantaneous RSSI
//! and one CAD per round). `start_tx` is never called, and no role, mesh or radio service runs.
//! The GPS UART is receive only (the MCU's TX pin stays undriven). The watchdog is off.
//!
//! Each round prints:
//!
//! * the LR1110 probe: hardware byte, use case (type), firmware version as hex, with a WARNING
//!   if the firmware is older than 0x0303 (no MeshCore sync word) or the chip is in its
//!   bootloader;
//! * the GetErrors word after init (as init left it) and a fresh read;
//! * the configure result, the instantaneous RSSI and a CAD result;
//! * the battery in mV, read through the sensor rail (3V3_EN, P1.06) as the firmware does;
//! * the GPS: bytes, `$` lines, accepted GGA/RMC and bad checksums since boot, and the last GGA
//!   and RMC fix state (no position is printed);
//! * the button level (P0.06, active high; hold it to see it change).
//!
//! The green LED (P0.24) blinks as the firmware's heartbeat. Whatever the host sends on the
//! serial port is echoed back.
#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use em_app::MESH;
use em_app::link::UsbConsole;
use em_radio::lr1110::{Error, MIN_FW_SYNC_WORD};
use em_radio::{CadParams, LoRaChip, ModemConfig};
use embassy_executor::{Executor, Spawner};
use embassy_nrf::buffered_uarte::BufferedUarteRx;
use embassy_nrf::pac;
use embassy_nrf::pac::gpio::vals::{Dir, Input, Pull};
use embassy_nrf::uarte;
use embassy_time::Timer;
use embermesh::gps::nmea::{Nmea, Sentence};
use embermesh::link::Console as _;
use fw_nrf::board::BoardSpec;
use fw_nrf::boards::seeed_t1000e::SeeedT1000e;
use fw_nrf::chip::flash::{FlashBridge, LfsRegion};
use fw_nrf::chip::gps::GpsHw;
use fw_nrf::chip::hfxo::{self, User};
use fw_nrf::chip::irq::Irqs;
use fw_nrf::chip::radio::{BoardChip, build_chip, default_modem};
use fw_nrf::chip::saadc::BatterySampler;
use fw_nrf::chip::{mpsl, mpu_guard, soc};
use fw_nrf::{Early, RoleKind, Store, USB};
use log::{error, info, warn};
use static_cell::StaticCell;

/// Seconds between two reports.
const ROUND_S: u64 = 5;
/// The button: P0.06, active high with an external pull-down.
const BUTTON: (u8, u8) = (0, 6);

/// The driver's error on this board's SPI bus.
type ChipError = Error<embassy_nrf::spim::Error>;

/// The lab channel: 913.8 MHz, 500 kHz, SF11, CR 4/5, the MeshCore private sync word.
fn lab_modem(spec: &BoardSpec) -> ModemConfig {
    ModemConfig {
        freq_hz: 913_800_000,
        bw_hz: 500_000,
        sf: 11,
        cr: 5,
        sync_word: 0x12,
        preamble_len: em_radio::timing::preamble_len_for_sf(11),
        ..default_modem(spec)
    }
}

// --- GPS, shared with the report -------------------------------------------------------------

/// Bytes received from the module since boot.
static GPS_BYTES: AtomicU32 = AtomicU32::new(0);
/// Lines that began with `$`, whatever their type or checksum.
static GPS_LINES: AtomicU32 = AtomicU32::new(0);
/// GGA and RMC sentences with a good checksum that parsed.
static GPS_ACCEPTED: AtomicU32 = AtomicU32::new(0);
/// Lines with a bad or malformed checksum.
static GPS_BAD: AtomicU32 = AtomicU32::new(0);
/// The last GGA: 0 none yet, 1 no fix, 2 fix.
static GGA_FIX: AtomicU8 = AtomicU8::new(0);
/// Satellites in the last GGA.
static GGA_SATS: AtomicU8 = AtomicU8::new(0);
/// The last RMC: 0 none yet, 1 void, 2 valid.
static RMC_FIX: AtomicU8 = AtomicU8::new(0);

/// Powers the module (rail on, reset pulsed, RTC_INT wake pulse: ZephCore's order, as the
/// firmware's GPS task) and counts what it sends until the end of time. Receive only.
#[embassy_executor::task]
async fn gps_task(mut hw: GpsHw) -> ! {
    hw.rail.set_level((!hw.rail_active_low).into());
    Timer::after_millis(10).await;
    if let Some(r) = hw.reset.as_mut() {
        r.set_level((!hw.reset_active_low).into());
        Timer::after_millis(10).await;
        r.set_level(hw.reset_active_low.into());
    }
    if let Some(w) = hw.wake_pulse.as_mut() {
        w.set_high();
        Timer::after_millis(5).await;
        w.set_low();
    }
    // The module's baud rate is only good on the crystal clock.
    let _hfxo = hfxo::acquire(User::Gps).await;
    let mut ring = [0u8; 512];
    let mut cfg = uarte::Config::default(); // 8N1
    cfg.baudrate = hw.baud;
    let mut rx = BufferedUarteRx::new(
        hw.uarte.reborrow(),
        hw.timer.reborrow(),
        hw.ppi_a.reborrow(),
        hw.ppi_b.reborrow(),
        hw.ppi_group.reborrow(),
        Irqs,
        hw.rx.reborrow(),
        cfg,
        &mut ring,
    );
    let mut nmea = Nmea::new();
    let mut buf = [0u8; 128];
    loop {
        let n = match rx.read(&mut buf).await {
            Ok(n) => n,
            Err(_) => {
                Timer::after_millis(100).await;
                continue;
            }
        };
        let chunk = &buf[..n];
        GPS_BYTES.fetch_add(n as u32, Ordering::Relaxed);
        let lines = chunk.iter().filter(|&&b| b == b'$').count() as u32;
        GPS_LINES.fetch_add(lines, Ordering::Relaxed);
        nmea.push(chunk, |s| match s {
            Sentence::Gga(g) => {
                GGA_FIX.store(if g.fix { 2 } else { 1 }, Ordering::Relaxed);
                GGA_SATS.store(g.sats, Ordering::Relaxed);
            }
            Sentence::Rmc(r) => RMC_FIX.store(if r.valid { 2 } else { 1 }, Ordering::Relaxed),
        });
        GPS_ACCEPTED.store(nmea.accepted(), Ordering::Relaxed);
        GPS_BAD.store(nmea.bad_checksums(), Ordering::Relaxed);
    }
}

/// The GPS part of the report.
fn report_gps() {
    let bytes = GPS_BYTES.load(Ordering::Relaxed);
    let lines = GPS_LINES.load(Ordering::Relaxed);
    let ok = GPS_ACCEPTED.load(Ordering::Relaxed);
    let bad = GPS_BAD.load(Ordering::Relaxed);
    if bytes == 0 {
        error!("GPS: FAIL, no bytes from the AG3335 since boot (rail, reset or UART wiring)");
        return;
    }
    info!("GPS: {bytes} bytes, {lines} NMEA lines, {ok} GGA/RMC accepted, {bad} bad checksums");
    if lines > 0 && ok == 0 && bad > 0 {
        error!("GPS: bytes arrive but no checksum is good (baud rate or clock wrong?)");
    }
    let gga = match GGA_FIX.load(Ordering::Relaxed) {
        0 => "none yet",
        1 => "no fix",
        _ => "FIX",
    };
    let rmc = match RMC_FIX.load(Ordering::Relaxed) {
        0 => "none yet",
        1 => "void",
        _ => "valid",
    };
    info!(
        "GPS fix: GGA {gga} ({} satellites), RMC {rmc}",
        GGA_SATS.load(Ordering::Relaxed)
    );
}

// --- the button ------------------------------------------------------------------------------

/// Connects the button's input buffer, without a pull (the board has an external pull-down).
/// The pin is not in the board's parts, so the register is written directly, as `soc` does.
fn button_init() {
    let port = if BUTTON.0 == 0 { pac::P0 } else { pac::P1 };
    port.pin_cnf(usize::from(BUTTON.1)).write(|c| {
        c.set_dir(Dir::Input);
        c.set_input(Input::Connect);
        c.set_pull(Pull::Disabled);
    });
}

/// Whether the button reads high (pressed).
fn button_pressed() -> bool {
    !soc::pin_is_low(BUTTON.0, BUTTON.1)
}

// --- the radio -------------------------------------------------------------------------------

/// Echoes every byte the host sends on the console.
#[embassy_executor::task]
async fn echo_task() -> ! {
    let mut out = UsbConsole(&USB);
    let mut buf = [0u8; 64];
    loop {
        let n = USB.console_rx.read(&mut buf).await;
        out.write(&buf[..n]);
    }
}

/// A short, fixed text for a driver error, for the summary lines. Release builds print no
/// `Debug` output, so the variants that matter at bring-up are spelled out.
fn describe(e: &ChipError) -> &'static str {
    match e {
        Error::NotFound { .. } => "no LR1110 answered (check SPI wiring, power, NRESET)",
        Error::Bootloader { .. } => "the chip is in its BOOTLOADER, not the application firmware",
        Error::BusyTimeout => "BUSY stuck high",
        Error::Spi(_) => "SPI bus error",
        Error::Pin => "GPIO error",
        Error::InvalidConfig(_) => "configuration refused",
        Error::CadTimeout => "CAD_DONE never arrived (DIO9 wire or chip)",
        _ => "other driver error (see the line above)",
    }
}

/// Logs `e` with the data that matters at bring-up and returns its short text.
fn report_err(step: &str, e: &ChipError) -> &'static str {
    match e {
        Error::NotFound { stat1, version } => error!(
            "{step}: FAILED, no LR1110 (stat1 {stat1:#04x}, version bytes {:02x?})",
            version
        ),
        Error::Bootloader { version } => error!(
            "{step}: FAILED, bootloader (version bytes {:02x?}); the application firmware must be flashed",
            version
        ),
        Error::InvalidConfig(c) => error!("{step}: FAILED, configuration refused: {c:?}"),
        other => error!("{step}: FAILED: {}", describe(other)),
    }
    describe(e)
}

/// What the start-up checks found; printed again every round.
#[derive(Clone, Copy)]
struct RadioState {
    /// `None` until a probe succeeded.
    probe: Option<em_radio::lr1110::Lr1110Version>,
    /// Why the probe, init or configure failed, if one did.
    failure: Option<&'static str>,
    /// The error word init left.
    init_errors: Option<u16>,
    /// Configure succeeded: the chip can listen.
    configured: bool,
}

/// Probe, init and configure on the lab channel. Stops at the first failure. Never transmits.
async fn radio_checks(chip: &mut BoardChip, spec: &BoardSpec) -> RadioState {
    let mut st = RadioState {
        probe: None,
        failure: None,
        init_errors: None,
        configured: false,
    };
    match chip.probe().await {
        Ok(_) => st.probe = chip.version(),
        Err(e) => {
            st.failure = Some(report_err("LR1110 probe", &e));
            return st;
        }
    }
    let init = chip.init(&spec.lora).await;
    st.init_errors = Some(chip.last_errors());
    if let Err(e) = init {
        st.failure = Some(report_err("LR1110 init", &e));
        return st;
    }
    match chip.configure(&lab_modem(spec)).await {
        Ok(()) => st.configured = true,
        Err(e) => st.failure = Some(report_err("LR1110 configure", &e)),
    }
    st
}

/// The radio part of one report: the cached start-up results, then fresh listen-only reads.
async fn report_radio(chip: &mut BoardChip, st: &RadioState) {
    match st.probe {
        Some(v) => {
            info!(
                "LR1110 probe: OK, hw {:#04x}, use case/type {:#04x}, firmware {:#06x}",
                v.hw, v.use_case, v.fw
            );
            if v.fw < MIN_FW_SYNC_WORD {
                warn!(
                    "WARNING: LR1110 firmware {:#06x} is older than {MIN_FW_SYNC_WORD:#06x}: this node cannot use the MeshCore sync word",
                    v.fw
                );
            }
        }
        None => error!("LR1110 probe: FAILED"),
    }
    if let Some(why) = st.failure {
        error!("LR1110: {why}");
    }
    if let Some(w) = st.init_errors {
        if w == 0 {
            info!("LR1110 GetErrors after init: 0x0000 (clean)");
        } else {
            error!("LR1110 GetErrors after init: {w:#06x}");
        }
    }
    if st.probe.is_none() {
        return;
    }
    match chip.errors().await {
        Ok(0) => info!("LR1110 GetErrors now: 0x0000"),
        Ok(w) => error!("LR1110 GetErrors now: {w:#06x}"),
        Err(e) => {
            report_err("GetErrors", &e);
        }
    }
    if !st.configured {
        warn!("LR1110 configure: not done, RSSI and CAD skipped");
        return;
    }
    info!("LR1110 configure: OK (913.8 MHz, 500 kHz, SF11, CR5, receive side only)");

    // Receive, never transmit: a short continuous RX so the RSSI means something.
    match chip.start_rx_continuous().await {
        Ok(()) => {
            Timer::after_millis(50).await;
            match chip.rssi_inst().await {
                Ok(r) => info!("RSSI (instantaneous): {r} dBm"),
                Err(e) => {
                    report_err("RSSI", &e);
                }
            }
        }
        Err(e) => {
            report_err("start RX", &e);
        }
    }
    if let Err(e) = chip.standby().await {
        report_err("standby", &e);
    }
    // 0 asks the driver for its own thresholds for this SF and bandwidth.
    let cad = CadParams {
        det_peak: 0,
        det_min: 0,
        symbols: 4,
    };
    match chip.cad(&cad).await {
        Ok(busy) => info!("CAD: OK, activity detected: {busy}"),
        Err(e) => {
            report_err("CAD", &e);
        }
    }
    if let Err(e) = chip.standby().await {
        report_err("standby", &e);
    }
}

#[embassy_executor::task]
async fn bringup_task(spawner: Spawner, early: Early) -> ! {
    let Early {
        board, chip, reset, ..
    } = early;
    let spec = board.spec;
    info!("==== T1000-E bring-up on {} ====", spec.manufacturer);
    info!("Nothing here transmits. Expect a report every {ROUND_S} s.");
    info!(
        "reset: {}",
        soc::reset_text(reset.reason, reset.panic).as_str()
    );
    match reset.panic {
        None => info!("panic marker: none"),
        Some(m) => error!(
            "panic marker: {} x{} (an MPSL assert is the HIL no-go signal)",
            m.source.label(),
            m.consecutive
        ),
    }

    let m = match mpsl::init(chip.mpsl, spec.lfxo_ppm) {
        Ok(m) => m,
        Err(e) => {
            error!("MPSL init FAILED: {e:?}");
            loop {
                Timer::after_secs(5).await;
            }
        }
    };
    match mpsl::mpsl_task(m) {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the MPSL task: {e:?}"),
    }
    info!("MPSL up");

    // The USB console, as the repeater role starts it (also starts the HFXO task).
    fw_nrf::chip::wired::start(spawner, chip.wired, m, RoleKind::Repeater);
    match echo_task() {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the echo task: {e:?}"),
    }
    // The green LED's heartbeat.
    match fw_nrf::board::led_task(board.leds) {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the LED task: {e:?}"),
    }

    FlashBridge::install(m, chip.flash);
    let (store, report) = Store::open(LfsRegion::new(), None::<fw_nrf::chip::ExtStore>);
    info!("StoreReport: {report}");
    let _ = store;

    button_init();
    match board.gps {
        Some(hw) => match gps_task(hw) {
            Ok(t) => spawner.spawn(t),
            Err(e) => error!("cannot spawn the GPS task: {e:?}"),
        },
        None => error!("GPS: the board declares no receiver (build without feature gps?)"),
    }

    // The driver alone, without the radio service, so each step is its own line.
    let mut radio = build_chip(board.lora, spec);
    let state = radio_checks(&mut radio, spec).await;

    let mut battery = match board.battery {
        Some(hw) => Some(BatterySampler::new(chip.saadc, hw).await),
        None => None,
    };

    let _ = &MESH;
    let mut round = 0u32;
    loop {
        round += 1;
        info!("---- report {round} ----");
        report_radio(&mut radio, &state).await;
        match battery.as_mut() {
            Some(s) => match s.sample_mv().await {
                Some(mv) => info!("battery: {mv} mV (through the sensor rail)"),
                None => error!("battery: FAIL, no reading"),
            },
            None => error!("battery: the board declares no battery channel"),
        }
        report_gps();
        info!(
            "button (P0.06, active high): {}",
            if button_pressed() {
                "PRESSED (high)"
            } else {
                "released (low)"
            }
        );
        info!(
            "stack: {} of {} bytes used (high-water)",
            mpu_guard::high_water_bytes(),
            mpu_guard::stack_bytes()
        );
        Timer::after_secs(ROUND_S).await;
    }
}

#[cortex_m_rt::entry]
fn main() -> ! {
    static EXECUTOR: StaticCell<Executor> = StaticCell::new();
    let early = fw_nrf::early_init::<SeeedT1000e>(RoleKind::Repeater, false);
    EXECUTOR
        .init(Executor::new())
        .run(|spawner| match bringup_task(spawner, early) {
            Ok(token) => spawner.spawn(token),
            Err(_) => fw_nrf::chip::boot::reboot(),
        })
}
