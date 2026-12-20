//! The WiFi station loop.
//!
//! It waits until its credentials source has an SSID, joins with WPA2-PSK when a PSK is set and
//! open otherwise, waits for the DHCP lease, and then marks the network ready. After a failed
//! join it tries again in 10 s, as ZephCore's observer does. A link that was up and is lost is
//! rejoined after short, then growing pauses ([`Backoff`]), as ZephCore 1.18.3's driver does; a
//! station that never had a link keeps the fixed 5 s (no lease) and 10 s (failed join). A new
//! WiFi generation (the settings changed) disconnects and joins again 200 ms later.
//!
//! One loop serves three credential sources: the broker uplink's settings (`wifi_task`, the
//! observer and the uplink images), the companion's `wifi.ssid` / `wifi.pwd`, fixed at boot
//! (`companion_wifi_task`, feature `companion-wifi`), and the same prefs on the handheld, whose
//! WiFi manager runs the loop only while the WiFi is wanted (`handheld_station`, feature
//! `handheld-ota`).
//!
//! The logs carry the SSID's length at most, never the SSID or the PSK. The PSK passes through
//! esp-radio's station configuration, a plain array without zeroize that this task cannot wipe
//! (it sits in the task's state until the next join replaces it); the driver keeps its own copy
//! as well. The loop's own copy ([`StaSecret`]) is wiped as soon as the configuration is built.

use zeroize::Zeroize;

/// Wait after a failed join.
pub const RETRY_AFTER_FAIL_MS: u64 = 10_000;
/// Wait after the station got no lease (a link that never came up; a lost link uses
/// [`Backoff`]).
pub const RETRY_AFTER_DROP_MS: u64 = 5_000;
/// Wait after a new WiFi configuration, before joining again.
pub const RETRY_AFTER_CHANGE_MS: u64 = 200;
/// Longest wait for the DHCP lease after joining; then the station leaves and tries again.
pub const DHCP_TIMEOUT_MS: u64 = 30_000;

/// The part of a NUL-padded creds field before its first NUL (the whole field without one).
pub fn field(f: &[u8]) -> &[u8] {
    f.iter().position(|&b| b == 0).map_or(f, |n| &f[..n])
}

/// The capacity of each [`StaSecret`] field: the uplink's SSID and PSK fields (64 bytes each)
/// fit whole, so the driver, not this copy, decides what is too long.
pub const SECRET_FIELD: usize = 64;

/// The station's own copy of the SSID and PSK, NUL-padded. Wiped on drop and by
/// [`Zeroize::zeroize`]; never logged (`Debug` shows the lengths only).
pub struct StaSecret {
    /// The network name (NUL-padded; no NUL when it fills the field).
    pub ssid: [u8; SECRET_FIELD],
    /// The passphrase or hex key; empty for an open network.
    pub psk: [u8; SECRET_FIELD],
}

impl StaSecret {
    /// Both fields empty.
    pub const BLANK: Self = Self {
        ssid: [0; SECRET_FIELD],
        psk: [0; SECRET_FIELD],
    };

    /// Copies `ssid` and `psk`, each cut at its first NUL (a prefs field passes as it is). False,
    /// with both fields left empty, when either does not fit [`SECRET_FIELD`].
    pub fn set(&mut self, ssid: &[u8], psk: &[u8]) -> bool {
        self.zeroize();
        let (ssid, psk) = (field(ssid), field(psk));
        if ssid.len() > SECRET_FIELD || psk.len() > SECRET_FIELD {
            return false;
        }
        self.ssid[..ssid.len()].copy_from_slice(ssid);
        self.psk[..psk.len()].copy_from_slice(psk);
        true
    }

    /// The SSID, without its padding.
    pub fn ssid(&self) -> &[u8] {
        field(&self.ssid)
    }

    /// The PSK, without its padding (empty for an open network).
    pub fn psk(&self) -> &[u8] {
        field(&self.psk)
    }

    /// Whether an SSID is set.
    pub fn is_set(&self) -> bool {
        self.ssid[0] != 0
    }
}

impl Zeroize for StaSecret {
    fn zeroize(&mut self) {
        self.ssid.zeroize();
        self.psk.zeroize();
    }
}

impl Drop for StaSecret {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl zeroize::ZeroizeOnDrop for StaSecret {}

impl core::fmt::Debug for StaSecret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StaSecret")
            .field("ssid_len", &self.ssid().len())
            .field("psk_len", &self.psk().len())
            .finish()
    }
}

/// Whether the companion starts its WiFi station this boot: `wifi.enabled` is on, an SSID is set
/// (`ssid` is the NUL-padded prefs field), and this is not the OTA mode's boot (the hotspot has
/// the WiFi then).
pub fn companion_station_wanted(enabled: u8, ssid: &[u8], ota_mode: bool) -> bool {
    enabled != 0 && !field(ssid).is_empty() && !ota_mode
}

/// How the station authenticates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Auth {
    /// An open network (no PSK set).
    Open,
    /// WPA2-PSK with the stored PSK.
    Wpa2,
}

/// The authentication for a stored (NUL-trimmed) PSK.
pub const fn auth_for(psk: &[u8]) -> Auth {
    if psk.is_empty() {
        Auth::Open
    } else {
        Auth::Wpa2
    }
}

