//! The "Firmware update" app: one scrolling page that follows the node's update flow, and the
//! settings form behind it.
//!
//! Both pages are lists of [`Row`]s built from the node's [`UpdateView`] (and, for the form,
//! from what the user typed), laid out by [`layout`] for painting and hit-testing alike. Only
//! [`Row::Action`] and [`Row::Field`] take the focus. The page never talks to the node: input
//! returns an [`Out`] that the UI carries out (see `app::fw`), so every screen is a pure
//! function of the view and the page state.
//!
//! Secrets: the password is typed into a [`Password`] (wiped on drop) and shown as dots; it is
//! handed over once, in [`UpdateCmd::SaveSettings`], and wiped here at the same moment. The
//! update URL is shown (the user edits it) but never logged ([`Secret`]).

use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;

use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::paint::Paint;
use crate::screens::fwsheet::{self, AskKind, mmss};
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTACTS, CONTENT, DIM, ERROR, FOCUS, INFO, SURFACE, TEXT, TEXT2};
use crate::update::{
    BleUpload, FailReason, Password, PwdChange, SHA_HEX_LEN, SSID_MAX, Secret, ShaChange, Trust,
    URL_MAX, URL_MAX_WITH_SHA, UpdateCmd, UpdateErr, UpdateSettings, UpdateState, UpdateView,
    VersionCmp, Via, WifiErr, WifiView,
};
use crate::widgets::{self, rect};

/// The band the page uses (317 px wide; the scrollbar takes the last 3).
pub const AREA: Rect = CONTENT;
/// Pixels a vertical drag must travel to scroll one row.
pub const DRAG_ROW_H: u16 = 20;
/// Height of an action row.
pub const ACTION_H: u16 = 28;
const INFO_H: u16 = 18;
const TEXT_LH: u16 = 16;
/// The code row: the code is large and bold.
const CODE_H: u16 = 26;
const FIELD_LABEL_H: u16 = 14;
const FIELD_BOX_H: u16 = 22;
const NOTE_H: u16 = 14;
const BAR_H: u16 = 32;
/// Text width of wrapped rows.
const WRAP_W: u32 = 300;
/// Longest row text.
const ROW_TEXT: usize = 128;

/// What an action row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Ask the server for the newest image.
    Check,
    /// Download the image that was found.
    Install,
    /// Download it although it is not newer (asks first).
    InstallAnyway,
    /// Stop the flow.
    Cancel,
    /// Open the decision sheet again.
    Review,
    /// Acknowledge a failure.
    Ok,
    /// Try again after a failure.
    Retry,
    /// Restart into the staged image (asks first).
    Restart,
    /// Throw the staged image away (asks first).
    DiscardStaged,
    /// Open or close the web-upload window.
    Web,
    /// Show the web-upload address as a QR code.
    ShowQr,
    /// Start or stop the hotspot.
    Hotspot,
    /// The Bluetooth upload row: unlock, or go and set the PIN.
    Ble,
    /// Open the settings form.
    Settings,
    /// Forget the saved password (form).
    ClearPwd,
    /// Forget the saved expected SHA-256 (form).
    ClearSha,
    /// Save the form.
    Save,
    /// Leave the form.
    CancelForm,
}

/// The fields of the form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fld {
    /// Wi-Fi name.
    Ssid,
    /// Wi-Fi password.
    Pwd,
    /// Update URL.
    Url,
    /// Expected SHA-256.
    Sha,
}

/// The colour of a block of text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    /// Normal.
    Plain,
    /// Quiet.
    Quiet,
    /// A warning.
    Warn,
    /// A failure.
    Bad,
}

impl Tone {
    fn color(self) -> Rgb565 {
        match self {
            Tone::Plain => TEXT,
            Tone::Quiet => TEXT2,
            Tone::Warn => CONTACTS,
            Tone::Bad => ERROR,
        }
    }
}

/// One row of a page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// A label and a value.
    Info {
        /// Label.
        label: &'static str,
        /// Value.
        text: HString<ROW_TEXT>,
        /// Draw it as a warning.
        warn: bool,
    },
    /// A wrapped paragraph.
    Text {
        /// The words.
        text: HString<ROW_TEXT>,
        /// Their colour.
        tone: Tone,
    },
    /// A label and a code in large bold type, to be read at arm's length (the web upload's code).
    /// The code is a secret of its window: this row lives only as long as the rows built from the
    /// view, and is never logged.
    Code {
        /// What it is.
        label: &'static str,
        /// The code, `K7QM-2XPA`.
        text: HString<16>,
    },
    /// A progress bar with a caption.
    Bar {
        /// Percent done.
        pct: u8,
        /// The caption.
        caption: HString<48>,
    },
    /// A focusable row that does something.
    Action {
        /// What.
        act: Act,
        /// Its name.
        label: &'static str,
        /// Its state, at the right.
        status: HString<32>,
        /// It can act now (a greyed row still takes the focus).
        enabled: bool,
    },
    /// A text field of the form.
    Field {
        /// Which.
        id: Fld,
        /// Its name.
        label: &'static str,
        /// What to show in the box (dots for a password).
        text: HString<{ URL_MAX }>,
        /// The right end of the label line.
        side: HString<16>,
        /// Draw the box as invalid.
        bad: bool,
        /// Two lines tall.
        tall: bool,
    },
    /// A one-line note under a field.
    Note {
        /// The words.
        text: &'static str,
        /// Their colour.
        tone: Tone,
    },
}

fn wrap_count(face: Face, s: &str) -> u16 {
    let f = face.font();
    let mut n = 0u16;
    text::wrap(&f, s, WRAP_W, &mut |_| n += 1);
    n.max(1)
}

