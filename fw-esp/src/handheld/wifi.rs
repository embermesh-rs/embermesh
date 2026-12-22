//! The handheld's on-demand WiFi, next to BLE through esp-radio's coexistence.
//!
//! Nothing runs until something asks for the WiFi ([`want`]). The first request creates the
//! network thread (an esp-rtos thread of its own, below the mesh thread, so later TLS work never
//! delays the mesh) with its executor, the embassy-net stack (DHCP) and the stack's runner; they
//! stay for the rest of the run. The WiFi driver itself is started for each use and stopped
//! after it: esp-radio 1.0.0-beta.1 has no public start or stop on its controller, so the
//! manager creates a [`WifiController`] when the WiFi is wanted and drops it (which stops and
//! de-initialises the driver and gives its memory back) when it is not. The stack keeps its
//! interface across these; it sees the link go down and up.
//!
//! - [`want`] sets what the WiFi should do: off, a station on the `wifi.ssid` / `wifi.pwd` read
//!   at boot ([`install`]), or the handheld's own hotspot. Switching stops the current mode
//!   before the next starts.
//! - The hotspot (feature `handheld-hotspot`; without it [`WifiNow::Error`] with
//!   [`WifiErr::Unsupported`]) is always WPA2 with the key the web window set
//!   (`set_hotspot_key`): without a key it does not start. Its stack (static address, DHCP
//!   server) is built on its first use and kept, like the station's; the driver runs only while
//!   the hotspot is wanted with that key, and `stop_hotspot` ends it and wipes the key.
//! - [`now`] tells what it is doing, with the hotspot's key for the screen; [`now_keyless`]
//!   without it, for everything else.
//! - [`hold`] keeps the WiFi wanted for a reason ([`Hold`]) until its guard drops. While a hold is
//!   active the station runs without modem sleep; without one it runs the minimum modem sleep,
//!   and the WiFi turns itself off 10 minutes after the last request or hold
//!   ([`crate::pure::handheld_ota::wifi_policy`]).
//! - [`stack`] is the TCP/IP stack, for tasks on the network thread; [`web_stack`] the one the
//!   web window's network runs on.
//!
//! With `lua-apps`, an app and the WiFi driver never have their memory at the same time: a request
//! first closes a running app, and none opens until the driver is gone ([`crate::tdeck::apps`]).
//!
//! The SSID and the password are never logged (the station loop logs the SSID's length), nor
//! the hotspot's key.

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::select;
use embassy_net::{Config, DhcpConfig, Runner, Stack, StackResources};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use esp_alloc::MemoryCapability;
use esp_hal::peripherals::WIFI;
use esp_radio::wifi::{ControllerConfig, Interface, PowerSaveMode, WifiController};
use heapless::String as HString;
use log::{error, info, warn};
use static_cell::StaticCell;
use zeroize::Zeroizing;

#[cfg(feature = "handheld-hotspot")]
use crate::net::softap::KEY_LEN;
use crate::net::wifi::{field, handheld_creds_set, handheld_station, set_handheld_creds};
#[cfg(feature = "lua-apps")]
use crate::pure::app_gate;
use crate::pure::handheld_ota::wifi_policy::{PowerSave, creds_usable, off_in_ms, power_save};
use crate::pure::net_limits;
#[cfg(feature = "lua-apps")]
use crate::tdeck::apps;

/// What the WiFi should do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiWant {
    /// Off.
    Off,
    /// A station on the stored network.
    Station,
    /// The handheld's own hotspot.
    Hotspot,
}

/// Why the WiFi is not doing what it was asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WifiErr {
    /// No SSID is stored (`wifi.ssid`).
    NoCredentials,
    /// The stored SSID or password can never join (too long, or a password under 8 bytes).
    BadCredentials,
    /// The hotspot is not in this build (feature `handheld-hotspot`).
    Unsupported,
    /// The hotspot was wanted without a key (it never runs open).
    NoKey,
    /// The WiFi driver did not start.
    RadioInit,
    /// The internal heap cannot hold the network thread or the stack.
    NoMemory,
    /// The network thread or a task on it could not start (no WiFi peripheral was handed over).
    Thread,
}

/// What the WiFi is doing.
#[derive(Clone, PartialEq, Eq)]
pub enum WifiNow {
    /// Off.
    Off,
    /// Joining the stored network, or waiting for an address.
    Joining,
    /// Joined, with this IPv4 address.
    Station {
        /// The address the network leased.
        ip: [u8; 4],
    },
    /// The hotspot is up.
    Hotspot {
        /// Its SSID.
        ssid: &'static str,
        /// Its one-session WPA2 key (wiped when dropped; never in `Debug`).
        key: Zeroizing<HString<16>>,
    },
    /// Stopped by an error until the next request.
    Error(WifiErr),
}

impl core::fmt::Debug for WifiNow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Off => f.write_str("Off"),
            Self::Joining => f.write_str("Joining"),
            Self::Station { ip: [a, b, c, d] } => write!(f, "Station({a}.{b}.{c}.{d})"),
            // Neither the SSID nor the key.
            Self::Hotspot { .. } => f.write_str("Hotspot"),
            Self::Error(e) => write!(f, "Error({e:?})"),
        }
    }
}

/// Why the WiFi is held on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// An update download.
    Fetch,
    /// The web page's window is open.
    WebWindow,
    /// An upload is being received.
    Upload,
}

