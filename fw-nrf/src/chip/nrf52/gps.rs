//! The GPS receiver's UART, supply rail and reset pin (feature `gps`).
//!
//! A board that has a receiver puts a [`GpsHw`] in its [`BoardParts`](crate::board::BoardParts);
//! [`gps_task`] runs the duty cycle of [`em_app::gps`] over it. The receiver is a plain NMEA
//! stream with no command handshake (Heltec T1: UC6580 on UART0 at 115200; T-Echo: L76K at 9600), so only RX is wired.
//!
//! The UART is a [`BufferedUarteRx`]: a ring buffer filled by the UARTE and its ISR, so a long
//! flash operation on the thread executor does not lose bytes. It is opened for each acquire
//! window and dropped with the window, which stops the UARTE (ZephCore suspends the device for
//! the same reason). The window also holds an HFXO claim ([`crate::chip::hfxo`]): the internal
//! oscillator the chip idles on is too far off for the module's baud rate, which shows as bad
//! checksums in `gps diag`.
//!
//! Peripherals: UARTE0, TIMER1 and PPI channels 0 and 1 with group 0 (the buffered UART's byte
//! counter); the SoftDevice Controller and MPSL use TIMER0 and PPI channels 17 to 31.

use core::sync::atomic::{AtomicU16, Ordering};
use em_app::gps::{GpsCaps, GpsPort, GpsRx};
use embassy_nrf::buffered_uarte::BufferedUarteRx;

use embassy_nrf::gpio::{AnyPin, Level, Output};
use embassy_nrf::peripherals::{PPI_CH0, PPI_CH1, PPI_GROUP0, TIMER1, UARTE0};
use embassy_nrf::{Peri, uarte};
use embassy_time::{Duration, Timer};

use super::irq::Irqs;
use crate::board::park_raw;
use crate::chip::hfxo::{self, Lease, User};

/// The receiver ring buffer, bytes (even: the UARTE splits it in two DMA halves). About half a
/// second of a multi-constellation NMEA stream at 115200 baud.
const RX_BYTES: usize = 512;

/// What a board gives the GPS task.
pub struct GpsHw {
    /// UARTE0.
    pub uarte: Peri<'static, UARTE0>,
    /// TIMER1, the buffered UART's byte counter.
    pub timer: Peri<'static, TIMER1>,
    /// PPI channel 0.
    pub ppi_a: Peri<'static, PPI_CH0>,
    /// PPI channel 1.
    pub ppi_b: Peri<'static, PPI_CH1>,
    /// PPI group 0.
    pub ppi_group: Peri<'static, PPI_GROUP0>,
    /// The pin the module's TX line is on.
    pub rx: Peri<'static, AnyPin>,
    /// The supply rail switch, or the module's standby line where there is no switch (the Wio
    /// Tracker L1's WAKEUP, high = run).
    pub rail: Output<'static>,
    /// The rail is on at a low level (a P-channel high-side switch).
    pub rail_active_low: bool,
    /// The rail pin as `(port, pin)`, for [`shutdown`], which runs when the task cannot.
    pub rail_raw: (u8, u8),
    /// The module's reset pin, held at its active level while the module is off.
    pub reset: Option<Output<'static>>,
    /// The reset pin is active at a low level.
    pub reset_active_low: bool,
    /// The reset pin as `(port, pin)`, for [`shutdown`].
    pub reset_raw: Option<(u8, u8)>,
    /// A wake-up line the module wants pulsed high for 5 ms after the reset is released (the
    /// AG3335's `GPS_RTC_INT`); `None` on every other module.
    pub wake_pulse: Option<Output<'static>>,
    /// What the receiver can do.
    pub caps: GpsCaps,
    /// The receiver's UART speed.
    pub baud: uarte::Baudrate,
}

impl core::fmt::Debug for GpsHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GpsHw")
            .field("caps", &self.caps)
            .finish_non_exhaustive()
    }
}

/// [`GpsHw`] as a [`GpsPort`].
struct UartPort {
    hw: GpsHw,
    buf: [u8; RX_BYTES],
}