impl Row {
    /// The row's height.
    pub fn height(&self) -> u16 {
        match self {
            Row::Info { .. } => INFO_H,
            Row::Text { text, .. } => wrap_count(Face::Body, text) * TEXT_LH + 2,
            Row::Code { .. } => CODE_H,
            Row::Bar { .. } => BAR_H,
            Row::Action { .. } => ACTION_H,
            Row::Field { tall, .. } => {
                FIELD_LABEL_H + if *tall { 2 * 13 + 6 } else { FIELD_BOX_H } + 2
            }
            Row::Note { .. } => NOTE_H,
        }
    }

    /// Whether the row takes the focus.
    pub fn focusable(&self) -> bool {
        matches!(self, Row::Action { .. } | Row::Field { .. })
    }
}

/// What the page asks the UI to do.
#[derive(Debug, PartialEq, Eq)]
// A command is built once per tap and consumed at once, so the size of its largest variant
// (the settings save) costs nothing; boxing it would only add an allocation.
#[allow(clippy::large_enum_variant)]
pub enum Out {
    /// Nothing more (the page may have moved).
    Stay,
    /// Leave the page for the Apps list.
    Back,
    /// Send this command.
    Cmd(UpdateCmd),
    /// Ask a question first.
    Ask(AskKind),
    /// Open the decision sheet again.
    Review,
    /// Show the web-upload address as a QR code.
    Qr,
    /// Show this refusal.
    Reject(&'static str),
    /// Open Settings, Bluetooth, with the PIN row focused.
    BlePin,
}

/// What the form holds.
pub struct Form {
    ssid: HString<SSID_MAX>,
    pwd: Password,
    pwd_clear: bool,
    url: HString<URL_MAX>,
    sha: HString<SHA_HEX_LEN>,
    sha_clear: bool,
    /// The focused row of the form.
    pub focus: usize,
    /// The first visible row.
    pub top: usize,
}

impl core::fmt::Debug for Form {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Form(..)")
    }
}

impl Clone for Form {
    // The password is not copied: a clone starts with an empty one.
    fn clone(&self) -> Self {
        Form {
            ssid: self.ssid.clone(),
            pwd: Password::new(),
            pwd_clear: self.pwd_clear,
            url: self.url.clone(),
            sha: self.sha.clone(),
            sha_clear: self.sha_clear,
            focus: self.focus,
            top: self.top,
        }
    }
}

impl PartialEq for Form {
    fn eq(&self, o: &Self) -> bool {
        self.ssid == o.ssid
            && self.pwd == o.pwd
            && self.pwd_clear == o.pwd_clear
            && self.url == o.url
            && self.sha == o.sha
            && self.sha_clear == o.sha_clear
            && self.focus == o.focus
            && self.top == o.top
    }
}

impl Eq for Form {}

