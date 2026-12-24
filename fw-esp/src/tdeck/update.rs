//! The T-Deck's update flow for the on-device UI (`handheld-ota`): the em-ui update port over
//! the update controller ([`crate::handheld::ota`]).
//!
//! The UI task owns the one [`TdeckUpdate`] and with it the run's [`UiCap`]: every decision, the
//! web window and the settings go through it, so nothing but the UI can install an update or
//! change where updates come from. The mapping itself (states, decisions, the settings save, the
//! view's revision) is [`crate::pure::handheld_ota::ui_view`], tested on the host; this module
//! reads the controller, the WiFi and the running image for it.
//!
//! The view is built at every read, which is cheap (a few short locks and copies); the boot
//! check of the running image (`otadata`, a flash read) is repeated at most every
//! [`CONFIRM_POLL_MS`] while the image is still on trial, and never after it was confirmed.

#[cfg(feature = "lua-apps")]
extern crate alloc;

#[cfg(feature = "lua-apps")]
use alloc::boxed::Box;
use core::cell::{Cell, RefCell};

use em_ui::update::{
    Secret, UpdateCmd, UpdateErr, UpdateView, WebClosed, WebWindow, WifiErr as UiWifiErr, WifiView,
};
use em_ui::update_node::UpdatePort;
use embassy_time::Instant;
use embermesh::ota_image::KeyPolicy;

use super::ota_cap::UiCap;
use crate::chip::ota::{self as chip_ota, OtaError};
use crate::handheld::ota::{self, SettingsError};
use crate::handheld::wifi::{WifiErr, WifiNow};
use crate::pure::handheld_ota::controller::{DecideError, Decided, Decision, State};
use crate::pure::handheld_ota::json::Reason;
use crate::pure::handheld_ota::ui_view::{self, Controller, Ctx, Fetch, Revs, SaveError, Saved};

/// How often the running image's confirmation is read again while it is on trial, ms.
const CONFIRM_POLL_MS: u64 = 2_000;
/// The run is confirmed this long after the boot when it stays healthy.
const CONFIRM_AFTER_S: u64 = crate::HEALTHY_AFTER.as_secs();

/// The update flow of the T-Deck's UI (see the module docs).
pub struct TdeckUpdate {
    /// `None` only if the capability was taken before (it never is): commands are then refused.
    cap: Option<UiCap>,
    revs: RefCell<Revs>,
    /// The running image was confirmed (it stays so for the run).
    confirmed: Cell<bool>,
    /// When the confirmation was last read (ms since boot).
    confirm_read_ms: Cell<Option<u64>>,
    /// The apps on the card, which the UI reads through the same node. On the heap, whose first
    /// region is the PSRAM: the UI task holds this for good.
    #[cfg(feature = "lua-apps")]
    pub(super) apps: Box<super::app_shelf::CardApps>,
}

impl core::fmt::Debug for TdeckUpdate {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TdeckUpdate")
            .field("cap", &self.cap.is_some())
            .finish_non_exhaustive()
    }
}

impl TdeckUpdate {
    /// The UI's update flow, holding the run's capability.
    pub fn new(cap: Option<UiCap>) -> Self {
        if cap.is_none() {
            log::error!("ota: the UI has no update capability; updates cannot be decided");
        }
        Self {
            cap,
            revs: RefCell::new(Revs::new()),
            confirmed: Cell::new(false),
            confirm_read_ms: Cell::new(None),
            #[cfg(feature = "lua-apps")]
            apps: Box::default(),
        }
    }