/// Keeps the WiFi held while it lives (see [`hold`]).
#[must_use = "the hold ends when the guard drops"]
#[derive(Debug)]
pub struct HoldGuard {
    reason: Hold,
}

impl HoldGuard {
    /// Why the WiFi is held.
    pub fn reason(&self) -> Hold {
        self.reason
    }
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        if HOLDS.fetch_sub(1, Ordering::AcqRel) == 1 {
            touch();
        }
        PS_WAKE.signal(());
        CTL_WAKE.signal(());
    }
}

/// [`WifiWant`] as stored.
const WANT_OFF: u8 = 0;
const WANT_STATION: u8 = 1;
const WANT_HOTSPOT: u8 = 2;

/// What the WiFi should do (a `WANT_*`).
static WANT: AtomicU8 = AtomicU8::new(WANT_OFF);
/// Active holds.
static HOLDS: AtomicU32 = AtomicU32::new(0);
/// When the WiFi was last asked for or the last hold ended (milliseconds since boot).
static IDLE_SINCE: Mutex<CriticalSectionRawMutex, Cell<u64>> = Mutex::new(Cell::new(0));
/// What the WiFi is doing.
static NOW: Mutex<CriticalSectionRawMutex, RefCell<WifiNow>> =
    Mutex::new(RefCell::new(WifiNow::Off));
/// Wakes the manager: the wanted mode or the holds changed.
static CTL_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// Wakes the station's link holder: the holds changed.
static PS_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The stored credentials: [`CREDS_NONE`], [`CREDS_BAD`] or [`CREDS_OK`].
static CREDS: AtomicU8 = AtomicU8::new(CREDS_NONE);
const CREDS_NONE: u8 = 0;
const CREDS_BAD: u8 = 1;
const CREDS_OK: u8 = 2;
/// The network thread was created (or is being created).
static STARTED: AtomicBool = AtomicBool::new(false);
/// The power saving the driver has accepted: [`PS_UNKNOWN`] after each driver start.
static PS_APPLIED: AtomicU8 = AtomicU8::new(PS_UNKNOWN);
const PS_UNKNOWN: u8 = 0;
const PS_MIN: u8 = 1;
const PS_NONE: u8 = 2;

/// What [`want`] hands to the network thread.
struct Handover {
    wifi: WIFI<'static>,
    seed: u64,
    /// The hotspot stack's seed.
    #[cfg(feature = "handheld-hotspot")]
    ap_seed: u64,
}

/// The WiFi peripheral from [`install`] until the network thread takes it, with the stack's
/// seed from the first [`want`].
static HANDOVER: Mutex<CriticalSectionRawMutex, RefCell<Option<Handover>>> =
    Mutex::new(RefCell::new(None));

/// The network thread's stack (esp-rtos allocates it from internal memory). Two things share
/// it:
///
/// - The thread's own path. Its deepest is the URL fetch starting an install: the manager
///   task's poll (about 4.8 KiB), the fetch leg (about 2.1 KiB), then `ota::begin` and the
///   package's signature check (Ed25519, about 8 KiB). Measured on the device at up to
///   14.1 KiB (over `https`; 13.3 KiB over `http`), the web upload's begin at about 11 KiB.
///   `ota::begin` keeps the 3 KiB partition-table buffer of reading `otadata` out of the
///   signature check's path; with it in that path the thread needed about 16.4 KiB.
/// - Whatever interrupts it. The radio's interrupt executor (software interrupt, priority 2)
///   polls its tasks on the stack it interrupts: the radio task (0.6 KiB poll frame plus its
///   SPI driver) and the GPS UART task (1 KiB plus the UART driver), on top of the interrupt's
///   own frame, and a higher-priority interrupt can nest on that.
///
/// 20 KiB leaves about 6 KiB over the measured depth for the second. Each KiB more comes out
/// of the internal heap, whose low point during an `https` download must stay at or above
/// 40 KiB (about 43 KiB with 20 KiB here; 24 KiB left 39.8 KiB).
const NET_STACK: usize = 20 * 1024;
/// The stack guard offset esp-rtos builds with (as in `net`).
pub(crate) const GUARD_OFFSET: usize = match option_env!("ESP_HAL_CONFIG_STACK_GUARD_OFFSET") {
    Some(v) => match net_limits::parse_usize(v) {
        Some(n) => n,
        None => net_limits::DEFAULT_STACK_GUARD_OFFSET,
    },
    None => net_limits::DEFAULT_STACK_GUARD_OFFSET,
};
/// The block esp-rtos allocates for the thread's stack, by its own formula.
const NET_STACK_BLOCK: usize = net_limits::rtos_stack_bytes(
    NET_STACK,
    GUARD_OFFSET,
    matches!(env!("EM_RTOS_DEBUG_BUILD").as_bytes(), b"1"),
);
/// esp-rtos's task record next to the stack; kept generous.
const NET_TASK_RECORD: usize = 1024;
/// The alignment esp-rtos allocates the stack with.
const NET_STACK_ALIGN: usize = 16;
/// The network thread's priority: below the mesh thread and the radio driver's timer thread.
const NET_PRIO: u32 = 1;
/// The mesh (main) thread's priority once the network thread runs.
const MESH_PRIO: usize = 3;
/// The stack's sockets: the DHCP client, the DNS client, the update fetcher and the web page's
/// two listeners, plus one spare.
const SOCKETS: usize = 6;
/// Longest wait for a clean leave from the access point before the driver stops.
const LEAVE_TIMEOUT_MS: u64 = 1000;