/// Whether `s` is exactly 64 hex characters.
pub fn sha_valid(s: &str) -> bool {
    s.len() == SHA_HEX_LEN && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sha_bytes(s: &str) -> Option<[u8; 32]> {
    if !sha_valid(s) {
        return None;
    }
    let mut out = [0u8; 32];
    for (o, pair) in out.iter_mut().zip(s.as_bytes().chunks(2)) {
        let hex = |b: u8| (b as char).to_digit(16);
        *o = (hex(pair[0])? * 16 + hex(pair[1])?) as u8;
    }
    Some(out)
}

impl Form {
    /// A form with the saved settings in it (the password and hash are never in them).
    pub fn new(s: &UpdateSettings) -> Self {
        Form {
            ssid: s.ssid.clone(),
            pwd: Password::new(),
            pwd_clear: false,
            url: HString::try_from(s.url.as_str()).unwrap_or_default(),
            sha: HString::new(),
            sha_clear: false,
            focus: 0,
            top: 0,
        }
    }

    /// Whether anything differs from `s`.
    pub fn dirty(&self, s: &UpdateSettings) -> bool {
        self.ssid != s.ssid
            || !self.pwd.is_empty()
            || self.pwd_clear
            || self.url.as_str() != s.url.as_str()
            || !self.sha.is_empty()
            || self.sha_clear
    }

    /// Wipes the password.
    pub fn wipe(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.pwd);
    }

    /// The hash field is empty or valid.
    pub fn sha_ok(&self) -> bool {
        self.sha.is_empty() || sha_valid(&self.sha)
    }

    /// Whether a save keeps an expected SHA-256 next to the URL: a valid one typed, or the
    /// saved one (`saved`) neither cleared nor replaced.
    pub fn keeps_sha(&self, saved: bool) -> bool {
        sha_valid(&self.sha) || (self.sha.is_empty() && !self.sha_clear && saved)
    }

    /// The longest URL a save can store: shorter when an expected SHA-256 is saved with it.
    pub fn url_max(&self, saved_sha: bool) -> usize {
        if self.keeps_sha(saved_sha) {
            URL_MAX_WITH_SHA
        } else {
            URL_MAX
        }
    }

    /// The URL fits next to what the save keeps (bytes: the node stores bytes; the form only
    /// takes printable ASCII, so characters and bytes are the same here).
    pub fn url_fits(&self, saved_sha: bool) -> bool {
        self.url.len() <= self.url_max(saved_sha)
    }

    /// The rows of the form for `s`.
    pub fn rows(&self, s: &UpdateSettings) -> Vec<Row> {
        let mut v = Vec::with_capacity(14);
        v.push(Row::Field {
            id: Fld::Ssid,
            label: "Wi-Fi name",
            text: HString::try_from(self.ssid.as_str()).unwrap_or_default(),
            side: HString::new(),
            bad: false,
            tall: false,
        });
        let dots: HString<URL_MAX> = {
            let mut d = HString::new();
            for _ in 0..self.pwd.chars() {
                let _ = d.push('\u{2022}');
            }
            d
        };
        let pwd_side = if !self.pwd.is_empty() {
            fmt!(16, "new")
        } else if self.pwd_clear {
            fmt!(16, "will clear")
        } else if s.pwd_saved {
            fmt!(16, "saved")
        } else {
            HString::new()
        };
        v.push(Row::Field {
            id: Fld::Pwd,
            label: "Password",
            text: dots,
            side: pwd_side,
            bad: false,
            tall: false,
        });
        if s.pwd_saved && !self.pwd_clear && self.pwd.is_empty() {
            v.push(Row::Action {
                act: Act::ClearPwd,
                label: "Clear saved password",
                status: HString::new(),
                enabled: true,
            });
        }
        let url_fits = self.url_fits(s.has_expected_sha);
        v.push(Row::Field {
            id: Fld::Url,
            label: "Update URL",
            text: self.url.clone(),
            side: fmt!(
                16,
                "{}/{}",
                self.url.chars().count(),
                self.url_max(s.has_expected_sha)
            ),
            bad: !url_fits,
            tall: false,
        });
        if !url_fits {
            v.push(Row::Note {
                text: "Too long to save with a SHA-256",
                tone: Tone::Bad,
            });
        }
        let url = self.url.as_str();
        if url.starts_with("https://") {
            v.push(Row::Note {
                text: "Server is not verified",
                tone: Tone::Warn,
            });
        }
        if !url.is_empty() && !ends_with_ota(url) {
            v.push(Row::Note {
                text: "Use a direct link to a .ota file",
                tone: Tone::Warn,
            });
        }
        let sha_side = if self.sha.is_empty() {
            if self.sha_clear {
                fmt!(16, "will clear")
            } else if s.has_expected_sha {
                fmt!(16, "saved")
            } else {
                HString::new()
            }
        } else {
            fmt!(16, "{}/{}", self.sha.len(), SHA_HEX_LEN)
        };
        v.push(Row::Field {
            id: Fld::Sha,
            label: "Expected SHA-256 (optional)",
            text: HString::try_from(self.sha.as_str()).unwrap_or_default(),
            side: sha_side,
            bad: !self.sha_ok(),
            tall: true,
        });
        if !self.sha_ok() {
            v.push(Row::Note {
                text: "Not valid: 64 hex characters (0-9, a-f)",
                tone: Tone::Bad,
            });
        }
        v.push(Row::Note {
            text: "Needed to install unsigned images from the URL",
            tone: Tone::Quiet,
        });
        if s.has_expected_sha && !self.sha_clear && self.sha.is_empty() {
            v.push(Row::Action {
                act: Act::ClearSha,
                label: "Clear saved SHA-256",
                status: HString::new(),
                enabled: true,
            });
        }
        v.push(Row::Note {
            text: "Wi-Fi turns off 10 min after use",
            tone: Tone::Quiet,
        });
        v.push(Row::Action {
            act: Act::Save,
            label: "Save",
            status: HString::new(),
            enabled: self.sha_ok() && url_fits,
        });
        v.push(Row::Action {
            act: Act::CancelForm,
            label: "Cancel",
            status: HString::new(),
            enabled: true,
        });
        v
    }

    fn text_of(&mut self, id: Fld) -> TextRef<'_> {
        match id {
            Fld::Ssid => TextRef::Ssid(&mut self.ssid),
            Fld::Pwd => TextRef::Pwd(&mut self.pwd),
            Fld::Url => TextRef::Url(&mut self.url),
            Fld::Sha => TextRef::Sha(&mut self.sha),
        }
    }

    /// Types `ch` into field `id`; false when it is refused (full, or not printable).
    pub fn type_char(&mut self, id: Fld, ch: char) -> bool {
        if !(' '..='~').contains(&ch) {
            return false;
        }
        if id == Fld::Pwd {
            self.pwd_clear = false;
        }
        if id == Fld::Sha {
            self.sha_clear = false;
        }
        match self.text_of(id) {
            TextRef::Ssid(s) => s.push(ch).is_ok(),
            TextRef::Pwd(p) => p.push(ch),
            TextRef::Url(s) => s.push(ch).is_ok(),
            TextRef::Sha(s) => s.push(ch).is_ok(),
        }
    }

    /// Erases the last character of field `id`.
    pub fn erase(&mut self, id: Fld) {
        match self.text_of(id) {
            TextRef::Ssid(s) => {
                s.pop();
            }
            TextRef::Pwd(p) => {
                p.pop();
            }
            TextRef::Url(s) => {
                s.pop();
            }
            TextRef::Sha(s) => {
                s.pop();
            }
        }
    }

    /// The command that saves the form, and the form wipes its password at once. `None` when
    /// the hash is not valid.
    pub fn take_save(&mut self) -> Option<UpdateCmd> {
        if !self.sha_ok() {
            return None;
        }
        let pwd = if !self.pwd.is_empty() {
            PwdChange::Set(self.pwd.duplicate())
        } else if self.pwd_clear {
            PwdChange::Clear
        } else {
            PwdChange::Keep
        };
        self.wipe();
        let expected_sha = match sha_bytes(&self.sha) {
            Some(b) => ShaChange::Set(b),
            None if self.sha_clear => ShaChange::Clear,
            None => ShaChange::Keep,
        };
        Some(UpdateCmd::SaveSettings {
            ssid: self.ssid.clone(),
            pwd,
            url: Secret::from_str_lossy(&self.url),
            expected_sha,
        })
    }
}