    /// Whether the running image is confirmed, and the seconds until it should be.
    fn confirmation(&self) -> (bool, Option<u32>) {
        let now = Instant::now();
        if !self.confirmed.get() {
            let ms = now.as_millis();
            let due = self
                .confirm_read_ms
                .get()
                .is_none_or(|t| ms.saturating_sub(t) >= CONFIRM_POLL_MS);
            if due {
                self.confirm_read_ms.set(Some(ms));
                // Only an image still on trial counts as unconfirmed: an activation in this run
                // (`Busy`) needed a confirmed one, and a node without the OTA layout has none.
                let on_trial = matches!(chip_ota::update_possible(), Err(OtaError::Unconfirmed));
                self.confirmed.set(!on_trial);
            }
        }
        if self.confirmed.get() {
            return (true, None);
        }
        let left = CONFIRM_AFTER_S
            .checked_sub(now.as_secs())
            .filter(|&s| s > 0);
        (false, left.and_then(|s| u32::try_from(s).ok()))
    }

    /// The controller, as the UI may drive it.
    fn ctl(&self) -> Option<Ctl<'_>> {
        self.cap.as_ref().map(Ctl)
    }
}

/// The WiFi as the update page shows it.
fn wifi_view(w: WifiNow) -> WifiView {
    match w {
        WifiNow::Off => WifiView::Off,
        WifiNow::Joining => WifiView::Joining,
        WifiNow::Station { ip } => WifiView::Station { ip },
        WifiNow::Hotspot { ssid, key } => WifiView::Hotspot {
            ssid: heapless::String::try_from(ssid).unwrap_or_default(),
            key: Secret::from_str_lossy(&key),
        },
        WifiNow::Error(e) => WifiView::Error(match e {
            WifiErr::NoCredentials => UiWifiErr::NoSsid,
            WifiErr::Unsupported => UiWifiErr::Unavailable,
            WifiErr::BadCredentials
            | WifiErr::NoKey
            | WifiErr::RadioInit
            | WifiErr::NoMemory
            | WifiErr::Thread => UiWifiErr::Failed,
        }),
    }
}

impl UpdatePort for TdeckUpdate {
    fn view(&self) -> Option<UpdateView> {
        let (_, st) = ota::snapshot();
        let set = ota::settings();
        let facts = ota::url_facts();
        let ctx = Ctx {
            running: crate::FIRMWARE_VERSION,
            url: &set.url,
            expected_sha: set.sha.is_some(),
            left_s: ota::left_s(),
            http_status: facts.http_status,
            plain: facts.plain,
            redirected: facts.redirected,
        };
        let mut v = UpdateView::idle(crate::FIRMWARE_VERSION);
        v.running_trust = match chip_ota::key_policy() {
            KeyPolicy::Release(_) => em_ui::update::Trust::Signed,
            KeyPolicy::DevUnsigned => em_ui::update::Trust::Unsigned,
        };
        (v.confirmed, v.confirm_left_s) = self.confirmation();
        v.wifi = wifi_view(ota::wifi_now());
        // The address with the window's code: on this screen only.
        v.web = ota::web_window_left_s().map(|left_s| WebWindow {
            left_s,
            url: ota::web_url()
                .map(|u| Secret::from_str_lossy(&u))
                .unwrap_or_default(),
        });
        v.web_closed = (v.web.is_none() && ota::web_locked_out()).then_some(WebClosed::WrongCodes);
        v.settings = ui_view::settings(&Saved {
            ssid: &set.ssid,
            pwd_saved: set.password_saved,
            url: &set.url,
            sha: set.sha,
        });
        v.state = ui_view::state(&st, &ctx);
        v.ble_upload =
            ui_view::ble_upload(crate::handheld::ble_ota::row_facts(crate::BLE.is_enabled()));
        self.revs.borrow_mut().stamp(&mut v);
        Some(v)
    }

    fn cmd(&mut self, c: UpdateCmd) -> Result<(), UpdateErr> {
        let mut ctl = self.ctl().ok_or(UpdateErr::Unavailable)?;
        ui_view::run(&mut ctl, c)
    }

    #[cfg(feature = "lua-apps")]
    fn apps(&self) -> Option<&dyn em_ui::update_node::AppPort> {
        Some(&*self.apps)
    }

