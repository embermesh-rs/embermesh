//! BLE companion link: Nordic UART Service over TrouBLE.
//!
//! The pure parts (the shared state, the link, the name and passkey rules, the bond rules) are
//! host-tested. The TrouBLE part (`ble_host_run`, `ble_run`, behind the `ble` feature) is the
//! proven spike S1 logic moved here; it needs a controller and is verified on hardware.

pub mod bond_format;
pub mod bond_list;
pub mod bonds;
#[cfg(feature = "ble")]
mod host;
#[cfg(feature = "ble-ota")]
pub mod ota_port;
#[cfg(any(feature = "ble-ota", test))]
pub mod ota_proto;

use core::cell::RefCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embermesh::link::{CompanionLink, Frame, LinkBusy, LinkEvent};
use embermesh::prefs::NodePrefs;
use embermesh::role::MeshEvent;

pub use bonds::{
    BondRecord, BondStore, BondStoreError, BondTable, GattSave, MAX_BONDS, PeerGatt, PeerId,
    PeerLink, STACK_BOND_CAPACITY, commit_pairing, factory_reset,
};
#[cfg(feature = "ble-ota")]
pub use bonds::{KEY_TAG_LEN, StoredBond};
#[cfg(feature = "ble-dfu")]
pub use host::DfuService;
#[cfg(feature = "ble-ota")]
pub use host::OtaService;
#[cfg(feature = "ble")]
pub use host::{NusServer, NusService, ble_host_run, ble_run, clear_stack_bonds, new_server};

use crate::Cs;
use crate::signals::MESH;

/// Longest advertised name in bytes (ZephCore `DEVICE_NAME_MAX` 29 minus the NUL).
pub const DEVICE_NAME_MAX: usize = 28;
/// Prefix the MeshCore apps filter on.
pub const NAME_PREFIX: &str = embermesh::prefs::BLE_NAME_PREFIX;
/// The name when the node name is empty.
const FALLBACK_NAME: &str = "MeshCore";
/// The static passkey when the prefs hold none (upstream `BLE_PIN_CODE`, ZephCore's default).
pub const DEFAULT_PASSKEY: u32 = 123_456;
/// The smallest six-digit passkey.
const PASSKEY_MIN: u32 = 100_000;
/// The largest six-digit passkey.
const PASSKEY_MAX: u32 = 999_999;
/// An unpaired connection is dropped after this long (ZephCore `BLE_SECURITY_TIMEOUT_MS`).
pub const SECURITY_TIMEOUT_MS: u64 = 15_000;
/// Once pairing reaches passkey entry, the unpaired deadline moves to this long after that point,
/// so a person has time to type the PIN (ZephCore keeps 15 s from connect, which is
/// too short when the Android prompt sits in a notification).
pub const PASSKEY_ENTRY_TIMEOUT_MS: u64 = 60_000;
/// First pause of connectable advertising after a failed pairing or a security timeout.
pub const BACKOFF_FIRST_MS: u32 = 30_000;
/// The longest such pause; the second consecutive failure doubles the first pause to it. Kept
/// short so an attacker cannot lock the bonded phone out for long.
pub const BACKOFF_MAX_MS: u32 = 60_000;
/// After an unpaired link is told to close, this long to see the disconnect before the link is
/// abandoned anyway.
pub const DISCONNECT_GRACE_MS: u64 = 3_000;
/// Bytes of ATT overhead in a notification: opcode and handle.
pub const NOTIFY_OVERHEAD: usize = 3;

/// First byte of a write to the DFU control point that asks for the bootloader's BLE DFU mode
/// (Adafruit `BLEDfu`, legacy Nordic buttonless DFU).
pub const DFU_ENTER_BOOTLOADER: u8 = 0x01;
/// How long after that write is answered the reboot is requested, so the ATT write response gets
/// out and the DFU app can arm its disconnect and rescan (ZephCore: 250 ms).
pub const DFU_JUMP_DELAY_MS: u64 = 250;
/// The DFU Revision characteristic, little-endian 0x0001 (`DFU_REV_APPMODE`): an application that
/// supports the buttonless jump to the bootloader.
pub const DFU_REVISION: [u8; 2] = [0x01, 0x00];

/// Device Information Service manufacturer name (ZephCore: `"ZephCore"`).
pub const DIS_MANUFACTURER: &str = "EmberMesh";
/// Device Information Service software revision: the runtime the firmware is built on (ZephCore:
/// `"Zephyr"`).
pub const DIS_SOFTWARE_REVISION: &str = "Embassy";

/// The Device Information Service strings, in ZephCore's order (model, manufacturer, firmware
/// revision, software revision).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceInformation<'a> {
    /// Model Number String: the board name (ZephCore: its board's `CONFIG_BT_DIS_MODEL_NUMBER_STR`).
    pub model: &'a str,
    /// Manufacturer Name String.
    pub manufacturer: &'a str,
    /// Firmware Revision String: the version the companion protocol's device query reports.
    pub firmware_revision: &'a str,
    /// Software Revision String.
    pub software_revision: &'a str,
}

impl<'a> DeviceInformation<'a> {
    /// EmberMesh's strings for a board called `model`.
    pub const fn new(model: &'a str) -> Self {
        Self {
            model,
            manufacturer: DIS_MANUFACTURER,
            firmware_revision: embermesh::version::FIRMWARE_VERSION,
            software_revision: DIS_SOFTWARE_REVISION,
        }
    }
}

/// Peripheral Preferred Connection Parameters as ZephCore's GAP service reports them (Zephyr's
/// defaults `CONFIG_BT_PERIPHERAL_PREF_*`): interval 24-40 x 1.25 ms (30-50 ms), latency 0,
/// supervision timeout 42 x 10 ms. The phone reads them; the node's own post-sync request
/// ([`CONN_INTERVAL_MIN_UNITS`] and the others) is a separate thing, as in ZephCore.
pub const PPCP_MIN_INTERVAL_UNITS: u16 = 24;
/// See [`PPCP_MIN_INTERVAL_UNITS`].
pub const PPCP_MAX_INTERVAL_UNITS: u16 = 40;
/// See [`PPCP_MIN_INTERVAL_UNITS`].
pub const PPCP_LATENCY: u16 = 0;
/// See [`PPCP_MIN_INTERVAL_UNITS`].
#[cfg(not(feature = "ble-ota"))]
pub const PPCP_TIMEOUT_UNITS: u16 = 42;
/// See [`PPCP_MIN_INTERVAL_UNITS`]. With the update service the supervision timeout is that of
/// the node's own requests ([`CONN_SUPERVISION_MS`]), not ZephCore's 420 ms: some centrals (Windows)
/// use the reported value for the whole link, and a weak signal or a flash write can then end it.
#[cfg(feature = "ble-ota")]
pub const PPCP_TIMEOUT_UNITS: u16 = (CONN_SUPERVISION_MS / 10) as u16;

/// Longest GAP Device Name a phone may write (Zephyr `CONFIG_BT_DEVICE_NAME_MAX`, as ZephCore).
pub const GAP_NAME_WRITE_MAX: usize = 29;

/// How a write to the GAP Device Name is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameWrite {
    /// Accepted and not applied: the GAP name follows the node name.
    Ignore,
    /// Not at offset 0 (Zephyr: invalid offset).
    InvalidOffset,
    /// Longer than [`GAP_NAME_WRITE_MAX`] (Zephyr: invalid attribute length).
    InvalidLength,
}

/// Judges a write to the GAP Device Name with Zephyr's checks. The link is already encrypted
/// (the attribute's permission). ZephCore then sets the Bluetooth name until its next advertising
/// rebuild; EmberMesh answers the same and keeps the name it advertises.
pub const fn gap_name_write_verdict(offset: usize, len: usize) -> NameWrite {
    if offset > 0 {
        NameWrite::InvalidOffset
    } else if len > GAP_NAME_WRITE_MAX {
        NameWrite::InvalidLength
    } else {
        NameWrite::Ignore
    }
}

/// After a bonded phone's link is encrypted, wait this long before a Service Changed indication,
/// so it can subscribe first (ZephCore `GATT_SC_INDICATE_DELAY_MS`).
pub const SC_INDICATE_DELAY_MS: u64 = 1_000;

/// The Service Changed value sent: the affected handle range, the whole table (as ZephCore).
pub const SC_RANGE_ALL: [u8; 4] = [0x01, 0x00, 0xFF, 0xFF];

/// The attribute table's tag, stored per bond to tell whether a peer has seen this table: the low
/// 32 bits of the GATT database hash (Core Spec Vol 3 Part G 7.3), which covers the service
/// declarations, the characteristic declarations (properties, value handle, UUID) and the
/// descriptors, so any change of handles, UUIDs or properties changes it. It does not cover
/// attribute permissions or values: a change of permissions alone sends no Service Changed (a
/// phone does not cache them). Never 0, which marks "unknown" in the bond store.
pub fn table_tag(database_hash: u128) -> u32 {
    let low = database_hash.to_le_bytes();
    match u32::from_le_bytes([low[0], low[1], low[2], low[3]]) {
        0 => 1,
        tag => tag,
    }
}

/// How long to wait for the phone to confirm Service Changed. The connection handler serves
/// nothing else meanwhile, so this is much shorter than the 30 s ATT transaction timeout.
pub const SC_CONFIRM_TIMEOUT_MS: u64 = 5_000;
/// After this many unconfirmed Service Changed indications to one peer in one boot, the peer is
/// marked as having seen the table, so a phone that never confirms does not stall every
/// reconnect.
pub const SC_MAX_ATTEMPTS: u8 = 3;

/// What to do when a stored bond reconnects and its link is encrypted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPlan {
    /// Write this to the Service Changed CCCD on the link: the stored subscription, which is
    /// trusted over whatever the link held before encryption (an unauthenticated write).
    pub cccd: Option<[u8; 2]>,
    /// Arm a Service Changed indication ([`SC_INDICATE_DELAY_MS`] from now).
    pub schedule: bool,
}

