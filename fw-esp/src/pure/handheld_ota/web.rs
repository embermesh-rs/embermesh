//! The handheld's web page on its WiFi address: which request goes where, and what each
//! refusal answers.
//!
//! The request head is parsed by [`crate::pure::http::parse_head`] (strict, bounded); this
//! module reads the few extra headers the page's routes need ([`Extra::read`]: `Host`, `Origin`,
//! `X-EM-Token`, `X-Content-Length`, each at most once) and routes ([`route`]):
//!
//! | request | answer |
//! |---|---|
//! | `GET /u`, `GET /update` | the page (no code: the page reads it from the address's fragment, or asks for it) |
//! | `GET /api/info` | the device's facts |
//! | `POST /api/check` | a 160-byte package header, with `X-Content-Length` the whole package's length |
//! | `POST /upload` | the whole package as the body |
//! | `GET /api/status` | the update's state |
//!
//! Every route but the page passes [`super::gate::check_request`] first, and is refused with
//! 403 while the upload window is closed. The 403's text tells the page which it was: another
//! host or origin ([`FORBIDDEN`]), a wrong or missing code ([`WRONG_CODE`]), or a closed window
//! ([`CLOSED`], [`NETWORK_LOCKED_OUT`]), or an address refused after too many wrong codes
//! ([`LOCKED_OUT`]). Wrong codes are counted per client address and in all ([`Lockout`]): an
//! address is refused after [`MAX_WRONG_CODES`], and the window closes after
//! [`MAX_TOTAL_WRONG_CODES`] from all addresses together. A known path with another method is 405, so a browser's CORS preflight
//! (`OPTIONS`) is refused, and no response carries an `Access-Control-Allow-*` header. Unknown
//! paths are 404. Neither counts as a wrong code, nor does loading the page. No reply echoes
//! anything a client sent: every body is a fixed text or JSON written from typed values.

use crate::pure::http::{Head, Method};

use super::gate::{GateError, RequestHeaders, check_request};
use super::json::Reason;
use super::parse_decimal;

/// Bytes of a package header (`/api/check`'s whole body).
pub const PACKAGE_HEADER: u32 = 160;

/// The extra headers the routes read, borrowed from the head.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Extra<'a> {
    /// `Host`.
    pub host: Option<&'a str>,
    /// `Origin`.
    pub origin: Option<&'a str>,
    /// `X-EM-Token`.
    pub token: Option<&'a [u8]>,
    /// `X-Content-Length`, as sent.
    pub x_content_length: Option<&'a str>,
}

impl core::fmt::Debug for Extra<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Extra")
            .field("host", &self.host)
            .field("origin", &self.origin)
            .field("token_len", &self.token.map(<[u8]>::len))
            .field("x_content_length", &self.x_content_length)
            .finish()
    }
}

/// A header the routes read appeared twice: the request is refused (two parsers could read it
/// differently).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Duplicate;

impl<'a> Extra<'a> {
    /// Reads the headers from `head`, the bytes of a head [`crate::pure::http::parse_head`]
    /// accepted (so ASCII, CRLF lines, `name: value`).
    ///
    /// # Errors
    ///
    /// [`Duplicate`].
    pub fn read(head: &'a [u8]) -> Result<Self, Duplicate> {
        let mut out = Extra::default();
        let text = core::str::from_utf8(head).map_err(|_| Duplicate)?;
        // The request line first, then one header per line, then the blank line.
        for line in text.split("\r\n").skip(1) {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim_matches([' ', '\t']);
            let slot = if name.eq_ignore_ascii_case("host") {
                &mut out.host
            } else if name.eq_ignore_ascii_case("origin") {
                &mut out.origin
            } else if name.eq_ignore_ascii_case("x-content-length") {
                &mut out.x_content_length
            } else if name.eq_ignore_ascii_case("x-em-token") {
                if out.token.replace(value.as_bytes()).is_some() {
                    return Err(Duplicate);
                }
                continue;
            } else {
                continue;
            };
            if slot.replace(value).is_some() {
                return Err(Duplicate);
            }
        }
        Ok(out)
    }

    fn gate(&self) -> RequestHeaders<'a> {
        RequestHeaders {
            host: self.host,
            origin: self.origin,
            token: self.token,
        }
    }
}

/// What to do with a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// `200` with the page.
    Page,
    /// `200` with `/api/info`.
    Info,
    /// Check the 160-byte header in the body, for a package of `total` bytes.
    Check {
        /// The whole package's length (`X-Content-Length`).
        total: u32,
    },
    /// Take an upload of `content_len` bytes (header and image).
    Upload {
        /// The request's `Content-Length`.
        content_len: u32,
    },
    /// `200` with `/api/status`.
    Status,
    /// Answer `status` with the plain-text `body` and close.
    Reject {
        /// The HTTP status.
        status: u16,
        /// The response body.
        body: &'static str,
    },
}

const fn reject(status: u16, body: &'static str) -> Route {
    Route::Reject { status, body }
}

