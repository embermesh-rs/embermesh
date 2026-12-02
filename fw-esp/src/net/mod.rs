//! The network side on the ESP32-S3 (feature `net`).
//!
//! The observer (feature `wifi`): the WiFi station ([`wifi`]), the embassy-net TCP/IP stack
//! (DHCP, DNS, TCP, and UDP for SNTP), TLS 1.2 to the broker ([`tls`]), one SNTP query per
//! address lease ([`sntp`]), [`conn::EspConnector`], the `em_app::uplink::Connector` the MQTT
//! session runs over, and the OTA upload page on the station's address ([`ota_http`], off until
//! `start ota`).
//!
//! The OTA hotspot (feature `ota`, the companion, repeater and room-server images in their OTA
//! mode): the access point ([`softap`]), its DHCP server ([`dhcpd`]) and the upload page
//! ([`ota_http`]).
//!
//! [`start`] brings the observer's side up and spawns its tasks on the thread executor: the WiFi
//! task, the stack runner, the uplink session (`em_app::uplink::uplink_run` over the
//! connector), and the upload page's listeners. The heap holds only what esp-radio and MbedTLS
//! allocate; the packet path uses the static buffers here.
//!
//! The TLS randomness comes from the firmware's health-tested TRNG ([`tls::TlsRng`] over a
//! key-grade `em_app::CryptoHwRng`), never from MbedTLS's or the radio blob's own sources.
//!
//! The parts above `cfg(target_os = "none")` in the submodules are hardware-free and are tested
//! on the host.

#[cfg(feature = "wifi")]
pub mod conn;
#[cfg(feature = "ota")]
pub mod dhcpd;
#[cfg(feature = "ota")]
pub mod ota_http;
#[cfg(feature = "wifi")]
pub mod sntp;
#[cfg(feature = "ota")]
pub mod softap;
#[cfg(feature = "wifi")]
pub mod tls;
#[cfg(feature = "wifi")]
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
    /// The heap could not hold the buffers (the OTA hotspot takes them at its start).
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

/// The stack handle type the submodules share.
#[cfg(target_os = "none")]
pub(crate) type NetStack = embassy_net::Stack<'static>;

/// Moves `v` to the heap for the rest of the run, or gives `None` when the heap cannot hold it
/// (never a panic, unlike `Box::new`). `v` is built on the stack first.
#[cfg(all(target_os = "none", feature = "ota"))]
pub(crate) fn try_leak<T>(v: T) -> Option<&'static mut T> {
    extern crate alloc;
    let mut holder = alloc::vec::Vec::new();
    holder.try_reserve_exact(1).ok()?;
    // Reserved above: the push does not allocate.
    holder.push(v);
    holder.leak().first_mut()
}

#[cfg(all(target_os = "none", feature = "wifi"))]
pub use hw::{NetParts, TlsRngT, sta_addr, start, start_link};

#[cfg(all(target_os = "none", feature = "wifi"))]
mod hw {
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use em_app::uplink::{MqttBufs, UPLINK, uplink_run};
    use em_app::{CryptoHwRng, TestedRng};
    use embassy_executor::Spawner;
    use embassy_net::{Config, DhcpConfig, Runner, StackResources};
    use esp_hal::peripherals::{RSA, SHA, WIFI};
    use esp_radio::wifi::{ControllerConfig, Interface, PowerSaveMode, WifiController};
    use log::{error, info};
    use mbedtls_rs::Tls;
    use mbedtls_rs_sys_esp::{EspAccel, EspAccelQueue, EspHooksGuard};
    use meshcore::rng::Rng as _;
    use static_cell::{ConstStaticCell, StaticCell};

    use super::conn::EspConnector;
    use super::ota_http::{PageNames, spawn_ota_http};
    use super::tls::TlsRng;
    use super::{NetStack, StartError};
    use crate::chip::rng::EspEntropy;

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

    /// Sockets of the stack: DHCP, DNS, the broker's TCP, SNTP's UDP and the upload page's
    /// two listeners.
    const SOCKETS: usize = 6;

    /// Whether the station is associated and the stack has an address (the WiFi task's view).
    static LINK_READY: AtomicBool = AtomicBool::new(false);
    /// Counts address leases: the connector runs SNTP once per new value.
    static BIND_GEN: AtomicU32 = AtomicU32::new(0);

    /// Whether the WiFi task has the link up.
    pub(crate) fn link_ready() -> bool {
        LINK_READY.load(Ordering::Acquire)
    }

    /// The station's IPv4 address (big-endian octets in a `u32`; 0 while there is none), kept by
    /// [`sta_addr_task`] for the upload page's `start ota` reply.
    static STA_ADDR: AtomicU32 = AtomicU32::new(0);

    /// The station's IPv4 address while the link is up with a lease.
    pub fn sta_addr() -> Option<[u8; 4]> {
        let a = STA_ADDR.load(Ordering::Acquire);
        (link_ready() && a != 0).then(|| a.to_be_bytes())
    }

    /// Keeps [`STA_ADDR`] current from the stack's configuration.
    #[embassy_executor::task]
    async fn sta_addr_task(stack: NetStack) -> ! {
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

    /// The current lease count.
    pub(crate) fn bind_gen() -> u32 {
        BIND_GEN.load(Ordering::Acquire)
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
            LINK_READY.store(true, Ordering::Release);
        } else {
            LINK_READY.store(false, Ordering::Release);
            UPLINK.set_wifi_ready(false);
        }
    }

