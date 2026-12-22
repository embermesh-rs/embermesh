//! A small I2C master on two open-drain lines (bit-banged), for one device whose registers are one
//! byte wide: the T-Beam Supreme's power chip ([`crate::pure::axp2101`]).
//!
//! In software, not on the chip's I2C controller, because it must also work in the power-off's
//! critical section, must not hold a light-sleep wake lock or a gated clock between uses, and is
//! used for a millisecond every half minute. A transaction runs from its START to its STOP without
//! a break and every wait is bounded ([`STRETCH_HALF_BITS`]), so no call blocks for long.
//!
//! The lines are behind [`Lines`], so the host tests run the master against a simulated device.

/// The two bus lines and the bit clock. A line is only ever pulled low or released: the pull-up
/// raises it.
pub trait Lines {
    /// Releases SDA (`true`) or pulls it low.
    fn set_sda(&mut self, released: bool);
    /// Releases SCL (`true`) or pulls it low.
    fn set_scl(&mut self, released: bool);
    /// The level on SDA.
    fn sda(&mut self) -> bool;
    /// The level on SCL.
    fn scl(&mut self) -> bool;
    /// Waits half a bit time.
    fn half_bit(&mut self);
}

/// Why a transaction failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum I2cError {
    /// The device did not acknowledge a byte (no device at the address).
    Nack,
    /// A line stays low although this master released it (a short, no pull-up, or a device that
    /// does not let go).
    Stuck,
}

/// How long a device may hold SCL low, in half bit times.
pub const STRETCH_HALF_BITS: u16 = 100;
/// Clock pulses that free SDA from a device stopped in the middle of a byte (eight data bits and
/// the acknowledge).
pub const RECOVERY_CLOCKS: u8 = 9;

/// The master, for the device at one 7-bit address.
#[derive(Debug)]
pub struct SoftI2c<L> {
    lines: L,
    addr: u8,
}

impl<L: Lines> SoftI2c<L> {
    /// A master for the device at the 7-bit address `addr`. Releases both lines.
    pub fn new(mut lines: L, addr: u8) -> Self {
        lines.set_sda(true);
        lines.set_scl(true);
        Self { lines, addr }
    }

    /// Reads the register `reg`.
    ///
    /// # Errors
    ///
    /// [`I2cError`]; the bus is released either way.
    pub fn read_reg(&mut self, reg: u8) -> Result<u8, I2cError> {
        self.transaction(|bus| {
            bus.write_byte(bus.addr << 1)?;
            bus.write_byte(reg)?;
            bus.start()?;
            bus.write_byte(bus.addr << 1 | 1)?;
            bus.read_byte_nack()
        })
    }

    /// Writes `value` to the register `reg`.
    ///
    /// # Errors
    ///
    /// [`I2cError`]; the bus is released either way. After an error the register may or may not
    /// have changed.
    pub fn write_reg(&mut self, reg: u8, value: u8) -> Result<(), I2cError> {
        self.transaction(|bus| {
            bus.write_byte(bus.addr << 1)?;
            bus.write_byte(reg)?;
            bus.write_byte(value)
        })
    }

