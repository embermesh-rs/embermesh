//! The AXP2101 power chip (PMU) of the LilyGo T-Beam Supreme: what is written to it at boot and
//! at power-off, and its battery reading. The bus access is behind [`Registers`], so the host
//! tests run everything here against a register bank.
//!
//! The registers come from the AXP2101 datasheet V1.0 (section 6.13.2, "REG xx") and XPowersLib
//! 0.3.0 (`XPowersAXP2101.tpp`, `AXP2101Constants.h`), which MeshCore and Meshtastic use on this
//! board. Every value here is the same in both, except as noted at [`CHIP_ID`] and
//! [`battery_mv`].
//!
//! The rails keep their state across a reset of the ESP32-S3 (the PMU stays powered), so another
//! firmware may have left any of them on: the plan ([`INIT`]) sets each one it knows.
//!
//! | rail | feeds | here |
//! |---|---|---|
//! | DC1 | the ESP32-S3 itself | never switched off, voltage never written |
//! | ALDO3 | the LoRa radio | 3.3 V, on; off in deep sleep |
//! | ALDO2 | the clock chip; both references: the sensors cannot be reached without it | 3.3 V, on |
//! | ALDO1 | OLED, BME280, IMU, magnetometer (on shared bus lines) | 3.3 V, on |
//! | ALDO4, BLDO1, BLDO2 | GPS, SD card, header | off (unused) |
//! | DC3 | M.2 slot (both references; no schematic shows what else it may feed) | 3.3 V, on |
//! | DC2, DC4, DC5, DLDO1, DLDO2 | headers, not wired | off (unused) |
//!
//! DC1 shares its enable register (REG 80) with the other DC-DCs, and an I2C read has no
//! checksum. The code that runs here is powered by DC1, so it is on: [`apply`] always writes its
//! enable bit set, whatever was read.

use crate::pure::soft_i2c::{I2cError, Lines, SoftI2c};

/// The chip's 7-bit I2C address (datasheet: 0x68 to write, 0x69 to read; `AXP2101_SLAVE_ADDRESS`).
pub const ADDR: u8 = 0x34;
/// The chip-id register (`XPOWERS_AXP2101_IC_TYPE`). The datasheet V1.0 does not list it.
pub const REG_CHIP_ID: u8 = 0x03;
/// The AXP2101's chip id (`XPOWERS_AXP2101_CHIP_ID`), from XPowersLib only, as [`REG_CHIP_ID`].
pub const CHIP_ID: u8 = 0x4A;