/// Why the station is about to wait before its next join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pause {
    /// The join failed.
    Failed,
    /// The link dropped, or no lease came.
    Dropped,
    /// The configuration changed.
    Changed,
}

/// The wait before the next join after `p`, in milliseconds.
pub const fn pause_ms(p: Pause) -> u64 {
    match p {
        Pause::Failed => RETRY_AFTER_FAIL_MS,
        Pause::Dropped => RETRY_AFTER_DROP_MS,
        Pause::Changed => RETRY_AFTER_CHANGE_MS,
    }
}

/// How many rejoins after a lost link wait only [`SHORT_PAUSE_MS`].
pub const SHORT_PAUSES: u32 = 3;
/// The short pause after a lost link, ms.
pub const SHORT_PAUSE_MS: u64 = 1_000;
/// The first long pause, ms; each later one doubles.
pub const LONG_PAUSE_FIRST_MS: u64 = 2_000;
/// The longest pause between rejoins, ms. An access point that is gone for hours is tried once a
/// minute, so a node left unattended is back soon after the access point is.
pub const LONG_PAUSE_MAX_MS: u64 = 60_000;

/// The pause before rejoin number `n` (0 for the first) after a lost link, ms: [`SHORT_PAUSES`]
/// short ones, then [`LONG_PAUSE_FIRST_MS`] doubling up to [`LONG_PAUSE_MAX_MS`].
pub fn lost_link_pause_ms(n: u32) -> u64 {
    if n < SHORT_PAUSES {
        return SHORT_PAUSE_MS;
    }
    // At most 5 doublings: 2 s << 5 is past the cap, so the shift cannot overflow.
    let ms = LONG_PAUSE_FIRST_MS << (n - SHORT_PAUSES).min(5);
    if ms > LONG_PAUSE_MAX_MS {
        LONG_PAUSE_MAX_MS
    } else {
        ms
    }
}

/// The station's pauses between joins. ZephCore 1.18.3 leaves a lost link to the WiFi driver, which
/// rejoins after short, then growing pauses instead of every 5 s; this reproduces that, in the
/// station loop. The growth runs from the moment an established link is lost until a join gets a
/// lease again (or the settings change); a station that never had a link keeps the fixed
/// [`pause_ms`] values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backoff {
    /// The WiFi generation the growth belongs to; another one (new settings) ends it.
    wgen: u32,
    /// A link that was up is lost and not yet back.
    lost: bool,
    /// Pauses taken since it was lost.
    taken: u8,
}

impl Backoff {
    /// No link lost.
    pub const fn new() -> Self {
        Self {
            wgen: 0,
            lost: false,
            taken: 0,
        }
    }

    /// A lease was obtained: the growth starts over.
    pub fn link_up(&mut self) {
        *self = Self::new();
    }

    /// The link was up under generation `wgen` and is lost: the next pauses are the short, then
    /// growing ones.
    pub fn link_lost(&mut self, wgen: u32) {
        *self = Self {
            wgen,
            lost: true,
            taken: 0,
        };
    }

    /// Someone needs the link now (an update fetch with a deadline): the pause in progress is cut
    /// short and the growth starts over, so a failed join waits the plain 10 s, not the 60 s the
    /// outage had grown to. The generation is kept: this is not new settings.
    pub fn rejoin_now(&mut self) {
        *self = Self {
            wgen: self.wgen,
            ..Self::new()
        };
    }

    /// The wait before the next join, ms, for why the station waits (`p`) under generation
    /// `wgen`. New settings (a generation other than the one the growth began under, however
    /// the loop learned of it: during a pause, after the wait for settings, after a refused
    /// configuration) end the growth, and a changed configuration joins at once.
    pub fn pause_ms(&mut self, p: Pause, wgen: u32) -> u64 {
        if wgen != self.wgen {
            *self = Self {
                wgen,
                ..Self::new()
            };
        }
        if p == Pause::Changed {
            *self = Self::new();
            return pause_ms(p);
        }
        if !self.lost {
            return pause_ms(p);
        }
        let ms = lost_link_pause_ms(u32::from(self.taken));
        self.taken = self.taken.saturating_add(1);
        ms
    }
}

#[cfg(all(target_os = "none", feature = "wifi-station"))]
pub(crate) use hw::wifi_task;
#[cfg(all(target_os = "none", feature = "companion-wifi"))]
pub(crate) use hw::{companion_wifi_task, set_companion_creds};
#[cfg(all(target_os = "none", feature = "handheld-ota"))]
pub(crate) use hw::{
    handheld_creds_set, handheld_station, request_rejoin, set_handheld_creds, set_handheld_ssid,
};

/// Bench feature `wifi-link-stats`: raised to log the link quality at once (the OTA timing
/// probe does it on a socket read stall).
#[cfg(all(target_os = "none", feature = "wifi-link-stats"))]
pub(crate) static PROBE_NOW: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

#[cfg(target_os = "none")]
mod hw {
    use embassy_futures::select::{Either, select};
    use embassy_time::{Duration, Timer, with_timeout};
    use esp_radio::wifi::sta::StationConfig;
    use esp_radio::wifi::{AuthenticationMethodConfig, Config, Password, Ssid, WifiController};
    use log::{info, warn};
    use zeroize::Zeroize;

    use super::{Auth, Backoff, DHCP_TIMEOUT_MS, Pause, StaSecret, auth_for};
    use crate::net::NetStack;