/// The plan for a bonded reconnect: `stored` is the peer's stored state (`None`: no stored bond,
/// nothing to do), `current_tag` this table's tag, `live_subscribed` the CCCD on the link now.
pub const fn reconnect_plan(
    stored: Option<PeerGatt>,
    current_tag: u32,
    live_subscribed: bool,
) -> Option<ReconnectPlan> {
    let Some(stored) = stored else {
        return None;
    };
    let cccd = if live_subscribed == stored.service_changed {
        None
    } else if stored.service_changed {
        Some([0x02, 0x00])
    } else {
        Some([0x00, 0x00])
    };
    Some(ReconnectPlan {
        cccd,
        schedule: service_changed_due(stored, current_tag, stored.service_changed),
    })
}

/// Most saves of one peer's Service Changed state per boot. Beyond it the state stays in RAM
/// for the connection, so a phone that reconnects in a loop and flips its CCCD each time cannot
/// wear the bond pages out.
pub const SC_MAX_SAVES: u8 = 4;

/// A small per-peer counter for this boot; a full list forgets its oldest entry.
#[derive(Clone, Debug, Default)]
struct PeerCounts(heapless::Vec<(PeerId, u8), MAX_BONDS>);

impl PeerCounts {
    const fn new() -> Self {
        Self(heapless::Vec::new())
    }

    fn get(&self, id: PeerId) -> u8 {
        self.0.iter().find(|e| e.0 == id).map_or(0, |e| e.1)
    }

    /// Adds one for `id`; the new count.
    fn bump(&mut self, id: PeerId) -> u8 {
        if let Some(e) = self.0.iter_mut().find(|e| e.0 == id) {
            e.1 = e.1.saturating_add(1);
            return e.1;
        }
        if self.0.is_full() {
            self.0.remove(0);
        }
        // Cannot fail: a slot was freed if needed.
        let _ = self.0.push((id, 1));
        1
    }

    fn clear(&mut self, id: PeerId) {
        self.0.retain(|e| e.0 != id);
    }
}

/// Per-peer Service Changed bookkeeping for this boot: unconfirmed (timed-out) indications, and
/// saves of the peer's state to the bond store.
#[derive(Clone, Debug, Default)]
pub struct ScAttempts {
    timeouts: PeerCounts,
    saves: PeerCounts,
}

impl ScAttempts {
    /// Nothing counted yet.
    pub const fn new() -> Self {
        Self {
            timeouts: PeerCounts::new(),
            saves: PeerCounts::new(),
        }
    }

    /// Records an indication to `id` that timed out; true when that reached [`SC_MAX_ATTEMPTS`]
    /// and the peer should be marked as having seen the table (the count then restarts). Only
    /// timeouts count: a link that went away leaves Service Changed due without counting.
    pub fn timed_out(&mut self, id: PeerId) -> bool {
        if self.timeouts.bump(id) >= SC_MAX_ATTEMPTS {
            self.timeouts.clear(id);
            true
        } else {
            false
        }
    }

    /// The peer confirmed: forgets its timeouts.
    pub fn confirmed(&mut self, id: PeerId) {
        self.timeouts.clear(id);
    }

    /// Whether `id`'s state may be saved once more this boot ([`SC_MAX_SAVES`]); counts the
    /// save when it may.
    pub fn may_save(&mut self, id: PeerId) -> bool {
        if self.saves.get(id) >= SC_MAX_SAVES {
            return false;
        }
        self.saves.bump(id);
        true
    }
}

/// Whether a CCCD value has indications enabled.
pub const fn cccd_indicates(value: [u8; 2]) -> bool {
    value[0] & 0x02 != 0
}

/// Whether a bonded peer gets a Service Changed indication now: it subscribed, and the table it
/// last saw is not this one.
pub const fn service_changed_due(stored: PeerGatt, current_tag: u32, subscribed: bool) -> bool {
    subscribed && stored.table_tag != current_tag
}

/// How a write to the DFU control point is judged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DfuControl {
    /// Enter the bootloader's BLE DFU mode.
    Enter,
    /// Not the enter command (or not at offset 0): answered, nothing happens.
    Ignore,
    /// The link is not encrypted and authenticated: refused.
    NotAuthenticated,
}

/// Judges one write to the DFU control point: only a write at offset 0 whose first byte is
/// [`DFU_ENTER_BOOTLOADER`], on an encrypted and authenticated link, enters DFU mode. Other bytes
/// after the first are ignored, as in ZephCore and Adafruit's `BLEDfu`.
pub const fn dfu_control_verdict(authenticated: bool, offset: usize, data: &[u8]) -> DfuControl {
    if !authenticated {
        DfuControl::NotAuthenticated
    } else if offset == 0 && matches!(data.first(), Some(&DFU_ENTER_BOOTLOADER)) {
        DfuControl::Enter
    } else {
        DfuControl::Ignore
    }
}

/// The advertised name: `"MeshCore-"` + node name, `:` and `;` replaced by `-`, non-ASCII dropped,
/// at most [`DEVICE_NAME_MAX`] bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceName {
    buf: [u8; DEVICE_NAME_MAX],
    len: u8,
}

impl DeviceName {
    /// The empty name (placeholder until [`ble_params`] runs).
    pub const EMPTY: Self = Self {
        buf: [0; DEVICE_NAME_MAX],
        len: 0,
    };

    /// The advertised name for a node name given as bytes (as the prefs hold it, without the
    /// terminating NUL). The prefix and name are cut at [`DEVICE_NAME_MAX`] bytes first, then
    /// sanitised, as ZephCore does; an empty node name gives plain `"MeshCore"`.
    pub fn new(node_name: &[u8]) -> Self {
        if node_name.is_empty() {
            Self::from_parts([FALLBACK_NAME.as_bytes(), &[]])
        } else {
            Self::from_parts([NAME_PREFIX.as_bytes(), node_name])
        }
    }

    /// The advertised name for a `ble.name` the user set: used as given, with no prefix, cut and
    /// sanitised like [`new`](Self::new).
    pub fn custom(ble_name: &[u8]) -> Self {
        Self::from_parts([ble_name, &[]])
    }

    fn from_parts(parts: [&[u8]; 2]) -> Self {
        let mut raw = [0u8; DEVICE_NAME_MAX];
        let mut raw_len = 0;
        for (slot, &b) in raw.iter_mut().zip(parts.iter().flat_map(|p| p.iter())) {
            *slot = b;
            raw_len += 1;
        }
        let mut name = Self::EMPTY;
        for &c in &raw[..raw_len] {
            let out = match c {
                b':' | b';' => b'-',
                0x20..=0x7E => c,
                _ => continue,
            };
            name.buf[usize::from(name.len)] = out;
            name.len += 1;
        }
        name
    }

    /// The name as bytes (no terminator).
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        // The bytes are printable ASCII by construction.
        core::str::from_utf8(self.as_bytes()).unwrap_or("")
    }
}

impl fmt::Display for DeviceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pairing-failure backoff: after a failed pairing (or a security timeout once pairing had
/// started; an idle or bonded link never counts) advertising pauses
/// for [`BACKOFF_FIRST_MS`], doubling once to [`BACKOFF_MAX_MS`], and the
/// long passkey window shrinks back to [`SECURITY_TIMEOUT_MS`]; an authenticated pairing
/// resets all of it. One state for the whole device, no per-address table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PairBackoff {
    /// Consecutive failures in this episode.
    failures: u8,
    /// The pause not yet served, milliseconds.
    pending_ms: u32,
}

impl PairBackoff {
    /// No failures.
    pub const fn new() -> Self {
        Self {
            failures: 0,
            pending_ms: 0,
        }
    }

    /// Records a failed pairing or a security timeout; returns the pause now owed, in
    /// milliseconds.
    pub fn on_failure(&mut self) -> u32 {
        self.failures = self.failures.saturating_add(1);
        let shift = u32::from(self.failures - 1).min(16);
        let pause = BACKOFF_FIRST_MS
            .saturating_mul(1 << shift)
            .min(BACKOFF_MAX_MS);
        self.pending_ms = pause;
        pause
    }

    /// Records an authenticated link: the episode is over.
    pub fn on_success(&mut self) {
        *self = Self::new();
    }

    /// Takes the pause to serve before advertising again, if any.
    pub fn take_pause(&mut self) -> Option<u32> {
        let p = core::mem::take(&mut self.pending_ms);
        (p > 0).then_some(p)
    }

    /// How long a person has to type the passkey: the long window only while no failure has
    /// happened in this episode.
    pub const fn passkey_window_ms(&self) -> u64 {
        if self.failures == 0 {
            PASSKEY_ENTRY_TIMEOUT_MS
        } else {
            SECURITY_TIMEOUT_MS
        }
    }
}

/// Whether `pin` may be set as the BLE PIN: 0 (the default, 123456) or six digits
/// (100000..=999999).
pub const fn pin_is_valid(pin: u32) -> bool {
    pin == 0 || (pin >= PASSKEY_MIN && pin <= PASSKEY_MAX)
}

/// How [`BleShared::accept_write`] judged one write to the RX characteristic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteVerdict {
    /// Queued as one frame.
    Accepted,
    /// Empty, at an offset, or longer than a frame.
    InvalidLength,
    /// The receive queue is full.
    QueueFull,
}

/// Whether a frame may go out as one notification now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyVerdict {
    /// Send it.
    Send,
    /// The link is not encrypted and authenticated.
    NotAuthenticated,
    /// The phone has not enabled notifications.
    NotSubscribed,
    /// The frame plus 3 bytes of ATT header exceeds the MTU.
    TooBig,
}

/// Decides whether a frame of `len` bytes may be notified: only when the link is encrypted and
/// authenticated, the CCCD is on, and `len + 3 <= mtu` (one notification per frame).
pub const fn notify_verdict(
    authenticated: bool,
    subscribed: bool,
    mtu: u16,
    len: usize,
) -> NotifyVerdict {
    if !authenticated {
        NotifyVerdict::NotAuthenticated
    } else if !subscribed {
        NotifyVerdict::NotSubscribed
    } else if len + NOTIFY_OVERHEAD > mtu as usize {
        NotifyVerdict::TooBig
    } else {
        NotifyVerdict::Send
    }
}