/// Hands the WiFi peripheral and the stored `wifi.ssid` and `wifi.pwd` (NUL-padded prefs
/// fields) to the manager. Starts nothing. Call once at boot, outside the OTA mode, from the
/// main thread (the one [`want`] raises above the network thread).
pub fn install(wifi: WIFI<'static>, ssid: &[u8], psk: &[u8]) {
    MAIN_THREAD.store(
        esp_radio_rtos_driver::current_task().as_ptr() as usize,
        Ordering::Release,
    );
    set_creds(ssid, psk);
    HANDOVER.lock(|h| {
        *h.borrow_mut() = Some(Handover {
            wifi,
            seed: 0,
            #[cfg(feature = "handheld-hotspot")]
            ap_seed: 0,
        });
    });
    let (ssid_len, psk_len) = (field(ssid).len(), field(psk).len());
    info!("wifi: on demand ({ssid_len}-byte SSID, {psk_len}-byte password stored)");
}

/// Replaces the station's SSID and keeps its password, for the next start of the station.
/// `false` when the pair can never join.
pub(crate) fn set_ssid(ssid: &[u8]) -> bool {
    let ssid_len = field(ssid).len();
    let state = match crate::net::wifi::set_handheld_ssid(ssid) {
        _ if ssid_len == 0 => CREDS_NONE,
        Some(psk_len) if creds_usable(ssid_len, psk_len) => CREDS_OK,
        _ => CREDS_BAD,
    };
    CREDS.store(state, Ordering::Release);
    state != CREDS_BAD
}

/// Replaces the station's SSID and password (NUL-padded or plain), for the next start of the
/// station. `false` when they can never join (the station then reports
/// [`WifiErr::BadCredentials`]); an empty SSID clears them ([`WifiErr::NoCredentials`]).
pub(crate) fn set_creds(ssid: &[u8], psk: &[u8]) -> bool {
    let (ssid_len, psk_len) = (field(ssid).len(), field(psk).len());
    let state = if ssid_len == 0 {
        let _ = set_handheld_creds(b"", b"");
        CREDS_NONE
    } else if creds_usable(ssid_len, psk_len) && set_handheld_creds(ssid, psk) {
        CREDS_OK
    } else {
        let _ = set_handheld_creds(b"", b"");
        CREDS_BAD
    };
    CREDS.store(state, Ordering::Release);
    state != CREDS_BAD
}

/// Sets what the WiFi should do. Idempotent; a request also restarts the idle timer. Switching
/// between station and hotspot stops the one before starting the other. The first request
/// that is not [`WifiWant::Off`] creates the network thread, and raises the main thread (the
/// mesh loop and the UI, which [`install`] recorded) above it. Call from the main thread: from
/// any other, a request that would create the network thread is refused with
/// [`WifiErr::Thread`] (later requests from the main thread try again).
pub fn want(w: WifiWant) {
    let code = match w {
        WifiWant::Off => WANT_OFF,
        WifiWant::Station => WANT_STATION,
        WifiWant::Hotspot => WANT_HOTSPOT,
    };
    // The wanted mode and the idle timer change together (see `station_control`).
    let now = Instant::now().as_millis();
    IDLE_SINCE.lock(|t| {
        WANT.store(code, Ordering::Release);
        t.set(now);
    });
    if w != WifiWant::Off {
        #[cfg(feature = "lua-apps")]
        start_after_apps();
        #[cfg(not(feature = "lua-apps"))]
        ensure_thread();
    }
    CTL_WAKE.signal(());
}

/// Starts the network thread, unless an app runs: that closes first, and then [`resume`] comes
/// here again.
#[cfg(feature = "lua-apps")]
fn start_after_apps() {
    if !app_gate::start(&Side) {
        info!("wifi: waiting for an app to close");
    }
}

/// The app that the WiFi was waiting for is closed. Call from the main thread.
#[cfg(feature = "lua-apps")]
pub(crate) fn resume() {
    app_gate::resume(&Side);
    CTL_WAKE.signal(());
}

/// The manager could not start and has ended.
#[cfg(feature = "lua-apps")]
static MANAGER_GONE: AtomicBool = AtomicBool::new(false);

/// This module, as the arbiter between the apps and the WiFi sees it.
#[cfg(feature = "lua-apps")]
struct Side;

#[cfg(feature = "lua-apps")]
impl app_gate::Wifi for Side {
    fn request(&self) -> bool {
        apps::wifi_request()
    }

    fn release(&self) {
        apps::wifi_release();
    }

    fn wanted(&self) -> bool {
        wanted() != WifiWant::Off
    }

    fn start_manager(&self) {
        ensure_thread();
    }

    fn manager_runs(&self) -> bool {
        STARTED.load(Ordering::Acquire) && !MANAGER_GONE.load(Ordering::Acquire)
    }

    fn manager_ended(&self) {
        MANAGER_GONE.store(true, Ordering::Release);
    }
}

/// What the WiFi is doing, with the hotspot's key: for the update page on the screen only
/// (each copy is wiped when dropped). Everything else reads [`now_keyless`].
pub fn now() -> WifiNow {
    NOW.lock(|n| n.borrow().clone())
}

/// What the WiFi is doing, with the hotspot's key left empty.
pub fn now_keyless() -> WifiNow {
    NOW.lock(|n| match &*n.borrow() {
        WifiNow::Hotspot { ssid, .. } => WifiNow::Hotspot {
            ssid,
            key: Zeroizing::new(HString::new()),
        },
        other => other.clone(),
    })
}