/// The answer to a request from another host or origin.
pub const FORBIDDEN: Route = reject(403, "Forbidden");
/// The answer to a request with a wrong or missing code while the window is open. The page
/// asks for the code again when it reads this text.
pub const WRONG_CODE: Route = reject(403, "Wrong code");
/// The answer to a request while the window is closed. The page shows the window as closed
/// when it reads this text.
pub const CLOSED: Route = reject(403, "Upload window closed");
/// The answer to every gated request from an address that sent [`MAX_WRONG_CODES`] wrong
/// codes in this window ([`Lockout`]). The window stays open for every other address; the
/// page asks for a new window's code.
pub const LOCKED_OUT: Route = reject(403, "Locked out: too many wrong codes from this address");
/// The answer once the window has seen [`MAX_TOTAL_WRONG_CODES`] wrong codes from all
/// addresses together ([`Lockout`]): it closes (after an upload already running ends). The
/// page says someone on the network may be trying codes.
pub const NETWORK_LOCKED_OUT: Route = reject(
    403,
    "Upload window closed: too many wrong codes on this network",
);

/// Wrong or missing codes from one address per window before that address is refused. With
/// 40-bit codes, even [`MAX_TOTAL_WRONG_CODES`] guesses in a window give an attacker about one
/// chance in 2^35.7 per window, and every window needs the user to open it on the device.
pub const MAX_WRONG_CODES: u8 = 5;
/// Wrong or missing codes per window, from all addresses together, before the window closes.
pub const MAX_TOTAL_WRONG_CODES: u8 = 20;
/// Addresses whose wrong codes are counted one by one. A wrong code from a further address
/// counts against [`MAX_TOTAL_WRONG_CODES`] only.
pub const LOCKOUT_SLOTS: usize = 8;

/// One address's wrong codes in a window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Slot {
    ip: [u8; 4],
    wrong: u8,
}

/// Where an address stands in a window ([`Lockout::standing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Its requests are checked against the code.
    Open,
    /// It sent [`MAX_WRONG_CODES`] wrong codes: refused with [`LOCKED_OUT`].
    AddressOut,
    /// The window reached [`MAX_TOTAL_WRONG_CODES`]: everyone is refused with
    /// [`NETWORK_LOCKED_OUT`].
    WindowOut,
}

/// The wrong codes of one window, per client address and in all (a fixed table, no heap).
///
/// Only requests that went through the gate with the right host and origin and the wrong code
/// (or none) count: the page itself, 404s and 405s never do, and neither does a request from
/// an address that is already refused (it is not checked against the code, so it is no guess).
/// Each of the first [`LOCKOUT_SLOTS`] addresses with a wrong code gets a slot; its
/// [`MAX_WRONG_CODES`]th wrong code refuses that address for the rest of the window. Further
/// addresses count against the window's total only. The [`MAX_TOTAL_WRONG_CODES`]th wrong code
/// closes the window for everyone, so one address alone can never close it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lockout {
    slots: [Slot; LOCKOUT_SLOTS],
    used: u8,
    total: u8,
}

impl Lockout {
    /// A window with no wrong codes yet.
    pub const fn new() -> Self {
        Self {
            slots: [Slot {
                ip: [0; 4],
                wrong: 0,
            }; LOCKOUT_SLOTS],
            used: 0,
            total: 0,
        }
    }

    /// Wrong codes so far, from all addresses.
    pub const fn wrong(&self) -> u8 {
        self.total
    }

    /// Wrong codes so far from `ip` (0 when it has no slot).
    pub fn wrong_from(&self, ip: [u8; 4]) -> u8 {
        self.slot(ip).map_or(0, |s| s.wrong)
    }

    /// The window has seen [`MAX_TOTAL_WRONG_CODES`] wrong codes: route nothing more against
    /// its code.
    pub const fn tripped(&self) -> bool {
        self.total >= MAX_TOTAL_WRONG_CODES
    }

    /// Where `ip` stands.
    pub fn standing(&self, ip: [u8; 4]) -> Standing {
        if self.tripped() {
            Standing::WindowOut
        } else if self.wrong_from(ip) >= MAX_WRONG_CODES {
            Standing::AddressOut
        } else {
            Standing::Open
        }
    }

    fn slot(&self, ip: [u8; 4]) -> Option<&Slot> {
        self.slots[..usize::from(self.used)]
            .iter()
            .find(|s| s.ip == ip)
    }

    /// Routes a request from `ip` with `f` (given the window's `code`, or an empty one when
    /// the request must not be checked against it) and counts a wrong code: the answer to
    /// send, and whether the window must close now (on the wrong code that reaches
    /// [`MAX_TOTAL_WRONG_CODES`]; once per window).
    pub fn route(
        &mut self,
        ip: [u8; 4],
        code: &[u8],
        f: impl FnOnce(&[u8]) -> Route,
    ) -> (Route, bool) {
        match self.standing(ip) {
            Standing::WindowOut => return (out_as(f(b""), NETWORK_LOCKED_OUT), false),
            Standing::AddressOut => return (out_as(f(b""), LOCKED_OUT), false),
            Standing::Open => {}
        }
        let r = f(code);
        if r != WRONG_CODE {
            return (r, false);
        }
        self.total = self.total.saturating_add(1);
        let from_ip = self.count_from(ip);
        if self.tripped() {
            (NETWORK_LOCKED_OUT, true)
        } else if from_ip >= MAX_WRONG_CODES {
            (LOCKED_OUT, false)
        } else {
            (WRONG_CODE, false)
        }
    }