enum TextRef<'a> {
    Ssid(&'a mut HString<SSID_MAX>),
    Pwd(&'a mut Password),
    Url(&'a mut HString<URL_MAX>),
    Sha(&'a mut HString<SHA_HEX_LEN>),
}

fn ends_with_ota(url: &str) -> bool {
    let u = url.split(['?', '#']).next().unwrap_or(url);
    u.len() >= 4 && u.as_bytes()[u.len() - 4..].eq_ignore_ascii_case(b".ota")
}

/// The state of the open page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The focused row of the status page.
    pub focus: usize,
    /// The first visible row of the status page.
    pub top: usize,
    /// The settings form, while open.
    pub form: Option<Form>,
    /// The hotspot was asked for and the node said "not available yet".
    pub hotspot_na: bool,
    /// The kind of state the page last saw, to reset the focus when the flow moves on.
    pub seen: u8,
}

/// Which stage of the flow a state is, as a small number.
pub fn stage(s: &UpdateState) -> u8 {
    match s {
        UpdateState::Idle => 0,
        UpdateState::Checking => 1,
        UpdateState::Checked { .. } => 2,
        UpdateState::Receiving { .. } => 3,
        UpdateState::Verifying => 4,
        UpdateState::AwaitDecision(_) => 5,
        UpdateState::Activated { .. } => 6,
        UpdateState::Failed { .. } => 7,
    }
}

fn clean_v(v: &str) -> HString<{ crate::update::VERSION_MAX }> {
    fwsheet::clean(v)
}

fn trust_word(t: Trust) -> &'static str {
    match t {
        Trust::Signed => "signed (EM key)",
        Trust::ForeignKey => "foreign key",
        Trust::Unsigned => "unsigned",
    }
}

fn wifi_text(w: &WifiView) -> HString<ROW_TEXT> {
    match w {
        WifiView::Off => fmt!(128, "off"),
        WifiView::Joining => fmt!(128, "joining..."),
        WifiView::Station { ip } => fmt!(128, "{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]),
        WifiView::Hotspot { .. } => fmt!(128, "hotspot"),
        WifiView::Error(WifiErr::NoSsid) => fmt!(128, "no name set"),
        WifiView::Error(WifiErr::NotFound) => fmt!(128, "network not found"),
        WifiView::Error(WifiErr::Auth) => fmt!(128, "password refused"),
        WifiView::Error(WifiErr::Failed) => fmt!(128, "could not join"),
        WifiView::Error(WifiErr::Unavailable) => fmt!(128, "not available yet"),
    }
}

/// The address to type (`http://192.168.1.50/u`) and the code (`K7QM-2XPA`) of a web window.
pub fn web_parts(w: &crate::update::WebWindow) -> (HString<ROW_TEXT>, HString<16>) {
    let addr = w.url.as_str().split('#').next().unwrap_or_default();
    (
        HString::try_from(addr).unwrap_or_default(),
        HString::try_from(w.code()).unwrap_or_default(),
    )
}

fn act(a: Act, label: &'static str, enabled: bool) -> Row {
    Row::Action {
        act: a,
        label,
        status: HString::new(),
        enabled,
    }
}

fn say(text: &str, tone: Tone) -> Row {
    Row::Text {
        text: HString::try_from(text).unwrap_or_default(),
        tone,
    }
}

fn left_text(left: Option<u32>) -> HString<32> {
    match left {
        Some(s) => fmt!(32, "on {} left", mmss(s)),
        None => fmt!(32, "off"),
    }
}

/// The rows of the status page for `v`, with countdowns that counted down from `at_ms` to `now`.
pub fn status_rows(v: &UpdateView, st: &State, now: u32, at_ms: u32) -> Vec<Row> {
    let left = |s: Option<u32>| fwsheet::left_now(s, at_ms, now);
    let mut r = Vec::with_capacity(12);
    let run = clean_v(&v.running);
    r.push(Row::Info {
        label: "Running",
        text: fmt!(128, "{run}  {}", trust_word(v.running_trust)),
        warn: v.running_trust != Trust::Signed,
    });
    if v.confirmed {
        r.push(Row::Info {
            label: "Slot",
            text: fmt!(128, "current, confirmed"),
            warn: false,
        });
    } else {
        let w = match left(v.confirm_left_s) {
            Some(s) => fmt!(128, "Wait {}: new firmware is still being tested.", mmss(s)),
            None => fmt!(128, "Wait: new firmware is still being tested."),
        };
        r.push(Row::Text {
            text: w,
            tone: Tone::Warn,
        });
    }
    r.push(Row::Info {
        label: "Wi-Fi",
        text: wifi_text(&v.wifi),
        warn: matches!(v.wifi, WifiView::Error(_)),
    });
    let ready = v.confirmed;
    match &v.state {
        UpdateState::Idle => {
            r.push(act(Act::Check, "Check for update", ready));
            let mut web = act(Act::Web, "Web upload", true);
            if let Row::Action { status, .. } = &mut web {
                *status = left_text(v.web.as_ref().and_then(|w| left(Some(w.left_s))));
            }
            r.push(web);
            // The address once the WiFi has one (the WiFi row says it is joining until then),
            // and the same as a QR code.
            if let Some(w) = v.web.as_ref().filter(|w| !w.url.is_empty()) {
                // What is typed into a browser, and the code on its own row, large. The page
                // asks for the code when the address has none.
                let (addr, code) = web_parts(w);
                r.push(Row::Info {
                    label: "Open",
                    text: addr,
                    warn: false,
                });
                if !code.is_empty() {
                    r.push(Row::Code {
                        label: "Code",
                        text: code,
                    });
                }
                r.push(act(Act::ShowQr, "Show QR code", true));
            } else if v.web.is_none()
                && let Some(why) = v.web_closed
            {
                r.push(say(why.text(), Tone::Bad));
            }
            let mut hot = act(Act::Hotspot, "Hotspot", true);
            if let Row::Action { status, .. } = &mut hot {
                *status = if matches!(v.wifi, WifiView::Hotspot { .. }) {
                    fmt!(32, "on")
                } else if st.hotspot_na {
                    fmt!(32, "Not available yet")
                } else {
                    fmt!(32, "off")
                };
            }
            r.push(hot);
            if let WifiView::Hotspot { ssid, key } = &v.wifi {
                r.push(Row::Info {
                    label: "SSID",
                    text: fmt!(128, "{ssid}"),
                    warn: false,
                });
                r.push(Row::Info {
                    label: "Key",
                    text: fmt!(128, "{}", key.as_str()),
                    warn: false,
                });
            }
            let mut ble = act(Act::Ble, "Bluetooth upload", true);
            if let Row::Action { status, .. } = &mut ble {
                *status = fmt!(32, "{}", v.ble_upload.status());
            }
            r.push(ble);
            if let Some(hint) = v.ble_upload.hint() {
                let tone = match v.ble_upload {
                    BleUpload::Off => Tone::Quiet,
                    _ => Tone::Warn,
                };
                r.push(say(hint, tone));
            }
            r.push(act(Act::Settings, "Settings...", true));
        }
        UpdateState::Checking => {
            r.push(say("Checking...", Tone::Plain));
            r.push(act(Act::Cancel, "Cancel", true));
        }
        UpdateState::Checked {
            version,
            trust,
            cmp,
            size,
        } => {
            let ver = clean_v(version);
            let sz = match size {
                Some(n) => fmt!(24, ", {}", format::bytes(u64::from(*n))),
                None => HString::new(),
            };
            match cmp {
                VersionCmp::Newer => {
                    r.push(Row::Text {
                        text: fmt!(128, "Update available: {ver} {}{sz}", short_trust(*trust)),
                        tone: Tone::Plain,
                    });
                    r.push(act(Act::Install, "Install", ready));
                }
                VersionCmp::Same => {
                    r.push(Row::Text {
                        text: fmt!(128, "{ver} is the same version as running"),
                        tone: Tone::Plain,
                    });
                    r.push(act(Act::InstallAnyway, "Install anyway...", ready));
                }
                VersionCmp::Older => {
                    r.push(Row::Text {
                        text: fmt!(128, "{ver} is OLDER than running"),
                        tone: Tone::Warn,
                    });
                    r.push(act(Act::InstallAnyway, "Install anyway...", ready));
                }
                VersionCmp::Unknown => {
                    r.push(say("Version unknown", Tone::Warn));
                    r.push(act(Act::InstallAnyway, "Install anyway...", ready));
                }
            }
            r.push(act(Act::Cancel, "Cancel", true));
        }
        UpdateState::Receiving {
            source,
            got,
            total,
            resumes,
            resuming,
        } => {
            let label: HString<48> = fwsheet::clean(&source.label);
            let head = match source.via {
                Via::Url => fmt!(128, "Downloading from {label}"),
                Via::Web => fmt!(128, "Receiving upload from {label}"),
                Via::Ble => fmt!(128, "Receiving over Bluetooth from {label}"),
            };
            r.push(Row::Text {
                text: head,
                tone: Tone::Plain,
            });
            let pct = percent(*got, *total);
            let caption = if *total > 0 {
                fmt!(
                    48,
                    "{pct}%  {} of {}",
                    format::bytes(u64::from(*got)),
                    format::bytes(u64::from(*total))
                )
            } else {
                fmt!(48, "{} received", format::bytes(u64::from(*got)))
            };
            r.push(Row::Bar { pct, caption });
            if *resuming {
                r.push(Row::Text {
                    text: fmt!(128, "Connection lost. Resuming ({})...", resumes + 1),
                    tone: Tone::Warn,
                });
            } else if *resumes > 0 {
                r.push(Row::Text {
                    text: fmt!(128, "Resumed {}x", resumes),
                    tone: Tone::Quiet,
                });
            }
            r.push(act(Act::Cancel, "Cancel", true));
        }
        UpdateState::Verifying => r.push(say("Verifying image...", Tone::Plain)),
        UpdateState::AwaitDecision(_) => {
            r.push(say("Confirm on this device", Tone::Warn));
            r.push(act(Act::Review, "Review", true));
        }
        UpdateState::Activated { version } => {
            let ver = clean_v(version);
            r.push(Row::Text {
                text: fmt!(128, "Ready: {ver} boots at next restart"),
                tone: Tone::Plain,
            });
            r.push(act(Act::Restart, "Restart", true));
            r.push(act(Act::DiscardStaged, "Discard staged update", true));
        }
        UpdateState::Failed {
            reason,
            http_status,
        } => {
            r.push(Row::Text {
                text: HString::try_from(reason.text_with(*http_status).as_str())
                    .unwrap_or_default(),
                tone: Tone::Bad,
            });
            r.push(act(Act::Ok, "OK", true));
            if reason.retryable() {
                r.push(act(Act::Retry, "Retry", ready));
            }
        }
    }
    r
}

fn short_trust(t: Trust) -> &'static str {
    match t {
        Trust::Signed => "signed",
        Trust::ForeignKey => "foreign key",
        Trust::Unsigned => "unsigned",
    }
}

/// Percent of `total` that `got` is (0 when the total is not known).
pub fn percent(got: u32, total: u32) -> u8 {
    (u64::from(got) * 100)
        .checked_div(u64::from(total))
        .map_or(0, |p| p.min(100) as u8)
}

/// The rows that fit from `top`: (row index, rectangle).
pub fn layout(rows: &[Row], top: usize) -> Vec<(usize, Rect)> {
    let mut v = Vec::with_capacity(10);
    let mut y = AREA.y;
    for (i, r) in rows.iter().enumerate().skip(top) {
        let h = r.height();
        if y + h > AREA.y + AREA.h {
            break;
        }
        v.push((i, Rect::new(0, y, 317, h)));
        y += h;
    }
    v
}

/// The first row to show so that row `focus` is fully visible, starting from `top`.
pub fn fit_top(rows: &[Row], top: usize, focus: usize) -> usize {
    let mut top = top.min(rows.len().saturating_sub(1));
    if focus < top {
        return focus;
    }
    loop {
        let shown = layout(rows, top);
        if shown.iter().any(|&(i, _)| i == focus) || top >= focus {
            return top;
        }
        top += 1;
    }
}

/// The largest scroll position: the last rows just fit.
pub fn max_top(rows: &[Row]) -> usize {
    let mut h = 0u16;
    let mut top = rows.len();
    while top > 0 {
        let rh = rows[top - 1].height();
        if h + rh > AREA.h {
            break;
        }
        h += rh;
        top -= 1;
    }
    top
}

/// The first focusable row.
pub fn first_focus(rows: &[Row]) -> usize {
    rows.iter().position(Row::focusable).unwrap_or(0)
}

/// The focusable row after (`d` > 0) or before (`d` < 0) `from`; `from` when there is none.
pub fn step_focus(rows: &[Row], from: usize, d: isize) -> usize {
    let mut i = from as isize + d.signum();
    while i >= 0 && (i as usize) < rows.len() {
        if rows[i as usize].focusable() {
            return i as usize;
        }
        i += d.signum();
    }
    from
}

/// The row at (`x`, `y`) among `rows` shown from `top`, if it takes the focus.
pub fn row_at(rows: &[Row], top: usize, x: u16, y: u16) -> Option<usize> {
    layout(rows, top)
        .into_iter()
        .find(|&(i, r)| r.contains(i32::from(x), i32::from(y)) && rows[i].focusable())
        .map(|(i, _)| i)
}

impl State {
    /// A page on the status rows.
    pub fn new() -> Self {
        Self::default()
    }

    /// Follows the flow: when it moved to another stage, the focus goes to the first action.
    pub fn follow(&mut self, rows: &[Row], stage_now: u8) {
        if self.seen != stage_now {
            self.seen = stage_now;
            self.focus = first_focus(rows);
            self.top = 0;
        }
        if self.focus >= rows.len() || !rows[self.focus].focusable() {
            self.focus = first_focus(rows);
        }
        self.top = fit_top(rows, self.top, self.focus);
    }

    /// Scrolls the status page by `d` rows.
    pub fn scroll(&mut self, rows: &[Row], d: isize) {
        self.top = self.top.saturating_add_signed(d).min(max_top(rows));
    }

    /// The action of row `i`, as the page's outcome.
    pub fn activate(&mut self, rows: &[Row], i: usize, v: &UpdateView) -> Out {
        let Some(Row::Action { act, enabled, .. }) = rows.get(i) else {
            return Out::Stay;
        };
        if !*enabled {
            return Out::Reject(if v.confirmed {
                "Not possible right now."
            } else {
                "Wait: new firmware is still being tested."
            });
        }
        match act {
            Act::Check | Act::Retry => Out::Cmd(UpdateCmd::Check),
            Act::Install => Out::Cmd(UpdateCmd::Install),
            Act::InstallAnyway => match &v.state {
                UpdateState::Checked {
                    version,
                    cmp: VersionCmp::Same,
                    ..
                } => Out::Ask(AskKind::Same(version.clone())),
                UpdateState::Checked { version, .. } => Out::Ask(AskKind::Older {
                    version: version.clone(),
                    running: v.running.clone(),
                }),
                _ => Out::Stay,
            },
            Act::Cancel | Act::Ok => Out::Cmd(UpdateCmd::Cancel),
            Act::Review => Out::Review,
            Act::Restart => match &v.state {
                UpdateState::Activated { version } => Out::Ask(AskKind::Restart(version.clone())),
                _ => Out::Stay,
            },
            Act::DiscardStaged => Out::Ask(AskKind::DiscardStaged),
            Act::Web => Out::Cmd(UpdateCmd::WebWindow(v.web.is_none())),
            Act::ShowQr => Out::Qr,
            Act::Hotspot => Out::Cmd(UpdateCmd::Hotspot(!matches!(
                v.wifi,
                WifiView::Hotspot { .. }
            ))),
            Act::Ble => match v.ble_upload {
                BleUpload::Locked => Out::Cmd(UpdateCmd::BleUnlock),
                BleUpload::PinDefault | BleUpload::PinRestart => Out::BlePin,
                BleUpload::Off => Out::Reject("Turn Bluetooth on in the shade."),
                BleUpload::NotTrustedHint => Out::Reject("Pair the device again with the new PIN."),
                BleUpload::Busy => Out::Reject(FailReason::Busy.text()),
                BleUpload::Ready => Out::Stay,
            },
            Act::Settings => {
                self.form = Some(Form::new(&v.settings));
                Out::Stay
            }
            Act::ClearPwd | Act::ClearSha | Act::Save | Act::CancelForm => Out::Stay,
        }
    }

    /// One key or trackball event on the status page.
    pub fn input(&mut self, ev: InputEvent, rows: &[Row], v: &UpdateView) -> Out {
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => Out::Back,
            InputEvent::Key(Key::Backspace | Key::Other(0x1B)) => Out::Back,
            InputEvent::Ball { dy, .. } if dy != 0 => {
                let f = step_focus(rows, self.focus, dy.signum().into());
                if f == self.focus {
                    self.scroll(rows, dy.signum().into());
                } else {
                    self.focus = f;
                    self.top = fit_top(rows, self.top, f);
                }
                Out::Stay
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => self.activate(rows, self.focus, v),
            _ => Out::Stay,
        }
    }

    /// One key or trackball event in the form. `Out::Back` means the form wants to close (the
    /// caller asks first when it holds changes).
    pub fn form_input(&mut self, ev: InputEvent, v: &UpdateView) -> Out {
        let Some(form) = self.form.as_mut() else {
            return Out::Stay;
        };
        let rows = form.rows(&v.settings);
        form.focus = form.focus.min(rows.len().saturating_sub(1));
        let field = match rows.get(form.focus) {
            Some(Row::Field { id, .. }) => Some(*id),
            _ => None,
        };
        let out = match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => Out::Back,
            InputEvent::Key(Key::Other(0x1B)) => Out::Back,
            InputEvent::Ball { dy, .. } if dy != 0 => {
                form.focus = step_focus(&rows, form.focus, dy.signum().into());
                Out::Stay
            }
            InputEvent::Key(Key::Char(b)) => {
                if let Some(id) = field {
                    form.type_char(id, b as char);
                }
                Out::Stay
            }
            InputEvent::Key(Key::Backspace) => match field {
                Some(id) => {
                    form.erase(id);
                    Out::Stay
                }
                None => Out::Back,
            },
            InputEvent::Click | InputEvent::Key(Key::Enter) => match rows.get(form.focus) {
                Some(Row::Field { .. }) => {
                    form.focus = step_focus(&rows, form.focus, 1);
                    Out::Stay
                }
                Some(Row::Action { act, enabled, .. }) => {
                    let (act, enabled) = (*act, *enabled);
                    return self.form_act(act, enabled);
                }
                _ => Out::Stay,
            },
            _ => Out::Stay,
        };
        // Row heights may have changed (a note appeared): keep the focus in view.
        if let Some(form) = self.form.as_mut() {
            let rows = form.rows(&v.settings);
            form.focus = form.focus.min(rows.len().saturating_sub(1));
            form.top = fit_top(&rows, form.top, form.focus);
        }
        out
    }

    /// Does a form action row.
    pub fn form_act(&mut self, act: Act, enabled: bool) -> Out {
        let Some(form) = self.form.as_mut() else {
            return Out::Stay;
        };
        match act {
            Act::ClearPwd => {
                form.wipe();
                form.pwd_clear = true;
                Out::Stay
            }
            Act::ClearSha => {
                form.sha.clear();
                form.sha_clear = true;
                Out::Stay
            }
            Act::Save if !enabled && !form.sha_ok() => {
                Out::Reject("The SHA-256 needs 64 hex characters.")
            }
            Act::Save if !enabled => Out::Reject(UpdateErr::TooLong.text()),
            Act::Save => match form.take_save() {
                Some(c) => Out::Cmd(c),
                None => Out::Reject("The SHA-256 needs 64 hex characters."),
            },
            Act::CancelForm => Out::Back,
            _ => Out::Stay,
        }
    }

    /// Closes the form and wipes what was typed.
    pub fn close_form(&mut self) {
        if let Some(f) = self.form.as_mut() {
            f.wipe();
        }
        self.form = None;
    }
}

