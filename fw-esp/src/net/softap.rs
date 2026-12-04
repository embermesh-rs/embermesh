//! The OTA hotspot: a WiFi access point with a fixed address, its DHCP server ([`super::dhcpd`])
//! and the station list.
//!
//! [`start_ap`] brings up the access point (SSID [`AP_SSID`], channel [`AP_CHANNEL`], at most
//! [`AP_MAX_STATIONS`] stations), the TCP/IP stack on [`AP_ADDR`]/[`AP_PREFIX`] with no DHCP
//! client, and three tasks: the stack runner, the access-point task (keeps the WiFi controller
//! alive and the list of associated stations current, frees the DHCP lease of a station that
//! leaves) and the DHCP server task.
//!
//! The access point is open unless the node's `ota.ap` pref is `password`. Then `start ota`
//! draws a fresh seed from the key-grade TRNG, keeps it in the retained block for the OTA-mode
//! boot and shows the key derived from it ([`passphrase`]: [`KEY_LEN`] characters of an
//! unambiguous alphabet, 80 bits) in its reply; the OTA-mode boot takes the seed (it serves one
//! boot) and runs WPA2 with that key. Without a seed in that mode the hotspot is not started:
//! it never falls back to an open one ([`ap_auth`]). The key is never logged. The admin password
//! plays no part: a key captured over the air must not lead to the node's admin login.
//!
//! The logs name no station: a station's MAC address is the phone's or laptop's, so only the
//! number of associated stations is logged.

/// The access point's SSID.
pub const AP_SSID: &str = "EmberMesh-OTA";
/// The access point's own address, the DHCP server and the router it hands out.
pub const AP_ADDR: [u8; 4] = [192, 168, 100, 1];
/// The prefix length of the hotspot's network (a /24).
pub const AP_PREFIX: u8 = 24;
/// The 2.4 GHz channel of the access point.
pub const AP_CHANNEL: u8 = 1;
/// The most stations the access point admits at once.
pub const AP_MAX_STATIONS: u16 = 4;

/// The `ota.ap` pref value for an open access point (the default).
pub const AP_MODE_OPEN: u8 = 0;
/// The `ota.ap` pref value for WPA2 with a fresh key per `start ota`.
pub const AP_MODE_PASSWORD: u8 = 1;

/// Characters of the WPA2 key (5 bits each: 80 bits).
pub const KEY_LEN: usize = 16;
/// The key's alphabet: Crockford's base 32 (digits and capitals without I, L, O and U), so no
/// two characters are easily mistaken for each other when the key is typed from a reply.
pub const KEY_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// The WPA2 key for a seed (the retained seed of the OTA-mode boot): the seed's first 80 bits,
/// 5 at a time, as [`KEY_ALPHABET`] characters.
pub fn passphrase(seed: [u32; 3]) -> [u8; KEY_LEN] {
    let mut bits = (u128::from(seed[0]) << 64) | (u128::from(seed[1]) << 32) | u128::from(seed[2]);
    let mut out = [0u8; KEY_LEN];
    for c in &mut out {
        *c = KEY_ALPHABET[(bits & 0x1F) as usize];
        bits >>= 5;
    }
    out
}

/// The seed for 12 random bytes (little-endian words).
pub fn seed_of(bytes: &[u8; 12]) -> [u32; 3] {
    let w = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    [w(0), w(4), w(8)]
}

/// How the access point authenticates stations.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ApAuth<'a> {
    /// Open: anyone in range may join.
    Open,
    /// WPA2-PSK with this passphrase (the session key).
    Wpa2(&'a [u8]),
}

impl core::fmt::Debug for ApAuth<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // Never the passphrase.
        f.write_str(match self {
            Self::Open => "Open",
            Self::Wpa2(_) => "Wpa2",
        })
    }
}

/// Why the access point cannot start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApAuthError {
    /// `ota.ap` is `password`, but this boot has no session key (the retained seed was lost, for
    /// example to a power cut). The hotspot does not fall back to open.
    NoKey,
}

impl core::fmt::Display for ApAuthError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::NoKey => "ota.ap is password but this boot has no session key",
        })
    }
}

/// The authentication for the `ota.ap` pref `mode` and this boot's session key `key`. A key
/// means WPA2 (it was made by a `start ota` in password mode); without one, password mode is
/// refused and any other `mode` is open.
///
/// # Errors
///
/// [`ApAuthError::NoKey`].
pub fn ap_auth(mode: u8, key: Option<&[u8]>) -> Result<ApAuth<'_>, ApAuthError> {
    match (key, mode) {
        (Some(k), _) => Ok(ApAuth::Wpa2(k)),
        (None, AP_MODE_PASSWORD) => Err(ApAuthError::NoKey),
        (None, _) => Ok(ApAuth::Open),
    }
}

