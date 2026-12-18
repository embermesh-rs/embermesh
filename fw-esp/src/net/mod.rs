//! The network side on the ESP32-S3 (feature `net`).
//!
//! The broker uplink (feature `wifi`): the WiFi station ([`wifi`]), the embassy-net TCP/IP stack
//! (DHCP, DNS, TCP, and UDP for SNTP), TLS 1.2 to the brokers ([`tls`]), the clock task (one SNTP
//! query per address lease, [`sntp`]), one [`conn::EspConnector`] per broker slot (the
//! `em_app::uplink::Connector` its MQTT session runs over), and the OTA upload page on the
//! station's address ([`ota_http`], off until `start ota`).
//!
//! The OTA hotspot (feature `ota`, the companion, repeater and room-server images in their OTA
//! mode): the access point ([`softap`]), its DHCP server ([`dhcpd`]) and the upload page
//! ([`ota_http`]).
//!
//! The companion's WiFi (feature `companion-wifi`, next to BLE through esp-radio's coexistence):
//! the same station loop ([`wifi`]) with the companion's fixed settings, DHCP, and the TCP
//! companion port ([`tcp_companion`]), on the main executor; no TLS.
//!
//! [`start`] runs the uplink on its own executor, on an esp-rtos thread of core 0 below the
//! mesh: the mesh thread is raised to priority 3, the network thread runs at 1. A TLS handshake
//! (half a second of software ECC) then only delays other network work; the mesh and the radio
//! keep running. Everything that touches the stack lives on that thread: the WiFi task, the
//! stack runner, the clock task, one session task per broker slot up to [`crate::broker_limit`]
//! (`em_app::uplink::uplink_run`), and the upload page's listeners. The mesh side reaches them
//! only through `em_app::uplink::UPLINK` (critical-section state, never blocking) and atomics.
//!
//! A slot's buffers (MQTT, 4 KiB + 2 KiB TCP) come from the heap the first time the slot is
//! enabled and stay for the run; slots never enabled cost nothing but their task's state. With
//! the PSRAM in the heap (`crate::chip::psram`), they and MbedTLS's session state go there.
//!
//! The TLS randomness comes from the firmware's health-tested TRNG ([`tls::TlsRng`] over a
//! key-grade `em_app::CryptoHwRng`), never from MbedTLS's or the radio blob's own sources.
//!
//! The parts above `cfg(target_os = "none")` in the submodules are hardware-free and are tested
//! on the host.

#[cfg(feature = "wifi-station")]
pub mod conn;
// coex-spike: `coex-spike-sta-ota` has no hotspot. The handheld's live hotspot uses it too.
#[cfg(any(
    all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")),
    feature = "handheld-hotspot"
))]
pub mod dhcpd;
#[cfg(feature = "ota")]
pub mod ota_http;
#[cfg(feature = "wifi-station")]
pub mod sntp;
// coex-spike: `coex-spike-sta-ota` has no hotspot. The handheld's live hotspot uses it too.
#[cfg(any(
    all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")),
    feature = "handheld-hotspot"
))]
pub mod softap;
#[cfg(feature = "companion-wifi")]
pub mod tcp_companion;
// The handheld's update URL fetcher uses the same TLS session code (`handheld::fetch`).
#[cfg(any(feature = "wifi-station", feature = "handheld-ota"))]
pub mod tls;
#[cfg(any(
    feature = "wifi-station",
    feature = "companion-wifi",
    feature = "handheld-ota"
))]
pub mod wifi;

/// Why bringing the network up failed. The mesh runs on without it in every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartError {
    /// The radio or the WiFi driver did not initialise.
    RadioInit,
    /// The WiFi driver refused its settings.
    Wifi,
    /// MbedTLS was already set up (a second call).
    Tls,
    /// A task could not be spawned (a second call).
    Spawn,
    /// The heap could not hold the buffers (the OTA hotspot takes them at its start) or the
    /// network thread's stack.
    NoMemory,
}

impl core::fmt::Display for StartError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::RadioInit => "WiFi radio init failed",
            Self::Wifi => "WiFi settings refused",
            Self::Tls => "TLS already initialised",
            Self::Spawn => "network task spawn failed",
            Self::NoMemory => "out of memory",
        })
    }
}

impl core::error::Error for StartError {}

