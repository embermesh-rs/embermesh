//! Hardware bring-up image, AB Labs XIAO LR2021 carrier. Dev only, never shipped. The console is
//! UARTE20.
//!
//! Checks, over the UART console log: the reset reason and the previous panic marker, MPSL up,
//! the flash bridge and the stores, then the LR2021 one step at a time (no radio service):
//!
//! 1. probe: the chip answers GetVersion;
//! 2. init: the firmware patch (PRAM) loaded, the TCXO started (no fall back to XTAL, which the
//!    Wio-LR2021 does not have), the error word and the status;
//! 3. configure: the default modem, receive side only;
//! 4. the IRQ wire: a CAD, whose completion only reaches the MCU through DIO8 -> D8 -> the hand
//!    wire -> D0 -> GPIOTE. On a timeout the chip's IRQ status tells a missing wire (CAD_DONE set)
//!    from a chip that did not run the CAD.
//!
//! Then the battery reading and the stack high-water mark every 5 s. Whatever the host sends on
//! the serial port is echoed back.
//!
//! No role runs, nothing transmits (CAD only listens), and the watchdog is off.
#![no_std]
#![no_main]

use em_app::MESH;
use em_app::link::UsbConsole;
use em_radio::lr2021::{Error, cad_params_for};
use em_radio::{Irq, LoRaChip};
use embassy_executor::{Executor, Spawner};
use embassy_time::Timer;
use embermesh::link::Console as _;
use fw_nrf::board::BoardSpec;
use fw_nrf::boards::ablabs_xiao_nrf54l15_lr2021::AblabsXiaoNrf54l15Lr2021;
use fw_nrf::chip::flash::{FlashBridge, LfsRegion};
use fw_nrf::chip::radio::{BoardChip, build_chip, default_modem};
use fw_nrf::chip::saadc::BatterySampler;
use fw_nrf::chip::{mpsl, mpu_guard};
use fw_nrf::{Early, RoleKind, Store, USB};
use log::{error, info, warn};
use static_cell::StaticCell;

/// The driver's error on this board's SPI bus.
type ChipError = Error<embassy_nrf::spim::Error>;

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

/// Logs why `step` failed. The variants that matter at bring-up are spelled out: release builds
/// print no `Debug` output.
fn report(step: &str, e: &ChipError) {
    match e {
        Error::NotFound { stat, version } => error!(
            "{step}: FAILED, no LR2021 answered (stat {:#04x} {:#04x}, version {:#04x} {:#04x})",
            stat[0], stat[1], version[0], version[1]
        ),
        Error::BusyTimeout => error!("{step}: FAILED, BUSY stuck high"),
        Error::Spi(_) => error!("{step}: FAILED, SPI bus error"),
        Error::Pin => error!("{step}: FAILED, GPIO error"),
        Error::OscillatorFailed(w) => error!(
            "{step}: FAILED, the 32 MHz oscillator did not start on TCXO or XTAL (errors {w:#06x})"
        ),
        Error::FrontEndCalibrationRejected(s) => {
            error!("{step}: FAILED, the chip refused front-end calibration (status {s})")
        }
        Error::FrontEndCalibration(w) => {
            error!("{step}: FAILED, front-end calibration saturated (errors {w:#06x})")
        }
        Error::InvalidConfig(c) => error!("{step}: FAILED, configuration refused: {c:?}"),
        other => error!("{step}: FAILED: {other:?}"),
    }
}

