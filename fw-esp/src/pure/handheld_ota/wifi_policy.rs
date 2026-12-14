//! The handheld WiFi manager's rules, apart from the radio: when the WiFi turns itself off and
//! which power saving it runs.
//!
//! Users of the WiFi (a download, the web page's window, an upload) take a hold while they need
//! it. With no hold, the WiFi turns off [`IDLE_OFF_MS`] after it was last asked for or the last
//! hold ended, whichever came later. With a hold the radio runs without modem sleep, for
//! throughput; without one, with the minimum modem sleep, as the other WiFi images run.

/// How long the WiFi stays on with no hold, in milliseconds (10 minutes).
pub const IDLE_OFF_MS: u64 = 10 * 60 * 1000;

/// The modem sleep the station runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerSave {
    /// No modem sleep (a hold is active).
    None,
    /// Modem sleep between beacons.
    Minimum,
}

/// The modem sleep for `holds` active holds.
pub const fn power_save(holds: u32) -> PowerSave {
    if holds > 0 {
        PowerSave::None
    } else {
        PowerSave::Minimum
    }
}

/// How long until the idle WiFi turns off, from `now`: `None` while a hold is active (no
/// timeout), `Some(0)` when it is due. `idle_since` is when the WiFi was last asked for or the
/// last hold ended. A clock that reads earlier than `idle_since` counts as no time passed.
pub const fn off_in_ms(holds: u32, idle_since: u64, now: u64) -> Option<u64> {
    if holds > 0 {
        return None;
    }
    let idle = now.saturating_sub(idle_since);
    Some(IDLE_OFF_MS.saturating_sub(idle))
}

/// Whether a stored SSID and PSK (lengths without their padding) can be joined at all: an SSID
/// of 1 to 32 bytes, and no PSK (an open network) or a WPA2 passphrase or hex key of 8 to 64
/// bytes. Anything else would only ever fail to join.
pub const fn creds_usable(ssid_len: usize, psk_len: usize) -> bool {
    matches!(ssid_len, 1..=32) && matches!(psk_len, 0 | 8..=64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usable_credentials() {
        assert!(creds_usable(1, 0));
        assert!(creds_usable(32, 8));
        assert!(creds_usable(5, 64));
        assert!(!creds_usable(0, 8));
        assert!(!creds_usable(33, 8));
        assert!(!creds_usable(5, 1));
        assert!(!creds_usable(5, 7));
        assert!(!creds_usable(5, 65));
    }

    #[test]
    fn holds_disable_modem_sleep() {
        assert_eq!(power_save(0), PowerSave::Minimum);
        assert_eq!(power_save(1), PowerSave::None);
        assert_eq!(power_save(u32::MAX), PowerSave::None);
    }

    #[test]
    fn turns_off_ten_minutes_after_the_last_use() {
        let t0 = 1_000_000;
        assert_eq!(off_in_ms(0, t0, t0), Some(600_000));
        assert_eq!(off_in_ms(0, t0, t0 + 599_999), Some(1));
        assert_eq!(off_in_ms(0, t0, t0 + 600_000), Some(0));
        assert_eq!(off_in_ms(0, t0, t0 + 10 * 600_000), Some(0));
    }

    #[test]
    fn never_while_held() {
        assert_eq!(off_in_ms(1, 0, u64::MAX), None);
        assert_eq!(off_in_ms(3, 0, 0), None);
    }

    #[test]
    fn a_clock_that_went_back_restarts_nothing_early() {
        assert_eq!(off_in_ms(0, 5000, 10), Some(IDLE_OFF_MS));
        assert_eq!(off_in_ms(0, u64::MAX, 0), Some(IDLE_OFF_MS));
    }
}
