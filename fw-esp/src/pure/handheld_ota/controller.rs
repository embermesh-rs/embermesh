//! The handheld's update state machine: one update at a time, from any source (the web page,
//! the stored URL, Bluetooth), and the rules for installing what was received.
//!
//! The firmware's controller (`handheld::ota`) owns one [`Machine`] behind a lock and does the
//! flash work; this module decides. A verified image is only *staged*: nothing selects it for
//! boot until the user decides on the device ([`Machine::decide`]):
//!
//! - an image signed with this build's key, carrying that key and the release flavour, with a
//!   newer version than the running one: [`Decision::RestartNow`], [`Decision::Later`] or
//!   [`Decision::Discard`] ([`Confirm::Normal`]);
//! - anything else (unsigned, another key, a dev build, a key block that would drop or change
//!   the key, the same or an older version, a version that does not parse): only
//!   [`Decision::InstallRestart`] or [`Decision::InstallLater`] with the first four hex digits
//!   of the image's SHA-256, or [`Decision::Discard`] ([`Confirm::Typed`]). Undecided after
//!   [`DECIDE_MS`], the image is discarded ([`Machine::tick`]).
//!
//! No choice but [`Decision::Discard`] is taken in the first [`KEY_GUARD_MS`] after the image
//! waits for a decision, so a key pressed for something else cannot install it. Every decision
//! names the SHA-256 of the image it was made for, and is refused when another image waits.
//!
//! Bluetooth updates pass the gate [`Machine::ble_refusal`] first, with facts the caller reads
//! fresh at every start ([`BleFacts`]; none at all is a refusal): the PIN the stack runs with and
//! the saved one are not the default, the peer's bond is stored and was made under a PIN of the
//! user's own (OTA-trusted), and Bluetooth uploads are not locked. They lock after
//! [`MAX_FAILURES`] failed or aborted Bluetooth sessions (the count never goes down on a
//! success) and after any discard, until the user unlocks them on the device
//! ([`Machine::ble_unlock`]). The lock survives a software reset ([`BleGate::to_word`], kept in
//! a retained word by the firmware).
//!
//! The web page's uploads are refused while its window is closed, after [`MAX_FAILURES`] failed
//! or aborted sessions in one window, and after any discard until the window is opened again.
//! An update from the URL installs unsigned or foreign images only when the saved expected
//! SHA-256 matches the package's. A fetch from the URL ([`Machine::url_start`]) shows as
//! [`State::Checking`] until its header is read: a check ends in [`State::Checked`]
//! ([`Machine::url_checked`]), a download goes on into a session ([`Machine::begin`] with
//! [`Source::Url`], taken only while that fetch runs, so a cancelled fetch cannot start one),
//! and a failure before the session ends in [`State::Failed`] ([`Machine::url_failed`]), with
//! the server's status when that was the cause ([`Machine::http_status`]).

use core::cmp::Ordering;

use heapless::String;

use super::json::{Reason, SourceKind, State as JsonState};
use super::trust::Trust;

/// Longest version text kept (the package header's text field).
pub const VERSION_MAX: usize = 16;
/// Time to decide on an image that needs the typed confirmation, ms.
pub const DECIDE_MS: u64 = 120_000;
/// Time after the decision prompt appears during which only a discard is taken, ms.
pub const KEY_GUARD_MS: u64 = 1_500;
/// Failed or aborted web uploads per web window (and Bluetooth sessions until the user unlocks
/// them) before uploads are refused.
pub const MAX_FAILURES: u8 = 3;

/// Where an update comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The web page, from this client address.
    Web {
        /// The client's IPv4 address (shown on the decision prompt).
        client: [u8; 4],
    },
    /// The stored update URL, in the fetch [`Machine::url_start`] numbered.
    Url {
        /// The fetch's id.
        fetch: u32,
    },
    /// Bluetooth, from the bonded peer whose identity address ends in these two bytes (the last
    /// two octets as shown, `[4F, 2A]` for `..:4F:2A`). For display only: never an identity.
    Ble {
        /// The address's last two octets, most significant first.
        peer: [u8; 2],
    },
}

impl Source {
    /// The JSON name.
    pub const fn kind(self) -> SourceKind {
        match self {
            Self::Web { .. } => SourceKind::Web,
            Self::Url { .. } => SourceKind::Url,
            Self::Ble { .. } => SourceKind::Ble,
        }
    }
}

/// What the Bluetooth gate needs to know about a start, read fresh by the caller at the start
/// (never cached).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BleFacts {
    /// The passkey the Bluetooth stack runs with in this boot is the default (or the stack never
    /// started).
    pub live_pin_default: bool,
    /// The passkey saved in the prefs is the default (as the stack would read it).
    pub saved_pin_default: bool,
    /// The bond store holds the peer's identity.
    pub stored: bool,
    /// The peer's bond is OTA-trusted (made under a PIN that was not the default).
    pub trusted: bool,
}

impl BleFacts {
    /// Why the peer itself may not use the update service now, in this order: the PIN the
    /// stack runs with is the default ([`Reason::PinRestart`] when a new one is saved, else
    /// [`Reason::PinDefault`]), the saved PIN is the default, no stored bond
    /// ([`Reason::NotBonded`]), a bond that is not OTA-trusted ([`Reason::NotTrusted`]). The
    /// gate of a start adds the lock ([`Machine::ble_refusal`]); a CHECK needs only this.
    pub const fn peer_refusal(self) -> Option<Reason> {
        if self.live_pin_default {
            return Some(if self.saved_pin_default {
                Reason::PinDefault
            } else {
                Reason::PinRestart
            });
        }
        if self.saved_pin_default {
            return Some(Reason::PinDefault);
        }
        if !self.stored {
            return Some(Reason::NotBonded);
        }
        if !self.trusted {
            return Some(Reason::NotTrusted);
        }
        None
    }
}

/// The Bluetooth upload lock: failed or aborted Bluetooth sessions, and whether any discard
/// locked uploads. Only the user clears it ([`Machine::ble_unlock`]); a power-on also does, as
/// the retained word it is kept in reads as clean then.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BleGate {
    /// Failed or aborted Bluetooth sessions (counted up to [`MAX_FAILURES`] in the word).
    pub failures: u8,
    /// A discard locked Bluetooth uploads.
    pub locked: bool,
}

/// High half of the retained gate word.
pub const BLE_GATE_MAGIC: u32 = 0x8E10_0000;

impl BleGate {
    /// Whether Bluetooth uploads are refused.
    pub const fn is_locked(self) -> bool {
        self.locked || self.failures >= MAX_FAILURES
    }

    /// The retained word: [`BLE_GATE_MAGIC`], the check byte (the complement of the gate
    /// byte), then the gate byte `failures.min(3) | locked << 7`.
    pub const fn to_word(self) -> u32 {
        let f = if self.failures < MAX_FAILURES {
            self.failures
        } else {
            MAX_FAILURES
        };
        let b = f | ((self.locked as u8) << 7);
        BLE_GATE_MAGIC | ((!b as u32) << 8) | b as u32
    }

    /// The gate a retained word holds. A word that does not decode (power-on zero, noise, a
    /// count out of range) is a clean gate.
    pub const fn from_word(word: u32) -> Self {
        let b = (word & 0xFF) as u8;
        let check = ((word >> 8) & 0xFF) as u8;
        let failures = b & 0x7F;
        if word & 0xFFFF_0000 != BLE_GATE_MAGIC || check != !b || failures > MAX_FAILURES {
            return Self {
                failures: 0,
                locked: false,
            };
        }
        Self {
            failures,
            locked: b & 0x80 != 0,
        }
    }
}

/// Keeps the retained copy of a machine's Bluetooth gate in step with it. Nothing is written
/// before the gate was restored from that copy at boot (so a call that runs first, such as
/// loading the settings, never overwrites a kept lock with a clean gate), and after that only
/// when a call changed the gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GateKeeper {
    restored: bool,
}

impl GateKeeper {
    /// Not restored yet: nothing is written.
    pub const fn new() -> Self {
        Self { restored: false }
    }

    /// Runs `f` on `m`; the word to write to the retained copy, when `f` changed the gate after
    /// the restore.
    pub fn run<S, R>(
        &self,
        m: &mut Machine<S>,
        f: impl FnOnce(&mut Machine<S>) -> R,
    ) -> (R, Option<u32>) {
        let before = m.ble_gate();
        let r = f(m);
        let after = m.ble_gate();
        (
            r,
            (self.restored && after != before).then(|| after.to_word()),
        )
    }

    /// Puts the gate kept in the retained `word` back into `m` (at boot); from now on changes
    /// are written. The gate restored.
    pub fn restore<S>(&mut self, m: &mut Machine<S>, word: u32) -> BleGate {
        let g = BleGate::from_word(word);
        m.restore_ble_gate(g);
        self.restored = true;
        g
    }
}

/// What a package header says, checked against this device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageInfo {
    /// The package's version text (untrusted: show it quoted).
    pub version: String<VERSION_MAX>,
    /// How far its signature can be trusted.
    pub trust: Trust,
    /// The image length, bytes.
    pub image_len: u32,
    /// The image's SHA-256 from the header (the flash read-back must match it).
    pub sha256: [u8; 32],
    /// How the version compares with the running one (`None`: not a version).
    pub newer: Option<Ordering>,
}

impl PackageInfo {
    /// The first four lower-case hex digits of [`PackageInfo::sha256`]: what the user types to
    /// confirm a custom image.
    pub fn hex4(&self) -> [u8; 4] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let [a, b, ..] = self.sha256;
        [
            HEX[usize::from(a >> 4)],
            HEX[usize::from(a & 0xf)],
            HEX[usize::from(b >> 4)],
            HEX[usize::from(b & 0xf)],
        ]
    }

    /// Whether `typed` is [`PackageInfo::hex4`], upper or lower case.
    pub fn hex4_matches(&self, typed: &[u8; 4]) -> bool {
        typed.eq_ignore_ascii_case(&self.hex4())
    }
}