    /// Where the station loop gets its SSID and PSK, and whom it tells about the link.
    pub(crate) trait StaCreds {
        /// The WiFi generation: a change makes the station leave and join again.
        fn wifi_gen(&self) -> u32;
        /// Completes on a possible change of the settings (it may wake spuriously).
        async fn changed(&self);
        /// Copies the SSID and PSK into `out` and returns the settings generation, 0 while
        /// nothing is configured (then `out` is left empty).
        fn snapshot(&self, out: &mut StaSecret) -> u32;
        /// The link went up (a DHCP lease) or down.
        fn on_link(&self, up: bool);
    }

    /// Completes once the WiFi generation differs from `wgen`.
    async fn gen_changed(creds: &impl StaCreds, wgen: u32) {
        while creds.wifi_gen() == wgen {
            creds.changed().await;
        }
    }

    /// Raised by a waiter that needs the link before a deadline (the update fetch): the station
    /// cuts its pause short and rejoins at once.
    static REJOIN_NOW: embassy_sync::signal::Signal<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        (),
    > = embassy_sync::signal::Signal::new();

    /// Asks the station to rejoin now instead of waiting out its pause (see [`Backoff::rejoin_now`]).
    #[cfg(feature = "handheld-ota")]
    pub(crate) fn request_rejoin() {
        REJOIN_NOW.signal(());
    }

    /// Waits `p`'s pause (as `backoff` sets it), cut short by a configuration change or a
    /// request to rejoin now.
    async fn pause(creds: &impl StaCreds, backoff: &mut Backoff, p: Pause, wgen: u32) {
        let ms = backoff.pause_ms(p, wgen);
        let r = select(
            Timer::after(Duration::from_millis(ms)),
            select(gen_changed(creds, wgen), REJOIN_NOW.wait()),
        )
        .await;
        if let Either::Second(Either::Second(())) = r {
            backoff.rejoin_now();
        }
    }

    /// Builds the station configuration from the credentials; `None` while no SSID is set or a
    /// field does not fit the driver.
    fn station_config(creds: &StaSecret) -> Option<Config> {
        let ssid = creds.ssid();
        if ssid.is_empty() {
            return None;
        }
        let psk = creds.psk();
        let auth = match auth_for(psk) {
            Auth::Open => AuthenticationMethodConfig::Open,
            Auth::Wpa2 => AuthenticationMethodConfig::Wpa2Personal(Password::try_from(psk).ok()?),
        };
        Some(Config::Station(
            StationConfig::default()
                .with_ssid(Ssid::try_from(ssid).ok()?)
                .with_authentication(auth),
        ))
    }

    /// Bench feature `ota-ps-none`: no modem sleep while the upload page is open.
    #[cfg(all(feature = "wifi-station", feature = "ota-ps-none"))]
    mod ota_ps {
        use core::sync::atomic::{AtomicBool, Ordering};

        use embassy_futures::select::{Either, Either3, select3};
        use embassy_time::Timer;
        use esp_radio::wifi::sta::DisconnectedInfo;
        use esp_radio::wifi::{PowerSaveMode, WifiController, WifiError};
        use log::{info, warn};

        use super::{StaCreds, gen_changed};
        use crate::net::ota_http::OTA;

        /// `PowerSaveMode::None` is in effect (the driver accepted it).
        static PS_NONE: AtomicBool = AtomicBool::new(false);

        /// Asks the driver for the mode the upload page's state calls for, if it is not in
        /// effect yet, and logs the answer. A refusal is logged and tried again on the next
        /// change or join.
        fn apply(ctl: &mut WifiController<'_>) {
            let want = OTA.is_enabled();
            if want == PS_NONE.load(Ordering::Relaxed) {
                return;
            }
            let mode = if want {
                PowerSaveMode::None
            } else {
                PowerSaveMode::Minimum
            };
            match ctl.set_power_saving(mode) {
                Ok(()) => {
                    PS_NONE.store(want, Ordering::Relaxed);
                    info!("wifi: power saving {mode:?} accepted (upload page open: {want})");
                }
                Err(e) => warn!("wifi: power saving {mode:?} refused: {e:?}"),
            }
        }

        /// Completes once the upload page's state differs from `open`.
        async fn page_changed(open: bool) {
            while OTA.is_enabled() == open {
                Timer::after_millis(250).await;
            }
        }

        /// Completes on a page change (`None`) or, with `wifi-link-stats`, on a link-stats
        /// wake (`Some(reason)`).
        async fn wake(open: bool) -> Option<&'static str> {
            #[cfg(feature = "wifi-link-stats")]
            {
                match embassy_futures::select::select(page_changed(open), super::stats::tick())
                    .await
                {
                    Either::First(()) => None,
                    Either::Second(r) => Some(r),
                }
            }
            #[cfg(not(feature = "wifi-link-stats"))]
            {
                page_changed(open).await;
                None
            }
        }

