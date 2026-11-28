//! `ExclusiveSpi` for the LoRa radio, from spike S3: an `embedded-hal-async` `SpiDevice` over an
//! exclusively owned SPIM and a GPIO chip select.

use embassy_nrf::gpio::Output;
use embassy_nrf::spim::{self, Spim};
use embassy_time::Timer;
use embedded_hal_async::spi::{ErrorType, Operation, SpiBus, SpiDevice};

/// The radio's SPI bus with its NSS line.
pub struct ExclusiveSpi {
    bus: Spim<'static>,
    cs: Output<'static>,
}

impl ExclusiveSpi {
    /// `cs` must already be driven high (deselected).
    pub fn new(bus: Spim<'static>, cs: Output<'static>) -> Self {
        Self { bus, cs }
    }
}

impl core::fmt::Debug for ExclusiveSpi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ExclusiveSpi").finish_non_exhaustive()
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
    type Error = spim::Error;
}

impl SpiDevice for ExclusiveSpi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), spim::Error> {
        self.cs.set_low();
        let _guard = CsGuard(&mut self.cs);
        for op in ops.iter_mut() {
            match op {
                Operation::Read(b) => SpiBus::read(&mut self.bus, b).await?,
                Operation::Write(b) => SpiBus::write(&mut self.bus, b).await?,
                Operation::Transfer(r, w) => SpiBus::transfer(&mut self.bus, r, w).await?,
                Operation::TransferInPlace(b) => {
                    SpiBus::transfer_in_place(&mut self.bus, b).await?;
                }
                Operation::DelayNs(ns) => Timer::after_nanos(u64::from(*ns)).await,
            }
        }
        SpiBus::flush(&mut self.bus).await
    }
}