/// The station's address while it is up.
pub fn station_ip() -> Option<[u8; 4]> {
    NOW.lock(|n| match &*n.borrow() {
        WifiNow::Station { ip } => Some(*ip),
        _ => None,
    })
}

/// Whether the hotspot is up.
pub fn hotspot_up() -> bool {
    NOW.lock(|n| matches!(&*n.borrow(), WifiNow::Hotspot { .. }))
}

/// The hotspot's key and how many times it was set or cleared (the manager runs a hotspot for
/// one setting only).
#[cfg(feature = "handheld-hotspot")]
struct HotspotKey {
    key: Option<Zeroizing<[u8; KEY_LEN]>>,
    generation: u32,
}

/// The hotspot's WPA2 key while a hotspot window is open (see [`set_hotspot_key`]).
#[cfg(feature = "handheld-hotspot")]
static HOTSPOT_KEY: Mutex<CriticalSectionRawMutex, RefCell<HotspotKey>> =
    Mutex::new(RefCell::new(HotspotKey {
        key: None,
        generation: 0,
    }));

/// Sets the hotspot's key for the next hotspot (a running one stops), or wipes it (`None`; a
/// running hotspot stops, and the key's copy for the screen in [`now`] is wiped at once).
#[cfg(feature = "handheld-hotspot")]
pub fn set_hotspot_key(key: Option<&[u8; KEY_LEN]>) {
    HOTSPOT_KEY.lock(|k| {
        let mut k = k.borrow_mut();
        // The old key is wiped as it drops.
        k.key = key.map(|key| Zeroizing::new(*key));
        k.generation = k.generation.wrapping_add(1);
    });
    if key.is_none() {
        NOW.lock(|n| {
            let mut n = n.borrow_mut();
            if matches!(&*n, WifiNow::Hotspot { .. }) {
                *n = WifiNow::Off;
            }
        });
    }
    CTL_WAKE.signal(());
}

/// Stops the hotspot (if it is what the WiFi does) and wipes its key: the WiFi turns off. Any
/// thread.
#[cfg(feature = "handheld-hotspot")]
pub fn stop_hotspot() {
    let _ = WANT.compare_exchange(WANT_HOTSPOT, WANT_OFF, Ordering::AcqRel, Ordering::Acquire);
    set_hotspot_key(None);
}

/// The hotspot key's setting count (see [`HotspotKey`]).
#[cfg(feature = "handheld-hotspot")]
fn key_generation() -> u32 {
    HOTSPOT_KEY.lock(|k| k.borrow().generation)
}

/// A copy of the hotspot's key and its setting count, if one is set.
#[cfg(feature = "handheld-hotspot")]
fn hotspot_key() -> Option<(Zeroizing<[u8; KEY_LEN]>, u32)> {
    HOTSPOT_KEY.lock(|k| {
        let k = k.borrow();
        k.key.as_ref().map(|key| (key.clone(), k.generation))
    })
}

/// The TCP/IP stack, once the network thread made it. Only on the network thread (the stack is
/// not thread-safe): anywhere else it is `None`.
pub fn stack() -> Option<Stack<'static>> {
    on_net_thread().then(|| NET_LOCAL.0.get()).flatten()
}

/// The stack the web window's network runs on: the hotspot's (`hotspot`, once it was built) or
/// the station's. Only on the network thread, as [`stack`].
pub fn web_stack(hotspot: bool) -> Option<Stack<'static>> {
    if !hotspot {
        return stack();
    }
    #[cfg(feature = "handheld-hotspot")]
    return on_net_thread().then(|| AP_LOCAL.0.get()).flatten();
    #[cfg(not(feature = "handheld-hotspot"))]
    None
}

/// Holds the WiFi on for `reason` until the guard drops (see the module docs). A hold does not
/// turn the WiFi on: [`want`] does.
pub fn hold(reason: Hold) -> HoldGuard {
    HOLDS.fetch_add(1, Ordering::AcqRel);
    PS_WAKE.signal(());
    CTL_WAKE.signal(());
    HoldGuard { reason }
}

/// Active holds.
pub fn holds() -> u32 {
    HOLDS.load(Ordering::Acquire)
}

/// Restarts the idle timer.
fn touch() {
    let now = Instant::now().as_millis();
    IDLE_SINCE.lock(|t| t.set(now));
}

fn wanted() -> WifiWant {
    match WANT.load(Ordering::Acquire) {
        WANT_STATION => WifiWant::Station,
        WANT_HOTSPOT => WifiWant::Hotspot,
        _ => WifiWant::Off,
    }
}

fn set_now(n: WifiNow) {
    NOW.lock(|s| *s.borrow_mut() = n);
}

/// The station's link went up (a lease) or down: [`now`] follows. Called by the station loop.
pub(crate) fn note_link(up: bool) {
    let ip = if up {
        stack()
            .and_then(|s| s.config_v4())
            .map(|c| c.address.address().octets())
    } else {
        None
    };
    match ip {
        Some(ip) => {
            info!("wifi: station up");
            set_now(WifiNow::Station { ip });
        }
        None => set_now(WifiNow::Joining),
    }
}

/// Completes when the holds changed since the last wait (for the station's power saving).
pub(crate) async fn holds_changed() {
    PS_WAKE.wait().await;
}