/// The key block found in the image read back from the flash (never from the header).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyFacts {
    /// The image carries exactly one key block: it will itself check updates.
    pub has_key: bool,
    /// That key is this build's OTA key.
    pub same_key: bool,
    /// The block's flavour is the release flavour (not a bench image).
    pub release_flavour: bool,
}

/// The choices a staged image offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    /// A signed newer update: restart now, later, or discard.
    Normal,
    /// Anything else: type the hash's first four hex digits to install, or discard.
    Typed,
}

/// Which confirmation an image needs: [`Confirm::Normal`] only for an image signed with this
/// build's key, carrying that key and the release flavour, and newer than the running one.
pub fn confirm_for(info: &PackageInfo, keys: &KeyFacts) -> Confirm {
    let ours = info.trust == Trust::Signed && keys.has_key && keys.same_key && keys.release_flavour;
    if ours && info.newer == Some(Ordering::Greater) {
        Confirm::Normal
    } else {
        Confirm::Typed
    }
}

/// An update's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing running.
    Idle,
    /// The update URL is being read: a check, or the start of a download (no session yet).
    Checking,
    /// A package header from the update URL was checked (nothing written).
    Checked(PackageInfo),
    /// Receiving and writing an image.
    Receiving {
        /// Where it comes from.
        src: Source,
        /// Image bytes written.
        got: u32,
        /// The image length.
        total: u32,
        /// Times a download was resumed.
        resumes: u8,
        /// The download stalled and is reconnecting to resume.
        resuming: bool,
    },
    /// Reading the written image back and checking it.
    Verifying,
    /// Verified and staged, not installed: waiting for the user.
    AwaitDecision {
        /// The package.
        info: PackageInfo,
        /// The image's key block.
        keys: KeyFacts,
        /// Where it came from.
        source: Source,
        /// When it is discarded undecided (ms since boot); `None` for [`Confirm::Normal`].
        deadline: Option<u64>,
    },
    /// Installed (`otadata` selects it): it boots at the next restart.
    Activated {
        /// The package.
        info: PackageInfo,
    },
    /// Stopped.
    Failed(Reason),
}

impl State {
    /// The web page's state name.
    pub const fn json(&self) -> JsonState {
        match self {
            Self::Idle | Self::Checked(_) => JsonState::Idle,
            Self::Checking => JsonState::Checking,
            Self::Receiving { .. } => JsonState::Receiving,
            Self::Verifying => JsonState::Verifying,
            Self::AwaitDecision { .. } => JsonState::AwaitDecision,
            Self::Activated { .. } => JsonState::Activated,
            Self::Failed(_) => JsonState::Failed,
        }
    }

    /// Whole seconds left before an undecided image is discarded at `now` (ms), if it has a
    /// deadline.
    pub fn left_s(&self, now: u64) -> Option<u32> {
        match self {
            Self::AwaitDecision {
                deadline: Some(d), ..
            } => Some(u32::try_from(d.saturating_sub(now).div_ceil(1000)).unwrap_or(u32::MAX)),
            _ => None,
        }
    }
}

/// The user's answer to a staged image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Install and restart now ([`Confirm::Normal`]; also restarts into an installed image).
    RestartNow,
    /// Install; it boots at the next restart ([`Confirm::Normal`]).
    Later,
    /// Throw the staged image away, or (after [`Decision::Later`]) uninstall it.
    Discard,
    /// Install and restart now ([`Confirm::Typed`]), with the hash's first four hex digits.
    InstallRestart {
        /// What the user typed.
        hex4: [u8; 4],
    },
    /// Install; it boots at the next restart ([`Confirm::Typed`]).
    InstallLater {
        /// What the user typed.
        hex4: [u8; 4],
    },
}

/// Why a decision was not taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecideError {
    /// No image waits for a decision.
    NotWaiting,
    /// Within [`KEY_GUARD_MS`] of the prompt appearing.
    TooSoon,
    /// Not one of the choices this image offers.
    WrongChoice,
    /// The typed hex digits are not the hash's.
    WrongHex,
    /// The time to decide ran out: the image was discarded.
    Expired,
    /// The flash work failed (the state says what is left).
    Failed(Reason),
    /// The decision names another image than the one waiting.
    WrongImage,
}

/// What a decision did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decided {
    /// Installed: restart now.
    Restart,
    /// Installed: boots at the next restart.
    Installed,
    /// Discarded or uninstalled.
    Discarded,
}

/// The flash work behind a decision.
pub trait Slot {
    /// The staged, verified image (in the firmware it holds the slot busy).
    type Staged;
    /// Selects the staged image for the next boot.
    ///
    /// # Errors
    ///
    /// The reason; the running image stays selected.
    fn activate(&mut self, staged: Self::Staged) -> Result<(), Reason>;
    /// Makes the staged image unbootable (erases its first sector) and keeps the running image
    /// selected.
    fn discard(&mut self, staged: Self::Staged);
    /// Selects the running image again after an activation (marked valid).
    ///
    /// # Errors
    ///
    /// The reason; the installed image stays selected.
    fn unstage(&mut self) -> Result<(), Reason>;
}

/// The web page's upload window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Window {
    open: bool,
    failures: u8,
    locked: bool,
}

/// The update in progress: what it is and where it comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Current {
    id: u32,
    info: PackageInfo,
    src: Source,
    cancel: bool,
    /// The web window's epoch when the session began (only read for web sessions).
    epoch: u32,
}

/// The update state machine; `V` is the staged image.
#[derive(Debug)]
pub struct Machine<V> {
    state: State,
    rev: u32,
    current: Option<Current>,
    staged: Option<V>,
    next_id: u32,
    await_since: u64,
    web: Window,
    /// Counts web window openings and closings: a web session of an earlier window is dead.
    web_epoch: u32,
    expected: Option<[u8; 32]>,
    /// The Bluetooth upload lock.
    ble: BleGate,
    /// The id and source of the last session begun (kept after it ends: whose image is staged
    /// or whose failure is shown).
    last: Option<(u32, Source)>,
    /// The server's status of the last failure, when that was its cause.
    http_status: Option<u16>,
    /// The URL fetch running (a check, or a download in its session); `None` once it ended or
    /// was cancelled, so a fetch that runs on cannot act as a later one.
    fetch: Option<u32>,
    next_fetch: u32,
    /// A hop of the URL fetch running or last run was plain `http` (neither encrypted nor
    /// verified; `https` hops are encrypted but not verified either).
    url_plain: bool,
    /// The URL fetch running or last run followed a redirect.
    url_redirected: bool,
    /// An activation was tried in this run: the flash side writes no slot again before a restart.
    activated: bool,
}

impl<V> Default for Machine<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> Machine<V> {
    /// Idle, the web window closed.
    pub const fn new() -> Self {
        Self {
            state: State::Idle,
            rev: 0,
            current: None,
            staged: None,
            next_id: 1,
            await_since: 0,
            web: Window {
                open: false,
                failures: 0,
                locked: false,
            },
            web_epoch: 0,
            expected: None,
            ble: BleGate {
                failures: 0,
                locked: false,
            },
            last: None,
            http_status: None,
            fetch: None,
            next_fetch: 1,
            activated: false,
            url_plain: false,
            url_redirected: false,
        }
    }

    fn set(&mut self, s: State) {
        // The fetch runs on only while checking, or in the session it started.
        let keep = match &s {
            State::Checking => true,
            State::Receiving {
                src: Source::Url { fetch },
                ..
            } => self.fetch == Some(*fetch),
            _ => false,
        };
        if !keep {
            self.fetch = None;
        }
        self.state = s;
        self.http_status = None;
        self.bump();
    }

    fn bump(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }

    /// The state with a revision that changes with every change of it.
    pub fn snapshot(&self) -> (u32, State) {
        (self.rev, self.state.clone())
    }

    /// The state.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The revision.
    pub fn rev(&self) -> u32 {
        self.rev
    }

    /// Where the running or waiting update comes from.
    pub fn source(&self) -> Option<Source> {
        match &self.state {
            State::AwaitDecision { source, .. } => Some(*source),
            State::Receiving { src, .. } => Some(*src),
            _ => self.current.as_ref().map(|c| c.src),
        }
    }

    /// The image length of the running or waiting update (0: none).
    pub fn total(&self) -> u32 {
        match &self.state {
            State::Receiving { total, .. } => *total,
            State::AwaitDecision { info, .. } | State::Activated { info } => info.image_len,
            _ => self.current.as_ref().map_or(0, |c| c.info.image_len),
        }
    }

    /// The id and source of the last session begun, also after it ended (the session the state
    /// shown belongs to, unless a URL check came since).
    pub fn last_session(&self) -> Option<(u32, Source)> {
        self.last
    }

    /// Whether a session runs or an image is staged or installed.
    pub fn busy(&self) -> bool {
        self.staged.is_some()
            || matches!(
                self.state,
                State::Receiving { .. }
                    | State::Verifying
                    | State::AwaitDecision { .. }
                    | State::Activated { .. }
            )
    }

    /// Whether no update can start before a restart, although none waits: an installed one was
    /// taken back, or its activation failed.
    pub fn restart_first(&self) -> bool {
        self.activated && !self.busy()
    }

    /// Starts a fetch from the update URL (a check or a download): [`State::Checking`]. Returns
    /// the fetch's id, which every later call about it names (an id is never valid again once
    /// its fetch ended or was cancelled), and the header an earlier check found, if the state
    /// held one (a download must find the same image).
    ///
    /// # Errors
    ///
    /// [`Reason::Busy`] while a fetch or a session runs, or an image is staged or installed;
    /// [`Reason::RestartFirst`] (see [`Machine::restart_first`]).
    pub fn url_start(&mut self) -> Result<(u32, Option<PackageInfo>), Reason> {
        if self.busy() || self.state == State::Checking {
            return Err(Reason::Busy);
        }
        if self.restart_first() {
            return Err(Reason::RestartFirst);
        }
        let before = match &self.state {
            State::Checked(info) => Some(info.clone()),
            _ => None,
        };
        let id = self.next_fetch;
        self.next_fetch = self.next_fetch.wrapping_add(1).max(1);
        self.url_plain = false;
        self.url_redirected = false;
        self.fetch = Some(id);
        self.set(State::Checking);
        Ok((id, before))
    }

