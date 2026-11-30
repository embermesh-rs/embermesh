//! Dev only, never shipped: ESP32-S3 bring-up.
//!
//! Boots, logs over the USB-Serial-JTAG (esp-println, not the node's link), prints the reset
//! reason, the chip facts and the free heap, then a heartbeat every 5 s. With feature
//! `bringup-rak3112` it also blinks the RAK3112 TX LED (GPIO46); on any other build GPIO46 is
//! left alone. It never touches the radio or the flash data windows.
#![no_std]
#![no_main]

use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use esp_hal::clock::CpuClock;
use esp_hal::timer::timg::TimerGroup;
use fw_esp::pure::esp_reset::{ESP32S3_LABELS, reason_bit};
use fw_esp::pure::reset::reset_reason_text_por;
use log::info;
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

/// The USB-Serial-JTAG drops output until a host opens the port: time for a monitor to attach.
const ATTACH_SECS: u64 = 4;

#[embassy_executor::task]
async fn heartbeat(#[allow(unused_mut)] mut led: Option<esp_hal::gpio::Output<'static>>) -> ! {
    let mut n = 0u32;
    loop {
        Timer::after_secs(5).await;
        n = n.wrapping_add(1);
        info!(
            "heartbeat {n} up={}s heap_free={}",
            Instant::now().as_secs(),
            esp_alloc::HEAP.free()
        );
        if let Some(l) = led.as_mut() {
            l.set_high();
            Timer::after_millis(200).await;
            l.set_low();
        }
    }
}

#[embassy_executor::task]
async fn main_task(spawner: Spawner, led: Option<esp_hal::gpio::Output<'static>>) {
    Timer::after_secs(ATTACH_SECS).await;
    let code = esp_hal::system::reset_reason();
    let text = reset_reason_text_por::<false>(
        ESP32S3_LABELS,
        code.map_or(0, |r| reason_bit(r as u32)),
        None,
    );
    info!(
        "bringup_esp: {} ({})",
        fw_esp::FIRMWARE_VERSION,
        fw_esp::BUILD_DATE
    );
    info!(
        "reset: {} (code {:?})",
        text.as_str(),
        code.map(|r| r as u32)
    );
    info!(
        "chip: ESP32-S3 rev {:?}, wake cause {:?}",
        esp_hal::efuse::chip_revision(),
        esp_hal::system::wakeup_cause()
    );
    info!(
        "heap: {} B free of {} B",
        esp_alloc::HEAP.free(),
        esp_alloc::HEAP.used() + esp_alloc::HEAP.free()
    );
    info!(
        "TX LED blink: {}",
        if led.is_some() { "GPIO46" } else { "off" }
    );
    match heartbeat(led) {
        Ok(t) => spawner.spawn(t),
        Err(e) => log::error!("cannot spawn the heartbeat: {e:?}"),
    }
}

#[esp_hal::main]
fn main() -> ! {
    static EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_println::logger::init_logger(log::LevelFilter::Info);
    #[cfg(feature = "bringup-rak3112")]
    let led = Some(esp_hal::gpio::Output::new(
        p.GPIO46,
        esp_hal::gpio::Level::Low,
        esp_hal::gpio::OutputConfig::default(),
    ));
    #[cfg(not(feature = "bringup-rak3112"))]
    let led = None;
    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);
    EXECUTOR
        .init(esp_rtos::embassy::Executor::new())
        .run(|spawner| match main_task(spawner, led) {
            Ok(t) => spawner.spawn(t),
            Err(_) => esp_hal::system::software_reset(),
        })
}
