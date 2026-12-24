//! The firmware-update contract between the UI and the node (`no_std`, fixed-size strings).
//!
//! The node describes the whole update flow as one [`UpdateView`], which the UI reads through
//! [`UiNode::update_view`](crate::model::UiNode::update_view) whenever its `rev` moves, and
//! the UI asks for things with [`UpdateCmd`] through
//! [`UiNode::update_cmd`](crate::model::UiNode::update_cmd).
//!
//! Security rules these types carry (see the design review):
//!
//! * Nothing is activated before the user decides: a verified image waits in
//!   [`UpdateState::AwaitDecision`] and only a [`Decision`] moves it on.
//! * Text from an image (its version) and from the network (a source label) is untrusted; the
//!   UI shows it quoted and cleaned, and the trust level in fixed words of its own.
//! * Secrets never print: [`Password`] and [`Secret`] have a redacted `Debug`, and the password
//!   is wiped on drop ([`PwdChange::Set`] holds it in a [`Zeroizing`]).

use core::fmt;

use heapless::String;
use zeroize::{Zeroize, Zeroizing};

/// Longest version text kept (longer text is cut): the running version of a release candidate,
/// `EmberMesh v1.19.0.1-rc.10`, is the longest there is.
pub const VERSION_MAX: usize = 25;
/// Longest Wi-Fi name (802.11 SSID).
pub const SSID_MAX: usize = 32;
/// Longest Wi-Fi password (WPA2 passphrase).
pub const PWD_MAX: usize = 63;
/// Longest update URL.
pub const URL_MAX: usize = 200;
/// Longest update URL that can be saved together with an expected SHA-256: the node keeps both
/// in one small settings file.
pub const URL_MAX_WITH_SHA: usize = 178;
/// Longest source label (a URL host, a client address or a BLE peer).
pub const LABEL_MAX: usize = 48;
/// Longest web-upload page address, token fragment included.
pub const WEB_URL_MAX: usize = 96;
/// Longest hotspot key.
pub const HOTSPOT_KEY_MAX: usize = 32;
/// Hex characters of a SHA-256.
pub const SHA_HEX_LEN: usize = 64;
/// Longest failure sentence ([`FailReason::text_with`]).
pub const FAIL_TEXT_MAX: usize = 128;

/// A version as the image header states it. Untrusted text; empty when unknown.
pub type Version = String<VERSION_MAX>;
/// Where an image came from, as text.
pub type Label = String<LABEL_MAX>;

/// A string that must not reach a log: the update URL, the web page address (it carries the
/// session token) and the hotspot key. `Debug` prints `<redacted>`; the text is read through
/// [`Secret::as_str`], on screen only. The bytes are wiped when it is dropped.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct Secret<const N: usize>(String<N>);

impl<const N: usize> Secret<N> {
    /// An empty secret.
    pub const fn new() -> Self {
        Secret(String::new())
    }

    /// `s`, cut at a character boundary to fit.
    pub fn from_str_lossy(s: &str) -> Self {
        let mut v = String::new();
        for ch in s.chars() {
            if v.push(ch).is_err() {
                break;
            }
        }
        Secret(v)
    }

    /// The text. Only for drawing and for handing to the node.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether it is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl<const N: usize> fmt::Debug for Secret<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Who vouches for an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Trust {
    /// Signed by the EmberMesh key.
    Signed,
    /// Signed, but by another key.
    ForeignKey,
    /// Not signed.
    Unsigned,
}

/// How an image's version compares to the running one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VersionCmp {
    /// Newer than the running version.
    Newer,
    /// The same version.
    Same,
    /// Older than the running version.
    Older,
    /// The version could not be read.
    Unknown,
}

/// The way an image arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Via {
    /// Downloaded from the update URL.
    Url,
    /// Uploaded to the web page (Wi-Fi station or hotspot).
    Web,
    /// Sent over Bluetooth.
    Ble,
}

