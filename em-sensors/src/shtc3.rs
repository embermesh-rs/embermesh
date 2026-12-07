//! Sensirion SHTC3 temperature and humidity sensor.
//!
//! The sensor sleeps between measurements. [`measure`] wakes it, runs one
//! normal-mode measurement (temperature first, no clock stretching), reads
//! the six result bytes and puts it back to sleep.

use core::convert::Infallible;

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

use crate::Error;

/// The fixed 7-bit I2C address.
pub const ADDR: u8 = 0x70;
/// Wake up from sleep.
pub const CMD_WAKEUP: u16 = 0x3517;
/// Enter sleep.
pub const CMD_SLEEP: u16 = 0xB098;
/// Soft reset.
pub const CMD_SOFT_RESET: u16 = 0x805D;
/// Read the ID register (16-bit ID and its CRC).
pub const CMD_READ_ID: u16 = 0xEFC8;
/// Measure in normal mode, temperature first, without clock stretching.
pub const CMD_MEASURE_T_FIRST: u16 = 0x7866;
/// Time from the wake-up command until the sensor accepts commands, in µs.
pub const WAKEUP_US: u32 = 240;
/// Wait after the measure command before reading, in µs (the datasheet
/// maximum is 12.1 ms).
pub const MEASURE_US: u32 = 13_000;

/// Mask and value that identify an SHTC3 in the ID register.
const ID_MASK: u16 = 0x083F;
const ID_VALUE: u16 = 0x0807;

/// One measurement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shtc3Reading {
    /// Temperature in °C.
    pub temperature_c: f32,
    /// Relative humidity in %.
    pub humidity_pct: f32,
}

/// The Sensirion CRC-8: polynomial 0x31, initial value 0xFF, no reflection,
/// no final XOR.
pub fn crc8(data: &[u8]) -> u8 {
    data.iter().fold(0xFF_u8, |mut crc, &b| {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x31
            } else {
                crc << 1
            };
        }
        crc
    })
}

/// Whether an ID register value belongs to an SHTC3.
pub fn id_is_shtc3(id: u16) -> bool {
    id & ID_MASK == ID_VALUE
}

/// Checks the CRC of one 16-bit word plus its CRC byte and returns the word.
fn word(bytes: &[u8; 3]) -> Option<u16> {
    (crc8(&bytes[..2]) == bytes[2]).then(|| u16::from_be_bytes([bytes[0], bytes[1]]))
}

/// Decodes the six bytes of a temperature-first measurement:
/// `[T_hi, T_lo, crc, RH_hi, RH_lo, crc]`.
///
/// Returns [`Error::Crc`] when either CRC is wrong.
pub fn decode(raw: &[u8; 6]) -> Result<Shtc3Reading, Error<Infallible>> {
    let t = word(&[raw[0], raw[1], raw[2]]).ok_or(Error::Crc)?;
    let rh = word(&[raw[3], raw[4], raw[5]]).ok_or(Error::Crc)?;
    Ok(Shtc3Reading {
        temperature_c: -45.0 + 175.0 * f32::from(t) / 65536.0,
        humidity_pct: 100.0 * f32::from(rh) / 65536.0,
    })
}

/// Sends one 16-bit command, MSB first.
async fn command<I: I2c>(i2c: &mut I, cmd: u16) -> Result<(), Error<I::Error>> {
    i2c.write(ADDR, &cmd.to_be_bytes())
        .await
        .map_err(Error::I2c)
}

/// Wakes the sensor and waits until it accepts commands.
async fn wake<I: I2c, D: DelayNs>(i2c: &mut I, d: &mut D) -> Result<(), Error<I::Error>> {
    command(i2c, CMD_WAKEUP).await?;
    d.delay_us(WAKEUP_US).await;
    Ok(())
}

/// Runs `body` on an awake sensor and sends it back to sleep afterwards.
///
/// The sleep command is sent even when `body` fails after the wake-up, so a
/// bus glitch does not leave the sensor drawing idle current; the first
/// error wins.
async fn awake<I: I2c, D: DelayNs, T>(
    i2c: &mut I,
    d: &mut D,
    body: impl AsyncFnOnce(&mut I, &mut D) -> Result<T, Error<I::Error>>,
) -> Result<T, Error<I::Error>> {
    wake(i2c, d).await?;
    let result = body(i2c, d).await;
    let slept = command(i2c, CMD_SLEEP).await;
    let value = result?;
    slept?;
    Ok(value)
}

