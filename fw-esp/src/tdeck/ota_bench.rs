//! The T-Deck update bench (feature `ota-bench`; bench only, never in an image for use, never
//! signed): what the USB console ([`super::sd_console`]) needs to drive the update flow on real
//! hardware with no hand on the device.
//!
//! - `wifi creds` takes the WiFi name and password as the next two console lines (never
//!   echoed) and hands them to the UI task ([`queue_creds`]), which saves them with the update
//!   page's own settings save ([`UpdateCmd::SaveSettings`] through the UI's node, so the
//!   update flow's capability and checks apply as for a save on the screen).
//! - `ota url` takes the update URL and its expected SHA-256 (or none) as the next two console
//!   lines (never echoed) and hands them to the UI task ([`queue_url`]), which saves them with
//!   the same settings save, the WiFi left as it is.
//! - `ui key <name>` and `ui type <text>` put events into the UI's input queue ([`key`],
//!   [`send`]), the queue the keyboard and trackball fill: every update decision is still made
//!   on the real sheets and passes the UI's capability.
//! - `ui state` reads [`state_line`]: the update flow's state, the WiFi, the booted slot, and
//!   what the UI shows (published by the UI task every turn, [`ui_turn`]): the screen, and
//!   `layers=` (which sheet, dialog or toast shows, by kind only: `dialog:first-use`, never its
//!   words or a name) and `shot=` (whether `ui shot` would take a picture of this page, and why
//!   not).
//! - `ui shot` sends a picture of what the UI draws ([`super::ota_shot`]). It shows what the UI
//!   would draw, not the panel or the backlight. It refuses the pages and dialogs that can show a
//!   secret (backup passphrase, the update page with its web upload code, hotspot key and WiFi
//!   password form, the QR code, the Bluetooth PIN) and cannot be taken while an app has the
//!   display. A picture shows whatever the allowed pages show: messages, contact names and positions, and
//!   anything typed or received, a password somebody wrote in a chat included: keep it out of
//!   shared logs, issues and commits. The host side is `fw-esp/tools/hil/tdeck-ota/tdeck-ota.sh shot`.
//!
//! BENCH ONLY: `ui state` prints the web upload window's address WITH its code. The code is a
//! per-window secret that the normal image shows on its screen only; printing it is what lets
//! the bench upload without reading the screen, and is why this feature must never reach an
//! image for use. The WiFi password and the update URL are never printed.

use core::cell::RefCell;
use core::fmt::Write as _;

use em_ui::model::UiNode;
use em_ui::update::{Password, PwdChange, SSID_MAX, ShaChange, UpdateCmd};
use em_ui::{InputEvent, Key, Ui};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use heapless::String as HString;
use log::info;
use zeroize::{Zeroize as _, Zeroizing};

use super::input::INPUT;
use crate::chip::ota::{self as chip_ota, OtaError};
use crate::handheld::{ota, wifi};
use crate::pure::handheld_ota::controller::State;

/// The longest the UI task waits between turns in this build, ms: a console request (the WiFi
/// save, a fresh `ui state`) is taken within this.
pub const TURN_MS: u32 = 500;

/// Room for the UI's part of `ui state`.
const UI_LINE_MAX: usize = 320;
/// Room for the whole `ui state` reply.
pub const STATE_MAX: usize = 800;

/// WiFi settings from the console, waiting for the UI task. Both are wiped where they lie when
/// the UI task takes them ([`take_creds`]), and on drop.
struct Creds {
    ssid: Zeroizing<HString<SSID_MAX>>,
    pwd: Password,
}

static CREDS: Mutex<CriticalSectionRawMutex, RefCell<Option<Creds>>> =
    Mutex::new(RefCell::new(None));

/// An update URL and expected SHA-256 from the console, waiting for the UI task (the URL is
/// wiped on drop).
struct UrlSave {
    url: em_ui::update::Secret<{ em_ui::update::URL_MAX }>,
    sha: ShaChange,
}

static URL: Mutex<CriticalSectionRawMutex, RefCell<Option<UrlSave>>> =
    Mutex::new(RefCell::new(None));

/// What the UI showed at its last turn.
static UI_LINE: Mutex<CriticalSectionRawMutex, RefCell<HString<UI_LINE_MAX>>> =
    Mutex::new(RefCell::new(HString::new()));

/// Why the console's WiFi settings were not queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredsError {
    /// The name is not UTF-8 or longer than the form takes.
    Ssid,
    /// The password is not UTF-8 or longer than the form takes.
    Pwd,
}

