//! The handheld's update controller: the one place every update source feeds (the web page on
//! the WiFi address, the update URL ([`crate::handheld::fetch`]) and Bluetooth
//! ([`crate::handheld::ble_ota`])), with
//! the install rules of
//! [`crate::pure::handheld_ota::controller`] and the flash work of [`crate::chip::ota`].
//!
//! - A source checks a header ([`check_header`]) and starts a session ([`begin`]); the returned
//!   [`Upload`] takes the image ([`Upload::write`], paced so that flash operations, which stop
//!   the radio, BLE and the display while they run, are at least
//!   [`MIN_GAP_MS`](crate::pure::handheld_ota::pacing::MIN_GAP_MS) apart) and checks what the
//!   flash holds ([`Upload::finish`]: the read-back's SHA-256 against the header's).
//! - A verified image is staged, never installed by a source. The UI shows [`snapshot`] and
//!   passes the user's answer to [`decide`], which needs the UI's [`UiCap`]: no web, URL or
//!   Bluetooth handler can hold one.
//! - The web page's upload window is opened and closed by the UI ([`web_window`]); its address
//!   with the one-window code is [`web_url`]. With feature `handheld-hotspot` it can also run on
//!   the handheld's own WPA2 hotspot (`hotspot`), opened by the UI or by the CLI's `start ota`
//!   under the rules of [`crate::pure::handheld_ota::hotspot`]; every close of a hotspot window
//!   stops the hotspot and wipes its key. Requests are routed against the code with
//!   [`route_web`], which refuses an address after too many wrong codes from it, and closes the
//!   window after too many from all addresses (once a web upload already running has ended).
//! - The update URL and its expected SHA-256 ([`set_update_url`]) are kept in `/handheld_ota`,
//!   written by the mesh loop ([`take_settings_file`]); the WiFi name and password
//!   ([`set_wifi`]) go to the station at once and wait for the prefs ([`take_wifi_for_prefs`]).
//!   Only the UI changes them (with its [`UiCap`]): never the CLI, the companion protocol or the
//!   web page.
//!
//! - Bluetooth uploads pass the Bluetooth gate first ([`begin_ble`]); failed and discarded
//!   updates lock them until the user allows them again on the device ([`ble_unlock`]). The
//!   lock is kept in a retained RTC word, so a software reset does not clear it
//!   ([`restore_ble_gate`]).
//!
//! Neither the URL, the password nor the code is ever logged.

