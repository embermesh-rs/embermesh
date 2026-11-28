//! The USB power sequence: when the HFXO is held and what the USB driver is told.
//!
//! The nRF52840 USB device needs the HFXO and a VBUS-detect notification in a fixed order. On a
//! cable insert the clock must run before the driver is told VBUS is there (it enables the USBD
//! and its pull-up then), and on a removal the driver is told first and the clock released after.
//! [`VbusTracker`] turns the `USBREGSTATUS` reading (the source of truth: the POWER events only
//! wake the task) into the steps of that sequence, so they can be tested on the host.

/// What `POWER.USBREGSTATUS` says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VbusState {
    /// `VBUSDETECT`: voltage on VBUS.
    pub detected: bool,
    /// `OUTPUTRDY`: the USB 3.3 V regulator output is ready.
    pub ready: bool,
}

/// What to do for one observation, in this order: take the HFXO and wait for it to run, tell the
/// driver `detected`, tell it `ready`, then release the HFXO.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VbusStep {
    /// Request the HFXO and wait until it runs, before anything else.
    pub hold_clock: bool,
    /// Report VBUS detected (`Some(true)`) or gone (`Some(false)`) to the USB driver.
    pub detected: Option<bool>,
    /// Report the USB regulator ready.
    pub ready: bool,
    /// Release the HFXO, after the driver was told VBUS is gone.
    pub release_clock: bool,
}

impl VbusStep {
    /// Nothing to do.
    pub const fn is_idle(&self) -> bool {
        !self.hold_clock && self.detected.is_none() && !self.ready && !self.release_clock
    }
}

/// Follows the VBUS state across observations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VbusTracker {
    detected: bool,
    ready: bool,
}

impl VbusTracker {
    /// A tracker that has seen no VBUS (the state the USB driver starts in).
    pub const fn new() -> Self {
        Self {
            detected: false,
            ready: false,
        }
    }

    /// Whether the HFXO is meant to be held now.
    pub const fn clock_held(&self) -> bool {
        self.detected
    }

    /// The steps for the reading `now`. Unchanged readings give an idle step, so a spurious or
    /// repeated event costs nothing. `ready` counts only while VBUS is present, and is reported
    /// once per detection.
    pub fn observe(&mut self, now: VbusState) -> VbusStep {
        let mut step = VbusStep::default();
        if now.detected != self.detected {
            self.detected = now.detected;
            self.ready = false;
            step.detected = Some(now.detected);
            if now.detected {
                step.hold_clock = true;
            } else {
                step.release_clock = true;
            }
        }
        if self.detected && now.ready && !self.ready {
            self.ready = true;
            step.ready = true;
        }
        step
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    const OFF: VbusState = VbusState {
        detected: false,
        ready: false,
    };
    const DET: VbusState = VbusState {
        detected: true,
        ready: false,
    };
    const RDY: VbusState = VbusState {
        detected: true,
        ready: true,
    };

    #[test]
    fn insert_holds_the_clock_first_then_reports_detected_then_ready() {
        let mut t = VbusTracker::new();
        assert!(t.observe(OFF).is_idle());
        let s = t.observe(DET);
        assert_eq!(
            s,
            VbusStep {
                hold_clock: true,
                detected: Some(true),
                ..VbusStep::default()
            }
        );
        assert!(t.clock_held());
        let s = t.observe(RDY);
        assert_eq!(
            s,
            VbusStep {
                ready: true,
                ..VbusStep::default()
            }
        );
    }

    #[test]
    fn a_reading_that_is_already_ready_reports_both_in_one_step() {
        // Booting with the cable in: VBUSDETECT and OUTPUTRDY are both set at the first look.
        let mut t = VbusTracker::new();
        let s = t.observe(RDY);
        assert!(s.hold_clock && s.detected == Some(true) && s.ready && !s.release_clock);
    }

    #[test]
    fn removal_reports_gone_then_releases_the_clock() {
        let mut t = VbusTracker::new();
        t.observe(RDY);
        let s = t.observe(OFF);
        assert_eq!(
            s,
            VbusStep {
                detected: Some(false),
                release_clock: true,
                ..VbusStep::default()
            }
        );
        assert!(!t.clock_held());
    }

    #[test]
    fn repeated_and_spurious_readings_are_idle() {
        let mut t = VbusTracker::new();
        t.observe(RDY);
        for _ in 0..5 {
            assert!(t.observe(RDY).is_idle());
            assert!(t.observe(DET).is_idle(), "ready dropping alone is ignored");
        }
        t.observe(OFF);
        for _ in 0..5 {
            assert!(t.observe(OFF).is_idle());
        }
    }

    #[test]
    fn ready_without_vbus_is_ignored() {
        let mut t = VbusTracker::new();
        let s = t.observe(VbusState {
            detected: false,
            ready: true,
        });
        assert!(s.is_idle());
    }

    #[test]
    fn twenty_insert_remove_cycles_balance_the_clock() {
        let mut t = VbusTracker::new();
        let (mut holds, mut releases) = (0u32, 0u32);
        for i in 0..20 {
            // Alternate how the regulator becomes ready: with the detection or after it.
            let seq: &[VbusState] = if i % 2 == 0 {
                &[RDY, OFF]
            } else {
                &[DET, RDY, OFF]
            };
            for &r in seq {
                let s = t.observe(r);
                holds += u32::from(s.hold_clock);
                releases += u32::from(s.release_clock);
                // The clock is held exactly while VBUS is present.
                assert_eq!(t.clock_held(), r.detected);
            }
        }
        assert_eq!((holds, releases), (20, 20));
        assert!(!t.clock_held());
    }

    #[test]
    fn a_cable_pulled_before_ready_still_releases() {
        let mut t = VbusTracker::new();
        assert!(t.observe(DET).hold_clock);
        let s = t.observe(OFF);
        assert!(s.release_clock && !s.ready);
        // And ready is reported again for the next insert.
        assert!(t.observe(RDY).ready);
    }
}