/// The WiFi maximum TX power, in 0.25 dBm units (range 8 to 84, 2 to 20 dBm), applied to the
/// station and to the OTA hotspot.
///
/// esp-radio 1.0.0-beta.1 sets 20 (5 dBm) inside `WifiController::new`, about 15 dB below
/// ESP-IDF's own default (about 20 dBm). With that, an access point hears the node at -80 to
/// -84 dBm where other firmware on the same board is heard at -54 dBm, so the uplink and the
/// upload page lose frames and links. We raise it. esp-radio warns that values above about 65
/// (16 dBm) have been reported to cause authentication failures on some hardware (weak
/// antennas, "Connection failures on boards with a weak antenna" in its WiFi docs): if a board
/// cannot join, lower this. 78 is 19.5 dBm.
///
/// Bench builds override it with the build environment variable `EM_WIFI_TX_POWER` (8 to 84,
/// see `tools/coex-spike.sh --wifi-tx-power`); a value out of range stops the build.
pub const WIFI_TX_POWER: i8 = crate::pure::build_num::env_num(
    option_env!("EM_WIFI_TX_POWER"),
    78,
    WIFI_TX_POWER_MIN,
    WIFI_TX_POWER_MAX,
) as i8;

/// The lowest TX power esp-radio accepts (0.25 dBm units).
pub const WIFI_TX_POWER_MIN: u32 = 8;
/// The highest TX power esp-radio accepts (0.25 dBm units).
pub const WIFI_TX_POWER_MAX: u32 = 84;

/// Sets [`WIFI_TX_POWER`] on a started WiFi driver. A refusal is logged and the WiFi start goes
/// on. `log_ok` logs the success too (the boot line); a repeat after a reconfiguration passes
/// `false`. There is no read-back: `esp_wifi_get_max_tx_power` is not in esp-radio's public API.
/// The lines are `info!`/`warn!`, so `quiet-logs` (`log/release_max_level_off`) drops them.
#[cfg(all(target_os = "none", feature = "net"))]
pub(crate) fn apply_max_tx_power(ctl: &mut esp_radio::wifi::WifiController<'_>, log_ok: bool) {
    match ctl.set_max_tx_power(WIFI_TX_POWER) {
        Ok(()) if log_ok => log::info!(
            "wifi: max TX power set to {} ({}.{:02} dBm)",
            WIFI_TX_POWER,
            WIFI_TX_POWER / 4,
            (WIFI_TX_POWER % 4) * 25
        ),
        Ok(()) => {}
        Err(e) => log::warn!("wifi: max TX power {WIFI_TX_POWER} refused: {e:?}"),
    }
}

/// The WiFi driver's buffers next to BLE (features `companion-wifi` and `handheld-ota`): 8 static
/// and 16 dynamic RX buffers, 16 dynamic TX buffers, A-MPDU on receive and off on transmit. A
/// little more than the coexistence trial's 6/12/12 (which also had TLS sessions in internal
/// RAM); provisional until the hardware test measures the internal heap with both radios up.
#[cfg(all(
    target_os = "none",
    any(feature = "companion-wifi", feature = "handheld-ota")
))]
pub fn coex_wifi_config(c: esp_radio::wifi::ControllerConfig) -> esp_radio::wifi::ControllerConfig {
    c.with_static_rx_buf_num(8)
        .with_dynamic_rx_buf_num(16)
        .with_dynamic_tx_buf_num(16)
        .with_ampdu_rx_enable(true)
        .with_ampdu_tx_enable(false)
}

/// The station's state as the rest of the firmware sees it: whether the link is up with a
/// lease, and its address. Shared by the uplink (feature `wifi`) and the companion (feature
/// `companion-wifi`); neither needs TLS for it.
#[cfg(all(
    target_os = "none",
    any(feature = "wifi-station", feature = "companion-wifi")
))]
mod sta {
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use super::NetStack;

    /// Whether the station is associated and the stack has an address (the WiFi task's view).
    static LINK_READY: AtomicBool = AtomicBool::new(false);

    /// The station's IPv4 address (big-endian octets in a `u32`; 0 while there is none), kept
    /// by [`sta_addr_task`].
    static STA_ADDR: AtomicU32 = AtomicU32::new(0);

    /// Whether the WiFi task has the link up.
    pub(crate) fn link_ready() -> bool {
        LINK_READY.load(Ordering::Acquire)
    }

