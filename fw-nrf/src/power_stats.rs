//! The `dev-stats` power line: one log line a minute with what decides the idle current.
//!
//! CPU active time comes from the DWT cycle counter, which counts only while the core runs (it
//! stops in WFE and WFI), so `cpu` is the share of time the CPU was not asleep. `wakes` is the mesh
//! loop's iterations per second. The rest is a snapshot: the high-frequency clock source and
//! whether it runs, VBUS, the `ENABLE` register of each peripheral that can hold the chip awake
//! or draw current when left on, and the radio's duty-cycle state.

use core::fmt::Write;

use embassy_nrf::pac;
use embassy_time::Instant;
use heapless::String;

use crate::chip::{hfxo, wdt};
use crate::pure::power_stats::{active_permille, per_second_x10};

/// The core clock, Hz.
const CPU_HZ: u32 = 64_000_000;

/// The line's longest possible length.
const LINE_LEN: usize = 192;

/// The counters at the start of the current minute.
pub struct PowerWindow {
    at: Instant,
    cycles: u32,
    wakes: u32,
}

impl PowerWindow {
    /// Starts counting cycles (the DWT counter is off after reset) and the first window.
    pub fn start() -> Self {
        // The core peripherals are taken here and nowhere else in the firmware.
        match cortex_m::Peripherals::take() {
            Some(mut cp) => {
                cp.DCB.enable_trace();
                cp.DWT.enable_cycle_counter();
            }
            None => log::warn!("dev-stats: DWT unavailable, cpu% reads 0"),
        }
        Self {
            at: Instant::now(),
            cycles: cortex_m::peripheral::DWT::cycle_count(),
            wakes: wdt::heartbeat(),
        }
    }

    /// The power line for the window that ends now; the next window starts.
    pub fn line(&mut self, radio: &em_radio::RadioControl) -> String<LINE_LEN> {
        let now = Instant::now();
        let ms = u32::try_from(now.duration_since(self.at).as_millis()).unwrap_or(u32::MAX);
        let cycles = cortex_m::peripheral::DWT::cycle_count();
        let wakes = wdt::heartbeat();
        let cpu = active_permille(cycles.wrapping_sub(self.cycles), ms, CPU_HZ);
        let wake_x10 = per_second_x10(wakes.wrapping_sub(self.wakes), ms);
        *self = Self {
            at: now,
            cycles,
            wakes,
        };

        let hf = pac::CLOCK.hfclkstat().read();
        // HFCLKSTAT bit 0: 0 = the internal oscillator, 1 = the crystal.
        let src = if hf.0 & 1 != 0 { "xtal" } else { "rc" };
        let mut s = String::new();
        // The line fits LINE_LEN by construction (about 150 bytes); a write error would only cut it.
        let _ = write!(
            s,
            "power: cpu {}.{}% wakes {}.{}/s hf {} {} req {} vbus {} en usbd{} saadc{} uarte0 {} spim3 {} qspi {} dc {} off {}% restarts {} heals {}",
            cpu / 10,
            cpu % 10,
            wake_x10 / 10,
            wake_x10 % 10,
            src,
            if hf.state() { "run" } else { "stop" },
            u8::from(hfxo::running()),
            u8::from(crate::chip::soc::external_power().unwrap_or(false)),
            u8::from(pac::USBD.enable().read().enable()),
            u8::from(pac::SAADC.enable().read().enable()),
            pac::UARTE0.enable().read().0,
            pac::SPIM3.enable().read().0,
            u8::from(pac::QSPI.enable().read().enable()),
            if radio.rx_duty_cycle_active() {
                "on"
            } else {
                "off"
            },
            radio.dc_off_pct(),
            radio.dc_restarts(),
            radio.dc_heals(),
        );
        s
    }
}
