//! Whether a server node with a low battery stays down at a boot (the low-battery mode of the
//! repeater, the room server and the sensor).
//!
//! A hibernating ESP32-S3 is in deep sleep, and its timer always ends that sleep: each wake is a
//! whole boot, which decides again here, before the radio and the WiFi start.

use embermesh::ext::low_batt::{Limits, hibernate_at_boot};

/// What this boot knows before it reads the battery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// The low-battery mode is on.
    pub on: bool,
    /// This boot runs the OTA mode: somebody is at the node.
    pub ota_mode: bool,
    /// A press of the wake button ended the deep sleep. It starts the node once, so that a node
    /// can always be reached on the spot. While it runs, the role checks the battery as usual.
    pub button: bool,
    /// The node was hibernating, or went down to hibernate.
    pub was_hibernating: bool,
}

impl Facts {
    /// Whether the battery has a say at this boot.
    pub const fn asks_battery(&self) -> bool {
        self.on && !self.ota_mode && !self.button
    }

    /// Whether to go (back) to sleep, with `cell_mv` the battery's voltage per cell (0 for no
    /// reading, which always starts the node) and `usb_host` whether a USB host is on the bus.
    pub const fn sleep(&self, cell_mv: u16, usb_host: bool, lim: &Limits) -> bool {
        self.asks_battery() && !usb_host && hibernate_at_boot(cell_mv, lim, self.was_hibernating)
    }
}

/// Whether the USB start-of-frame counter shows a host: it moves every millisecond while a host
/// has the bus up, and stands still without one.
pub const fn host_seen(first: u16, later: u16) -> bool {
    first != later
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    const LIM: Limits = Limits::DEFAULT;

    #[test]
    fn truth_table() {
        for bits in 0..32u8 {
            let bit = |n: u8| bits & (1 << n) != 0;
            let f = Facts {
                on: bit(0),
                ota_mode: bit(1),
                button: bit(2),
                was_hibernating: bit(3),
            };
            let host = bit(4);
            let asks = bit(0) && !bit(1) && !bit(2);
            assert_eq!(f.asks_battery(), asks, "{f:?}");
            for (mv, low, below_resume) in [
                // No reading, or a floating pad: the node starts, whatever it did before.
                (0, false, false),
                (1999, false, false),
                (2000, true, true),
                (3199, true, true),
                (3200, false, true),
                (3599, false, true),
                (3600, false, false),
                (4200, false, false),
                (u16::MAX, false, false),
            ] {
                let expected = asks && !host && if f.was_hibernating { below_resume } else { low };
                assert_eq!(f.sleep(mv, host, &LIM), expected, "{f:?} {host} {mv}");
            }
        }
    }

    #[test]
    fn a_fresh_node_never_sleeps() {
        assert!(!Facts::default().sleep(3000, false, &LIM));
    }

    #[test]
    fn a_moving_counter_is_a_host_across_its_wrap() {
        assert!(!host_seen(0, 0) && !host_seen(0x7FF, 0x7FF));
        assert!(host_seen(1, 2) && host_seen(0x7FF, 0));
    }
}
