//! The check every request to the handheld's web page passes before it is served.
//!
//! A request is served only when all three hold:
//!
//! - `Host` is the device's own IPv4 address, bare or with the page's port 80 spelled out
//!   (`192.168.4.1` or `192.168.4.1:80`). A name, even one resolving to the device, is refused:
//!   this stops DNS rebinding, where a page from another site reaches the device under its own
//!   name. Any other port is refused too: the page is only ever served on port 80.
//! - `Origin` is absent (a plain navigation) or exactly `http://<device address>`. A browser
//!   leaves the default port 80 out of an origin, so this is the page's own origin and nothing
//!   else; another site's script always sends its own.
//! - `X-EM-Token` reads as the window's code ([`super::code::matches`]: any case, hyphens
//!   ignored, Crockford's aliases), compared in constant time.
//!
//! The code is a secret: it is never logged or echoed, and an empty expected code refuses
//! everything (no window).

use core::fmt::Write as _;

use heapless::String;

/// Why a request was refused. The page answers every refusal alike; the variant is for tests
/// and counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateError {
    /// `Host` missing or not the device's address.
    Host,
    /// `Origin` present and not the device's own.
    Origin,
    /// Code missing, wrong, or no window.
    Token,
}

/// The request's headers the gate reads (each `None` when absent).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestHeaders<'a> {
    /// `Host`.
    pub host: Option<&'a str>,
    /// `Origin`.
    pub origin: Option<&'a str>,
    /// `X-EM-Token`.
    pub token: Option<&'a [u8]>,
}

impl core::fmt::Debug for RequestHeaders<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RequestHeaders")
            .field("host", &self.host)
            .field("origin", &self.origin)
            .field("token_len", &self.token.map(<[u8]>::len))
            .finish()
    }
}

