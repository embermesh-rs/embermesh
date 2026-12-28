//! Hardware bring-up image, XIAO nRF54L15. Dev only, never shipped. The console is UARTE20.
//!
//! Checks, over the UART console log: the reset reason and the previous panic marker (none after
//! a clean boot), MPSL up, the flash bridge and the stores (`StoreReport` from a mount that
//! formats only a blank region), the SX1262 probe, the battery reading, and the stack
//! high-water mark every 5 s. Whatever the host sends on the serial port is echoed back.
//!
//! No role runs, nothing transmits, and the watchdog is off.
#![no_std]
#![no_main]

use em_app::MESH;
use em_app::link::UsbConsole;
use embassy_executor::{Executor, Spawner};
use embassy_time::Timer;
use embermesh::link::Console as _;
use fw_nrf::boards::xiao_nrf54l15::XiaoNrf54l15;
use fw_nrf::chip::flash::{FlashBridge, LfsRegion};
use fw_nrf::chip::saadc::BatterySampler;
use fw_nrf::chip::{mpsl, mpu_guard, radio};
use fw_nrf::{Early, RoleKind, Store, USB};
use log::{error, info};
use static_cell::StaticCell;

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

#[embassy_executor::task]
async fn bringup_task(spawner: Spawner, early: Early) -> ! {
    let Early {
        board, chip, reset, ..
    } = early;
    let spec = board.spec;
    info!("==== bring-up on {} ====", spec.manufacturer);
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

    // The radio service probes, initialises and configures the chip; the port is ready once it
    // has. Nothing is transmitted.
    let (service, port) = radio::build(board.lora, spec);
    port.control().set_modem_config(radio::default_modem(spec));
    em_app::install_port(port);
    let radio_spawner = fw_nrf::chip::irq::start_radio_executor();
    match radio::radio_task(service) {
        Ok(t) => radio_spawner.spawn(t),
        Err(e) => error!("cannot spawn the radio task: {e:?}"),
    }
    Timer::after_secs(3).await;
    {
        use meshcore::radio::Radio as _;
        let ready = em_app::PortRadio.is_radio_ready();
        if ready {
            info!("SX1262 probe: OK, radio ready");
        } else {
            error!("SX1262 probe: FAILED (radio not ready)");
        }
    }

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
    let early = fw_nrf::early_init::<XiaoNrf54l15>(RoleKind::Repeater, false);
    EXECUTOR
        .init(Executor::new())
        .run(|spawner| match bringup_task(spawner, early) {
            Ok(token) => spawner.spawn(token),
            Err(_) => fw_nrf::chip::boot::reboot(),
        })
}
