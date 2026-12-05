//! Which WiFi OTA path a role has in an image, and what `start ota` on the station path does.
//!
//! Two paths exist. The hotspot (feature `ota-ap`): `start ota` reboots the node into an OTA mode
//! with an access point of its own. The station (feature `wifi`): `start ota` opens the upload
//! page on the address the node already has on the user's network, with no reboot. The observer
//! always uses the station. The repeater and room server use the hotspot in an image that has it,
//! and the station in an uplink image without it. The companion uses the hotspot (the coex
//! spike's `coex-spike-sta-ota` moves it to the station).

/// A role as far as WiFi OTA is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtaRole {
    /// The companion.
    Companion,
    /// The repeater.
    Repeater,
    /// The room server.
    RoomServer,
    /// The observer.
    Observer,
    /// A role without WiFi OTA (the sensor and the KISS modem).
    Other,
}

/// The OTA code an image carries, from its Cargo features.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OtaBuild {
    /// The OTA hotspot (feature `ota-ap`).
    pub hotspot: bool,
    /// The WiFi station, on which the upload page can run (feature `wifi`).
    pub station: bool,
    /// coex spike, feature `coex-spike-sta-ota`: no hotspot; the companion uses its station.
    pub coex_sta: bool,
}

impl OtaBuild {
    /// The OTA code of this build.
    pub const fn current() -> Self {
        Self {
            hotspot: cfg!(feature = "ota-ap"),
            station: cfg!(feature = "wifi-station"),
            coex_sta: cfg!(feature = "coex-spike-sta-ota"),
        }
    }
}

/// Whether `role` takes WiFi OTA updates through the hotspot (a reboot into the OTA mode) in
/// `build`: the companion, the repeater and the room server, when the image has the hotspot.
pub const fn hotspot_role(role: OtaRole, build: OtaBuild) -> bool {
    build.hotspot
        && !build.coex_sta
        && matches!(
            role,
            OtaRole::Companion | OtaRole::Repeater | OtaRole::RoomServer
        )
}

/// Whether `role` takes WiFi OTA updates through the upload page on its WiFi station in
/// `build`: the observer always; the repeater and the room server in an image with the station
/// and without the hotspot (the uplink images); the companion only in the coex spike's
/// `coex-spike-sta-ota`.
pub const fn station_role(role: OtaRole, build: OtaBuild) -> bool {
    match role {
        OtaRole::Observer => true,
        OtaRole::Repeater | OtaRole::RoomServer => build.station && !build.hotspot,
        OtaRole::Companion => build.coex_sta,
        OtaRole::Other => false,
    }
}

/// The state of the station path when `start ota` arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaState {
    /// The network (station and stack) was started this boot. On the repeater and the room server
    /// it starts only with `uplink.enable on`, read at boot.
    pub station_on: bool,
    /// The upload page's listeners run (they start with the network).
    pub page_running: bool,
    /// The page is already open, or an update was installed in this run.
    pub open_or_done: bool,
    /// The station's address, while it has a lease.
    pub addr: Option<[u8; 4]>,
}

/// What `start ota` on the station path does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaOta {
    /// The station does not run this boot (the uplink is off): nothing can serve the page.
    StationOff,
    /// The network started, but the upload page did not.
    PageDown,
    /// The page is already open, or an update was installed.
    Already,
    /// Open the page; the reply names this address.
    Open([u8; 4]),
    /// The station has no address yet (not joined, or no lease).
    NoAddress,
}