/// An image's origin: the way it came and the text naming the other end (a URL host, a client
/// address or a BLE peer). The label is untrusted.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UpdateSource {
    /// How it came.
    pub via: Via,
    /// The other end.
    pub label: Label,
}

/// The words for an update refused until the next restart.
const RESTART_FIRST: &str = "Restart the T-Deck first.";

/// Why an update stopped. The words are the UX spec's ([`FailReason::text`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FailReason {
    /// The header is not an EmberMesh image.
    BadHeader,
    /// Writing the flash failed.
    Flash,
    /// The checksum does not match.
    Hash,
    /// The confirm sheet timed out.
    Timeout,
    /// The user cancelled.
    Cancelled,
    /// Another update is running.
    Busy,
    /// An installed update was taken back: no other one before a restart.
    RestartFirst,
    /// The server name did not resolve.
    Dns,
    /// The TLS handshake failed.
    Tls,
    /// The server answered with a status (carried in [`UpdateState::Failed::http_status`]).
    Http,
    /// The download stalled.
    Stalled,
    /// The server refused to resume.
    ResumeRefused,
    /// The file changed while it was downloading.
    Changed,
    /// No Wi-Fi name is set.
    NoWifi,
    /// The image is unsigned or foreign and the URL has no expected SHA-256 saved.
    NoExpectedSha,
    /// The image's SHA-256 is not the one saved with the URL.
    ShaMismatch,
    /// Bluetooth updates are refused while the PIN is the default one.
    BlePinDefault,
    /// Bluetooth updates are locked after failed or discarded updates.
    BleLocked,
    /// The sender's bond was made while the PIN was the default one.
    BleNotTrusted,
    /// A new PIN is saved but needs a restart.
    BlePinRestart,
    /// The Bluetooth link went away, or the sender broke off, mid-upload.
    BleLinkLost,
}

impl FailReason {
    /// The sentence the update page shows. [`FailReason::Http`] reads "Server answered N. Check
    /// the URL." with `status` (see [`FailReason::text_with`]).
    pub const fn text(self) -> &'static str {
        match self {
            FailReason::BadHeader => "Not a valid EmberMesh image.",
            FailReason::Flash => "Could not write to the device. Try again.",
            FailReason::Hash => "The file is damaged (checksum mismatch). Try again.",
            FailReason::Timeout => "Not confirmed in 2 minutes. Discarded.",
            FailReason::Cancelled => "Cancelled.",
            FailReason::Busy => "Another update is in progress.",
            FailReason::RestartFirst => RESTART_FIRST,
            FailReason::Dns => "Cannot find the server. Check the URL.",
            FailReason::Tls => "Secure connection failed.",
            FailReason::Http => "The server refused the download. Check the URL.",
            FailReason::Stalled => "The download stalled. Try again.",
            FailReason::ResumeRefused => "Server refused to resume. Start again.",
            FailReason::Changed => "The file changed on the server. Start again.",
            FailReason::NoWifi => "Set a Wi-Fi name in Settings first.",
            FailReason::NoExpectedSha => {
                "Unsigned file. Save its SHA-256 in Settings to install it from the URL."
            }
            FailReason::ShaMismatch => "The file is not the one the saved SHA-256 names.",
            FailReason::BlePinDefault => "Change the Bluetooth PIN first. It is still the default.",
            FailReason::BleLocked => {
                "Bluetooth updates are locked after failed or discarded updates. Select \
                 Bluetooth upload on this screen to allow them again."
            }
            FailReason::BleNotTrusted => {
                "This device was paired while the PIN was 123456. Pair it again."
            }
            FailReason::BlePinRestart => "Restart the T-Deck to use the new PIN.",
            FailReason::BleLinkLost => "The Bluetooth upload broke off. Nothing was installed.",
        }
    }

    /// [`FailReason::text`] with the HTTP status filled in: "Server answered 404. Check the URL."
    pub fn text_with(self, http_status: Option<u16>) -> String<FAIL_TEXT_MAX> {
        let mut s = String::new();
        match (self, http_status) {
            (FailReason::Http, Some(code)) => {
                let _ = fmt::write(
                    &mut s,
                    format_args!("Server answered {code}. Check the URL."),
                );
            }
            _ => {
                let _ = s.push_str(self.text());
            }
        }
        s
    }

    /// A few words for a toast.
    pub const fn short(self) -> &'static str {
        match self {
            FailReason::BadHeader => "Not an EmberMesh image",
            FailReason::Flash => "Could not write",
            FailReason::Hash => "Checksum mismatch",
            FailReason::Timeout => "Not confirmed in time",
            FailReason::Cancelled => "Cancelled",
            FailReason::Busy => "Another update running",
            FailReason::RestartFirst => "Restart first",
            FailReason::Dns => "Cannot find the server",
            FailReason::Tls => "Secure connection failed",
            FailReason::Http => "Server refused",
            FailReason::Stalled => "Download stalled",
            FailReason::ResumeRefused => "Server refused to resume",
            FailReason::Changed => "File changed on server",
            FailReason::NoWifi => "No Wi-Fi name set",
            FailReason::NoExpectedSha => "No SHA-256 saved",
            FailReason::ShaMismatch => "SHA-256 differs",
            FailReason::BlePinDefault => "Bluetooth PIN is default",
            FailReason::BleLocked => "Bluetooth uploads locked",
            FailReason::BleNotTrusted => "Pair again for updates",
            FailReason::BlePinRestart => "Restart for the new PIN",
            FailReason::BleLinkLost => "Bluetooth upload broke off",
        }
    }

    /// Whether the page offers Retry: the cause may pass.
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            FailReason::Flash
                | FailReason::Hash
                | FailReason::Dns
                | FailReason::Tls
                | FailReason::Http
                | FailReason::Stalled
                | FailReason::ResumeRefused
                | FailReason::Changed
        )
    }
}

