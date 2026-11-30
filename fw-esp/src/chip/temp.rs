//! MCU temperature: the ESP32-S3's internal temperature sensor.
//!
//! esp-hal 1.2.2 has no temperature sensor driver for the ESP32-S3, so this follows ESP-IDF's
//! `temperature_sensor_ll.h` for the chip: the sensor's bus clock and reset in `SENS`, its range
//! DAC on the internal analog I2C bus (the `-10..80 °C` range, DAC 15, offset 0), power-up and a
//! 300 µs settle, then one conversion through `SAR_TSENS_CTRL`. The result is
//! `0.4386 * out - 27.88 * offset - 20.52 - delta / 10` with `delta` the factory calibration in
//! eFuse (tenths of a degree, sign and magnitude, 0 on chips without one).
//!
//! The TRNG's entropy setup (esp-hal's `TrngSource`) sets `ADC_SAR_ENT_TSENS` on the analog I2C
//! bus, which connects the sensor's node to the SAR ADC as a test input. That load pulls the
//! sensor's output far down (measured on a XIAO ESP32-S3: raw 27, about 4 °C, instead of raw 122,
//! about 45 °C). A reading therefore lifts that one bit, powers the sensor up, waits the 300 µs
//! settle time (measured: enough, as ESP-IDF's), converts, powers the sensor down and puts both
//! analog I2C registers it touched (the test switches and the range DAC) back as they were, all
//! in one critical section of about 0.35 ms: no RNG draw on this core (the BLE controller's
//! threads included) and no other analog I2C user can run in between, so every RNG draw sees the
//! entropy setup and the sensor's node unchanged.
//!
//! The conversion is a plain function at the top of this file, so the host tests compile it.

/// ESP-IDF's conversion factors for the ESP32-S3 sensor.
const ADC_FACTOR: f32 = 0.4386;
const DAC_FACTOR: f32 = 27.88;
const OFFSET_FACTOR: f32 = 20.52;
/// The sensor's measuring range in °C; a result outside it is not believed.
pub(crate) const MIN_C: f32 = -40.0;
pub(crate) const MAX_C: f32 = 125.0;

/// The factory calibration in tenths of a degree from the 9-bit eFuse field (bit 8 is the sign).
pub(crate) const fn calib_tenths(field: u16) -> i16 {
    let magnitude = (field & 0xFF) as i16;
    if field & 0x100 != 0 {
        -magnitude
    } else {
        magnitude
    }
}

/// The temperature for sensor output `out` at range offset `offset` with calibration
/// `calib_tenths`, or `None` outside the sensor's range.
pub(crate) fn celsius(out: u8, offset: i8, calib_tenths: i16) -> Option<f32> {
    let c = ADC_FACTOR * f32::from(out)
        - DAC_FACTOR * f32::from(offset)
        - OFFSET_FACTOR
        - f32::from(calib_tenths) / 10.0;
    (MIN_C..=MAX_C).contains(&c).then_some(c)
}

#[cfg(target_os = "none")]
pub use hw::mcu_temperature_c;

#[cfg(target_os = "none")]
mod hw {
    use embassy_sync::blocking_mutex::CriticalSectionMutex;
    use esp_hal::delay::Delay;
    use esp_hal::efuse::{BLK_VERSION_MAJOR, TEMP_CALIB, read_field_le};
    use esp_hal::peripherals::SENS;

    use super::{calib_tenths, celsius};

    /// The analog I2C block of the SAR ADC, its host id, and the range DAC register and bits.
    const I2C_SAR_ADC: u8 = 0x69;
    const I2C_SAR_ADC_HOSTID: u8 = 1;
    const TSENS_DAC_REG: u8 = 6;
    const TSENS_DAC_MASK: u8 = 0x0F;
    /// The `-10..80 °C` range: DAC value and offset (ESP-IDF's default range).
    const RANGE_DAC: u8 = 15;
    const RANGE_OFFSET: i8 = 0;
    /// Settle time after power-up (ESP-IDF waits 300 µs).
    const SETTLE_US: u32 = 300;
    /// Polls of the ready bit before a reading is given up (a conversion takes some µs).
    const READY_POLLS: u32 = 100_000;