/// State shared between the BLE tasks and the mesh task.
pub struct BleShared {
    /// Frames received from the phone (one write is one frame).
    pub rx: Channel<Cs, Frame, 4>,
    /// Frames to notify.
    pub tx: Channel<Cs, Frame, 8>,
    /// Connected, encrypted and authenticated, with notifications on.
    pub link_up: AtomicBool,
    /// Connection events.
    pub events: Channel<Cs, LinkEvent, 4>,
    /// The advertised name.
    pub name: Mutex<Cs, RefCell<DeviceName>>,
    /// The name changed.
    pub name_changed: Signal<Cs, ()>,
    /// Ask the connection task to disconnect.
    pub disconnect: Signal<Cs, ()>,
    /// Ask the BLE task to forget every bond (factory reset).
    pub factory_reset: Signal<Cs, ()>,
    /// While a pairing is displaying the passkey: when it times out, on the `embassy_time`
    /// millisecond clock truncated to 32 bits, with bit 0 forced set so 0 means none. The UI
    /// shows the PIN until then. Never holds the passkey itself.
    pairing_until_ms: AtomicU32,
    /// BLE is switched off (the Bluetooth page / `ble_off` pref). Off: no advertising, any link
    /// is dropped. Stored inverted (`false` = on, the default) so the whole struct is all zero
    /// and its `static` goes to `.bss`, not the flash initialiser image.
    disabled: AtomicBool,
    /// `disabled` changed (re-read it: a stale signal is harmless).
    enabled_changed: Signal<Cs, ()>,
    /// This connection has not yet had its post-sync connection parameters requested: set when
    /// the link comes up, cleared by the request (ZephCore `conn_params_pending`).
    params_armed: AtomicBool,
    /// Wakes the connection task to call [`take_conn_params_request`](Self::take_conn_params_request).
    #[cfg(any(feature = "ble", test))]
    conn_params: Signal<Cs, ()>,
    /// A bonded phone asked for the bootloader's BLE DFU mode (buttonless DFU). Survives the link
    /// dropping: the DFU app disconnects as soon as its write is answered.
    dfu_request: AtomicBool,
}

/// Post-sync connection interval, minimum, in 1.25 ms units (15 ms; ZephCore `BLE_DEFAULT_MIN_INTERVAL`).
pub const CONN_INTERVAL_MIN_UNITS: u16 = 12;
/// Post-sync connection interval, maximum, in 1.25 ms units (45 ms).
pub const CONN_INTERVAL_MAX_UNITS: u16 = 36;
/// Post-sync peripheral latency, in connection events.
pub const CONN_LATENCY: u16 = 4;
/// Post-sync supervision timeout, in milliseconds.
pub const CONN_SUPERVISION_MS: u32 = 5_000;

/// Burst connection interval, minimum, in 1.25 ms units (15 ms).
pub const FAST_INTERVAL_MIN_UNITS: u16 = 12;
/// Burst connection interval, maximum, in 1.25 ms units (30 ms; meets the iOS rule min + 15 ms <= max).
pub const FAST_INTERVAL_MAX_UNITS: u16 = 24;
/// Burst peripheral latency, in connection events.
pub const FAST_LATENCY: u16 = 0;
/// Writes within [`PACE_BURST_WINDOW_MS`] that count as a burst.
pub const PACE_BURST_WRITES: u8 = 2;
/// The window in which [`PACE_BURST_WRITES`] writes make a burst.
pub const PACE_BURST_WINDOW_MS: u32 = 1_000;
/// With no write for this long, the fast parameters go back to the relaxed ones.
pub const PACE_IDLE_MS: u32 = 15_000;
/// Minimum time between two of our parameter requests on one link.
pub const PACE_MIN_GAP_MS: u32 = 2_000;
/// Refused fast requests after which the node stops asking for them on that link.
pub const PACE_MAX_REFUSALS: u8 = 3;

/// Which connection parameters a link is believed to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// The phone's own parameters (nothing requested yet).
    Phone,
    /// The burst parameters (15-30 ms, latency 0).
    Fast,
    /// The relaxed parameters (15-45 ms, latency 4).
    Relaxed,
}

/// A connection-parameter request the connection task should make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaceRequest {
    /// Ask for the burst parameters.
    Fast,
    /// Ask for the relaxed parameters.
    Relaxed,
}

/// Per-connection pacing: asks for fast parameters while the app writes in bursts and for relaxed
/// ones when it goes quiet. Pure: the caller supplies a millisecond clock (wrapping `u32`) and
/// performs the requests. A request returned is counted as made; report its outcome with
/// [`on_result`](Self::on_result) (or [`on_busy`](Self::on_busy)) before asking for anything
/// else.
///
/// One per connection: each link starts from [`new`](Self::new) (the phone's parameters, no
/// refusals), and dropping the link drops its state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnPace {
    state: Pace,
    /// Start of the current burst window and the writes seen in it.
    burst_start: Option<u32>,
    burst_count: u8,
    last_write: Option<u32>,
    last_request: Option<u32>,
    refusals: u8,
    /// A request held back by the minimum gap.
    deferred: Option<PaceRequest>,
}

impl Default for ConnPace {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnPace {
    /// Pacing for a new connection: the phone's parameters, nothing pending.
    pub const fn new() -> Self {
        Self {
            state: Pace::Phone,
            burst_start: None,
            burst_count: 0,
            last_write: None,
            last_request: None,
            refusals: 0,
            deferred: None,
        }
    }

    /// The parameters the link is believed to use.
    pub const fn state(&self) -> Pace {
        self.state
    }

    fn gap_left(&self, now_ms: u32) -> u32 {
        self.last_request.map_or(0, |t| {
            PACE_MIN_GAP_MS.saturating_sub(now_ms.wrapping_sub(t))
        })
    }

    fn issue(&mut self, req: PaceRequest, now_ms: u32) -> Option<PaceRequest> {
        self.last_request = Some(now_ms);
        self.deferred = None;
        Some(req)
    }

    /// An accepted app write at `now_ms`. A burst asks for the fast parameters (held back until
    /// the minimum gap since our last request has passed).
    pub fn on_write(&mut self, now_ms: u32) -> Option<PaceRequest> {
        self.last_write = Some(now_ms);
        match self.burst_start {
            Some(t) if now_ms.wrapping_sub(t) <= PACE_BURST_WINDOW_MS => {
                self.burst_count = self.burst_count.saturating_add(1);
            }
            _ => {
                self.burst_start = Some(now_ms);
                self.burst_count = 1;
            }
        }
        if self.state == Pace::Fast
            || self.refusals >= PACE_MAX_REFUSALS
            || self.burst_count < PACE_BURST_WRITES
        {
            return None;
        }
        if self.gap_left(now_ms) > 0 {
            self.deferred = Some(PaceRequest::Fast);
            return None;
        }
        self.burst_start = None;
        self.burst_count = 0;
        self.issue(PaceRequest::Fast, now_ms)
    }

    /// The app's initial sync finished. On the phone's own parameters this asks for the relaxed
    /// ones (today's post-sync request); in `Fast` or `Relaxed` there is nothing to do.
    pub fn on_sync_finished(&mut self, now_ms: u32) -> Option<PaceRequest> {
        if self.state != Pace::Phone {
            return None;
        }
        if self.gap_left(now_ms) > 0 {
            self.deferred = Some(PaceRequest::Relaxed);
            return None;
        }
        self.issue(PaceRequest::Relaxed, now_ms)
    }

    /// The link runs on a short supervision timeout (see [`TimeoutAsk`]). Asks for the relaxed
    /// parameters like [`on_sync_finished`](Self::on_sync_finished), but leaves a held-back
    /// request alone: every request of ours carries the long timeout.
    #[cfg(any(feature = "ble-ota", test))]
    pub fn on_short_timeout(&mut self, now_ms: u32) -> Option<PaceRequest> {
        if self.deferred.is_some() {
            return None;
        }
        self.on_sync_finished(now_ms)
    }

    /// Milliseconds from `now_ms` until [`poll`](Self::poll) has something to do; `None` for
    /// never. Drives the connection task's timer.
    pub fn due_ms(&self, now_ms: u32) -> Option<u32> {
        let gap = self.gap_left(now_ms);
        let idle = (self.state == Pace::Fast).then(|| {
            let quiet = self
                .last_write
                .map_or(PACE_IDLE_MS, |t| now_ms.wrapping_sub(t));
            PACE_IDLE_MS.saturating_sub(quiet)
        });
        let deferred = self.deferred.map(|_| 0);
        [idle, deferred]
            .into_iter()
            .flatten()
            .min()
            .map(|d| d.max(gap))
    }

    /// Timer tick: a held-back request whose gap has passed, or the idle fall back to relaxed.
    pub fn poll(&mut self, now_ms: u32) -> Option<PaceRequest> {
        if self.due_ms(now_ms) != Some(0) {
            return None;
        }
        if let Some(req) = self.deferred.take() {
            let recent = self
                .last_write
                .is_some_and(|t| now_ms.wrapping_sub(t) < PACE_IDLE_MS);
            let wanted = match req {
                PaceRequest::Fast => {
                    self.state != Pace::Fast && self.refusals < PACE_MAX_REFUSALS && recent
                }
                PaceRequest::Relaxed => self.state == Pace::Phone,
            };
            return wanted.then(|| self.issue(req, now_ms)).flatten();
        }
        self.issue(PaceRequest::Relaxed, now_ms)
    }

    /// A request returned by this machine could not be started for a passing reason (another
    /// link-layer procedure in progress, a busy controller). It is not a refusal: it is retried
    /// once the minimum gap has passed (a fast one only while the app is still writing).
    pub fn on_busy(&mut self, req: PaceRequest) {
        self.deferred = Some(req);
    }