/// The most stations the list tracks: more than the access point admits, so a join that races
/// a leave still fits.
pub const STATION_SLOTS: usize = 8;

/// The stations associated with the access point, from its join and leave events.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stations {
    macs: heapless::Vec<[u8; 6], STATION_SLOTS>,
    /// Events were lost: the list may miss stations, so every MAC counts as associated (no
    /// DHCP lease is reclaimed as departed).
    uncertain: bool,
}

impl Stations {
    /// No station.
    pub const fn new() -> Self {
        Self {
            macs: heapless::Vec::new(),
            uncertain: false,
        }
    }

    /// A station joined.
    pub fn join(&mut self, mac: [u8; 6]) {
        if !self.macs.contains(&mac) && self.macs.push(mac).is_err() {
            // More joins than slots: leaves were missed.
            self.uncertain = true;
        }
    }

    /// A station left.
    pub fn leave(&mut self, mac: &[u8; 6]) {
        self.macs.retain(|m| m != mac);
    }

    /// Events were missed: stop trusting the list for reclaiming leases.
    pub fn mark_uncertain(&mut self) {
        self.uncertain = true;
    }

    /// Whether `mac` is (or may be) associated.
    pub fn is_associated(&self, mac: &[u8; 6]) -> bool {
        self.uncertain || self.macs.contains(mac)
    }

    /// Stations in the list.
    pub fn len(&self) -> usize {
        self.macs.len()
    }

    /// Whether the list is empty.
    pub fn is_empty(&self) -> bool {
        self.macs.is_empty()
    }
}

#[cfg(target_os = "none")]
pub use hw::{ap_up, start_ap};

#[cfg(target_os = "none")]
pub(crate) use hw::with_state;

#[cfg(target_os = "none")]
mod hw {
    use core::cell::RefCell;
    use core::sync::atomic::{AtomicBool, Ordering};

    use embassy_executor::Spawner;
    use embassy_net::{Config, Ipv4Address, Ipv4Cidr, Runner, StackResources, StaticConfigV4};
    use embassy_sync::blocking_mutex::CriticalSectionMutex;
    use esp_hal::peripherals::WIFI;
    use esp_radio::wifi::ap::AccessPointConfig;
    use esp_radio::wifi::event::{EventInfo, MessageResult};
    use esp_radio::wifi::{
        AuthenticationMethodConfig, Config as WifiConfig, ControllerConfig, Interface, Password,
        Ssid, WifiController,
    };
    use log::{error, info, warn};

    use super::{AP_ADDR, AP_CHANNEL, AP_MAX_STATIONS, AP_PREFIX, AP_SSID, ApAuth, Stations};
    use crate::net::dhcpd::{self, DhcpTap};
    use crate::net::{NetStack, StartError};
    use crate::pure::dhcp::Pool;

    /// Sockets of the hotspot's stack: the two HTTP listeners, the DHCP server's UDP socket and
    /// the DNS socket embassy-net always adds with its `dns` feature (the observer needs it). A
    /// set too small panics when a socket is added.
    const SOCKETS: usize = 4;

    /// The station list and the DHCP leases, shared by the access-point and DHCP tasks.
    pub(crate) struct ApState {
        /// Associated stations.
        pub(crate) stations: Stations,
        /// The DHCP pool.
        pub(crate) pool: Pool,
    }

    static STATE: CriticalSectionMutex<RefCell<ApState>> =
        CriticalSectionMutex::new(RefCell::new(ApState {
            stations: Stations::new(),
            pool: Pool::new(AP_ADDR),
        }));

    /// Whether [`start_ap`] brought the access point up.
    static AP_UP: AtomicBool = AtomicBool::new(false);

    /// Runs `f` on the shared hotspot state.
    pub(crate) fn with_state<R>(f: impl FnOnce(&mut ApState) -> R) -> R {
        STATE.lock(|s| f(&mut s.borrow_mut()))
    }

    /// Whether the OTA access point runs.
    pub fn ap_up() -> bool {
        AP_UP.load(Ordering::Acquire)
    }