    /// Whether fetch `id` is still wanted: not cancelled or ended, and still checking or in the
    /// session it started.
    pub fn url_running(&self, id: u32) -> bool {
        self.fetch == Some(id)
            && match &self.state {
                State::Checking => true,
                State::Receiving {
                    src: Source::Url { fetch },
                    ..
                } => *fetch == id,
                _ => false,
            }
    }

    /// Whether fetch `id` is still checking (no session yet).
    fn url_checking(&self, id: u32) -> bool {
        self.fetch == Some(id) && self.state == State::Checking
    }

    /// Records the header URL check `id` read: [`State::Checked`], or [`State::Failed`] with
    /// [`Reason::Signature`] for an image the URL would not install (unsigned or another key
    /// with no saved SHA-256, or another one than the saved one).
    ///
    /// # Errors
    ///
    /// [`Reason::Cancelled`] when that fetch no longer runs; [`Reason::Signature`].
    pub fn url_checked(&mut self, id: u32, info: PackageInfo) -> Result<(), Reason> {
        if !self.url_checking(id) {
            return Err(Reason::Cancelled);
        }
        if !self.url_takes(&info) {
            self.set(State::Failed(Reason::Signature));
            return Err(Reason::Signature);
        }
        self.set(State::Checked(info));
        Ok(())
    }

    /// Ends URL fetch `id`, failed before its session started, with the server's status when
    /// that was the cause. Nothing happens when that fetch no longer runs.
    pub fn url_failed(&mut self, id: u32, reason: Reason, http_status: Option<u16>) {
        if self.url_checking(id) {
            self.set(State::Failed(reason));
            self.http_status = http_status;
        }
    }

    /// The server's status of the failure shown, when that was its cause.
    pub fn http_status(&self) -> Option<u16> {
        match self.state {
            State::Failed(_) => self.http_status,
            _ => None,
        }
    }

    /// Records a connection of URL fetch `id`: over TLS or plain `http`, and whether a
    /// redirect led there. Nothing happens when that fetch no longer runs.
    pub fn url_hop(&mut self, id: u32, tls: bool, redirected: bool) {
        if !self.url_running(id) {
            return;
        }
        let (plain, redir) = (self.url_plain || !tls, self.url_redirected || redirected);
        if (plain, redir) != (self.url_plain, self.url_redirected) {
            self.url_plain = plain;
            self.url_redirected = redir;
            self.bump();
        }
    }

    /// Whether a hop of the last URL fetch was plain `http`.
    pub fn url_plain(&self) -> bool {
        self.url_plain
    }

    /// Whether the last URL fetch followed a redirect.
    pub fn url_redirected(&self) -> bool {
        self.url_redirected
    }

    /// Whether the URL may install `info`: signed with this build's key, or the saved SHA-256.
    fn url_takes(&self, info: &PackageInfo) -> bool {
        info.trust == Trust::Signed || self.expected == Some(info.sha256)
    }

    /// The Bluetooth upload lock.
    pub fn ble_gate(&self) -> BleGate {
        self.ble
    }

    /// Puts back the lock kept across a software reset (at boot).
    pub fn restore_ble_gate(&mut self, g: BleGate) {
        if self.ble != g {
            self.ble = g;
            self.bump();
        }
    }

    /// Allows Bluetooth uploads again: the failure count and the discard lock start over. Only
    /// the user does this, on the device.
    pub fn ble_unlock(&mut self) {
        self.ble = BleGate::default();
        self.bump();
    }

    /// Why a Bluetooth start would be refused by its own gate now (before busy, the flash side
    /// and the header), in this order: no facts ([`Reason::Locked`], fail closed), the PIN the
    /// stack runs with is the default ([`Reason::PinRestart`] when a new one is saved, else
    /// [`Reason::PinDefault`]), the saved PIN is the default, no stored bond
    /// ([`Reason::NotBonded`]), a bond that is not OTA-trusted ([`Reason::NotTrusted`]), the
    /// lock ([`Reason::Locked`]). `None`: the gate passes.
    pub fn ble_refusal(&self, ble: Option<BleFacts>) -> Option<Reason> {
        let Some(f) = ble else {
            return Some(Reason::Locked);
        };
        if let Some(r) = f.peer_refusal() {
            return Some(r);
        }
        if self.ble.is_locked() {
            return Some(Reason::Locked);
        }
        None
    }

    /// Saves the expected SHA-256 for updates from the URL.
    pub fn set_expected(&mut self, sha: Option<[u8; 32]>) {
        self.expected = sha;
    }

    /// Whether the web window is open.
    pub fn web_open(&self) -> bool {
        self.web.open
    }

    /// Opens (or reopens) the web window: the failure count and the discard lock start over, and
    /// a web upload begun in an earlier window can no longer continue.
    pub fn open_web(&mut self) {
        self.web = Window {
            open: true,
            failures: 0,
            locked: false,
        };
        self.web_epoch = self.web_epoch.wrapping_add(1);
        self.bump();
    }

    /// Closes the web window; a web upload running stops at its next write.
    pub fn close_web(&mut self) {
        self.web.open = false;
        self.web_epoch = self.web_epoch.wrapping_add(1);
        self.bump();
    }