    /// Runs `body` between a START and a STOP. The STOP also follows an error in `body`, and its
    /// own failure counts only when `body` succeeded.
    fn transaction<T>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T, I2cError>,
    ) -> Result<T, I2cError> {
        self.free_bus()?;
        let result = self.start().and_then(|()| body(self));
        let stop = self.stop();
        result.and_then(|v| stop.map(|()| v))
    }

    /// Makes sure both lines are high. A device that a reset of this chip stopped in the middle
    /// of a read holds SDA low: it is clocked until it lets go ([`RECOVERY_CLOCKS`] at most).
    fn free_bus(&mut self) -> Result<(), I2cError> {
        self.lines.set_sda(true);
        self.release_scl()?;
        for _ in 0..RECOVERY_CLOCKS {
            if self.lines.sda() {
                break;
            }
            self.lines.set_scl(false);
            self.lines.half_bit();
            self.release_scl()?;
            self.lines.half_bit();
            if self.lines.sda() {
                // A START and STOP put the device back to idle.
                self.start()?;
                self.stop()?;
            }
        }
        if self.lines.sda() {
            Ok(())
        } else {
            Err(I2cError::Stuck)
        }
    }

    /// Releases SCL and waits until it is high (a device may stretch the clock).
    fn release_scl(&mut self) -> Result<(), I2cError> {
        self.lines.set_scl(true);
        for _ in 0..STRETCH_HALF_BITS {
            if self.lines.scl() {
                return Ok(());
            }
            self.lines.half_bit();
        }
        Err(I2cError::Stuck)
    }

    /// A START (or repeated START): SDA falls while SCL is high. Leaves SCL low.
    fn start(&mut self) -> Result<(), I2cError> {
        self.lines.set_sda(true);
        self.lines.half_bit();
        self.release_scl()?;
        self.lines.half_bit();
        self.lines.set_sda(false);
        self.lines.half_bit();
        self.lines.set_scl(false);
        Ok(())
    }

    /// A STOP: SDA rises while SCL is high. Releases both lines, also on an error.
    fn stop(&mut self) -> Result<(), I2cError> {
        self.lines.set_scl(false);
        self.lines.set_sda(false);
        self.lines.half_bit();
        let clock = self.release_scl();
        self.lines.half_bit();
        self.lines.set_sda(true);
        self.lines.half_bit();
        clock
    }

    /// One clock pulse with SDA as set; returns SDA's level while SCL is high.
    fn clock_bit(&mut self, sda: bool) -> Result<bool, I2cError> {
        self.lines.set_sda(sda);
        self.lines.half_bit();
        self.release_scl()?;
        self.lines.half_bit();
        let level = self.lines.sda();
        self.lines.set_scl(false);
        Ok(level)
    }

    /// Sends `byte`, most significant bit first, and checks the acknowledge.
    fn write_byte(&mut self, byte: u8) -> Result<(), I2cError> {
        for bit in (0..8).rev() {
            self.clock_bit(byte >> bit & 1 != 0)?;
        }
        if self.clock_bit(true)? {
            Err(I2cError::Nack)
        } else {
            Ok(())
        }
    }

    /// Reads one byte and does not acknowledge it, which ends the read.
    fn read_byte_nack(&mut self) -> Result<u8, I2cError> {
        let mut byte = 0;
        for _ in 0..8 {
            byte = byte << 1 | u8::from(self.clock_bit(true)?);
        }
        self.clock_bit(true)?;
        Ok(byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const ADDR: u8 = 0x34;

    /// What the simulated device does with the next clocks.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        Idle,
        /// Receives a byte: the address, the register or data.
        Rx,
        /// Acknowledges the byte just received.
        Ack,
        /// Sends the register's bits.
        Tx,
        /// Waits for the master's acknowledge.
        MasterAck,
    }

    /// A register device on the two lines, driven by the edges the master makes.
    struct Sim {
        regs: [u8; 256],
        master: (bool, bool),
        /// What the device does to SDA (`false`: pulls it low).
        device_sda: bool,
        /// SCL held low by the device: for this many reads, or for ever.
        stretch: u16,
        scl_stuck: bool,
        sda_stuck: bool,
        /// A device stopped in the middle of a byte: SDA low until this many more clocks.
        hung_clocks: u8,
        phase: Phase,
        shift: u8,
        bits: u8,
        /// Bytes received since the START.
        rx: Vec<u8>,
        reading: bool,
        pointer: u8,
        writes: Vec<(u8, u8)>,
        half_bits: u32,
    }

    impl Sim {
        fn new() -> Self {
            Self {
                regs: [0; 256],
                master: (true, true),
                device_sda: true,
                stretch: 0,
                scl_stuck: false,
                sda_stuck: false,
                hung_clocks: 0,
                phase: Phase::Idle,
                shift: 0,
                bits: 0,
                rx: Vec::new(),
                reading: false,
                pointer: 0,
                writes: Vec::new(),
                half_bits: 0,
            }
        }

        fn line_sda(&self) -> bool {
            self.master.0 && self.device_sda && !self.sda_stuck && self.hung_clocks == 0
        }

        fn begin_tx(&mut self) {
            self.phase = Phase::Tx;
            self.shift = self.regs[usize::from(self.pointer)];
            self.bits = 0;
            self.device_sda = self.shift & 0x80 != 0;
        }

        fn rising(&mut self) {
            match self.phase {
                Phase::Rx => {
                    self.shift = self.shift << 1 | u8::from(self.line_sda());
                    self.bits += 1;
                }
                Phase::MasterAck if self.line_sda() => self.phase = Phase::Idle,
                _ => {}
            }
        }

        fn falling(&mut self) {
            self.hung_clocks = self.hung_clocks.saturating_sub(1);
            match self.phase {
                Phase::Rx if self.bits == 8 => {
                    let byte = self.shift;
                    if self.rx.is_empty() && byte >> 1 != ADDR {
                        self.phase = Phase::Idle;
                        return;
                    }
                    match self.rx.len() {
                        0 => self.reading = byte & 1 != 0,
                        1 => self.pointer = byte,
                        _ => {
                            self.regs[usize::from(self.pointer)] = byte;
                            self.writes.push((self.pointer, byte));
                        }
                    }
                    self.rx.push(byte);
                    self.device_sda = false;
                    self.phase = Phase::Ack;
                }
                Phase::Ack => {
                    self.device_sda = true;
                    (self.shift, self.bits) = (0, 0);
                    if self.reading {
                        self.begin_tx();
                    } else {
                        self.phase = Phase::Rx;
                    }
                }
                Phase::Tx => {
                    self.bits += 1;
                    if self.bits == 8 {
                        self.device_sda = true;
                        self.phase = Phase::MasterAck;
                    } else {
                        self.device_sda = self.shift << self.bits & 0x80 != 0;
                    }
                }
                _ => {}
            }
        }
    }

    impl Lines for Sim {
        fn set_sda(&mut self, released: bool) {
            let before = self.line_sda();
            self.master.0 = released;
            let after = self.line_sda();
            if self.master.1 && before != after {
                if after {
                    self.phase = Phase::Idle;
                } else {
                    self.phase = Phase::Rx;
                    (self.shift, self.bits, self.reading) = (0, 0, false);
                    self.rx.clear();
                }
            }
        }

        fn set_scl(&mut self, released: bool) {
            let was = self.master.1;
            self.master.1 = released;
            if released && !was {
                self.rising();
            } else if !released && was {
                self.falling();
            }
        }

        fn sda(&mut self) -> bool {
            self.line_sda()
        }

        fn scl(&mut self) -> bool {
            if self.stretch > 0 {
                self.stretch -= 1;
                return false;
            }
            self.master.1 && !self.scl_stuck
        }

        fn half_bit(&mut self) {
            self.half_bits += 1;
        }
    }

    fn bus() -> SoftI2c<Sim> {
        SoftI2c::new(Sim::new(), ADDR)
    }

    fn released(b: &SoftI2c<Sim>) -> bool {
        b.lines.master == (true, true)
    }

    #[test]
    fn every_byte_value_survives_a_write_and_a_read() {
        let mut b = bus();
        for v in 0..=255u8 {
            let reg = v.wrapping_mul(37);
            assert_eq!(b.write_reg(reg, v), Ok(()));
            assert_eq!(b.lines.writes.last(), Some(&(reg, v)));
            assert_eq!(b.read_reg(reg), Ok(v));
            assert!(released(&b));
        }
        assert_eq!(b.lines.writes.len(), 256);
    }

    #[test]
    fn a_missing_device_is_a_nack_and_frees_the_bus() {
        let mut b = SoftI2c::new(Sim::new(), 0x35);
        assert_eq!(b.read_reg(3), Err(I2cError::Nack));
        assert_eq!(b.write_reg(3, 1), Err(I2cError::Nack));
        assert!(b.lines.writes.is_empty());
        assert!(released(&b));
    }

    #[test]
    fn a_stuck_line_ends_in_bounded_time() {
        for sda in [true, false] {
            let mut b = bus();
            b.lines.sda_stuck = sda;
            b.lines.scl_stuck = !sda;
            assert_eq!(b.read_reg(3), Err(I2cError::Stuck));
            assert_eq!(b.write_reg(3, 1), Err(I2cError::Stuck));
            assert!(b.lines.half_bits <= 4 * u32::from(STRETCH_HALF_BITS));
            assert!(b.lines.writes.is_empty());
            assert!(released(&b));
        }
    }

    #[test]
    fn a_short_clock_stretch_is_waited_for() {
        let mut b = bus();
        b.lines.regs[5] = 0xA7;
        b.lines.stretch = STRETCH_HALF_BITS - 1;
        assert_eq!(b.read_reg(5), Ok(0xA7));
        b.lines.stretch = STRETCH_HALF_BITS;
        assert_eq!(b.read_reg(5), Err(I2cError::Stuck));
    }

    #[test]
    fn a_device_stopped_in_the_middle_of_a_byte_is_clocked_free() {
        for clocks in 1..=RECOVERY_CLOCKS {
            let mut b = bus();
            b.lines.regs[9] = 0x5A;
            b.lines.hung_clocks = clocks;
            assert_eq!(b.read_reg(9), Ok(0x5A), "{clocks}");
            assert!(b.lines.writes.is_empty());
        }
        let mut b = bus();
        b.lines.hung_clocks = RECOVERY_CLOCKS + 1;
        assert_eq!(b.read_reg(9), Err(I2cError::Stuck));
    }

    #[test]
    fn a_transaction_is_short() {
        // 39 bits with the START, repeated START and STOP: under a millisecond at 5 us a half bit.
        let mut b = bus();
        b.read_reg(0).unwrap();
        assert!(b.lines.half_bits < 100, "{}", b.lines.half_bits);
    }
}