use core::cell::RefCell;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Instant, Timer};
use embermesh::ota_image::{HEADER_LEN, HeaderError, OtaHeader};
use embermesh::storage::{Storage, StoreError};
use heapless::String as HString;
use log::{info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::chip::ota::{self, OtaError, OtaSession, SECTOR_LEN, Verified};
use crate::handheld::wifi::{self, Hold, HoldGuard, WifiNow, WifiWant};
use crate::pure::handheld_ota::code::{self, CODE_BYTES, CODE_LEN};
use crate::pure::handheld_ota::config_file::{self, FILE_MAX};
use crate::pure::handheld_ota::controller::{
    BleFacts, DecideError, Decided, Decision, GateKeeper, KeyFacts, Machine, PackageInfo, Slot,
    Source, State, VERSION_MAX,
};
use crate::pure::handheld_ota::hotspot::{CloseWhy, WindowNet, teardown};
use crate::pure::handheld_ota::json::Reason;
use crate::pure::handheld_ota::pacing::FlashPacer;
use crate::pure::handheld_ota::trust::Trust;
use crate::pure::handheld_ota::url::{URL_MAX, parse_url};
use crate::pure::handheld_ota::version;
use crate::pure::handheld_ota::web::{Lockout, Route, Standing};
use crate::pure::handheld_ota::wifi_policy::creds_usable;
pub use crate::tdeck::ota_cap::UiCap;

/// The state machine; `Verified` is the staged image, which holds the slot busy.
/// With it, the keeper of the Bluetooth gate's retained word.
static CTL: Mutex<CriticalSectionRawMutex, RefCell<(Machine<Verified>, GateKeeper)>> =
    Mutex::new(RefCell::new((Machine::new(), GateKeeper::new())));

/// Milliseconds since boot.
fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// The flash work behind a decision.
struct HwSlot;

impl Slot for HwSlot {
    type Staged = Verified;

    fn activate(&mut self, v: Verified) -> Result<(), Reason> {
        ota::activate(v).map_err(|e| {
            warn!("ota: activation failed: {e}");
            Reason::Flash
        })
    }

    fn discard(&mut self, v: Verified) {
        ota::discard_staged(v);
    }

    fn unstage(&mut self) -> Result<(), Reason> {
        ota::unstage_activated().map_err(|e| {
            warn!("ota: uninstall failed: {e}");
            Reason::Flash
        })
    }
}

/// Runs `f` on the machine. The flash work a decision or a timeout needs runs inside, so no
/// other caller sees a half-done change. A change of the Bluetooth gate goes to its retained
/// word before the lock is released, once the gate was restored from it
/// ([`restore_ble_gate`]; see [`GateKeeper`]).
pub(crate) fn with<R>(f: impl FnOnce(&mut Machine<Verified>) -> R) -> R {
    CTL.lock(|c| {
        let mut c = c.borrow_mut();
        let (m, keeper) = &mut *c;
        let (r, word) = keeper.run(m, f);
        if let Some(word) = word {
            crate::chip::retained::store_ble_gate_word(word);
        }
        r
    })
}

/// Takes the Bluetooth gate from its retained word at boot, before anything else runs on the
/// machine: failures and the lock survive a software reset; a power-on (or a word that does not
/// decode) is a clean gate. Until this ran, nothing writes the word.
pub fn restore_ble_gate() {
    let word = crate::chip::retained::load_ble_gate_word();
    let g = CTL.lock(|c| {
        let mut c = c.borrow_mut();
        let (m, keeper) = &mut *c;
        keeper.restore(m, word)
    });
    if g.is_locked() || g.failures > 0 {
        info!(
            "ota: Bluetooth uploads {} ({} failure(s) kept)",
            if g.is_locked() { "locked" } else { "open" },
            g.failures
        );
    }
}

/// Allows Bluetooth uploads again after failed or discarded updates (the UI only).
pub fn ble_unlock(_cap: &UiCap) {
    with(Machine::ble_unlock);
    info!("ota: Bluetooth uploads allowed again on the device");
}

/// Discards an undecided image whose time to decide ran out.
pub fn tick() {
    let now = now_ms();
    if with(|m| m.tick(now, &mut HwSlot)) {
        warn!("ota: not confirmed in time; staged image discarded");
    }
}

/// The update's state with a revision that changes with every change (redraw when it moves).
pub fn snapshot() -> (u32, State) {
    tick();
    with(|m| m.snapshot())
}

/// Seconds left to decide on a staged image, when it has a deadline.
pub fn left_s() -> Option<u32> {
    let now = now_ms();
    with(|m| m.state().left_s(now))
}

/// Records whether the saved Bluetooth PIN is the default one (the mesh loop, after every
/// step): Bluetooth updates are refused while it is, and while the stack still runs with it.
pub fn note_ble_pin_default(default: bool) {
    crate::handheld::ble_ota::note_saved_pin_default(default);
}

/// What the WiFi is doing.
pub fn wifi_now() -> WifiNow {
    wifi::now()
}

/// The `Reason` of a chip-level error.
pub(crate) const fn reason_of(e: OtaError) -> Reason {
    match e {
        OtaError::Busy | OtaError::NoBuffer => Reason::Busy,
        OtaError::Refused => Reason::Locked,
        OtaError::TooLarge | OtaError::Header(HeaderError::TooLarge) => Reason::TooLarge,
        OtaError::Header(HeaderError::Board) => Reason::Board,
        OtaError::Header(HeaderError::Role) => Reason::Role,
        OtaError::Header(_) | OtaError::NotAppImage => Reason::Header,
        OtaError::HashMismatch => Reason::Hash,
        OtaError::ImageKey => Reason::Signature,
        OtaError::Unconfirmed => Reason::Unconfirmed,
        OtaError::Overrun | OtaError::Incomplete => Reason::Network,
        OtaError::NoOtaLayout | OtaError::Flash(_) | OtaError::Updater => Reason::Flash,
    }
}

/// The package facts of a checked header.
fn info_of(h: &OtaHeader, trust: Trust) -> PackageInfo {
    let text = h.version_str().unwrap_or("");
    let mut version = HString::<VERSION_MAX>::new();
    // The header's text field is at most 16 bytes, the capacity.
    let _ = version.push_str(text);
    PackageInfo {
        // The bare version (`1.19.0.1`): the display text `FIRMWARE_VERSION` is not a version.
        newer: version::compare(&version, embermesh::version::VERSION),
        version,
        trust,
        image_len: h.image_len,
        sha256: h.image_sha256,
    }
}

/// Checks a package header for a package of `content_len` bytes in all: this board and role,
/// the lengths, and what its signature means. Nothing is written and no state changes (the web
/// page's check; the URL's goes through [`url_checked`]).
///
/// # Errors
///
/// The reason the header is refused.
pub fn check_header(raw: &[u8; HEADER_LEN], content_len: u32) -> Result<PackageInfo, Reason> {
    let (h, trust) = ota::classify_header(raw, content_len).map_err(reason_of)?;
    Ok(info_of(&h, trust))
}

// --- The update URL's fetch (`crate::handheld::fetch`) ------------------------------------------

/// Starts a fetch from the update URL (see `Machine::url_start`): its id, and the header an
/// earlier check found, if any.
///
/// # Errors
///
/// [`Reason::Busy`].
pub(crate) fn url_start() -> Result<(u32, Option<PackageInfo>), Reason> {
    with(Machine::url_start)
}

/// Whether URL fetch `id` is still wanted (not cancelled, not replaced, its session running).
pub(crate) fn url_running(id: u32) -> bool {
    with(|m| m.url_running(id))
}

/// Checks the header URL check `id` read (see [`check_header`]) and shows it as checked, or
/// why it is refused.
///
/// # Errors
///
/// [`Reason::Cancelled`] (that fetch no longer runs; nothing changes), the header's reason, or
/// [`Reason::Signature`] (the URL would not install it).
pub(crate) fn url_checked(
    id: u32,
    raw: &[u8; HEADER_LEN],
    content_len: u32,
) -> Result<PackageInfo, Reason> {
    if !url_running(id) {
        return Err(Reason::Cancelled);
    }
    let info = check_header(raw, content_len)?;
    with(|m| m.url_checked(id, info.clone()))?;
    Ok(info)
}

/// Ends URL fetch `id`, failed before its session started (nothing when it no longer runs).
pub(crate) fn url_failed(id: u32, reason: Reason, http_status: Option<u16>) {
    with(|m| m.url_failed(id, reason, http_status));
}

/// Records a connection of URL fetch `id`: over TLS or plain `http`, after a redirect or not.
pub(crate) fn url_hop(id: u32, tls: bool, redirected: bool) {
    with(|m| m.url_hop(id, tls, redirected));
}

/// What the view needs of the URL fetch: the server's status of the failure shown, whether a
/// hop of the last fetch was plain `http`, and whether it followed a redirect.
pub fn url_facts() -> UrlFacts {
    with(|m| UrlFacts {
        http_status: m.http_status(),
        plain: m.url_plain(),
        redirected: m.url_redirected(),
    })
}

/// What [`url_facts`] tells.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UrlFacts {
    /// The server's status of the failure shown, when that was its cause.
    pub http_status: Option<u16>,
    /// A hop of the last URL fetch was plain `http`.
    pub plain: bool,
    /// The last URL fetch followed a redirect.
    pub redirected: bool,
}

/// Starts a session from `src` for the package whose header is `raw`, `content_len` bytes in
/// all. Refused while a session runs or an image is staged or installed ([`Reason::Busy`]),
/// while the running image is unconfirmed, and per the source's own rules (see the state
/// machine).
///
/// # Errors
///
/// The reason.
pub fn begin(src: Source, raw: &[u8; HEADER_LEN], content_len: u32) -> Result<Upload, Reason> {
    begin_with(src, raw, content_len, None)
}