    /// Counts a wrong code from `ip` in its slot (taking a free one); its count, or 0 when the
    /// table is full and `ip` has no slot.
    fn count_from(&mut self, ip: [u8; 4]) -> u8 {
        let used = usize::from(self.used);
        let i = match self.slots[..used].iter().position(|s| s.ip == ip) {
            Some(i) => i,
            None if used < LOCKOUT_SLOTS => {
                self.slots[used] = Slot { ip, wrong: 0 };
                self.used += 1;
                used
            }
            None => return 0,
        };
        let s = &mut self.slots[i];
        s.wrong = s.wrong.saturating_add(1);
        s.wrong
    }
}

/// A refused address's answer: `closed` where the route would have been [`CLOSED`] (a gated
/// route checked with no code), the route itself otherwise (the page, 404, 405, 501, and a
/// refused host or origin).
fn out_as(r: Route, closed: Route) -> Route {
    if r == CLOSED { closed } else { r }
}

/// The request target without its query string.
fn path_only(path: &str) -> &str {
    path.split_once('?').map_or(path, |(p, _)| p)
}

/// Routes a parsed request. `extra` is [`Extra::read`] of the same head, `ip` the device's
/// address, `token` the window's code (canonical, empty while it is closed), `max_content` the largest
/// upload (the package header plus the inactive slot; `None` without an OTA layout). Order:
/// transfer codings (501), the path and method (404, 405), the gate and the window (403), then
/// the lengths.
pub fn route(
    head: &Head<'_>,
    extra: &Extra<'_>,
    ip: [u8; 4],
    token: &[u8],
    max_content: Option<u32>,
) -> Route {
    if head.transfer_encoding || head.chunked {
        return reject(501, "Transfer-Encoding is not supported");
    }
    let path = path_only(head.path);
    let want = match (head.method, path) {
        (Method::Get, "/u" | "/update") => return Route::Page,
        (Method::Get, "/api/info") => Route::Info,
        (Method::Post, "/api/check") => Route::Check { total: 0 },
        (Method::Post, "/upload") => Route::Upload { content_len: 0 },
        (Method::Get, "/api/status") => Route::Status,
        (_, "/u" | "/update" | "/api/info" | "/api/check" | "/upload" | "/api/status") => {
            return reject(405, "Method not allowed");
        }
        _ => return reject(404, "Not found"),
    };
    match gate(extra, ip, token) {
        Ok(()) => {}
        Err(GateError::Token) if token.is_empty() => return CLOSED,
        Err(GateError::Token) => return WRONG_CODE,
        Err(GateError::Host | GateError::Origin) => return FORBIDDEN,
    }
    match want {
        Route::Check { .. } => {
            if head.content_length != Some(PACKAGE_HEADER) {
                return reject(400, "Send the 160-byte package header");
            }
            let total = extra
                .x_content_length
                .filter(|v| v.len() <= 10)
                .and_then(|v| parse_decimal(v.as_bytes()))
                .and_then(|n| u32::try_from(n).ok());
            match total {
                None => reject(400, "X-Content-Length required"),
                Some(t) if t < PACKAGE_HEADER => reject(400, "Shorter than the package header"),
                Some(total) => Route::Check { total },
            }
        }
        Route::Upload { .. } => {
            let Some(len) = head.content_length else {
                return reject(411, "Content-Length required");
            };
            let Some(max) = max_content else {
                return reject(503, "No OTA partition layout");
            };
            if len < PACKAGE_HEADER {
                reject(400, "Shorter than the package header")
            } else if len > max {
                reject(413, "Package too large")
            } else {
                Route::Upload { content_len: len }
            }
        }
        other => other,
    }
}

/// The gate for one request ([`check_request`]); a closed window has an empty code, which
/// refuses everything.
pub fn gate(extra: &Extra<'_>, ip: [u8; 4], token: &[u8]) -> Result<(), GateError> {
    check_request(&extra.gate(), ip, token)
}

/// The status and fixed text of a refused or failed upload.
pub const fn upload_failure(r: Reason) -> (u16, &'static str) {
    match r {
        Reason::Busy | Reason::Locked => {
            (409, "Another update is in progress, or uploads are locked")
        }
        Reason::RestartFirst => (409, "Restart the device first"),
        Reason::TooLarge => (413, "Package too large"),
        Reason::Unconfirmed => (503, "The running firmware is not confirmed yet"),
        Reason::Cancelled => (403, "Uploads are off"),
        Reason::Flash => (500, "Could not write to the device"),
        Reason::Hash => (400, "The image is damaged (checksum mismatch)"),
        Reason::Network
        | Reason::Http
        | Reason::NoUrl
        | Reason::NoWifi
        | Reason::Dns
        | Reason::Tls
        | Reason::Stalled
        | Reason::ResumeRefused
        | Reason::Changed
        | Reason::Protocol
        | Reason::LinkLost => (400, "The upload did not complete"),
        // The Bluetooth gate's reasons never answer a web upload.
        Reason::PinDefault | Reason::PinRestart | Reason::NotBonded | Reason::NotTrusted => {
            (409, "Another update is in progress, or uploads are locked")
        }
        Reason::Timeout | Reason::Declined => (409, "The update was discarded"),
        Reason::NotPackage | Reason::Board | Reason::Role | Reason::Signature | Reason::Header => {
            (400, "Not a valid package for this device")
        }
    }
}

