//! The update controller as the on-device UI sees it: the controller's [`State`] as em-ui's
//! [`UpdateView`] parts, and em-ui's [`UpdateCmd`] as controller calls ([`run`], through the
//! [`Controller`] trait the firmware implements over `handheld::ota`).
//!
//! What the UI is told about a waiting image comes only from what the controller verified:
//!
//! - the hash is the one the flash read-back matched (an image reaches
//!   [`State::AwaitDecision`] only after the read-back's SHA-256 equalled it);
//! - "no key" is the read-back's key scan ([`KeyFacts::has_key`]), never the header;
//! - the image is custom (the typed confirmation) exactly when the controller asks for the typed
//!   confirmation ([`confirm_for`]): unsigned, another key, a dev or key-dropping build, the same
//!   or an older version, or a version that does not parse. So the sheet always offers the
//!   choices the controller takes;
//! - only a custom image has a countdown: a signed, newer image waits without one.
//!
//! The UI re-reads the view only when its `rev` moves; [`Revs`] moves it on every change but
//! the countdowns, which the UI counts down itself.
//!
//! The settings save is checked whole before anything is changed ([`plan_save`]), so a refused
//! URL never leaves new WiFi settings behind, and only the parts that changed are written.

use core::cmp::Ordering;
use core::fmt::Write as _;

use em_ui::update::{
    BleUpload, Decision as UiDecision, FailReason, LABEL_MAX, Label, PendingImage, PwdChange,
    ShaChange, Trust as UiTrust, URL_MAX_WITH_SHA as UI_URL_MAX_WITH_SHA, UpdateCmd, UpdateErr,
    UpdateSettings, UpdateSource, UpdateState, UpdateView, VersionCmp, Via,
};

use super::config_file::URL_MAX_WITH_SHA;
use super::controller::{
    Confirm, DecideError, Decided, Decision, KeyFacts, PackageInfo, Source, State, confirm_for,
};
use super::json::Reason;
use super::trust::Trust;
use super::url::{URL_MAX, parse_url};
use super::wifi_policy::creds_usable;

// The form counts to the same limits the settings file has.
const _: () = assert!(UI_URL_MAX_WITH_SHA == URL_MAX_WITH_SHA);
const _: () = assert!(em_ui::update::URL_MAX == URL_MAX);
// The form holds no longer password than the prefs keep.
const _: () = assert!(em_ui::update::PWD_MAX == PREFS_PWD_MAX);

/// Longest WiFi password the prefs keep: `wifi.pwd` is a 64-byte field that the prefs file
/// reads back with its last byte as the terminator (as upstream's `char[64]`), so a 64-byte
/// password would come back cut after a restart.
pub const PREFS_PWD_MAX: usize = 63;

/// `s`, cut at a character boundary to fit `N` bytes.
fn text<const N: usize>(s: &str) -> heapless::String<N> {
    let mut out = heapless::String::new();
    for ch in s.chars() {
        if out.push(ch).is_err() {
            break;
        }
    }
    out
}

/// The UI's words for a trust level.
pub const fn trust(t: Trust) -> UiTrust {
    match t {
        Trust::Signed => UiTrust::Signed,
        Trust::Unsigned => UiTrust::Unsigned,
        Trust::ForeignKey => UiTrust::ForeignKey,
    }
}

/// Why an update stopped, in the UI's words. `expected_sha` tells a URL image refused for want
/// of a saved SHA-256 from one whose hash differs from the saved one.
pub const fn fail_reason(r: Reason, expected_sha: bool) -> FailReason {
    match r {
        Reason::NoWifi => FailReason::NoWifi,
        Reason::NoUrl | Reason::Http => FailReason::Http,
        Reason::Network => FailReason::Stalled,
        Reason::NotPackage | Reason::Board | Reason::Role | Reason::TooLarge | Reason::Header => {
            FailReason::BadHeader
        }
        Reason::Signature if expected_sha => FailReason::ShaMismatch,
        Reason::Signature => FailReason::NoExpectedSha,
        Reason::Hash => FailReason::Hash,
        Reason::Flash => FailReason::Flash,
        Reason::Busy | Reason::Unconfirmed | Reason::Locked => FailReason::Busy,
        Reason::RestartFirst => FailReason::RestartFirst,
        Reason::Cancelled | Reason::Declined => FailReason::Cancelled,
        Reason::Timeout => FailReason::Timeout,
        Reason::Dns => FailReason::Dns,
        Reason::Tls => FailReason::Tls,
        Reason::Stalled => FailReason::Stalled,
        Reason::ResumeRefused => FailReason::ResumeRefused,
        Reason::Changed => FailReason::Changed,
        Reason::PinDefault => FailReason::BlePinDefault,
        Reason::PinRestart => FailReason::BlePinRestart,
        Reason::NotBonded | Reason::NotTrusted => FailReason::BleNotTrusted,
        Reason::Protocol | Reason::LinkLost => FailReason::BleLinkLost,
    }
}

/// What the Bluetooth upload row needs to know.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BleRowFacts {
    /// Bluetooth is on.
    pub enabled: bool,
    /// The stack runs with the default passkey (or never started).
    pub live_pin_default: bool,
    /// The saved passkey is the default.
    pub saved_pin_default: bool,
    /// Bluetooth uploads are locked.
    pub locked: bool,
    /// An update runs, or an image is staged or installed.
    pub busy: bool,
    /// The bond store holds at least one bond.
    pub any_stored: bool,
    /// At least one stored bond is OTA-trusted.
    pub any_trusted: bool,
}

/// The Bluetooth upload row: off, the PIN (a restart pending first: the user already set one),
/// the lock, busy, then a hint when bonds exist but none is trusted.
pub const fn ble_upload(f: BleRowFacts) -> BleUpload {
    if !f.enabled {
        BleUpload::Off
    } else if f.live_pin_default && !f.saved_pin_default {
        BleUpload::PinRestart
    } else if f.live_pin_default || f.saved_pin_default {
        BleUpload::PinDefault
    } else if f.locked {
        BleUpload::Locked
    } else if f.busy {
        BleUpload::Busy
    } else if f.any_stored && !f.any_trusted {
        BleUpload::NotTrustedHint
    } else {
        BleUpload::Ready
    }
}

/// What a URL label adds when a redirect led elsewhere.
const VIA_REDIRECT: &str = " via redirect";

/// Where an image came from: the way, and the other end (the URL's host, with
/// [`VIA_REDIRECT`] when the image came from elsewhere through `redirected`; the web client's
/// address; the last two octets of a Bluetooth peer's address, `4F:2A`).
pub fn source(src: Source, url: &str, redirected: bool) -> UpdateSource {
    let mut label = Label::new();
    let via = match src {
        Source::Web {
            client: [a, b, c, d],
        } => {
            let _ = write!(label, "{a}.{b}.{c}.{d}");
            Via::Web
        }
        Source::Url { .. } => {
            if let Ok(u) = parse_url(url) {
                if redirected {
                    // The host is cut so the note always fits.
                    let host: heapless::String<{ LABEL_MAX - VIA_REDIRECT.len() }> = text(u.host);
                    let _ = label.push_str(&host);
                    let _ = label.push_str(VIA_REDIRECT);
                } else {
                    label = text(u.host);
                }
            }
            Via::Url
        }
        Source::Ble { peer: [a, b] } => {
            let _ = write!(label, "{a:02X}:{b:02X}");
            Via::Ble
        }
    };
    UpdateSource { via, label }
}