/// REG 00, PMU status 1: bit 3 says that a battery is present.
const REG_STATUS1: u8 = 0x00;
const STATUS1_BATTERY_PRESENT: u8 = 1 << 3;
/// REG 18: charger, fuel gauge and watchdog enables; bit 1 charges the battery cell, bit 2 the
/// backup button cell.
const REG_CHARGE_GAUGE_WDT: u8 = 0x18;
/// REG 27: power-key times; bits 3:2 are how long a press takes to switch the board off.
const REG_KEY_LEVELS: u8 = 0x27;
/// REG 30: ADC channel enables; bit 0 the battery voltage, bit 1 the TS pin.
const REG_ADC_ENABLE: u8 = 0x30;
/// REG 34 (bits 13:8) and REG 35 (bits 7:0): the battery voltage, 1 mV a step.
const REG_VBAT_H: u8 = 0x34;
const REG_VBAT_L: u8 = 0x35;
/// REG 40 to 42: interrupt enables. REG 48 to 4A: interrupt status, cleared by writing ones.
const REG_IRQ_ENABLE: [u8; 3] = [0x40, 0x41, 0x42];
const REG_IRQ_STATUS: [u8; 3] = [0x48, 0x49, 0x4A];
/// REG 50: the TS (battery thermistor) pin.
const REG_TS_PIN: u8 = 0x50;
/// REG 62, bits 4:0: the constant charge current.
const REG_CHARGE_CURRENT: u8 = 0x62;
/// REG 64, bits 2:0: the charge voltage.
const REG_CHARGE_VOLTAGE: u8 = 0x64;
/// REG 68, bit 0: battery detection.
const REG_BATTERY_DETECT: u8 = 0x68;
/// REG 69: the charge LED.
const REG_CHARGE_LED: u8 = 0x69;
/// REG 80: the DC-DC enables, bit 0 DC1 (the ESP32-S3's supply) to bit 4 DC5; bits 5 and 6 are
/// DC-DC modes.
pub const REG_DCDC_ENABLE: u8 = 0x80;
/// REG 80, bit 0: DC1. Never in a [`Step`]'s mask; [`apply`] always writes it set.
pub const DC1_ENABLE: u8 = 1 << 0;
/// REG 82: DC1's voltage. Never written.
pub const REG_DC1_VOLTAGE: u8 = 0x82;
/// REG 80, bit 2: DC3.
const DC3_ENABLE: u8 = 1 << 2;
/// REG 84, bits 6:0: DC3's voltage (bit 7 is its voltage ramp control).
const REG_DC3_VOLTAGE: u8 = 0x84;
const DC3_VOLTAGE_MASK: u8 = 0x7F;
/// REG 90: the LDO enables. Bits 0 to 7: ALDO1, ALDO2, ALDO3, ALDO4, BLDO1, BLDO2, CPUSLDO,
/// DLDO1. (The datasheet's text for bit 4 says "aldo1" a second time; the order and XPowersLib
/// make it BLDO1.)
pub const REG_LDO_ENABLE: u8 = 0x90;
const ALDO1: u8 = 1 << 0;
const ALDO2: u8 = 1 << 1;
const ALDO3: u8 = 1 << 2;
const ALDO4: u8 = 1 << 3;
const BLDO1: u8 = 1 << 4;
const BLDO2: u8 = 1 << 5;
const DLDO1: u8 = 1 << 7;
/// REG 91, bit 0: DLDO2's enable.
const REG_LDO_ENABLE_2: u8 = 0x91;
/// REG 92 to 94, bits 4:0: the voltage of ALDO1 to ALDO3.
const REG_ALDO1_VOLTAGE: u8 = 0x92;
const REG_ALDO2_VOLTAGE: u8 = 0x93;
const REG_ALDO3_VOLTAGE: u8 = 0x94;
const ALDO_VOLTAGE_MASK: u8 = 0x1F;

/// The code of an ALDO voltage: 500 mV and 100 mV a step up to 3500 mV (REG 92 to 95;
/// `setALDO1Voltage` and the others). `None` for a voltage the LDO does not have.
pub const fn aldo_code(mv: u16) -> Option<u8> {
    if mv < 500 || mv > 3500 || !mv.is_multiple_of(100) {
        return None;
    }
    Some(((mv - 500) / 100) as u8)
}

/// 3.3 V on an ALDO.
const ALDO_3V3: u8 = match aldo_code(3300) {
    Some(code) => code,
    None => panic!("3300 mV is an ALDO voltage"),
};

/// The code of a DC3 voltage in its upper range: 88 for 1600 mV, then 100 mV a step up to
/// 3400 mV (REG 84; `setDC3Voltage`). `None` outside that range or between two steps.
const fn dc3_code(mv: u16) -> Option<u8> {
    if mv < 1600 || mv > 3400 || !mv.is_multiple_of(100) {
        return None;
    }
    Some(88 + ((mv - 1600) / 100) as u8)
}

/// 3.3 V on DC3.
const DC3_3V3: u8 = match dc3_code(3300) {
    Some(code) => code,
    None => panic!("3300 mV is a DC3 voltage"),
};

/// One change of a register: read it, replace the bits of `mask` with `value`, write it back.
/// Every other bit goes back as it was read, except DC1's enable ([`apply`]).
///
/// The fields are private, so every step has passed the checks of `step`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// The register.
    reg: u8,
    /// The bits that change.
    mask: u8,
    /// Their new value (no bit outside `mask`).
    value: u8,
}

const fn step(reg: u8, mask: u8, value: u8) -> Step {
    assert!(value & !mask == 0, "a value bit outside the mask");
    assert!(reg != REG_DC1_VOLTAGE, "DC1 feeds the ESP32-S3");
    assert!(
        reg != REG_DCDC_ENABLE || mask & DC1_ENABLE == 0,
        "DC1 feeds the ESP32-S3"
    );
    Step { reg, mask, value }
}