/// Sets the power saving the holds call for, if the driver does not run it already: none while
/// a hold is active, the minimum otherwise. A refusal is logged and tried again at the next
/// change.
pub(crate) fn apply_power_save(ctl: &mut WifiController<'_>) {
    let (want, code) = match power_save(holds()) {
        PowerSave::None => (PowerSaveMode::None, PS_NONE),
        PowerSave::Minimum => (PowerSaveMode::Minimum, PS_MIN),
    };
    if PS_APPLIED.load(Ordering::Acquire) == code {
        return;
    }
    match ctl.set_power_saving(want) {
        Ok(()) => {
            PS_APPLIED.store(code, Ordering::Release);
            info!("wifi: power saving {want:?}");
        }
        Err(e) => warn!("wifi: power saving {want:?} refused: {e:?}"),
    }
}

// --- The network thread ------------------------------------------------------------------------

/// Creates the network thread on the first call (see [`want`]). On a failure the thread is not
/// marked started, so a later request tries again.
fn ensure_thread() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let me = esp_radio_rtos_driver::current_task().as_ptr() as usize;
    if MAIN_THREAD.load(Ordering::Acquire) != me {
        error!("wifi: the network thread is created only from the main thread");
        set_now(WifiNow::Error(WifiErr::Thread));
        STARTED.store(false, Ordering::Release);
        return;
    }
    use meshcore::rng::Rng as _;
    let mut seed = [0u8; 8];
    crate::RNG.rng().fill_bytes(&mut seed);
    let seed = u64::from_le_bytes(seed);
    #[cfg(feature = "handheld-hotspot")]
    let ap_seed = {
        let mut b = [0u8; 8];
        crate::RNG.rng().fill_bytes(&mut b);
        u64::from_le_bytes(b)
    };
    let handed = HANDOVER.lock(|h| match h.borrow_mut().as_mut() {
        Some(ho) => {
            ho.seed = seed;
            #[cfg(feature = "handheld-hotspot")]
            {
                ho.ap_seed = ap_seed;
            }
            true
        }
        None => false,
    });
    if !handed {
        error!("wifi: no WiFi peripheral handed over");
        set_now(WifiNow::Error(WifiErr::Thread));
        STARTED.store(false, Ordering::Release);
        return;
    }
    if !thread_memory_fits() {
        error!(
            "wifi: no internal heap block of {NET_STACK_BLOCK} bytes for the network thread ({} bytes free)",
            internal_free()
        );
        set_now(WifiNow::Error(WifiErr::NoMemory));
        STARTED.store(false, Ordering::Release);
        return;
    }
    // The mesh above the network: work on the network thread cannot delay it. This runs on
    // the main thread (checked above), so it is the mesh loop's and the UI's thread that rises.
    esp_rtos::CurrentThreadHandle::get().set_priority(MESH_PRIO);
    create_net_thread();
}

/// The main thread's task pointer, recorded by [`install`] (0 before).
static MAIN_THREAD: AtomicUsize = AtomicUsize::new(0);

/// Free internal heap (the WiFi driver and the thread stacks come from it).
pub fn internal_free() -> usize {
    esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into())
}

/// Internal heap the probe keeps free on top of the thread's own blocks, for what other
/// threads allocate between the probe and the thread's creation.
const NET_PROBE_HEADROOM: usize = 4 * 1024;

/// Whether the internal heap can hold the network thread now: one block for its stack, one for
/// its task record and [`NET_PROBE_HEADROOM`] more, tried for real at once and given back
/// (esp-rtos panics when its own allocation fails, and takes no stack from its caller, so the
/// blocks cannot be handed over). The probe narrows the window but cannot close it: the BLE
/// host, the radio's timer thread and the mesh allocate on their own threads, and can take
/// memory between the probe and `task_create`; the headroom is what absorbs that.
#[allow(unsafe_code)] // A heap probe, see the SAFETY comments.
fn thread_memory_fits() -> bool {
    use core::alloc::{GlobalAlloc, Layout};
    let internal = MemoryCapability::Internal.into();
    let (Ok(stack), Ok(record), Ok(spare)) = (
        Layout::from_size_align(NET_STACK_BLOCK, NET_STACK_ALIGN),
        Layout::from_size_align(NET_TASK_RECORD, NET_STACK_ALIGN),
        Layout::from_size_align(NET_PROBE_HEADROOM, NET_STACK_ALIGN),
    ) else {
        return false;
    };
    let mut got: [(*mut u8, Layout); 3] = [(core::ptr::null_mut(), stack); 3];
    let mut fits = true;
    for (slot, layout) in got.iter_mut().zip([stack, record, spare]) {
        // SAFETY: `alloc_caps` is the heap's own allocation call with a non-zero layout; a
        // null result is checked before use.
        let p = unsafe { esp_alloc::HEAP.alloc_caps(internal, layout) };
        *slot = (p, layout);
        if p.is_null() {
            fits = false;
            break;
        }
    }
    for (p, layout) in got {
        if !p.is_null() {
            // SAFETY: each non-null pointer came from `esp_alloc::HEAP` with this layout just
            // above and was never used or handed out; it is given back once.
            unsafe { esp_alloc::HEAP.dealloc(p, layout) };
        }
    }
    fits
}