/// Checks a request against the device's address `ip` and the window's code `expected` (its
/// canonical form, [`super::code::Code`]; empty while the window is closed).
pub fn check_request(
    req: &RequestHeaders<'_>,
    ip: [u8; 4],
    expected: &[u8],
) -> Result<(), GateError> {
    let mut addr = String::<15>::new();
    // Four octets with dots are at most 15 bytes.
    let _ = write!(addr, "{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
    if !host_ok(req.host.ok_or(GateError::Host)?, &addr) {
        return Err(GateError::Host);
    }
    if let Some(o) = req.origin
        && o.strip_prefix("http://") != Some(addr.as_str())
    {
        return Err(GateError::Origin);
    }
    let token = req.token.ok_or(GateError::Token)?;
    if !super::code::matches(token, expected) {
        return Err(GateError::Token);
    }
    Ok(())
}

/// `host` is `addr` or `addr:80`, the only port the page is served on.
fn host_ok(host: &str, addr: &str) -> bool {
    matches!(host.strip_prefix(addr), Some("" | ":80"))
}

/// Whether `a` equals `b`, in a time that depends only on the lengths: every byte of `b` is
/// compared whatever `a` holds.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = u8::from(a.len() != b.len());
    for (i, &y) in b.iter().enumerate() {
        let x = a.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    core::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::format;

    const IP: [u8; 4] = [192, 168, 4, 1];
    const TOKEN: &[u8] = b"K7QM2XPA";

    fn req<'a>(
        host: Option<&'a str>,
        origin: Option<&'a str>,
        token: Option<&'a [u8]>,
    ) -> RequestHeaders<'a> {
        RequestHeaders {
            host,
            origin,
            token,
        }
    }

    #[test]
    fn accepts_the_device_address_with_and_without_origin() {
        for host in ["192.168.4.1", "192.168.4.1:80"] {
            assert_eq!(
                check_request(&req(Some(host), None, Some(TOKEN)), IP, TOKEN),
                Ok(()),
                "{host}"
            );
        }
        let r = req(Some("192.168.4.1"), Some("http://192.168.4.1"), Some(TOKEN));
        assert_eq!(check_request(&r, IP, TOKEN), Ok(()));
    }

    #[test]
    fn refuses_other_hosts() {
        for host in [
            "",
            "evil.example",
            "192.168.4.10",
            "192.168.4.1.",
            "192.168.4.1:",
            "192.168.4.1:0",
            "192.168.4.1:8080",
            "192.168.4.1:65535",
            "192.168.4.1:080",
            "192.168.4.1:80 ",
            "192.168.4.1:65536",
            "192.168.4.1:123456",
            "192.168.4.1:80x",
            "192.168.4.1 ",
            " 192.168.4.1",
            "192.168.4.1@evil",
            "http://192.168.4.1",
            "192.168.004.001",
            "[::ffff:192.168.4.1]",
        ] {
            let r = req(Some(host), None, Some(TOKEN));
            assert_eq!(
                check_request(&r, IP, TOKEN),
                Err(GateError::Host),
                "{host:?}"
            );
        }
        assert_eq!(
            check_request(&req(None, None, Some(TOKEN)), IP, TOKEN),
            Err(GateError::Host)
        );
    }

    #[test]
    fn refuses_other_origins() {
        for origin in [
            "",
            "null",
            "http://evil.example",
            "https://192.168.4.1",
            // The default port is never part of a browser's origin, and no other port serves
            // the page.
            "http://192.168.4.1:80",
            "http://192.168.4.1:8080",
            "http://192.168.4.1/",
            "http://192.168.4.10",
            "HTTP://192.168.4.1",
        ] {
            let r = req(Some("192.168.4.1"), Some(origin), Some(TOKEN));
            assert_eq!(
                check_request(&r, IP, TOKEN),
                Err(GateError::Origin),
                "{origin:?}"
            );
        }
    }

    #[test]
    fn refuses_wrong_missing_or_unset_tokens() {
        let host = Some("192.168.4.1");
        let mut wrong = TOKEN.to_vec();
        wrong[7] = b'B';
        let short = &TOKEN[..7];
        let long = format!("{}X", core::str::from_utf8(TOKEN).unwrap());
        for t in [&wrong[..], short, long.as_bytes(), b"", b"K7QM-2XPU"] {
            assert_eq!(
                check_request(&req(host, None, Some(t)), IP, TOKEN),
                Err(GateError::Token)
            );
        }
        assert_eq!(
            check_request(&req(host, None, None), IP, TOKEN),
            Err(GateError::Token)
        );
        // No window: nothing passes, an empty code included.
        assert_eq!(
            check_request(&req(host, None, Some(b"")), IP, b""),
            Err(GateError::Token)
        );
        assert_eq!(
            check_request(&req(host, None, Some(TOKEN)), IP, b""),
            Err(GateError::Token)
        );
    }

    #[test]
    fn the_code_is_read_as_typed() {
        let host = Some("192.168.4.1");
        for t in [&b"k7qm-2xpa"[..], b"K7QM-2XPA", b"k7Qm2XpA"] {
            assert_eq!(check_request(&req(host, None, Some(t)), IP, TOKEN), Ok(()));
        }
    }

    #[test]
    fn the_host_is_checked_before_the_token() {
        let r = req(
            Some("evil.example"),
            Some("http://evil.example"),
            Some(b"x"),
        );
        assert_eq!(check_request(&r, IP, TOKEN), Err(GateError::Host));
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(ct_eq(b"", b""));
        assert!(!ct_eq(b"abd", b"abc"));
        assert!(!ct_eq(b"ab", b"abc"));
        assert!(!ct_eq(b"abcd", b"abc"));
        // A prefix padded with zeros is still a different length.
        assert!(!ct_eq(b"ab\0", b"ab"));
        assert!(!ct_eq(b"ab", b"ab\0"));
    }

    #[test]
    fn debug_hides_the_token() {
        let r = req(Some("192.168.4.1"), None, Some(TOKEN));
        let d = format!("{r:?}");
        assert!(
            !d.contains("K7QM") && d.contains("token_len: Some(8)"),
            "{d}"
        );
    }

    #[test]
    fn other_addresses() {
        let ip = [10, 0, 0, 255];
        let r = req(Some("10.0.0.255"), Some("http://10.0.0.255"), Some(TOKEN));
        assert_eq!(check_request(&r, ip, TOKEN), Ok(()));
        let r = req(Some("255.255.255.255:80"), None, Some(TOKEN));
        assert_eq!(check_request(&r, [255; 4], TOKEN), Ok(()));
    }
}