/// Runs the LR2021 checks; stops at the first step that fails. Never transmits.
async fn lr2021_checks(chip: &mut BoardChip, spec: &BoardSpec) {
    match chip.probe().await {
        Ok(info) => info!("LR2021 probe: OK, firmware version {:#06x}", info.version),
        Err(e) => return report("LR2021 probe", &e),
    }

    let init = chip.init(&spec.lora).await;
    match chip.pram_version() {
        Some(v) => info!("PRAM: type {:#04x} version {:#04x}", v.pram_type, v.version),
        None => warn!("PRAM: none loaded"),
    }
    if chip.tcxo_fallback() {
        error!("TCXO: fell back to XTAL (tcxo_fallback=true); the Wio-LR2021 has no crystal");
    } else {
        info!("TCXO: no fall back (tcxo_fallback=false)");
    }
    if let Err(e) = init {
        report("LR2021 init", &e);
        if let Ok(w) = chip.errors().await {
            error!("errors after the failed init: {w:#06x}");
        }
        return;
    }
    match chip.errors().await {
        Ok(0) => info!("errors: 0"),
        Ok(w) => error!("errors: {w:#06x}"),
        Err(e) => report("GetErrors", &e),
    }
    match chip.status().await {
        Ok(s) => info!(
            "status: cmd {} mode {} irq {:#010x}",
            s.cmd_status, s.chip_mode, s.irq
        ),
        Err(e) => report("GetStatus", &e),
    }
    info!("LR2021 init: OK");

    let cfg = default_modem(spec);
    if let Err(e) = chip.configure(&cfg).await {
        return report("LR2021 configure", &e);
    }
    info!("LR2021 configure: OK (receive side only)");

    // The CAD's completion reaches the MCU only through the IRQ line, so it proves the wire.
    match chip.cad(&cad_params_for(&cfg)).await {
        Ok(busy) => info!("IRQ wire test: PASS (CAD done, activity {busy})"),
        Err(Error::CadTimeout) => match chip.irq_status().await {
            Ok(irq) if irq.contains(Irq::CAD_DONE) => {
                error!("IRQ wire test: FAIL, IRQ wire D8->D0 missing (the chip finished CAD)")
            }
            Ok(_) => error!("IRQ wire test: FAIL, chip did not run CAD"),
            Err(e) => report("IRQ status after the CAD timeout", &e),
        },
        Err(e) => report("IRQ wire test (CAD)", &e),
    }
    if let Err(e) = chip.standby().await {
        report("standby", &e);
    }
}

#[embassy_executor::task]
async fn bringup_task(spawner: Spawner, early: Early) -> ! {
    let Early {
        board, chip, reset, ..
    } = early;
    let spec = board.spec;
    info!("==== LR2021 bring-up on {} ====", spec.manufacturer);
    info!(
        "reset: {}",
        fw_nrf::chip::soc::reset_text(reset.reason, reset.panic).as_str()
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

    // The UART console runs as the repeater role does.
    fw_nrf::chip::wired::start(spawner, chip.wired, m, RoleKind::Repeater);
    match echo_task() {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the echo task: {e:?}"),
    }
    match fw_nrf::board::led_task(board.leds) {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the LED task: {e:?}"),
    }

    FlashBridge::install(m, chip.flash);
    let (store, report) = Store::open(LfsRegion::new(), None::<fw_nrf::chip::ExtStore>);
    info!("StoreReport: {report}");
    let _ = store;

    // The driver alone, without the radio service, so each step is logged on its own.
    let mut radio = build_chip(board.lora, spec);
    lr2021_checks(&mut radio, spec).await;

    if let Some(hw) = board.battery {
        let mut s = BatterySampler::new(chip.saadc, hw).await;
        match s.sample_mv().await {
            Some(mv) => info!("battery: {mv} mV"),
            None => error!("battery: no reading"),
        }
    }

    let _ = &MESH;
    loop {
        info!(
            "stack: {} of {} bytes used (high-water)",
            mpu_guard::high_water_bytes(),
            mpu_guard::stack_bytes()
        );
        Timer::after_secs(5).await;
    }
}

#[cortex_m_rt::entry]
fn main() -> ! {
    static EXECUTOR: StaticCell<Executor> = StaticCell::new();
    let early = fw_nrf::early_init::<AblabsXiaoNrf54l15Lr2021>(RoleKind::Repeater, false);
    EXECUTOR
        .init(Executor::new())
        .run(|spawner| match bringup_task(spawner, early) {
            Ok(token) => spawner.spawn(token),
            Err(_) => fw_nrf::chip::boot::reboot(),
        })
}
