//! Dev only, never shipped: hardware checks of the chip layer's boot, retained RAM, entropy,
//! watchdog, temperature and deep-sleep code.
//!
//! Logs over the USB-Serial-JTAG (esp-println) and takes one-letter commands from it. At boot it
//! prints the reset reason text, the unclean-boot count and whether the fault console would run,
//! the retained clock, the RNG startup test result and the MCU temperature. It never touches the
//! radio (the SX126x pins stay unconfigured) or the flash data windows.
//!
//! Commands: `c` store a test clock, `C` show the retained clock, `r` reboot, `p` panic,
//! `x` CPU exception (load from an unmapped address), `e` entropy fault, `h` mark healthy,
//! `w` start the watchdog and hang, `d` reboot into the ROM download mode, `s` deep sleep with a
//! 10 s timer, `S` deep sleep until reset (`deep_sleep(None)`), `B` deep sleep until GPIO21 is
//! pulled low (`deep_sleep(Some(21))`), `t` temperature, `n` RNG sample statistics.
#![no_std]
#![no_main]

use core::cell::RefCell;

use em_app::RngCell;
use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use esp_hal::clock::CpuClock;
use esp_hal::peripherals::{LPWR, TIMG1, USB_DEVICE};
use esp_hal::rtc_cntl::sleep::{LowPower, RtcSleepConfig};
use esp_hal::timer::timg::TimerGroup;
use esp_hal::usb::usb_serial_jtag::UsbSerialJtag;
use fw_esp::chip::boot::{self, ResetInfo};
use fw_esp::chip::rng::EspEntropy;
use fw_esp::chip::{retained, temp, wdt};
use fw_esp::pure::esp_reset::ESP32S3_LABELS;
use fw_esp::pure::panic_mark::PanicSource;
use fw_esp::pure::reset::reset_reason_text_por;
use log::{error, info, warn};
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

/// The USB-Serial-JTAG drops output until a host opens the port: time for a monitor to attach.
const ATTACH_SECS: u64 = 4;
/// The clock the `c` command stores: one day after the build.
const TEST_CLOCK: u32 = fw_esp::BUILD_EPOCH + 86_400;
/// Bytes drawn by the `n` command.
const SAMPLE_BYTES: usize = 64 * 1024;

static RNG: RngCell<EspEntropy> = RngCell::new();

/// What the command task owns.
struct Parts {
    reset: ResetInfo,
    usb: USB_DEVICE<'static>,
    timg1: TIMG1<'static>,
    lpwr: LPWR<'static>,
}

fn show_clock() {
    match retained::load() {
        Some(t) => info!(
            "clock: retained {t} (test clock {TEST_CLOCK}, {:+} s)",
            i64::from(t) - i64::from(TEST_CLOCK)
        ),
        None => info!("clock: no retained clock"),
    }
}

fn show_temp() {
    match temp::mcu_temperature_c() {
        Some(c) => info!("temp: {c:.2} C"),
        None => warn!("temp: no reading"),
    }
}

/// Draws [`SAMPLE_BYTES`] through the continuous test and prints the share of one bits and of
/// each byte's most common value. Prints no random bytes.
fn rng_sample() {
    let mut buf = [0u8; 256];
    let mut ones: u64 = 0;
    let mut counts = [0u32; 256];
    let start = Instant::now();
    for _ in 0..SAMPLE_BYTES / buf.len() {
        RNG.fill_tested(&mut buf);
        for &b in &buf {
            ones += u64::from(b.count_ones());
            counts[usize::from(b)] += 1;
        }
    }
    let max = counts.iter().max().copied().unwrap_or(0);
    let min = counts.iter().min().copied().unwrap_or(0);
    info!(
        "rng: {SAMPLE_BYTES} B in {} ms, ones {:.4}, byte counts {min}..{max} (mean {})",
        start.elapsed().as_millis(),
        ones as f64 / (SAMPLE_BYTES as f64 * 8.0),
        SAMPLE_BYTES / 256
    );
}

#[allow(unsafe_code)] // A deliberate CPU exception for the test.
fn cpu_exception() -> ! {
    // SAFETY: none: this load from an unmapped address is meant to raise LoadProhibited, which
    // the runtime turns into a panic and the handler records as a fault.
    let v = unsafe { core::ptr::read_volatile(0x0000_0010 as *const u32) };
    panic!("the load did not fault ({v})")
}