/// `s` cut from the left so its end fits `max_w`, with a leading ellipsis when cut.
fn tail(face: Face, s: &str, max_w: i32) -> (&str, bool) {
    let f = face.font();
    let budget = max_w.max(0) as u32;
    if text::width(&f, s) <= budget {
        return (s, false);
    }
    let room = budget.saturating_sub(text::width(&f, "\u{2026}"));
    for (i, _) in s.char_indices() {
        if text::width(&f, &s[i..]) <= room {
            return (&s[i..], true);
        }
    }
    ("", true)
}

/// Paints a page: its rows, the rest of the band and the scrollbar.
pub fn paint_rows(p: &mut Paint<'_, '_>, rows: &[Row], top: usize, focus: Option<usize>) {
    let laid = layout(rows, top);
    let mut used = AREA.y;
    for &(i, r) in &laid {
        used = r.y + r.h;
        let row = &rows[i];
        let focused = focus == Some(i);
        p.cell(
            r,
            |h| hash_row(h, row, focused),
            |c| paint_row(c, row, r, focused),
        );
    }
    let rest = Rect::new(0, used, 317, (AREA.y + AREA.h).saturating_sub(used));
    p.cell(
        rest,
        |h| {
            h.u8(0xF4);
        },
        |c| c.fill_rect(rest, BG),
    );
    let sb = Rect::new(317, AREA.y, 3, AREA.h);
    let (n, vis) = (rows.len(), laid.len());
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(top).usize(vis);
        },
        |c| widgets::scrollbar(c, sb, n, top, vis.max(1), INFO),
    );
}