/// The open UART and the HFXO claim that covers its window. The UART is declared first, so it is
/// dropped (and the UARTE stopped) before the clock is released. The module's baud rate is only
/// good on the crystal clock, not on the internal oscillator the chip runs on at idle.
struct UartRx<'a> {
    rx: BufferedUarteRx<'a>,
    _hfxo: Lease,
}

impl GpsRx for UartRx<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> usize {
        self.rx.read(buf).await.unwrap_or(0)
    }
}

/// The module's rail and reset follow the order of ZephCore's `gps_power_control`: rail on,
/// 10 ms, reset asserted 10 ms and released (then the wake pulse, if the board has one); off is reset asserted, then the rail cut.
impl UartPort {
    fn rail(&mut self, on: bool) {
        self.hw
            .rail
            .set_level((on != self.hw.rail_active_low).into());
    }

    fn reset(&mut self, asserted: bool) {
        let low = self.hw.reset_active_low;
        if let Some(r) = self.hw.reset.as_mut() {
            r.set_level((asserted != low).into());
        }
    }
}

impl GpsPort for UartPort {
    type Rx<'a> = UartRx<'a>;

    async fn power_on(&mut self) -> UartRx<'_> {
        self.rail(true);
        Timer::after(Duration::from_millis(10)).await;
        self.reset(true);
        Timer::after(Duration::from_millis(10)).await;
        self.reset(false);
        if let Some(w) = self.hw.wake_pulse.as_mut() {
            w.set_high();
            Timer::after(Duration::from_millis(5)).await;
            w.set_low();
        }
        // The crystal runs before the first byte is clocked in, and for as long as the window.
        let hfxo = hfxo::acquire(User::Gps).await;
        let hw = &mut self.hw;
        let rx = BufferedUarteRx::new(
            hw.uarte.reborrow(),
            hw.timer.reborrow(),
            hw.ppi_a.reborrow(),
            hw.ppi_b.reborrow(),
            hw.ppi_group.reborrow(),
            Irqs,
            hw.rx.reborrow(),
            {
                let mut cfg = uarte::Config::default(); // 8N1, no parity
                cfg.baudrate = hw.baud;
                cfg
            },
            &mut self.buf,
        );
        UartRx { rx, _hfxo: hfxo }
    }

    fn power_off(&mut self) {
        self.reset(true);
        self.rail(false);
    }
}

/// The pins [`shutdown`] drives, packed by [`pack`]: 0 = none.
static RAIL: AtomicU16 = AtomicU16::new(0);
static RESET: AtomicU16 = AtomicU16::new(0);

/// `port`, `pin` and the level that means "off" in one word, non-zero.
const fn pack(raw: (u8, u8), off_high: bool) -> u16 {
    0x100 | (raw.0 as u16) << 6 | (raw.1 as u16) << 1 | off_high as u16
}

fn drive_off(word: u16) {
    if word != 0 {
        let level = if word & 1 != 0 {
            Level::High
        } else {
            Level::Low
        };
        park_raw(((word >> 6) & 1) as u8, ((word >> 1) & 0x1f) as u8, level);
    }
}

/// Cuts the module's rail and holds it in reset, from any context and without the task: the
/// GPIO levels persist in System OFF, so a powered module would keep drawing current there
/// (ZephCore's `gps_power_off_for_shutdown`). Does nothing if the task never started.
pub fn shutdown() {
    drive_off(RESET.load(Ordering::Relaxed));
    drive_off(RAIL.load(Ordering::Relaxed));
}

/// Runs the GPS duty cycle over `hw`. The module starts off.
#[embassy_executor::task]
pub async fn gps_task(hw: GpsHw) -> ! {
    let caps = hw.caps;
    RAIL.store(pack(hw.rail_raw, hw.rail_active_low), Ordering::Relaxed);
    RESET.store(
        hw.reset_raw.map_or(0, |r| pack(r, !hw.reset_active_low)),
        Ordering::Relaxed,
    );
    let mut port = UartPort {
        hw,
        buf: [0; RX_BYTES],
    };
    port.power_off();
    em_app::gps::run(port, caps).await
}