/// What the view needs besides the controller's state.
#[derive(Clone, Copy, Debug)]
pub struct Ctx<'a> {
    /// The running version.
    pub running: &'a str,
    /// The saved update URL (for a URL image's host).
    pub url: &'a str,
    /// An expected SHA-256 is saved.
    pub expected_sha: bool,
    /// Seconds left to decide on the waiting image (`State::left_s`).
    pub left_s: Option<u32>,
    /// The server's status of the failure shown (`Machine::http_status`).
    pub http_status: Option<u16>,
    /// A hop of the URL fetch was plain `http`: not encrypted (`Machine::url_plain`).
    pub plain: bool,
    /// The URL fetch followed a redirect (`Machine::url_redirected`).
    pub redirected: bool,
}

/// The waiting image as the decision sheet shows it.
pub fn pending(info: &PackageInfo, keys: &KeyFacts, src: Source, ctx: &Ctx<'_>) -> PendingImage {
    let custom = confirm_for(info, keys) == Confirm::Typed;
    // A version that does not parse could be older: it warns as a downgrade does.
    let maybe_older = matches!(info.newer, Some(Ordering::Less) | None);
    PendingImage {
        version: text(&info.version),
        trust: trust(info.trust),
        // The controller keeps no signer key; the sheet then says "foreign key" without one.
        key_prefix: None,
        // Equal to the flash read-back's hash: the image was staged only after they matched.
        sha256: info.sha256,
        no_key: !keys.has_key,
        // The URL fetcher verifies no server (its TLS checks no certificate, plain http has
        // none): say so for everything it downloaded, and that plain http is not encrypted.
        https_unverified: matches!(src, Source::Url { .. }) && !ctx.plain,
        plain_http: matches!(src, Source::Url { .. }) && ctx.plain,
        downgrade_from: maybe_older.then(|| text(ctx.running)),
        same_version: info.newer == Some(Ordering::Equal),
        source: source(src, ctx.url, ctx.redirected),
        custom,
        // The controller sets a deadline only for the typed confirmation; never shown otherwise.
        left_s: if custom { ctx.left_s } else { None },
    }
}

/// How a version compares with the running one, in the UI's words.
pub const fn version_cmp(newer: Option<Ordering>) -> VersionCmp {
    match newer {
        Some(Ordering::Greater) => VersionCmp::Newer,
        Some(Ordering::Equal) => VersionCmp::Same,
        Some(Ordering::Less) => VersionCmp::Older,
        None => VersionCmp::Unknown,
    }
}

/// The controller's state as the UI's. A checked header is the update URL's (the web page's
/// check changes no state).
pub fn state(s: &State, ctx: &Ctx<'_>) -> UpdateState {
    match s {
        State::Idle => UpdateState::Idle,
        State::Checking => UpdateState::Checking,
        State::Checked(info) => UpdateState::Checked {
            version: text(&info.version),
            trust: trust(info.trust),
            cmp: version_cmp(info.newer),
            size: Some(info.image_len),
        },
        State::Receiving {
            src,
            got,
            total,
            resumes,
            resuming,
        } => UpdateState::Receiving {
            source: source(*src, ctx.url, ctx.redirected),
            got: *got,
            total: *total,
            resumes: *resumes,
            resuming: *resuming,
        },
        State::Verifying => UpdateState::Verifying,
        State::AwaitDecision {
            info, keys, source, ..
        } => UpdateState::AwaitDecision(pending(info, keys, *source, ctx)),
        State::Activated { info } => UpdateState::Activated {
            version: text(&info.version),
        },
        State::Failed(r) => UpdateState::Failed {
            reason: fail_reason(*r, ctx.expected_sha),
            http_status: ctx.http_status,
        },
    }
}

/// The UI's decision as the controller's.
pub const fn decision(d: UiDecision) -> Decision {
    match d {
        UiDecision::RestartNow => Decision::RestartNow,
        UiDecision::Later => Decision::Later,
        UiDecision::Discard => Decision::Discard,
        UiDecision::InstallRestart { hex4 } => Decision::InstallRestart { hex4 },
        UiDecision::InstallLater { hex4 } => Decision::InstallLater { hex4 },
    }
}

/// Why the controller refused a decision, as the UI's refusal. Only wrong hash characters keep
/// the sheet open (to type again); the rest close it, and the state shows what is left.
pub const fn decide_err(e: DecideError) -> UpdateErr {
    match e {
        DecideError::WrongHex => UpdateErr::WrongCode,
        DecideError::Failed(Reason::Unconfirmed) => UpdateErr::Unconfirmed,
        DecideError::Failed(Reason::Busy) => UpdateErr::Busy,
        DecideError::NotWaiting
        | DecideError::TooSoon
        | DecideError::WrongChoice
        | DecideError::Expired
        | DecideError::WrongImage
        | DecideError::Failed(_) => UpdateErr::NotNow,
    }
}

/// The saved settings, as the controller holds them.
#[derive(Clone, Copy)]
pub struct Saved<'a> {
    /// The WiFi name.
    pub ssid: &'a str,
    /// A WiFi password is saved.
    pub pwd_saved: bool,
    /// The update URL (empty: none).
    pub url: &'a str,
    /// The expected image SHA-256.
    pub sha: Option<[u8; 32]>,
}

impl core::fmt::Debug for Saved<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Saved")
            .field("ssid_len", &self.ssid.len())
            .field("pwd_saved", &self.pwd_saved)
            .field("url_len", &self.url.len())
            .field("sha", &self.sha.is_some())
            .finish()
    }
}

/// The settings as the form shows them (never the password).
pub fn settings(s: &Saved<'_>) -> UpdateSettings {
    UpdateSettings {
        ssid: text(s.ssid),
        pwd_saved: s.pwd_saved,
        url: em_ui::update::Secret::from_str_lossy(s.url),
        has_expected_sha: s.sha.is_some(),
    }
}

/// What a settings save changes. `Debug` shows no value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SavePlan<'a> {
    /// New WiFi settings: the name, and the password (`None`: keep the saved one; `Some("")`:
    /// forget it). `None` when neither changed.
    pub wifi: Option<(&'a str, Option<&'a str>)>,
    /// A new update URL and expected SHA-256; `None` when neither changed.
    pub url: Option<(&'a str, Option<[u8; 32]>)>,
}

impl core::fmt::Debug for SavePlan<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SavePlan")
            .field("wifi", &self.wifi.is_some())
            .field("url", &self.url.is_some())
            .finish()
    }
}