/// Queues the WiFi name and password for the UI task, which saves them as the update page's
/// form does. Only the containers' sizes are checked here (what the form can hold); the save
/// itself applies the update flow's rules.
///
/// # Errors
///
/// [`CredsError`] when a value does not fit the form.
pub fn queue_creds(ssid: &[u8], pwd: &[u8]) -> Result<(), CredsError> {
    let ssid = core::str::from_utf8(ssid).map_err(|_| CredsError::Ssid)?;
    if ssid.len() > SSID_MAX {
        return Err(CredsError::Ssid);
    }
    let pwd_text = core::str::from_utf8(pwd).map_err(|_| CredsError::Pwd)?;
    if pwd_text.len() > em_ui::update::PWD_MAX {
        return Err(CredsError::Pwd);
    }
    // Filled in place in the slot, so no copy of either is left on the way.
    CREDS.lock(|c| {
        let mut slot = c.borrow_mut();
        wipe(&mut slot);
        let c = slot.insert(Creds {
            ssid: Zeroizing::new(HString::new()),
            pwd: Password::new(),
        });
        // Both fit: their lengths were checked above.
        let ok = c.ssid.push_str(ssid).is_ok() && pwd_text.chars().all(|ch| c.pwd.push(ch));
        if ok {
            Ok(())
        } else {
            wipe(&mut slot);
            Err(CredsError::Pwd)
        }
    })
}

/// Why the console's update URL was not queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlError {
    /// The URL is not UTF-8 or longer than the form takes.
    Url,
    /// The hash is not empty and not 64 hex digits.
    Sha,
}

/// Queues the update URL and its expected SHA-256 (`sha`: 64 hex digits, or empty for none)
/// for the UI task, which saves them as the update page's form does (its checks apply).
///
/// # Errors
///
/// [`UrlError`] when a value does not fit the form.
pub fn queue_url(url: &[u8], sha: &[u8]) -> Result<(), UrlError> {
    let url = core::str::from_utf8(url).map_err(|_| UrlError::Url)?;
    if url.len() > em_ui::update::URL_MAX {
        return Err(UrlError::Url);
    }
    let sha = if sha.is_empty() {
        ShaChange::Clear
    } else {
        let mut h = [0u8; 32];
        if sha.len() != 64 {
            return Err(UrlError::Sha);
        }
        for (o, pair) in h.iter_mut().zip(sha.chunks(2)) {
            let t = core::str::from_utf8(pair).map_err(|_| UrlError::Sha)?;
            *o = u8::from_str_radix(t, 16).map_err(|_| UrlError::Sha)?;
        }
        ShaChange::Set(h)
    };
    let save = UrlSave {
        url: em_ui::update::Secret::from_str_lossy(url),
        sha,
    };
    URL.lock(|u| *u.borrow_mut() = Some(save));
    Ok(())
}

/// Wipes queued WiFi settings where they lie, then empties the slot.
fn wipe(slot: &mut Option<Creds>) {
    if let Some(c) = slot.as_mut() {
        c.ssid.zeroize();
        c.pwd.zeroize();
    }
    *slot = None;
}

/// Takes the queued WiFi settings: copies for the caller (wiped when they drop), and the
/// queue's own wiped in place (a plain `take` would leave a copy in the static).
fn take_creds() -> Option<(Zeroizing<HString<SSID_MAX>>, Zeroizing<Password>)> {
    CREDS.lock(|c| {
        let mut slot = c.borrow_mut();
        let out = slot.as_ref().map(|c| (c.ssid.clone(), c.pwd.duplicate()));
        wipe(&mut slot);
        out
    })
}

/// The input event a `ui key` name stands for.
pub fn key(name: &[u8]) -> Option<InputEvent> {
    Some(match name {
        b"enter" => InputEvent::Key(Key::Enter),
        b"esc" => InputEvent::Key(Key::Other(0x1B)),
        b"bksp" => InputEvent::Key(Key::Backspace),
        b"space" => InputEvent::Key(Key::Char(b' ')),
        // A key no screen acts on: wakes the screen and keeps it lit.
        b"wake" => InputEvent::Key(Key::Other(0x01)),
        b"up" => InputEvent::Ball { dx: 0, dy: -1 },
        b"down" => InputEvent::Ball { dx: 0, dy: 1 },
        b"left" => InputEvent::Ball { dx: -1, dy: 0 },
        b"right" => InputEvent::Ball { dx: 1, dy: 0 },
        b"click" => InputEvent::Click,
        _ => return None,
    })
}

/// Puts an event into the UI's input queue; `false` when the queue is full.
pub fn send(ev: InputEvent) -> bool {
    INPUT.try_send(ev).is_ok()
}