    /// Starts a session for `info` from `src`, if allowed; the session id on success.
    /// `possible` is the flash side's answer (the running image confirmed, no activation in
    /// this run, OTA not refused on this node). `ble` is what the Bluetooth gate needs, read at
    /// this start; it is only looked at for [`Source::Ble`], where `None` is a refusal.
    ///
    /// # Errors
    ///
    /// For Bluetooth first the gate's refusal ([`Machine::ble_refusal`]); then [`Reason::Busy`],
    /// [`Reason::Cancelled`] (the web window is closed), [`Reason::Locked`] (the web window's
    /// limits), [`Reason::RestartFirst`] (see [`Machine::restart_first`]), `possible`'s error, [`Reason::Signature`] (an unsigned or foreign image from the
    /// URL without a matching expected SHA-256).
    pub fn begin(
        &mut self,
        src: Source,
        info: PackageInfo,
        possible: Result<(), Reason>,
        ble: Option<BleFacts>,
    ) -> Result<u32, Reason> {
        if let Source::Ble { .. } = src
            && let Some(r) = self.ble_refusal(ble)
        {
            return Err(r);
        }
        let url = matches!(src, Source::Url { .. });
        if self.busy() || (self.state == State::Checking && !url) {
            return Err(Reason::Busy);
        }
        // A URL session belongs to the fetch that checks: none after a cancel, and none for a
        // fetch that a later one replaced.
        if let Source::Url { fetch } = src
            && !self.url_checking(fetch)
        {
            return Err(Reason::Cancelled);
        }
        if let Source::Web { .. } = src {
            if !self.web.open {
                return Err(Reason::Cancelled);
            }
            if self.web.locked || self.web.failures >= MAX_FAILURES {
                return Err(Reason::Locked);
            }
        }
        if self.restart_first() {
            return Err(Reason::RestartFirst);
        }
        possible?;
        if url && !self.url_takes(&info) {
            return Err(Reason::Signature);
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.set(State::Receiving {
            src,
            got: 0,
            total: info.image_len,
            resumes: 0,
            resuming: false,
        });
        self.current = Some(Current {
            id,
            info,
            src,
            cancel: false,
            epoch: self.web_epoch,
        });
        self.last = Some((id, src));
        Ok(id)
    }

    fn current(&self, id: u32) -> Option<&Current> {
        self.current.as_ref().filter(|c| c.id == id)
    }

    /// Whether session `id` may go on: it is the current one, not cancelled, and (from the web)
    /// the window is still the one it began in (open, and not closed or reopened since).
    pub fn may_continue(&self, id: u32) -> bool {
        self.current(id).is_some_and(|c| {
            !c.cancel
                && (!matches!(c.src, Source::Web { .. })
                    || (self.web.open && c.epoch == self.web_epoch))
        }) && matches!(self.state, State::Receiving { .. } | State::Verifying)
    }

    /// Records `got` image bytes written by session `id`.
    pub fn progress(&mut self, id: u32, got: u32) {
        if self.current(id).is_none() {
            return;
        }
        if let State::Receiving { got: g, .. } = &mut self.state
            && *g != got
        {
            *g = got;
            self.bump();
        }
    }

    /// Records a resumed download of session `id`.
    pub fn resumed(&mut self, id: u32) {
        if self.current(id).is_none() {
            return;
        }
        if let State::Receiving {
            resumes, resuming, ..
        } = &mut self.state
        {
            *resumes = resumes.saturating_add(1);
            *resuming = false;
            self.bump();
        }
    }

    /// Session `id`'s download stalled and reconnects to resume (`true`), or gave that up.
    pub fn set_resuming(&mut self, id: u32, on: bool) {
        if self.current(id).is_none() {
            return;
        }
        if let State::Receiving { resuming, .. } = &mut self.state
            && *resuming != on
        {
            *resuming = on;
            self.bump();
        }
    }

    /// Session `id` reads its image back.
    pub fn verifying(&mut self, id: u32) {
        if self.current(id).is_some() && matches!(self.state, State::Receiving { .. }) {
            self.set(State::Verifying);
        }
    }

    /// Session `id` failed or was aborted: counts against the web window, or the Bluetooth
    /// lock (never taken back by a later success).
    pub fn fail(&mut self, id: u32, reason: Reason) {
        let Some(c) = self.current(id) else {
            return;
        };
        let reason = if c.cancel { Reason::Cancelled } else { reason };
        match c.src {
            Source::Web { .. } => self.web.failures = self.web.failures.saturating_add(1),
            Source::Ble { .. } => self.ble.failures = self.ble.failures.saturating_add(1),
            Source::Url { .. } => {}
        }
        self.current = None;
        if matches!(self.state, State::Receiving { .. } | State::Verifying) {
            self.set(State::Failed(reason));
        }
    }

    /// Session `id` verified its image at `now` (ms): it waits for a decision. A session that
    /// was cancelled meanwhile has its image discarded instead.
    pub fn verified<S: Slot<Staged = V>>(
        &mut self,
        id: u32,
        staged: V,
        keys: KeyFacts,
        now: u64,
        slot: &mut S,
    ) {
        let ok = self.may_continue(id) && self.staged.is_none();
        if !ok {
            slot.discard(staged);
            self.fail(id, Reason::Cancelled);
            return;
        }
        let Some(c) = self.current.take() else {
            slot.discard(staged);
            return;
        };
        let deadline = match confirm_for(&c.info, &keys) {
            Confirm::Normal => None,
            Confirm::Typed => Some(now.saturating_add(DECIDE_MS)),
        };
        self.staged = Some(staged);
        self.await_since = now;
        self.set(State::AwaitDecision {
            info: c.info,
            keys,
            source: c.src,
            deadline,
        });
    }

    /// Asks a running session to stop, or clears a checked or failed state. A staged or
    /// installed image needs [`Machine::decide`].
    pub fn cancel(&mut self) -> bool {
        // The URL fetch running stops at its next step, and never acts again.
        self.fetch = None;
        match self.state {
            State::Receiving { .. } | State::Verifying => match self.current.as_mut() {
                Some(c) if !c.cancel => {
                    c.cancel = true;
                    self.bump();
                    true
                }
                _ => false,
            },
            State::Checking | State::Checked(_) | State::Failed(_) => {
                self.set(State::Idle);
                true
            }
            _ => false,
        }
    }

    /// Asks Bluetooth session `id` to stop: only the current session, from Bluetooth, while it
    /// receives or verifies (the caller checked that the asking link owns it). `true` if it
    /// was asked now.
    pub fn cancel_ble(&mut self, id: u32) -> bool {
        if !matches!(self.state, State::Receiving { .. } | State::Verifying) {
            return false;
        }
        match self.current.as_mut() {
            Some(c) if c.id == id && matches!(c.src, Source::Ble { .. }) && !c.cancel => {
                c.cancel = true;
                self.bump();
                true
            }
            _ => false,
        }
    }

    /// Discards a staged image: it cannot boot, web uploads wait for the window to reopen and
    /// Bluetooth uploads for the user to unlock them.
    fn discard_staged<S: Slot<Staged = V>>(&mut self, slot: &mut S, why: Reason) {
        if let Some(v) = self.staged.take() {
            slot.discard(v);
        }
        self.web.locked = true;
        self.ble.locked = true;
        self.set(State::Failed(why));
    }

    /// Discards an undecided image whose time ran out at `now` (ms); `true` if it did.
    pub fn tick<S: Slot<Staged = V>>(&mut self, now: u64, slot: &mut S) -> bool {
        match self.state {
            State::AwaitDecision {
                deadline: Some(d), ..
            } if now >= d => {
                self.discard_staged(slot, Reason::Timeout);
                true
            }
            _ => false,
        }
    }

    /// Takes the user's decision at `now` (ms) about the image whose SHA-256 is `sha256` (see
    /// the module docs).
    ///
    /// # Errors
    ///
    /// [`DecideError`]; the state is unchanged except after [`DecideError::Expired`] (discarded)
    /// and [`DecideError::Failed`].
    pub fn decide<S: Slot<Staged = V>>(
        &mut self,
        d: Decision,
        sha256: &[u8; 32],
        now: u64,
        slot: &mut S,
    ) -> Result<Decided, DecideError> {
        match &self.state {
            State::AwaitDecision { info, .. } | State::Activated { info }
                if info.sha256 != *sha256 =>
            {
                Err(DecideError::WrongImage)
            }
            State::AwaitDecision { .. } => self.decide_staged(d, now, slot),
            State::Activated { .. } => match d {
                Decision::RestartNow => Ok(Decided::Restart),
                Decision::Discard => match slot.unstage() {
                    Ok(()) => {
                        self.web.locked = true;
                        self.ble.locked = true;
                        self.set(State::Failed(Reason::Declined));
                        Ok(Decided::Discarded)
                    }
                    Err(r) => Err(DecideError::Failed(r)),
                },
                _ => Err(DecideError::WrongChoice),
            },
            _ => Err(DecideError::NotWaiting),
        }
    }

    fn decide_staged<S: Slot<Staged = V>>(
        &mut self,
        d: Decision,
        now: u64,
        slot: &mut S,
    ) -> Result<Decided, DecideError> {
        let State::AwaitDecision {
            info,
            keys,
            deadline,
            ..
        } = &self.state
        else {
            return Err(DecideError::NotWaiting);
        };
        if deadline.is_some_and(|t| now >= t) {
            self.discard_staged(slot, Reason::Timeout);
            return Err(DecideError::Expired);
        }
        if d == Decision::Discard {
            self.discard_staged(slot, Reason::Declined);
            return Ok(Decided::Discarded);
        }
        // A clock that went back counts as too soon.
        if now < self.await_since || now - self.await_since < KEY_GUARD_MS {
            return Err(DecideError::TooSoon);
        }
        let restart = match (confirm_for(info, keys), d) {
            (Confirm::Normal, Decision::RestartNow) => true,
            (Confirm::Normal, Decision::Later) => false,
            (
                Confirm::Typed,
                Decision::InstallRestart { hex4 } | Decision::InstallLater { hex4 },
            ) => {
                if !info.hex4_matches(&hex4) {
                    return Err(DecideError::WrongHex);
                }
                matches!(d, Decision::InstallRestart { .. })
            }
            _ => return Err(DecideError::WrongChoice),
        };
        let info = info.clone();
        let Some(v) = self.staged.take() else {
            self.set(State::Failed(Reason::Flash));
            return Err(DecideError::Failed(Reason::Flash));
        };
        self.activated = true;
        match slot.activate(v) {
            Ok(()) => {
                self.set(State::Activated { info });
                Ok(if restart {
                    Decided::Restart
                } else {
                    Decided::Installed
                })
            }
            Err(r) => {
                self.set(State::Failed(r));
                Err(DecideError::Failed(r))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// A staged image the fake slot can tell apart.
    #[derive(Debug, PartialEq, Eq)]
    struct Img(u32);

    #[derive(Default)]
    struct FakeSlot {
        activated: Vec<u32>,
        discarded: Vec<u32>,
        unstaged: u32,
        fail_activate: bool,
        fail_unstage: bool,
    }

    impl Slot for FakeSlot {
        type Staged = Img;
        fn activate(&mut self, s: Img) -> Result<(), Reason> {
            if self.fail_activate {
                return Err(Reason::Flash);
            }
            self.activated.push(s.0);
            Ok(())
        }
        fn discard(&mut self, s: Img) {
            self.discarded.push(s.0);
        }
        fn unstage(&mut self) -> Result<(), Reason> {
            if self.fail_unstage {
                return Err(Reason::Flash);
            }
            self.unstaged += 1;
            Ok(())
        }
    }

    const WEB: Source = Source::Web {
        client: [192, 168, 1, 7],
    };
    const BLE: Source = Source::Ble { peer: [0x4f, 0x2a] };
    /// Every Bluetooth fact the gate wants.
    const GOOD: BleFacts = BleFacts {
        live_pin_default: false,
        saved_pin_default: false,
        stored: true,
        trusted: true,
    };
    const OURS: KeyFacts = KeyFacts {
        has_key: true,
        same_key: true,
        release_flavour: true,
    };

    fn info(trust: Trust, newer: Option<Ordering>) -> PackageInfo {
        let mut sha = [0x11; 32];
        sha[0] = 0xab;
        sha[1] = 0xc4;
        PackageInfo {
            version: String::try_from("1.19.0.2").unwrap(),
            trust,
            image_len: 10_000,
            sha256: sha,
            newer,
        }
    }

    fn signed_newer() -> PackageInfo {
        info(Trust::Signed, Some(Ordering::Greater))
    }

    /// The hash of the image waiting or installed (zero when none).
    fn waiting_sha(m: &Machine<Img>) -> [u8; 32] {
        match m.state() {
            State::AwaitDecision { info, .. } | State::Activated { info } => info.sha256,
            _ => [0; 32],
        }
    }

    /// `m.decide` about the image that waits, as the UI sends it.
    fn decide(
        m: &mut Machine<Img>,
        d: Decision,
        now: u64,
        s: &mut FakeSlot,
    ) -> Result<Decided, DecideError> {
        let sha = waiting_sha(m);
        m.decide(d, &sha, now, s)
    }

    /// A machine with the web window open and an image of `info` with `keys` staged at `t`.
    fn staged(i: PackageInfo, keys: KeyFacts, t: u64) -> (Machine<Img>, FakeSlot) {
        let mut m = Machine::new();
        let mut s = FakeSlot::default();
        m.open_web();
        let id = m.begin(WEB, i, Ok(()), None).unwrap();
        m.progress(id, 10_000);
        m.verifying(id);
        m.verified(id, Img(id), keys, t, &mut s);
        assert!(matches!(m.state(), State::AwaitDecision { .. }));
        (m, s)
    }

    #[test]
    fn hex4_is_the_hash_prefix_in_either_case() {
        let i = signed_newer();
        assert_eq!(&i.hex4(), b"abc4");
        assert!(i.hex4_matches(b"abc4"));
        assert!(i.hex4_matches(b"ABC4"));
        assert!(i.hex4_matches(b"AbC4"));
        assert!(!i.hex4_matches(b"abc5"));
        assert!(!i.hex4_matches(b"c4ab"));
        assert!(!i.hex4_matches(b"abc\0"));
    }

    #[test]
    fn which_confirmation() {
        use Ordering::*;
        assert_eq!(confirm_for(&signed_newer(), &OURS), Confirm::Normal);
        // Downgrades and the same version.
        for o in [Some(Less), Some(Equal), None] {
            assert_eq!(confirm_for(&info(Trust::Signed, o), &OURS), Confirm::Typed);
        }
        // Unsigned and foreign, even when newer.
        for t in [Trust::Unsigned, Trust::ForeignKey] {
            assert_eq!(confirm_for(&info(t, Some(Greater)), &OURS), Confirm::Typed);
        }
        // A signed image whose key block drops the key, changes it or is a bench one.
        for k in [
            KeyFacts::default(),
            KeyFacts {
                same_key: false,
                ..OURS
            },
            KeyFacts {
                release_flavour: false,
                ..OURS
            },
            KeyFacts {
                has_key: false,
                ..OURS
            },
        ] {
            assert_eq!(confirm_for(&signed_newer(), &k), Confirm::Typed, "{k:?}");
        }
    }

    #[test]
    fn signed_newer_restart_now_later_discard() {
        let (mut m, mut s) = staged(signed_newer(), OURS, 1000);
        let State::AwaitDecision { deadline, .. } = m.state() else {
            unreachable!()
        };
        assert_eq!(*deadline, None, "no deadline on the signed path");
        // Typed choices are not offered here.
        assert_eq!(
            decide(
                &mut m,
                Decision::InstallRestart { hex4: *b"abc4" },
                5000,
                &mut s
            ),
            Err(DecideError::WrongChoice)
        );
        assert_eq!(
            decide(&mut m, Decision::RestartNow, 5000, &mut s),
            Ok(Decided::Restart)
        );
        assert_eq!(s.activated, [1]);
        assert!(matches!(m.state(), State::Activated { .. }));

        let (mut m, mut s) = staged(signed_newer(), OURS, 1000);
        assert_eq!(
            decide(&mut m, Decision::Later, 2500, &mut s),
            Ok(Decided::Installed)
        );
        assert!(matches!(m.state(), State::Activated { .. }));
        assert!(m.busy());
        // Later: restart from the installed state, or uninstall it.
        assert_eq!(
            decide(&mut m, Decision::RestartNow, 9000, &mut s),
            Ok(Decided::Restart)
        );
        assert_eq!(
            decide(&mut m, Decision::Later, 9000, &mut s),
            Err(DecideError::WrongChoice)
        );
        assert_eq!(
            decide(&mut m, Decision::Discard, 9000, &mut s),
            Ok(Decided::Discarded)
        );
        assert_eq!(s.unstaged, 1);
        assert_eq!(m.state(), &State::Failed(Reason::Declined));

        let (mut m, mut s) = staged(signed_newer(), OURS, 1000);
        assert_eq!(
            decide(&mut m, Decision::Discard, 1001, &mut s),
            Ok(Decided::Discarded)
        );
        assert_eq!(s.discarded, [1]);
        assert!(s.activated.is_empty());
        assert!(!m.busy());
    }

    #[test]
    fn custom_images_need_the_typed_hash() {
        use Ordering::*;
        let cases = [
            info(Trust::Signed, Some(Less)),
            info(Trust::Signed, Some(Equal)),
            info(Trust::Signed, None),
            info(Trust::Unsigned, Some(Greater)),
            info(Trust::ForeignKey, Some(Greater)),
        ];
        for i in cases {
            let (mut m, mut s) = staged(i.clone(), OURS, 1000);
            let State::AwaitDecision { deadline, .. } = m.state() else {
                unreachable!()
            };
            assert_eq!(*deadline, Some(1000 + DECIDE_MS));
            for d in [Decision::RestartNow, Decision::Later] {
                assert_eq!(
                    decide(&mut m, d, 5000, &mut s),
                    Err(DecideError::WrongChoice)
                );
            }
            for bad in [*b"abc5", *b"0000", *b"    "] {
                assert_eq!(
                    decide(&mut m, Decision::InstallRestart { hex4: bad }, 5000, &mut s),
                    Err(DecideError::WrongHex)
                );
            }
            assert!(s.activated.is_empty(), "{i:?}");
            assert!(matches!(m.state(), State::AwaitDecision { .. }));
            assert_eq!(
                decide(
                    &mut m,
                    Decision::InstallLater { hex4: *b"ABC4" },
                    5000,
                    &mut s
                ),
                Ok(Decided::Installed)
            );
            assert_eq!(s.activated, [1]);

            let (mut m, mut s) = staged(i, OURS, 1000);
            assert_eq!(
                decide(
                    &mut m,
                    Decision::InstallRestart { hex4: *b"abc4" },
                    5000,
                    &mut s
                ),
                Ok(Decided::Restart)
            );
        }
    }

    #[test]
    fn a_dev_build_or_a_keyless_image_needs_the_typed_hash() {
        let (mut m, mut s) = staged(signed_newer(), KeyFacts::default(), 0);
        assert_eq!(
            decide(&mut m, Decision::RestartNow, 5000, &mut s),
            Err(DecideError::WrongChoice)
        );
        assert_eq!(
            decide(
                &mut m,
                Decision::InstallRestart { hex4: *b"abc4" },
                5000,
                &mut s
            ),
            Ok(Decided::Restart)
        );
    }

    #[test]
    fn decisions_in_the_first_1_5_s_are_refused_except_discard() {
        let (mut m, mut s) = staged(signed_newer(), OURS, 10_000);
        for t in [10_000, 10_001, 11_499] {
            assert_eq!(
                decide(&mut m, Decision::RestartNow, t, &mut s),
                Err(DecideError::TooSoon)
            );
        }
        // A clock earlier than the prompt.
        assert_eq!(
            decide(&mut m, Decision::Later, 9_000, &mut s),
            Err(DecideError::TooSoon)
        );
        assert!(s.activated.is_empty());
        assert_eq!(
            decide(&mut m, Decision::Later, 11_500, &mut s),
            Ok(Decided::Installed)
        );

        let (mut m, mut s) = staged(info(Trust::Unsigned, None), OURS, 10_000);
        assert_eq!(
            decide(
                &mut m,
                Decision::InstallLater { hex4: *b"abc4" },
                11_000,
                &mut s
            ),
            Err(DecideError::TooSoon)
        );
        assert_eq!(
            decide(&mut m, Decision::Discard, 10_000, &mut s),
            Ok(Decided::Discarded)
        );
        assert_eq!(s.discarded, [1]);
    }

    #[test]
    fn the_typed_path_times_out_after_120_s() {
        let (mut m, mut s) = staged(info(Trust::ForeignKey, None), OURS, 1_000);
        assert_eq!(m.state().left_s(1_000), Some(120));
        assert_eq!(m.state().left_s(1_001), Some(120));
        assert_eq!(m.state().left_s(120_000), Some(1));
        assert_eq!(m.state().left_s(119_500), Some(2));
        assert!(!m.tick(120_999, &mut s));
        assert!(m.tick(121_000, &mut s));
        assert_eq!(s.discarded, [1]);
        assert_eq!(m.state(), &State::Failed(Reason::Timeout));
        assert!(!m.busy());
        // A late decision finds nothing.
        assert_eq!(
            decide(
                &mut m,
                Decision::InstallRestart { hex4: *b"abc4" },
                121_001,
                &mut s
            ),
            Err(DecideError::NotWaiting)
        );

        // A decision past the deadline, before a tick, is a discard too.
        let (mut m, mut s) = staged(info(Trust::Unsigned, None), OURS, 0);
        assert_eq!(
            decide(
                &mut m,
                Decision::InstallRestart { hex4: *b"abc4" },
                DECIDE_MS,
                &mut s
            ),
            Err(DecideError::Expired)
        );
        assert_eq!(s.discarded, [1]);
        assert!(s.activated.is_empty());
        assert_eq!(m.state(), &State::Failed(Reason::Timeout));
    }

    #[test]
    fn the_signed_path_never_times_out() {
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        assert!(!m.tick(u64::MAX, &mut s));
        assert_eq!(m.state().left_s(u64::MAX), None);
        assert!(s.discarded.is_empty());
    }

    #[test]
    fn busy_while_a_session_runs_or_an_image_is_staged_or_installed() {
        let mut m: Machine<Img> = Machine::new();
        let mut s = FakeSlot::default();
        m.open_web();
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Busy)
        );
        assert_eq!(
            m.begin(Source::Url { fetch: 1 }, signed_newer(), Ok(()), None),
            Err(Reason::Busy)
        );
        m.verifying(id);
        assert_eq!(
            m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)),
            Err(Reason::Busy)
        );
        m.verified(id, Img(id), OURS, 0, &mut s);
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Busy)
        );
        decide(&mut m, Decision::Later, 2000, &mut s).unwrap();
        assert_eq!(
            m.begin(Source::Url { fetch: 1 }, signed_newer(), Ok(()), None),
            Err(Reason::Busy)
        );
        // No URL fetch starts over an installed image.
        assert_eq!(m.url_start(), Err(Reason::Busy));
        assert!(matches!(m.state(), State::Activated { .. }));
    }

    #[test]
    fn the_running_image_must_be_confirmed() {
        let mut m: Machine<Img> = Machine::new();
        m.open_web();
        assert_eq!(
            m.begin(WEB, signed_newer(), Err(Reason::Unconfirmed), None),
            Err(Reason::Unconfirmed)
        );
        m.close_web();
        let f = m.url_start().unwrap().0;
        assert_eq!(
            m.begin(
                Source::Url { fetch: f },
                signed_newer(),
                Err(Reason::Unconfirmed),
                None
            ),
            Err(Reason::Unconfirmed)
        );
        m.url_failed(f, Reason::Unconfirmed, None);
        assert!(m.cancel());
        m.open_web();
        assert_eq!(m.state(), &State::Idle);
        assert!(m.begin(WEB, signed_newer(), Ok(()), None).is_ok());
    }

    #[test]
    fn web_uploads_need_the_window() {
        let mut m: Machine<Img> = Machine::new();
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Cancelled)
        );
        // Other sources do not.
        assert!(m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).is_ok());
        let mut m: Machine<Img> = Machine::new();
        m.open_web();
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        assert!(m.may_continue(id));
        m.close_web();
        assert!(!m.may_continue(id));
        m.fail(id, Reason::Network);
        assert_eq!(m.state(), &State::Failed(Reason::Network));
    }

    #[test]
    fn web_upload_of_an_earlier_window_cannot_continue_after_reopen() {
        let mut m = Machine::<u8>::new();
        m.open_web();
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        assert!(m.may_continue(id));
        // A takeover reopens the window without closing it first.
        m.open_web();
        assert!(m.web_open());
        assert!(!m.may_continue(id));
    }

    #[test]
    fn web_upload_within_one_window_is_unaffected() {
        let mut m = Machine::<u8>::new();
        m.open_web();
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        for _ in 0..3 {
            assert!(m.may_continue(id));
        }
    }

    #[test]
    fn three_failed_web_sessions_lock_the_window_until_reopened() {
        let mut m: Machine<Img> = Machine::new();
        m.open_web();
        for n in 0..MAX_FAILURES {
            let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
            if n == 1 {
                assert!(m.cancel());
                assert!(!m.may_continue(id));
            }
            m.fail(id, Reason::Network);
        }
        assert_eq!(m.state(), &State::Failed(Reason::Network));
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Locked)
        );
        // Another source is not the window's.
        let f = m.url_start().unwrap().0;
        let id = m
            .begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
            .unwrap();
        m.fail(id, Reason::Hash);
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Locked)
        );
        m.close_web();
        m.open_web();
        assert!(m.begin(WEB, signed_newer(), Ok(()), None).is_ok());
    }

    #[test]
    fn refusals_before_a_session_do_not_count() {
        let mut m: Machine<Img> = Machine::new();
        m.open_web();
        for _ in 0..10 {
            assert!(
                m.begin(WEB, signed_newer(), Err(Reason::Unconfirmed), None)
                    .is_err()
            );
        }
        assert!(m.begin(WEB, signed_newer(), Ok(()), None).is_ok());
    }

    #[test]
    fn any_discard_locks_web_uploads_until_reopened() {
        // By the user.
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        decide(&mut m, Decision::Discard, 0, &mut s).unwrap();
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Locked)
        );
        m.open_web();
        assert!(m.begin(WEB, signed_newer(), Ok(()), None).is_ok());
        // By the timeout.
        let (mut m, mut s) = staged(info(Trust::Unsigned, None), OURS, 0);
        assert!(m.tick(DECIDE_MS, &mut s));
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Locked)
        );
        // An uninstall after Later.
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        decide(&mut m, Decision::Later, 2000, &mut s).unwrap();
        decide(&mut m, Decision::Discard, 2000, &mut s).unwrap();
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Locked)
        );
    }

    #[test]
    fn url_updates_need_a_signature_or_the_saved_hash() {
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        assert!(
            m.begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
                .is_ok()
        );
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        let unsigned = info(Trust::Unsigned, Some(Ordering::Greater));
        let foreign = info(Trust::ForeignKey, Some(Ordering::Greater));
        for i in [&unsigned, &foreign] {
            assert_eq!(
                m.begin(Source::Url { fetch: f }, i.clone(), Ok(()), None),
                Err(Reason::Signature)
            );
        }
        let mut other = unsigned.sha256;
        other[31] ^= 1;
        m.set_expected(Some(other));
        assert_eq!(
            m.begin(Source::Url { fetch: f }, unsigned.clone(), Ok(()), None),
            Err(Reason::Signature)
        );
        m.set_expected(Some(unsigned.sha256));
        let id = m
            .begin(Source::Url { fetch: f }, unsigned, Ok(()), None)
            .unwrap();
        m.fail(id, Reason::Network);
        // The web page is not bound by the URL's rule (the device confirms instead).
        m.set_expected(None);
        m.open_web();
        assert!(m.begin(WEB, foreign, Ok(()), None).is_ok());
    }

    #[test]
    fn cancel_during_a_session_and_after() {
        let mut m: Machine<Img> = Machine::new();
        let mut s = FakeSlot::default();
        m.open_web();
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        assert!(m.cancel());
        assert!(!m.cancel(), "already asked");
        // The session sees it and stops; the reason is the cancel.
        assert!(!m.may_continue(id));
        m.fail(id, Reason::Network);
        assert_eq!(m.state(), &State::Failed(Reason::Cancelled));
        assert!(m.cancel());
        assert_eq!(m.state(), &State::Idle);
        // Cancelled while verifying: the verified image is discarded, not staged.
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        m.verifying(id);
        assert!(m.cancel());
        m.verified(id, Img(id), OURS, 0, &mut s);
        assert_eq!(s.discarded, [id]);
        assert_eq!(m.state(), &State::Failed(Reason::Cancelled));
        // A staged image is not cancelled, only decided.
        let (mut m, _) = staged(signed_newer(), OURS, 0);
        assert!(!m.cancel());
        assert!(matches!(m.state(), State::AwaitDecision { .. }));
    }

    #[test]
    fn a_stale_session_cannot_touch_a_newer_one() {
        let mut m: Machine<Img> = Machine::new();
        let mut s = FakeSlot::default();
        m.open_web();
        let old = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        m.fail(old, Reason::Network);
        let new = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        assert_ne!(old, new);
        m.progress(old, 5);
        m.fail(old, Reason::Hash);
        m.verified(old, Img(old), OURS, 0, &mut s);
        assert_eq!(s.discarded, [old]);
        assert!(matches!(m.state(), State::Receiving { got: 0, .. }));
        m.progress(new, 5);
        assert!(matches!(m.state(), State::Receiving { got: 5, .. }));
    }

    #[test]
    fn a_failed_activation_or_uninstall() {
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        s.fail_activate = true;
        assert_eq!(
            decide(&mut m, Decision::RestartNow, 2000, &mut s),
            Err(DecideError::Failed(Reason::Flash))
        );
        assert_eq!(m.state(), &State::Failed(Reason::Flash));
        assert!(!m.busy());

        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        decide(&mut m, Decision::Later, 2000, &mut s).unwrap();
        s.fail_unstage = true;
        assert_eq!(
            decide(&mut m, Decision::Discard, 2000, &mut s),
            Err(DecideError::Failed(Reason::Flash))
        );
        assert!(matches!(m.state(), State::Activated { .. }));
    }

    #[test]
    fn after_an_installed_update_is_discarded_the_next_needs_a_restart() {
        // Discarded before it was installed: the next one may start.
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        decide(&mut m, Decision::Discard, 2000, &mut s).unwrap();
        assert!(!m.restart_first());
        assert!(m.url_start().is_ok());

        let refused = |m: &mut Machine<Img>| {
            assert!(m.restart_first());
            // Also with the windows open again, and whatever the flash side says.
            m.open_web();
            m.ble_unlock();
            for possible in [Ok(()), Err(Reason::Busy)] {
                for (src, facts) in [(WEB, None), (BLE, Some(GOOD))] {
                    assert_eq!(
                        m.begin(src, signed_newer(), possible, facts),
                        Err(Reason::RestartFirst),
                        "{src:?}"
                    );
                }
            }
            assert_eq!(m.url_start(), Err(Reason::RestartFirst));
        };
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        decide(&mut m, Decision::Later, 2000, &mut s).unwrap();
        assert!(!m.restart_first(), "one is installed: that is busy");
        decide(&mut m, Decision::Discard, 3000, &mut s).unwrap();
        refused(&mut m);
        // Putting the result away changes nothing.
        m.cancel();
        refused(&mut m);

        // The flash side takes nothing after an activation that failed either.
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        s.fail_activate = true;
        decide(&mut m, Decision::RestartNow, 2000, &mut s).unwrap_err();
        refused(&mut m);
    }

    #[test]
    fn nothing_to_decide() {
        let mut m: Machine<Img> = Machine::new();
        let mut s = FakeSlot::default();
        for d in [
            Decision::RestartNow,
            Decision::Later,
            Decision::Discard,
            Decision::InstallLater { hex4: *b"abc4" },
        ] {
            assert_eq!(decide(&mut m, d, 0, &mut s), Err(DecideError::NotWaiting));
        }
    }

    #[test]
    fn the_revision_moves_with_every_change() {
        let mut m: Machine<Img> = Machine::new();
        let (r0, _) = m.snapshot();
        m.open_web();
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        let (r1, s1) = m.snapshot();
        assert_ne!(r0, r1);
        assert_eq!(s1.json(), JsonState::Receiving);
        m.progress(id, 4096);
        assert_ne!(m.rev(), r1);
        let r2 = m.rev();
        m.progress(id, 4096);
        assert_eq!(m.rev(), r2, "no change, no new revision");
        m.resumed(id);
        assert!(matches!(m.state(), State::Receiving { resumes: 1, .. }));
        assert_eq!(m.source(), Some(WEB));
        assert_eq!(m.total(), 10_000);
    }
    #[test]
    fn the_bluetooth_gate_is_checked_in_order_and_fails_closed() {
        let mut m: Machine<Img> = Machine::new();
        // No facts at all: refused.
        assert_eq!(
            m.begin(BLE, signed_newer(), Ok(()), None),
            Err(Reason::Locked)
        );
        let with = |f: fn(&mut BleFacts)| {
            let mut x = GOOD;
            f(&mut x);
            x
        };
        // Each step, with everything after it also failing: the first one wins.
        let all_bad = BleFacts {
            live_pin_default: true,
            saved_pin_default: true,
            stored: false,
            trusted: false,
        };
        assert_eq!(m.ble_refusal(Some(all_bad)), Some(Reason::PinDefault));
        let restart = BleFacts {
            saved_pin_default: false,
            ..all_bad
        };
        assert_eq!(m.ble_refusal(Some(restart)), Some(Reason::PinRestart));
        let saved = BleFacts {
            live_pin_default: false,
            ..all_bad
        };
        assert_eq!(m.ble_refusal(Some(saved)), Some(Reason::PinDefault));
        let unbonded = with(|f| {
            f.stored = false;
            f.trusted = false;
        });
        assert_eq!(m.ble_refusal(Some(unbonded)), Some(Reason::NotBonded));
        assert_eq!(
            m.ble_refusal(Some(with(|f| f.trusted = false))),
            Some(Reason::NotTrusted)
        );
        assert_eq!(m.ble_refusal(Some(GOOD)), None);
        // `begin` refuses the same, before busy, the flash side and the header.
        for (facts, why) in [
            (all_bad, Reason::PinDefault),
            (restart, Reason::PinRestart),
            (unbonded, Reason::NotBonded),
        ] {
            assert_eq!(
                m.begin(BLE, signed_newer(), Err(Reason::Unconfirmed), Some(facts)),
                Err(why)
            );
        }
        assert_eq!(m.state(), &State::Idle, "nothing started");
        // The lock comes after the facts.
        m.restore_ble_gate(BleGate {
            failures: 0,
            locked: true,
        });
        assert_eq!(
            m.ble_refusal(Some(with(|f| f.trusted = false))),
            Some(Reason::NotTrusted)
        );
        assert_eq!(m.ble_refusal(Some(GOOD)), Some(Reason::Locked));
        // A busy machine answers busy only once the gate passed.
        m.ble_unlock();
        let f = m.url_start().unwrap().0;
        assert_eq!(
            m.begin(BLE, signed_newer(), Ok(()), Some(unbonded)),
            Err(Reason::NotBonded)
        );
        assert_eq!(
            m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)),
            Err(Reason::Busy)
        );
        // The other sources ignore the Bluetooth facts.
        assert!(
            m.begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
                .is_ok()
        );
    }

    #[test]
    fn bluetooth_failures_lock_and_a_success_never_resets_them() {
        let mut m: Machine<Img> = Machine::new();
        let mut s = FakeSlot::default();
        for n in 1..=2u8 {
            let id = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
            m.fail(id, Reason::LinkLost);
            assert_eq!(m.ble_gate().failures, n);
            assert!(!m.ble_gate().is_locked());
        }
        // A success in between does not take a failure back.
        let id = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
        m.verifying(id);
        m.verified(id, Img(id), OURS, 0, &mut s);
        decide(&mut m, Decision::Later, 2000, &mut s).unwrap();
        assert_eq!(m.ble_gate().failures, 2);
        // Taking the installed image back is a discard.
        decide(&mut m, Decision::Discard, 3000, &mut s).unwrap();
        assert!(m.ble_gate().locked, "an uninstall locks");
        m.ble_unlock();
        assert_eq!(m.ble_gate(), BleGate::default());
        // No update starts before a restart then.
        let mut m: Machine<Img> = Machine::new();
        for _ in 0..3 {
            let id = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
            m.fail(id, Reason::Protocol);
        }
        assert_eq!(m.ble_gate().failures, 3);
        assert_eq!(
            m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)),
            Err(Reason::Locked)
        );
        // Web failures do not count against Bluetooth, nor URL ones.
        let mut m: Machine<Img> = Machine::new();
        m.open_web();
        let id = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        m.fail(id, Reason::Network);
        let f = m.url_start().unwrap().0;
        let id = m
            .begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
            .unwrap();
        m.fail(id, Reason::Network);
        assert_eq!(m.ble_gate(), BleGate::default());
    }

    #[test]
    fn any_discard_locks_bluetooth_uploads() {
        // Declined on the device.
        let (mut m, mut s) = staged(info(Trust::Unsigned, None), KeyFacts::default(), 0);
        decide(&mut m, Decision::Discard, 100, &mut s).unwrap();
        assert!(m.ble_gate().locked);
        assert!(m.ble_gate().is_locked());
        // Timed out.
        let (mut m, mut s) = staged(info(Trust::Unsigned, None), KeyFacts::default(), 0);
        assert!(m.tick(DECIDE_MS, &mut s));
        assert!(m.ble_gate().locked);
        // Unlocked only by the user.
        m.cancel();
        assert!(m.ble_gate().locked);
        m.ble_unlock();
        assert!(!m.ble_gate().is_locked());
    }

    #[test]
    fn the_gate_word_round_trips_and_noise_is_a_clean_gate() {
        for failures in 0..=3u8 {
            for locked in [false, true] {
                let g = BleGate { failures, locked };
                assert_eq!(BleGate::from_word(g.to_word()), g, "{g:?}");
            }
        }
        // More failures than the cap are kept as the cap.
        let many = BleGate {
            failures: 200,
            locked: false,
        };
        assert_eq!(BleGate::from_word(many.to_word()).failures, MAX_FAILURES);
        assert_eq!(
            BleGate {
                failures: 2,
                locked: true
            }
            .to_word(),
            0x8E10_7D82
        );
        // Power-on zero, erased RAM and noise: clean.
        for w in [0, u32::MAX, 0x8E10_0000, 0x8E10_00FF, 0x1234_5678] {
            assert_eq!(BleGate::from_word(w), BleGate::default(), "{w:#x}");
        }
        // A count above the cap with a good check byte is noise too.
        let b = 4u8;
        assert_eq!(
            BleGate::from_word(BLE_GATE_MAGIC | (u32::from(!b) << 8) | u32::from(b)),
            BleGate::default()
        );
        // Any single bit flip of a locked word never gives a word that decodes to a different
        // gate than clean or itself.
        let w = BleGate {
            failures: 3,
            locked: true,
        }
        .to_word();
        for bit in 0..32 {
            assert_eq!(
                BleGate::from_word(w ^ (1 << bit)),
                BleGate::default(),
                "bit {bit}"
            );
        }
    }

    /// The retained word as the hardware keeps it, for the gate keeper's tests.
    struct Retained(u32);

    impl Retained {
        fn run<R>(
            &mut self,
            k: &GateKeeper,
            m: &mut Machine<Img>,
            f: impl FnOnce(&mut Machine<Img>) -> R,
        ) -> R {
            let (r, w) = k.run(m, f);
            if let Some(w) = w {
                self.0 = w;
            }
            r
        }
    }

    #[test]
    fn a_kept_lock_survives_the_calls_before_its_restore() {
        let locked = BleGate {
            failures: 1,
            locked: true,
        };
        // The settings load first (the order that once cleared the lock), then the restore.
        let mut ram = Retained(locked.to_word());
        let mut k = GateKeeper::new();
        let mut m: Machine<Img> = Machine::new();
        ram.run(&k, &mut m, |m| m.set_expected(Some([7; 32])));
        ram.run(&k, &mut m, |m| m.ble_gate());
        assert_eq!(
            ram.0,
            locked.to_word(),
            "nothing written before the restore"
        );
        assert_eq!(k.restore(&mut m, ram.0), locked);
        assert!(m.ble_gate().is_locked());
        // Calls that leave the gate alone write nothing.
        ram.run(&k, &mut m, |m| m.set_expected(None));
        assert_eq!(ram.0, locked.to_word());
        // The restore first (the boot order now): the same.
        let mut ram = Retained(locked.to_word());
        let mut k = GateKeeper::new();
        let mut m: Machine<Img> = Machine::new();
        k.restore(&mut m, ram.0);
        ram.run(&k, &mut m, |m| m.set_expected(Some([7; 32])));
        assert_eq!(ram.0, locked.to_word());
        assert!(m.ble_gate().is_locked());
        // A change after the restore is written; the unlock too.
        ram.run(&k, &mut m, Machine::ble_unlock);
        assert_eq!(BleGate::from_word(ram.0), BleGate::default());
        let id = ram
            .run(&k, &mut m, |m| {
                m.begin(BLE, signed_newer(), Ok(()), Some(GOOD))
            })
            .unwrap();
        ram.run(&k, &mut m, |m| m.fail(id, Reason::Protocol));
        assert_eq!(BleGate::from_word(ram.0).failures, 1);
        // A power-on word restores a clean gate.
        let mut m: Machine<Img> = Machine::new();
        assert_eq!(GateKeeper::new().restore(&mut m, 0), BleGate::default());
    }

    #[test]
    fn a_check_needs_the_peer_gate_but_not_the_lock() {
        assert_eq!(GOOD.peer_refusal(), None);
        for (f, r) in [
            (
                BleFacts {
                    live_pin_default: true,
                    ..GOOD
                },
                Reason::PinRestart,
            ),
            (
                BleFacts {
                    live_pin_default: true,
                    saved_pin_default: true,
                    ..GOOD
                },
                Reason::PinDefault,
            ),
            (
                BleFacts {
                    saved_pin_default: true,
                    ..GOOD
                },
                Reason::PinDefault,
            ),
            (
                BleFacts {
                    stored: false,
                    ..GOOD
                },
                Reason::NotBonded,
            ),
            (
                BleFacts {
                    trusted: false,
                    ..GOOD
                },
                Reason::NotTrusted,
            ),
        ] {
            assert_eq!(f.peer_refusal(), Some(r), "{f:?}");
        }
        // The lock refuses a start, not the peer.
        let mut m: Machine<Img> = Machine::new();
        m.restore_ble_gate(BleGate {
            failures: 0,
            locked: true,
        });
        assert_eq!(GOOD.peer_refusal(), None);
        assert_eq!(m.ble_refusal(Some(GOOD)), Some(Reason::Locked));
    }

    #[test]
    fn the_last_session_outlives_its_end() {
        let mut m: Machine<Img> = Machine::new();
        let mut s = FakeSlot::default();
        assert_eq!(m.last_session(), None);
        let id = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
        assert_eq!(m.last_session(), Some((id, BLE)));
        m.fail(id, Reason::LinkLost);
        assert_eq!(m.last_session(), Some((id, BLE)), "after a failure");
        m.cancel();
        let id = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
        m.verifying(id);
        m.verified(id, Img(id), OURS, 0, &mut s);
        assert_eq!(m.last_session(), Some((id, BLE)), "staged");
        // A refused begin changes nothing.
        assert!(m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).is_err());
        assert_eq!(m.last_session(), Some((id, BLE)));
    }

    #[test]
    fn cancel_ble_acts_only_on_its_own_bluetooth_session() {
        let mut m: Machine<Img> = Machine::new();
        let mut s = FakeSlot::default();
        // Not another source's session.
        m.open_web();
        let web = m.begin(WEB, signed_newer(), Ok(()), None).unwrap();
        assert!(!m.cancel_ble(web));
        assert!(m.may_continue(web));
        m.fail(web, Reason::Network);
        m.cancel();
        // Not another id; then its own, once.
        let id = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
        assert!(!m.cancel_ble(id.wrapping_add(1)));
        assert!(m.may_continue(id));
        assert!(m.cancel_ble(id));
        assert!(!m.cancel_ble(id), "asked once");
        assert!(!m.may_continue(id));
        m.fail(id, Reason::LinkLost);
        assert_eq!(m.state(), &State::Failed(Reason::Cancelled));
        assert_eq!(m.ble_gate().failures, 1, "a cancel counts");
        // While verifying it still may be cancelled.
        m.cancel();
        let id = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
        m.verifying(id);
        assert!(m.cancel_ble(id));
        m.fail(id, Reason::Hash);
        // Not once staged: the decision is the device's.
        m.cancel();
        let id2 = m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)).unwrap();
        m.verifying(id2);
        m.verified(id2, Img(id2), OURS, 0, &mut s);
        assert!(!m.cancel_ble(id2));
        assert!(matches!(m.state(), State::AwaitDecision { .. }));
        // The source label is the peer's.
        assert_eq!(m.source(), Some(BLE));
    }

    #[test]
    fn a_decision_for_another_image_is_refused() {
        let (mut m, mut s) = staged(info(Trust::Unsigned, None), KeyFacts::default(), 0);
        let mut other = waiting_sha(&m);
        other[31] ^= 1;
        for d in [
            Decision::Discard,
            Decision::InstallRestart { hex4: *b"abc4" },
            Decision::InstallLater { hex4: *b"abc4" },
        ] {
            assert_eq!(
                m.decide(d, &other, 5000, &mut s),
                Err(DecideError::WrongImage)
            );
        }
        assert!(matches!(m.state(), State::AwaitDecision { .. }));
        assert!(s.activated.is_empty() && s.discarded.is_empty());
        // The installed image is bound the same way.
        let (mut m, mut s) = staged(signed_newer(), OURS, 0);
        decide(&mut m, Decision::Later, 2000, &mut s).unwrap();
        let mut other = waiting_sha(&m);
        other[0] ^= 1;
        for d in [Decision::Discard, Decision::RestartNow] {
            assert_eq!(
                m.decide(d, &other, 3000, &mut s),
                Err(DecideError::WrongImage)
            );
        }
        assert_eq!(s.unstaged, 0);
        // Nothing waits: the hash cannot matter.
        let mut m: Machine<Img> = Machine::new();
        assert_eq!(
            m.decide(Decision::Discard, &[0; 32], 0, &mut s),
            Err(DecideError::NotWaiting)
        );
    }

    #[test]
    fn a_url_check_shows_checking_then_checked() {
        let mut m: Machine<Img> = Machine::new();
        let (f, before) = m.url_start().unwrap();
        assert_eq!(before, None);
        assert_eq!(m.state(), &State::Checking);
        assert_eq!(m.state().json(), JsonState::Checking);
        assert!(m.url_running(f));
        // A second fetch, a web upload and Bluetooth wait for it.
        assert_eq!(m.url_start(), Err(Reason::Busy));
        m.open_web();
        assert_eq!(
            m.begin(WEB, signed_newer(), Ok(()), None),
            Err(Reason::Busy)
        );
        assert_eq!(
            m.begin(BLE, signed_newer(), Ok(()), Some(GOOD)),
            Err(Reason::Busy)
        );
        assert_eq!(m.url_checked(f, signed_newer()), Ok(()));
        assert_eq!(m.state(), &State::Checked(signed_newer()));
        assert!(!m.url_running(f));
        // The next fetch (the download) is handed the checked header.
        let (f, before) = m.url_start().unwrap();
        assert_eq!(before, Some(signed_newer()));
        let id = m
            .begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
            .unwrap();
        assert!(m.may_continue(id));
        assert_eq!(m.source(), Some(Source::Url { fetch: f }));
    }

    #[test]
    fn a_url_check_refuses_what_the_url_would_not_install() {
        let unsigned = info(Trust::Unsigned, Some(Ordering::Greater));
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        assert_eq!(m.url_checked(f, unsigned.clone()), Err(Reason::Signature));
        assert_eq!(m.state(), &State::Failed(Reason::Signature));
        // With the matching hash saved it is shown.
        m.set_expected(Some(unsigned.sha256));
        let f = m.url_start().unwrap().0;
        assert_eq!(m.url_checked(f, unsigned.clone()), Ok(()));
        // A wrong hash refuses it again.
        let mut other = unsigned.sha256;
        other[0] ^= 0x80;
        m.set_expected(Some(other));
        let f = m.url_start().unwrap().0;
        assert_eq!(m.url_checked(f, unsigned), Err(Reason::Signature));
    }

    #[test]
    fn a_cancelled_url_fetch_starts_nothing() {
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        assert!(m.cancel());
        assert_eq!(m.state(), &State::Idle);
        assert_eq!(m.url_checked(f, signed_newer()), Err(Reason::Cancelled));
        assert_eq!(m.state(), &State::Idle);
        assert_eq!(
            m.begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None),
            Err(Reason::Cancelled)
        );
        m.url_failed(f, Reason::Dns, None);
        assert_eq!(m.state(), &State::Idle, "a late failure changes nothing");
        // Without a fetch at all, no URL session either.
        assert_eq!(
            m.begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None),
            Err(Reason::Cancelled)
        );
    }

    #[test]
    fn a_url_failure_keeps_the_http_status_until_the_state_moves() {
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        m.url_failed(f, Reason::Http, Some(404));
        assert_eq!(m.state(), &State::Failed(Reason::Http));
        assert_eq!(m.http_status(), Some(404));
        assert!(m.cancel());
        assert_eq!(m.http_status(), None);
        let f = m.url_start().unwrap().0;
        m.url_failed(f, Reason::Dns, None);
        assert_eq!(m.http_status(), None);
        // A session's failure carries none.
        let f = m.url_start().unwrap().0;
        let id = m
            .begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
            .unwrap();
        m.fail(id, Reason::Stalled);
        assert_eq!(m.state(), &State::Failed(Reason::Stalled));
        assert_eq!(m.http_status(), None);
    }

    #[test]
    fn a_url_session_resumes_and_tells_how_it_connected() {
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        assert!(!m.url_plain() && !m.url_redirected());
        m.url_hop(f, true, false);
        assert!(!m.url_plain(), "https is not plain");
        m.url_hop(f, false, true);
        assert!(m.url_plain() && m.url_redirected());
        let rev = m.rev();
        m.url_hop(f, true, true);
        assert_eq!(m.rev(), rev, "no change, no new revision");
        assert!(m.url_plain(), "one plain hop is enough");
        let id = m
            .begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
            .unwrap();
        m.set_resuming(id, true);
        assert!(matches!(
            m.state(),
            State::Receiving {
                resuming: true,
                resumes: 0,
                ..
            }
        ));
        m.resumed(id);
        assert!(matches!(
            m.state(),
            State::Receiving {
                resuming: false,
                resumes: 1,
                ..
            }
        ));
        // Another session's id changes nothing.
        m.set_resuming(id + 1, true);
        assert!(matches!(
            m.state(),
            State::Receiving {
                resuming: false,
                ..
            }
        ));
        // A new fetch starts without the facts.
        m.fail(id, Reason::Stalled);
        let g = m.url_start().unwrap().0;
        assert_ne!(g, f);
        assert!(!m.url_plain() && !m.url_redirected());
    }

    #[test]
    fn a_cancelled_fetch_cannot_act_as_the_next_one() {
        let mut m: Machine<Img> = Machine::new();
        let old = m.url_start().unwrap().0;
        assert!(m.cancel());
        let new = m.url_start().unwrap().0;
        assert_ne!(old, new);
        assert!(!m.url_running(old));
        assert!(m.url_running(new));
        // The old fetch's late steps are all refused or ignored.
        assert_eq!(m.url_checked(old, signed_newer()), Err(Reason::Cancelled));
        assert_eq!(
            m.begin(Source::Url { fetch: old }, signed_newer(), Ok(()), None),
            Err(Reason::Cancelled)
        );
        m.url_failed(old, Reason::Dns, None);
        let rev = m.rev();
        m.url_hop(old, false, true);
        assert_eq!(m.rev(), rev);
        assert!(!m.url_plain() && !m.url_redirected());
        assert_eq!(m.state(), &State::Checking, "the new fetch still runs");
        // The new one goes on.
        assert_eq!(m.url_checked(new, signed_newer()), Ok(()));
        assert_eq!(m.state(), &State::Checked(signed_newer()));
    }

    #[test]
    fn a_download_runs_with_its_session_and_stops_with_it() {
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        let id = m
            .begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
            .unwrap();
        assert!(m.url_running(f), "the download is the fetch");
        // A check result or failure from it is ignored once the session runs.
        assert_eq!(m.url_checked(f, signed_newer()), Err(Reason::Cancelled));
        m.url_failed(f, Reason::Dns, None);
        assert!(matches!(m.state(), State::Receiving { .. }));
        // Cancelled: the fetch stops (no reconnect, no resume), the session at its next write.
        assert!(m.cancel());
        assert!(!m.url_running(f));
        assert!(!m.may_continue(id));
        // A session that ends ends its fetch too.
        let mut m: Machine<Img> = Machine::new();
        let f = m.url_start().unwrap().0;
        let id = m
            .begin(Source::Url { fetch: f }, signed_newer(), Ok(()), None)
            .unwrap();
        m.fail(id, Reason::Network);
        assert!(!m.url_running(f));
        // A finished check ends it as well.
        let g = m.url_start().unwrap().0;
        assert_eq!(m.url_checked(g, signed_newer()), Ok(()));
        assert!(!m.url_running(g));
        assert_eq!(
            m.begin(Source::Url { fetch: g }, signed_newer(), Ok(()), None),
            Err(Reason::Cancelled)
        );
    }
}
