//! Drivers for the I2C environment sensors on WisBlock-style boards.
//!
//! - [`shtc3`]: Sensirion SHTC3 temperature and humidity sensor.
//! - [`bme680`]: Bosch BME680 / BME688 temperature, pressure, humidity and
//!   gas sensor, with the integer compensation of the Bosch BME68x Sensor API.
//!
//! The drivers are free functions (SHTC3) or a small handle holding the
//! calibration (BME680) that borrow the bus and the delay for each call, so
//! several sensors can share one `embedded_hal_async::i2c::I2c`.
//!
//! Every byte read from a sensor is treated as untrusted: decoding and
//! compensation never panic, whatever the input. No single I2C write is
//! longer than 16 bytes, and every write buffer lives on the stack (the nRF
//! TWIM cannot send from flash and copies through a 16-byte RAM buffer).

#![no_std]
#![forbid(unsafe_code)]

pub mod bme680;
pub mod shtc3;

/// A sensor driver error.
#[derive(Debug, PartialEq, Eq)]
pub enum Error<E> {
    /// The bus transfer failed (for example no device answered).
    I2c(E),
    /// A CRC check on data read from the sensor failed.
    Crc,
    /// A device answered but is not the expected chip.
    WrongChip,
    /// The sensor did not report new data in time.
    NotReady,
}

impl<E> Error<E> {
    /// Maps the bus error type, keeping the other variants.
    pub fn map_i2c<F>(self, f: impl FnOnce(E) -> F) -> Error<F> {
        match self {
            Error::I2c(e) => Error::I2c(f(e)),
            Error::Crc => Error::Crc,
            Error::WrongChip => Error::WrongChip,
            Error::NotReady => Error::NotReady,
        }
    }
}

impl<E: core::fmt::Debug> core::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::I2c(e) => write!(f, "i2c error: {e:?}"),
            Error::Crc => f.write_str("crc mismatch"),
            Error::WrongChip => f.write_str("wrong chip"),
            Error::NotReady => f.write_str("no new data"),
        }
    }
}

impl<E: core::fmt::Debug> core::error::Error for Error<E> {}
