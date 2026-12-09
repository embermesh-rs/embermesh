//! The T-Deck's display backlight (GPIO42): a single-wire 16-step pulse dimmer (the LilyGo
//! examples' `setBrightness`).
//!
//! The driver chip counts pulses: held low for 3 ms it switches off; from off, a high level
//! turns it on at full brightness (step 16) after about 30 us; each low/high pulse then moves it
//! one step down, wrapping from step 1 back to 16. So a change from step `from` to step `to`
//! takes `(16 + from - to) % 16` pulses. The pulses are about a microsecond each and are sent with
//! interrupts held off (a low level stretched past the off time would switch the chip off), so
//! even a change that wraps through the dim steps takes a few microseconds and never shows.
//!
//! The brightness setting (10-100 %) maps to steps 2-16; nothing above 0 % is ever darker than
//! step 1. Plain high, with no pulse, is full brightness.
//!
//! The step arithmetic is plain code at the top of this file, so the host tests compile it.

/// Steps of the dimmer.
pub(crate) const STEPS: u8 = 16;

/// The dimmer step (1..=16) for a brightness in %: rounded, at least step 1.
pub(crate) fn step_of(pct: u8) -> u8 {
    let s = (u16::from(pct.min(100)) * u16::from(STEPS) + 50) / 100;
    // At most 16, so it fits.
    (s as u8).clamp(1, STEPS)
}

/// How long the pin must stay low for the chip to count as off, us.
pub(crate) const OFF_US: u64 = 3_000;

/// What remains of the off time `elapsed_us` after the pin went low, us: the chip reads a high
/// level before then as one more pulse, not as a start from off at full brightness.
pub(crate) fn off_wait_us(elapsed_us: u64) -> u32 {
    // At most OFF_US, so it fits.
    OFF_US.saturating_sub(elapsed_us) as u32
}

/// Pulses that move the dimmer from step `from` to step `to` (both 1..=16).
pub(crate) fn pulses(from: u8, to: u8) -> u8 {
    (STEPS + from - to) % STEPS
}

#[cfg(target_os = "none")]
pub use hw::Backlight;

#[cfg(target_os = "none")]
mod hw {
    use embassy_sync::blocking_mutex::raw::{CriticalSectionRawMutex, RawMutex};
    use embassy_time::Instant;
    use esp_hal::delay::Delay;
    use esp_hal::gpio::Output;

    use super::{STEPS, off_wait_us, pulses, step_of};

    /// The backlight pin and the step it shows (0: off).
    pub struct Backlight {
        pin: Output<'static>,
        step: u8,
        /// When the pin last went low to switch off.
        off_at: Instant,
    }

    impl core::fmt::Debug for Backlight {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("Backlight")
                .field("step", &self.step)
                .finish()
        }
    }

    impl Backlight {
        /// Takes the pin, which must be low (off).
        pub fn new(pin: Output<'static>) -> Self {
            Backlight {
                pin,
                step: 0,
                off_at: Instant::now(),
            }
        }

        /// Off: the pin held low (the chip switches off after 3 ms low). Notes when it went low;
        /// calls while already off change nothing.
        pub fn off(&mut self) {
            if self.step != 0 {
                self.pin.set_low();
                self.step = 0;
                self.off_at = Instant::now();
            }
        }

        /// On at `pct` % (10-100; lower values give the lowest step). Does nothing when already
        /// there.
        pub fn set_pct(&mut self, pct: u8) {
            let to = step_of(pct);
            if self.step == to {
                return;
            }
            let delay = Delay::new();
            if self.step == 0 {
                // From off: the chip must have seen its full off time first (else the high
                // level is read as a pulse). A busy wait of at most 3 ms, with interrupts on.
                let wait = off_wait_us(self.off_at.elapsed().as_micros());
                if wait > 0 {
                    delay.delay_micros(wait);
                }
                // High turns it on at full brightness.
                self.pin.set_high();
                delay.delay_micros(30);
                self.step = STEPS;
            }
            let n = pulses(self.step, to);
            // Interrupts held off for at most 16 short pulses (about 32 us): a low level must not
            // be stretched towards the chip's 3 ms off time.
            let cs = CriticalSectionRawMutex::new();
            cs.lock(|| {
                for _ in 0..n {
                    self.pin.set_low();
                    delay.delay_micros(1);
                    self.pin.set_high();
                    delay.delay_micros(1);
                }
            });
            self.step = to;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_maps_to_steps_with_a_floor_of_one() {
        assert_eq!(step_of(100), 16);
        assert_eq!(step_of(50), 8);
        assert_eq!(step_of(10), 2);
        assert_eq!(step_of(0), 1, "never fully dark while on");
        assert_eq!(step_of(255), 16);
        // Every 10 % step of the setting is a distinct dimmer step.
        let steps: std::vec::Vec<u8> = (1..=10).map(|t| step_of(t * 10)).collect();
        assert!(steps.windows(2).all(|w| w[0] < w[1]), "{steps:?}");
    }

    #[test]
    fn a_start_from_off_waits_out_the_off_time() {
        assert_eq!(off_wait_us(0), 3_000);
        assert_eq!(off_wait_us(1_200), 1_800);
        assert_eq!(off_wait_us(2_999), 1);
        assert_eq!(off_wait_us(3_000), 0);
        assert_eq!(off_wait_us(u64::MAX), 0);
    }

    #[test]
    fn pulses_step_down_and_wrap_to_step_up() {
        assert_eq!(pulses(16, 16), 0);
        assert_eq!(pulses(16, 8), 8);
        assert_eq!(pulses(8, 2), 6);
        // Up goes round through step 1 to 16.
        assert_eq!(pulses(8, 16), 8);
        assert_eq!(pulses(2, 3), 15);
        assert_eq!(pulses(1, 16), 1);
        for from in 1..=STEPS {
            for to in 1..=STEPS {
                let n = pulses(from, to);
                assert!(n < STEPS);
                // Simulate the chip: each pulse one step down, 1 wraps to 16.
                let mut s = from;
                for _ in 0..n {
                    s = if s == 1 { STEPS } else { s - 1 };
                }
                assert_eq!(s, to, "{from} -> {to}");
            }
        }
    }
}