/// The UI task's turn: saves queued WiFi settings through the UI's node, and publishes what
/// the UI shows for `ui state`.
pub fn ui_turn(ui: &Ui, node: &mut dyn UiNode) {
    if let Some((ssid, pwd)) = take_creds() {
        // The saved URL goes back unchanged, so the save changes the WiFi only.
        let url = node
            .update_view()
            .map(|v| v.settings.url.clone())
            .unwrap_or_default();
        // The command's name is a plain string (the update page's own form): the save owns it.
        let r = node.update_cmd(UpdateCmd::SaveSettings {
            ssid: (*ssid).clone(),
            pwd: PwdChange::Set(pwd),
            url,
            expected_sha: ShaChange::Keep,
        });
        info!(
            "ota bench: WiFi settings saved through the update page: {r:?} ({}-byte name)",
            ssid.len()
        );
    }
    if let Some(save) = URL.lock(|u| u.borrow_mut().take()) {
        // The saved WiFi name goes back unchanged and the password is kept.
        let ssid = node
            .update_view()
            .map(|v| v.settings.ssid.clone())
            .unwrap_or_default();
        let url_len = save.url.as_str().len();
        let r = node.update_cmd(UpdateCmd::SaveSettings {
            ssid,
            pwd: PwdChange::Keep,
            url: save.url,
            expected_sha: save.sha,
        });
        info!(
            "ota bench: update URL saved through the update page: {r:?} ({url_len}-byte URL, hash {})",
            if matches!(save.sha, ShaChange::Set(_)) {
                "set"
            } else {
                "cleared"
            }
        );
    }
    let mut s = HString::<UI_LINE_MAX>::new();
    let _ = write!(
        s,
        "screen={:?} app={:?} lit={} sheet={} toast={}",
        ui.screen(),
        ui.app_open(),
        ui.screen_on(),
        ui.fw_sheet_open(),
        ui.toast_open()
    );
    // Which sheet, dialog or toast shows, by kind only (never its text), and whether `ui shot`
    // would take a picture of this page.
    let _ = write!(s, " layers={}", ui.layers());
    let _ = match ui.shot_gate() {
        Ok(a) => write!(s, " shot=ok:{}", a.page),
        Err(r) => write!(s, " shot=refused:{}", r.id()),
    };
    if let Some(d) = ui.fw_decision() {
        let _ = write!(
            s,
            " decide={:?} needs_code={} typed={} miss={} focus={:?}",
            d.img.trust,
            d.img.needs_code(),
            d.code.as_str(),
            d.miss,
            d.focused()
        );
    }
    UI_LINE.lock(|l| *l.borrow_mut() = s);
}

/// The `ui state` reply: the running image, the update flow, the WiFi, the web window (WITH
/// its code: bench only) and the UI's last turn. Never the WiFi password or the update URL.
pub fn state_line() -> HString<STATE_MAX> {
    let mut s = HString::<STATE_MAX>::new();
    let slot = crate::chip::flash::ota_slots().map_or("none", |o| o.booted.label);
    let trial = matches!(chip_ota::update_possible(), Err(OtaError::Unconfirmed));
    let _ = write!(
        s,
        "ver={} slot={slot} on_trial={trial} state=",
        crate::FIRMWARE_VERSION
    );
    let (_, st) = ota::snapshot();
    let _ = match &st {
        State::Idle => write!(s, "Idle"),
        State::Checking => write!(s, "Checking"),
        State::Checked(i) => write!(
            s,
            "Checked(v={} {} newer={:?} len={})",
            i.version,
            i.trust.as_str(),
            i.newer,
            i.image_len
        ),
        State::Receiving {
            got,
            total,
            resumes,
            resuming,
            ..
        } => write!(
            s,
            "Receiving({got}/{total} resumes={resumes} resuming={resuming})"
        ),
        State::Verifying => write!(s, "Verifying"),
        State::AwaitDecision {
            info, keys, source, ..
        } => {
            let hex4 = info.hex4();
            write!(
                s,
                "AwaitDecision(v={} {} newer={:?} hex4={} key={}/{}/{} via={:?} left_s={:?})",
                info.version,
                info.trust.as_str(),
                info.newer,
                core::str::from_utf8(&hex4).unwrap_or("?"),
                keys.has_key,
                keys.same_key,
                keys.release_flavour,
                source.kind(),
                ota::left_s()
            )
        }
        State::Activated { info } => write!(s, "Activated(v={})", info.version),
        State::Failed(r) => match ota::url_facts().http_status {
            Some(code) => write!(s, "Failed({} http={code})", r.as_str()),
            None => write!(s, "Failed({})", r.as_str()),
        },
    };
    let _ = match wifi::now_keyless() {
        wifi::WifiNow::Station { ip: [a, b, c, d] } => write!(s, " wifi=Station({a}.{b}.{c}.{d})"),
        wifi::WifiNow::Hotspot { .. } => write!(s, " wifi=Hotspot"),
        wifi::WifiNow::Off => write!(s, " wifi=Off"),
        wifi::WifiNow::Joining => write!(s, " wifi=Joining"),
        wifi::WifiNow::Error(e) => write!(s, " wifi=Error({e:?})"),
    };
    let _ = match ota::web_window_left_s() {
        // BENCH ONLY: the address with the window's code.
        Some(left) => write!(
            s,
            " web=open left_s={left} url={}",
            ota::web_url().as_deref().map_or("", |u| u.as_str())
        ),
        None => write!(s, " web=closed"),
    };
    let set = ota::settings();
    let _ = write!(
        s,
        " locked_out={} ssid_len={} pwd_saved={} url_len={} sha_saved={} | ",
        ota::web_locked_out(),
        set.ssid.len(),
        set.password_saved,
        set.url.len(),
        set.sha.is_some()
    );
    UI_LINE.lock(|l| {
        let _ = s.push_str(&l.borrow());
    });
    s
}