/// Why Wi-Fi is not working.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WifiErr {
    /// No Wi-Fi name is set.
    NoSsid,
    /// The network was not found.
    NotFound,
    /// The password was refused.
    Auth,
    /// The join failed for another reason.
    Failed,
    /// The mode is not available yet (the hotspot, for now).
    Unavailable,
}

/// What Wi-Fi is doing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WifiView {
    /// Off.
    Off,
    /// Joining the saved network.
    Joining,
    /// Joined; the address of the device.
    Station {
        /// IPv4 address.
        ip: [u8; 4],
    },
    /// The device's own network.
    Hotspot {
        /// Network name.
        ssid: String<SSID_MAX>,
        /// Key (shown on screen, never logged).
        key: Secret<HOTSPOT_KEY_MAX>,
    },
    /// Not working.
    Error(WifiErr),
}

/// The open web-upload window.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WebWindow {
    /// Seconds until it closes.
    pub left_s: u32,
    /// The page address with the window's code as its fragment, `http://192.168.1.50/u#K7QM-2XPA`;
    /// empty until the Wi-Fi has an address.
    pub url: Secret<WEB_URL_MAX>,
}

impl WebWindow {
    /// The window's code: the address's fragment (`K7QM-2XPA`), empty when there is none.
    pub fn code(&self) -> &str {
        self.url
            .as_str()
            .split_once('#')
            .map_or("", |(_, code)| code)
    }
}

/// Why the web-upload window closed by itself, when the user should know.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebClosed {
    /// Too many requests came with a wrong code, from the network as a whole (one address
    /// alone is only refused, and never closes the window): someone may be guessing it.
    WrongCodes,
}

impl WebClosed {
    /// The words for the page and a toast.
    pub const fn text(self) -> &'static str {
        match self {
            WebClosed::WrongCodes => {
                "Web upload closed: too many wrong codes. Someone on this network may be trying codes."
            }
        }
    }

    /// The reason alone, for a toast titled "Web upload closed".
    pub const fn short(self) -> &'static str {
        match self {
            WebClosed::WrongCodes => "Too many wrong codes.",
        }
    }
}

