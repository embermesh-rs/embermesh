//! `SpiDevice` over an exclusively owned SPI bus and a GPIO chip select.
//!
//! The bus runs in esp-hal's blocking mode behind the async `SpiDevice` interface: esp-hal's
//! async drivers are not `Send` (their interrupt handler is bound to the creating context), and
//! the radio service is built on the thread executor, then sent to the radio's interrupt
//! executor. The SX126x transfers are short (a 255-byte payload is about 260 us at 8 MHz), so
//! the blocking transfer costs the radio executor less than an interrupt per FIFO refill would.

use embassy_time::Timer;
use embedded_hal::spi::SpiBus;
use embedded_hal_async::spi::{ErrorType, Operation, SpiDevice};
use esp_hal::Blocking;
use esp_hal::gpio::Output;
use esp_hal::spi::master::Spi;

/// The radio's SPI bus with its NSS line.
pub struct ExclusiveSpi {
    bus: Spi<'static, Blocking>,
    cs: Output<'static>,
}

impl core::fmt::Debug for ExclusiveSpi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExclusiveSpi").finish_non_exhaustive()
    }
}

impl ExclusiveSpi {
    /// `cs` must already be driven high (deselected).
    pub fn new(bus: Spi<'static, Blocking>, cs: Output<'static>) -> Self {
        Self { bus, cs }
    }
}

/// Deasserts NSS when dropped, so a cancelled transaction cannot leave the chip selected.
struct CsGuard<'a>(&'a mut Output<'static>);

impl Drop for CsGuard<'_> {
    fn drop(&mut self) {
        self.0.set_high();
    }
}

impl ErrorType for ExclusiveSpi {
    type Error = esp_hal::spi::Error;
}

impl SpiDevice for ExclusiveSpi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        self.cs.set_low();
        let _guard = CsGuard(&mut self.cs);
        for op in ops.iter_mut() {
            match op {
                Operation::Read(b) => SpiBus::read(&mut self.bus, b)?,
                Operation::Write(b) => SpiBus::write(&mut self.bus, b)?,
                Operation::Transfer(r, w) => SpiBus::transfer(&mut self.bus, r, w)?,
                Operation::TransferInPlace(b) => SpiBus::transfer_in_place(&mut self.bus, b)?,
                Operation::DelayNs(ns) => Timer::after_nanos(u64::from(*ns)).await,
            }
        }
        SpiBus::flush(&mut self.bus)
    }
}