    /// Records the link going up (a lease) or down.
    pub(crate) fn set_link_ready(up: bool) {
        LINK_READY.store(up, Ordering::Release);
    }

    /// The station's IPv4 address while the link is up with a lease.
    pub fn sta_addr() -> Option<[u8; 4]> {
        let a = STA_ADDR.load(Ordering::Acquire);
        (link_ready() && a != 0).then(|| a.to_be_bytes())
    }

    /// Keeps the address [`sta_addr`] reads current from the stack's configuration.
    #[embassy_executor::task]
    pub(crate) async fn sta_addr_task(stack: NetStack) -> ! {
        loop {
            stack.wait_config_up().await;
            if let Some(v4) = stack.config_v4() {
                STA_ADDR.store(
                    u32::from_be_bytes(v4.address.address().octets()),
                    Ordering::Release,
                );
            }
            stack.wait_config_down().await;
            STA_ADDR.store(0, Ordering::Release);
        }
    }
}

#[cfg(all(
    target_os = "none",
    any(feature = "wifi-station", feature = "companion-wifi")
))]
pub use sta::sta_addr;
#[cfg(all(
    target_os = "none",
    any(feature = "wifi-station", feature = "companion-wifi")
))]
pub(crate) use sta::{link_ready, set_link_ready, sta_addr_task};

/// The stack handle type the submodules share.
#[cfg(target_os = "none")]
pub(crate) type NetStack = embassy_net::Stack<'static>;

/// Moves `v` to the heap for the rest of the run, or gives `None` when the heap cannot hold it
/// (never a panic, unlike `Box::new`). `v` is built on the stack first.
#[cfg(all(
    target_os = "none",
    any(
        all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")),
        feature = "handheld-ota"
    )
))]
pub(crate) fn try_leak<T>(v: T) -> Option<&'static mut T> {
    extern crate alloc;
    let mut holder = alloc::vec::Vec::new();
    holder.try_reserve_exact(1).ok()?;
    // Reserved above: the push does not allocate.
    holder.push(v);
    holder.leak().first_mut()
}

#[cfg(all(target_os = "none", feature = "wifi-station"))]
pub use hw::{NetCore, NetParts, TlsRngT, internal_free, start, start_link};

#[cfg(all(target_os = "none", feature = "wifi-station"))]
mod hw {
    extern crate alloc;

    use alloc::vec::Vec;
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use em_app::uplink::{MqttBufs, UPLINK, uplink_run};
    use em_app::{CryptoHwRng, TestedRng};
    use embassy_executor::Spawner;
    use embassy_net::{Config, DhcpConfig, Runner, StackResources};
    use embassy_sync::blocking_mutex::Mutex;
    use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
    use embassy_time::Timer;
    use embermesh::uplink::{BrokerCfg, MAX_BROKERS, UplinkCommon};
    use esp_alloc::MemoryCapability;
    use esp_hal::peripherals::{RSA, SHA, WIFI};
    use esp_radio::wifi::{ControllerConfig, Interface, PowerSaveMode, WifiController};
    use log::{error, info, warn};
    use mbedtls_rs::Tls;
    use mbedtls_rs_sys_esp::{EspAccel, EspAccelQueue, EspHooksGuard};
    use meshcore::rng::Rng as _;
    use static_cell::{ConstStaticCell, StaticCell};

    use super::conn::{EspConnector, TCP_RX, TCP_TX};
    use super::ota_http::{PageNames, spawn_ota_http};
    use super::sntp::{SntpBufs, clock_task};
    use super::tls::TlsRng;
    use super::{NetStack, StartError};
    use crate::chip::rng::EspEntropy;
    use crate::pure::net_limits;

    /// The TLS random source: the key-grade handle of the firmware's TRNG cell.
    pub type TlsRngT = TlsRng<CryptoHwRng<EspEntropy>>;

    /// The peripherals the network side takes.
    pub struct NetParts {
        /// The WiFi radio.
        pub wifi: WIFI<'static>,
        /// The SHA accelerator (MbedTLS digests).
        pub sha: SHA<'static>,
        /// The RSA accelerator (MbedTLS modular exponentiation).
        pub rsa: RSA<'static>,
    }