    /// The driver's settings for `auth`; `None` if it refuses the passphrase.
    fn ap_config(auth: ApAuth<'_>) -> Option<WifiConfig> {
        let ssid = Ssid::try_from(AP_SSID).ok()?;
        let authentication = match auth {
            ApAuth::Open => AuthenticationMethodConfig::Open,
            ApAuth::Wpa2(pw) => {
                AuthenticationMethodConfig::Wpa2Personal(Password::try_from(pw).ok()?)
            }
        };
        Some(WifiConfig::AccessPoint(
            AccessPointConfig::default()
                .with_ssid(ssid)
                .with_channel(AP_CHANNEL)
                .with_max_connections(AP_MAX_STATIONS)
                .with_authentication(authentication),
        ))
    }

    /// The WiFi driver's buffers for the hotspot: one upload at a time over a 4 KiB TCP window
    /// needs far fewer than the defaults (10 static receive buffers of about 1.6 KB each, up to
    /// 32 dynamic ones). The OTA mode's memory all comes from the heap that BLE uses otherwise
    /// (the companion's is the tightest: 80 KiB in all).
    fn controller_config() -> ControllerConfig {
        ControllerConfig::default()
            .with_static_rx_buf_num(6)
            .with_dynamic_rx_buf_num(12)
            .with_dynamic_tx_buf_num(12)
            .with_rx_ba_win(6)
    }

    /// Starts the access point, the TCP/IP stack on [`AP_ADDR`] and the runner, access-point
    /// and DHCP tasks; returns the stack for the upload page. `seed` seeds the stack's TCP
    /// sequence numbers and ports. Call once.
    ///
    /// # Errors
    ///
    /// [`StartError`] for the step that failed; the WiFi driver is shut down again then.
    pub fn start_ap(
        spawner: Spawner,
        wifi: WIFI<'static>,
        seed: u64,
        auth: ApAuth<'_>,
    ) -> Result<NetStack, StartError> {
        let mut controller = WifiController::new(wifi, controller_config()).map_err(|e| {
            error!("ota ap: WiFi init failed: {e:?}");
            StartError::RadioInit
        })?;
        // `new` has started the driver (station mode) and set esp-radio's 5 dBm; raise it. The
        // `set_config` below changes the mode, which restarts the driver, so it is applied
        // again after that.
        crate::net::apply_max_tx_power(&mut controller, true);
        // The configuration holds a copy of the passphrase. esp-radio's `Password` has no
        // zeroize, so it is dropped right after use; the driver keeps its own copy for the run
        // (as with the observer's station PSK).
        let set = match ap_config(auth) {
            Some(cfg) => controller.set_config(&cfg),
            None => {
                error!("ota ap: the driver refused the SSID or the passphrase");
                return Err(StartError::Wifi);
            }
        };
        if let Err(e) = set {
            error!("ota ap: access point refused: {e:?}");
            return Err(StartError::Wifi);
        }
        crate::net::apply_max_tx_power(&mut controller, false);
        let iface = Interface::try_access_point().ok_or(StartError::Wifi)?;
        // From the heap: the OTA mode only (see `controller_config`).
        let resources: &'static mut StackResources<SOCKETS> =
            crate::net::try_leak(StackResources::new()).ok_or(StartError::NoMemory)?;
        let [a, b, c, d] = AP_ADDR;
        let config = Config::ipv4_static(StaticConfigV4 {
            address: Ipv4Cidr::new(Ipv4Address::new(a, b, c, d), AP_PREFIX),
            gateway: None,
            dns_servers: heapless::Vec::new(),
        });
        let (stack, runner) = embassy_net::new(DhcpTap::new(iface), config, resources, seed);
        spawner.spawn(ap_runner_task(runner).map_err(|_| StartError::Spawn)?);
        spawner.spawn(ap_task(controller).map_err(|_| StartError::Spawn)?);
        dhcpd::spawn(spawner, stack)?;
        AP_UP.store(true, Ordering::Release);
        info!(
            "ota ap: {AP_SSID} up on channel {AP_CHANNEL} ({}), {a}.{b}.{c}.{d}/{AP_PREFIX}",
            match auth {
                ApAuth::Open => "open",
                ApAuth::Wpa2(_) => "WPA2",
            }
        );
        Ok(stack)
    }

    /// Runs the hotspot's TCP/IP stack.
    #[embassy_executor::task]
    async fn ap_runner_task(mut runner: Runner<'static, DhcpTap>) -> ! {
        runner.run().await
    }