/// What the settings hold, for the form. Nothing secret comes back except what the user typed
/// themself: the password never does.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct UpdateSettings {
    /// Wi-Fi name.
    pub ssid: String<SSID_MAX>,
    /// A password is saved.
    pub pwd_saved: bool,
    /// Update URL; empty when none.
    pub url: Secret<URL_MAX>,
    /// An expected SHA-256 is saved next to the URL.
    pub has_expected_sha: bool,
}

impl fmt::Debug for UpdateSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateSettings")
            .field("ssid", &self.ssid)
            .field("pwd_saved", &self.pwd_saved)
            .field("url", &self.url)
            .field("has_expected_sha", &self.has_expected_sha)
            .finish()
    }
}

/// A verified image that waits for the user. Nothing has been activated.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PendingImage {
    /// Its version (untrusted text; empty when unknown).
    pub version: Version,
    /// Who vouches for it.
    pub trust: Trust,
    /// The first bytes of the key that signed it, for a foreign key.
    pub key_prefix: Option<[u8; 4]>,
    /// The SHA-256 of the image as read back from flash.
    pub sha256: [u8; 32],
    /// The device has no update key, so it accepts unsigned images from anyone.
    pub no_key: bool,
    /// The download came from the update URL over https, without verifying the server.
    pub https_unverified: bool,
    /// The download came from the update URL over plain http: neither encrypted nor verified.
    pub plain_http: bool,
    /// The running version, when this image is not known to be newer or the same (a downgrade).
    pub downgrade_from: Option<Version>,
    /// The image has the running version (a re-install, no downgrade).
    pub same_version: bool,
    /// Where it came from.
    pub source: UpdateSource,
    /// Needs the typed code: unsigned, foreign-key or not newer. The UI also treats any such
    /// image as custom when this is false ([`PendingImage::needs_code`]).
    pub custom: bool,
    /// Seconds until it is discarded; `None` for no countdown.
    pub left_s: Option<u32>,
}

impl PendingImage {
    /// Whether the user must type the hash to install it. True when [`PendingImage::custom`]
    /// says so, and also for anything that is not a signed, newer image: the UI never relies
    /// on the flag alone.
    pub fn needs_code(&self) -> bool {
        self.custom
            || self.trust != Trust::Signed
            || self.downgrade_from.is_some()
            || self.same_version
    }
}

/// Where the update flow is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum UpdateState {
    /// Nothing going on.
    Idle,
    /// Asking the server what is there.
    Checking,
    /// The server has an image.
    Checked {
        /// Its version (empty: unknown).
        version: Version,
        /// Who vouches for it.
        trust: Trust,
        /// How it compares to the running version.
        cmp: VersionCmp,
        /// Its size, bytes.
        size: Option<u32>,
    },
    /// Bytes are arriving.
    Receiving {
        /// From where.
        source: UpdateSource,
        /// Bytes so far.
        got: u32,
        /// Bytes in all; 0 when not known.
        total: u32,
        /// How many times the download resumed.
        resumes: u8,
        /// The connection dropped and the transfer is trying to resume.
        resuming: bool,
    },
    /// Checking the image written to flash.
    Verifying,
    /// A verified image waits for the user.
    AwaitDecision(PendingImage),
    /// "Later" was chosen: the image boots at the next restart.
    Activated {
        /// Its version.
        version: Version,
    },
    /// The update stopped.
    Failed {
        /// Why.
        reason: FailReason,
        /// The server's status, for [`FailReason::Http`].
        http_status: Option<u16>,
    },
}

