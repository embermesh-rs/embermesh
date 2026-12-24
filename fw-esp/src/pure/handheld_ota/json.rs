//! The JSON replies of the handheld's web page: `/api/info`, `/api/check` and `/api/status`.
//!
//! Each writer takes typed values, never request bytes, so nothing a client sends is echoed back.
//! Every text value is escaped. `/api/info` has no field for the WiFi password or the update URL,
//! so neither can reach it. Field order is fixed.

use core::fmt::{self, Write};

use super::trust::Trust;

/// The build's key policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Signed packages only (an OTA key is built in).
    Release,
    /// Any package (a dev build without a key).
    Dev,
}

impl Policy {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Dev => "dev",
        }
    }
}

/// What the WiFi is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiMode {
    /// Off.
    Off,
    /// Joined to (or joining) an access point.
    Station,
    /// The handheld's own hotspot.
    Hotspot,
}

impl WifiMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Station => "station",
            Self::Hotspot => "hotspot",
        }
    }
}

/// The WiFi link's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiState {
    /// Off.
    Off,
    /// Joining, or waiting for an address.
    Joining,
    /// Up with an address.
    Up,
    /// Stopped by an error.
    Error,
}

impl WifiState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Joining => "joining",
            Self::Up => "up",
            Self::Error => "error",
        }
    }
}

/// Why a check or an update failed, as a fixed code (lower-case `snake_case`; the web page
/// knows some of them by name and shows any other one quoted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// No update URL set.
    NoUrl,
    /// The WiFi is not up.
    NoWifi,
    /// Name lookup, connection or TLS failed, or the client went away mid-upload.
    Network,
    /// The server answered with an unexpected status or headers.
    Http,
    /// The download is not an OTA package.
    NotPackage,
    /// The package is for another board.
    Board,
    /// The package is for another role.
    Role,
    /// The image does not fit the slot.
    TooLarge,
    /// The signature is missing, foreign or bad where this source needs one.
    Signature,
    /// The image itself is not an app image for this chip (its first bytes), or its key block
    /// is refused.
    Header,
    /// The image's hash does not match.
    Hash,
    /// Writing the flash failed.
    Flash,
    /// Another update is running, or an image waits for a decision.
    Busy,
    /// An installed update was taken back, or could not be installed: no other one before a
    /// restart.
    RestartFirst,
    /// Cancelled by the user, or the upload window closed.
    Cancelled,
    /// Not confirmed on the device in time: discarded.
    Timeout,
    /// Discarded on the device.
    Declined,
    /// The running firmware is still on trial (not confirmed yet).
    Unconfirmed,
    /// Uploads are refused until the web window is opened again (too many failed uploads, or
    /// an update was discarded).
    Locked,
    /// The update URL's host name did not resolve.
    Dns,
    /// The TLS handshake with the update URL's server failed.
    Tls,
    /// The download from the update URL stalled and could not resume.
    Stalled,
    /// The server refused to resume the download.
    ResumeRefused,
    /// The file on the server changed during the download.
    Changed,
    /// Bluetooth: the PIN is the default one (live or saved).
    PinDefault,
    /// Bluetooth: a new PIN is saved, but the stack still runs with the default one until a
    /// restart.
    PinRestart,
    /// Bluetooth: the bond store holds no bond for the peer.
    NotBonded,
    /// Bluetooth: the peer's bond was made while the PIN was the default (pair again).
    NotTrusted,
    /// Bluetooth: the peer broke the upload protocol (offsets, lengths, credit).
    Protocol,
    /// Bluetooth: the link to the peer was lost mid-upload.
    LinkLost,
}

impl Reason {
    /// The code in the JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoUrl => "no_url",
            Self::NoWifi => "no_wifi",
            Self::Network => "network",
            Self::Http => "http",
            Self::NotPackage => "not_package",
            Self::Board => "board",
            Self::Role => "role",
            Self::TooLarge => "too_large",
            Self::Signature => "signature",
            Self::Header => "header",
            Self::Hash => "hash",
            Self::Flash => "flash",
            Self::Busy => "busy",
            Self::RestartFirst => "restart_first",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Declined => "declined",
            Self::Unconfirmed => "unconfirmed",
            Self::Locked => "locked",
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::Stalled => "stalled",
            Self::ResumeRefused => "resume_refused",
            Self::Changed => "changed",
            Self::PinDefault => "pin_default",
            Self::PinRestart => "pin_restart",
            Self::NotBonded => "not_bonded",
            Self::NotTrusted => "not_trusted",
            Self::Protocol => "protocol",
            Self::LinkLost => "link_lost",
        }
    }
}