    impl core::fmt::Debug for NetParts {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("NetParts").finish_non_exhaustive()
        }
    }

    /// Sockets of the stack: the base sockets (DHCP, DNS, SNTP, the upload page's two
    /// listeners) and one per broker slot. Sized for every slot, because a socket the set cannot
    /// hold is a panic in the stack.
    const SOCKETS: usize = net_limits::sockets(MAX_BROKERS);
    const _: () = assert!(net_limits::SLOTS_WITH_PSRAM <= MAX_BROKERS);

    /// The network thread's stack (esp-rtos allocates it from internal memory), 20 KiB.
    ///
    /// What it has to hold, from a static stack-depth analysis of the images (bytes, rounded):
    ///
    /// - A TLS handshake with the WiFi driver's calls peaks at about 10 KiB.
    /// - The signed upload is deeper: the upload page's `http_task` poll takes 5,900, then
    ///   `Identity::verify` (the package's Ed25519 check) 5,300 and the NAF table it builds 2,000,
    ///   for a peak of about 14,100 on the thread alone. With the stack at 16 KiB the usable part
    ///   (before esp-rtos's guard) is 16,400, which leaves 2,300 spare.
    /// - The thread does not own all of that room. The radio's interrupt executor (level 2: the
    ///   `radio_task` poll, about 3,300 with its context) and the level-1 handlers (GPIO, the WiFi
    ///   MAC, up to about 1,500) run on the stack of whatever they interrupt, and the signature
    ///   check can be interrupted at its deepest. Both nested: about 4,800 more, so the worst
    ///   case is 1,000 to 2,600 past the guard at 16 KiB. That reset a T-Deck during signature
    ///   checks. Splitting the frames with `#[inline(never)]` did not shrink them on these images
    ///   (measured), so the stack grows instead: at 20 KiB the worst case has about 1,500 left.
    ///
    /// Cost: 4 KiB of internal RAM, taken from the heap the WiFi driver and the TLS sessions
    /// share; `net: up` logs what is free after it. It changes the WiFi images only.
    const NET_STACK: usize = 20 * 1024;
    /// The stack guard offset esp-rtos builds with: `ESP_HAL_CONFIG_STACK_GUARD_OFFSET` when
    /// set for the build (as esp-rtos reads it), else its default.
    const GUARD_OFFSET: usize = match option_env!("ESP_HAL_CONFIG_STACK_GUARD_OFFSET") {
        Some(v) => match net_limits::parse_usize(v) {
            Some(n) => n,
            None => net_limits::DEFAULT_STACK_GUARD_OFFSET,
        },
        None => net_limits::DEFAULT_STACK_GUARD_OFFSET,
    };
    /// The block esp-rtos allocates for the thread's stack, by its own formula. Its debug-build
    /// extra (6 KiB at opt-level 0 or 1) follows the opt-level esp-rtos is built at, which
    /// `build.rs` reads the way esp-rtos's own build script does (both profiles use "s" today,
    /// so it adds nothing).
    const NET_STACK_BLOCK: usize = net_limits::rtos_stack_bytes(
        NET_STACK,
        GUARD_OFFSET,
        matches!(env!("EM_RTOS_DEBUG_BUILD").as_bytes(), b"1"),
    );
    /// esp-rtos's task record, allocated from internal memory next to the stack (a few hundred
    /// bytes); kept generous.
    const NET_TASK_RECORD: usize = 1024;
    /// The alignment esp-rtos allocates the stack with.
    const NET_STACK_ALIGN: usize = 16;
    /// The network thread's priority: below the mesh thread and the radio driver's timer
    /// thread (2).
    const NET_PRIO: u32 = 1;
    /// The mesh (main) thread's priority once the network thread runs.
    const MESH_PRIO: usize = 3;
    /// Wait before a slot tries again to get its buffers from the heap.
    const ALLOC_RETRY_S: u64 = 60;

    /// Counts address leases: the clock task runs SNTP once per new value.
    static BIND_GEN: AtomicU32 = AtomicU32::new(0);
    /// The lease the clock task last finished its SNTP attempt for.
    static CLOCK_GEN: AtomicU32 = AtomicU32::new(0);
    /// [`start`] ran.
    static STARTED: AtomicBool = AtomicBool::new(false);

    /// What [`start`] hands to the network thread.
    struct Handover {
        parts: NetParts,
        names: Option<PageNames>,
    }

    /// The hand-over slot between [`start`] (mesh thread) and the network thread.
    static HANDOVER: Mutex<CriticalSectionRawMutex, RefCell<Option<Handover>>> =
        Mutex::new(RefCell::new(None));

    /// The current lease count.
    pub(crate) fn bind_gen() -> u32 {
        BIND_GEN.load(Ordering::Acquire)
    }

    /// The lease the clock task last tried SNTP for.
    pub(crate) fn clock_gen() -> u32 {
        CLOCK_GEN.load(Ordering::Acquire)
    }

    /// Records that the clock task finished its SNTP attempt for `lease`.
    pub(crate) fn set_clock_gen(lease: u32) {
        CLOCK_GEN.store(lease, Ordering::Release);
    }

    /// Records the link going up (a new lease) or down, here and in the shared uplink state.
    ///
    /// The shared flag is set before the connector can see the link up and cleared on every
    /// drop: the session ends when it reads false (its stream borrows the connector, so it
    /// cannot ask the connector itself).
    pub(crate) fn set_link(up: bool) {
        if up {
            UPLINK.set_wifi_ready(true);
            BIND_GEN.fetch_add(1, Ordering::AcqRel);
            super::set_link_ready(true);
        } else {
            super::set_link_ready(false);
            UPLINK.set_wifi_ready(false);
        }
    }

    /// What every slot's connector shares: the stack and the one MbedTLS instance.
    #[derive(Clone, Copy)]
    pub struct NetCore {
        stack: NetStack,
        tls: &'static Tls<'static>,
    }

    impl core::fmt::Debug for NetCore {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("NetCore")
                .field("config_up", &self.stack.is_config_up())
                .finish_non_exhaustive()
        }
    }

    impl NetCore {
        /// A slot's connector over `io`, its TCP buffers (receive first, then transmit; see
        /// [`slot_memory`]).
        pub fn connector(&self, io: &'static mut [u8]) -> EspConnector {
            EspConnector::new(self.stack, self.tls, io)
        }
    }

    /// A slot's buffers from the heap, for the rest of the run: its MQTT buffers and its TCP
    /// buffers (one block, [`TCP_RX`] then [`TCP_TX`]). `None`, with nothing kept, when the heap
    /// cannot hold both. With the PSRAM in the heap they land there.
    fn slot_memory() -> Option<(&'static mut MqttBufs, &'static mut [u8])> {
        let mut io: Vec<u8> = Vec::new();
        io.try_reserve_exact(TCP_RX + TCP_TX).ok()?;
        let mut mqtt: Vec<MqttBufs> = Vec::new();
        // On failure `io` is dropped here, so nothing leaks on a retry.
        mqtt.try_reserve_exact(1).ok()?;
        io.resize(TCP_RX + TCP_TX, 0);
        // Reserved above: neither the resize nor the push allocates.
        mqtt.push(MqttBufs::new());
        let mqtt = mqtt.leak().first_mut()?;
        Some((mqtt, io.leak()))
    }

    /// Whether `slot` is enabled now, and its generation. The settings copies are wiped when
    /// they drop.
    fn slot_enabled(slot: usize) -> (u32, bool) {
        let mut common = UplinkCommon::BLANK;
        let mut cfg = BrokerCfg::BLANK;
        let generation = UPLINK.snapshot(slot, &mut common, &mut cfg);
        (generation, generation != 0 && cfg.enabled)
    }

    /// One broker slot: waits until the slot is first enabled, takes its buffers from the heap
    /// (once; they stay when the slot is turned off again), then runs its session forever.
    /// WebSocket keys and frame masks come from the slot's own handle of the tested TRNG.
    #[embassy_executor::task(pool_size = MAX_BROKERS)]
    async fn slot_task(slot: usize, core: NetCore) -> ! {
        loop {
            let (generation, on) = slot_enabled(slot);
            if on {
                break;
            }
            UPLINK.slot_changed(slot, generation).await;
        }
        let (bufs, io) = loop {
            if let Some(m) = slot_memory() {
                break m;
            }
            error!("uplink {slot}: no heap for the session buffers, retrying in {ALLOC_RETRY_S} s");
            Timer::after_secs(ALLOC_RETRY_S).await;
        };
        info!(
            "uplink {slot}: buffers ready, heap {} bytes free",
            esp_alloc::HEAP.free()
        );
        note_heap();
        let mut conn = core.connector(io);
        uplink_run(slot, &mut conn, crate::RNG.tested_rng(), &UPLINK, bufs).await
    }

    /// Free internal heap (the WiFi driver and the thread stacks come from it; with the PSRAM
    /// in the heap, [`esp_alloc::HEAP`]'s total hides it).
    pub fn internal_free() -> usize {
        esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into())
    }

    /// Records the heap now for `get uplink.heap` (internal and PSRAM free, and the lowest
    /// internal free so far).
    pub(crate) fn note_heap() {
        let psram = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
        UPLINK.note_heap(internal_free(), psram);
    }

    /// Starts the broker uplink on its own thread: hands `parts` and the upload page's `names`
    /// (`None`: no upload page on the station) over, raises the calling (mesh) thread above it,
    /// and creates the thread. The thread then brings WiFi, the stack and TLS up and spawns the
    /// WiFi, stack, clock, session and upload-page tasks on its executor; a failure there is
    /// logged and leaves the mesh running without the uplink. Call once, from the mesh thread,
    /// after the scheduler started.
    ///
    /// # Errors
    ///
    /// [`StartError::Spawn`] on a second call; [`StartError::NoMemory`] when the internal heap
    /// has no free block that holds the thread's stack (esp-rtos would panic on it). Nothing
    /// runs then.
    pub fn start(parts: NetParts, names: Option<PageNames>) -> Result<(), StartError> {
        if STARTED.swap(true, Ordering::AcqRel) {
            return Err(StartError::Spawn);
        }
        if !thread_memory_fits() {
            error!(
                "net: no internal heap block of {} bytes for the thread's stack ({} bytes free)",
                NET_STACK_BLOCK,
                internal_free()
            );
            return Err(StartError::NoMemory);
        }
        HANDOVER.lock(|h| *h.borrow_mut() = Some(Handover { parts, names }));
        // The mesh above the network: a handshake on the network thread cannot delay it.
        esp_rtos::CurrentThreadHandle::get().set_priority(MESH_PRIO);
        create_net_thread();
        Ok(())
    }

    /// Whether the internal heap can hold the network thread now: one block for its stack (with
    /// esp-rtos's guard and alignment) and one for its task record, tried for real and given
    /// back. The free total is not enough: the heap may be split into smaller blocks, and esp-rtos
    /// panics when its allocation fails. Only the mesh thread and the radio driver allocate
    /// between this check and the thread creation, and they keep their memory, so a block found
    /// free stays free.
    #[allow(unsafe_code)] // A heap probe, see the SAFETY comments.
    fn thread_memory_fits() -> bool {
        use core::alloc::{GlobalAlloc, Layout};
        let internal = MemoryCapability::Internal.into();
        let (Ok(stack), Ok(record)) = (
            Layout::from_size_align(NET_STACK_BLOCK, NET_STACK_ALIGN),
            Layout::from_size_align(NET_TASK_RECORD, NET_STACK_ALIGN),
        ) else {
            return false;
        };
        // SAFETY: `alloc_caps` is the heap's own allocation call with a non-zero layout; a null
        // result is checked before use.
        let s = unsafe { esp_alloc::HEAP.alloc_caps(internal, stack) };
        if s.is_null() {
            return false;
        }
        // SAFETY: as above.
        let r = unsafe { esp_alloc::HEAP.alloc_caps(internal, record) };
        let fits = !r.is_null();
        // SAFETY: each non-null pointer came from `esp_alloc::HEAP` with this layout just above
        // and was never used or handed out; it is given back once.
        unsafe {
            if fits {
                esp_alloc::HEAP.dealloc(r, record);
            }
            esp_alloc::HEAP.dealloc(s, stack);
        }
        fits
    }

    /// Creates the network thread on core 0.
    #[allow(unsafe_code)] // esp-rtos thread creation, see the SAFETY comment.
    fn create_net_thread() {
        // SAFETY: the parameter is null and `net_thread` never reads it, so there is no data
        // whose lifetime or `Send`-ness the thread could violate. `net_thread` takes everything
        // it needs from `HANDOVER`, a critical-section mutex. The stack size covers the
        // handshake (measured), and `start` checked the internal heap has a block for it
        // (`thread_memory_fits`). Called once (`STARTED`).
        unsafe {
            esp_radio_rtos_driver::task_create(
                "net",
                net_thread,
                core::ptr::null_mut(),
                NET_PRIO,
                Some(0),
                NET_STACK,
            );
        }
    }

    /// The network thread: a thread-mode executor of its own (its wake flag binds to this
    /// thread), running [`net_main`].
    extern "C" fn net_thread(_: *mut core::ffi::c_void) {
        static EXEC: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
        let Some(exec) = EXEC.try_init(esp_rtos::embassy::Executor::new()) else {
            error!("net: thread started twice");
            return;
        };
        exec.run(|s| match net_main(s) {
            Ok(t) => s.spawn(t),
            Err(_) => error!("net: cannot spawn the network main task"),
        })
    }

    /// Brings the uplink up on the network thread (see [`start`]).
    #[embassy_executor::task]
    async fn net_main(spawner: Spawner) {
        let Some(Handover { parts, names }) = HANDOVER.lock(|h| h.borrow_mut().take()) else {
            error!("net: no peripherals handed over");
            return;
        };
        // TLS takes a key-grade handle of the TRNG (its startup test runs again here).
        let rng = match crate::RNG.confirm() {
            Ok(r) => r,
            Err(e) => {
                error!("net: entropy source rejected: {e:?}; no uplink");
                return;
            }
        };
        match bring_up(spawner, parts, rng, names) {
            Ok(slots) => info!(
                "net: up on its thread, {slots} broker slot(s), heap {} bytes free ({} internal)",
                esp_alloc::HEAP.free(),
                internal_free()
            ),
            Err(e) => error!("net: {e}; no uplink"),
        }
    }

    /// [`net_main`]'s work: the link, then one session task per slot up to the cap, then the
    /// upload page when `names` is given. Returns the slot count.
    fn bring_up(
        spawner: Spawner,
        parts: NetParts,
        rng: CryptoHwRng<EspEntropy>,
        names: Option<PageNames>,
    ) -> Result<usize, StartError> {
        let core = start_core(spawner, parts, rng, crate::RNG.tested_rng())?;
        let slots = crate::broker_limit();
        for slot in 0..slots {
            spawner.spawn(slot_task(slot, core).map_err(|_| StartError::Spawn)?);
        }
        let Some(names) = names else {
            return Ok(slots);
        };
        // The uplink stays up when the page cannot start; `start ota` then says so.
        let page = super::sta_addr_task(core.stack)
            .map(|t| spawner.spawn(t))
            .map_err(|_| StartError::Spawn)
            .and_then(|()| spawn_ota_http(spawner, core.stack, false, names));
        if let Err(e) = page {
            warn!("net: upload page not started: {e}");
        }
        Ok(slots)
    }

    /// The link alone, on `spawner`'s executor: the accelerators, TLS, the WiFi station and the
    /// stack, with the WiFi, stack and clock tasks spawned. Returns one connector with heap
    /// buffers for the caller to drive (the dev spike does; the firmware uses [`start`]).
    ///
    /// # Errors
    ///
    /// [`StartError`] for the step that failed; [`StartError::NoMemory`] when the heap cannot
    /// hold the connector's buffers.
    pub fn start_link(
        spawner: Spawner,
        parts: NetParts,
        rng: CryptoHwRng<EspEntropy>,
        nonce_rng: TestedRng<EspEntropy>,
    ) -> Result<EspConnector, StartError> {
        let core = start_core(spawner, parts, rng, nonce_rng)?;
        let mut io: Vec<u8> = Vec::new();
        io.try_reserve_exact(TCP_RX + TCP_TX)
            .map_err(|_| StartError::NoMemory)?;
        io.resize(TCP_RX + TCP_TX, 0);
        Ok(core.connector(io.leak()))
    }

    /// The accelerators, TLS, the WiFi station and the stack; spawns the WiFi, stack and clock
    /// tasks (SNTP nonces from `nonce_rng`).
    fn start_core(
        spawner: Spawner,
        parts: NetParts,
        rng: CryptoHwRng<EspEntropy>,
        nonce_rng: TestedRng<EspEntropy>,
    ) -> Result<NetCore, StartError> {
        static TLS_RNG: StaticCell<TlsRngT> = StaticCell::new();
        static TLS: StaticCell<Tls<'static>> = StaticCell::new();
        static ACCEL: StaticCell<EspAccel<'static>> = StaticCell::new();
        static QUEUE: StaticCell<EspAccelQueue<'static, 'static>> = StaticCell::new();
        static HOOKS: StaticCell<EspHooksGuard<'static>> = StaticCell::new();
        static RESOURCES: StaticCell<StackResources<SOCKETS>> = StaticCell::new();
        static SNTP: ConstStaticCell<SntpBufs> = ConstStaticCell::new(SntpBufs::new());

        // The hardware accelerators first: the hooks must be in place before MbedTLS sets up
        // any state that uses them.
        let accel = ACCEL
            .try_init(EspAccel::new().with_sha(parts.sha).with_rsa(parts.rsa))
            .ok_or(StartError::Tls)?;
        let queue: &'static EspAccelQueue<'static, 'static> =
            QUEUE.try_init(accel.start()).ok_or(StartError::Tls)?;
        hook_accelerators(queue, &HOOKS)?;

        let mut rng = TlsRng::new(rng);
        let mut seed = [0u8; 8];
        rng.inner().fill_bytes(&mut seed);
        let tls_rng: &'static mut TlsRngT = TLS_RNG.try_init(rng).ok_or(StartError::Tls)?;
        // One MbedTLS instance for every slot; each session holds its own state.
        let tls: &'static Tls<'static> = TLS
            .try_init(Tls::new(tls_rng).map_err(|_| StartError::Tls)?)
            .ok_or(StartError::Tls)?;

        let config = ControllerConfig::default();
        // coex-spike: smaller WiFi buffers next to BLE.
        #[cfg(feature = "coex-spike")]
        let config = crate::spike::wifi_config(config);
        let mut controller = WifiController::new(parts.wifi, config).map_err(|e| {
            error!("wifi: init failed: {e:?}");
            StartError::RadioInit
        })?;
        // Modem sleep between beacons, as ZephCore's observer runs it.
        controller
            .set_power_saving(PowerSaveMode::Minimum)
            .map_err(|_| StartError::Wifi)?;
        // `new` has started the driver (it applies the initial station configuration, which
        // the power setting needs) and set esp-radio's 5 dBm; raise it.
        super::apply_max_tx_power(&mut controller, true);
        let station = Interface::try_station().ok_or(StartError::Wifi)?;
        let resources = RESOURCES
            .try_init(StackResources::new())
            .ok_or(StartError::Spawn)?;
        let (stack, runner) = embassy_net::new(
            station,
            Config::dhcpv4(DhcpConfig::default()),
            resources,
            u64::from_le_bytes(seed),
        );
        info!("net: WiFi station up, waiting for the configuration");

        let sntp = SNTP.try_take().ok_or(StartError::Spawn)?;
        spawner.spawn(net_runner_task(runner).map_err(|_| StartError::Spawn)?);
        spawner.spawn(super::wifi::wifi_task(controller, stack).map_err(|_| StartError::Spawn)?);
        spawner.spawn(clock_task(stack, sntp, nonce_rng).map_err(|_| StartError::Spawn)?);
        Ok(NetCore { stack, tls })
    }

    /// Registers the MbedTLS hooks of the accelerators `queue` services, for the rest of the run.
    #[allow(unsafe_code)] // MbedTLS's global hook registration, see the SAFETY comment.
    fn hook_accelerators(
        queue: &'static EspAccelQueue<'static, 'static>,
        slot: &'static StaticCell<EspHooksGuard<'static>>,
    ) -> Result<(), StartError> {
        // SAFETY: called once, before any MbedTLS state exists (`Tls::new` and every session
        // come after it in `start_core`), and the guard is kept in a static that is never
        // dropped, so MbedTLS state set up under the hooks never outlives them. `queue` is
        // 'static and never dropped either, so the hooked algorithms' work queues are serviced
        // for the whole run.
        let guard = unsafe { queue.hook() };
        slot.try_init(guard).map(|_| ()).ok_or(StartError::Tls)
    }

    /// Runs the TCP/IP stack.
    #[embassy_executor::task]
    async fn net_runner_task(mut runner: Runner<'static, Interface>) -> ! {
        runner.run().await
    }
}

#[cfg(all(target_os = "none", feature = "wifi-station"))]
pub(crate) use hw::{bind_gen, clock_gen, note_heap, set_clock_gen, set_link};