    /// The outcome of a request returned by this machine. A refused fast request counts toward
    /// [`PACE_MAX_REFUSALS`]; a refused relaxed one is forgotten (the link stays as it is).
    pub fn on_result(&mut self, req: PaceRequest, ok: bool) {
        match (req, ok) {
            (PaceRequest::Fast, true) => self.state = Pace::Fast,
            (PaceRequest::Fast, false) => self.refusals = self.refusals.saturating_add(1),
            (PaceRequest::Relaxed, _) => self.state = Pace::Relaxed,
        }
    }
}

/// A supervision timeout below this is too short for the update service's links.
#[cfg(any(feature = "ble-ota", test))]
pub const SHORT_SUPERVISION_MS: u64 = 2_000;
/// How long a link must have been settled (authenticated, no pairing and no Service Changed
/// under way) before its short supervision timeout is acted on.
#[cfg(any(feature = "ble-ota", test))]
pub const TIMEOUT_ASK_DELAY_MS: u32 = 1_500;

/// Decides when a link on a short supervision timeout gets its one request for a longer one.
/// Pure, on the same clock as [`ConnPace`], which makes the request
/// ([`ConnPace::on_short_timeout`]). One per connection.
///
/// A central may also shorten the timeout later (it reads the preferred parameters after
/// connecting), so the link is watched until the request was used up.
///
/// An earlier parameter request of ours that went through counts as the one ask, because every one
/// carries the long timeout: the ask is then used up without another request going out. After a
/// request that failed, the ask still goes out when it is due.
#[cfg(any(feature = "ble-ota", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimeoutAsk {
    /// When the request is due.
    at: Option<u32>,
    /// The one request was used.
    done: bool,
}

#[cfg(any(feature = "ble-ota", test))]
impl TimeoutAsk {
    /// For a new connection: nothing due.
    pub const fn new() -> Self {
        Self {
            at: None,
            done: false,
        }
    }

    /// The link's state now: `settled` as in [`TIMEOUT_ASK_DELAY_MS`], and its supervision
    /// timeout (0 when the stack does not know it, which counts as short).
    pub fn update(&mut self, now_ms: u32, settled: bool, supervision_ms: u64) {
        if self.done || !settled || supervision_ms >= SHORT_SUPERVISION_MS {
            self.at = None;
        } else if self.at.is_none() {
            self.at = Some(now_ms.wrapping_add(TIMEOUT_ASK_DELAY_MS));
        }
    }

    /// Milliseconds from `now_ms` until the request is due; `None` for never.
    pub fn due_ms(&self, now_ms: u32) -> Option<u32> {
        // A due time that has passed is "behind" the clock: more than the delay ahead of it.
        self.at.map(|at| match at.wrapping_sub(now_ms) {
            left if left <= TIMEOUT_ASK_DELAY_MS => left,
            _ => 0,
        })
    }

    /// True once per connection, when the request is due.
    pub fn take(&mut self, now_ms: u32) -> bool {
        let due = self.due_ms(now_ms) == Some(0);
        if due {
            self.at = None;
            self.done = true;
        }
        due
    }
}

impl BleShared {
    /// Empty shared state.
    pub const fn new() -> Self {
        Self {
            rx: Channel::new(),
            tx: Channel::new(),
            link_up: AtomicBool::new(false),
            events: Channel::new(),
            name: Mutex::new(RefCell::new(DeviceName::EMPTY)),
            name_changed: Signal::new(),
            disconnect: Signal::new(),
            factory_reset: Signal::new(),
            pairing_until_ms: AtomicU32::new(0),
            disabled: AtomicBool::new(false),
            enabled_changed: Signal::new(),
            params_armed: AtomicBool::new(false),
            #[cfg(any(feature = "ble", test))]
            conn_params: Signal::new(),
            dfu_request: AtomicBool::new(false),
        }
    }

    /// Consumes a buttonless DFU request: true once after the BLE task asked for it. The mesh
    /// task polls this after every step and reboots into the bootloader's BLE DFU mode. Always
    /// false in an image without the DFU service.
    pub fn take_dfu_request(&self) -> bool {
        self.dfu_request.swap(false, Ordering::AcqRel)
    }

    /// Asks the mesh task for the reboot into the bootloader's BLE DFU mode and wakes it.
    #[cfg(any(feature = "ble-dfu", test))]
    pub(crate) fn request_dfu(&self) {
        self.dfu_request.store(true, Ordering::Release);
        MESH.raise(MeshEvent::TIMER);
    }

    /// The app's initial sync finished: asks the connection task to request the post-sync
    /// connection parameters, once per connection. Ignored with no link up, and after the
    /// request was made.
    pub fn sync_finished(&self) {
        if self.link_up.load(Ordering::Acquire) && self.params_armed.load(Ordering::Acquire) {
            #[cfg(any(feature = "ble", test))]
            self.conn_params.signal(());
        }
    }

    /// Consumes the request: true exactly once per connection, after
    /// [`sync_finished`](Self::sync_finished) on a live link.
    #[cfg(any(feature = "ble", test))]
    pub(crate) fn take_conn_params_request(&self) -> bool {
        self.link_up.load(Ordering::Acquire) && self.params_armed.swap(false, Ordering::AcqRel)
    }

    /// Whether BLE is switched on.
    pub fn is_enabled(&self) -> bool {
        !self.disabled.load(Ordering::Acquire)
    }

    /// Switches BLE on or off. Off drops a live link and stops advertising; on starts advertising
    /// again. A bonded phone stays bonded.
    pub fn set_enabled(&self, on: bool) {
        if self.disabled.swap(!on, Ordering::AcqRel) == !on {
            return;
        }
        if !on {
            self.disconnect.signal(());
        }
        self.enabled_changed.signal(());
    }

    /// Returns once BLE is off (at once if it is).
    #[cfg(any(feature = "ble", test))]
    pub(crate) async fn wait_disabled(&self) {
        while self.is_enabled() {
            self.enabled_changed.wait().await;
        }
    }

    /// Returns once BLE is on (at once if it is).
    #[cfg(any(feature = "ble", test))]
    pub(crate) async fn wait_enabled(&self) {
        while !self.is_enabled() {
            self.enabled_changed.wait().await;
        }
    }

    /// The passkey is being displayed for `window_ms` (the BLE task calls this).
    pub fn pairing_started(&self, window_ms: u32) {
        let now = embassy_time::Instant::now().as_millis() as u32;
        self.pairing_started_at(now, window_ms);
    }

    /// [`pairing_started`](Self::pairing_started) with an explicit clock reading.
    pub fn pairing_started_at(&self, now_ms: u32, window_ms: u32) {
        self.pairing_until_ms
            .store(now_ms.wrapping_add(window_ms) | 1, Ordering::Release);
    }

    /// The pairing ended (completed, failed or the link dropped).
    pub fn pairing_ended(&self) {
        self.pairing_until_ms.store(0, Ordering::Release);
    }

    /// Whether a pairing is displaying the passkey now (`now_ms` as in `pairing_started`).
    pub fn pairing_active(&self, now_ms: u32) -> bool {
        let until = self.pairing_until_ms.load(Ordering::Acquire);
        until != 0 && (until.wrapping_sub(now_ms) as i32) > 0
    }

    /// Publishes a new advertised name; advertising restarts with it when idle.
    pub fn set_name(&self, name: DeviceName) {
        let changed = self.name.lock(|n| {
            let mut n = n.borrow_mut();
            let changed = *n != name;
            *n = name;
            changed
        });
        if changed {
            self.name_changed.signal(());
        }
    }

    /// The advertised name.
    pub fn name(&self) -> DeviceName {
        self.name.lock(|n| *n.borrow())
    }

    /// Asks the BLE task to disconnect, clear the stack's bonds and erase the store.
    pub fn request_factory_reset(&self) {
        self.factory_reset.signal(());
    }

    /// Records a change of the link state: edges raise one [`LinkEvent`] and wake the mesh task.
    /// Going down also drops queued frames, so a new phone never sees the old one's traffic.
    pub fn publish_link(&self, up: bool) {
        if self.link_up.swap(up, Ordering::AcqRel) == up {
            return;
        }
        // A new link wants its parameters requested once; a dropped one wants nothing.
        self.params_armed.store(up, Ordering::Release);
        #[cfg(any(feature = "ble", test))]
        self.conn_params.reset();
        if !up {
            self.tx.clear();
            self.rx.clear();
        }
        // A full queue loses the event; the aggregate link derives its edges from the state.
        let _ = self.events.try_send(if up {
            LinkEvent::Connected
        } else {
            LinkEvent::Disconnected
        });
        MESH.raise(MeshEvent::LINK_RX);
    }

    /// One write to the RX characteristic is one frame: queues it for the mesh task.
    pub fn accept_write(&self, offset: usize, data: &[u8]) -> WriteVerdict {
        if offset != 0 || data.is_empty() {
            return WriteVerdict::InvalidLength;
        }
        let Ok(frame) = Frame::from_slice(data) else {
            return WriteVerdict::InvalidLength;
        };
        crate::log::frame_log(data[0], data.len());
        if self.rx.try_send(frame).is_ok() {
            MESH.raise(MeshEvent::LINK_RX);
            WriteVerdict::Accepted
        } else {
            WriteVerdict::QueueFull
        }
    }
}

impl Default for BleShared {
    fn default() -> Self {
        Self::new()
    }
}