/// Seconds a client has to send its request head. Shorter than the OTA hotspot page's ten: a
/// browser sends its head at once, and with only two listeners a client that sends slowly would
/// hold the page from everyone else for the whole wait.
///
/// Known availability limit: a LAN client that reconnects every 5 s can keep both web-window
/// listeners busy. That blocks the page and the status polls only, never a flash write or a
/// decision. There is deliberately no per-IP limit, because the page polls `/api/status` from
/// the same IP during an upload.
pub const HEAD_TIMEOUT_S: u64 = 5;

/// The text of a staged upload's `202`.
pub const STAGED: &str = "staged; decide on the device";

/// The upload page's `Content-Security-Policy`: nothing loads but the page itself, its one
/// inline script (by its SHA-256, so an injected script would not run), its inline styles, and
/// requests back to the device; no framing. The page uses no images (its logo is inline SVG).
/// A test recomputes the hash from the page, so the two cannot drift apart.
pub const PAGE_CSP: &str = "default-src 'none'; \
    script-src 'sha256-7aoV3NaByK9DHSWXc6N2+vwfKTwLk1RzGtuwfiGnAiQ='; \
    style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pure::http::parse_head;
    use std::format;
    use std::string::String;

    /// The page, and the gzipped copy the firmware serves.
    const PAGE: &str = include_str!("../../../web/handheld-update.html");
    const PAGE_GZ: &[u8] = include_bytes!("../../../web/handheld-update.html.gz");

    fn crc32(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 == 1 {
                    (c >> 1) ^ 0xEDB8_8320
                } else {
                    c >> 1
                };
            }
        }
        !c
    }

    /// The served copy is the page: regenerate it with
    /// `gzip -9 -n -c fw-esp/web/handheld-update.html > fw-esp/web/handheld-update.html.gz`
    /// whenever the page changes.
    #[test]
    fn the_served_page_unpacks_to_the_page() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let gz = PAGE_GZ;
        // A gzip member: deflate, no name, comment or extra field, so the data starts at 10.
        assert_eq!(&gz[..4], &[0x1f, 0x8b, 8, 0], "gzip -n header");
        let n = gz.len();
        let page = miniz_oxide::inflate::decompress_to_vec(&gz[10..n - 8]).expect("deflate");
        let crc = u32::from_le_bytes(gz[n - 8..n - 4].try_into().expect("4"));
        let size = u32::from_le_bytes(gz[n - 4..].try_into().expect("4"));
        assert_eq!(
            page.as_slice(),
            PAGE.as_bytes(),
            "stale handheld-update.html.gz"
        );
        assert_eq!((crc, size as usize), (crc32(PAGE.as_bytes()), PAGE.len()));
        assert!(gz.len() < PAGE.len() / 2);
    }

    /// An image with the running version is not a downgrade, and the page does not call it one.
    #[test]
    fn the_page_tells_the_same_version_from_a_downgrade() {
        assert!(PAGE.contains("var same = n === 0;"));
        assert!(PAGE.contains(r#"$("dgs").textContent = same ? "Same version." : "DOWNGRADE.";"#));
        assert_eq!(PAGE.matches("DOWNGRADE").count(), 1);
    }

    /// The code box sets its own dash from the `input` event, and leaves an IME alone while it
    /// composes; `fw-esp/tools/hil/tdeck-ota/page_code_dash.js` runs the behaviour itself.
    #[test]
    fn the_code_box_sets_its_own_dash() {
        assert!(PAGE.contains(r#"$("code").addEventListener("input", dash)"#));
        assert!(PAGE.contains(r#"$("code").addEventListener("compositionend", dash)"#));
        assert!(PAGE.contains("if (e.isComposing) { ct = t; return; }"));
        assert!(PAGE.contains(r#"$("code").addEventListener("beforeinput""#));
        // What is sent is still `code()`'s reading of the box, and the label and error stay.
        assert!(PAGE.contains(r#"var c = code($("code").value);"#));
        assert!(
            PAGE.contains(r#"<label for="code">"#)
                && PAGE.contains(r#"<p id="cerr" role="alert">"#)
        );
    }

    fn base64(data: &[u8]) -> String {
        const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for c in data.chunks(3) {
            let n = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for i in 0..4 {
                if i <= c.len() {
                    out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    #[test]
    fn a_slow_request_head_holds_a_listener_briefly() {
        assert!((1..=5).contains(&HEAD_TIMEOUT_S));
    }

    #[test]
    fn the_policy_names_the_page_script_and_allows_nothing_else() {
        use sha2::{Digest, Sha256};
        assert_eq!(base64(b"abc"), "YWJj");
        assert_eq!(base64(b"ab"), "YWI=");
        // Exactly one script, inline, and no inline event handler (the hash would not cover one).
        assert_eq!(PAGE.matches("<script").count(), 1);
        let start = PAGE.find("<script>").expect("script") + "<script>".len();
        let end = PAGE.find("</script>").expect("end");
        let lower = PAGE.to_ascii_lowercase();
        for attr in [
            " onload=",
            " onclick=",
            " onerror=",
            " onchange=",
            " onsubmit=",
            " oninput=",
        ] {
            assert!(!lower.contains(attr), "{attr}");
        }
        assert!(
            !lower.contains("src=") && !lower.contains("<link"),
            "nothing external"
        );
        let hash = base64(&Sha256::digest(&PAGE.as_bytes()[start..end]));
        assert!(
            PAGE_CSP.contains(&format!("script-src 'sha256-{hash}';")),
            "the policy's script hash is not the page's: sha256-{hash}"
        );
        assert!(PAGE_CSP.starts_with("default-src 'none'; "));
        for part in [
            "style-src 'unsafe-inline'",
            "connect-src 'self'",
            "frame-ancestors 'none'",
        ] {
            assert!(PAGE_CSP.contains(part), "{part}");
        }
        // No data: images: the page has none.
        assert!(!PAGE_CSP.contains("img-src") && !PAGE.contains("data:"));
        // One header line.
        assert!(!PAGE_CSP.contains(['\r', '\n']));
    }

    const IP: [u8; 4] = [192, 168, 1, 50];
    const TOKEN: &[u8] = b"K7QM2XPA";
    const MAX: Option<u32> = Some(160 + 0x30_0000);

    fn req(method: &str, path: &str, headers: &[(&str, &str)]) -> String {
        let mut s = format!("{method} {path} HTTP/1.1\r\n");
        for (k, v) in headers {
            s.push_str(&format!("{k}: {v}\r\n"));
        }
        s.push_str("\r\n");
        s
    }

    fn good<'a>(more: &[(&'a str, &'a str)]) -> std::vec::Vec<(&'a str, &'a str)> {
        let mut v = std::vec![("Host", "192.168.1.50"), ("X-EM-Token", "K7QM-2XPA"),];
        v.extend_from_slice(more);
        v
    }

    fn route_of(raw: &str, token: &[u8]) -> Route {
        let head = parse_head(raw.as_bytes()).expect("valid head");
        let extra = Extra::read(&raw.as_bytes()[..head.head_len]).expect("no duplicates");
        route(&head, &extra, IP, token, MAX)
    }

    fn status(r: Route) -> u16 {
        match r {
            Route::Reject { status, .. } => status,
            Route::Page | Route::Info | Route::Check { .. } | Route::Status => 200,
            Route::Upload { .. } => 202,
        }
    }

    #[test]
    fn the_page_needs_no_token() {
        for p in ["/u", "/update", "/u?x=1", "/update?x=1"] {
            assert_eq!(route_of(&req("GET", p, &[]), TOKEN), Route::Page, "{p}");
            assert_eq!(route_of(&req("GET", p, &[]), b""), Route::Page, "{p}");
        }
        // A fragment never reaches the device, but a path with one is still not the page.
        assert_eq!(status(route_of(&req("GET", "/u/x", &[]), TOKEN)), 404);
    }

    /// The four gated routes, each with the headers it needs besides the gate's.
    fn gated() -> [(
        &'static str,
        &'static str,
        std::vec::Vec<(&'static str, &'static str)>,
    ); 4] {
        [
            ("GET", "/api/info", std::vec![]),
            ("GET", "/api/status", std::vec![]),
            (
                "POST",
                "/api/check",
                std::vec![("Content-Length", "160"), ("X-Content-Length", "2000")],
            ),
            ("POST", "/upload", std::vec![("Content-Length", "2000")]),
        ]
    }

    fn with(
        more: &[(&'static str, &'static str)],
        name: &'static str,
        value: Option<&'static str>,
    ) -> std::vec::Vec<(&'static str, &'static str)> {
        let mut v: std::vec::Vec<_> = good(&[])
            .into_iter()
            .filter(|(k, _)| *k != name)
            .chain(more.iter().copied())
            .collect();
        if let Some(value) = value {
            v.push((name, value));
        }
        v
    }

    #[test]
    fn every_api_route_goes_through_the_gate() {
        for (m, p, more) in &gated() {
            // With the gate's headers it passes, the code in any form the device shows or a
            // user types.
            for code in ["K7QM-2XPA", "K7QM2XPA", "k7qm-2xpa"] {
                let ok = route_of(&req(m, p, &with(more, "X-EM-Token", Some(code))), TOKEN);
                assert!(!matches!(ok, Route::Reject { .. }), "{m} {p}: {ok:?}");
            }
            // A wrong or missing code.
            for h in [
                with(more, "X-EM-Token", None),
                with(more, "X-EM-Token", Some("K7QM-2XPB")),
                with(more, "X-EM-Token", Some("")),
                with(more, "X-EM-Token", Some("K7QM-2XP")),
            ] {
                assert_eq!(route_of(&req(m, p, &h), TOKEN), WRONG_CODE, "{m} {p} {h:?}");
            }
            // Another host or origin, whatever the code.
            for h in [
                with(more, "Host", None),
                with(more, "Host", Some("evil.example")),
                with(more, "Origin", Some("http://evil.example")),
            ] {
                assert_eq!(route_of(&req(m, p, &h), TOKEN), FORBIDDEN, "{m} {p} {h:?}");
            }
            // A closed window (no code) refuses even the right headers, and says so.
            assert_eq!(route_of(&req(m, p, &good(more)), b""), CLOSED, "{m} {p}");
        }
        for r in [
            FORBIDDEN,
            WRONG_CODE,
            CLOSED,
            LOCKED_OUT,
            NETWORK_LOCKED_OUT,
        ] {
            assert_eq!(status(r), 403);
        }
    }

    const HOST_A: [u8; 4] = [192, 168, 1, 20];

    /// The route of each request from `ip` in turn, through one window's lockout; whether it
    /// closed.
    fn through_from(
        lock: &mut Lockout,
        ip: [u8; 4],
        reqs: &[String],
    ) -> (std::vec::Vec<Route>, bool) {
        let mut closed = false;
        let mut out = std::vec::Vec::new();
        for raw in reqs {
            let (r, close) = lock.route(ip, TOKEN, |code| route_of(raw, code));
            closed |= close;
            out.push(r);
        }
        (out, closed)
    }

    fn through(lock: &mut Lockout, reqs: &[String]) -> (std::vec::Vec<Route>, bool) {
        through_from(lock, HOST_A, reqs)
    }

    fn wrong_req() -> String {
        req(
            "GET",
            "/api/info",
            &with(&[], "X-EM-Token", Some("0000-0000")),
        )
    }

    fn right_req() -> String {
        req("GET", "/api/info", &good(&[]))
    }

    /// `n` wrong codes from `ip`; the last answer and whether the window closed.
    fn wrongs(lock: &mut Lockout, ip: [u8; 4], n: usize) -> (Route, bool) {
        let w = wrong_req();
        let (r, closed) = through_from(lock, ip, &std::vec![w; n]);
        (*r.last().expect("one"), closed)
    }

    #[test]
    fn the_fifth_wrong_code_refuses_the_address_only() {
        let wrong = wrong_req();
        let none = req("GET", "/api/status", &with(&[], "X-EM-Token", None));
        let right = right_req();
        let mut lock = Lockout::new();
        // Four wrong (a missing code counts too), and the right one still works.
        let (r, closed) = through(
            &mut lock,
            &[wrong.clone(), none.clone(), wrong.clone(), none.clone()],
        );
        assert_eq!(r, [WRONG_CODE; 4]);
        assert!(!closed && lock.wrong() == 4 && lock.wrong_from(HOST_A) == 4);
        assert_eq!(through(&mut lock, &[right.clone()]).0, [Route::Info]);
        // The fifth refuses this address, and the right code from it no longer does anything;
        // its further requests are no guesses and are not counted.
        let (r, closed) = through(&mut lock, &[wrong.clone()]);
        assert_eq!((r.as_slice(), closed), (&[LOCKED_OUT][..], false));
        assert_eq!(lock.standing(HOST_A), Standing::AddressOut);
        let (r, closed) = through(&mut lock, &[right.clone(), wrong.clone(), none]);
        assert_eq!(r, [LOCKED_OUT; 3]);
        assert!(!closed && lock.wrong() == 5 && !lock.tripped());
        // The page still loads for it (it then asks for a new window's code).
        assert_eq!(
            through(&mut lock, &[req("GET", "/u", &[])]).0,
            [Route::Page]
        );
        // Another address is not touched.
        let b = [192, 168, 1, 21];
        assert_eq!(lock.standing(b), Standing::Open);
        assert_eq!(through_from(&mut lock, b, &[right]).0, [Route::Info]);
        // A new window starts from nothing.
        assert_eq!(Lockout::new().wrong(), 0);
        assert_eq!(Lockout::new().standing(HOST_A), Standing::Open);
        assert_eq!(MAX_WRONG_CODES, 5);
        assert_eq!(MAX_TOTAL_WRONG_CODES, 20);
    }

    #[test]
    fn one_address_can_never_close_the_window() {
        let mut lock = Lockout::new();
        let (r, closed) = wrongs(&mut lock, HOST_A, 1000);
        assert_eq!((r, closed), (LOCKED_OUT, false));
        assert_eq!(lock.wrong(), MAX_WRONG_CODES);
        assert!(!lock.tripped());
    }

    #[test]
    fn twenty_wrong_codes_from_four_addresses_close_the_window() {
        let mut lock = Lockout::new();
        for i in 0..3u8 {
            let (r, closed) = wrongs(&mut lock, [10, 0, 0, i], 5);
            assert_eq!((r, closed), (LOCKED_OUT, false), "address {i}");
        }
        let d = [10, 0, 0, 3];
        assert_eq!(wrongs(&mut lock, d, 4), (WRONG_CODE, false));
        assert_eq!(lock.wrong(), 19);
        // The twentieth closes the window, once.
        assert_eq!(wrongs(&mut lock, d, 1), (NETWORK_LOCKED_OUT, true));
        assert!(lock.tripped());
        // Everyone is refused from now on, the right code included, and nothing closes again.
        for ip in [d, [10, 0, 0, 0], [10, 0, 0, 99]] {
            assert_eq!(lock.standing(ip), Standing::WindowOut);
            let (r, closed) = through_from(&mut lock, ip, &[right_req(), wrong_req()]);
            assert_eq!(r, [NETWORK_LOCKED_OUT; 2]);
            assert!(!closed);
        }
        assert_eq!(lock.wrong(), MAX_TOTAL_WRONG_CODES);
        // The page and strays answer as ever.
        let (r, _) = through_from(
            &mut lock,
            d,
            &[req("GET", "/u", &[]), req("GET", "/x", &[])],
        );
        assert_eq!(status(r[0]), 200);
        assert_eq!(status(r[1]), 404);
        // Once the window is closed (no code), the answer still says why.
        let (r, closed) = lock.route(d, b"", |c| route_of(&right_req(), c));
        assert_eq!((r, closed), (NETWORK_LOCKED_OUT, false));
    }

    #[test]
    fn a_full_table_counts_new_addresses_against_the_total_only() {
        let mut lock = Lockout::new();
        // Every slot taken by one wrong code each.
        for i in 0..LOCKOUT_SLOTS as u8 {
            assert_eq!(wrongs(&mut lock, [10, 1, 0, i], 1), (WRONG_CODE, false));
        }
        let extra = [10, 1, 1, 1];
        // An address with no slot is never refused on its own...
        assert_eq!(wrongs(&mut lock, extra, 6), (WRONG_CODE, false));
        assert_eq!(lock.wrong_from(extra), 0);
        assert_eq!(lock.standing(extra), Standing::Open);
        assert_eq!(lock.wrong(), LOCKOUT_SLOTS as u8 + 6);
        // ...and the slotted ones keep their own counts.
        assert_eq!(wrongs(&mut lock, [10, 1, 0, 0], 4), (LOCKED_OUT, false));
        assert_eq!(lock.wrong(), 18);
        // The total still closes the window, whoever sends the last two.
        assert_eq!(wrongs(&mut lock, [10, 1, 1, 2], 1), (WRONG_CODE, false));
        assert_eq!(wrongs(&mut lock, extra, 1), (NETWORK_LOCKED_OUT, true));
        assert!(lock.tripped());
    }

    #[test]
    fn refused_addresses_are_checked_with_no_code() {
        let mut lock = Lockout::new();
        let _ = wrongs(&mut lock, HOST_A, 5);
        let mut seen = None;
        let (r, _) = lock.route(HOST_A, TOKEN, |c| {
            seen = Some(c.len());
            route_of(&right_req(), c)
        });
        assert_eq!((r, seen), (LOCKED_OUT, Some(0)));
        // Another host or origin is still told so.
        let evil = req(
            "GET",
            "/api/info",
            &[("Host", "evil.example"), ("X-EM-Token", "K7QM-2XPA")],
        );
        assert_eq!(through(&mut lock, &[evil]).0, [FORBIDDEN]);
    }

    #[test]
    fn page_loads_and_strays_never_count() {
        let mut lock = Lockout::new();
        let mut reqs = std::vec::Vec::new();
        for _ in 0..10 {
            // The page (either address), a favicon, a preflight, a method the page has not,
            // another host's request with a wrong code.
            reqs.push(req("GET", "/u", &[]));
            reqs.push(req("GET", "/update", &[("X-EM-Token", "nope")]));
            reqs.push(req("GET", "/favicon.ico", &[]));
            reqs.push(req("OPTIONS", "/api/info", &[]));
            reqs.push(req("GET", "/upload", &with(&[], "X-EM-Token", None)));
            reqs.push(req(
                "GET",
                "/api/info",
                &[("Host", "evil.example"), ("X-EM-Token", "0000-0000")],
            ));
        }
        let (r, closed) = through(&mut lock, &reqs);
        assert!(!closed && lock.wrong() == 0, "{r:?}");
        assert!(!r.contains(&WRONG_CODE));
        // A right code in between never resets the count either.
        let ok = right_req();
        let bad = wrong_req();
        let (_, closed) = through(&mut lock, &[bad.clone(), ok.clone(), bad.clone(), ok]);
        assert!(!closed && lock.wrong() == 2 && lock.wrong_from(HOST_A) == 2);
    }

    #[test]
    fn options_and_other_methods_are_405_before_the_gate() {
        for p in [
            "/u",
            "/update",
            "/api/info",
            "/api/check",
            "/upload",
            "/api/status",
        ] {
            for m in ["OPTIONS", "PUT", "DELETE", "HEAD"] {
                assert_eq!(status(route_of(&req(m, p, &[]), TOKEN)), 405, "{m} {p}");
            }
        }
        assert_eq!(
            status(route_of(&req("POST", "/update", &good(&[])), TOKEN)),
            405
        );
        assert_eq!(
            status(route_of(&req("GET", "/upload", &good(&[])), TOKEN)),
            405
        );
        assert_eq!(status(route_of(&req("GET", "/", &good(&[])), TOKEN)), 404);
        assert_eq!(status(route_of(&req("GET", "/api/x", &[]), TOKEN)), 404);
    }

    #[test]
    fn check_needs_exactly_a_header_and_the_package_length() {
        let r = |cl: &str, x: Option<&str>| {
            let mut h = good(&[("Content-Length", cl)]);
            if let Some(x) = x {
                h.push(("X-Content-Length", x));
            }
            route_of(&req("POST", "/api/check", &h), TOKEN)
        };
        assert_eq!(r("160", Some("1000000")), Route::Check { total: 1_000_000 });
        assert_eq!(r("160", Some("160")), Route::Check { total: 160 });
        for (cl, x) in [
            ("159", Some("1000")),
            ("161", Some("1000")),
            ("0", Some("1000")),
            ("160", None),
            ("160", Some("")),
            ("160", Some("159")),
            ("160", Some("-1")),
            ("160", Some("+5")),
            ("160", Some("0x100")),
            ("160", Some("4294967296")),
            ("160", Some("99999999999999999999")),
            ("160", Some("00000000001000")),
        ] {
            assert_eq!(status(r(cl, x)), 400, "{cl} {x:?}");
        }
        let h = good(&[]);
        assert_eq!(status(route_of(&req("POST", "/api/check", &h), TOKEN)), 400);
    }

    #[test]
    fn upload_lengths() {
        let r = |cl: Option<&str>| {
            let mut h = good(&[]);
            if let Some(cl) = cl {
                h.push(("Content-Length", cl));
            }
            route_of(&req("POST", "/upload", &h), TOKEN)
        };
        assert_eq!(r(Some("160")), Route::Upload { content_len: 160 });
        assert_eq!(status(r(None)), 411);
        assert_eq!(status(r(Some("159"))), 400);
        assert_eq!(status(r(Some("3145889"))), 413);
        assert_eq!(
            r(Some("3145888")),
            Route::Upload {
                content_len: 3_145_888
            }
        );
        let chunked = req(
            "POST",
            "/upload",
            &good(&[("Transfer-Encoding", "chunked")]),
        );
        assert_eq!(status(route_of(&chunked, TOKEN)), 501);
        let raw = req("POST", "/upload", &good(&[("Content-Length", "500")]));
        let head = parse_head(raw.as_bytes()).unwrap();
        let extra = Extra::read(&raw.as_bytes()[..head.head_len]).unwrap();
        assert_eq!(status(route(&head, &extra, IP, TOKEN, None)), 503);
    }

    #[test]
    fn duplicate_gate_headers_are_refused() {
        for name in [
            "Host",
            "Origin",
            "X-EM-Token",
            "X-Content-Length",
            "host",
            "x-em-token",
        ] {
            let raw = req("GET", "/api/info", &[(name, "a"), (name, "a")]);
            let head = parse_head(raw.as_bytes()).unwrap();
            assert_eq!(
                Extra::read(&raw.as_bytes()[..head.head_len]),
                Err(Duplicate),
                "{name}"
            );
        }
    }

    #[test]
    fn headers_are_read_case_insensitively_and_trimmed() {
        let raw = req(
            "GET",
            "/api/info",
            &[
                ("hOsT", " 192.168.1.50 "),
                ("x-em-TOKEN", "\tk7qm-2xpa"),
                ("X-Other", "1"),
            ],
        );
        assert_eq!(route_of(&raw, TOKEN), Route::Info);
    }

    #[test]
    fn debug_hides_the_token() {
        let e = Extra {
            token: Some(TOKEN),
            ..Extra::default()
        };
        let d = format!("{e:?}");
        assert!(
            !d.contains("K7QM") && d.contains("token_len: Some(8)"),
            "{d}"
        );
    }

    #[test]
    fn failures_map_to_the_page_statuses() {
        assert_eq!(upload_failure(Reason::Busy).0, 409);
        assert_eq!(upload_failure(Reason::Locked).0, 409);
        assert_eq!(upload_failure(Reason::RestartFirst).0, 409);
        assert_eq!(upload_failure(Reason::TooLarge).0, 413);
        assert_eq!(upload_failure(Reason::Unconfirmed).0, 503);
        assert_eq!(upload_failure(Reason::Cancelled).0, 403);
        for r in [
            Reason::Board,
            Reason::Role,
            Reason::Header,
            Reason::NotPackage,
            Reason::Signature,
            Reason::Hash,
        ] {
            assert_eq!(upload_failure(r).0, 400, "{r:?}");
        }
        assert_eq!(upload_failure(Reason::Flash).0, 500);
    }

    #[test]
    fn no_body_echoes_the_request() {
        // Every body is a fixed text, whatever the request held.
        let raw = req("GET", "/%3Cscript%3E", &[("Host", "<script>")]);
        let Route::Reject { body, .. } = route_of(&raw, TOKEN) else {
            panic!()
        };
        assert!(!body.contains("script"));
    }
}