/// The boot plan, in order. Voltages come before the enables, so no rail comes up at a voltage
/// another firmware or the chip's own defaults left.
pub const INIT: &[Step] = &[
    // The voltages: 3.3 V, as MeshCore and Meshtastic set them.
    step(REG_ALDO3_VOLTAGE, ALDO_VOLTAGE_MASK, ALDO_3V3),
    step(REG_ALDO2_VOLTAGE, ALDO_VOLTAGE_MASK, ALDO_3V3),
    step(REG_ALDO1_VOLTAGE, ALDO_VOLTAGE_MASK, ALDO_3V3),
    step(REG_DC3_VOLTAGE, DC3_VOLTAGE_MASK, DC3_3V3),
    // The three used LDOs on, the unused ones off. CPUSLDO (bit 6) stays as it is: neither
    // reference touches it on this board.
    step(
        REG_LDO_ENABLE,
        ALDO1 | ALDO2 | ALDO3 | ALDO4 | BLDO1 | BLDO2 | DLDO1,
        ALDO1 | ALDO2 | ALDO3,
    ),
    step(REG_LDO_ENABLE_2, 1 << 0, 0),
    // DC3 on, DC2, DC4 and DC5 off; the mode bits stay as they are, DC1 is written on.
    step(REG_DCDC_ENABLE, 0b1_1110, DC3_ENABLE),
    // No interrupts (the IRQ line is not used), and none pending.
    step(REG_IRQ_ENABLE[0], 0xFF, 0),
    step(REG_IRQ_ENABLE[1], 0xFF, 0),
    step(REG_IRQ_ENABLE[2], 0xFF, 0),
    step(REG_IRQ_STATUS[0], 0xFF, 0xFF),
    step(REG_IRQ_STATUS[1], 0xFF, 0xFF),
    step(REG_IRQ_STATUS[2], 0xFF, 0xFF),
    // The board has no battery thermistor: the TS pin does not steer the charger (bit 4) and
    // gets no current (bits 3:2), and is not measured below. A floating TS pin would stop the
    // charging (`disableTSPinMeasure`).
    step(REG_TS_PIN, 0x1F, 0x10),
    // ADC: measure the battery voltage (bit 0), not the TS pin (bit 1).
    step(REG_ADC_ENABLE, 0b11, 0b01),
    // Battery detection on (the chip's default): the battery reading depends on it.
    step(REG_BATTERY_DETECT, 1 << 0, 1 << 0),
    // 500 mA charge current (code 0b01011) up to 4.2 V (code 0b011).
    step(REG_CHARGE_CURRENT, 0x1F, 0x0B),
    step(REG_CHARGE_VOLTAGE, 0x07, 0x03),
    // The cell charger on (bit 1, the chip's default: `enableCellbatteryCharge`), as another
    // firmware may have left it off; after the TS pin, current and voltage it runs with. No
    // charging of a backup button cell (bit 2, `disablePowerOutput(XPOWERS_VBACKUP)`).
    step(REG_CHARGE_GAUGE_WDT, 0b110, 0b010),
    // The charge LED follows the charger (`XPOWERS_CHG_LED_CTRL_CHG`: enabled, type A).
    step(REG_CHARGE_LED, 0x07, 0x01),
    // Holding the power key for 4 s switches the board off (`XPOWERS_POWEROFF_4S`).
    step(REG_KEY_LEVELS, 0b1100, 0),
];

/// The radio's rail (ALDO3) off, for deep sleep.
pub const RADIO_OFF: Step = step(REG_LDO_ENABLE, ALDO3, 0);

/// Access to the PMU's registers.
pub trait Registers {
    /// Reads the register `reg`.
    ///
    /// # Errors
    ///
    /// [`I2cError`] when the bus or the chip does not answer.
    fn read(&mut self, reg: u8) -> Result<u8, I2cError>;

    /// Writes `value` to the register `reg`.
    ///
    /// # Errors
    ///
    /// [`I2cError`] when the bus or the chip does not answer.
    fn write(&mut self, reg: u8, value: u8) -> Result<(), I2cError>;
}

impl<L: Lines> Registers for SoftI2c<L> {
    fn read(&mut self, reg: u8) -> Result<u8, I2cError> {
        self.read_reg(reg)
    }