/// Creates the network thread on core 0. esp-rtos's `task_create` cannot fail with a result: it
/// returns a non-null task pointer or panics (its stack allocation failing), which
/// [`thread_memory_fits`] guards against before this runs.
#[allow(unsafe_code)] // esp-rtos thread creation, see the SAFETY comment.
fn create_net_thread() {
    // SAFETY: the parameter is null and `net_thread` never reads it, so there is no data whose
    // lifetime or `Send`-ness the thread could violate; it takes what it needs from `HANDOVER`,
    // a critical-section mutex. `ensure_thread` checked the internal heap has a block for the
    // stack, and creates the thread once (`STARTED`).
    let task = unsafe {
        esp_radio_rtos_driver::task_create(
            "wifi",
            net_thread,
            core::ptr::null_mut(),
            NET_PRIO,
            Some(0),
            NET_STACK,
        )
    };
    // The thread stores the same pointer itself when it starts; whichever comes first wins.
    NET_THREAD.store(task.as_ptr() as usize, Ordering::Release);
}

/// The network thread's task pointer (esp-rtos's identity of the thread); 0 until it exists.
static NET_THREAD: AtomicUsize = AtomicUsize::new(0);

/// Whether the caller runs on the network thread: esp-rtos's current task is the one created
/// for it. A task pointer names one live task; the network thread never ends, so its pointer is
/// never reused for another thread. (An interrupt reports the thread it interrupted; nothing
/// calls [`stack`] from an interrupt.)
fn on_net_thread() -> bool {
    let net = NET_THREAD.load(Ordering::Acquire);
    net != 0 && esp_radio_rtos_driver::current_task().as_ptr() as usize == net
}