/// Decides `start ota` on the station path. `possible` is the check that the slot writer could
/// take an update now; it runs only when the page would otherwise open (or report the missing
/// address), and its error is returned as is.
///
/// # Errors
///
/// The error of `possible`.
pub fn sta_ota_start<E>(
    s: &StaState,
    possible: impl FnOnce() -> Result<(), E>,
) -> Result<StaOta, E> {
    if !s.station_on {
        return Ok(StaOta::StationOff);
    }
    if !s.page_running {
        return Ok(StaOta::PageDown);
    }
    if s.open_or_done {
        return Ok(StaOta::Already);
    }
    possible()?;
    Ok(match s.addr {
        Some(a) => StaOta::Open(a),
        None => StaOta::NoAddress,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLES: [OtaRole; 5] = [
        OtaRole::Companion,
        OtaRole::Repeater,
        OtaRole::RoomServer,
        OtaRole::Observer,
        OtaRole::Other,
    ];

    fn build(hotspot: bool, station: bool) -> OtaBuild {
        OtaBuild {
            hotspot,
            station,
            coex_sta: false,
        }
    }

    #[test]
    fn plain_images_use_the_hotspot() {
        // companion, repeater, room server: `ota-ap` without `wifi`.
        let b = build(true, false);
        for r in [OtaRole::Companion, OtaRole::Repeater, OtaRole::RoomServer] {
            assert!(hotspot_role(r, b), "{r:?}");
            assert!(!station_role(r, b), "{r:?}");
        }
        assert!(!hotspot_role(OtaRole::Other, b));
        assert!(!station_role(OtaRole::Other, b));
    }

    #[test]
    fn uplink_images_use_the_station_only() {
        // repeater_uplink, room_server_uplink: `wifi` without `ota-ap`.
        let b = build(false, true);
        for r in [OtaRole::Repeater, OtaRole::RoomServer] {
            assert!(!hotspot_role(r, b), "{r:?}");
            assert!(station_role(r, b), "{r:?}");
        }
    }

    #[test]
    fn an_image_with_both_keeps_the_hotspot_for_the_servers() {
        let b = build(true, true);
        for r in [OtaRole::Repeater, OtaRole::RoomServer] {
            assert!(hotspot_role(r, b), "{r:?}");
            assert!(!station_role(r, b), "{r:?}");
        }
    }

    #[test]
    fn the_observer_always_uses_the_station() {
        for hotspot in [false, true] {
            for station in [false, true] {
                let b = build(hotspot, station);
                assert!(station_role(OtaRole::Observer, b));
                assert!(!hotspot_role(OtaRole::Observer, b));
            }
        }
    }

    #[test]
    fn no_ota_code_no_path() {
        let b = OtaBuild::default();
        for r in ROLES {
            assert!(!hotspot_role(r, b), "{r:?}");
            assert_eq!(station_role(r, b), r == OtaRole::Observer, "{r:?}");
        }
    }

    #[test]
    fn the_coex_spike_moves_the_companion_to_the_station() {
        let b = OtaBuild {
            hotspot: true,
            station: true,
            coex_sta: true,
        };
        for r in ROLES {
            assert!(!hotspot_role(r, b), "{r:?}");
        }
        assert!(station_role(OtaRole::Companion, b));
        assert!(station_role(OtaRole::Observer, b));
        assert!(!station_role(OtaRole::Repeater, b));
        assert!(!station_role(OtaRole::Other, b));
    }

    #[test]
    fn no_role_has_both_paths() {
        for hotspot in [false, true] {
            for station in [false, true] {
                for coex_sta in [false, true] {
                    let b = OtaBuild {
                        hotspot,
                        station,
                        coex_sta,
                    };
                    for r in ROLES {
                        assert!(!(hotspot_role(r, b) && station_role(r, b)), "{r:?} {b:?}");
                    }
                }
            }
        }
    }

    const UP: StaState = StaState {
        station_on: true,
        page_running: true,
        open_or_done: false,
        addr: Some([192, 168, 1, 23]),
    };

    fn start(s: StaState) -> Result<StaOta, i32> {
        sta_ota_start(&s, || Ok(()))
    }

    #[test]
    fn a_connected_station_opens_the_page_at_its_address() {
        assert_eq!(start(UP), Ok(StaOta::Open([192, 168, 1, 23])));
    }

    #[test]
    fn the_station_off_wins_over_everything() {
        let s = StaState {
            station_on: false,
            page_running: false,
            open_or_done: false,
            addr: None,
        };
        assert_eq!(start(s), Ok(StaOta::StationOff));
        // The update check is not asked: nothing could take the update.
        assert_eq!(sta_ota_start(&s, || Err(-1)), Ok(StaOta::StationOff));
    }

    #[test]
    fn a_page_that_did_not_start_is_reported() {
        let s = StaState {
            page_running: false,
            ..UP
        };
        assert_eq!(start(s), Ok(StaOta::PageDown));
        assert_eq!(sta_ota_start(&s, || Err(-1)), Ok(StaOta::PageDown));
    }

    #[test]
    fn an_open_page_is_already_active_without_a_new_check() {
        let s = StaState {
            open_or_done: true,
            ..UP
        };
        assert_eq!(start(s), Ok(StaOta::Already));
        assert_eq!(sta_ota_start(&s, || Err(-5)), Ok(StaOta::Already));
    }

    #[test]
    fn no_address_after_the_update_check() {
        let s = StaState { addr: None, ..UP };
        assert_eq!(start(s), Ok(StaOta::NoAddress));
        // A node that cannot take an update says so first.
        assert_eq!(sta_ota_start(&s, || Err(-5)), Err(-5));
    }

    #[test]
    fn the_update_check_refuses_before_the_page_opens() {
        let mut asked = false;
        let r = sta_ota_start(&UP, || {
            asked = true;
            Err(-1)
        });
        assert!(asked);
        assert_eq!(r, Err(-1));
    }
}