fn hash_row(h: &mut crate::paint::Fnv, row: &Row, focused: bool) {
    h.bool(focused);
    match row {
        Row::Info { label, text, warn } => {
            h.u8(1).str(label).str(text).bool(*warn);
        }
        Row::Text { text, tone } => {
            h.u8(2).str(text).u8(*tone as u8);
        }
        Row::Code { label, text } => {
            h.u8(3).str(label).str(text);
        }
        Row::Bar { pct, caption } => {
            h.u8(4).u8(*pct).str(caption);
        }
        Row::Action {
            act,
            label,
            status,
            enabled,
        } => {
            h.u8(5).u8(*act as u8).str(label).str(status).bool(*enabled);
        }
        Row::Field {
            id,
            label,
            text,
            side,
            bad,
            tall,
        } => {
            h.u8(6)
                .u8(*id as u8)
                .str(label)
                .str(text)
                .str(side)
                .bool(*bad)
                .bool(*tall);
        }
        Row::Note { text, tone } => {
            h.u8(7).str(text).u8(*tone as u8);
        }
    }
}

fn paint_row(c: &mut crate::Canvas<'_>, row: &Row, r: Rect, focused: bool) {
    let (x0, y, w, hh) = (
        i32::from(r.x),
        i32::from(r.y),
        i32::from(r.w),
        i32::from(r.h),
    );
    c.fill_rect(r, BG);
    match row {
        Row::Info { label, text, warn } => {
            widgets::label(c, Face::Body, 8, y, hh, 60, label, TEXT2);
            let col = if *warn { CONTACTS } else { TEXT };
            widgets::label(c, Face::Body, 72, y, hh, w - 80, text, col);
        }
        Row::Text { text, tone } => {
            paint_wrapped(
                c,
                Face::Body,
                text,
                8,
                y + 1,
                i32::from(TEXT_LH),
                tone.color(),
            );
        }
        Row::Code { label, text } => {
            widgets::label(c, Face::Body, 8, y, hh, 60, label, TEXT2);
            widgets::label(c, Face::LargeBold, 72, y, hh, w - 80, text, TEXT);
        }
        Row::Bar { pct, caption } => {
            let bar = rect(8, y + 4, 300, 8);
            c.fill_rect(bar, SURFACE);
            c.fill_rect(rect(8, y + 4, 300 * i32::from(*pct) / 100, 8), INFO);
            widgets::label(c, Face::Small, 8, y + 14, 16, 300, caption, TEXT2);
        }
        Row::Action {
            label,
            status,
            enabled,
            ..
        } => {
            widgets::row_frame(c, r, focused, INFO);
            let col = if *enabled { TEXT } else { DIM };
            if focused {
                widgets::label(c, Face::Body, 6, y, hh, 10, ">", INFO);
            }
            let sw = if status.is_empty() { 0 } else { 130 };
            widgets::label(c, Face::Body, 20, y, hh, w - 28 - sw, label, col);
            if !status.is_empty() {
                let scol = if status.starts_with("Not") {
                    CONTACTS
                } else if status.starts_with("on") {
                    theme::CHANNELS
                } else {
                    TEXT2
                };
                widgets::label_right(c, Face::Small, w - 8, y, hh, 126, status, scol);
            }
        }
        Row::Field {
            label,
            text,
            side,
            bad,
            tall,
            ..
        } => {
            widgets::label(
                c,
                Face::Small,
                8,
                y,
                i32::from(FIELD_LABEL_H),
                220,
                label,
                TEXT2,
            );
            widgets::label_right(
                c,
                Face::Small,
                w - 8,
                y,
                i32::from(FIELD_LABEL_H),
                80,
                side,
                if side.as_str() == "saved" {
                    theme::CHANNELS
                } else {
                    TEXT2
                },
            );
            let bh = hh - i32::from(FIELD_LABEL_H) - 2;
            let b = rect(8, y + i32::from(FIELD_LABEL_H), w - 16, bh);
            c.fill_rect(b, if focused { FOCUS } else { SURFACE });
            widgets::outline(
                c,
                b,
                if *bad {
                    ERROR
                } else if focused {
                    INFO
                } else {
                    FOCUS
                },
            );
            let inner = w - 16 - 12;
            if *tall {
                // The hash in two lines of mono text.
                let f = Face::Mono.font();
                let (a, bt) = text.split_at(text.len().min(32));
                for (n, line) in [a, bt].iter().enumerate() {
                    let base = text::baseline_in(&f, i32::from(b.y) + 2 + n as i32 * 13, 13);
                    text::draw(c, &f, 14, base, line, TEXT);
                }
                if focused {
                    let (line, col) = if text.len() > 32 {
                        (1, text.len() - 32)
                    } else {
                        (0, text.len())
                    };
                    c.fill_rect(
                        rect(14 + col as i32 * 6, i32::from(b.y) + 3 + line * 13, 1, 11),
                        INFO,
                    );
                }
            } else {
                let face = Face::Body;
                let (shown, cut) = tail(face, text, inner - 4);
                let mut x = 14;
                if cut {
                    x = widgets::label(c, face, x, i32::from(b.y), bh, 12, "\u{2026}", TEXT2);
                }
                let end = widgets::label(c, face, x, i32::from(b.y), bh, inner, shown, TEXT);
                if focused {
                    c.fill_rect(rect(end + 1, i32::from(b.y) + 4, 1, bh - 8), INFO);
                }
            }
        }
        Row::Note { text, tone } => {
            widgets::label(c, Face::Small, 8, y, hh, w - 16, text, tone.color());
        }
    }
    let _ = x0;
}