/// Checks that an SHTC3 answers: wakes it, reads the ID (CRC-checked) and
/// puts it back to sleep.
///
/// Returns [`Error::I2c`] when nothing answers, [`Error::Crc`] on a corrupt
/// ID and [`Error::WrongChip`] when the ID is not an SHTC3's.
pub async fn probe<I: I2c, D: DelayNs>(i2c: &mut I, d: &mut D) -> Result<(), Error<I::Error>> {
    awake(i2c, d, async |i2c: &mut I, _d: &mut D| {
        command(i2c, CMD_READ_ID).await?;
        let mut buf = [0u8; 3];
        i2c.read(ADDR, &mut buf).await.map_err(Error::I2c)?;
        let id = word(&buf).ok_or(Error::Crc)?;
        if id_is_shtc3(id) {
            Ok(())
        } else {
            Err(Error::WrongChip)
        }
    })
    .await
}

/// Takes one measurement: wake, measure (normal mode, temperature first, no
/// clock stretching), wait [`MEASURE_US`], read six bytes, sleep, decode.
pub async fn measure<I: I2c, D: DelayNs>(
    i2c: &mut I,
    d: &mut D,
) -> Result<Shtc3Reading, Error<I::Error>> {
    let raw = awake(i2c, d, async |i2c: &mut I, d: &mut D| {
        command(i2c, CMD_MEASURE_T_FIRST).await?;
        d.delay_us(MEASURE_US).await;
        let mut buf = [0u8; 6];
        i2c.read(ADDR, &mut buf).await.map_err(Error::I2c)?;
        Ok(buf)
    })
    .await?;
    decode(&raw).map_err(|e| e.map_i2c(|never| match never {}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a 6-byte frame with correct CRCs.
    fn frame(t: u16, rh: u16) -> [u8; 6] {
        let [t0, t1] = t.to_be_bytes();
        let [h0, h1] = rh.to_be_bytes();
        [t0, t1, crc8(&[t0, t1]), h0, h1, crc8(&[h0, h1])]
    }

    #[test]
    fn crc_datasheet_examples() {
        assert_eq!(crc8(&[0x00]), 0xAC);
        assert_eq!(crc8(&[0xBE, 0xEF]), 0x92);
    }

    #[test]
    fn crc_empty_is_init() {
        assert_eq!(crc8(&[]), 0xFF);
    }

    #[test]
    fn id_checks() {
        assert!(id_is_shtc3(0x0807));
        // Bits outside the mask are free (product-specific / reserved).
        assert!(id_is_shtc3(0x0807 | !0x083F));
        assert!(id_is_shtc3(0x0887));
        assert!(!id_is_shtc3(0x0000));
        assert!(!id_is_shtc3(0x0007)); // bit 11 clear
        assert!(!id_is_shtc3(0x0806)); // low bits differ
        assert!(id_is_shtc3(0x0847)); // bit 6 is outside the mask
        assert!(!id_is_shtc3(0x080F)); // bit 3 set
        assert!(!id_is_shtc3(0xFFFF));
    }

    #[test]
    fn conversion_edges() {
        let r = decode(&frame(0, 0)).unwrap();
        assert_eq!(r.temperature_c, -45.0);
        assert_eq!(r.humidity_pct, 0.0);

        let r = decode(&frame(0x8000, 0x8000)).unwrap();
        assert_eq!(r.temperature_c, -45.0 + 87.5);
        assert_eq!(r.humidity_pct, 50.0);

        let r = decode(&frame(0xFFFF, 0xFFFF)).unwrap();
        let t_max = -45.0 + 175.0 * 65535.0 / 65536.0;
        assert!((r.temperature_c - t_max).abs() < 1e-4);
        assert!((r.humidity_pct - 100.0 * 65535.0 / 65536.0).abs() < 1e-4);
        assert!(r.temperature_c < 130.0 && r.humidity_pct < 100.0);
    }

    #[test]
    fn conversion_room_temperature() {
        // S such that T = 25 °C: (25 + 45) / 175 * 65536 = 26214.4.
        let r = decode(&frame(26214, 0x4000)).unwrap();
        assert!((r.temperature_c - 25.0).abs() < 0.01);
        assert_eq!(r.humidity_pct, 25.0);
    }

    #[test]
    fn corrupted_crc_is_rejected() {
        let good = frame(0x6666, 0x7777);
        assert!(decode(&good).is_ok());
        for i in 0..6 {
            let mut bad = good;
            bad[i] ^= 0x01;
            assert_eq!(decode(&bad), Err(Error::Crc), "byte {i} flipped");
        }
    }

    #[test]
    fn decode_never_panics() {
        for a in 0..=255u8 {
            for b in [0u8, 1, 0x7F, 0x80, 0xFF] {
                let _ = decode(&[a, b, a ^ b, b, a, a.wrapping_add(b)]);
            }
        }
    }
}