/// [`begin`] for Bluetooth, from the peer labelled `peer` (display only), with the gate's facts
/// as they are now. The gate is checked first, before the header: a refused peer learns nothing
/// of what the device would make of its package.
///
/// # Errors
///
/// The gate's reason, then [`begin`]'s.
pub(crate) fn begin_ble(
    peer: [u8; 2],
    facts: BleFacts,
    raw: &[u8; HEADER_LEN],
    content_len: u32,
) -> Result<Upload, Reason> {
    // The cheap refusals first: the gate, a session or image in the way, the flash side. Only
    // then the header and its signature.
    if let Some(r) = with(|m| {
        m.ble_refusal(Some(facts))
            .or_else(|| m.busy().then_some(Reason::Busy))
    }) {
        return Err(r);
    }
    possible()?;
    begin_with(Source::Ble { peer }, raw, content_len, Some(facts))
}

/// Whether an update could be taken now (reads `otadata`; see [`possible`]).
pub(crate) fn possible_now() -> Result<(), Reason> {
    possible()
}

fn begin_with(
    src: Source,
    raw: &[u8; HEADER_LEN],
    content_len: u32,
    ble: Option<BleFacts>,
) -> Result<Upload, Reason> {
    let (h, trust) = classify(raw, content_len)?;
    let info = info_of(&h, trust);
    // Read before the lock: it reads `otadata`.
    let possible = possible();
    let id = with(|m| m.begin(src, info, possible, ble))?;
    let session = match open_session(h.image_len) {
        Ok(s) => s,
        Err(e) => {
            let r = reason_of(e);
            with(|m| m.fail(id, r));
            return Err(r);
        }
    };
    info!(
        "ota: session {id} from {:?}: {} image bytes ({})",
        src.kind(),
        h.image_len,
        trust.as_str()
    );
    Ok(Upload {
        id,
        image_len: h.image_len,
        session: Some(session),
        sha: h.image_sha256,
        pacer: FlashPacer::new(),
        _hold: matches!(src, Source::Web { .. }).then(|| wifi::hold(Hold::Upload)),
        fail: Reason::Network,
        hash_fail: Reason::Hash,
    })
}

// Stack depth: `begin` runs on the network thread (the URL fetch and the web upload), whose
// stack is small. Reading `otadata` (`update_possible`, `OtaSession::begin`) puts the 3 KiB
// partition-table buffer on the stack, and the signature check (`classify_header`) needs about
// 8 KiB of its own below its caller. Inlined into `begin`, the buffer stayed in `begin`'s frame
// while the signature check ran under it. These three are kept out of line so each runs, and
// returns, on its own: the deepest of them sets the depth, not their sum.

/// [`ota::classify_header`] in a frame of its own (see above).
#[inline(never)]
fn classify(raw: &[u8; HEADER_LEN], content_len: u32) -> Result<(OtaHeader, Trust), Reason> {
    ota::classify_header(raw, content_len).map_err(reason_of)
}

/// [`ota::update_possible`] in a frame of its own (see above).
#[inline(never)]
fn possible() -> Result<(), Reason> {
    ota::update_possible().map_err(reason_of)
}

/// [`OtaSession::begin`] in a frame of its own (see above).
#[inline(never)]
fn open_session(image_len: u32) -> Result<OtaSession, OtaError> {
    OtaSession::begin(image_len)
}

/// One session's image going into the inactive slot (see [`begin`]). Dropping it before
/// [`Upload::finish`] ends the session as failed (with [`Reason::Network`] unless
/// [`Upload::abort`] named another) and makes the slot's first sector unbootable.
pub struct Upload {
    id: u32,
    /// The image length from the header.
    image_len: u32,
    /// Always `Some` until `finish` or the drop.
    session: Option<OtaSession>,
    sha: [u8; 32],
    pacer: FlashPacer,
    _hold: Option<HoldGuard>,
    fail: Reason,
    /// The reason a read-back whose hash differs ends with.
    hash_fail: Reason,
}

impl core::fmt::Debug for Upload {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Upload")
            .field("id", &self.id)
            .field("received", &self.received())
            .finish_non_exhaustive()
    }
}

impl Upload {
    /// The session's id.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The image length from the header.
    pub fn image_len(&self) -> u32 {
        self.image_len
    }

    /// Image bytes taken so far.
    pub fn received(&self) -> u32 {
        self.session.as_ref().map_or(0, OtaSession::received)
    }

    /// Waits until the next flash operation may start.
    async fn pace(&mut self) {
        let wait = self.pacer.wait_ms(now_ms());
        if wait > 0 {
            Timer::after_millis(wait).await;
        }
    }

    /// Records that a flash operation ended now.
    fn paced(&mut self) {
        self.pacer.section_done(now_ms());
    }

    fn fail(&mut self, r: Reason) -> Reason {
        self.fail = r;
        r
    }

    /// Takes the next image bytes. Each sector is erased and then programmed in two steps,
    /// each at least the pacing gap after the last flash operation; the bytes in between only
    /// fill the sector buffer.
    ///
    /// # Errors
    ///
    /// [`Reason::Cancelled`] (cancelled, or the web window closed), [`Reason::Header`] (not an
    /// app image), [`Reason::Network`] (more bytes than the image), [`Reason::Flash`]. Drop the
    /// upload after an error.
    pub async fn write(&mut self, mut data: &[u8]) -> Result<(), Reason> {
        while !data.is_empty() {
            if !with(|m| m.may_continue(self.id)) {
                return Err(self.fail(Reason::Cancelled));
            }
            let Some(s) = self.session.as_mut() else {
                return Err(Reason::Flash);
            };
            // SECTOR_LEN is 4096: the remainder fits usize.
            let fill = (s.received() % SECTOR_LEN as u32) as usize;
            let room = SECTOR_LEN - fill;
            if data.len() < room {
                s.write(data).map_err(reason_of).map_err(|r| self.fail(r))?;
                data = &[];
            } else {
                // All but the sector's last byte first: no flash operation, and the image's
                // first bytes are checked (before anything is erased) when this is sector 0.
                let (head, rest) = data.split_at(room);
                let (most, last) = head.split_at(room - 1);
                s.write(most).map_err(reason_of).map_err(|r| self.fail(r))?;
                self.erase_paced().await?;
                self.pace().await;
                let Some(s) = self.session.as_mut() else {
                    return Err(Reason::Flash);
                };
                // The last byte fills the sector: it is programmed now (already erased).
                let r = s.write(last).map_err(reason_of);
                self.paced();
                r.map_err(|r| self.fail(r))?;
                data = rest;
            }
            let got = self.received();
            let id = self.id;
            with(|m| m.progress(id, got));
        }
        Ok(())
    }