/// Whether Bluetooth uploads are taken now. There is no window to open: they are taken
/// whenever Bluetooth is on, the PIN is the user's own and the sender's bond is trusted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BleUpload {
    /// Bluetooth is off.
    #[default]
    Off,
    /// The PIN is the default 123456: set one (Settings, Bluetooth, PIN).
    PinDefault,
    /// A new PIN is saved; Bluetooth still runs with the old one until a restart.
    PinRestart,
    /// Paired devices exist, but none was paired under a PIN of the user's own: pair again.
    NotTrustedHint,
    /// Locked after failed or discarded updates; selecting the row allows them again.
    Locked,
    /// Another update runs or waits.
    Busy,
    /// Taken from a trusted paired device.
    Ready,
}

impl BleUpload {
    /// The row's status word.
    pub const fn status(self) -> &'static str {
        match self {
            BleUpload::Off => "off",
            BleUpload::PinDefault => "set a PIN",
            BleUpload::PinRestart => "restart needed",
            BleUpload::NotTrustedHint => "pair again",
            BleUpload::Locked => "locked",
            BleUpload::Busy => "busy",
            BleUpload::Ready => "ready",
        }
    }

    /// The hint shown under the row, if any.
    pub const fn hint(self) -> Option<&'static str> {
        match self {
            BleUpload::Off => Some("Turn Bluetooth on in the shade."),
            BleUpload::PinDefault => Some(
                "Bluetooth updates need a PIN of your own. Select to open Settings, Bluetooth, PIN.",
            ),
            BleUpload::PinRestart => Some(FailReason::BlePinRestart.text()),
            BleUpload::NotTrustedHint => Some(
                "Devices paired while the PIN was 123456 must pair again: forget the T-Deck on \
                 them, then pair with the new PIN.",
            ),
            BleUpload::Locked => Some(FailReason::BleLocked.text()),
            BleUpload::Busy | BleUpload::Ready => None,
        }
    }
}

/// Everything the update screens show, as of one moment.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UpdateView {
    /// Moves whenever anything but a countdown changes; the UI reads the rest only when it
    /// moved. Countdowns (`*_left_s`) count down in the UI between reads.
    pub rev: u32,
    /// The running version.
    pub running: Version,
    /// Who vouches for the running image.
    pub running_trust: Trust,
    /// The running image was confirmed (rollback no longer pending).
    pub confirmed: bool,
    /// Seconds until the running image counts as confirmed, while it is not.
    pub confirm_left_s: Option<u32>,
    /// What Wi-Fi is doing.
    pub wifi: WifiView,
    /// The web-upload window, while open.
    pub web: Option<WebWindow>,
    /// Why the web-upload window last closed by itself, until it is opened again.
    pub web_closed: Option<WebClosed>,
    /// Whether Bluetooth uploads are taken now, and if not, why.
    pub ble_upload: BleUpload,
    /// The saved settings.
    pub settings: UpdateSettings,
    /// Where the flow is.
    pub state: UpdateState,
}

impl UpdateView {
    /// An idle view of a confirmed, signed `running` version with Wi-Fi off and no settings.
    pub fn idle(running: &str) -> Self {
        let mut v = Version::new();
        for ch in running.chars() {
            if v.push(ch).is_err() {
                break;
            }
        }
        UpdateView {
            rev: 1,
            running: v,
            running_trust: Trust::Signed,
            confirmed: true,
            confirm_left_s: None,
            wifi: WifiView::Off,
            web: None,
            web_closed: None,
            ble_upload: BleUpload::Off,
            settings: UpdateSettings::default(),
            state: UpdateState::Idle,
        }
    }
}

/// What the user decides about a verified image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Boot into it now (signed, newer images only).
    RestartNow,
    /// Boot into it at the next restart (signed, newer images only).
    Later,
    /// Throw it away.
    Discard,
    /// Install a custom image and restart. `hex4` is the first four hex characters of the
    /// SHA-256 as typed, as lowercase ASCII; the node checks it again.
    InstallRestart {
        /// The four typed characters.
        hex4: [u8; 4],
    },
    /// Install a custom image, restart later.
    InstallLater {
        /// The four typed characters.
        hex4: [u8; 4],
    },
}

/// A password that is wiped when dropped. Fixed buffer, never printed.
pub struct Password {
    buf: [u8; PWD_MAX],
    len: u8,
}