    fn write(&mut self, reg: u8, value: u8) -> Result<(), I2cError> {
        self.write_reg(reg, value)
    }
}

/// Why the PMU was not set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// The chip id is not the AXP2101's: nothing was written.
    WrongChip(u8),
    /// The chip id could not be read: nothing was written.
    NoChip(I2cError),
    /// The step for this register failed: it may not have been written, and the ones after it
    /// were not.
    Step(u8, I2cError),
}

impl core::fmt::Display for InitError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WrongChip(id) => {
                write!(f, "chip id 0x{id:02x}, not an AXP2101; nothing written")
            }
            Self::NoChip(e) => write!(f, "no answer ({e:?}); nothing written"),
            Self::Step(reg, e) => write!(f, "stopped at register 0x{reg:02x} ({e:?})"),
        }
    }
}

/// Applies one [`Step`]. A write of REG 80 always has DC1 enabled: a misread 0 there would
/// otherwise switch the ESP32-S3 off.
///
/// # Errors
///
/// [`I2cError`]; nothing is written when the read fails.
pub fn apply(pmu: &mut impl Registers, step: Step) -> Result<(), I2cError> {
    let old = pmu.read(step.reg)?;
    let mut new = old & !step.mask | step.value;
    if step.reg == REG_DCDC_ENABLE {
        new |= DC1_ENABLE;
    }
    pmu.write(step.reg, new)
}

/// Checks the chip id, then applies [`INIT`]. Stops at the first error.
///
/// # Errors
///
/// [`InitError`].
pub fn init(pmu: &mut impl Registers) -> Result<(), InitError> {
    match pmu.read(REG_CHIP_ID) {
        Ok(CHIP_ID) => {}
        Ok(id) => return Err(InitError::WrongChip(id)),
        Err(e) => return Err(InitError::NoChip(e)),
    }
    for &s in INIT {
        apply(pmu, s).map_err(|e| InitError::Step(s.reg, e))?;
    }
    Ok(())
}

impl InitError {
    /// Whether the bus is kept after this error. After [`InitError::Step`] the chip id was right:
    /// the set-up is tried again ([`finish_init`]) and the radio's rail can still be switched off.
    /// A chip that did not identify itself as an AXP2101 is not touched again.
    pub const fn keeps_bus(self) -> bool {
        matches!(self, Self::Step(..))
    }
}

/// Runs [`init`] once unless `done` is set, and sets `done` when it succeeds. Returns whether
/// this call did that.
///
/// Repeating the plan does not interrupt a running radio: every step is a read-modify-write, no
/// step clears DC1's or ALDO3's enable, and a voltage already set is written unchanged.
pub fn finish_init(pmu: &mut impl Registers, done: &mut bool) -> bool {
    if *done {
        return false;
    }
    *done = init(pmu).is_ok();
    *done
}

/// How often [`init_with_retry`] tries [`init`].
pub const INIT_ATTEMPTS: u8 = 3;

/// [`init`], up to [`INIT_ATTEMPTS`] times with `pause` between two, so that one bus error or
/// misread chip id does not leave the board without a radio until the next reboot. The plan is
/// safe to repeat. An attempt that reads a wrong chip id writes nothing.
///
/// # Errors
///
/// [`InitError`] when every attempt failed: the last [`InitError::Step`] if an attempt got into
/// the plan (registers may have been written), else the last attempt's error.
pub fn init_with_retry(pmu: &mut impl Registers, mut pause: impl FnMut()) -> Result<(), InitError> {
    let mut result = init(pmu);
    for _ in 1..INIT_ATTEMPTS {
        let Err(before) = result else { break };
        pause();
        result = init(pmu).map_err(|now| match (before, now) {
            (InitError::Step(..), InitError::WrongChip(_) | InitError::NoChip(_)) => before,
            _ => now,
        });
    }
    result
}

/// Switches the radio's rail off ([`RADIO_OFF`]), trying once more after a bus error.
///
/// # Errors
///
/// [`I2cError`] when both tries failed.
pub fn radio_off(pmu: &mut impl Registers) -> Result<(), I2cError> {
    apply(pmu, RADIO_OFF).or_else(|_| apply(pmu, RADIO_OFF))
}

/// The highest battery voltage taken as a reading, mV (a cell is charged to 4.2 V).
const BATTERY_MAX_MV: u16 = 5000;