    /// Erases the sector being filled, after the pacing gap.
    async fn erase_paced(&mut self) -> Result<(), Reason> {
        self.pace().await;
        let Some(s) = self.session.as_mut() else {
            return Err(Reason::Flash);
        };
        let r = s.erase_next().map_err(reason_of);
        self.paced();
        r.map(|_| ()).map_err(|r| self.fail(r))
    }

    /// Records a resumed download (the URL fetcher): from now on a read-back whose hash
    /// differs means the file changed on the server between the parts.
    pub fn resumed(&mut self) {
        let id = self.id;
        with(|m| m.resumed(id));
        self.hash_fail = Reason::Changed;
    }

    /// Shows that the download stalled and reconnects (`true`), or no longer does.
    pub fn set_resuming(&self, on: bool) {
        let id = self.id;
        with(|m| m.set_resuming(id, on));
    }

    /// Ends the session as failed with `reason` (the slot's first sector is erased).
    pub fn abort(mut self, reason: Reason) {
        self.fail = reason;
    }

    /// Programs the rest, reads the image back and checks its SHA-256 against the header's;
    /// the image then waits for the user's decision on the device.
    ///
    /// # Errors
    ///
    /// [`Reason::Network`] (fewer bytes than the image), [`Reason::Flash`], [`Reason::Hash`],
    /// [`Reason::Cancelled`] (cancelled meanwhile: the image is discarded).
    pub async fn finish(mut self) -> Result<(), Reason> {
        let id = self.id;
        if !self.received().is_multiple_of(SECTOR_LEN as u32) {
            // The last, partial sector: erased here, programmed by the finish below.
            self.erase_paced().await?;
        }
        self.pace().await;
        with(|m| m.verifying(id));
        let Some(s) = self.session.take() else {
            return Err(Reason::Flash);
        };
        let sha = self.sha;
        let r = s.finish_any(&sha).await;
        self.paced();
        let (v, keys): (Verified, KeyFacts) = match r {
            Ok(ok) => ok,
            Err(e) => {
                let r = match reason_of(e) {
                    Reason::Hash => self.hash_fail,
                    r => r,
                };
                return Err(self.fail(r));
            }
        };
        let now = now_ms();
        let staged = with(|m| {
            m.verified(id, v, keys, now, &mut HwSlot);
            matches!(m.state(), State::AwaitDecision { .. })
        });
        // The session ended either way: nothing for the drop to do.
        self.id = 0;
        if staged {
            info!("ota: session {id} staged; waiting for a decision on the device");
            Ok(())
        } else {
            Err(Reason::Cancelled)
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        // Drops (and so ends) the session first: its first sector is erased.
        drop(self.session.take());
        if self.id != 0 {
            let (id, r) = (self.id, self.fail);
            with(|m| m.fail(id, r));
            info!("ota: session {id} ended: {}", r.as_str());
        }
    }
}

/// Asks a running session to stop, or clears a checked or failed state; `true` if it did. A
/// staged or installed image needs [`decide`].
pub fn cancel() -> bool {
    with(Machine::cancel)
}

/// Takes the user's decision on the staged or installed image whose SHA-256 is `sha256` (see
/// the state machine). On [`Decided::Restart`] the node restarts at once.
///
/// # Errors
///
/// [`DecideError`].
pub fn decide(_cap: &UiCap, d: Decision, sha256: &[u8; 32]) -> Result<Decided, DecideError> {
    let now = now_ms();
    let r = with(|m| m.decide(d, sha256, now, &mut HwSlot));
    match r {
        Ok(Decided::Restart) => {
            warn!("ota: update installed; restarting");
            crate::handheld::ble_ota::note_restarting();
            crate::net::ota_http::OTA.request_reboot();
        }
        Ok(Decided::Installed) => warn!("ota: update installed; it boots at the next restart"),
        Ok(Decided::Discarded) => info!("ota: update discarded"),
        Err(e) => info!("ota: decision {d:?} refused: {e:?}"),
    }
    r
}

// --- The web upload window ---------------------------------------------------------------------

/// The window's code in its canonical form (eight Crockford base32 symbols, no hyphen).
pub(crate) type Token = HString<CODE_LEN>;
/// `http://255.255.255.255/u#XXXX-XXXX` (34 bytes) fits.
pub type WebUrl = HString<48>;

/// The web window's state.
struct Window {
    /// The code; empty (and wiped) while the window is closed.
    token: Token,
    hold: Option<HoldGuard>,
    /// Seconds since boot when it opened, and of the last upload progress.
    opened_s: u32,
    last_s: u32,
    /// Wrong codes seen in this window, per address and in all.
    lockout: Lockout,
    /// The window reached its total of wrong codes (until it is opened again): it is closed,
    /// or closes when the upload running ends.
    locked_out: bool,
    /// The window must close for too many wrong codes once no web upload runs.
    close_pending: bool,
    /// The network the window is open on; `None` while it is closed.
    net: Option<WindowNet>,
}

static WEB: Mutex<CriticalSectionRawMutex, RefCell<Window>> = Mutex::new(RefCell::new(Window {
    token: HString::new(),
    hold: None,
    opened_s: 0,
    last_s: 0,
    lockout: Lockout::new(),
    locked_out: false,
    close_pending: false,
    net: None,
}));

pub(crate) fn now_s() -> u32 {
    u32::try_from(Instant::now().as_secs()).unwrap_or(u32::MAX)
}

/// Opens or closes the web page's upload window. Opening (or reopening, which makes a new
/// code) holds the WiFi, asks for the station, and makes a fresh code of 40 bits from the
/// firmware's random generator; uploads are refused until a code was made. Closing drops the
/// hold and wipes the code; an upload running stops at its next write. The window also closes
/// itself after the OTA upload page's limits (10 minutes without upload progress, 20 minutes
/// in all) and after
/// [`MAX_TOTAL_WRONG_CODES`](crate::pure::handheld_ota::web::MAX_TOTAL_WRONG_CODES) wrong
/// codes from all addresses ([`route_web`]). Call from the main thread (the UI).
pub fn web_window(_cap: &UiCap, open: bool) {
    if open {
        open_window(WindowNet::Station);
    } else {
        close_window(CloseWhy::User);
    }
}

/// Opens (or reopens, with a new code) the window on `net` (see [`web_window`]). A hotspot
/// window needs its key set first (`wifi::set_hotspot_key`); a station window that replaces a
/// hotspot one stops the hotspot and wipes its key.
fn open_window(net: WindowNet) {
    use meshcore::rng::Rng as _;
    let mut raw = Zeroizing::new([0u8; CODE_BYTES]);
    crate::RNG.rng().fill_bytes(&mut *raw);
    let symbols = Zeroizing::new(code::from_bytes(&raw));
    let mut token = Zeroizing::new(Token::new());
    for &c in symbols.iter() {
        // Eight symbols fit the capacity exactly.
        let _ = token.push(char::from(c));
    }
    let hold = wifi::hold(Hold::WebWindow);
    let now = now_s();
    let before = WEB.lock(|w| {
        let mut w = w.borrow_mut();
        w.token.zeroize();
        w.token.clone_from(&token);
        w.hold = Some(hold);
        w.opened_s = now;
        w.last_s = now;
        w.lockout = Lockout::new();
        w.locked_out = false;
        w.close_pending = false;
        w.net.replace(net)
    });
    match net {
        WindowNet::Station => {
            if teardown(before, CloseWhy::User).stop_hotspot {
                stop_hotspot();
            }
            wifi::want(WifiWant::Station);
        }
        WindowNet::Hotspot(_) => wifi::want(WifiWant::Hotspot),
    }
    with(Machine::open_web);
    match net {
        WindowNet::Station => info!("ota: web upload window open"),
        WindowNet::Hotspot(by) => info!("ota: web upload window open on the hotspot ({by:?})"),
    }
}

/// Stops the hotspot and wipes its key (nothing to stop without the feature: no window can be
/// on a hotspot then).
fn stop_hotspot() {
    #[cfg(feature = "handheld-hotspot")]
    wifi::stop_hotspot();
}

/// Closes the window (see [`web_window`]) for `why` (logged); a hotspot window stops the
/// hotspot and wipes its key ([`teardown`]).
pub(crate) fn close_window(why: CloseWhy) {
    let (hold, net) = WEB.lock(|w| {
        let mut w = w.borrow_mut();
        w.token.zeroize();
        w.close_pending = false;
        (w.hold.take(), w.net.take())
    });
    if teardown(net, why).stop_hotspot {
        stop_hotspot();
    }
    let was_open = with(|m| {
        let o = m.web_open();
        m.close_web();
        o
    });
    drop(hold);
    if was_open {
        info!("ota: web upload window {}", why.text());
    }
}

/// The network the window is open on; `None` while it is closed.
pub(crate) fn window_net() -> Option<WindowNet> {
    WEB.lock(|w| w.borrow().net)
}

/// Routes a request from `client` with `f` (given the window's code, empty while it is closed
/// or must not be checked) and counts a wrong code against the client and the window: the code
/// is read and the counts kept under one lock, so no request is checked against the code after
/// its address or the window reached its limit
/// ([`Lockout`](crate::pure::handheld_ota::web::Lockout)). An address at its limit is refused
/// from then on; the window stays open for the others. At the window's limit everyone is
/// refused, and the window closes (the WiFi hold goes, as on any close) at once, or, while a
/// web upload that passed the gate before runs, when that upload ends (finished, failed or
/// timed out): a burst of wrong codes from the network never aborts the user's upload.
pub(crate) fn route_web(client: [u8; 4], f: impl FnOnce(&[u8]) -> Route) -> Route {
    let (route, close, newly_out) = WEB.lock(|w| {
        let mut w = w.borrow_mut();
        let w = &mut *w;
        let before = w.lockout.standing(client);
        let (r, close) = w.lockout.route(client, w.token.as_bytes(), f);
        if close {
            w.locked_out = true;
            w.close_pending = true;
        }
        let newly_out =
            before == Standing::Open && w.lockout.standing(client) == Standing::AddressOut;
        (r, close, newly_out)
    });
    if close {
        warn!("ota: too many wrong codes on the web page from the network");
        if web_upload_running() {
            info!("ota: web upload window closes when the upload running ends");
        } else {
            close_window(CloseWhy::WrongCodes);
        }
    } else if newly_out {
        warn!("ota web: an address is refused from now on: too many wrong codes from it");
    }
    route
}

/// Bench only (`ota-bench`): counts `n` wrong codes from `n` made-up addresses (198.18.0.1
/// and up, a range kept for benchmarks), as if each had sent one through the gate, so the
/// window's total limit can be reached on a bench with one host. The answer to the last one.
#[cfg(feature = "ota-bench")]
pub fn bench_wrong_codes(n: u8) -> Option<Route> {
    use crate::pure::handheld_ota::web::{CLOSED, WRONG_CODE};
    let mut last = None;
    for i in 0..n {
        // As the router answers: no code to check is a closed window, any code is wrong.
        let r = route_web([198, 18, 0, i.wrapping_add(1)], |code| {
            if code.is_empty() { CLOSED } else { WRONG_CODE }
        });
        last = Some(r);
    }
    last
}

/// Whether an upload session runs (receiving or checking what the flash holds).
pub(crate) fn web_upload_running() -> bool {
    matches!(snapshot().1, State::Receiving { .. } | State::Verifying)
}

/// Closes the window that reached its total of wrong codes once no upload runs (called every
/// second by the window task).
pub(crate) fn close_if_pending() {
    if WEB.lock(|w| w.borrow().close_pending) && !web_upload_running() {
        close_window(CloseWhy::WrongCodes);
    }
}

/// Whether the window reached its total of wrong codes from all addresses (until it is opened
/// again): it is closed, or closes when the upload running ends.
pub fn web_locked_out() -> bool {
    WEB.lock(|w| w.borrow().locked_out)
}

/// The window's code (empty while closed).
fn token() -> Zeroizing<Token> {
    WEB.lock(|w| Zeroizing::new(w.borrow().token.clone()))
}

/// When the window opened and last saw upload progress (seconds since boot); `None` while it
/// is closed.
pub(crate) fn window_times() -> Option<(u32, u32)> {
    WEB.lock(|w| {
        let w = w.borrow();
        (!w.token.is_empty()).then_some((w.opened_s, w.last_s))
    })
}

/// Records upload progress (the idle limit starts over).
pub(crate) fn window_touch() {
    let now = now_s();
    WEB.lock(|w| w.borrow_mut().last_s = now);
}

/// Seconds left before the window closes at its overall limit (the idle limit may close it
/// sooner); `None` while it is closed.
pub fn web_window_left_s() -> Option<u32> {
    let (opened, _) = window_times()?;
    Some(crate::net::ota_http::OTA_LIMIT_S.saturating_sub(now_s().saturating_sub(opened)))
}

/// The page's address with the window's code, `http://<ip>/u#K7QM-2XPA`, while the window is
/// open and its network is up (the station has an address, or the hotspot runs). A secret:
/// show it on the device only.
pub fn web_url() -> Option<Zeroizing<WebUrl>> {
    let [a, b, c, d] = window_ip()?;
    let token = token();
    let symbols: Zeroizing<code::Code> = Zeroizing::new(token.as_bytes().try_into().ok()?);
    let shown = Zeroizing::new(code::shown(&symbols));
    let mut url = Zeroizing::new(WebUrl::new());
    core::fmt::Write::write_fmt(
        &mut *url,
        format_args!("http://{a}.{b}.{c}.{d}/u#{}", shown.as_str()),
    )
    .ok()?;
    Some(url)
}

/// The address the window serves on: the station's while it is up, the hotspot's while it
/// runs; `None` while the window is closed or its network is not up.
pub(crate) fn window_ip() -> Option<[u8; 4]> {
    match window_net()? {
        WindowNet::Station => wifi::station_ip(),
        WindowNet::Hotspot(_) => hotspot_ip(),
    }
}

/// The hotspot's address while it runs.
fn hotspot_ip() -> Option<[u8; 4]> {
    #[cfg(feature = "handheld-hotspot")]
    return wifi::hotspot_up().then_some(crate::net::softap::AP_ADDR);
    #[cfg(not(feature = "handheld-hotspot"))]
    None
}

// --- The hotspot --------------------------------------------------------------------------------

/// Who asks for the hotspot: the UI (with its capability) or the CLI.
#[cfg(feature = "handheld-hotspot")]
#[derive(Clone, Copy, Debug)]
pub enum Opener<'a> {
    /// The on-device UI.
    Ui(&'a UiCap),
    /// The CLI's `start ota` / `stop ota`.
    Cli,
}

/// What [`hotspot`] did.
#[cfg(feature = "handheld-hotspot")]
pub enum HotspotStart {
    /// A hotspot window opened with this WPA2 key (wiped when dropped).
    Started {
        /// The key, for the CLI's reply or the screen; never logged.
        key: Zeroizing<[u8; crate::net::softap::KEY_LEN]>,
    },
    /// The hotspot is on already (the CLI's own, or any for the UI): nothing changed.
    Already,
    /// Something else runs: nothing changed.
    Busy,
    /// No update can be taken now (see [`possible_now`]): nothing changed.
    Refused(Reason),
    /// The key-grade random source refused: no key, so no hotspot.
    NoEntropy,
    /// The hotspot window closed.
    Stopped,
    /// Nothing that this opener may close is open.
    NotActive,
}

#[cfg(feature = "handheld-hotspot")]
impl core::fmt::Debug for HotspotStart {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            // Never the key.
            Self::Started { .. } => f.write_str("Started"),
            Self::Already => f.write_str("Already"),
            Self::Busy => f.write_str("Busy"),
            Self::Refused(r) => write!(f, "Refused({r:?})"),
            Self::NoEntropy => f.write_str("NoEntropy"),
            Self::Stopped => f.write_str("Stopped"),
            Self::NotActive => f.write_str("NotActive"),
        }
    }
}