/// An update's progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing running.
    Idle,
    /// Reading the package header.
    Checking,
    /// Receiving and writing the image.
    Receiving,
    /// Checking the written image.
    Verifying,
    /// Written and verified, not installed: the device asks the user.
    AwaitDecision,
    /// Installed: it boots at the next restart.
    Activated,
    /// Stopped (see the reason).
    Failed,
}

impl State {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Checking => "checking",
            Self::Receiving => "receiving",
            Self::Verifying => "verifying",
            Self::AwaitDecision => "await_decision",
            Self::Activated => "activated",
            Self::Failed => "failed",
        }
    }
}

/// Where an update comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// The web page.
    Web,
    /// The stored update URL.
    Url,
    /// Bluetooth.
    Ble,
}

impl SourceKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Url => "url",
            Self::Ble => "ble",
        }
    }
}

/// `/api/info`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info<'a> {
    /// The board name (`lilygo-tdeck`).
    pub board: &'a str,
    /// The role name (`companion`).
    pub role: &'a str,
    /// The running firmware's version.
    pub version: &'a str,
    /// The key policy.
    pub policy: Policy,
    /// The first 8 bytes of the built-in OTA public key (a fingerprint; `null` in a dev build).
    pub key: Option<[u8; 8]>,
    /// The largest image the update slot takes, in bytes.
    pub slot_max: u32,
    /// What the WiFi is doing.
    pub mode: WifiMode,
    /// The WiFi link's state.
    pub wifi: WifiState,
}

/// `/api/check`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Check<'a> {
    /// The package is for this device and could be installed.
    pub ok: bool,
    /// The package's version (from its header), if one was read.
    pub version: Option<&'a str>,
    /// Its signature's trust, if one was read.
    pub trust: Option<Trust>,
    /// How it compares with the running firmware: `1` newer, `0` the same, `-1` older,
    /// `null` unknown (a version that does not parse).
    pub newer: Option<core::cmp::Ordering>,
    /// Why the check failed.
    pub error: Option<Reason>,
}

/// `/api/status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    /// The update's state.
    pub state: State,
    /// Bytes written so far.
    pub got: u32,
    /// Bytes expected (0 while unknown).
    pub total: u32,
    /// Why it failed.
    pub reason: Option<Reason>,
    /// Seconds left to decide on the device before the image is discarded (only while a
    /// decision with a deadline is pending).
    pub left_s: Option<u32>,
    /// Where the update comes from, while one runs or waits.
    pub source: Option<SourceKind>,
}

/// Writes `s` as a JSON string: quotes, `\"`, `\\`, and `\u00XX` for control bytes.
fn string(w: &mut impl Write, s: &str) -> fmt::Result {
    w.write_char('"')?;
    for c in s.chars() {
        match c {
            '"' => w.write_str("\\\"")?,
            '\\' => w.write_str("\\\\")?,
            c if (c as u32) < 0x20 || c == '\u{7f}' => write!(w, "\\u{:04x}", c as u32)?,
            c => w.write_char(c)?,
        }
    }
    w.write_char('"')
}

/// Writes `Some(s)` as a JSON string, `None` as `null`.
fn opt_string(w: &mut impl Write, s: Option<&str>) -> fmt::Result {
    match s {
        Some(s) => string(w, s),
        None => w.write_str("null"),
    }
}

/// Writes `Some(o)` as `1` (greater), `0` or `-1`, `None` as `null`.
fn opt_order(w: &mut impl Write, o: Option<core::cmp::Ordering>) -> fmt::Result {
    match o {
        Some(o) => write!(w, "{}", o as i8),
        None => w.write_str("null"),
    }
}

/// Writes `/api/info`.
pub fn write_info(w: &mut impl Write, i: &Info<'_>) -> fmt::Result {
    w.write_str("{\"board\":")?;
    string(w, i.board)?;
    w.write_str(",\"role\":")?;
    string(w, i.role)?;
    w.write_str(",\"version\":")?;
    string(w, i.version)?;
    w.write_str(",\"policy\":")?;
    string(w, i.policy.as_str())?;
    w.write_str(",\"key\":")?;
    match i.key {
        Some(k) => {
            w.write_char('"')?;
            for b in k {
                write!(w, "{b:02x}")?;
            }
            w.write_char('"')?;
        }
        None => w.write_str("null")?,
    }
    write!(w, ",\"slot_max\":{}", i.slot_max)?;
    w.write_str(",\"mode\":")?;
    string(w, i.mode.as_str())?;
    w.write_str(",\"wifi\":")?;
    string(w, i.wifi.as_str())?;
    w.write_char('}')
}

/// Writes `/api/check`; `error` only when there is one.
pub fn write_check(w: &mut impl Write, c: &Check<'_>) -> fmt::Result {
    write!(w, "{{\"ok\":{}", c.ok)?;
    w.write_str(",\"version\":")?;
    opt_string(w, c.version)?;
    w.write_str(",\"trust\":")?;
    opt_string(w, c.trust.map(Trust::as_str))?;
    w.write_str(",\"newer\":")?;
    opt_order(w, c.newer)?;
    if let Some(e) = c.error {
        w.write_str(",\"error\":")?;
        string(w, e.as_str())?;
    }
    w.write_char('}')
}