/// The stack, kept for the network thread's tasks ([`stack`]).
struct NetLocal(Cell<Option<Stack<'static>>>);

// SAFETY: the cell is written once by the network thread's manager task and read by `stack`
// (or `web_stack`), which returns its value only when esp-rtos's current task is the network thread's own task
// (`on_net_thread` compares the task pointers, set from `task_create`'s result and by the
// thread itself). The stack therefore never reaches another thread, and the cell is never
// touched from two threads.
#[allow(unsafe_code)]
unsafe impl Sync for NetLocal {}

static NET_LOCAL: NetLocal = NetLocal(Cell::new(None));

/// The hotspot's stack, kept for the network thread's tasks ([`web_stack`]), as [`NET_LOCAL`].
#[cfg(feature = "handheld-hotspot")]
static AP_LOCAL: NetLocal = NetLocal(Cell::new(None));

/// The network thread: a thread-mode executor of its own running [`manager_task`].
extern "C" fn net_thread(_: *mut core::ffi::c_void) {
    NET_THREAD.store(
        esp_radio_rtos_driver::current_task().as_ptr() as usize,
        Ordering::Release,
    );
    static EXEC: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
    let Some(exec) = EXEC.try_init(esp_rtos::embassy::Executor::new()) else {
        error!("wifi: thread started twice");
        return;
    };
    exec.run(|s| match manager_task(s) {
        Ok(t) => s.spawn(t),
        Err(_) => error!("wifi: cannot spawn the manager"),
    })
}

/// Runs the TCP/IP stack.
#[embassy_executor::task]
async fn runner_task(mut runner: Runner<'static, Interface>) -> ! {
    runner.run().await
}

/// Bench builds (`verbose-logs`): the lowest internal heap free seen, sampled every 10 ms on the
/// network thread, for the coexistence measurements.
#[cfg(feature = "verbose-logs")]
static INTERNAL_LOW: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(usize::MAX);

/// Bench builds: the internal heap free now and the lowest seen since the last reset.
#[cfg(feature = "verbose-logs")]
pub fn internal_low(reset: bool) -> (usize, usize) {
    let free = internal_free();
    let low = if reset {
        INTERNAL_LOW.swap(free, Ordering::AcqRel)
    } else {
        INTERNAL_LOW.fetch_min(free, Ordering::AcqRel).min(free)
    };
    (free, low)
}

#[cfg(feature = "verbose-logs")]
#[embassy_executor::task]
async fn sampler_task() -> ! {
    loop {
        INTERNAL_LOW.fetch_min(internal_free(), Ordering::AcqRel);
        Timer::after_millis(10).await;
    }
}

/// The manager: builds the stack once, then follows [`want`] for the rest of the run.
#[embassy_executor::task]
async fn manager_task(spawner: Spawner) {
    // Dropped only on the early returns below: `manage` does not end.
    #[cfg(feature = "lua-apps")]
    let _ends = app_gate::ManagerEnds(Side);
    let Some(handover) = HANDOVER.lock(|h| h.borrow_mut().take()) else {
        error!("wifi: no peripheral handed over");
        set_now(WifiNow::Error(WifiErr::Thread));
        return;
    };
    let (wifi, seed) = (handover.wifi, handover.seed);
    let Some(resources) = crate::net::try_leak(StackResources::<SOCKETS>::new()) else {
        error!("wifi: no heap for the stack");
        set_now(WifiNow::Error(WifiErr::NoMemory));
        return;
    };
    let Some(station) = Interface::try_station() else {
        error!("wifi: the station interface is taken");
        set_now(WifiNow::Error(WifiErr::RadioInit));
        return;
    };
    let (stack, runner) = embassy_net::new(
        station,
        Config::dhcpv4(DhcpConfig::default()),
        resources,
        seed,
    );
    if let Err(e) = runner_task(runner).map(|t| spawner.spawn(t)) {
        error!("wifi: cannot spawn the stack runner: {e:?}");
        set_now(WifiNow::Error(WifiErr::Thread));
        return;
    }
    #[cfg(feature = "verbose-logs")]
    if let Ok(t) = sampler_task() {
        spawner.spawn(t);
    }
    NET_LOCAL.0.set(Some(stack));
    // The web page's listeners live on this thread with the stack (they idle until the upload
    // window opens).
    crate::handheld::web::spawn(spawner);
    // The update URL's fetcher too (it idles until the UI asks for a fetch).
    crate::handheld::fetch::spawn(spawner, stack);
    info!(
        "wifi: network thread up, internal heap {} bytes free",
        internal_free()
    );
    #[cfg(feature = "handheld-hotspot")]
    let ap = Ap {
        spawner,
        seed: handover.ap_seed,
        stack: None,
    };
    #[cfg(not(feature = "handheld-hotspot"))]
    let ap = ();
    manage(wifi, stack, ap).await
}

/// Waits until the wanted mode differs from `w`. The driver does not run meanwhile.
async fn want_changed(w: WifiWant) {
    while wanted() == w {
        // Each time: a request for the same mode has taken the memory again.
        #[cfg(feature = "lua-apps")]
        apps::wifi_release();
        CTL_WAKE.wait().await;
    }
}

/// While the station is wanted: returns when it no longer is, or after the idle timeout (which
/// sets the wanted mode to off).
async fn station_control() {
    loop {
        if wanted() != WifiWant::Station {
            return;
        }
        let since = IDLE_SINCE.lock(Cell::get);
        match off_in_ms(holds(), since, Instant::now().as_millis()) {
            Some(0) => {
                // Turn off only if nothing asked for the WiFi since `since` was read: the check
                // and the store run in one critical section, and `want` writes the idle timer
                // inside the same lock, so a request cannot slip between them.
                let off = IDLE_SINCE.lock(|t| {
                    t.get() == since
                        && off_in_ms(holds(), since, Instant::now().as_millis()) == Some(0)
                        && WANT
                            .compare_exchange(
                                WANT_STATION,
                                WANT_OFF,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            )
                            .is_ok()
                });
                if off {
                    info!("wifi: idle, turning off");
                    return;
                }
            }
            Some(ms) => {
                let _ = select(CTL_WAKE.wait(), Timer::after(Duration::from_millis(ms))).await;
            }
            None => CTL_WAKE.wait().await,
        }
    }
}

/// Follows the wanted mode: starts the driver for the station or the hotspot and stops it
/// after.
async fn manage(mut wifi: WIFI<'static>, stack: Stack<'static>, ap: ApParts) -> ! {
    #[cfg(feature = "handheld-hotspot")]
    let mut ap = ap;
    #[cfg(not(feature = "handheld-hotspot"))]
    let () = ap;
    let mut first_start = true;
    loop {
        match wanted() {
            WifiWant::Off => {
                set_now(WifiNow::Off);
                want_changed(WifiWant::Off).await;
            }
            #[cfg(feature = "handheld-hotspot")]
            WifiWant::Hotspot => {
                run_hotspot(&mut wifi, &mut ap, first_start).await;
                first_start = false;
            }
            #[cfg(not(feature = "handheld-hotspot"))]
            WifiWant::Hotspot => {
                set_now(WifiNow::Error(WifiErr::Unsupported));
                want_changed(WifiWant::Hotspot).await;
            }
            WifiWant::Station => {
                let creds = CREDS.load(Ordering::Acquire);
                if creds != CREDS_OK || !handheld_creds_set() {
                    let e = if creds == CREDS_BAD {
                        WifiErr::BadCredentials
                    } else {
                        WifiErr::NoCredentials
                    };
                    warn!("wifi: station not started: {e:?}");
                    set_now(WifiNow::Error(e));
                    want_changed(WifiWant::Station).await;
                    continue;
                }
                set_now(WifiNow::Joining);
                // An app may have opened since the request. The wait may be long enough for the
                // WiFi not to be wanted any more.
                #[cfg(feature = "lua-apps")]
                {
                    app_gate::claim(&Side, apps::gone).await;
                    if wanted() != WifiWant::Station {
                        continue;
                    }
                }
                let config = crate::net::coex_wifi_config(ControllerConfig::default());
                let mut ctl = match WifiController::new(wifi.reborrow(), config) {
                    Ok(c) => c,
                    Err(e) => {
                        error!("wifi: driver start failed: {e:?}");
                        set_now(WifiNow::Error(WifiErr::RadioInit));
                        want_changed(WifiWant::Station).await;
                        continue;
                    }
                };
                // A new driver runs its own default power saving.
                PS_APPLIED.store(PS_UNKNOWN, Ordering::Release);
                apply_power_save(&mut ctl);
                crate::net::apply_max_tx_power(&mut ctl, first_start);
                first_start = false;
                info!(
                    "wifi: driver started, internal heap {} bytes free",
                    internal_free()
                );
                let _ = select(handheld_station(&mut ctl, stack), station_control()).await;
                if ctl.is_connected() {
                    let _ = with_timeout(
                        Duration::from_millis(LEAVE_TIMEOUT_MS),
                        ctl.disconnect_async(),
                    )
                    .await;
                }
                // Dropping the controller stops and de-initialises the driver.
                drop(ctl);
                #[cfg(feature = "lua-apps")]
                apps::wifi_release();
                set_now(WifiNow::Off);
                info!(
                    "wifi: driver stopped, internal heap {} bytes free",
                    internal_free()
                );
            }
        }
    }
}

/// What the manager needs for the hotspot: nothing without the feature.
#[cfg(not(feature = "handheld-hotspot"))]
type ApParts = ();
/// What the manager needs for the hotspot.
#[cfg(feature = "handheld-hotspot")]
type ApParts = Ap;

/// The hotspot's stack (built on its first use) and what building it needs.
#[cfg(feature = "handheld-hotspot")]
struct Ap {
    spawner: Spawner,
    seed: u64,
    stack: Option<Stack<'static>>,
}

/// Waits until the hotspot is no longer wanted, or its key changed from `generation`.
#[cfg(feature = "handheld-hotspot")]
async fn hotspot_changed(generation: u32) {
    while wanted() == WifiWant::Hotspot && key_generation() == generation {
        CTL_WAKE.wait().await;
    }
}

/// As [`hotspot_changed`], while the driver does not run.
#[cfg(all(feature = "handheld-hotspot", feature = "lua-apps"))]
async fn hotspot_idle(generation: u32) {
    while wanted() == WifiWant::Hotspot && key_generation() == generation {
        // Each time, as in `want_changed`.
        apps::wifi_release();
        CTL_WAKE.wait().await;
    }
}
#[cfg(all(feature = "handheld-hotspot", not(feature = "lua-apps")))]
use hotspot_changed as hotspot_idle;

/// One hotspot: WPA2 with the key set now, until it is no longer wanted or its key changes.
/// Without a key, or when the stack or the driver fails, it reports the error and waits for
/// the next change instead.
#[cfg(feature = "handheld-hotspot")]
async fn run_hotspot(wifi: &mut WIFI<'static>, ap: &mut Ap, first_start: bool) {
    use crate::net::StartError;
    use crate::net::softap::{self, AP_SSID};

    let Some((key, generation)) = hotspot_key() else {
        warn!("hotspot: not started: no key");
        set_now(WifiNow::Error(WifiErr::NoKey));
        hotspot_idle(key_generation()).await;
        return;
    };
    if ap.stack.is_none() {
        match softap::handheld_ap_stack(ap.spawner, ap.seed) {
            Ok(s) => {
                AP_LOCAL.0.set(Some(s));
                ap.stack = Some(s);
            }
            Err(e) => {
                error!("hotspot: stack not built: {e:?}");
                set_now(WifiNow::Error(match e {
                    StartError::NoMemory => WifiErr::NoMemory,
                    StartError::Spawn => WifiErr::Thread,
                    StartError::RadioInit | StartError::Wifi | StartError::Tls => {
                        WifiErr::RadioInit
                    }
                }));
                drop(key);
                hotspot_idle(generation).await;
                return;
            }
        }
    }
    set_now(WifiNow::Joining);
    // As for the station.
    #[cfg(feature = "lua-apps")]
    {
        app_gate::claim(&Side, apps::gone).await;
        if wanted() != WifiWant::Hotspot || key_generation() != generation {
            return;
        }
    }
    let config = crate::net::coex_wifi_config(ControllerConfig::default());
    let mut ctl = match WifiController::new(wifi.reborrow(), config) {
        Ok(c) => c,
        Err(e) => {
            error!("hotspot: driver start failed: {e:?}");
            set_now(WifiNow::Error(WifiErr::RadioInit));
            drop(key);
            hotspot_idle(generation).await;
            return;
        }
    };
    crate::net::apply_max_tx_power(&mut ctl, first_start);
    // The configuration holds a copy of the key in esp-radio's `Password`, which has no
    // zeroize: it is dropped right after use. The driver keeps its own copy while it runs.
    let set = match softap::handheld_ap_config(&key) {
        Some(cfg) => ctl.set_config(&cfg).is_ok(),
        None => false,
    };
    if !set {
        error!("hotspot: the driver refused the access point");
        drop(ctl);
        set_now(WifiNow::Error(WifiErr::RadioInit));
        drop(key);
        hotspot_idle(generation).await;
        return;
    }
    // The mode change restarted the driver: its TX power again.
    crate::net::apply_max_tx_power(&mut ctl, false);
    softap::reset_stations();
    let mut shown = Zeroizing::new(HString::<KEY_LEN>::new());
    for &c in key.iter() {
        // KEY_LEN ASCII characters fit exactly.
        let _ = shown.push(char::from(c));
    }
    drop(key);
    // Shown only while this key is still the one set: a close between the two would otherwise
    // leave a copy behind (`set_hotspot_key` wipes the shown copy after changing the setting).
    HOTSPOT_KEY.lock(|k| {
        if k.borrow().generation == generation && wanted() == WifiWant::Hotspot {
            set_now(WifiNow::Hotspot {
                ssid: AP_SSID,
                key: shown,
            });
        }
    });
    info!(
        "hotspot: up (WPA2), internal heap {} bytes free",
        internal_free()
    );
    let _ = select(softap::watch_stations(&ctl), hotspot_changed(generation)).await;
    // Dropping the controller stops the access point (every station is deauthenticated) and
    // de-initialises the driver.
    drop(ctl);
    #[cfg(feature = "lua-apps")]
    apps::wifi_release();
    NOW.lock(|n| {
        let mut n = n.borrow_mut();
        if matches!(&*n, WifiNow::Hotspot { .. }) {
            *n = WifiNow::Off;
        }
    });
    info!(
        "hotspot: stopped, internal heap {} bytes free",
        internal_free()
    );
}