    #[cfg(feature = "lua-apps")]
    fn apps_mut(&mut self) -> Option<&mut dyn em_ui::update_node::AppPort> {
        Some(&mut *self.apps)
    }
}

/// The controller with the UI's capability.
struct Ctl<'a>(&'a UiCap);

const fn save_err(e: SettingsError) -> SaveError {
    match e {
        SettingsError::Wifi => SaveError::Wifi,
        SettingsError::Url => SaveError::Url,
        SettingsError::TooLong => SaveError::TooLong,
    }
}

impl Controller for Ctl<'_> {
    fn state(&self) -> State {
        ota::snapshot().1
    }

    fn decide(&mut self, d: Decision, sha256: &[u8; 32]) -> Result<Decided, DecideError> {
        ota::decide(self.0, d, sha256)
    }

    fn cancel(&mut self) -> bool {
        ota::cancel()
    }

    fn web_window(&mut self, open: bool) {
        ota::web_window(self.0, open);
    }

    fn restart_first(&self) -> bool {
        ota::with(|m| m.restart_first())
    }

    fn ble_locked(&self) -> bool {
        ota::with(|m| m.ble_gate().is_locked())
    }

    fn ble_unlock(&mut self) {
        ota::ble_unlock(self.0);
    }

    fn with_saved(
        &self,
        f: &mut dyn FnMut(&Saved<'_>) -> Result<(), UpdateErr>,
    ) -> Result<(), UpdateErr> {
        let s = ota::settings();
        f(&Saved {
            ssid: &s.ssid,
            pwd_saved: s.password_saved,
            url: &s.url,
            sha: s.sha,
        })
    }

    fn set_wifi(&mut self, ssid: &str, pwd: Option<&str>) -> Result<(), SaveError> {
        ota::set_wifi(self.0, ssid, pwd).map_err(save_err)
    }

    fn set_update_url(&mut self, url: &str, sha: Option<[u8; 32]>) -> Result<(), SaveError> {
        ota::set_update_url(self.0, url, sha).map_err(save_err)
    }

    fn fetch(&mut self, f: Fetch) -> Result<(), UpdateErr> {
        crate::handheld::fetch::request(self.0, f).map_err(|r| match r {
            Reason::NoUrl => UpdateErr::Invalid,
            Reason::Busy => UpdateErr::Busy,
            Reason::RestartFirst => UpdateErr::RestartFirst,
            _ => UpdateErr::NotNow,
        })
    }

    /// The hotspot window, with the UI's capability (the UI may switch networks).
    #[cfg(feature = "handheld-hotspot")]
    fn hotspot(&mut self, on: bool) -> Result<(), UpdateErr> {
        use crate::handheld::ota::{HotspotStart, Opener};
        match ota::hotspot(Opener::Ui(self.0), on) {
            // The key and the code are on this screen from the next view.
            HotspotStart::Started { .. }
            | HotspotStart::Already
            | HotspotStart::Stopped
            | HotspotStart::NotActive => Ok(()),
            HotspotStart::Busy => Err(UpdateErr::Busy),
            HotspotStart::Refused(Reason::Unconfirmed) => Err(UpdateErr::Unconfirmed),
            HotspotStart::Refused(_) | HotspotStart::NoEntropy => Err(UpdateErr::NotNow),
        }
    }
}

impl TdeckUpdate {
    /// Whether the UI should read the update flow every second: something runs or waits, the
    /// web window is open, the WiFi is not off, or the running image is still on trial. Nothing
    /// else changes the view without the UI asking (its own commands read it back at once).
    pub fn wants_poll(&self) -> bool {
        !self.confirmed.get()
            || ota::web_window_left_s().is_some()
            || !matches!(ota::snapshot().1, State::Idle)
            || !matches!(crate::handheld::wifi::now_keyless(), WifiNow::Off)
    }
}