fn paint_wrapped(
    c: &mut crate::Canvas<'_>,
    face: Face,
    s: &str,
    x: i32,
    y: i32,
    lh: i32,
    color: Rgb565,
) {
    let f = face.font();
    let mut n = 0;
    text::wrap(&f, s, WRAP_W, &mut |range| {
        let base = text::baseline_in(&f, y + n * lh, lh);
        text::draw(c, &f, x, base, &s[range], color);
        n += 1;
    });
}

/// The right-hand word of the Apps list row.
pub fn list_status(v: &UpdateView) -> HString<16> {
    match &v.state {
        UpdateState::Idle => fmt!(16, "v{}", fwsheet::clean::<12>(&v.running)),
        UpdateState::Checking => fmt!(16, "Checking"),
        UpdateState::Checked {
            version,
            cmp: VersionCmp::Newer,
            ..
        } => fmt!(16, "New {}", fwsheet::clean::<10>(version)),
        UpdateState::Checked { .. } => fmt!(16, "v{}", fwsheet::clean::<12>(&v.running)),
        UpdateState::Receiving { got, total, .. } => fmt!(16, "{}%", percent(*got, *total)),
        UpdateState::Verifying => fmt!(16, "Verifying"),
        UpdateState::AwaitDecision(_) => fmt!(16, "Confirm"),
        UpdateState::Activated { .. } => fmt!(16, "Ready"),
        UpdateState::Failed { .. } => fmt!(16, "Failed"),
    }
}

/// The status bar's mark: "FW", "FW 62%" or "FW!"; empty when the flow is quiet.
pub fn bar_mark(v: &UpdateView) -> HString<8> {
    match &v.state {
        UpdateState::Checking | UpdateState::Verifying => fmt!(8, "FW"),
        UpdateState::Receiving { got, total, .. } if *total > 0 => {
            fmt!(8, "FW {}%", percent(*got, *total))
        }
        UpdateState::Receiving { .. } => fmt!(8, "FW"),
        UpdateState::AwaitDecision(_) => fmt!(8, "FW!"),
        _ => HString::new(),
    }
}

/// Why `reason` fails, for tests and the toast: its short words.
pub fn fail_words(reason: FailReason) -> &'static str {
    reason.short()
}