/// Checks a whole settings save against `saved` and says what it changes.
///
/// # Errors
///
/// [`UpdateErr::Invalid`]: a WiFi name or password the station could never use (a name of 1 to
/// 32 bytes, a password empty or 8 to [`PREFS_PWD_MAX`] bytes, no NUL), or a URL that does not
/// parse. [`UpdateErr::TooLong`]: a URL longer than [`URL_MAX_WITH_SHA`] with an expected
/// SHA-256 kept or set.
pub fn plan_save<'a>(
    saved: &Saved<'_>,
    ssid: &'a str,
    pwd: &'a PwdChange,
    url: &'a str,
    sha: ShaChange,
) -> Result<SavePlan<'a>, UpdateErr> {
    let new_pwd: Option<&'a str> = match pwd {
        PwdChange::Keep => None,
        PwdChange::Clear => Some(""),
        PwdChange::Set(p) => {
            Some(core::str::from_utf8(p.as_bytes()).map_err(|_| UpdateErr::Invalid)?)
        }
    };
    let wifi = (ssid != saved.ssid || new_pwd.is_some()).then_some((ssid, new_pwd));
    if let Some((ssid, pwd)) = wifi {
        // A kept password was checked when it was saved.
        let pwd_len = pwd.map_or(8, str::len);
        if !creds_usable(ssid.len(), pwd_len)
            || pwd_len > PREFS_PWD_MAX
            || ssid.contains('\0')
            || pwd.is_some_and(|p| p.contains('\0'))
        {
            return Err(UpdateErr::Invalid);
        }
    }
    let new_sha = match sha {
        ShaChange::Keep => saved.sha,
        ShaChange::Clear => None,
        ShaChange::Set(h) => Some(h),
    };
    if !url.is_empty() && parse_url(url).is_err() {
        return Err(if url.len() > URL_MAX {
            UpdateErr::TooLong
        } else {
            UpdateErr::Invalid
        });
    }
    if new_sha.is_some() && url.len() > URL_MAX_WITH_SHA {
        return Err(UpdateErr::TooLong);
    }
    let url_part = (url != saved.url || new_sha != saved.sha).then_some((url, new_sha));
    Ok(SavePlan {
        wifi,
        url: url_part,
    })
}

/// Why the controller refused a setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveError {
    /// The WiFi name or password.
    Wifi,
    /// The URL does not parse.
    Url,
    /// The URL is too long to be saved with the expected SHA-256.
    TooLong,
}

/// The controller calls the UI's commands need (the firmware passes its UI capability along).
pub trait Controller {
    /// The state now.
    fn state(&self) -> State;
    /// The decision about the image whose SHA-256 is `sha256`.
    ///
    /// # Errors
    ///
    /// The controller's refusal.
    fn decide(&mut self, d: Decision, sha256: &[u8; 32]) -> Result<Decided, DecideError>;
    /// Stops a session, or clears a failed state; `true` if it did.
    fn cancel(&mut self) -> bool;
    /// Opens or closes the web upload window.
    fn web_window(&mut self, open: bool);
    /// Whether no update can start before a restart (see
    /// [`Machine::restart_first`](super::controller::Machine::restart_first)).
    fn restart_first(&self) -> bool;
    /// Whether Bluetooth uploads are locked (after failed or discarded updates).
    fn ble_locked(&self) -> bool;
    /// Allows Bluetooth uploads again.
    fn ble_unlock(&mut self);
    /// The saved settings, for [`plan_save`]; `f` sees them.
    fn with_saved(
        &self,
        f: &mut dyn FnMut(&Saved<'_>) -> Result<(), UpdateErr>,
    ) -> Result<(), UpdateErr>;
    /// Sets the WiFi name and password (`None`: keep it).
    ///
    /// # Errors
    ///
    /// The controller's refusal.
    fn set_wifi(&mut self, ssid: &str, pwd: Option<&str>) -> Result<(), SaveError>;
    /// Sets the update URL and the expected SHA-256.
    ///
    /// # Errors
    ///
    /// The controller's refusal.
    fn set_update_url(&mut self, url: &str, sha: Option<[u8; 32]>) -> Result<(), SaveError>;
    /// Starts a fetch from the update URL: a check of its header, or the download.
    ///
    /// # Errors
    ///
    /// The UI's refusal ([`UpdateErr::Busy`], or [`UpdateErr::Invalid`] with no URL saved).
    fn fetch(&mut self, f: Fetch) -> Result<(), UpdateErr>;
    /// Turns the hotspot window on or off.
    ///
    /// # Errors
    ///
    /// The UI's refusal; [`UpdateErr::Unavailable`] (the default) on a handheld built without
    /// the hotspot.
    fn hotspot(&mut self, on: bool) -> Result<(), UpdateErr> {
        let _ = on;
        Err(UpdateErr::Unavailable)
    }
}

/// What a fetch from the update URL does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// Reads the package header: shows its version and whether it is newer.
    Check,
    /// Downloads the image the check found into the inactive slot.
    Install,
}

const fn save_err(e: SaveError) -> UpdateErr {
    match e {
        SaveError::Wifi | SaveError::Url => UpdateErr::Invalid,
        SaveError::TooLong => UpdateErr::TooLong,
    }
}

/// The hash of the installed image waiting for a restart, if any.
fn activated_sha(c: &dyn Controller) -> Option<[u8; 32]> {
    match c.state() {
        State::Activated { info } => Some(info.sha256),
        _ => None,
    }
}

/// Runs one UI command on the controller.
///
/// # Errors
///
/// The UI's refusal: the hotspot's ([`UpdateErr::Unavailable`] in a build without it),
/// [`UpdateErr::NotNow`] for an unlock of Bluetooth uploads that are not locked, [`UpdateErr::NotNow`] for a command the state does not take
/// ("Install" needs a checked newer image, "Install anyway" any checked image),
/// [`UpdateErr::RestartFirst`] for every way to another update once an installed one was taken
/// back, and the fetches', decisions' and settings' refusals.
pub fn run(c: &mut dyn Controller, cmd: UpdateCmd) -> Result<(), UpdateErr> {
    let starts = matches!(
        cmd,
        UpdateCmd::Hotspot(true)
            | UpdateCmd::WebWindow(true)
            | UpdateCmd::BleUnlock
            | UpdateCmd::Check
            | UpdateCmd::Install
            | UpdateCmd::InstallAnyway
    );
    if starts && c.restart_first() {
        return Err(UpdateErr::RestartFirst);
    }
    match cmd {
        UpdateCmd::Hotspot(on) => c.hotspot(on),
        UpdateCmd::BleUnlock => {
            if !c.ble_locked() {
                return Err(UpdateErr::NotNow);
            }
            c.ble_unlock();
            Ok(())
        }
        UpdateCmd::Check => c.fetch(Fetch::Check),
        UpdateCmd::Install => match c.state() {
            State::Checked(info) if info.newer == Some(Ordering::Greater) => {
                c.fetch(Fetch::Install)
            }
            _ => Err(UpdateErr::NotNow),
        },
        UpdateCmd::InstallAnyway => match c.state() {
            State::Checked(_) => c.fetch(Fetch::Install),
            _ => Err(UpdateErr::NotNow),
        },
        UpdateCmd::Cancel => {
            if c.cancel() || c.state() == State::Idle {
                Ok(())
            } else {
                Err(UpdateErr::NotNow)
            }
        }
        UpdateCmd::Decide {
            decision: d,
            sha256,
        } => c
            .decide(decision(d), &sha256)
            .map(|_| ())
            .map_err(decide_err),
        // Restart into the installed image, or take it back: the decisions on it.
        UpdateCmd::Restart => {
            let sha = activated_sha(c).ok_or(UpdateErr::NotNow)?;
            c.decide(Decision::RestartNow, &sha)
                .map(|_| ())
                .map_err(decide_err)
        }
        UpdateCmd::DiscardStaged => {
            let sha = activated_sha(c).ok_or(UpdateErr::NotNow)?;
            c.decide(Decision::Discard, &sha)
                .map(|_| ())
                .map_err(decide_err)
        }
        UpdateCmd::WebWindow(open) => {
            c.web_window(open);
            Ok(())
        }
        UpdateCmd::SaveSettings {
            ssid,
            pwd,
            url,
            expected_sha,
        } => {
            let mut plan: Option<SavePlan<'_>> = None;
            // The plan borrows the command's own fields, not the saved settings.
            let (ssid, url) = (ssid.as_str(), url.as_str());
            c.with_saved(&mut |saved| {
                plan = Some(plan_save(saved, ssid, &pwd, url, expected_sha)?);
                Ok(())
            })?;
            let Some(plan) = plan else {
                return Err(UpdateErr::Invalid);
            };
            if let Some((url, sha)) = plan.url {
                c.set_update_url(url, sha).map_err(save_err)?;
            }
            if let Some((ssid, pwd)) = plan.wifi {
                c.set_wifi(ssid, pwd).map_err(save_err)?;
            }
            Ok(())
            // `pwd` (and its copy of the password) is wiped as it drops here.
        }
    }
}