/// The voltage in REG 34 (`high`) and REG 35 (`low`), mV; `None` for no conversion yet (0) or a
/// value no cell has.
///
/// The datasheet gives REG 34 six value bits, XPowersLib's `getBattVoltage` takes five. They
/// differ only from 8192 mV up, which is refused here.
pub const fn decode_vbat(high: u8, low: u8) -> Option<u16> {
    let mv = ((high & 0x3F) as u16) << 8 | low as u16;
    if mv == 0 || mv > BATTERY_MAX_MV {
        None
    } else {
        Some(mv)
    }
}

/// The battery voltage in mV, or `None` when the PMU reports no battery (REG 00 bit 3) or has no
/// value yet.
///
/// The two halves are read one after the other; when the high one changed in between, both are
/// read once more, so a value is never put together from two conversions 256 mV apart.
///
/// # Errors
///
/// [`I2cError`] when the bus or the chip does not answer.
pub fn battery_mv(pmu: &mut impl Registers) -> Result<Option<u16>, I2cError> {
    if pmu.read(REG_STATUS1)? & STATUS1_BATTERY_PRESENT == 0 {
        return Ok(None);
    }
    let first = pmu.read(REG_VBAT_H)?;
    let mut low = pmu.read(REG_VBAT_L)?;
    let high = pmu.read(REG_VBAT_H)?;
    if high != first {
        low = pmu.read(REG_VBAT_L)?;
    }
    Ok(decode_vbat(high, low))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// A register bank that records every write and can fail at a given access.
    struct Bank {
        regs: [u8; 256],
        writes: Vec<(u8, u8)>,
        accesses: usize,
        fail_at: Option<usize>,
        /// This one access fails, the ones after it work again.
        fail_once: Option<usize>,
        /// Values the next reads of a register return instead of `regs`.
        queued: BTreeMap<u8, Vec<u8>>,
    }

    impl Bank {
        /// Every register but the chip id holds `fill`.
        fn new(fill: u8) -> Self {
            let mut regs = [fill; 256];
            regs[usize::from(REG_CHIP_ID)] = CHIP_ID;
            Self {
                regs,
                writes: Vec::new(),
                accesses: 0,
                fail_at: None,
                fail_once: None,
                queued: BTreeMap::new(),
            }
        }

        fn get(&self, reg: u8) -> u8 {
            self.regs[usize::from(reg)]
        }

        fn access(&mut self) -> Result<(), I2cError> {
            let n = self.accesses;
            self.accesses += 1;
            if self.fail_at.is_some_and(|at| n >= at) || self.fail_once == Some(n) {
                Err(I2cError::Nack)
            } else {
                Ok(())
            }
        }
    }

    impl Registers for Bank {
        fn read(&mut self, reg: u8) -> Result<u8, I2cError> {
            self.access()?;
            if let Some(q) = self.queued.get_mut(&reg)
                && !q.is_empty()
            {
                return Ok(q.remove(0));
            }
            Ok(self.get(reg))
        }

        fn write(&mut self, reg: u8, value: u8) -> Result<(), I2cError> {
            self.access()?;
            self.regs[usize::from(reg)] = value;
            self.writes.push((reg, value));
            Ok(())
        }
    }

    #[test]
    fn the_plan_is_the_reviewed_one() {
        // Spelled out in numbers, so a change of a constant shows here.
        let want = [
            (0x94, 0x1F, 0x1C),
            (0x93, 0x1F, 0x1C),
            (0x92, 0x1F, 0x1C),
            (0x84, 0x7F, 0x69),
            (0x90, 0xBF, 0x07),
            (0x91, 0x01, 0x00),
            (0x80, 0x1E, 0x04),
            (0x40, 0xFF, 0x00),
            (0x41, 0xFF, 0x00),
            (0x42, 0xFF, 0x00),
            (0x48, 0xFF, 0xFF),
            (0x49, 0xFF, 0xFF),
            (0x4A, 0xFF, 0xFF),
            (0x50, 0x1F, 0x10),
            (0x30, 0x03, 0x01),
            (0x68, 0x01, 0x01),
            (0x62, 0x1F, 0x0B),
            (0x64, 0x07, 0x03),
            (0x18, 0x06, 0x02),
            (0x69, 0x07, 0x01),
            (0x27, 0x0C, 0x00),
        ];
        let plan: Vec<_> = INIT.iter().map(|s| (s.reg, s.mask, s.value)).collect();
        assert_eq!(plan, want);
        assert_eq!(
            (RADIO_OFF.reg, RADIO_OFF.mask, RADIO_OFF.value),
            (0x90, 0x04, 0x00)
        );
    }

    #[test]
    fn only_the_masked_bits_change_whatever_was_there() {
        for fill in [0x00, 0xFF, 0xA5, 0x5A] {
            let mut b = Bank::new(fill);
            assert_eq!(init(&mut b), Ok(()));
            let written: Vec<u8> = b.writes.iter().map(|w| w.0).collect();
            let planned: Vec<u8> = INIT.iter().map(|s| s.reg).collect();
            assert_eq!(written, planned);
            for s in INIT {
                let dc1 = if s.reg == 0x80 { 0x01 } else { 0 };
                let want = fill & !s.mask | s.value | dc1;
                assert_eq!(b.get(s.reg), want, "0x{:02x}", s.reg);
            }
            for reg in 0..=255 {
                if reg != REG_CHIP_ID && !planned.contains(&reg) {
                    assert_eq!(b.get(reg), fill, "0x{reg:02x}");
                }
            }
        }
    }

    #[test]
    fn dc1_is_never_switched_off_whatever_is_read() {
        for fill in [0x00, 0xFF, 0x01, 0xFE] {
            let mut b = Bank::new(fill);
            init(&mut b).unwrap();
            apply(&mut b, RADIO_OFF).unwrap();
            let mut enables = 0;
            for &(reg, value) in &b.writes {
                assert_ne!(reg, REG_DC1_VOLTAGE);
                if reg == REG_DCDC_ENABLE {
                    enables += 1;
                    assert_eq!(value & 0x01, 0x01);
                    // The mode bits and the unknown one stay.
                    assert_eq!(value & 0xE0, fill & 0xE0);
                }
                if reg == REG_LDO_ENABLE {
                    // CPUSLDO.
                    assert_eq!(value & 0x40, fill & 0x40);
                }
            }
            assert_eq!(enables, 1);
        }
    }

    #[test]
    fn a_misread_zero_of_the_dcdc_enables_still_writes_dc1_on() {
        let mut b = Bank::new(0xFF);
        b.queued.insert(0x80, [0x00].into());
        init(&mut b).unwrap();
        assert!(b.writes.contains(&(0x80, 0x05)));
    }

    #[test]
    fn a_rail_gets_its_voltage_before_it_is_enabled() {
        let at = |reg| INIT.iter().position(|s| s.reg == reg).unwrap();
        for v in [REG_ALDO1_VOLTAGE, REG_ALDO2_VOLTAGE, REG_ALDO3_VOLTAGE] {
            assert!(at(v) < at(REG_LDO_ENABLE));
        }
        assert!(at(REG_DC3_VOLTAGE) < at(REG_DCDC_ENABLE));
        // The charger is enabled once it has its settings.
        for s in [REG_TS_PIN, REG_CHARGE_CURRENT, REG_CHARGE_VOLTAGE] {
            assert!(at(s) < at(REG_CHARGE_GAUGE_WDT));
        }
        // One step per register: no later step undoes an earlier one.
        for (i, a) in INIT.iter().enumerate() {
            assert!(INIT[i + 1..].iter().all(|b| b.reg != a.reg));
        }
    }

    #[test]
    fn a_wrong_or_missing_chip_gets_no_write() {
        for id in [0x00, 0xFF, 0x47, 0x4B] {
            let mut b = Bank::new(0);
            b.regs[usize::from(REG_CHIP_ID)] = id;
            assert_eq!(init(&mut b), Err(InitError::WrongChip(id)));
            assert!(b.writes.is_empty());
        }
        let mut b = Bank::new(0);
        b.fail_at = Some(0);
        assert_eq!(init(&mut b), Err(InitError::NoChip(I2cError::Nack)));
        assert!(b.writes.is_empty());
    }

    #[test]
    fn an_error_stops_the_plan_where_it_happens() {
        // Access 0 is the chip id; then a read and a write per step.
        for at in 1..=2 * INIT.len() {
            let mut b = Bank::new(0xFF);
            b.fail_at = Some(at);
            let s = (at - 1) / 2;
            assert_eq!(
                init(&mut b),
                Err(InitError::Step(INIT[s].reg, I2cError::Nack))
            );
            assert_eq!(b.writes.len(), s, "access {at}");
            assert_eq!(b.accesses, at + 1, "nothing after the failed access");
        }
    }

    #[test]
    fn the_radio_rail_alone_goes_off() {
        let mut b = Bank::new(0);
        init(&mut b).unwrap();
        assert_eq!(b.get(REG_LDO_ENABLE), ALDO1 | ALDO2 | ALDO3);
        b.writes.clear();
        apply(&mut b, RADIO_OFF).unwrap();
        assert_eq!(b.writes, [(REG_LDO_ENABLE, ALDO1 | ALDO2)]);
    }

    #[test]
    fn the_aldo_voltages_encode_as_the_datasheet() {
        assert_eq!(aldo_code(500), Some(0));
        assert_eq!(aldo_code(1800), Some(0x0D));
        assert_eq!(aldo_code(3300), Some(0x1C));
        assert_eq!(aldo_code(3500), Some(0x1E));
        for bad in [0, 400, 499, 3350, 3501, 3600, u16::MAX] {
            assert_eq!(aldo_code(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_dc3_voltages_encode_as_the_datasheet() {
        assert_eq!(dc3_code(1600), Some(0b101_1000));
        assert_eq!(dc3_code(1700), Some(0b101_1001));
        assert_eq!(dc3_code(3300), Some(0x69));
        assert_eq!(dc3_code(3400), Some(0x6A));
        for bad in [0, 1500, 1650, 3350, 3500, u16::MAX] {
            assert_eq!(dc3_code(bad), None, "{bad}");
        }
    }

    /// [`init_with_retry`] and the number of pauses it took.
    fn retried(b: &mut Bank) -> (Result<(), InitError>, u8) {
        let mut pauses = 0;
        let result = init_with_retry(b, || pauses += 1);
        (result, pauses)
    }

    #[test]
    fn one_failed_access_is_made_up_for() {
        // Every access of the first attempt: the chip id, then a read and a write per step.
        for at in 0..=2 * INIT.len() {
            let mut b = Bank::new(0);
            b.fail_once = Some(at);
            assert_eq!(retried(&mut b), (Ok(()), 1), "access {at}");
            for s in INIT {
                assert_eq!(b.get(s.reg) & s.mask, s.value, "0x{:02x}", s.reg);
            }
        }
        let mut b = Bank::new(0);
        b.queued.insert(REG_CHIP_ID, [0x00].into());
        assert_eq!(retried(&mut b), (Ok(()), 1));
        let mut b = Bank::new(0);
        assert_eq!(retried(&mut b), (Ok(()), 0));
    }

    #[test]
    fn a_bus_that_keeps_failing_is_given_up_on() {
        let mut b = Bank::new(0);
        b.fail_at = Some(0);
        assert_eq!(retried(&mut b), (Err(InitError::NoChip(I2cError::Nack)), 2));
        assert_eq!(b.accesses, 3);
        assert!(b.writes.is_empty());
        // Failing from the first step on: the later attempts get no chip id, and the error
        // still says that the plan was begun.
        let mut b = Bank::new(0);
        b.fail_at = Some(3);
        let stopped = InitError::Step(INIT[1].reg, I2cError::Nack);
        assert_eq!(retried(&mut b), (Err(stopped), 2));
        assert_eq!(b.writes.len(), 1);
    }

    #[test]
    fn a_wrong_chip_id_is_never_written_to_however_often_it_is_tried() {
        for id in [0x00, 0xFF, 0x47, 0x4B] {
            let mut b = Bank::new(0);
            b.regs[usize::from(REG_CHIP_ID)] = id;
            assert_eq!(retried(&mut b), (Err(InitError::WrongChip(id)), 2));
            assert_eq!(b.accesses, 3);
            assert!(b.writes.is_empty());
        }
    }

    #[test]
    fn only_a_begun_plan_keeps_the_bus() {
        assert!(InitError::Step(0x90, I2cError::Nack).keeps_bus());
        assert!(!InitError::NoChip(I2cError::Nack).keeps_bus());
        assert!(!InitError::WrongChip(0).keeps_bus());
    }

    #[test]
    fn the_plan_is_finished_later_and_only_once() {
        let mut b = Bank::new(0);
        let mut done = false;
        b.fail_at = Some(5);
        assert!(!finish_init(&mut b, &mut done));
        assert!(!done);
        b.fail_at = None;
        assert!(finish_init(&mut b, &mut done));
        assert!(done);
        for s in INIT {
            assert_eq!(b.get(s.reg) & s.mask, s.value, "0x{:02x}", s.reg);
        }
        let accesses = b.accesses;
        assert!(!finish_init(&mut b, &mut done));
        assert_eq!(b.accesses, accesses);
    }

    #[test]
    fn repeating_the_plan_keeps_the_radio_powered() {
        let mut b = Bank::new(0);
        init(&mut b).unwrap();
        let before = b.regs;
        b.writes.clear();
        init(&mut b).unwrap();
        assert_eq!(b.regs, before);
        for &(reg, value) in &b.writes {
            if reg == REG_LDO_ENABLE {
                assert_ne!(value & ALDO3, 0);
            }
            if reg == REG_DCDC_ENABLE {
                assert_ne!(value & DC1_ENABLE, 0);
            }
        }
    }

    #[test]
    fn the_radio_rail_off_is_tried_twice() {
        for at in 0..2 {
            let mut b = Bank::new(0xFF);
            b.fail_once = Some(at);
            assert_eq!(radio_off(&mut b), Ok(()));
            assert_eq!(b.get(REG_LDO_ENABLE), !ALDO3);
        }
        let mut b = Bank::new(0xFF);
        b.fail_at = Some(0);
        assert_eq!(radio_off(&mut b), Err(I2cError::Nack));
        assert_eq!(b.accesses, 2);
        assert!(b.writes.is_empty());
    }

    #[test]
    fn the_battery_voltage_decodes_in_millivolts() {
        assert_eq!(decode_vbat(0x10, 0x68), Some(4200));
        assert_eq!(decode_vbat(0x0E, 0x74), Some(3700));
        // The two top bits are not part of the value.
        assert_eq!(decode_vbat(0xC0 | 0x10, 0x68), Some(4200));
        assert_eq!(decode_vbat(0, 0), None);
        assert_eq!(decode_vbat(0x13, 0x88), Some(5000));
        assert_eq!(decode_vbat(0x13, 0x89), None);
        assert_eq!(decode_vbat(0x3F, 0xFF), None);
    }

    #[test]
    fn the_battery_is_read_only_when_present() {
        let mut b = Bank::new(0);
        b.regs[0x34] = 0x0E;
        b.regs[0x35] = 0x74;
        assert_eq!(battery_mv(&mut b), Ok(None));
        assert_eq!(b.accesses, 1);
        b.regs[0x00] = STATUS1_BATTERY_PRESENT;
        assert_eq!(battery_mv(&mut b), Ok(Some(3700)));
        assert!(b.writes.is_empty());
        for at in 0..4 {
            b.accesses = 0;
            b.fail_at = Some(at);
            assert_eq!(battery_mv(&mut b), Err(I2cError::Nack));
        }
    }

    #[test]
    fn a_carry_between_the_two_halves_is_read_again() {
        let mut b = Bank::new(0);
        b.regs[0x00] = STATUS1_BATTERY_PRESENT;
        // 0x0EFF, then 0x0F00: the first pair would read 0x0E00.
        b.queued.insert(0x34, [0x0E, 0x0F].into());
        b.queued.insert(0x35, [0x00, 0x01].into());
        assert_eq!(battery_mv(&mut b), Ok(Some(0x0F01)));
    }

    #[test]
    fn the_errors_say_whether_something_was_written() {
        use std::string::ToString;
        assert!(InitError::WrongChip(7).to_string().contains("0x07"));
        assert!(
            InitError::NoChip(I2cError::Stuck)
                .to_string()
                .contains("nothing written")
        );
        assert!(
            InitError::Step(0x90, I2cError::Nack)
                .to_string()
                .contains("0x90")
        );
    }
}