    /// Keeps the WiFi controller (dropping it would stop the access point) and the station list
    /// current; frees the DHCP lease of a station that leaves.
    #[embassy_executor::task]
    async fn ap_task(controller: WifiController<'static>) -> ! {
        let mut events = match controller.subscribe() {
            Ok(s) => Some(s),
            Err(e) => {
                warn!("ota ap: no event subscription ({e:?}); leases are never reclaimed");
                with_state(|s| s.stations.mark_uncertain());
                None
            }
        };
        loop {
            let Some(sub) = events.as_mut() else {
                // Nothing to watch; keep the controller alive.
                core::future::pending::<()>().await;
                continue;
            };
            match sub.next_event().await {
                MessageResult::Lagged(n) => {
                    warn!("ota ap: {n} WiFi events missed; leases are no longer reclaimed");
                    with_state(|s| s.stations.mark_uncertain());
                }
                MessageResult::Message(EventInfo::AccessPointStationConnected { mac, .. }) => {
                    let n = with_state(|s| {
                        s.stations.join(mac);
                        s.stations.len()
                    });
                    info!("ota ap: a station joined ({n} associated)");
                }
                MessageResult::Message(EventInfo::AccessPointStationDisconnected {
                    mac, ..
                }) => {
                    let n = with_state(|s| {
                        s.stations.leave(&mac);
                        s.pool.release(&mac);
                        s.stations.len()
                    });
                    info!("ota ap: a station left ({n} associated)");
                }
                MessageResult::Message(_) => {}
            }
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn open_unless_password_mode() {
        assert_eq!(ap_auth(AP_MODE_OPEN, None), Ok(ApAuth::Open));
        assert_eq!(ap_auth(7, None), Ok(ApAuth::Open));
    }

    #[test]
    fn password_mode_needs_the_session_key_and_never_opens() {
        let key = passphrase([1, 2, 3]);
        assert_eq!(
            ap_auth(AP_MODE_PASSWORD, Some(&key)),
            Ok(ApAuth::Wpa2(&key))
        );
        assert_eq!(ap_auth(AP_MODE_PASSWORD, None), Err(ApAuthError::NoKey));
        // A key always means WPA2.
        assert_eq!(ap_auth(AP_MODE_OPEN, Some(&key)), Ok(ApAuth::Wpa2(&key)));
    }

    #[test]
    fn keys_are_wpa2_passphrases_from_the_alphabet() {
        for seed in [
            [0, 0, 1],
            [u32::MAX; 3],
            [0x0123_4567, 0x89AB_CDEF, 0x5A5A_A5A5],
        ] {
            let k = passphrase(seed);
            assert_eq!(k.len(), KEY_LEN);
            assert!((8..=63).contains(&k.len()));
            assert!(k.iter().all(|c| KEY_ALPHABET.contains(c)), "{k:?}");
        }
        // No ambiguous characters in the alphabet, and no repeats.
        for c in b"ILOU" {
            assert!(!KEY_ALPHABET.contains(c));
        }
        let mut sorted = *KEY_ALPHABET;
        sorted.sort_unstable();
        assert!(sorted.windows(2).all(|w| w[0] != w[1]));
    }

    #[test]
    fn keys_use_80_bits_of_the_seed() {
        let base = passphrase([0; 3]);
        assert_eq!(&base, b"0000000000000000");
        // Every one of the low 80 bits changes the key; bits above them do not.
        for bit in 0..96u32 {
            let mut seed = [0u32; 3];
            seed[2 - (bit / 32) as usize] = 1 << (bit % 32);
            assert_eq!(passphrase(seed) != base, bit < 80, "bit {bit}");
        }
        assert_eq!(seed_of(&[1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0]), [1, 2, 3]);
    }

    #[test]
    fn debug_hides_the_passphrase() {
        let s = std::format!("{:?}", ApAuth::Wpa2(b"secret-pass"));
        assert!(!s.contains("secret"), "{s}");
    }

    #[test]
    fn station_list() {
        let a = [1, 2, 3, 4, 5, 6];
        let b = [6, 5, 4, 3, 2, 1];
        let mut s = Stations::new();
        assert!(s.is_empty());
        assert!(!s.is_associated(&a));
        s.join(a);
        s.join(a);
        assert_eq!(s.len(), 1);
        assert!(s.is_associated(&a));
        assert!(!s.is_associated(&b));
        s.leave(&b);
        assert_eq!(s.len(), 1);
        s.leave(&a);
        assert!(!s.is_associated(&a));
    }

    #[test]
    fn overflow_or_lost_events_make_every_station_count() {
        let mut s = Stations::new();
        for i in 0..=STATION_SLOTS as u8 {
            s.join([i; 6]);
        }
        assert!(s.is_associated(&[0xEE; 6]));
        let mut t = Stations::new();
        t.mark_uncertain();
        assert!(t.is_associated(&[0xEE; 6]));
    }
}