/// The update flow as the hotspot's rules see it.
#[cfg(feature = "handheld-hotspot")]
fn flow_now() -> crate::pure::handheld_ota::hotspot::Flow {
    let state = snapshot().1;
    crate::pure::handheld_ota::hotspot::Flow {
        window: window_net(),
        idle: matches!(state, State::Idle),
        session: matches!(state, State::Receiving { .. } | State::Verifying),
    }
}

/// Turns the hotspot window on or off for `opener`, under the rules of
/// [`crate::pure::handheld_ota::hotspot`]: the UI may switch networks and take over; the CLI
/// opens only when nothing else runs and closes only its own hotspot while no upload runs.
/// Opening makes a fresh WPA2 key from the key-grade random source (none, no hotspot) and a
/// fresh code, and needs an update to be possible now. Call from the main thread.
#[cfg(feature = "handheld-hotspot")]
pub fn hotspot(opener: Opener<'_>, on: bool) -> HotspotStart {
    use crate::pure::handheld_ota::hotspot::{
        CliStart, CliStop, OpenedBy, UiHotspot, cli_start, cli_stop, ui_hotspot,
    };
    let flow = flow_now();
    match (opener, on) {
        (Opener::Cli, true) => match cli_start(&flow) {
            CliStart::Open => open_hotspot(OpenedBy::Cli),
            CliStart::Already => HotspotStart::Already,
            CliStart::Busy => HotspotStart::Busy,
        },
        (Opener::Cli, false) => match cli_stop(&flow) {
            CliStop::Close => {
                close_window(CloseWhy::Cli);
                HotspotStart::Stopped
            }
            CliStop::NotActive => HotspotStart::NotActive,
        },
        (Opener::Ui(_), on) => match ui_hotspot(on, &flow) {
            UiHotspot::Open => open_hotspot(OpenedBy::Ui),
            UiHotspot::Close => {
                close_window(CloseWhy::User);
                HotspotStart::Stopped
            }
            UiHotspot::TakeOver => take_over_hotspot(),
            UiHotspot::Unchanged if on => HotspotStart::Already,
            UiHotspot::Unchanged => HotspotStart::NotActive,
            UiHotspot::Busy => HotspotStart::Busy,
        },
    }
}