/// Keeps the view's `rev`: it moves whenever anything but a countdown changed since the last
/// view. Countdowns count down in the UI between reads.
///
/// It keeps a 64-bit fingerprint of the last view rather than a copy: comparing whole views
/// cost about 3 KiB of flash and a view's worth of RAM. Two different views with the same
/// fingerprint (about one chance in 2^64 per change) would only leave the screen as it was
/// until the next change.
#[derive(Debug, Default)]
pub struct Revs {
    last: Option<u64>,
    rev: u32,
}

/// FNV-1a, 64-bit: a small, fixed hash for [`Revs`] (not for anything an attacker chooses to
/// collide; a collision here only delays a redraw).
struct Fnv(u64);

impl core::hash::Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// The fingerprint of `v` without its countdowns' values (only whether there is one) and its
/// `rev`. `v` is put back as it was.
fn fingerprint(v: &mut UpdateView) -> u64 {
    use core::hash::{Hash as _, Hasher as _};
    fn zero(x: &mut Option<u32>) -> Option<u32> {
        let was = *x;
        *x = x.map(|_| 0);
        was
    }
    let rev = core::mem::take(&mut v.rev);
    let confirm = zero(&mut v.confirm_left_s);
    let web = v.web.as_mut().map(|w| core::mem::take(&mut w.left_s));
    let img = match &mut v.state {
        UpdateState::AwaitDecision(img) => zero(&mut img.left_s),
        _ => None,
    };
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    v.hash(&mut h);
    v.rev = rev;
    v.confirm_left_s = confirm;
    if let (Some(w), Some(left)) = (v.web.as_mut(), web) {
        w.left_s = left;
    }
    if let UpdateState::AwaitDecision(i) = &mut v.state {
        i.left_s = img;
    }
    h.finish()
}

impl Revs {
    /// A fresh counter: the first view gets `rev` 1.
    pub const fn new() -> Self {
        Self { last: None, rev: 0 }
    }

    /// Sets `v.rev`: the last one when only countdowns changed, the next one otherwise.
    pub fn stamp(&mut self, v: &mut UpdateView) {
        let key = fingerprint(v);
        if self.last != Some(key) {
            self.rev = self.rev.wrapping_add(1);
            self.last = Some(key);
        }
        v.rev = self.rev;
    }
}

#[cfg(test)]
mod tests {
    extern crate alloc;

    use alloc::vec::Vec;
    use em_ui::update::{Password, Secret, Version, WebWindow};
    use zeroize::Zeroizing;

    use super::*;

    const RUNNING: &str = "1.19.0.3";

