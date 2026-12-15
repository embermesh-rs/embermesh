//! The handheld's OTA logic that needs no hardware (feature `handheld-ota`, the T-Deck): the
//! update URL and its redirects ([`url`]), the download's HTTP requests and response heads
//! ([`fetch`]), version order ([`version`]), what a package's
//! signature check means to the user ([`trust`]), the checks of a resumed download ([`resume`]),
//! the pause between flash writes ([`pacing`]), the stored settings file ([`config_file`]), the
//! web page's JSON replies ([`json`]), the web window's code ([`code`]), the web page's request
//! check ([`gate`]) and routes ([`web`]), the update state machine and its install rules
//! ([`controller`]), the WiFi manager's timers ([`wifi_policy`]), who may open and close the
//! hotspot ([`hotspot`]) and the controller as the on-device UI sees it ([`ui_view`], over
//! em-ui's update contract).
//!
//! Everything here reads untrusted input (a URL typed by the user, a server's headers, a
//! browser's request) and refuses what it does not fully understand: nothing is truncated,
//! guessed at or echoed back.

pub mod ble;
pub mod ble_writer;
pub mod code;
pub mod config_file;
pub mod controller;
pub mod fetch;
pub mod gate;
pub mod hotspot;
pub mod json;
pub mod pacing;
pub mod resume;
pub mod trust;
pub mod ui_view;
pub mod url;
pub mod version;
pub mod web;
pub mod wifi_policy;

/// Parses `s` as a strict unsigned decimal: one or more ASCII digits and nothing else (no sign,
/// no space, no `0x`), `None` on overflow of `u64`.
pub fn parse_decimal(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    s.iter().try_fold(0u64, |acc, &b| {
        if !b.is_ascii_digit() {
            return None;
        }
        acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))
    })
}

#[cfg(test)]
mod tests {
    use super::parse_decimal;

    #[test]
    fn decimals_are_strict() {
        assert_eq!(parse_decimal(b"0"), Some(0));
        assert_eq!(parse_decimal(b"007"), Some(7));
        assert_eq!(parse_decimal(b"1234567"), Some(1_234_567));
        assert_eq!(parse_decimal(b"18446744073709551615"), Some(u64::MAX));
        for bad in [
            &b""[..],
            b"18446744073709551616",
            b"99999999999999999999999",
            b"-1",
            b"+1",
            b" 1",
            b"1 ",
            b"0x10",
            b"1.0",
            b"\xd9\xa1",
        ] {
            assert_eq!(parse_decimal(bad), None, "{bad:?}");
        }
    }
}