/// Opens a hotspot window for `by`: checks an update is possible, makes the key, sets it, then
/// opens the window (which asks for the hotspot).
#[cfg(feature = "handheld-hotspot")]
fn open_hotspot(by: crate::pure::handheld_ota::hotspot::OpenedBy) -> HotspotStart {
    if let Err(r) = possible() {
        info!("ota: hotspot refused: {r:?}");
        return HotspotStart::Refused(r);
    }
    let Some(key) = new_hotspot_key() else {
        log::error!("ota: no hotspot key (entropy source refused)");
        return HotspotStart::NoEntropy;
    };
    wifi::set_hotspot_key(Some(&key));
    open_window(WindowNet::Hotspot(by));
    HotspotStart::Started { key }
}

/// The UI takes over the CLI's hotspot window: a new key and a new code
/// ([`Takeover::PLAN`](crate::pure::handheld_ota::hotspot::Takeover::PLAN)), so the key the
/// `start ota` reply carried is dead. Stations on the old key are dropped. No upload is
/// cancelled by name here: the controller's web-window epoch changes when the window reopens, so
/// an upload running from the old window stops at its next write. If the
/// random source refuses, the hotspot closes rather than keep the old key.
#[cfg(feature = "handheld-hotspot")]
fn take_over_hotspot() -> HotspotStart {
    use crate::pure::handheld_ota::hotspot::Takeover;
    let plan = Takeover::PLAN;
    let Some(key) = new_hotspot_key() else {
        log::error!("ota: no hotspot key for the takeover (entropy source refused); closing");
        close_window(CloseWhy::User);
        return HotspotStart::NoEntropy;
    };
    // The token and window state change first, so the old code is dead before the access point
    // restarts with the new key.
    open_window(WindowNet::Hotspot(plan.owner));
    wifi::set_hotspot_key(Some(&key));
    HotspotStart::Started { key }
}