impl Password {
    /// An empty password.
    pub const fn new() -> Self {
        Password {
            buf: [0; PWD_MAX],
            len: 0,
        }
    }

    /// Appends a character; false (and nothing added) when it does not fit.
    pub fn push(&mut self, ch: char) -> bool {
        let mut tmp = [0u8; 4];
        let bytes = ch.encode_utf8(&mut tmp).as_bytes();
        let at = usize::from(self.len);
        if at + bytes.len() > PWD_MAX {
            tmp.zeroize();
            return false;
        }
        self.buf[at..at + bytes.len()].copy_from_slice(bytes);
        // At most PWD_MAX (63) bytes, so the length fits a u8.
        self.len = (at + bytes.len()) as u8;
        tmp.zeroize();
        true
    }

    /// Removes the last character; false when empty.
    pub fn pop(&mut self) -> bool {
        let mut at = usize::from(self.len);
        if at == 0 {
            return false;
        }
        // Back over UTF-8 continuation bytes to the start of the last character.
        at -= 1;
        while at > 0 && self.buf[at] & 0xC0 == 0x80 {
            at -= 1;
        }
        self.buf[at..usize::from(self.len)].zeroize();
        self.len = at as u8;
        true
    }

    /// The bytes typed.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }

    /// Characters typed.
    pub fn chars(&self) -> usize {
        core::str::from_utf8(self.as_bytes()).map_or(0, |s| s.chars().count())
    }

    /// Whether it is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// A copy in its own wiped-on-drop box, for handing over.
    pub fn duplicate(&self) -> Zeroizing<Password> {
        let mut p = Password::new();
        p.buf = self.buf;
        p.len = self.len;
        Zeroizing::new(p)
    }
}

impl Default for Password {
    fn default() -> Self {
        Self::new()
    }
}

impl Zeroize for Password {
    fn zeroize(&mut self) {
        self.buf.zeroize();
        self.len = 0;
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl PartialEq for Password {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for Password {}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password(<redacted>)")
    }
}

/// What a settings save does to the saved Wi-Fi password.
#[derive(Debug, PartialEq, Eq)]
pub enum PwdChange {
    /// Leave it as it is.
    Keep,
    /// Forget it.
    Clear,
    /// Replace it with this one.
    Set(Zeroizing<Password>),
}

/// What a settings save does to the saved expected SHA-256. A hash is not secret, but the
/// summary only says whether one is saved, so "keep" needs a word of its own (a plain
/// `Option` could not tell "unchanged" from "remove").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaChange {
    /// Leave it as it is.
    Keep,
    /// Forget it.
    Clear,
    /// Save this one.
    Set([u8; 32]),
}

/// A request from the UI to the node.
#[derive(Debug, PartialEq, Eq)]
// One command is built per user action and consumed at once, so the size of the settings save
// costs nothing; boxing it would only add an allocation to a `no_std` contract.
#[allow(clippy::large_enum_variant)]
pub enum UpdateCmd {
    /// Ask the server what is there.
    Check,
    /// Download what [`UpdateState::Checked`] found (a newer image).
    Install,
    /// Download it although it is not newer; the UI asked the user first.
    InstallAnyway,
    /// Stop what is going on and go to idle; also acknowledges a failure.
    Cancel,
    /// The user's decision about the [`UpdateState::AwaitDecision`] image whose SHA-256 is
    /// `sha256`. The node refuses it when another image waits, so a decision never lands on an
    /// image the user did not see.
    Decide {
        /// What the user chose.
        decision: Decision,
        /// The hash of the image the sheet showed ([`PendingImage::sha256`]).
        sha256: [u8; 32],
    },
    /// Restart into the activated image.
    Restart,
    /// Throw away the activated image that waits for the restart.
    DiscardStaged,
    /// Open or close the web-upload window.
    WebWindow(bool),
    /// Start or stop the hotspot (the web window on the device's own network). A node built
    /// without one answers [`UpdateErr::Unavailable`].
    Hotspot(bool),
    /// Allow Bluetooth uploads again after they locked (taken only while
    /// [`BleUpload::Locked`]).
    BleUnlock,
    /// Save the update settings (the only way to change them: never the companion link).
    SaveSettings {
        /// Wi-Fi name.
        ssid: String<SSID_MAX>,
        /// What happens to the password.
        pwd: PwdChange,
        /// Update URL, empty for none.
        url: Secret<URL_MAX>,
        /// What happens to the expected SHA-256.
        expected_sha: ShaChange,
    },
}

