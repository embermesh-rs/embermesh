//! The WiFi station task.
//!
//! It waits until the role has configured an SSID, joins with WPA2-PSK when a PSK is set and
//! open otherwise, waits for the DHCP lease, and then marks the network ready. After a failed
//! join it tries again in 10 s, after a drop in 5 s, as ZephCore's observer does. A new WiFi
//! generation (the role changed the SSID or PSK) disconnects and joins again 200 ms later.
//!
//! The logs carry the SSID's length at most, never the PSK. The PSK passes through esp-radio's
//! station configuration, a plain array without zeroize that this task cannot wipe (it sits in
//! the task's state until the next join replaces it); the driver keeps its own copy as well.

/// Wait after a failed join.
pub const RETRY_AFTER_FAIL_MS: u64 = 10_000;
/// Wait after the station dropped off the access point.
pub const RETRY_AFTER_DROP_MS: u64 = 5_000;
/// Wait after a new WiFi configuration, before joining again.
pub const RETRY_AFTER_CHANGE_MS: u64 = 200;
/// Longest wait for the DHCP lease after joining; then the station leaves and tries again.
pub const DHCP_TIMEOUT_MS: u64 = 30_000;

/// The part of a NUL-padded creds field before its first NUL (the whole field without one).
pub fn field(f: &[u8]) -> &[u8] {
    f.iter().position(|&b| b == 0).map_or(f, |n| &f[..n])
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

#[cfg(target_os = "none")]
pub(crate) use hw::wifi_task;

/// Bench feature `wifi-link-stats`: raised to log the link quality at once (the OTA timing
/// probe does it on a socket read stall).
#[cfg(all(target_os = "none", feature = "wifi-link-stats"))]
pub(crate) static PROBE_NOW: embassy_sync::signal::Signal<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> = embassy_sync::signal::Signal::new();

#[cfg(target_os = "none")]
mod hw {
    use em_app::uplink::UPLINK;
    use embassy_futures::select::{Either, select};
    use embassy_time::{Duration, Timer, with_timeout};
    use embermesh::uplink::UplinkCommon;
    use esp_radio::wifi::sta::StationConfig;
    use esp_radio::wifi::{AuthenticationMethodConfig, Config, Password, Ssid, WifiController};
    use log::{info, warn};
    use zeroize::Zeroize;

    use super::{Auth, DHCP_TIMEOUT_MS, Pause, auth_for, field, pause_ms};
    use crate::net::{NetStack, set_link};

    /// Completes once the WiFi generation differs from `wgen`.
    async fn gen_changed(wgen: u32) {
        while UPLINK.wifi_gen() == wgen {
            UPLINK.changed().await;
        }
    }

    /// Waits `p`'s pause, cut short by a configuration change.
    async fn pause(p: Pause, wgen: u32) {
        let _ = select(
            Timer::after(Duration::from_millis(pause_ms(p))),
            gen_changed(wgen),
        )
        .await;
    }

    /// Builds the station configuration from the shared settings; `None` while no SSID is set
    /// or a field does not fit the driver.
    fn station_config(creds: &UplinkCommon) -> Option<Config> {
        let ssid = field(&creds.wifi_ssid);
        if ssid.is_empty() {
            return None;
        }
        let psk = field(&creds.wifi_psk);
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
    #[cfg(feature = "ota-ps-none")]
    mod ota_ps {
        use core::sync::atomic::{AtomicBool, Ordering};

        use embassy_futures::select::{Either, Either3, select3};
        use embassy_time::Timer;
        use esp_radio::wifi::sta::DisconnectedInfo;
        use esp_radio::wifi::{PowerSaveMode, WifiController, WifiError};
        use log::{info, warn};

        use super::gen_changed;
        use crate::net::ota_http::OTA;

        /// `PowerSaveMode::None` is in effect (the driver accepted it).
        static PS_NONE: AtomicBool = AtomicBool::new(false);

        /// Asks the driver for the mode the upload page's state calls for, if it is not in
        /// effect yet, and logs the answer. A refusal is logged and tried again on the next
        /// change or join.
        fn apply(ctl: &mut WifiController<'static>) {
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
            ctl: &mut WifiController<'static>,
            wgen: u32,
        ) -> Either<Result<DisconnectedInfo, WifiError>, ()> {
            loop {
                apply(ctl);
                let open = OTA.is_enabled();
                match select3(
                    ctl.wait_for_disconnect_async(),
                    gen_changed(wgen),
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
    #[cfg(feature = "wifi-link-stats")]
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
        use super::gen_changed;
        use crate::net::wifi::PROBE_NOW;

        /// The period of the plain log line.
        const EVERY_MS: u64 = 5_000;

        /// One line: `wifi link: rssi <dBm> ch <primary>[/<secondary>] bssid <aa:..> [reason]`.
        /// The SSID is never logged. TX power and retry counters are not in the public API.
        pub(super) fn log_link(ctl: &WifiController<'static>, reason: &str) {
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
            ctl: &mut WifiController<'static>,
            wgen: u32,
        ) -> Either<Result<DisconnectedInfo, WifiError>, ()> {
            loop {
                let reason =
                    match select3(ctl.wait_for_disconnect_async(), gen_changed(wgen), tick()).await
                    {
                        Either3::First(r) => return Either::First(r),
                        Either3::Second(()) => return Either::Second(()),
                        Either3::Third(r) => r,
                    };
                log_link(ctl, reason);
            }
        }
    }

    /// The station: joins, holds the link, rejoins (see the module docs).
    #[embassy_executor::task]
    pub(crate) async fn wifi_task(mut ctl: WifiController<'static>, stack: NetStack) -> ! {
        let mut cfg = UplinkCommon::BLANK;
        loop {
            let wgen = UPLINK.wifi_gen();
            let cfg_gen = UPLINK.snapshot_common(&mut cfg);
            let station = if cfg_gen == 0 {
                None
            } else {
                station_config(&cfg)
            };
            let ssid_len = field(&cfg.wifi_ssid).len();
            cfg.zeroize();
            let Some(station) = station else {
                // Not configured yet (or an SSID or PSK the driver cannot take): wait for a
                // change.
                if cfg_gen != 0 && ssid_len != 0 {
                    warn!("wifi: the stored SSID or PSK is not usable");
                }
                gen_changed(wgen).await;
                continue;
            };
            if let Err(e) = ctl.set_config(&station) {
                warn!("wifi: configuration refused: {e:?}");
                pause(Pause::Failed, wgen).await;
                continue;
            }
            // A refused configuration stops the driver and the next one restarts it, which may
            // reset the power: set it again (harmless when the driver was not restarted).
            crate::net::apply_max_tx_power(&mut ctl, false);
            info!("wifi: joining ({ssid_len}-byte SSID)");
            let joined = match select(ctl.connect_async(), gen_changed(wgen)).await {
                Either::First(r) => r,
                Either::Second(()) => {
                    let _ = ctl.disconnect_async().await;
                    pause(Pause::Changed, wgen).await;
                    continue;
                }
            };
            if let Err(e) = joined {
                warn!("wifi: join failed: {e:?}");
                pause(Pause::Failed, wgen).await;
                continue;
            }
            info!("wifi: joined, waiting for DHCP");
            let leased = select(
                with_timeout(
                    Duration::from_millis(DHCP_TIMEOUT_MS),
                    stack.wait_config_up(),
                ),
                gen_changed(wgen),
            )
            .await;
            match leased {
                Either::First(Ok(())) => {
                    if let Some(v4) = stack.config_v4() {
                        info!("wifi: address {}", v4.address);
                    }
                    set_link(true);
                    #[cfg(not(any(feature = "ota-ps-none", feature = "wifi-link-stats")))]
                    let held = select(ctl.wait_for_disconnect_async(), gen_changed(wgen)).await;
                    #[cfg(all(feature = "wifi-link-stats", not(feature = "ota-ps-none")))]
                    let held = stats::hold_link(&mut ctl, wgen).await;
                    #[cfg(feature = "ota-ps-none")]
                    let held = ota_ps::hold_link(&mut ctl, wgen).await;
                    let why = match held {
                        Either::First(r) => {
                            match r {
                                Ok(info) => warn!("wifi: dropped ({:?})", info.reason),
                                Err(e) => warn!("wifi: dropped ({e:?})"),
                            }
                            Pause::Dropped
                        }
                        Either::Second(()) => Pause::Changed,
                    };
                    set_link(false);
                    if why == Pause::Changed {
                        info!("wifi: new configuration, rejoining");
                        let _ = ctl.disconnect_async().await;
                    }
                    pause(why, wgen).await;
                }
                Either::First(Err(_)) => {
                    warn!("wifi: no DHCP lease in {} s", DHCP_TIMEOUT_MS / 1000);
                    let _ = ctl.disconnect_async().await;
                    pause(Pause::Dropped, wgen).await;
                }
                Either::Second(()) => {
                    let _ = ctl.disconnect_async().await;
                    pause(Pause::Changed, wgen).await;
                }
            }
        }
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
    fn pauses_match_zephcore() {
        assert_eq!(pause_ms(Pause::Failed), 10_000);
        assert_eq!(pause_ms(Pause::Dropped), 5_000);
        assert_eq!(pause_ms(Pause::Changed), 200);
    }
}