    #[allow(unsafe_code)] // The ROM's analog I2C routines (esp-hal declares the same two).
    unsafe extern "C" {
        /// ROM: reads register `reg_add` of analog I2C block `block`.
        fn esp_rom_regi2c_read(block: u8, block_hostid: u8, reg_add: u8) -> u8;
        /// ROM: writes register `reg_add` of analog I2C block `block`.
        fn rom_i2c_writeReg(block: u8, block_hostid: u8, reg_add: u8, indata: u8);
    }

    /// The analog I2C register with the SAR ADC's test-input switches, and the bit that connects
    /// the temperature sensor (`ADC_SAR_ENT_TSENS`).
    const SAR_TEST_REG: u8 = 7;
    const ENT_TSENS: u8 = 1 << 2;

    /// Reads register `reg` of the SAR ADC's analog I2C block.
    #[allow(unsafe_code)] // ROM call, see the SAFETY comment.
    fn regi2c_read(reg: u8) -> u8 {
        // SAFETY: the ESP32-S3 ROM routine esp-hal itself uses, with the SAR ADC block and its
        // host id and a register of that block. Callers run inside a critical section, so no
        // other user of the bus interleaves.
        unsafe { esp_rom_regi2c_read(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, reg) }
    }

    /// Writes register `reg` of the SAR ADC's analog I2C block.
    #[allow(unsafe_code)] // ROM call, see the SAFETY comment.
    fn regi2c_write(reg: u8, value: u8) {
        // SAFETY: as in `regi2c_read`; the callers write a value read from the same register with
        // only the documented field changed.
        unsafe { rom_i2c_writeReg(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, reg, value) }
    }

    /// Clocks, resets, ranges and powers the sensor up (ESP-IDF's install and enable steps).
    #[allow(unsafe_code)] // One raw field write, see the SAFETY comment.
    fn power_up() {
        let sens = SENS::regs();
        sens.sar_peri_clk_gate_conf()
            .modify(|_, w| w.tsens_clk_en().set_bit());
        sens.sar_peri_reset_conf()
            .modify(|_, w| w.sar_tsens_reset().set_bit());
        sens.sar_peri_reset_conf()
            .modify(|_, w| w.sar_tsens_reset().clear_bit());
        // Register 6 bits 3..0: the range DAC (ESP-IDF `I2C_SARADC_TSENS_DAC`).
        let dac = regi2c_read(TSENS_DAC_REG);
        regi2c_write(TSENS_DAC_REG, (dac & !TSENS_DAC_MASK) | RANGE_DAC);
        sens.sar_tsens_ctrl()
            .modify(|_, w| w.sar_tsens_power_up_force().set_bit());
        // SAFETY: `SAR_TSENS_XPD_FORCE` is a 2-bit field; 1 is the value ESP-IDF writes to force
        // the sensor's power on (`temperature_sensor_ll_enable(true)`).
        sens.sar_tsens_ctrl2()
            .modify(|_, w| unsafe { w.sar_tsens_xpd_force().bits(1) });
        sens.sar_tsens_ctrl()
            .modify(|_, w| w.sar_tsens_power_up().set_bit());
    }

    /// Powers the sensor down and gates its clock (ESP-IDF's disable and release steps).
    #[allow(unsafe_code)] // One raw field write, see the SAFETY comment.
    fn power_down() {
        let sens = SENS::regs();
        sens.sar_tsens_ctrl().modify(|_, w| {
            w.sar_tsens_power_up().clear_bit();
            w.sar_tsens_power_up_force().clear_bit()
        });
        // SAFETY: 0 releases the 2-bit `SAR_TSENS_XPD_FORCE` field (its reset value).
        sens.sar_tsens_ctrl2()
            .modify(|_, w| unsafe { w.sar_tsens_xpd_force().bits(0) });
        sens.sar_peri_clk_gate_conf()
            .modify(|_, w| w.tsens_clk_en().clear_bit());
    }