/// Why a command was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateErr {
    /// The node has no such thing (yet).
    Unavailable,
    /// Another update is in progress.
    Busy,
    /// An installed update was taken back: no other one before a restart.
    RestartFirst,
    /// The command does not fit the state the flow is in.
    NotNow,
    /// The running image is not confirmed yet.
    Unconfirmed,
    /// The typed hash characters do not match.
    WrongCode,
    /// A setting is not valid.
    Invalid,
    /// The update URL is too long to be saved with an expected SHA-256
    /// ([`URL_MAX_WITH_SHA`]).
    TooLong,
}

impl UpdateErr {
    /// The words for a toast.
    pub const fn text(self) -> &'static str {
        match self {
            UpdateErr::Unavailable => "Not available yet",
            UpdateErr::Busy => "Another update is in progress.",
            UpdateErr::RestartFirst => RESTART_FIRST,
            UpdateErr::NotNow => "Not possible right now.",
            UpdateErr::Unconfirmed => "Wait: new firmware is still being tested.",
            UpdateErr::WrongCode => "Those characters do not match the hash.",
            UpdateErr::Invalid => "Check the settings and try again.",
            UpdateErr::TooLong => "URL too long to save with a SHA-256 (178 max).",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn secret_wipes_on_drop() {
        use core::mem::{ManuallyDrop, size_of};
        let mut slot = ManuallyDrop::new(Secret::<8>::from_str_lossy("hunter22"));
        let copy = (*slot).clone();
        // SAFETY: `slot` is dropped exactly once and never used as a `Secret` again; only its
        // bytes are read afterwards, as plain `u8` (a `Secret<8>` is a length and 8 bytes, with
        // no padding, so every byte is initialised).
        let bytes = unsafe {
            ManuallyDrop::drop(&mut slot);
            core::slice::from_raw_parts((&raw const *slot).cast::<u8>(), size_of::<Secret<8>>())
        };
        assert!(!bytes.windows(8).any(|w| w == b"hunter22"));
        assert!(bytes.iter().all(|&b| b == 0));
        // The clone is a separate copy and keeps its text.
        assert_eq!(copy.as_str(), "hunter22");
    }

    #[test]
    fn secrets_never_print() {
        let s: Secret<8> = Secret::from_str_lossy("hunter22");
        assert_eq!(s.as_str(), "hunter22");
        assert!(!format!("{s:?} {s:#?}").contains("hunter"));
        let mut p = Password::new();
        for ch in "pa55word".chars() {
            assert!(p.push(ch));
        }
        assert!(!format!("{p:?}").contains("pa55"));
        let cmd = UpdateCmd::SaveSettings {
            ssid: String::try_from("net").unwrap(),
            pwd: PwdChange::Set(p.duplicate()),
            url: Secret::from_str_lossy("https://x.example/f.ota"),
            expected_sha: ShaChange::Keep,
        };
        let text = format!("{cmd:?}");
        assert!(
            !text.contains("pa55") && !text.contains("x.example"),
            "{text}"
        );
        let mut v = UpdateView::idle("0.9.2");
        v.web = Some(WebWindow {
            left_s: 5,
            url: Secret::from_str_lossy("http://10.0.0.2/u#K7QM-2XPA"),
        });
        v.wifi = WifiView::Hotspot {
            ssid: String::try_from("EmberMesh").unwrap(),
            key: Secret::from_str_lossy("sekret"),
        };
        let text = format!("{v:?}");
        assert!(
            !text.contains("K7QM") && !text.contains("2XPA") && !text.contains("sekret"),
            "{text}"
        );
    }

    #[test]
    fn the_code_is_the_address_fragment() {
        let w = |url: &str| WebWindow {
            left_s: 1,
            url: Secret::from_str_lossy(url),
        };
        assert_eq!(w("http://10.0.0.2/u#K7QM-2XPA").code(), "K7QM-2XPA");
        assert_eq!(w("http://10.0.0.2/u").code(), "");
        assert_eq!(w("").code(), "");
        assert_eq!(
            WebClosed::WrongCodes.text(),
            "Web upload closed: too many wrong codes. Someone on this network may be trying codes."
        );
        // The toast has one line: the hint is in the page's text under it.
        assert_eq!(WebClosed::WrongCodes.short(), "Too many wrong codes.");
    }

    #[test]
    fn password_is_bounded_utf8_and_wipes() {
        let mut p = Password::new();
        for _ in 0..PWD_MAX {
            assert!(p.push('a'));
        }
        assert!(!p.push('b'), "full");
        assert_eq!(p.chars(), PWD_MAX);
        assert!(p.pop());
        // One byte of room is not enough for a two-byte character.
        assert!(!p.push('\u{e9}'));
        assert!(p.push('x'));
        let mut q = Password::new();
        assert!(q.push('\u{e9}') && q.push('z'));
        assert!(q.pop() && q.pop(), "z, then the whole e-acute");
        assert!(q.is_empty() && !q.pop());
        let mut r = Password::new();
        r.push('x');
        r.zeroize();
        assert!(r.is_empty());
        assert!(r.buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn customs_are_found_without_the_flag() {
        let mut img = PendingImage {
            version: Version::try_from("0.9.3").unwrap(),
            trust: Trust::Signed,
            key_prefix: None,
            sha256: [0; 32],
            no_key: false,
            https_unverified: false,
            plain_http: false,
            downgrade_from: None,
            same_version: false,
            source: UpdateSource {
                via: Via::Web,
                label: Label::new(),
            },
            custom: false,
            left_s: None,
        };
        assert!(!img.needs_code());
        img.trust = Trust::Unsigned;
        assert!(img.needs_code(), "unsigned with custom == false");
        img.trust = Trust::Signed;
        img.downgrade_from = Some(Version::try_from("0.9.4").unwrap());
        assert!(img.needs_code(), "downgrade with custom == false");
        img.downgrade_from = None;
        img.same_version = true;
        assert!(img.needs_code(), "same version with custom == false");
        img.same_version = false;
        img.custom = true;
        assert!(img.needs_code());
    }

    #[test]
    fn every_failure_has_words_that_fit() {
        for r in [
            FailReason::BadHeader,
            FailReason::Flash,
            FailReason::Hash,
            FailReason::Timeout,
            FailReason::Cancelled,
            FailReason::Busy,
            FailReason::RestartFirst,
            FailReason::Dns,
            FailReason::Tls,
            FailReason::Http,
            FailReason::Stalled,
            FailReason::ResumeRefused,
            FailReason::Changed,
            FailReason::NoWifi,
            FailReason::NoExpectedSha,
            FailReason::ShaMismatch,
            FailReason::BlePinDefault,
        ] {
            assert!(!r.text().is_empty() && r.short().len() <= 26, "{r:?}");
        }
        // One sentence for the page and the toast.
        assert_eq!(FailReason::RestartFirst.text(), "Restart the T-Deck first.");
        assert_eq!(UpdateErr::RestartFirst.text(), "Restart the T-Deck first.");
        assert_eq!(
            FailReason::Http.text_with(Some(404)).as_str(),
            "Server answered 404. Check the URL."
        );
        assert_eq!(
            FailReason::Hash.text_with(Some(404)).as_str(),
            FailReason::Hash.text()
        );
    }
}