/// A fresh WPA2 key from 12 bytes of the key-grade random source, which are wiped; `None` if
/// the source refuses.
#[cfg(feature = "handheld-hotspot")]
fn new_hotspot_key() -> Option<Zeroizing<[u8; crate::net::softap::KEY_LEN]>> {
    use meshcore::rng::Rng as _;
    let mut rng = crate::RNG.confirm().ok()?;
    let mut bytes = Zeroizing::new([0u8; 12]);
    rng.fill_bytes(&mut *bytes);
    Some(crate::net::softap::hotspot_key(&bytes))
}

// --- The settings ------------------------------------------------------------------------------

/// Longest WiFi name, bytes.
pub const SSID_MAX: usize = 32;
/// Longest WiFi password: what the prefs keep (63 bytes; the 64th is the terminator).
pub const PWD_MAX: usize = crate::pure::handheld_ota::ui_view::PREFS_PWD_MAX;

/// The update settings as the UI shows them (the password never: only whether one is saved).
/// `Debug` hides the URL (it may carry a token) and the name.
#[derive(Clone, PartialEq, Eq)]
pub struct SettingsView {
    /// The WiFi name.
    pub ssid: HString<SSID_MAX>,
    /// A WiFi password is saved.
    pub password_saved: bool,
    /// The update URL (empty: none).
    pub url: HString<URL_MAX>,
    /// The expected image SHA-256 for updates from the URL.
    pub sha: Option<[u8; 32]>,
}

// The URL may carry a token and the WiFi name is private: no copy outlives its use.
impl Drop for SettingsView {
    fn drop(&mut self) {
        // heapless's `zeroize` clears the whole buffer, not only the bytes in use.
        self.url.zeroize();
        self.ssid.zeroize();
    }
}

impl core::fmt::Debug for SettingsView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SettingsView")
            .field("ssid_len", &self.ssid.len())
            .field("password_saved", &self.password_saved)
            .field("url_len", &self.url.len())
            .field("sha", &self.sha.is_some())
            .finish()
    }
}

/// New WiFi settings waiting for the prefs (`wifi.ssid`, `wifi.pwd`). `Debug` hides the
/// password; it is wiped when dropped.
pub struct WifiForPrefs {
    /// The WiFi name.
    pub ssid: HString<SSID_MAX>,
    /// The new password (empty: an open network), `None` to keep the stored one.
    pub pwd: Option<Zeroizing<HString<PWD_MAX>>>,
}

impl core::fmt::Debug for WifiForPrefs {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("WifiForPrefs")
            .field("ssid_len", &self.ssid.len())
            .field("pwd_len", &self.pwd.as_ref().map(|p| p.len()))
            .finish()
    }
}

/// Why a setting was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsError {
    /// The WiFi name is empty or longer than [`SSID_MAX`], or the password is not empty and
    /// not 8 to [`PWD_MAX`] bytes.
    Wifi,
    /// The URL does not parse.
    Url,
    /// The URL is too long to be saved with an expected SHA-256.
    TooLong,
}

struct Settings {
    view: SettingsView,
    /// `/handheld_ota` should be written.
    dirty: bool,
    /// It was handed to the mesh loop and not reported yet.
    in_flight: bool,
    wifi: Option<WifiForPrefs>,
}

static SETTINGS: Mutex<CriticalSectionRawMutex, RefCell<Settings>> =
    Mutex::new(RefCell::new(Settings {
        view: SettingsView {
            ssid: HString::new(),
            password_saved: false,
            url: HString::new(),
            sha: None,
        },
        dirty: false,
        in_flight: false,
        wifi: None,
    }));

/// Records the WiFi name and whether a password is stored (the prefs' NUL-padded fields), at
/// boot. The password itself is not kept here.
pub fn note_wifi_prefs(ssid: &[u8], pwd: &[u8]) {
    let ssid = crate::net::wifi::field(ssid);
    let saved = !crate::net::wifi::field(pwd).is_empty();
    let mut s = HString::<SSID_MAX>::new();
    if let Ok(t) = core::str::from_utf8(ssid) {
        let _ = s.push_str(t);
    }
    SETTINGS.lock(|st| {
        let mut st = st.borrow_mut();
        st.view.ssid = s;
        st.view.password_saved = saved;
    });
}