#[embassy_executor::task]
async fn main_task(parts: Parts) {
    Timer::after_secs(ATTACH_SECS).await;
    let Parts {
        reset,
        usb,
        timg1,
        lpwr,
    } = parts;
    let text = reset_reason_text_por::<false>(ESP32S3_LABELS, reset.reason, reset.panic);
    info!(
        "chiptest_esp: {} ({})",
        fw_esp::FIRMWARE_VERSION,
        fw_esp::BUILD_DATE
    );
    info!(
        "reset: {} (reason bits {:#x}, wake {:?})",
        text.as_str(),
        reset.reason,
        esp_hal::system::wakeup_cause()
    );
    info!(
        "boot: carried {} unclean, fault console {}",
        reset.carried,
        if reset.needs_fault_console() {
            "WOULD RUN"
        } else {
            "no"
        }
    );
    show_clock();
    match RNG.confirm() {
        Ok(_) => info!("rng: startup test passed"),
        Err(e) => error!("rng: startup test failed: {e}"),
    }
    show_temp();
    info!("ready: c C r p x e h w d s S B t n");

    let usb = RefCell::new(UsbSerialJtag::new(usb));
    let mut timg1 = Some(timg1);
    let mut lpwr = Some(lpwr);
    loop {
        Timer::after_millis(50).await;
        let Ok(cmd) = usb.borrow_mut().read_byte() else {
            continue;
        };
        match cmd {
            b'c' => {
                retained::store(TEST_CLOCK);
                info!("clock: stored {TEST_CLOCK}");
            }
            b'C' => show_clock(),
            b'r' => {
                info!("reboot");
                Timer::after_millis(100).await;
                boot::reboot();
            }
            b'p' => panic!("test panic"),
            b'x' => cpu_exception(),
            b'e' => em_app::entropy_fault("entropy test fault"),
            b'h' => {
                boot::mark_healthy();
                info!("boot: marked healthy");
            }
            b'w' => {
                let Some(t) = timg1.take() else {
                    warn!("watchdog: already started");
                    continue;
                };
                let _dog = wdt::start(t);
                info!("watchdog: started, hanging without feeding it");
                let start = esp_hal::time::Instant::now();
                let mut next = 5;
                loop {
                    let s = start.elapsed().as_secs();
                    if s >= next {
                        info!("hang: {s} s");
                        next += 5;
                    }
                }
            }
            b'd' => {
                info!("rebooting into the ROM download mode");
                Timer::after_millis(100).await;
                boot::reboot_to_bootloader();
            }
            b's' => {
                let Some(l) = lpwr.take() else { continue };
                info!("deep sleep: 10 s timer");
                Timer::after_millis(100).await;
                retained::store_estimate();
                boot::mark_healthy();
                let mut lp = LowPower::new(l);
                lp.set_wakeup_deadline(
                    esp_hal::time::Instant::now() + esp_hal::time::Duration::from_secs(10),
                );
                lp.sleep_deep(RtcSleepConfig::deep());
            }
            b'S' => {
                info!("deep sleep until reset");
                Timer::after_millis(100).await;
                boot::deep_sleep(None);
            }
            b'B' => {
                info!("deep sleep until GPIO21 is low");
                Timer::after_millis(100).await;
                boot::deep_sleep(Some(21));
            }
            b't' => show_temp(),
            b'n' => rng_sample(),
            b'\r' | b'\n' => {}
            other => warn!("unknown command {other:#04x}"),
        }
    }
}

#[esp_hal::main]
fn main() -> ! {
    static EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let reset = boot::take_reset_info();
    esp_println::logger::init_logger(log::LevelFilter::Info);
    em_app::set_fault_hook(|| boot::record_and_reset(PanicSource::Rng));
    RNG.install(EspEntropy::new(p.RNG, p.ADC1));
    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);
    let parts = Parts {
        reset,
        usb: p.USB_DEVICE,
        timg1: p.TIMG1,
        lpwr: p.LPWR,
    };
    EXECUTOR
        .init(esp_rtos::embassy::Executor::new())
        .run(|spawner: Spawner| match main_task(parts) {
            Ok(t) => spawner.spawn(t),
            Err(_) => esp_hal::system::software_reset(),
        })
}