    /// Brings the WiFi station, the TCP/IP stack and TLS up, and spawns the WiFi, stack and
    /// uplink tasks and the upload page's listeners (off until `start ota`; `names` are what the
    /// page shows). Call once, from the thread executor, after the scheduler started.
    ///
    /// # Errors
    ///
    /// [`StartError`] for the step that failed; nothing is left running then except what was
    /// already spawned.
    pub fn start(
        spawner: Spawner,
        parts: NetParts,
        rng: CryptoHwRng<EspEntropy>,
        nonce_rng: TestedRng<EspEntropy>,
        names: PageNames,
    ) -> Result<(), StartError> {
        static BUFS: ConstStaticCell<MqttBufs> = ConstStaticCell::new(MqttBufs::new());
        let (connector, stack) = start_station(spawner, parts, rng, nonce_rng)?;
        let bufs = BUFS.try_take().ok_or(StartError::Spawn)?;
        spawner.spawn(uplink_task(connector, bufs).map_err(|_| StartError::Spawn)?);
        // The observer stays up when the page cannot start; `start ota` then says so.
        let page = sta_addr_task(stack)
            .map(|t| spawner.spawn(t))
            .map_err(|_| StartError::Spawn)
            .and_then(|()| spawn_ota_http(spawner, stack, false, names));
        if let Err(e) = page {
            error!("net: upload page not started: {e}");
        }
        Ok(())
    }

    /// The link part of [`start`]: the accelerators, TLS, the WiFi station and the stack, with
    /// the WiFi and stack tasks spawned. Returns the connector for the caller to run a session
    /// over ([`start`] hands it to the uplink task; the dev spike drives it itself).
    ///
    /// # Errors
    ///
    /// As [`start`].
    pub fn start_link(
        spawner: Spawner,
        parts: NetParts,
        rng: CryptoHwRng<EspEntropy>,
        nonce_rng: TestedRng<EspEntropy>,
    ) -> Result<EspConnector, StartError> {
        start_station(spawner, parts, rng, nonce_rng).map(|(c, _)| c)
    }

    /// [`start_link`], also returning the station's stack.
    fn start_station(
        spawner: Spawner,
        parts: NetParts,
        rng: CryptoHwRng<EspEntropy>,
        nonce_rng: TestedRng<EspEntropy>,
    ) -> Result<(EspConnector, NetStack), StartError> {
        static TLS_RNG: StaticCell<TlsRngT> = StaticCell::new();
        static ACCEL: StaticCell<EspAccel<'static>> = StaticCell::new();
        static QUEUE: StaticCell<EspAccelQueue<'static, 'static>> = StaticCell::new();
        static HOOKS: StaticCell<EspHooksGuard<'static>> = StaticCell::new();
        static RESOURCES: StaticCell<StackResources<SOCKETS>> = StaticCell::new();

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
        let tls = Tls::new(tls_rng).map_err(|_| StartError::Tls)?;

        let mut controller =
            WifiController::new(parts.wifi, ControllerConfig::default()).map_err(|e| {
                error!("wifi: init failed: {e:?}");
                StartError::RadioInit
            })?;
        // Modem sleep between beacons, as ZephCore's observer runs it.
        controller
            .set_power_saving(PowerSaveMode::Minimum)
            .map_err(|_| StartError::Wifi)?;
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

        let connector = EspConnector::new(stack, tls, nonce_rng).ok_or(StartError::Spawn)?;
        spawner.spawn(net_runner_task(runner).map_err(|_| StartError::Spawn)?);
        spawner.spawn(super::wifi::wifi_task(controller, stack).map_err(|_| StartError::Spawn)?);
        Ok((connector, stack))
    }

    /// Registers the MbedTLS hooks of the accelerators `queue` services, for the rest of the run.
    #[allow(unsafe_code)] // MbedTLS's global hook registration, see the SAFETY comment.
    fn hook_accelerators(
        queue: &'static EspAccelQueue<'static, 'static>,
        slot: &'static StaticCell<EspHooksGuard<'static>>,
    ) -> Result<(), StartError> {
        // SAFETY: called once, before any MbedTLS state exists (`Tls::new` and every session
        // come after it in `start`), and the guard is kept in a static that is never dropped,
        // so MbedTLS state set up under the hooks never outlives them. `queue` is 'static and
        // never dropped either, so the hooked algorithms' work queues are serviced for the
        // whole run.
        let guard = unsafe { queue.hook() };
        slot.try_init(guard).map(|_| ()).ok_or(StartError::Tls)
    }

    /// Runs the TCP/IP stack.
    #[embassy_executor::task]
    async fn net_runner_task(mut runner: Runner<'static, Interface>) -> ! {
        runner.run().await
    }

    /// Runs the MQTT session of broker slot 0 over the connector (WebSocket keys and masks
    /// from the health-tested TRNG).
    #[embassy_executor::task]
    async fn uplink_task(mut conn: EspConnector, bufs: &'static mut MqttBufs) -> ! {
        uplink_run(0, &mut conn, crate::RNG.tested_rng(), &UPLINK, bufs).await
    }
}

#[cfg(all(target_os = "none", feature = "wifi"))]
pub(crate) use hw::{bind_gen, link_ready, set_link};