/// Writes `/api/status`; `reason`, `left_s` and `source` only when there is one.
pub fn write_status(w: &mut impl Write, s: &Status) -> fmt::Result {
    w.write_str("{\"state\":")?;
    string(w, s.state.as_str())?;
    write!(w, ",\"got\":{},\"total\":{}", s.got, s.total)?;
    if let Some(r) = s.reason {
        w.write_str(",\"reason\":")?;
        string(w, r.as_str())?;
    }
    if let Some(l) = s.left_s {
        write!(w, ",\"left_s\":{l}")?;
    }
    if let Some(src) = s.source {
        w.write_str(",\"source\":")?;
        string(w, src.as_str())?;
    }
    w.write_char('}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;

    fn info() -> Info<'static> {
        Info {
            board: "lilygo-tdeck",
            role: "companion",
            version: "1.19.0.1",
            policy: Policy::Release,
            key: Some([0xc4, 0x83, 0x54, 0xbc, 0, 1, 0xfe, 0xff]),
            slot_max: 0x7B_C000,
            mode: WifiMode::Station,
            wifi: WifiState::Up,
        }
    }

    fn out(f: impl FnOnce(&mut String) -> fmt::Result) -> String {
        let mut s = String::new();
        f(&mut s).unwrap();
        s
    }

    #[test]
    fn info_has_exactly_its_fields() {
        assert_eq!(
            out(|w| write_info(w, &info())),
            "{\"board\":\"lilygo-tdeck\",\"role\":\"companion\",\"version\":\"1.19.0.1\",\
             \"policy\":\"release\",\"key\":\"c48354bc0001feff\",\"slot_max\":8110080,\
             \"mode\":\"station\",\"wifi\":\"up\"}"
        );
        let dev = Info {
            policy: Policy::Dev,
            key: None,
            mode: WifiMode::Off,
            wifi: WifiState::Off,
            ..info()
        };
        assert_eq!(
            out(|w| write_info(w, &dev)),
            "{\"board\":\"lilygo-tdeck\",\"role\":\"companion\",\"version\":\"1.19.0.1\",\
             \"policy\":\"dev\",\"key\":null,\"slot_max\":8110080,\"mode\":\"off\",\"wifi\":\"off\"}"
        );
        for (m, w, ms, ws) in [
            (WifiMode::Hotspot, WifiState::Joining, "hotspot", "joining"),
            (WifiMode::Station, WifiState::Error, "station", "error"),
        ] {
            let s = out(|o| {
                write_info(
                    o,
                    &Info {
                        mode: m,
                        wifi: w,
                        ..info()
                    },
                )
            });
            assert!(
                s.contains(&std::format!("\"mode\":\"{ms}\",\"wifi\":\"{ws}\"")),
                "{s}"
            );
        }
    }

    #[test]
    fn info_never_has_a_password_or_url_field() {
        let s = out(|w| write_info(w, &info()));
        for word in ["pwd", "pass", "psk", "url", "http", "ssid", "token"] {
            assert!(!s.contains(word), "{word} in {s}");
        }
    }

    #[test]
    fn check_with_and_without_error() {
        let c = Check {
            ok: true,
            version: Some("1.19.0.2"),
            trust: Some(Trust::Signed),
            newer: Some(core::cmp::Ordering::Greater),
            error: None,
        };
        assert_eq!(
            out(|w| write_check(w, &c)),
            "{\"ok\":true,\"version\":\"1.19.0.2\",\"trust\":\"signed\",\"newer\":1}"
        );
        for (o, t) in [
            (core::cmp::Ordering::Equal, "\"newer\":0}"),
            (core::cmp::Ordering::Less, "\"newer\":-1}"),
        ] {
            let c = Check {
                newer: Some(o),
                ..c
            };
            assert!(out(|w| write_check(w, &c)).ends_with(t));
        }
        let c = Check {
            ok: false,
            version: None,
            trust: None,
            newer: None,
            error: Some(Reason::Network),
        };
        assert_eq!(
            out(|w| write_check(w, &c)),
            "{\"ok\":false,\"version\":null,\"trust\":null,\"newer\":null,\"error\":\"network\"}"
        );
    }

    #[test]
    fn a_hostile_package_version_is_escaped() {
        let c = Check {
            ok: false,
            version: Some("1\",\"ok\":true\\\n\u{7f}"),
            trust: Some(Trust::ForeignKey),
            newer: Some(core::cmp::Ordering::Less),
            error: Some(Reason::Signature),
        };
        assert_eq!(
            out(|w| write_check(w, &c)),
            "{\"ok\":false,\"version\":\"1\\\",\\\"ok\\\":true\\\\\\u000a\\u007f\",\
             \"trust\":\"foreign-key\",\"newer\":-1,\"error\":\"signature\"}"
        );
    }

    #[test]
    fn status_with_and_without_reason() {
        let s = Status {
            state: State::Receiving,
            got: 65536,
            total: 1_900_000,
            reason: None,
            left_s: None,
            source: Some(SourceKind::Web),
        };
        assert_eq!(
            out(|w| write_status(w, &s)),
            "{\"state\":\"receiving\",\"got\":65536,\"total\":1900000,\"source\":\"web\"}"
        );
        let s = Status {
            state: State::Failed,
            got: 0,
            total: 0,
            reason: Some(Reason::Hash),
            left_s: None,
            source: None,
        };
        assert_eq!(
            out(|w| write_status(w, &s)),
            "{\"state\":\"failed\",\"got\":0,\"total\":0,\"reason\":\"hash\"}"
        );
        let s = Status {
            state: State::AwaitDecision,
            got: 10,
            total: 10,
            reason: None,
            left_s: Some(112),
            source: Some(SourceKind::Url),
        };
        assert_eq!(
            out(|w| write_status(w, &s)),
            "{\"state\":\"await_decision\",\"got\":10,\"total\":10,\"left_s\":112,\
             \"source\":\"url\"}"
        );
        let s = Status {
            state: State::Activated,
            got: u32::MAX,
            total: u32::MAX,
            reason: None,
            left_s: None,
            source: Some(SourceKind::Ble),
        };
        let t = out(|w| write_status(w, &s));
        assert!(t.contains("4294967295") && t.contains("\"activated\"") && t.contains("\"ble\""));
    }

    #[test]
    fn the_page_knows_these_codes() {
        // The web page names these reasons and states; they must not drift.
        assert_eq!(Reason::Header.as_str(), "header");
        assert_eq!(Reason::Flash.as_str(), "flash");
        assert_eq!(Reason::Hash.as_str(), "hash");
        assert_eq!(Reason::Timeout.as_str(), "timeout");
        assert_eq!(Reason::Cancelled.as_str(), "cancelled");
        assert_eq!(Reason::Busy.as_str(), "busy");
        assert_eq!(Reason::Declined.as_str(), "declined");
        assert_eq!(State::Idle.as_str(), "idle");
        assert_eq!(State::Receiving.as_str(), "receiving");
        assert_eq!(State::Verifying.as_str(), "verifying");
        assert_eq!(State::AwaitDecision.as_str(), "await_decision");
        assert_eq!(State::Activated.as_str(), "activated");
        assert_eq!(State::Failed.as_str(), "failed");
    }

    #[test]
    fn every_code_is_plain_and_distinct() {
        use std::collections::BTreeSet;
        let reasons = [
            Reason::NoUrl,
            Reason::NoWifi,
            Reason::Network,
            Reason::Http,
            Reason::NotPackage,
            Reason::Board,
            Reason::Role,
            Reason::TooLarge,
            Reason::Signature,
            Reason::Header,
            Reason::Hash,
            Reason::Flash,
            Reason::Busy,
            Reason::RestartFirst,
            Reason::Cancelled,
            Reason::Timeout,
            Reason::Declined,
            Reason::Unconfirmed,
            Reason::Locked,
            Reason::Dns,
            Reason::Tls,
            Reason::Stalled,
            Reason::ResumeRefused,
            Reason::Changed,
            Reason::PinDefault,
            Reason::PinRestart,
            Reason::NotBonded,
            Reason::NotTrusted,
            Reason::Protocol,
            Reason::LinkLost,
        ];
        let set: BTreeSet<_> = reasons.iter().map(|r| r.as_str()).collect();
        assert_eq!(set.len(), reasons.len());
        let states = [
            State::Idle,
            State::Checking,
            State::Receiving,
            State::Verifying,
            State::AwaitDecision,
            State::Activated,
            State::Failed,
        ];
        let sset: BTreeSet<_> = states.iter().map(|s| s.as_str()).collect();
        assert_eq!(sset.len(), states.len());
        let all = reasons
            .iter()
            .map(|r| r.as_str())
            .chain(states.iter().map(|s| s.as_str()))
            .chain(
                [SourceKind::Web, SourceKind::Url, SourceKind::Ble]
                    .iter()
                    .map(|s| s.as_str()),
            );
        for c in all {
            assert!(
                c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{c}"
            );
        }
    }

    #[test]
    fn a_full_writer_is_an_error_not_a_panic() {
        let mut small = heapless::String::<16>::new();
        assert!(write_info(&mut small, &info()).is_err());
    }
}