/// The companion link over BLE. Connected means encrypted and authenticated with the TX CCCD on.
#[derive(Clone, Copy)]
pub struct BleLink(pub &'static BleShared);

impl CompanionLink for BleLink {
    fn is_connected(&self) -> bool {
        self.0.link_up.load(Ordering::Acquire)
    }

    fn is_write_busy(&self) -> bool {
        self.is_connected() && self.0.tx.is_full()
    }

    /// Without a phone the frame is discarded (nobody to wait for, and a stale frame must not
    /// reach the next phone). An empty frame writes nothing.
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        if frame.is_empty() || !self.is_connected() {
            return Ok(());
        }
        let Ok(f) = Frame::from_slice(frame) else {
            log::warn!("ble tx: frame of {} bytes dropped", frame.len());
            return Ok(());
        };
        crate::log::frame_log(frame[0], frame.len());
        self.0.tx.try_send(f).map_err(|_| LinkBusy)
    }

    fn try_recv(&mut self) -> Option<Frame> {
        self.0.rx.try_receive().ok()
    }

    fn take_event(&mut self) -> Option<LinkEvent> {
        self.0.events.try_receive().ok()
    }

    fn sync_finished(&mut self) {
        self.0.sync_finished();
    }
}

/// Pairing passkey and advertised name, from the prefs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BleParams {
    /// The static passkey. Never logged, so `Debug` leaves it out.
    pub passkey: u32,
    /// The advertised name.
    pub name: DeviceName,
}

impl fmt::Debug for BleParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BleParams")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Derives [`BleParams`] from the prefs: PIN 0 means 123456; the name is `ble.name` as set, else
/// `"MeshCore-"` + node name, with `:` and `;` replaced by `-` and non-ASCII dropped.
///
/// A PIN that is not six digits (see [`pin_is_valid`]) cannot be a passkey (a short one would be
/// trivially guessable); it also gives 123456, as ZephCore's default.
pub fn ble_params(prefs: &NodePrefs) -> BleParams {
    let passkey = match prefs.ble_pin {
        p if p == 0 || !pin_is_valid(p) => DEFAULT_PASSKEY,
        p => p,
    };
    let node = &prefs.node_name;
    let end = node.iter().position(|&b| b == 0).unwrap_or(node.len());
    let custom = &prefs.ble_name;
    let custom_end = custom.iter().position(|&b| b == 0).unwrap_or(custom.len());
    BleParams {
        passkey,
        // `ble.name` wins, with no prefix (MeshCore 1.19).
        name: if custom_end > 0 {
            DeviceName::custom(&custom[..custom_end])
        } else {
            DeviceName::new(&node[..end])
        },
    }
}

#[cfg(test)]
mod tests {
    use std::boxed::Box;

    use meshcore::consts::MAX_FRAME_SIZE;

    use super::*;