    fn ctx(left_s: Option<u32>) -> Ctx<'static> {
        Ctx {
            running: RUNNING,
            url: "https://dl.example.org/fw/tdeck.ota",
            expected_sha: false,
            left_s,
            http_status: None,
            plain: false,
            redirected: false,
        }
    }

    fn info(trust: Trust, newer: Option<Ordering>) -> PackageInfo {
        let mut sha = [0x22; 32];
        sha[0] = 0x5e;
        PackageInfo {
            version: heapless::String::try_from("1.19.0.4").unwrap(),
            trust,
            image_len: 1000,
            sha256: sha,
            newer,
        }
    }

    const OURS: KeyFacts = KeyFacts {
        has_key: true,
        same_key: true,
        release_flavour: true,
    };
    const BLE: Source = Source::Ble { peer: [0x4f, 0x2a] };
    const WEB: Source = Source::Web {
        client: [192, 168, 1, 23],
    };

    fn waiting(i: PackageInfo, keys: KeyFacts, source: Source) -> State {
        State::AwaitDecision {
            info: i,
            keys,
            source,
            deadline: None,
        }
    }

    fn img(s: UpdateState) -> PendingImage {
        match s {
            UpdateState::AwaitDecision(i) => i,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_signed_newer_image_is_plain_and_has_no_countdown() {
        let i = info(Trust::Signed, Some(Ordering::Greater));
        // Even if a deadline were reported, a signed image shows none.
        let p = img(state(&waiting(i.clone(), OURS, WEB), &ctx(Some(77))));
        assert_eq!(p.trust, UiTrust::Signed);
        assert!(!p.custom && !p.needs_code());
        assert_eq!(p.left_s, None);
        assert_eq!(p.downgrade_from, None);
        assert!(!p.no_key);
        assert_eq!(p.sha256, i.sha256);
        assert_eq!(p.version.as_str(), "1.19.0.4");
        assert_eq!(p.source.via, Via::Web);
        assert_eq!(p.source.label.as_str(), "192.168.1.23");
    }

    /// The running version (`FIRMWARE_VERSION`) is shown whole, a candidate's number too.
    #[test]
    fn the_longest_running_version_is_not_cut() {
        const { assert!(em_ui::update::VERSION_MAX >= embermesh::version::FIRMWARE_VERSION_MAX) }
        let running = "EmberMesh v1.19.0.1-rc.10";
        let ctx = Ctx {
            running,
            ..ctx(None)
        };
        let p = pending(&info(Trust::Signed, Some(Ordering::Less)), &OURS, WEB, &ctx);
        assert_eq!(p.downgrade_from.as_deref(), Some(running));
    }

    #[test]
    fn every_image_the_controller_wants_typed_is_custom_with_its_countdown() {
        let cases = [
            // Unsigned, newer.
            (
                info(Trust::Unsigned, Some(Ordering::Greater)),
                KeyFacts::default(),
            ),
            // Another key.
            (info(Trust::ForeignKey, Some(Ordering::Greater)), OURS),
            // Signed, but the same version, an older one, or one that does not parse.
            (info(Trust::Signed, Some(Ordering::Equal)), OURS),
            (info(Trust::Signed, Some(Ordering::Less)), OURS),
            (info(Trust::Signed, None), OURS),
            // Signed and newer, but it would drop or change the key, or is a bench build.
            (
                info(Trust::Signed, Some(Ordering::Greater)),
                KeyFacts::default(),
            ),
            (
                info(Trust::Signed, Some(Ordering::Greater)),
                KeyFacts {
                    same_key: false,
                    ..OURS
                },
            ),
            (
                info(Trust::Signed, Some(Ordering::Greater)),
                KeyFacts {
                    release_flavour: false,
                    ..OURS
                },
            ),
        ];
        for (i, keys) in cases {
            assert_eq!(confirm_for(&i, &keys), Confirm::Typed);
            let p = img(state(&waiting(i.clone(), keys, WEB), &ctx(Some(117))));
            assert!(p.custom && p.needs_code(), "{i:?} {keys:?}");
            assert_eq!(p.left_s, Some(117));
            assert_eq!(p.no_key, !keys.has_key);
            // The same version is no downgrade, and says so.
            let same = i.newer == Some(Ordering::Equal);
            let newer = i.newer == Some(Ordering::Greater);
            assert_eq!(p.same_version, same, "{i:?}");
            assert_eq!(
                p.downgrade_from.as_deref(),
                (!same && !newer).then_some(RUNNING),
                "{i:?}"
            );
            assert_eq!(p.trust, trust(i.trust));
        }
    }

    #[test]
    fn the_source_names_the_other_end() {
        let i = info(Trust::Unsigned, None);
        let p = img(state(
            &waiting(i.clone(), OURS, Source::Url { fetch: 1 }),
            &ctx(None),
        ));
        assert_eq!(p.source.via, Via::Url);
        assert_eq!(p.source.label.as_str(), "dl.example.org");
        let c = Ctx {
            url: "not a url",
            ..ctx(None)
        };
        let p = img(state(
            &waiting(i.clone(), OURS, Source::Url { fetch: 1 }),
            &c,
        ));
        assert!(p.source.label.is_empty());
        let p = img(state(&waiting(i, OURS, BLE), &ctx(None)));
        assert_eq!(p.source.via, Via::Ble);
        assert_eq!(p.source.label.as_str(), "4F:2A");
        let p = img(state(
            &waiting(
                info(Trust::Signed, None),
                OURS,
                Source::Ble { peer: [0, 0x0a] },
            ),
            &ctx(None),
        ));
        assert_eq!(p.source.label.as_str(), "00:0A");
    }

    #[test]
    fn the_other_states_map_one_to_one() {
        let c = ctx(None);
        let i = info(Trust::Signed, Some(Ordering::Greater));
        assert_eq!(state(&State::Idle, &c), UpdateState::Idle);
        assert_eq!(state(&State::Checking, &c), UpdateState::Checking);
        assert_eq!(
            state(&State::Checked(i.clone()), &c),
            UpdateState::Checked {
                version: Version::try_from("1.19.0.4").unwrap(),
                trust: UiTrust::Signed,
                cmp: VersionCmp::Newer,
                size: Some(1000),
            }
        );
        for (newer, cmp) in [
            (Some(Ordering::Equal), VersionCmp::Same),
            (Some(Ordering::Less), VersionCmp::Older),
            (None, VersionCmp::Unknown),
        ] {
            let UpdateState::Checked { cmp: got, .. } =
                state(&State::Checked(info(Trust::Unsigned, newer)), &c)
            else {
                panic!()
            };
            assert_eq!(got, cmp);
        }
        assert_eq!(state(&State::Verifying, &c), UpdateState::Verifying);
        let UpdateState::Receiving {
            source,
            got,
            total,
            resumes,
            resuming,
        } = state(
            &State::Receiving {
                src: WEB,
                got: 4096,
                total: 9000,
                resumes: 2,
                resuming: true,
            },
            &c,
        )
        else {
            panic!()
        };
        assert_eq!(
            (source.via, got, total, resumes, resuming),
            (Via::Web, 4096, 9000, 2, true)
        );
        assert_eq!(
            state(&State::Activated { info: i }, &c),
            UpdateState::Activated {
                version: Version::try_from("1.19.0.4").unwrap()
            }
        );
        for (r, want) in [
            (Reason::Hash, FailReason::Hash),
            (Reason::Flash, FailReason::Flash),
            (Reason::Timeout, FailReason::Timeout),
            (Reason::Declined, FailReason::Cancelled),
            (Reason::Cancelled, FailReason::Cancelled),
            (Reason::Network, FailReason::Stalled),
            (Reason::Header, FailReason::BadHeader),
            (Reason::Busy, FailReason::Busy),
            (Reason::RestartFirst, FailReason::RestartFirst),
            (Reason::Signature, FailReason::NoExpectedSha),
        ] {
            assert_eq!(
                state(&State::Failed(r), &c),
                UpdateState::Failed {
                    reason: want,
                    http_status: None
                },
                "{r:?}"
            );
        }
        assert_eq!(
            fail_reason(Reason::Signature, true),
            FailReason::ShaMismatch
        );
    }

    /// A controller that records what it was asked.
    struct Fake {
        state: State,
        decide: Result<Decided, DecideError>,
        cancel: bool,
        ssid: heapless::String<32>,
        pwd_saved: bool,
        url: heapless::String<200>,
        sha: Option<[u8; 32]>,
        log: Vec<alloc::string::String>,
        decided: Vec<(Decision, [u8; 32])>,
        set_url_err: Option<SaveError>,
        fetch_err: Option<UpdateErr>,
        ble_locked: bool,
        restart_first: bool,
    }

    impl Fake {
        fn new(state: State) -> Self {
            Self {
                state,
                decide: Ok(Decided::Installed),
                cancel: false,
                ssid: heapless::String::try_from("Home").unwrap(),
                pwd_saved: true,
                url: heapless::String::new(),
                sha: None,
                log: Vec::new(),
                decided: Vec::new(),
                set_url_err: None,
                fetch_err: None,
                ble_locked: false,
                restart_first: false,
            }
        }
    }

    impl Controller for Fake {
        fn state(&self) -> State {
            self.state.clone()
        }
        fn decide(&mut self, d: Decision, sha256: &[u8; 32]) -> Result<Decided, DecideError> {
            self.decided.push((d, *sha256));
            self.decide
        }
        fn cancel(&mut self) -> bool {
            self.log.push("cancel".into());
            self.cancel
        }
        fn web_window(&mut self, open: bool) {
            self.log.push(alloc::format!("web {open}"));
        }
        fn restart_first(&self) -> bool {
            self.restart_first
        }
        fn ble_locked(&self) -> bool {
            self.ble_locked
        }
        fn ble_unlock(&mut self) {
            self.log.push("ble unlock".into());
            self.ble_locked = false;
        }
        fn with_saved(
            &self,
            f: &mut dyn FnMut(&Saved<'_>) -> Result<(), UpdateErr>,
        ) -> Result<(), UpdateErr> {
            f(&Saved {
                ssid: &self.ssid,
                pwd_saved: self.pwd_saved,
                url: &self.url,
                sha: self.sha,
            })
        }
        fn set_wifi(&mut self, ssid: &str, pwd: Option<&str>) -> Result<(), SaveError> {
            // The password's length only: tests never print it.
            self.log
                .push(alloc::format!("wifi {ssid} {:?}", pwd.map(str::len)));
            Ok(())
        }
        fn set_update_url(&mut self, url: &str, sha: Option<[u8; 32]>) -> Result<(), SaveError> {
            if let Some(e) = self.set_url_err {
                return Err(e);
            }
            self.log
                .push(alloc::format!("url {} {:?}", url.len(), sha.map(|h| h[0])));
            Ok(())
        }
        fn fetch(&mut self, f: Fetch) -> Result<(), UpdateErr> {
            self.log.push(alloc::format!("fetch {f:?}"));
            self.fetch_err.map_or(Ok(()), Err)
        }
    }

    const SHA: [u8; 32] = [0x5e; 32];

    #[test]
    fn each_decision_goes_to_the_controller_with_its_hash() {
        for (ui, want) in [
            (UiDecision::RestartNow, Decision::RestartNow),
            (UiDecision::Later, Decision::Later),
            (UiDecision::Discard, Decision::Discard),
            (
                UiDecision::InstallRestart { hex4: *b"5e5e" },
                Decision::InstallRestart { hex4: *b"5e5e" },
            ),
            (
                UiDecision::InstallLater { hex4: *b"5e5e" },
                Decision::InstallLater { hex4: *b"5e5e" },
            ),
        ] {
            let mut c = Fake::new(State::Idle);
            let cmd = UpdateCmd::Decide {
                decision: ui,
                sha256: SHA,
            };
            assert_eq!(run(&mut c, cmd), Ok(()));
            assert_eq!(c.decided, [(want, SHA)]);
        }
    }

    #[test]
    fn each_refusal_of_a_decision_has_its_word() {
        for (e, want) in [
            (DecideError::WrongHex, UpdateErr::WrongCode),
            (DecideError::NotWaiting, UpdateErr::NotNow),
            (DecideError::TooSoon, UpdateErr::NotNow),
            (DecideError::WrongChoice, UpdateErr::NotNow),
            (DecideError::Expired, UpdateErr::NotNow),
            (DecideError::WrongImage, UpdateErr::NotNow),
            (DecideError::Failed(Reason::Flash), UpdateErr::NotNow),
            (
                DecideError::Failed(Reason::Unconfirmed),
                UpdateErr::Unconfirmed,
            ),
            (DecideError::Failed(Reason::Busy), UpdateErr::Busy),
        ] {
            let mut c = Fake::new(State::Idle);
            c.decide = Err(e);
            let cmd = UpdateCmd::Decide {
                decision: UiDecision::InstallRestart { hex4: *b"0000" },
                sha256: SHA,
            };
            assert_eq!(run(&mut c, cmd), Err(want), "{e:?}");
        }
    }

    #[test]
    fn restart_and_discard_staged_act_on_the_installed_image() {
        let i = info(Trust::Signed, Some(Ordering::Greater));
        let mut c = Fake::new(State::Activated { info: i.clone() });
        assert_eq!(run(&mut c, UpdateCmd::Restart), Ok(()));
        assert_eq!(run(&mut c, UpdateCmd::DiscardStaged), Ok(()));
        assert_eq!(
            c.decided,
            [
                (Decision::RestartNow, i.sha256),
                (Decision::Discard, i.sha256)
            ]
        );
        // Nothing installed: refused, nothing asked.
        let mut c = Fake::new(State::Idle);
        assert_eq!(run(&mut c, UpdateCmd::Restart), Err(UpdateErr::NotNow));
        assert_eq!(
            run(&mut c, UpdateCmd::DiscardStaged),
            Err(UpdateErr::NotNow)
        );
        assert!(c.decided.is_empty());
    }

    #[test]
    fn every_way_to_another_update_says_restart_first() {
        let mut c = Fake::new(State::Checked(info(Trust::Signed, Some(Ordering::Greater))));
        c.restart_first = true;
        c.ble_locked = true;
        for cmd in [
            UpdateCmd::Hotspot(true),
            UpdateCmd::WebWindow(true),
            UpdateCmd::BleUnlock,
            UpdateCmd::Check,
            UpdateCmd::Install,
            UpdateCmd::InstallAnyway,
        ] {
            let what = alloc::format!("{cmd:?}");
            assert_eq!(run(&mut c, cmd), Err(UpdateErr::RestartFirst), "{what}");
        }
        assert!(c.log.is_empty() && c.ble_locked);
        // What is open can still be closed.
        assert_eq!(run(&mut c, UpdateCmd::WebWindow(false)), Ok(()));
        assert_eq!(c.log, ["web false"]);
    }

    #[test]
    fn check_and_install_start_url_fetches() {
        let mut c = Fake::new(State::Idle);
        assert_eq!(run(&mut c, UpdateCmd::Check), Ok(()));
        assert_eq!(c.log, ["fetch Check"]);
        c.fetch_err = Some(UpdateErr::Busy);
        assert_eq!(run(&mut c, UpdateCmd::Check), Err(UpdateErr::Busy));
        // Install takes a checked newer image only; Install anyway any checked image.
        let newer = info(Trust::Signed, Some(Ordering::Greater));
        let older = info(Trust::Signed, Some(Ordering::Less));
        let mut c = Fake::new(State::Checked(newer.clone()));
        assert_eq!(run(&mut c, UpdateCmd::Install), Ok(()));
        assert_eq!(run(&mut c, UpdateCmd::InstallAnyway), Ok(()));
        assert_eq!(c.log, ["fetch Install", "fetch Install"]);
        let mut c = Fake::new(State::Checked(older));
        assert_eq!(run(&mut c, UpdateCmd::Install), Err(UpdateErr::NotNow));
        assert_eq!(run(&mut c, UpdateCmd::InstallAnyway), Ok(()));
        let mut c = Fake::new(State::Checked(info(Trust::Unsigned, None)));
        assert_eq!(run(&mut c, UpdateCmd::Install), Err(UpdateErr::NotNow));
        for st in [
            State::Idle,
            State::Checking,
            State::Failed(Reason::Dns),
            State::Verifying,
        ] {
            let mut c = Fake::new(st);
            assert_eq!(run(&mut c, UpdateCmd::Install), Err(UpdateErr::NotNow));
            assert_eq!(
                run(&mut c, UpdateCmd::InstallAnyway),
                Err(UpdateErr::NotNow)
            );
            assert!(c.log.is_empty());
        }
    }

    #[test]
    fn a_url_failure_shows_its_words_and_status() {
        let mut c = ctx(None);
        c.http_status = Some(404);
        for (r, want, status) in [
            (Reason::Http, FailReason::Http, Some(404)),
            (Reason::Dns, FailReason::Dns, Some(404)),
            (Reason::Tls, FailReason::Tls, Some(404)),
            (Reason::Stalled, FailReason::Stalled, Some(404)),
            (Reason::ResumeRefused, FailReason::ResumeRefused, Some(404)),
            (Reason::Changed, FailReason::Changed, Some(404)),
            (Reason::NoWifi, FailReason::NoWifi, Some(404)),
        ] {
            assert_eq!(
                state(&State::Failed(r), &c),
                UpdateState::Failed {
                    reason: want,
                    http_status: status
                },
                "{r:?}"
            );
        }
        assert_eq!(
            FailReason::Http.text_with(c.http_status).as_str(),
            "Server answered 404. Check the URL."
        );
    }

    #[test]
    fn every_url_image_is_marked_unverified_and_plain_http_unencrypted() {
        const URL: Source = Source::Url { fetch: 1 };
        let i = info(Trust::Unsigned, None);
        let mut c = ctx(None);
        let p = img(state(&waiting(i.clone(), OURS, URL), &c));
        assert!(p.https_unverified && !p.plain_http);
        c.plain = true;
        let p = img(state(&waiting(i.clone(), OURS, URL), &c));
        assert!(!p.https_unverified && p.plain_http);
        // The web page and Bluetooth are not the URL's.
        for src in [WEB, BLE] {
            let p = img(state(&waiting(i.clone(), OURS, src), &c));
            assert!(!p.https_unverified && !p.plain_http);
        }
    }

    #[test]
    fn a_redirected_url_image_says_so_in_its_label() {
        const URL: Source = Source::Url { fetch: 1 };
        let i = info(Trust::Unsigned, None);
        let mut c = ctx(None);
        c.redirected = true;
        let p = img(state(&waiting(i.clone(), OURS, URL), &c));
        assert_eq!(p.source.label.as_str(), "dl.example.org via redirect");
        // A long host is cut, the note kept.
        let long = "https://a-very-long-host-name-for-updates.example.org/x.ota";
        c.url = long;
        let p = img(state(&waiting(i.clone(), OURS, URL), &c));
        assert!(p.source.label.ends_with(VIA_REDIRECT));
        assert!(p.source.label.starts_with("a-very-long-host"));
        assert_eq!(p.source.label.len(), LABEL_MAX);
        // Not for the web page.
        let p = img(state(&waiting(i, OURS, WEB), &c));
        assert!(!p.source.label.contains("redirect"));
    }

    #[test]
    fn a_controller_without_the_hotspot_says_unavailable() {
        let mut c = Fake::new(State::Idle);
        assert_eq!(
            run(&mut c, UpdateCmd::Hotspot(true)),
            Err(UpdateErr::Unavailable)
        );
        assert!(c.log.is_empty() && c.decided.is_empty());
    }

    #[test]
    fn bluetooth_unlocks_only_when_locked() {
        let mut c = Fake::new(State::Idle);
        assert_eq!(run(&mut c, UpdateCmd::BleUnlock), Err(UpdateErr::NotNow));
        assert!(c.log.is_empty());
        c.ble_locked = true;
        assert_eq!(run(&mut c, UpdateCmd::BleUnlock), Ok(()));
        assert_eq!(c.log, ["ble unlock"]);
        assert!(!c.ble_locked);
    }

    #[test]
    fn the_bluetooth_row_takes_its_reasons_in_order() {
        let ready = BleRowFacts {
            enabled: true,
            live_pin_default: false,
            saved_pin_default: false,
            locked: false,
            busy: false,
            any_stored: true,
            any_trusted: true,
        };
        assert_eq!(ble_upload(ready), BleUpload::Ready);
        let all_bad = BleRowFacts {
            enabled: false,
            live_pin_default: true,
            saved_pin_default: true,
            locked: true,
            busy: true,
            any_stored: true,
            any_trusted: false,
        };
        assert_eq!(ble_upload(all_bad), BleUpload::Off);
        let on = BleRowFacts {
            enabled: true,
            ..all_bad
        };
        assert_eq!(ble_upload(on), BleUpload::PinDefault);
        let restart = BleRowFacts {
            saved_pin_default: false,
            ..on
        };
        assert_eq!(ble_upload(restart), BleUpload::PinRestart);
        let saved = BleRowFacts {
            live_pin_default: false,
            ..on
        };
        assert_eq!(ble_upload(saved), BleUpload::PinDefault);
        let pins = BleRowFacts {
            live_pin_default: false,
            saved_pin_default: false,
            ..on
        };
        assert_eq!(ble_upload(pins), BleUpload::Locked);
        let unlocked = BleRowFacts {
            locked: false,
            ..pins
        };
        assert_eq!(ble_upload(unlocked), BleUpload::Busy);
        let idle = BleRowFacts {
            busy: false,
            ..unlocked
        };
        assert_eq!(ble_upload(idle), BleUpload::NotTrustedHint);
        // No bond at all: ready to pair one.
        let none = BleRowFacts {
            any_stored: false,
            ..idle
        };
        assert_eq!(ble_upload(none), BleUpload::Ready);
    }

    #[test]
    fn the_bluetooth_failures_read_as_such() {
        for (r, f) in [
            (Reason::PinDefault, FailReason::BlePinDefault),
            (Reason::PinRestart, FailReason::BlePinRestart),
            (Reason::NotBonded, FailReason::BleNotTrusted),
            (Reason::NotTrusted, FailReason::BleNotTrusted),
            (Reason::Protocol, FailReason::BleLinkLost),
            (Reason::LinkLost, FailReason::BleLinkLost),
        ] {
            assert_eq!(fail_reason(r, false), f, "{r:?}");
        }
    }

    #[test]
    fn cancel_and_the_web_window() {
        let mut c = Fake::new(State::Failed(Reason::Hash));
        c.cancel = true;
        assert_eq!(run(&mut c, UpdateCmd::Cancel), Ok(()));
        // Nothing to cancel while idle is fine; while an image waits it is not.
        let mut c = Fake::new(State::Idle);
        assert_eq!(run(&mut c, UpdateCmd::Cancel), Ok(()));
        let mut c = Fake::new(waiting(info(Trust::Unsigned, None), OURS, WEB));
        assert_eq!(run(&mut c, UpdateCmd::Cancel), Err(UpdateErr::NotNow));
        let mut c = Fake::new(State::Idle);
        assert_eq!(run(&mut c, UpdateCmd::WebWindow(true)), Ok(()));
        assert_eq!(run(&mut c, UpdateCmd::WebWindow(false)), Ok(()));
        assert_eq!(c.log, ["web true", "web false"]);
    }

    fn password(s: &str) -> PwdChange {
        let mut p = Password::new();
        for ch in s.chars() {
            assert!(p.push(ch));
        }
        PwdChange::Set(Zeroizing::new(p))
    }

    fn save(ssid: &str, pwd: PwdChange, url: &str, sha: ShaChange) -> UpdateCmd {
        UpdateCmd::SaveSettings {
            ssid: heapless::String::try_from(ssid).unwrap(),
            pwd,
            url: Secret::from_str_lossy(url),
            expected_sha: sha,
        }
    }

    #[test]
    fn a_save_writes_only_what_changed() {
        // Nothing changed: nothing written.
        let mut c = Fake::new(State::Idle);
        assert_eq!(
            run(&mut c, save("Home", PwdChange::Keep, "", ShaChange::Keep)),
            Ok(())
        );
        assert!(c.log.is_empty());
        // Password kept, cleared, set.
        let mut c = Fake::new(State::Idle);
        run(&mut c, save("Lab", PwdChange::Keep, "", ShaChange::Keep)).unwrap();
        run(&mut c, save("Home", PwdChange::Clear, "", ShaChange::Keep)).unwrap();
        run(
            &mut c,
            save("Home", password("correct horse"), "", ShaChange::Keep),
        )
        .unwrap();
        assert_eq!(
            c.log,
            ["wifi Lab None", "wifi Home Some(0)", "wifi Home Some(13)"]
        );
    }

    #[test]
    fn a_save_keeps_clears_or_sets_the_hash() {
        let url = "http://10.0.0.2/fw.ota";
        let mut c = Fake::new(State::Idle);
        c.url = heapless::String::try_from(url).unwrap();
        c.sha = Some([7; 32]);
        // Keep: unchanged, so not written.
        run(&mut c, save("Home", PwdChange::Keep, url, ShaChange::Keep)).unwrap();
        assert!(c.log.is_empty());
        // Keep with a new URL: the saved hash goes with it.
        run(
            &mut c,
            save("Home", PwdChange::Keep, "http://h/x.ota", ShaChange::Keep),
        )
        .unwrap();
        run(&mut c, save("Home", PwdChange::Keep, url, ShaChange::Clear)).unwrap();
        run(
            &mut c,
            save("Home", PwdChange::Keep, url, ShaChange::Set([9; 32])),
        )
        .unwrap();
        assert_eq!(c.log, ["url 14 Some(7)", "url 22 None", "url 22 Some(9)"]);
    }

    fn long_url(n: usize) -> alloc::string::String {
        let mut u = alloc::string::String::from("http://h.example/");
        while u.len() < n - 4 {
            u.push('a');
        }
        u.push_str(".ota");
        assert_eq!(u.len(), n);
        u
    }

    #[test]
    fn a_url_too_long_for_its_hash_is_refused_and_nothing_is_saved() {
        let fits = long_url(URL_MAX_WITH_SHA);
        let over = long_url(URL_MAX_WITH_SHA + 1);
        // Set with a new hash.
        let mut c = Fake::new(State::Idle);
        assert_eq!(
            run(
                &mut c,
                save("Lab", PwdChange::Keep, &over, ShaChange::Set([1; 32]))
            ),
            Err(UpdateErr::TooLong)
        );
        // Kept with the saved hash.
        c.sha = Some([2; 32]);
        assert_eq!(
            run(
                &mut c,
                save("Lab", password("12345678"), &over, ShaChange::Keep)
            ),
            Err(UpdateErr::TooLong)
        );
        // The WiFi change in the same save was not made either.
        assert!(c.log.is_empty());
        // At the limit, or without a hash, it fits.
        assert_eq!(
            run(
                &mut c,
                save("Home", PwdChange::Keep, &fits, ShaChange::Keep)
            ),
            Ok(())
        );
        assert_eq!(
            run(
                &mut c,
                save("Home", PwdChange::Keep, &over, ShaChange::Clear)
            ),
            Ok(())
        );
        // The controller's own refusal shows the same way.
        let mut c = Fake::new(State::Idle);
        c.set_url_err = Some(SaveError::TooLong);
        assert_eq!(
            run(
                &mut c,
                save("Home", PwdChange::Keep, &fits, ShaChange::Set([1; 32]))
            ),
            Err(UpdateErr::TooLong)
        );
        c.set_url_err = Some(SaveError::Url);
        assert_eq!(
            run(
                &mut c,
                save("Home", PwdChange::Keep, &fits, ShaChange::Clear)
            ),
            Err(UpdateErr::Invalid)
        );
    }

    #[test]
    fn unusable_settings_are_invalid() {
        let mut c = Fake::new(State::Idle);
        for cmd in [
            // A password under 8 bytes (the form cannot hold one longer than the prefs keep).
            save("Home", password("short"), "", ShaChange::Keep),
            // No name.
            save("", PwdChange::Keep, "", ShaChange::Keep),
            // A URL that does not parse.
            save("Home", PwdChange::Keep, "ftp://h/x.ota", ShaChange::Keep),
        ] {
            assert_eq!(run(&mut c, cmd), Err(UpdateErr::Invalid));
        }
        assert!(c.log.is_empty());
        // The longest password the prefs keep is fine, and an open network too.
        let max = "y".repeat(PREFS_PWD_MAX);
        assert_eq!(
            run(&mut c, save("Home", password(&max), "", ShaChange::Keep)),
            Ok(())
        );
        assert_eq!(
            run(&mut c, save("Home", PwdChange::Clear, "", ShaChange::Keep)),
            Ok(())
        );
    }

    #[test]
    fn the_settings_view_hides_the_hash_and_never_holds_a_password() {
        let s = settings(&Saved {
            ssid: "Home",
            pwd_saved: true,
            url: "http://h/x.ota",
            sha: Some([1; 32]),
        });
        assert_eq!(s.ssid.as_str(), "Home");
        assert!(s.pwd_saved && s.has_expected_sha);
        assert_eq!(s.url.as_str(), "http://h/x.ota");
        let d = alloc::format!(
            "{:?}",
            Saved {
                ssid: "Home",
                pwd_saved: true,
                url: "http://secret.example/x.ota",
                sha: None
            }
        );
        assert!(!d.contains("secret") && !d.contains("Home"), "{d}");
    }

    fn view() -> UpdateView {
        UpdateView::idle(RUNNING)
    }

    #[test]
    fn the_revision_moves_on_every_change_but_a_countdown() {
        let mut r = Revs::new();
        let mut v = view();
        r.stamp(&mut v);
        assert_eq!(v.rev, 1);
        let mut same = view();
        r.stamp(&mut same);
        assert_eq!(same.rev, 1, "nothing changed");
        // The web window opens: a change. Its countdown moves: not one.
        let mut w = view();
        w.web = Some(WebWindow {
            left_s: 1200,
            url: Secret::from_str_lossy("http://10.0.0.5/u#0000-0000"),
        });
        r.stamp(&mut w);
        assert_eq!(w.rev, 2);
        let mut w2 = w.clone();
        w2.web.as_mut().unwrap().left_s = 1199;
        r.stamp(&mut w2);
        assert_eq!(w2.rev, 2);
        // Its address arrives: a change.
        w2.web.as_mut().unwrap().url = Secret::from_str_lossy("http://10.0.0.5/u#0000-0001");
        r.stamp(&mut w2);
        assert_eq!(w2.rev, 3);
        // An image's countdown ticking is not a change; the image is.
        let p = pending(&info(Trust::Unsigned, None), &OURS, WEB, &ctx(Some(100)));
        let mut a = view();
        a.state = UpdateState::AwaitDecision(p.clone());
        r.stamp(&mut a);
        assert_eq!(a.rev, 4);
        let mut b = view();
        b.state = UpdateState::AwaitDecision(PendingImage {
            left_s: Some(42),
            ..p.clone()
        });
        r.stamp(&mut b);
        assert_eq!(b.rev, 4);
        // The stamp leaves every countdown as it was.
        let UpdateState::AwaitDecision(img) = &b.state else {
            panic!("waiting")
        };
        assert_eq!(img.left_s, Some(42));
        assert_eq!(w2.web.as_ref().map(|w| w.left_s), Some(1199));
        // Upload progress and the confirmation countdown's start are changes.
        let mut c = view();
        c.confirm_left_s = Some(40);
        r.stamp(&mut c);
        assert_eq!(c.rev, 5);
        let mut d = view();
        d.confirm_left_s = Some(39);
        r.stamp(&mut d);
        assert_eq!(d.rev, 5);
        assert_eq!(d.confirm_left_s, Some(39));
        let mut e = view();
        e.state = UpdateState::Receiving {
            source: source(WEB, "", false),
            got: 1,
            total: 2,
            resumes: 0,
            resuming: false,
        };
        r.stamp(&mut e);
        assert_eq!(e.rev, 6);
    }
}