/// Reads `/handheld_ota` at boot (a missing or damaged file is no URL and no hash).
pub async fn load_settings<S: Storage>(s: &mut S) {
    let mut buf = [0u8; FILE_MAX + 1];
    let mut got = 0;
    let r = loop {
        match s.read(config_file::PATH, got as u32, &mut buf[got..]).await {
            Ok(0) => break Ok(()),
            Ok(n) => {
                got += n;
                if got == buf.len() {
                    break Ok(());
                }
            }
            Err(e) => break Err(e),
        }
    };
    match r {
        Ok(()) => match config_file::decode(&buf[..got]) {
            Ok(set) => {
                let mut url = HString::<URL_MAX>::new();
                let _ = url.push_str(set.url.unwrap_or(""));
                let sha = set.sha;
                SETTINGS.lock(|st| {
                    let mut st = st.borrow_mut();
                    st.view.url = url;
                    st.view.sha = sha;
                });
                with(|m| m.set_expected(sha));
                info!(
                    "ota: update URL {}, expected hash {}",
                    if set.url.is_some() { "set" } else { "unset" },
                    if sha.is_some() { "saved" } else { "unset" }
                );
            }
            Err(e) => warn!("ota: {} refused ({e:?}); no update URL", config_file::PATH),
        },
        Err(StoreError::NotFound) => {}
        Err(e) => warn!("ota: {} unreadable: {e}", config_file::PATH),
    }
    buf.zeroize();
}

/// The settings now.
pub fn settings() -> SettingsView {
    SETTINGS.lock(|st| st.borrow().view.clone())
}

/// Sets the WiFi name and, when `pwd` is `Some`, the password (`Some("")`: an open network;
/// `None` keeps the stored one). The station uses them the next time it starts; they also
/// wait for the prefs ([`take_wifi_for_prefs`]). The name must be 1 to [`SSID_MAX`] bytes, a
/// new password empty or 8 to [`PWD_MAX`] bytes.
///
/// # Errors
///
/// [`SettingsError::Wifi`].
pub fn set_wifi(_cap: &UiCap, ssid: &str, pwd: Option<&str>) -> Result<(), SettingsError> {
    // A kept password was checked when it was stored.
    let pwd_len = pwd.map_or(8, str::len);
    if !creds_usable(ssid.len(), pwd_len) || pwd_len > PWD_MAX || ssid.contains('\0') {
        return Err(SettingsError::Wifi);
    }
    if pwd.is_some_and(|p| p.contains('\0')) {
        return Err(SettingsError::Wifi);
    }
    let mut s = HString::<SSID_MAX>::new();
    s.push_str(ssid).map_err(|_| SettingsError::Wifi)?;
    let new_pwd = match pwd {
        Some(pwd) => {
            let mut p = Zeroizing::new(HString::<PWD_MAX>::new());
            p.push_str(pwd).map_err(|_| SettingsError::Wifi)?;
            wifi::set_creds(ssid.as_bytes(), pwd.as_bytes());
            Some(p)
        }
        None => {
            wifi::set_ssid(ssid.as_bytes());
            None
        }
    };
    SETTINGS.lock(|st| {
        let mut st = st.borrow_mut();
        st.view.ssid.clone_from(&s);
        if let Some(p) = &new_pwd {
            st.view.password_saved = !p.is_empty();
        }
        // A newer change replaces one not yet in the prefs, keeping its password if this one
        // keeps the stored password.
        let older = st.wifi.take().and_then(|w| w.pwd);
        st.wifi = Some(WifiForPrefs {
            ssid: s,
            pwd: new_pwd.or(older),
        });
    });
    info!("ota: WiFi settings changed ({}-byte name)", ssid.len());
    Ok(())
}

/// The WiFi settings changed with [`set_wifi`] and not yet written to the prefs, taken once.
pub fn take_wifi_for_prefs() -> Option<WifiForPrefs> {
    SETTINGS.lock(|st| st.borrow_mut().wifi.take())
}

/// Sets the update URL (`""`: none) and the expected image SHA-256 for updates from it
/// (`None`: only signed images are taken from the URL). Saved in `/handheld_ota` by the mesh
/// loop.
///
/// # Errors
///
/// [`SettingsError::Url`], [`SettingsError::TooLong`].
pub fn set_update_url(_cap: &UiCap, url: &str, sha: Option<[u8; 32]>) -> Result<(), SettingsError> {
    if !url.is_empty() {
        parse_url(url).map_err(|_| SettingsError::Url)?;
    }
    let mut check = heapless::Vec::<u8, FILE_MAX>::new();
    config_file::encode(url, sha.as_ref(), &mut check).map_err(|e| match e {
        config_file::FileError::TooLarge => SettingsError::TooLong,
        _ => SettingsError::Url,
    })?;
    check.zeroize();
    let mut u = HString::<URL_MAX>::new();
    u.push_str(url).map_err(|_| SettingsError::TooLong)?;
    SETTINGS.lock(|st| {
        let mut st = st.borrow_mut();
        st.view.url.zeroize();
        st.view.url = u;
        st.view.sha = sha;
        st.dirty = true;
    });
    with(|m| m.set_expected(sha));
    info!("ota: update URL changed");
    Ok(())
}

/// The mesh loop takes `/handheld_ota` when it should be written (see
/// `MeshHooks::take_platform_file`).
pub fn take_settings_file(buf: &mut [u8; em_app::mesh_task::PLATFORM_FILE_MAX]) -> Option<usize> {
    SETTINGS.lock(|st| {
        let mut st = st.borrow_mut();
        if !st.dirty || st.in_flight {
            return None;
        }
        let mut file = heapless::Vec::<u8, FILE_MAX>::new();
        let sha = st.view.sha;
        let r = config_file::encode(&st.view.url, sha.as_ref(), &mut file);
        st.dirty = false;
        match r {
            Ok(()) => {
                let n = file.len();
                buf.get_mut(..n)?.copy_from_slice(&file);
                file.zeroize();
                st.in_flight = true;
                Some(n)
            }
            Err(e) => {
                warn!("ota: settings not saved: {e:?}");
                None
            }
        }
    })
}

/// The mesh loop's write result: a failed write is tried again.
pub fn settings_file_written(ok: bool) {
    SETTINGS.lock(|st| {
        let mut st = st.borrow_mut();
        st.in_flight = false;
        if !ok {
            st.dirty = true;
        }
    });
    if !ok {
        warn!("ota: {} not written; will retry", config_file::PATH);
    }
}