    fn shared() -> &'static BleShared {
        Box::leak(Box::new(BleShared::new()))
    }

    fn prefs(name: &[u8], pin: u32) -> NodePrefs {
        let mut node_name = [0; 32];
        node_name[..name.len()].copy_from_slice(name);
        NodePrefs {
            node_name,
            ble_pin: pin,
            ..NodePrefs::default()
        }
    }

    #[test]
    fn device_information_matches_zephcore_meaning() {
        let info = DeviceInformation::new("XIAO nRF52840");
        assert_eq!(info.model, "XIAO nRF52840");
        assert_eq!(info.manufacturer, "EmberMesh");
        // The same string the device query reports, as ZephCore does.
        assert_eq!(info.firmware_revision, embermesh::version::FIRMWARE_VERSION);
        assert_eq!(info.software_revision, "Embassy");
    }

    #[test]
    fn gap_name_writes_are_checked_as_zephyr_does() {
        assert_eq!(gap_name_write_verdict(0, 0), NameWrite::Ignore);
        assert_eq!(
            gap_name_write_verdict(0, GAP_NAME_WRITE_MAX),
            NameWrite::Ignore
        );
        assert_eq!(
            gap_name_write_verdict(0, GAP_NAME_WRITE_MAX + 1),
            NameWrite::InvalidLength
        );
        assert_eq!(gap_name_write_verdict(1, 1), NameWrite::InvalidOffset);
        // The offset is checked first, as in Zephyr's `write_name`.
        assert_eq!(
            gap_name_write_verdict(1, GAP_NAME_WRITE_MAX + 1),
            NameWrite::InvalidOffset
        );
    }

    #[test]
    fn table_tag_is_the_low_word_and_never_zero() {
        assert_eq!(
            table_tag(0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF01),
            0xDDEE_FF01
        );
        assert_eq!(table_tag(0xFFFF_FFFF_0000_0000), 1);
        assert_eq!(table_tag(0), 1);
        assert_eq!(table_tag(u128::MAX), u32::MAX);
    }

    #[test]
    fn cccd_indicate_bit() {
        assert!(cccd_indicates([0x02, 0x00]));
        assert!(cccd_indicates([0x03, 0x00]));
        assert!(!cccd_indicates([0x01, 0x00]));
        assert!(!cccd_indicates([0x00, 0x02]));
    }

    #[test]
    fn service_changed_only_for_a_subscribed_peer_with_another_table() {
        let seen = |table_tag| PeerGatt {
            service_changed: true,
            table_tag,
        };
        assert!(service_changed_due(seen(7), 9, true));
        // A bond from an older image: table unknown.
        assert!(service_changed_due(seen(0), 9, true));
        assert!(!service_changed_due(seen(9), 9, true));
        // Not subscribed: nothing is sent, and the peer stays due.
        assert!(!service_changed_due(seen(7), 9, false));
        assert_eq!(SC_RANGE_ALL, [0x01, 0x00, 0xFF, 0xFF]);
    }

    fn gatt(service_changed: bool, table_tag: u32) -> PeerGatt {
        PeerGatt {
            service_changed,
            table_tag,
        }
    }

    #[test]
    fn reconnect_without_a_stored_bond_does_nothing() {
        assert_eq!(reconnect_plan(None, 9, true), None);
    }

    #[test]
    fn reconnect_trusts_the_stored_subscription() {
        // Stored on, link off (after a reboot): restore it, and Service Changed is due.
        assert_eq!(
            reconnect_plan(Some(gatt(true, 7)), 9, false),
            Some(ReconnectPlan {
                cccd: Some([0x02, 0x00]),
                schedule: true
            })
        );
        // Stored off, link on (written before encryption, by anyone): cleared, nothing due.
        assert_eq!(
            reconnect_plan(Some(gatt(false, 7)), 9, true),
            Some(ReconnectPlan {
                cccd: Some([0x00, 0x00]),
                schedule: false
            })
        );
        // Both on, table current: nothing to write or send.
        assert_eq!(
            reconnect_plan(Some(gatt(true, 9)), 9, true),
            Some(ReconnectPlan {
                cccd: None,
                schedule: false
            })
        );
        // Both off, table stale: nothing until the phone subscribes.
        assert_eq!(
            reconnect_plan(Some(gatt(false, 0)), 9, false),
            Some(ReconnectPlan {
                cccd: None,
                schedule: false
            })
        );
        // Both on, table stale (a bond from an older image): due.
        assert_eq!(
            reconnect_plan(Some(gatt(true, 0)), 9, true),
            Some(ReconnectPlan {
                cccd: None,
                schedule: true
            })
        );
    }

    fn id(n: u8) -> PeerId {
        PeerId {
            addr_kind: 0,
            addr: [n; 6],
        }
    }

    #[test]
    fn service_changed_timeouts_give_up_per_peer() {
        let mut t = ScAttempts::new();
        assert!(!t.timed_out(id(1)));
        assert!(!t.timed_out(id(2)));
        assert!(!t.timed_out(id(1)));
        assert!(t.timed_out(id(1)));
        // The count restarts after giving up, and a confirmation clears it.
        assert!(!t.timed_out(id(1)));
        t.confirmed(id(1));
        assert!(!t.timed_out(id(1)));
        assert!(!t.timed_out(id(1)));
        assert!(t.timed_out(id(1)));
        // Many peers: the oldest entry is forgotten, never a panic.
        for n in 10..30u8 {
            assert!(!t.timed_out(id(n)));
        }
    }

    #[test]
    fn service_changed_saves_are_capped_per_peer_per_boot() {
        let mut t = ScAttempts::new();
        for _ in 0..SC_MAX_SAVES {
            assert!(t.may_save(id(1)));
        }
        // A peer reconnecting in a loop: no more saves this boot.
        for _ in 0..100 {
            assert!(!t.may_save(id(1)));
        }
        // Another peer has its own budget; timeouts do not use it.
        assert!(!t.timed_out(id(2)));
        assert!(t.may_save(id(2)));
    }

    #[test]
    fn conn_params_requested_once_per_connection() {
        let s = shared();
        // No link: nothing to request.
        s.sync_finished();
        assert!(!s.conn_params.signaled());
        assert!(!s.take_conn_params_request());
        s.publish_link(true);
        s.sync_finished();
        assert!(s.conn_params.signaled());
        assert!(s.take_conn_params_request());
        // Further syncs on the same connection request nothing.
        s.conn_params.reset();
        s.sync_finished();
        assert!(!s.conn_params.signaled());
        assert!(!s.take_conn_params_request());
        // A new connection arms again; a stale signal does not survive the drop.
        s.publish_link(false);
        s.publish_link(true);
        assert!(!s.conn_params.signaled());
        s.sync_finished();
        assert!(s.take_conn_params_request());
        // A drop between the signal and the take cancels it.
        s.publish_link(false);
        assert!(!s.take_conn_params_request());
    }

    /// A burst at `t` and `t + 100` whose fast request the phone refused.
    fn fast_refused(p: &mut ConnPace, t: u32) {
        assert_eq!(p.on_write(t), None);
        assert_eq!(p.on_write(t + 100), Some(PaceRequest::Fast));
        p.on_result(PaceRequest::Fast, false);
        assert_eq!(p.state(), Pace::Phone);
    }

    fn fast(p: &mut ConnPace, t: u32) {
        assert_eq!(p.on_write(t), None);
        assert_eq!(p.on_write(t + 100), Some(PaceRequest::Fast));
        p.on_result(PaceRequest::Fast, true);
        assert_eq!(p.state(), Pace::Fast);
    }

    #[test]
    fn pace_burst_asks_for_fast() {
        let mut p = ConnPace::new();
        assert_eq!(p.state(), Pace::Phone);
        fast(&mut p, 10);
        // More writes while fast change nothing and keep the idle timer moving.
        assert_eq!(p.on_write(500), None);
        assert_eq!(p.due_ms(500), Some(PACE_IDLE_MS));
    }

    #[test]
    fn pace_single_write_or_slow_writes_stay_put() {
        let mut p = ConnPace::new();
        assert_eq!(p.on_write(0), None);
        assert_eq!(p.due_ms(0), None);
        // Past the window the count restarts.
        assert_eq!(p.on_write(PACE_BURST_WINDOW_MS + 1), None);
        assert_eq!(p.on_write(2 * PACE_BURST_WINDOW_MS + 5), None);
        assert_eq!(p.state(), Pace::Phone);
    }

    #[test]
    fn pace_idle_falls_back_to_relaxed() {
        let mut p = ConnPace::new();
        fast(&mut p, 0);
        assert_eq!(p.poll(100 + PACE_IDLE_MS - 1), None);
        assert_eq!(p.due_ms(100 + PACE_IDLE_MS - 1), Some(1));
        assert_eq!(p.poll(100 + PACE_IDLE_MS), Some(PaceRequest::Relaxed));
        p.on_result(PaceRequest::Relaxed, true);
        assert_eq!(p.state(), Pace::Relaxed);
        assert_eq!(p.due_ms(100 + PACE_IDLE_MS), None);
        // A new burst goes fast again once the gap has passed.
        let t = 100 + PACE_IDLE_MS + PACE_MIN_GAP_MS;
        assert_eq!(p.on_write(t), None);
        assert_eq!(p.on_write(t + 1), Some(PaceRequest::Fast));
    }

    #[test]
    fn pace_min_gap_defers_the_request() {
        let mut p = ConnPace::new();
        // A sync-finished request, then a burst right after it.
        assert_eq!(p.on_sync_finished(0), Some(PaceRequest::Relaxed));
        p.on_result(PaceRequest::Relaxed, true);
        assert_eq!(p.on_write(100), None);
        assert_eq!(p.on_write(200), None);
        assert_eq!(p.due_ms(200), Some(PACE_MIN_GAP_MS - 200));
        assert_eq!(p.poll(PACE_MIN_GAP_MS - 1), None);
        assert_eq!(p.poll(PACE_MIN_GAP_MS), Some(PaceRequest::Fast));
        // Held back, then the app went quiet: dropped.
        let mut q = ConnPace::new();
        assert_eq!(q.on_sync_finished(0), Some(PaceRequest::Relaxed));
        q.on_result(PaceRequest::Relaxed, true);
        q.on_write(10);
        q.on_write(20);
        let late = PACE_IDLE_MS + 100;
        assert_eq!(q.poll(late), None);
        assert_eq!(q.due_ms(late), None);
    }

    #[test]
    fn pace_stops_asking_after_refusals() {
        let mut p = ConnPace::new();
        let mut t = 0;
        for _ in 0..PACE_MAX_REFUSALS {
            assert_eq!(p.on_write(t), None);
            assert_eq!(p.on_write(t + 1), Some(PaceRequest::Fast));
            p.on_result(PaceRequest::Fast, false);
            assert_eq!(p.state(), Pace::Phone);
            t += PACE_MIN_GAP_MS + 10;
        }
        assert_eq!(p.on_write(t), None);
        assert_eq!(p.on_write(t + 1), None);
        assert_eq!(p.due_ms(t + 1), None);
    }

    #[test]
    fn pace_sync_finished_by_state() {
        let mut p = ConnPace::new();
        assert_eq!(p.on_sync_finished(5), Some(PaceRequest::Relaxed));
        p.on_result(PaceRequest::Relaxed, true);
        assert_eq!(p.on_sync_finished(10_000), None);
        let mut f = ConnPace::new();
        fast(&mut f, 0);
        assert_eq!(f.on_sync_finished(5_000), None);
        assert_eq!(f.state(), Pace::Fast);
        // A refused relaxed request is forgotten, not retried.
        let mut r = ConnPace::new();
        assert_eq!(r.on_sync_finished(0), Some(PaceRequest::Relaxed));
        r.on_result(PaceRequest::Relaxed, false);
        assert_eq!(r.due_ms(10), None);
    }

    #[test]
    fn pace_sync_finished_in_the_gap_is_deferred_and_consumed() {
        let mut p = ConnPace::new();
        // A refused fast request leaves the link on the phone's parameters and starts the gap.
        fast_refused(&mut p, 0);
        assert_eq!(p.on_sync_finished(500), None);
        assert_eq!(p.due_ms(500), Some(100 + PACE_MIN_GAP_MS - 500));
        assert_eq!(p.poll(PACE_MIN_GAP_MS + 99), None);
        assert_eq!(p.poll(PACE_MIN_GAP_MS + 100), Some(PaceRequest::Relaxed));
        p.on_result(PaceRequest::Relaxed, true);
        assert_eq!(p.state(), Pace::Relaxed);
        // Consumed: nothing more is due or returned.
        assert_eq!(p.due_ms(PACE_MIN_GAP_MS + 100), None);
        assert_eq!(p.poll(10 * PACE_MIN_GAP_MS), None);
    }

    #[test]
    fn pace_deferred_relaxed_then_a_burst_goes_fast() {
        let mut p = ConnPace::new();
        fast_refused(&mut p, 0);
        assert_eq!(p.on_sync_finished(300), None);
        // The app writes in a burst before the gap is over: the burst wins.
        assert_eq!(p.on_write(400), None);
        assert_eq!(p.on_write(500), None);
        let gap_end = 100 + PACE_MIN_GAP_MS;
        assert_eq!(p.poll(gap_end), Some(PaceRequest::Fast));
        p.on_result(PaceRequest::Fast, true);
        assert_eq!(p.state(), Pace::Fast);
        // The deferred request is gone: next is the idle fall back.
        assert_eq!(p.due_ms(gap_end), Some(PACE_IDLE_MS - (gap_end - 500)));
        assert_eq!(p.poll(gap_end + 1), None);
    }

    #[test]
    fn pace_deferred_fast_then_sync_finished_asks_relaxed() {
        let mut p = ConnPace::new();
        fast_refused(&mut p, 0);
        // A second burst inside the gap is held back...
        assert_eq!(p.on_write(300), None);
        assert_eq!(p.on_write(400), None);
        assert_eq!(p.due_ms(400), Some(100 + PACE_MIN_GAP_MS - 400));
        // ...then the sync finishes: the relaxed request replaces it.
        assert_eq!(p.on_sync_finished(600), None);
        let gap_end = 100 + PACE_MIN_GAP_MS;
        assert_eq!(p.poll(gap_end), Some(PaceRequest::Relaxed));
        p.on_result(PaceRequest::Relaxed, true);
        assert_eq!(p.due_ms(gap_end), None);
        assert_eq!(p.poll(gap_end + PACE_MIN_GAP_MS), None);
    }

    #[test]
    fn pace_busy_is_retried_not_counted() {
        let mut p = ConnPace::new();
        for i in 0..2 * u32::from(PACE_MAX_REFUSALS) {
            let t = i * (PACE_MIN_GAP_MS + 10);
            if i == 0 {
                assert_eq!(p.on_write(t), None);
                assert_eq!(p.on_write(t + 1), Some(PaceRequest::Fast));
            } else {
                // The app keeps writing; the retry comes from the timer.
                assert_eq!(p.on_write(t), None);
                assert_eq!(p.poll(t), Some(PaceRequest::Fast), "retry {i}");
            }
            p.on_busy(PaceRequest::Fast);
            assert_eq!(p.state(), Pace::Phone);
        }
        // Never counted as refusals: an accepted retry still goes fast.
        let t = 2 * u32::from(PACE_MAX_REFUSALS) * (PACE_MIN_GAP_MS + 10);
        assert_eq!(p.on_write(t), None);
        assert_eq!(p.poll(t), Some(PaceRequest::Fast));
        p.on_result(PaceRequest::Fast, true);
        assert_eq!(p.state(), Pace::Fast);
        // A busy relaxed request is retried after the gap too.
        let mut r = ConnPace::new();
        assert_eq!(r.on_sync_finished(0), Some(PaceRequest::Relaxed));
        r.on_busy(PaceRequest::Relaxed);
        assert_eq!(r.due_ms(0), Some(PACE_MIN_GAP_MS));
        assert_eq!(r.poll(PACE_MIN_GAP_MS), Some(PaceRequest::Relaxed));
    }

    #[test]
    fn ppcp_timeout_is_zephcores_without_the_update_service() {
        let ppcp = (
            PPCP_MIN_INTERVAL_UNITS,
            PPCP_MAX_INTERVAL_UNITS,
            PPCP_LATENCY,
            PPCP_TIMEOUT_UNITS,
        );
        #[cfg(not(feature = "ble-ota"))]
        assert_eq!(ppcp, (24, 40, 0, 42));
        #[cfg(feature = "ble-ota")]
        assert_eq!(ppcp, (24, 40, 0, 500));
    }

    #[test]
    fn a_short_timeout_is_due_once_after_the_link_settled() {
        let mut a = TimeoutAsk::new();
        a.update(0, false, 420);
        assert_eq!(a.due_ms(0), None);
        a.update(100, true, 420);
        assert_eq!(a.due_ms(100), Some(TIMEOUT_ASK_DELAY_MS));
        // Later updates do not move it.
        a.update(900, true, 420);
        let at = 100 + TIMEOUT_ASK_DELAY_MS;
        assert!(!a.take(at - 1));
        assert_eq!(a.due_ms(at + 700), Some(0));
        assert!(a.take(at + 700));
        // Used up, whatever became of the request.
        a.update(at + 800, true, 420);
        assert_eq!(a.due_ms(at + 60_000), None);
        assert!(!a.take(at + 60_000));
    }

    #[test]
    fn a_pairing_or_service_changed_restarts_the_wait() {
        let mut a = TimeoutAsk::new();
        a.update(0, true, 420);
        a.update(1_000, false, 420);
        assert!(!a.take(TIMEOUT_ASK_DELAY_MS));
        a.update(6_000, true, 420);
        assert_eq!(a.due_ms(6_000), Some(TIMEOUT_ASK_DELAY_MS));
    }

    #[test]
    fn only_a_timeout_below_two_seconds_is_short() {
        for (ms, short) in [(0, true), (1_999, true), (2_000, false), (5_000, false)] {
            let mut a = TimeoutAsk::new();
            a.update(0, true, ms);
            assert_eq!(a.due_ms(0).is_some(), short, "{ms} ms");
        }
        // Long at first, shortened by the central later; long again before it is due.
        let mut a = TimeoutAsk::new();
        a.update(0, true, 5_000);
        a.update(9_000, true, 420);
        assert_eq!(a.due_ms(9_000), Some(TIMEOUT_ASK_DELAY_MS));
        a.update(9_500, true, 5_000);
        assert!(!a.take(9_000 + TIMEOUT_ASK_DELAY_MS));
    }

    #[test]
    fn the_short_timeout_wait_survives_the_clock_wrapping() {
        let mut a = TimeoutAsk::new();
        let t = u32::MAX - 10;
        a.update(t, true, 420);
        assert_eq!(a.due_ms(u32::MAX), Some(TIMEOUT_ASK_DELAY_MS - 10));
        assert!(a.take(t.wrapping_add(TIMEOUT_ASK_DELAY_MS)));
    }

    #[test]
    fn pace_short_timeout_asks_relaxed_and_a_burst_still_goes_fast() {
        for ok in [true, false] {
            let mut p = ConnPace::new();
            assert_eq!(p.on_short_timeout(0), Some(PaceRequest::Relaxed));
            p.on_result(PaceRequest::Relaxed, ok);
            // No repeat, not after a refusal and not when the sync finishes.
            assert_eq!(p.due_ms(60_000), None);
            assert_eq!(p.on_sync_finished(60_000), None);
            // An upload still gets the fast parameters.
            fast(&mut p, 61_000);
        }
    }

    #[test]
    fn pace_short_timeout_keeps_the_gap_and_the_busy_retry() {
        let mut p = ConnPace::new();
        fast_refused(&mut p, 0);
        assert_eq!(p.on_short_timeout(500), None);
        assert_eq!(p.poll(PACE_MIN_GAP_MS + 99), None);
        let t = PACE_MIN_GAP_MS + 100;
        assert_eq!(p.poll(t), Some(PaceRequest::Relaxed));
        p.on_busy(PaceRequest::Relaxed);
        assert_eq!(p.poll(t + PACE_MIN_GAP_MS - 1), None);
        assert_eq!(p.poll(t + PACE_MIN_GAP_MS), Some(PaceRequest::Relaxed));
    }

    #[test]
    fn pace_short_timeout_leaves_other_requests_alone() {
        // Already fast, or already relaxed: those requests carried the long timeout.
        let mut p = ConnPace::new();
        fast(&mut p, 0);
        assert_eq!(p.on_short_timeout(5_000), None);
        assert_eq!(p.state(), Pace::Fast);
        let mut r = ConnPace::new();
        assert_eq!(r.on_sync_finished(0), Some(PaceRequest::Relaxed));
        r.on_result(PaceRequest::Relaxed, true);
        assert_eq!(r.on_short_timeout(5_000), None);
        assert_eq!(r.due_ms(5_000), None);
        // A held-back fast request stays the next one.
        let mut q = ConnPace::new();
        fast_refused(&mut q, 0);
        assert_eq!(q.on_write(300), None);
        assert_eq!(q.on_write(400), None);
        assert_eq!(q.on_short_timeout(500), None);
        assert_eq!(q.poll(PACE_MIN_GAP_MS + 100), Some(PaceRequest::Fast));
    }

    #[test]
    fn pace_new_connection_starts_clean() {
        // The connection task makes one per link (`ConnPace::new()` in `serve_connection`), so
        // nothing of an earlier link (state, refusals, a held request) carries over.
        let p = ConnPace::new();
        assert_eq!(p, ConnPace::default());
        assert_eq!(p.state(), Pace::Phone);
        assert_eq!(p.due_ms(0), None);
        let mut q = ConnPace::new();
        assert_eq!(q.on_write(0), None);
        assert_eq!(q.on_write(1), Some(PaceRequest::Fast));
    }

    #[test]
    fn pace_clock_wraps() {
        let mut p = ConnPace::new();
        let t = u32::MAX - 50;
        assert_eq!(p.on_write(t), None);
        assert_eq!(p.on_write(t.wrapping_add(100)), Some(PaceRequest::Fast));
        p.on_result(PaceRequest::Fast, true);
        let end = t.wrapping_add(100 + PACE_IDLE_MS);
        assert_eq!(p.poll(end), Some(PaceRequest::Relaxed));
    }

    #[test]
    fn ble_link_forwards_sync_finished() {
        let s = shared();
        let mut l = BleLink(s);
        s.publish_link(true);
        l.sync_finished();
        assert!(s.conn_params.signaled());
    }

    #[test]
    fn enable_switch_defaults_on_and_wakes_waiters() {
        use embassy_futures::block_on;
        use embassy_futures::select::{Either, select};
        let s = BleShared::new();
        assert!(s.is_enabled());
        block_on(s.wait_enabled());
        s.set_enabled(true); // no change, no signal
        s.set_enabled(false);
        assert!(!s.is_enabled());
        assert!(s.disconnect.signaled(), "turning off drops the link");
        block_on(s.wait_disabled());
        // Waiting for on blocks until it is switched on.
        assert!(matches!(
            block_on(select(s.wait_enabled(), core::future::ready(()))),
            Either::Second(())
        ));
        s.set_enabled(true);
        block_on(s.wait_enabled());
        assert!(s.is_enabled());
        // Turning on does not raise a disconnect.
        s.disconnect.reset();
        s.set_enabled(false);
        s.disconnect.reset();
        s.set_enabled(true);
        assert!(!s.disconnect.signaled());
    }

    #[test]
    fn pairing_window_opens_expires_and_closes() {
        let s = BleShared::new();
        assert!(!s.pairing_active(0));
        s.pairing_started_at(1000, 30_000);
        assert!(s.pairing_active(1000) && s.pairing_active(30_900));
        assert!(!s.pairing_active(31_100), "expired");
        s.pairing_started_at(1000, 30_000);
        s.pairing_ended();
        assert!(!s.pairing_active(1001));
        // The 32-bit clock wraps without losing the window.
        s.pairing_started_at(u32::MAX - 10, 100);
        assert!(s.pairing_active(5) && !s.pairing_active(200));
    }

    #[test]
    fn name_prefixes_node_name() {
        assert_eq!(DeviceName::new(b"A1B2C3D4").as_str(), "MeshCore-A1B2C3D4");
    }

    #[test]
    fn empty_node_name_falls_back() {
        assert_eq!(DeviceName::new(b"").as_str(), "MeshCore");
    }

    #[test]
    fn name_replaces_colon_and_semicolon() {
        assert_eq!(DeviceName::new(b"a:b;c").as_str(), "MeshCore-a-b-c");
    }

    #[test]
    fn name_drops_control_and_non_ascii_bytes() {
        assert_eq!(
            DeviceName::new("caf\u{e9}\tX\u{7f}".as_bytes()).as_str(),
            "MeshCore-cafX"
        );
        assert_eq!(DeviceName::new(&[0xFF, 0xFE]).as_str(), "MeshCore-");
    }

    #[test]
    fn name_is_cut_at_28_bytes_before_sanitising() {
        let name = DeviceName::new(b"0123456789012345678901234567890");
        assert_eq!(name.as_str(), "MeshCore-0123456789012345678");
        assert_eq!(name.as_bytes().len(), DEVICE_NAME_MAX);
        // Exactly 28 stays.
        assert_eq!(DeviceName::new(b"0123456789012345678").as_bytes().len(), 28);
        // A multi-byte character split by the cut is dropped.
        assert_eq!(
            DeviceName::new("012345678901234567\u{e9}".as_bytes()).as_str(),
            "MeshCore-012345678901234567"
        );
    }

    #[test]
    fn empty_name_placeholder_is_empty() {
        assert_eq!(DeviceName::EMPTY.as_str(), "");
        assert_eq!(std::format!("{}", DeviceName::new(b"x")), "MeshCore-x");
    }

    #[test]
    fn params_default_passkey_and_name() {
        let p = ble_params(&prefs(b"Node", 0));
        assert_eq!(p.passkey, 123_456);
        assert_eq!(p.name.as_str(), "MeshCore-Node");
        assert_eq!(ble_params(&prefs(b"", 0)).name.as_str(), "MeshCore");
    }

    #[test]
    fn a_custom_ble_name_is_advertised_without_the_prefix() {
        let mut p = prefs(b"Node", 0);
        p.ble_name[..8].copy_from_slice(b"My:Radio");
        assert_eq!(ble_params(&p).name.as_str(), "My-Radio");
        assert_eq!(DeviceName::custom(b"x").as_str(), "x");
        // Longer than the advertised name: cut, as the default name is.
        let long = DeviceName::custom(&[b'a'; 31]);
        assert_eq!(long.as_bytes().len(), DEVICE_NAME_MAX);
        // Cleared: back to the prefix and the node name.
        p.ble_name = [0; 32];
        assert_eq!(ble_params(&p).name.as_str(), "MeshCore-Node");
    }

    #[test]
    fn params_keep_a_valid_pin_and_replace_an_invalid_one() {
        assert_eq!(ble_params(&prefs(b"n", 654_321)).passkey, 654_321);
        assert_eq!(ble_params(&prefs(b"n", 100_000)).passkey, 100_000);
        assert_eq!(ble_params(&prefs(b"n", 1)).passkey, 123_456);
        assert_eq!(ble_params(&prefs(b"n", 99_999)).passkey, 123_456);
        assert_eq!(ble_params(&prefs(b"n", 999_999)).passkey, 999_999);
        assert_eq!(ble_params(&prefs(b"n", 1_000_000)).passkey, 123_456);
        assert_eq!(ble_params(&prefs(b"n", u32::MAX)).passkey, 123_456);
    }

    #[test]
    fn pin_validation_bounds() {
        for ok in [0, 100_000, 123_456, 999_999] {
            assert!(pin_is_valid(ok), "{ok}");
        }
        for bad in [1, 99_999, 1_000_000, u32::MAX] {
            assert!(!pin_is_valid(bad), "{bad}");
        }
    }

    #[test]
    fn backoff_schedule_doubles_to_the_cap_and_resets() {
        let mut b = PairBackoff::new();
        assert_eq!(b.take_pause(), None);
        assert_eq!(b.passkey_window_ms(), PASSKEY_ENTRY_TIMEOUT_MS);
        let mut seen = std::vec::Vec::new();
        for _ in 0..8 {
            seen.push(b.on_failure());
        }
        assert_eq!(
            seen,
            [
                30_000, 60_000, 60_000, 60_000, 60_000, 60_000, 60_000, 60_000
            ]
        );
        // A pause is served once.
        assert_eq!(b.take_pause(), Some(60_000));
        assert_eq!(b.take_pause(), None);
        // The passkey window shrinks for the rest of the episode.
        assert_eq!(b.passkey_window_ms(), SECURITY_TIMEOUT_MS);
        b.on_success();
        assert_eq!(b, PairBackoff::new());
        assert_eq!(b.passkey_window_ms(), PASSKEY_ENTRY_TIMEOUT_MS);
        assert_eq!(b.on_failure(), BACKOFF_FIRST_MS);
    }

    #[test]
    fn backoff_survives_a_huge_failure_count() {
        let mut b = PairBackoff::new();
        for _ in 0..1000 {
            assert!(b.on_failure() <= BACKOFF_MAX_MS);
        }
    }

    #[test]
    fn params_use_a_full_32_byte_unterminated_name() {
        let p = ble_params(&prefs(&[b'x'; 32], 0));
        assert_eq!(p.name.as_bytes().len(), DEVICE_NAME_MAX);
    }

    #[test]
    fn params_debug_never_shows_the_passkey() {
        let text = std::format!("{:?}", ble_params(&prefs(b"n", 424_242)));
        assert!(!text.contains("424242") && !text.contains("passkey"));
    }

    #[test]
    fn disconnected_by_default() {
        let mut l = BleLink(shared());
        assert!(!l.is_connected() && !l.is_write_busy());
        assert_eq!(l.try_recv(), None);
        assert_eq!(l.take_event(), None);
    }

    #[test]
    fn send_without_a_phone_is_discarded_and_with_a_phone_queued() {
        let s = shared();
        let mut l = BleLink(s);
        assert_eq!(l.try_send(&[1, 2]), Ok(()));
        assert!(s.tx.is_empty());
        s.publish_link(true);
        assert_eq!(l.try_send(&[]), Ok(()));
        assert!(s.tx.is_empty());
        assert_eq!(l.try_send(&[1, 2]), Ok(()));
        assert_eq!(s.tx.try_receive().unwrap().as_slice(), [1, 2]);
    }

    #[test]
    fn busy_when_the_notify_queue_is_full_and_refuses_whole_frames() {
        let s = shared();
        let mut l = BleLink(s);
        s.publish_link(true);
        for i in 0..8 {
            assert!(!l.is_write_busy());
            assert_eq!(l.try_send(&[i]), Ok(()));
        }
        assert!(l.is_write_busy());
        assert_eq!(l.try_send(&[9]), Err(LinkBusy));
        // Oversize frames are dropped, not retried.
        s.tx.clear();
        assert_eq!(l.try_send(&[0; MAX_FRAME_SIZE + 1]), Ok(()));
        assert!(s.tx.is_empty());
        assert_eq!(l.try_send(&[7; MAX_FRAME_SIZE]), Ok(()));
        assert_eq!(s.tx.try_receive().unwrap().len(), MAX_FRAME_SIZE);
    }

    #[test]
    fn link_edges_raise_one_event_each_and_purge_on_down() {
        let s = shared();
        let mut l = BleLink(s);
        s.publish_link(true);
        s.publish_link(true);
        assert_eq!(l.take_event(), Some(LinkEvent::Connected));
        assert_eq!(l.take_event(), None);
        assert!(l.is_connected());
        s.accept_write(0, &[1]);
        l.try_send(&[2]).unwrap();
        s.publish_link(false);
        s.publish_link(false);
        assert_eq!(l.take_event(), Some(LinkEvent::Disconnected));
        assert_eq!(l.take_event(), None);
        assert!(!l.is_connected());
        assert!(s.rx.is_empty() && s.tx.is_empty());
    }

    #[test]
    fn one_write_is_one_frame() {
        let s = shared();
        let mut l = BleLink(s);
        assert_eq!(s.accept_write(0, &[0x16, 3]), WriteVerdict::Accepted);
        assert_eq!(s.accept_write(0, &[0x01]), WriteVerdict::Accepted);
        assert_eq!(l.try_recv().unwrap().as_slice(), [0x16, 3]);
        assert_eq!(l.try_recv().unwrap().as_slice(), [0x01]);
        assert_eq!(l.try_recv(), None);
    }

    #[test]
    fn write_length_and_offset_rules() {
        let s = shared();
        assert_eq!(s.accept_write(0, &[]), WriteVerdict::InvalidLength);
        assert_eq!(s.accept_write(1, &[1]), WriteVerdict::InvalidLength);
        assert_eq!(
            s.accept_write(0, &[0; MAX_FRAME_SIZE + 1]),
            WriteVerdict::InvalidLength
        );
        assert_eq!(
            s.accept_write(0, &[0; MAX_FRAME_SIZE]),
            WriteVerdict::Accepted
        );
        assert_eq!(s.rx.len(), 1);
    }

    #[test]
    fn full_receive_queue_refuses_the_fifth_write() {
        let s = shared();
        for _ in 0..4 {
            assert_eq!(s.accept_write(0, &[1]), WriteVerdict::Accepted);
        }
        assert_eq!(s.accept_write(0, &[1]), WriteVerdict::QueueFull);
    }

    #[test]
    fn notify_rules() {
        use NotifyVerdict::*;
        assert_eq!(notify_verdict(false, true, 247, 10), NotAuthenticated);
        assert_eq!(notify_verdict(true, false, 247, 10), NotSubscribed);
        assert_eq!(notify_verdict(true, true, 247, 10), Send);
        // len + 3 <= mtu
        assert_eq!(notify_verdict(true, true, 23, 20), Send);
        assert_eq!(notify_verdict(true, true, 23, 21), TooBig);
        assert_eq!(notify_verdict(true, true, 179, 176), Send);
        assert_eq!(notify_verdict(true, true, 178, 176), TooBig);
        assert_eq!(notify_verdict(true, true, 0, 0), TooBig);
    }

    #[test]
    fn name_updates_signal_only_on_change() {
        let s = shared();
        s.set_name(DeviceName::new(b"a"));
        assert!(s.name_changed.signaled());
        assert_eq!(s.name().as_str(), "MeshCore-a");
        s.name_changed.reset();
        s.set_name(DeviceName::new(b"a"));
        assert!(!s.name_changed.signaled());
        s.set_name(DeviceName::new(b"b"));
        assert!(s.name_changed.signaled());
    }

    #[test]
    fn dfu_control_enters_only_on_0x01_at_offset_0_when_authenticated() {
        use DfuControl::*;
        assert_eq!(dfu_control_verdict(true, 0, &[0x01]), Enter);
        // Adafruit's BLEDfu sends 1 or 2 bytes; only the first counts.
        assert_eq!(dfu_control_verdict(true, 0, &[0x01, 0x04]), Enter);
        assert_eq!(dfu_control_verdict(true, 0, &[0x01; 20]), Enter);
        assert_eq!(dfu_control_verdict(true, 0, &[]), Ignore);
        assert_eq!(dfu_control_verdict(true, 0, &[0x00]), Ignore);
        assert_eq!(dfu_control_verdict(true, 0, &[0x02, 0x01]), Ignore);
        assert_eq!(dfu_control_verdict(true, 0, &[0xFF]), Ignore);
        assert_eq!(dfu_control_verdict(true, 1, &[0x01]), Ignore);
        assert_eq!(dfu_control_verdict(true, usize::MAX, &[0x01]), Ignore);
        // An unauthenticated link never enters, whatever it writes.
        assert_eq!(dfu_control_verdict(false, 0, &[0x01]), NotAuthenticated);
        assert_eq!(dfu_control_verdict(false, 0, &[]), NotAuthenticated);
    }

    #[test]
    fn dfu_constants_match_the_legacy_service() {
        assert_eq!(DFU_ENTER_BOOTLOADER, 0x01);
        assert_eq!(u16::from_le_bytes(DFU_REVISION), 0x0001);
        assert_eq!(DFU_JUMP_DELAY_MS, 250);
    }

    #[test]
    fn dfu_request_is_taken_once_and_survives_a_link_drop() {
        let s = shared();
        assert!(!s.take_dfu_request(), "none by default");
        s.publish_link(true);
        s.request_dfu();
        // The DFU app disconnects right after its write is answered: the request stays.
        s.publish_link(false);
        assert!(s.take_dfu_request());
        assert!(!s.take_dfu_request(), "taken once");
        // Two requests before a take are one reboot.
        s.request_dfu();
        s.request_dfu();
        assert!(s.take_dfu_request());
        assert!(!s.take_dfu_request());
    }

    #[test]
    fn factory_reset_request_is_latched() {
        let s = shared();
        s.request_factory_reset();
        assert!(s.factory_reset.signaled());
    }
}