    /// One conversion: the raw output, or `None` if the sensor never reports ready.
    fn convert() -> Option<u8> {
        let sens = SENS::regs();
        sens.sar_tsens_ctrl()
            .modify(|_, w| w.sar_tsens_dump_out().set_bit());
        let mut polls = 0;
        while !sens.sar_tsens_ctrl().read().sar_tsens_ready().bit_is_set() {
            polls += 1;
            if polls >= READY_POLLS {
                sens.sar_tsens_ctrl()
                    .modify(|_, w| w.sar_tsens_dump_out().clear_bit());
                return None;
            }
        }
        let out = sens.sar_tsens_ctrl().read().sar_tsens_out().bits();
        sens.sar_tsens_ctrl()
            .modify(|_, w| w.sar_tsens_dump_out().clear_bit());
        Some(out)
    }

    /// The factory calibration, 0 on a chip whose eFuse block 2 has no calibration version.
    fn calibration() -> i16 {
        if read_field_le::<u8>(BLK_VERSION_MAJOR) == 0 {
            return 0;
        }
        calib_tenths(read_field_le::<u16>(TEMP_CALIB))
    }

    /// The MCU temperature in degrees Celsius, or `None` if it cannot be read.
    ///
    /// Blocks for about 0.35 ms with interrupts off (see the module notes). Call from thread mode.
    pub fn mcu_temperature_c() -> Option<f32> {
        let out = CriticalSectionMutex::new(()).lock(|_| {
            let test = regi2c_read(SAR_TEST_REG);
            let dac = regi2c_read(TSENS_DAC_REG);
            regi2c_write(SAR_TEST_REG, test & !ENT_TSENS);
            power_up();
            Delay::new().delay_micros(SETTLE_US);
            let out = convert();
            power_down();
            regi2c_write(TSENS_DAC_REG, dac);
            regi2c_write(SAR_TEST_REG, test);
            out
        })?;
        celsius(out, RANGE_OFFSET, calibration())
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn calibration_is_sign_and_magnitude() {
        assert_eq!(calib_tenths(0), 0);
        assert_eq!(calib_tenths(25), 25);
        assert_eq!(calib_tenths(0x100 | 25), -25);
        assert_eq!(calib_tenths(0xFF), 255);
        assert_eq!(calib_tenths(0x1FF), -255);
        // Bits above the 9-bit field are ignored.
        assert_eq!(calib_tenths(0xFE00 | 7), 7);
    }

    #[test]
    fn conversion_follows_esp_idf() {
        // 0.4386 * 100 - 20.52 = 23.34
        let c = celsius(100, 0, 0).expect("in range");
        assert!((c - 23.34).abs() < 0.01, "{c}");
        // The calibration is subtracted in tenths.
        let c = celsius(100, 0, 15).expect("in range");
        assert!((c - 21.84).abs() < 0.01, "{c}");
        let c = celsius(100, 0, -15).expect("in range");
        assert!((c - 24.84).abs() < 0.01, "{c}");
        // A range offset shifts by 27.88 per step.
        let c = celsius(100, -1, 0).expect("in range");
        assert!((c - 51.22).abs() < 0.01, "{c}");
    }

    #[test]
    fn out_of_range_is_not_believed() {
        // 0 reads -20.52: within range.
        assert!(celsius(0, 0, 0).is_some());
        // Far below the range.
        assert_eq!(celsius(0, 2, 255), None);
        // 255 at offset -2 is 147.0: above 125.
        assert_eq!(celsius(255, -2, 0), None);
        assert!(celsius(255, 0, 0).is_some());
    }
}