        /// Holds the link as the plain task does (until it drops or the configuration
        /// changes), switching the power saving with the upload page meanwhile.
        ///
        /// The disconnect wait is restarted after each switch: a drop in that instant would
        /// be seen only at the next one (acceptable for a bench build).
        pub(super) async fn hold_link(
            ctl: &mut WifiController<'_>,
            creds: &impl StaCreds,
            wgen: u32,
        ) -> Either<Result<DisconnectedInfo, WifiError>, ()> {
            loop {
                apply(ctl);
                let open = OTA.is_enabled();
                match select3(
                    ctl.wait_for_disconnect_async(),
                    gen_changed(creds, wgen),
                    wake(open),
                )
                .await
                {
                    Either3::First(r) => return Either::First(r),
                    Either3::Second(()) => return Either::Second(()),
                    Either3::Third(None) => {}
                    #[cfg(feature = "wifi-link-stats")]
                    Either3::Third(Some(reason)) => super::stats::log_link(ctl, reason),
                    #[cfg(not(feature = "wifi-link-stats"))]
                    Either3::Third(Some(_)) => {}
                }
            }
        }
    }

    /// Bench feature `wifi-link-stats`: the link quality in the log.
    #[cfg(all(feature = "wifi-station", feature = "wifi-link-stats"))]
    mod stats {
        use embassy_futures::select::{Either, select};
        #[cfg(not(feature = "ota-ps-none"))]
        use embassy_futures::select::{Either3, select3};
        use embassy_time::Timer;
        #[cfg(not(feature = "ota-ps-none"))]
        use esp_radio::wifi::WifiError;
        #[cfg(not(feature = "ota-ps-none"))]
        use esp_radio::wifi::sta::DisconnectedInfo;
        use esp_radio::wifi::{SecondaryChannel, WifiController};
        use log::info;

        #[cfg(not(feature = "ota-ps-none"))]
        use super::{StaCreds, gen_changed};
        use crate::net::wifi::PROBE_NOW;

        /// The period of the plain log line.
        const EVERY_MS: u64 = 5_000;

        /// One line: `wifi link: rssi <dBm> ch <primary>[/<secondary>] bssid <aa:..> [reason]`.
        /// The SSID is never logged. TX power and retry counters are not in the public API.
        pub(super) fn log_link(ctl: &WifiController<'_>, reason: &str) {
            match ctl.ap_info() {
                Ok(ap) => {
                    let b = ap.bssid;
                    let sec = match ap.secondary_channel {
                        SecondaryChannel::None => "",
                        SecondaryChannel::Above => "/above",
                        SecondaryChannel::Below => "/below",
                    };
                    info!(
                        "wifi link: rssi {} ch {}{sec} bssid {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} [{reason}]",
                        ap.signal_strength, ap.channel, b[0], b[1], b[2], b[3], b[4], b[5]
                    );
                }
                Err(e) => info!("wifi link: ap_info failed: {e:?} [{reason}]"),
            }
        }

        /// Completes after 5 s ("5s") or when `PROBE_NOW` fires ("stall").
        pub(super) async fn tick() -> &'static str {
            match select(Timer::after_millis(EVERY_MS), PROBE_NOW.wait()).await {
                Either::First(()) => "5s",
                Either::Second(()) => "stall",
            }
        }

        /// Holds the link like `select(wait_for_disconnect_async, gen_changed)`, logging the
        /// link every 5 s and when `PROBE_NOW` fires. The disconnect wait restarts at each
        /// wake: a drop in that instant is seen at the next wait.
        #[cfg(not(feature = "ota-ps-none"))]
        pub(super) async fn hold_link(
            ctl: &mut WifiController<'_>,
            creds: &impl StaCreds,
            wgen: u32,
        ) -> Either<Result<DisconnectedInfo, WifiError>, ()> {
            loop {
                let reason = match select3(
                    ctl.wait_for_disconnect_async(),
                    gen_changed(creds, wgen),
                    tick(),
                )
                .await
                {
                    Either3::First(r) => return Either::First(r),
                    Either3::Second(()) => return Either::Second(()),
                    Either3::Third(r) => r,
                };
                log_link(ctl, reason);
            }
        }
    }

    /// The handheld (feature `handheld-ota`): while the link is held, the power saving follows
    /// the WiFi manager's holds (`crate::handheld::wifi`).
    #[cfg(feature = "handheld-ota")]
    mod handheld_ps {
        use embassy_futures::select::{Either, Either3, select3};
        use esp_radio::wifi::sta::DisconnectedInfo;
        use esp_radio::wifi::{WifiController, WifiError};

        use super::{StaCreds, gen_changed};
        use crate::handheld::wifi::{apply_power_save, holds_changed};

        /// Holds the link as the plain loop does (until it drops or the configuration changes),
        /// setting the power saving for the holds at the start and on every change of them. A
        /// drop while the power saving is being set is seen at once: the disconnect wait
        /// returns at its start when the station is no longer connected.
        pub(super) async fn hold_link(
            ctl: &mut WifiController<'_>,
            creds: &impl StaCreds,
            wgen: u32,
        ) -> Either<Result<DisconnectedInfo, WifiError>, ()> {
            loop {
                apply_power_save(ctl);
                match select3(
                    ctl.wait_for_disconnect_async(),
                    gen_changed(creds, wgen),
                    holds_changed(),
                )
                .await
                {
                    Either3::First(r) => return Either::First(r),
                    Either3::Second(()) => return Either::Second(()),
                    Either3::Third(()) => {}
                }
            }
        }
    }

    /// The station: joins, holds the link, rejoins (see the module docs). Shared by the uplink
    /// and the companion; `creds` decides where the settings come from.
    async fn station_loop(
        ctl: &mut WifiController<'_>,
        stack: NetStack,
        creds: &impl StaCreds,
    ) -> ! {
        let mut backoff = Backoff::new();
        loop {
            let wgen = creds.wifi_gen();
            // The secret lives only in this block: wiped (on drop too) before any wait.
            let (cfg_gen, station, ssid_len) = {
                let mut secret = StaSecret::BLANK;
                let cfg_gen = creds.snapshot(&mut secret);
                let station = if cfg_gen == 0 {
                    None
                } else {
                    station_config(&secret)
                };
                let ssid_len = secret.ssid().len();
                secret.zeroize();
                (cfg_gen, station, ssid_len)
            };
            let Some(station) = station else {
                // Not configured yet (or an SSID or PSK the driver cannot take): wait for a
                // change.
                if cfg_gen != 0 && ssid_len != 0 {
                    warn!("wifi: the stored SSID or PSK is not usable");
                }
                gen_changed(creds, wgen).await;
                continue;
            };
            if let Err(e) = ctl.set_config(&station) {
                warn!("wifi: configuration refused: {e:?}");
                pause(creds, &mut backoff, Pause::Failed, wgen).await;
                continue;
            }
            // A refused configuration stops the driver and the next one restarts it, which may
            // reset the power: set it again (harmless when the driver was not restarted).
            crate::net::apply_max_tx_power(ctl, false);
            info!("wifi: joining ({ssid_len}-byte SSID)");
            let joined = match select(ctl.connect_async(), gen_changed(creds, wgen)).await {
                Either::First(r) => r,
                Either::Second(()) => {
                    let _ = ctl.disconnect_async().await;
                    pause(creds, &mut backoff, Pause::Changed, wgen).await;
                    continue;
                }
            };
            if let Err(e) = joined {
                // The reason and the signal only: the driver's failure info carries the SSID,
                // which never goes in a log (as on a drop, below).
                match e {
                    esp_radio::wifi::ConnectionError::Failed(info) => {
                        warn!("wifi: join failed ({:?}, rssi {})", info.reason, info.rssi)
                    }
                    e => warn!("wifi: join failed: {e:?}"),
                }
                pause(creds, &mut backoff, Pause::Failed, wgen).await;
                continue;
            }
            info!("wifi: joined, waiting for DHCP");
            let leased = select(
                with_timeout(
                    Duration::from_millis(DHCP_TIMEOUT_MS),
                    stack.wait_config_up(),
                ),
                gen_changed(creds, wgen),
            )
            .await;
            match leased {
                Either::First(Ok(())) => {
                    if let Some(v4) = stack.config_v4() {
                        info!("wifi: address {}", v4.address);
                    }
                    creds.on_link(true);
                    backoff.link_up();
                    // A request made while the link was coming up is answered.
                    REJOIN_NOW.reset();
                    #[cfg(not(any(
                        feature = "ota-ps-none",
                        feature = "wifi-link-stats",
                        feature = "handheld-ota"
                    )))]
                    let held =
                        select(ctl.wait_for_disconnect_async(), gen_changed(creds, wgen)).await;
                    // The handheld: the power saving follows the WiFi manager's holds.
                    #[cfg(feature = "handheld-ota")]
                    let held = handheld_ps::hold_link(ctl, creds, wgen).await;
                    #[cfg(all(feature = "wifi-link-stats", not(feature = "ota-ps-none")))]
                    let held = stats::hold_link(ctl, creds, wgen).await;
                    #[cfg(feature = "ota-ps-none")]
                    let held = ota_ps::hold_link(ctl, creds, wgen).await;
                    let why = match held {
                        Either::First(r) => {
                            match r {
                                Ok(info) => warn!("wifi: dropped ({:?})", info.reason),
                                Err(e) => warn!("wifi: dropped ({e:?})"),
                            }
                            backoff.link_lost(wgen);
                            Pause::Dropped
                        }
                        Either::Second(()) => Pause::Changed,
                    };
                    creds.on_link(false);
                    if why == Pause::Changed {
                        info!("wifi: new configuration, rejoining");
                        let _ = ctl.disconnect_async().await;
                    }
                    pause(creds, &mut backoff, why, wgen).await;
                }
                Either::First(Err(_)) => {
                    warn!("wifi: no DHCP lease in {} s", DHCP_TIMEOUT_MS / 1000);
                    let _ = ctl.disconnect_async().await;
                    pause(creds, &mut backoff, Pause::Dropped, wgen).await;
                }
                Either::Second(()) => {
                    let _ = ctl.disconnect_async().await;
                    pause(creds, &mut backoff, Pause::Changed, wgen).await;
                }
            }
        }
    }

    /// The broker uplink's settings (`em_app::uplink::UPLINK`), shared with the role; the link
    /// state goes to the uplink as well ([`crate::net::set_link`]).
    #[cfg(feature = "wifi-station")]
    struct UplinkCreds;

    #[cfg(feature = "wifi-station")]
    impl StaCreds for UplinkCreds {
        fn wifi_gen(&self) -> u32 {
            em_app::uplink::UPLINK.wifi_gen()
        }

        async fn changed(&self) {
            em_app::uplink::UPLINK.changed().await;
        }

        fn snapshot(&self, out: &mut StaSecret) -> u32 {
            let mut common = embermesh::uplink::UplinkCommon::BLANK;
            let cfg_gen = em_app::uplink::UPLINK.snapshot_common(&mut common);
            // The fields are the size of the secret's: the copy is whole.
            out.ssid = common.wifi_ssid;
            out.psk = common.wifi_psk;
            common.zeroize();
            cfg_gen
        }

        fn on_link(&self, up: bool) {
            crate::net::set_link(up);
        }
    }

    /// The uplink's station (the observer and the uplink images).
    #[cfg(feature = "wifi-station")]
    #[embassy_executor::task]
    pub(crate) async fn wifi_task(mut ctl: WifiController<'static>, stack: NetStack) -> ! {
        station_loop(&mut ctl, stack, &UplinkCreds).await
    }

    /// The companion's SSID and PSK, copied from its prefs at boot by [`set_companion_creds`]
    /// (`wifi.ssid` and `wifi.pwd` apply on reboot, as upstream). All zero until then.
    #[cfg(feature = "companion-wifi")]
    static COMPANION_CREDS: embassy_sync::blocking_mutex::Mutex<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        core::cell::RefCell<StaSecret>,
    > = embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new(StaSecret::BLANK));

    /// Sets the companion station's SSID and PSK (each cut at its first NUL); false, with
    /// nothing set, when either is too long. Call before [`companion_wifi_task`] runs.
    #[cfg(feature = "companion-wifi")]
    pub(crate) fn set_companion_creds(ssid: &[u8], psk: &[u8]) -> bool {
        COMPANION_CREDS.lock(|c| c.borrow_mut().set(ssid, psk))
    }

    /// The companion's fixed settings: one generation, never changing during the run.
    #[cfg(feature = "companion-wifi")]
    struct CompanionCreds;

    #[cfg(feature = "companion-wifi")]
    impl StaCreds for CompanionCreds {
        fn wifi_gen(&self) -> u32 {
            1
        }

        async fn changed(&self) {
            core::future::pending::<()>().await;
        }

        fn snapshot(&self, out: &mut StaSecret) -> u32 {
            COMPANION_CREDS.lock(|c| {
                let c = c.borrow();
                out.ssid = c.ssid;
                out.psk = c.psk;
                u32::from(c.is_set())
            })
        }

        fn on_link(&self, up: bool) {
            crate::net::set_link_ready(up);
        }
    }

    /// The companion's station (feature `companion-wifi`).
    #[cfg(feature = "companion-wifi")]
    #[embassy_executor::task]
    pub(crate) async fn companion_wifi_task(
        mut ctl: WifiController<'static>,
        stack: NetStack,
    ) -> ! {
        station_loop(&mut ctl, stack, &CompanionCreds).await
    }

    /// The handheld's SSID and PSK, copied from its prefs at boot by [`set_handheld_creds`]
    /// (`wifi.ssid` and `wifi.pwd` apply on reboot, as on the companion). All zero until then.
    #[cfg(feature = "handheld-ota")]
    static HANDHELD_CREDS: embassy_sync::blocking_mutex::Mutex<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        core::cell::RefCell<StaSecret>,
    > = embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new(StaSecret::BLANK));

    /// Sets the handheld station's SSID and PSK (each cut at its first NUL); false, with nothing
    /// set, when either is too long.
    #[cfg(feature = "handheld-ota")]
    pub(crate) fn set_handheld_creds(ssid: &[u8], psk: &[u8]) -> bool {
        HANDHELD_CREDS.lock(|c| c.borrow_mut().set(ssid, psk))
    }

    /// Replaces the handheld station's SSID (cut at its first NUL), keeping its PSK: the PSK's
    /// length, or `None` (nothing set) when the SSID is too long.
    #[cfg(feature = "handheld-ota")]
    pub(crate) fn set_handheld_ssid(ssid: &[u8]) -> Option<usize> {
        HANDHELD_CREDS.lock(|c| {
            let mut c = c.borrow_mut();
            let ssid = super::field(ssid);
            if ssid.len() > super::SECRET_FIELD {
                return None;
            }
            c.ssid.zeroize();
            c.ssid[..ssid.len()].copy_from_slice(ssid);
            Some(c.psk().len())
        })
    }

    /// Whether the handheld has an SSID to join.
    #[cfg(feature = "handheld-ota")]
    pub(crate) fn handheld_creds_set() -> bool {
        HANDHELD_CREDS.lock(|c| c.borrow().is_set())
    }

    /// The handheld's fixed settings: one generation for the run; the link state goes to its
    /// WiFi manager.
    #[cfg(feature = "handheld-ota")]
    struct HandheldCreds;

    #[cfg(feature = "handheld-ota")]
    impl StaCreds for HandheldCreds {
        fn wifi_gen(&self) -> u32 {
            1
        }

        async fn changed(&self) {
            core::future::pending::<()>().await;
        }

        fn snapshot(&self, out: &mut StaSecret) -> u32 {
            HANDHELD_CREDS.lock(|c| {
                let c = c.borrow();
                out.ssid = c.ssid;
                out.psk = c.psk;
                u32::from(c.is_set())
            })
        }

        fn on_link(&self, up: bool) {
            crate::handheld::wifi::note_link(up);
        }
    }

    /// The handheld's station on a started controller: joins, holds the link and rejoins until
    /// the caller drops the future (the WiFi manager does when the WiFi is no longer wanted).
    #[cfg(feature = "handheld-ota")]
    pub(crate) async fn handheld_station(ctl: &mut WifiController<'_>, stack: NetStack) -> ! {
        station_loop(ctl, stack, &HandheldCreds).await
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn field_stops_at_the_first_nul() {
        assert_eq!(field(b"lab\0\0\0"), b"lab");
        assert_eq!(field(b"\0abc"), b"");
        assert_eq!(field(b""), b"");
        // A field without NUL ends at its size.
        assert_eq!(field(&[b'x'; 64]).len(), 64);
    }

    #[test]
    fn open_without_psk() {
        assert_eq!(auth_for(field(&[0u8; 64])), Auth::Open);
        assert_eq!(auth_for(b""), Auth::Open);
        assert_eq!(auth_for(b"12345678"), Auth::Wpa2);
    }

    #[test]
    fn secret_set_trims_at_nul_and_reads_back() {
        let mut s = StaSecret::BLANK;
        assert!(!s.is_set());
        assert!(s.set(b"lab\0junk", b"12345678\0\0"));
        assert!(s.is_set());
        assert_eq!(s.ssid(), b"lab");
        assert_eq!(s.psk(), b"12345678");
        // Nothing of the old values past the new ones.
        assert!(s.set(b"x", b""));
        assert_eq!(s.ssid(), b"x");
        assert_eq!(s.psk(), b"");
        assert!(s.ssid[1..].iter().chain(&s.psk).all(|&b| b == 0));
    }

    #[test]
    fn secret_takes_whole_fields_and_refuses_longer() {
        let mut s = StaSecret::BLANK;
        // The companion's prefs fields (33 and 64 bytes) and the uplink's (64 and 64) fit whole,
        // also without a terminating NUL.
        assert!(s.set(&[b'a'; 33], &[b'k'; 64]));
        assert_eq!((s.ssid().len(), s.psk().len()), (33, 64));
        assert!(s.set(&[b's'; 64], &[0; 64]));
        assert_eq!(s.ssid().len(), 64);
        // One byte more: refused, and nothing is left behind.
        assert!(!s.set(&[b's'; 65], b"pw"));
        assert!(!s.is_set() && s.psk().is_empty());
        assert!(!s.set(b"ok", &[b'k'; 65]));
        assert!(s.ssid.iter().chain(&s.psk).all(|&b| b == 0));
        // An empty SSID is accepted but not set.
        assert!(s.set(b"", b"pw"));
        assert!(!s.is_set());
    }

    #[test]
    fn secret_is_wiped_by_zeroize() {
        let mut s = StaSecret::BLANK;
        assert!(s.set(b"net", b"passphrase"));
        s.zeroize();
        assert!(s.ssid.iter().chain(&s.psk).all(|&b| b == 0));
    }

    #[test]
    fn secret_is_wiped_on_drop() {
        // Drop runs `zeroize` (tested above); the marker trait says so to `zeroize` users.
        fn wiped_on_drop<T: zeroize::ZeroizeOnDrop>() {}
        wiped_on_drop::<StaSecret>();
        assert!(core::mem::needs_drop::<StaSecret>());
    }

    #[test]
    fn secret_debug_shows_lengths_only() {
        let mut s = StaSecret::BLANK;
        assert!(s.set(b"homenet", b"hunter22"));
        let d = std::format!("{s:?}");
        assert!(!d.contains("homenet") && !d.contains("hunter22"), "{d}");
        assert!(d.contains("ssid_len: 7") && d.contains("psk_len: 8"), "{d}");
    }

    #[test]
    fn companion_station_needs_enabled_ssid_and_no_ota_mode() {
        let mut ssid = [0u8; 33];
        // The shipped default: enabled, but no SSID yet.
        assert!(!companion_station_wanted(1, &ssid, false));
        ssid[..3].copy_from_slice(b"lab");
        assert!(companion_station_wanted(1, &ssid, false));
        // Any non-zero value is on, as `set wifi.enabled` stores it.
        assert!(companion_station_wanted(7, &ssid, false));
        assert!(!companion_station_wanted(0, &ssid, false));
        assert!(!companion_station_wanted(1, &ssid, true));
        assert!(!companion_station_wanted(1, &[], false));
    }

    /// The generation the tests' stations run under.
    const W: u32 = 7;

    #[test]
    fn pauses_match_zephcore() {
        assert_eq!(pause_ms(Pause::Failed), 10_000);
        assert_eq!(pause_ms(Pause::Dropped), 5_000);
        assert_eq!(pause_ms(Pause::Changed), 200);
    }

    #[test]
    fn a_lost_link_is_rejoined_after_short_then_growing_pauses() {
        let got: std::vec::Vec<u64> = (0..12).map(lost_link_pause_ms).collect();
        assert_eq!(
            got,
            [
                1_000, 1_000, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 60_000, 60_000, 60_000,
                60_000
            ]
        );
        // Never shrinks, never passes the cap, whatever the count.
        assert!(got.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(lost_link_pause_ms(u32::MAX), LONG_PAUSE_MAX_MS);
        assert_eq!(lost_link_pause_ms(SHORT_PAUSES + 4), 32_000);
        assert_eq!(lost_link_pause_ms(SHORT_PAUSES + 5), LONG_PAUSE_MAX_MS);
    }

    #[test]
    fn a_station_without_a_lost_link_keeps_the_fixed_pauses() {
        let mut b = Backoff::new();
        for _ in 0..5 {
            assert_eq!(b.pause_ms(Pause::Failed, W), 10_000);
            assert_eq!(b.pause_ms(Pause::Dropped, W), 5_000);
        }
        assert!(!b.lost && b.taken == 0);
    }

    #[test]
    fn the_pauses_grow_from_a_lost_link_until_a_lease_comes_back() {
        let mut b = Backoff::new();
        b.link_lost(W);
        // The drop itself, then failed joins and a join without a lease all count alike.
        assert_eq!(b.pause_ms(Pause::Dropped, W), 1_000);
        assert_eq!(b.pause_ms(Pause::Failed, W), 1_000);
        assert_eq!(b.pause_ms(Pause::Failed, W), 1_000);
        assert_eq!(b.pause_ms(Pause::Dropped, W), 2_000);
        assert_eq!(b.pause_ms(Pause::Failed, W), 4_000);
        // A lease ends it: the next loss starts short again, and a first-time failure is fixed.
        b.link_up();
        assert_eq!(b.pause_ms(Pause::Failed, W), 10_000);
        b.link_lost(W);
        assert_eq!(b.pause_ms(Pause::Dropped, W), 1_000);
    }

    #[test]
    fn a_new_configuration_ends_the_growth() {
        let mut b = Backoff::new();
        b.link_lost(W);
        for _ in 0..6 {
            b.pause_ms(Pause::Failed, W);
        }
        assert_eq!(b.pause_ms(Pause::Changed, W), 200);
        assert!(!b.lost && b.taken == 0);
        assert_eq!(b.pause_ms(Pause::Failed, W), 10_000);
    }

    #[test]
    fn new_settings_during_a_lost_link_pause_end_the_growth() {
        let mut b = Backoff::new();
        b.link_lost(W);
        for _ in 0..8 {
            b.pause_ms(Pause::Failed, W);
        }
        // The 60 s pause was cut short by new settings; the join with them fails: the fixed
        // 10 s, not another 60 s, and the growth is over.
        assert_eq!(b.pause_ms(Pause::Failed, W + 1), 10_000);
        assert_eq!(b.pause_ms(Pause::Dropped, W + 1), 5_000);
        // The old generation coming back (a counter that wrapped) is a change as well.
        assert_eq!(b.pause_ms(Pause::Failed, W), 10_000);
    }

    #[test]
    fn new_settings_after_the_wait_for_settings_end_the_growth() {
        let mut b = Backoff::new();
        b.link_lost(W);
        b.pause_ms(Pause::Dropped, W);
        // The loop found nothing configured (no pause was taken), then settings arrived under
        // another generation, and the refused or failed join pauses fresh.
        assert_eq!(b.pause_ms(Pause::Failed, W + 2), 10_000);
        // A refused configuration under the same new generation stays fixed too.
        assert_eq!(b.pause_ms(Pause::Failed, W + 2), 10_000);
    }

    #[test]
    fn a_loss_under_new_settings_grows_from_the_short_pause() {
        let mut b = Backoff::new();
        b.link_lost(W);
        b.pause_ms(Pause::Failed, W);
        b.link_lost(W + 1);
        assert_eq!(b.pause_ms(Pause::Dropped, W + 1), 1_000);
        assert_eq!(b.pause_ms(Pause::Failed, W + 1), 1_000);
    }

    #[test]
    fn a_join_that_never_gets_a_lease_keeps_growing_the_pauses() {
        let mut b = Backoff::new();
        b.link_lost(W);
        let got: std::vec::Vec<u64> = (0..5).map(|_| b.pause_ms(Pause::Dropped, W)).collect();
        assert_eq!(got, [1_000, 1_000, 1_000, 2_000, 4_000]);
    }

    #[test]
    fn a_request_to_rejoin_ends_the_growth_but_not_the_generation() {
        let mut b = Backoff::new();
        b.link_lost(W);
        for _ in 0..8 {
            b.pause_ms(Pause::Failed, W);
        }
        b.rejoin_now();
        // The join that follows fails: the fixed 10 s, not 60 s; a lease-less join 5 s.
        assert_eq!(b.pause_ms(Pause::Failed, W), 10_000);
        assert_eq!(b.pause_ms(Pause::Dropped, W), 5_000);
        assert!(!b.lost && b.taken == 0 && b.wgen == W);
    }

    #[test]
    fn a_loss_after_a_request_to_rejoin_grows_from_the_short_pause() {
        let mut b = Backoff::new();
        b.link_lost(W);
        for _ in 0..6 {
            b.pause_ms(Pause::Failed, W);
        }
        b.rejoin_now();
        b.link_up();
        b.link_lost(W);
        assert_eq!(b.pause_ms(Pause::Dropped, W), 1_000);
    }

    #[test]
    fn a_request_on_an_idle_backoff_changes_nothing() {
        let mut b = Backoff::new();
        b.link_lost(W);
        b.rejoin_now();
        b.rejoin_now();
        assert_eq!(b.pause_ms(Pause::Failed, W), 10_000);
        let mut fresh = Backoff::new();
        fresh.rejoin_now();
        assert_eq!(fresh.pause_ms(Pause::Failed, W), 10_000);
    }

    #[test]
    fn a_long_outage_stays_at_the_cap() {
        let mut b = Backoff::new();
        b.link_lost(W);
        let last = (0..1_000).map(|_| b.pause_ms(Pause::Failed, W)).last();
        assert_eq!(last, Some(LONG_PAUSE_MAX_MS));
    }
}
