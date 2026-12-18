//! Edge-case tests of the OTA path decision (`pure::ota_path`): the image matrix, the `start ota`
//! state table, sequences, and the boot-flag rule for images without the hotspot.

use crate::pure::ota_path::{
    OtaBuild, OtaRole, StaOta, StaState, hotspot_role, sta_ota_start, station_role,
};
use std::cell::Cell;
use std::format;

/// (name, role, build) of every shipped image kind.
fn images() -> [(&'static str, OtaRole, OtaBuild); 8] {
    let hot = OtaBuild {
        hotspot: true,
        station: false,
        coex_sta: false,
    };
    let up = OtaBuild {
        hotspot: false,
        station: true,
        coex_sta: false,
    };
    let none = OtaBuild::default();
    [
        ("companion", OtaRole::Companion, hot),
        ("repeater", OtaRole::Repeater, hot),
        ("room_server", OtaRole::RoomServer, hot),
        ("repeater_uplink", OtaRole::Repeater, up),
        ("room_server_uplink", OtaRole::RoomServer, up),
        ("observer", OtaRole::Observer, up),
        ("sensor", OtaRole::Other, none),
        ("kiss", OtaRole::Other, none),
    ]
}

#[test]
fn each_shipped_image_has_exactly_the_required_path() {
    for (name, role, b) in images() {
        let (h, s) = (hotspot_role(role, b), station_role(role, b));
        let (want_h, want_s) = match name {
            "companion" | "repeater" | "room_server" => (true, false),
            "repeater_uplink" | "room_server_uplink" | "observer" => (false, true),
            _ => (false, false),
        };
        assert_eq!((h, s), (want_h, want_s), "{name}");
    }
}

/// The observer image as built today has no `ota-ap`, and must be station-only even if the
/// station feature were absent from the host view (it is always a station role).
#[test]
fn observer_is_station_whatever_the_features() {
    for hotspot in [false, true] {
        for station in [false, true] {
            for coex_sta in [false, true] {
                let b = OtaBuild {
                    hotspot,
                    station,
                    coex_sta,
                };
                assert!(station_role(OtaRole::Observer, b));
                assert!(!hotspot_role(OtaRole::Observer, b));
            }
        }
    }
}

/// The retained OTA-mode flag on an image without the hotspot: `lib.rs` keeps the mode only if
/// `hotspot_role` holds; so for every no-hotspot build and every role it must be dropped.
#[test]
fn retained_ota_flag_is_dropped_on_every_no_hotspot_image() {
    for (name, role, b) in images() {
        let keeps = b.hotspot && hotspot_role(role, b);
        let hotspot_image = matches!(name, "companion" | "repeater" | "room_server");
        assert_eq!(keeps, hotspot_image, "{name}");
    }
    for station in [false, true] {
        for coex_sta in [false, true] {
            for role in [
                OtaRole::Companion,
                OtaRole::Repeater,
                OtaRole::RoomServer,
                OtaRole::Observer,
                OtaRole::Other,
            ] {
                let b = OtaBuild {
                    hotspot: false,
                    station,
                    coex_sta,
                };
                assert!(!hotspot_role(role, b), "{role:?} {b:?}");
            }
        }
    }
}

/// Exhaustive table over every state and every `possible()` result.
#[test]
fn start_table_exhaustive() {
    let addrs = [
        None,
        Some([0, 0, 0, 0]),
        Some([255, 255, 255, 255]),
        Some([192, 168, 1, 23]),
    ];
    for station_on in [false, true] {
        for page_running in [false, true] {
            for open_or_done in [false, true] {
                for addr in addrs {
                    for refuse in [false, true] {
                        let s = StaState {
                            station_on,
                            page_running,
                            open_or_done,
                            addr,
                        };
                        let asked = Cell::new(0);
                        let r = sta_ota_start(&s, || {
                            asked.set(asked.get() + 1);
                            if refuse { Err(-1) } else { Ok(()) }
                        });
                        let ctx = format!("{s:?} refuse={refuse}");
                        // Precedence per the requirements.
                        let want = if !station_on {
                            Ok(StaOta::StationOff)
                        } else if !page_running {
                            Ok(StaOta::PageDown)
                        } else if open_or_done {
                            Ok(StaOta::Already)
                        } else if refuse {
                            Err(-1)
                        } else {
                            Ok(addr.map_or(StaOta::NoAddress, StaOta::Open))
                        };
                        assert_eq!(r, want, "{ctx}");
                        let want_asked = u32::from(station_on && page_running && !open_or_done);
                        assert_eq!(asked.get(), want_asked, "{ctx}");
                        // Never a success without a page.
                        if let Ok(StaOta::Open(_)) = r {
                            assert!(
                                station_on
                                    && page_running
                                    && !open_or_done
                                    && addr.is_some()
                                    && !refuse,
                                "{ctx}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// start / stop / start against a small model of the board (the page flag, as `OTA.enable` and
/// `OTA.disable` do), plus a lost lease in between.
#[test]
fn start_stop_start_sequence() {
    let mut open = false;
    let mut addr = Some([10, 1, 2, 3]);
    let step = |open: &mut bool, addr: Option<[u8; 4]>| {
        let s = StaState {
            station_on: true,
            page_running: true,
            open_or_done: *open,
            addr,
        };
        let r = sta_ota_start(&s, || Ok::<(), i32>(())).unwrap();
        if matches!(r, StaOta::Open(_)) {
            *open = true;
        }
        r
    };
    assert_eq!(step(&mut open, addr), StaOta::Open([10, 1, 2, 3]));
    assert_eq!(step(&mut open, addr), StaOta::Already);
    open = false; // stop ota
    addr = None; // lease lost while closed
    assert_eq!(step(&mut open, addr), StaOta::NoAddress);
    assert!(!open, "no page may be open after a NoAddress");
    addr = Some([10, 1, 2, 4]);
    assert_eq!(step(&mut open, addr), StaOta::Open([10, 1, 2, 4]));
    // The lease is lost with the page open: still "already active", no new window.
    assert_eq!(step(&mut open, None), StaOta::Already);
}

/// An update that cannot be taken (low battery, busy) never opens a page, whatever the address,
/// and the error is returned unchanged (including extreme codes).
#[test]
fn refused_update_never_opens_a_page() {
    for code in [i32::MIN, -1, -5, -115, 0, i32::MAX] {
        for addr in [None, Some([255, 255, 255, 255])] {
            let s = StaState {
                station_on: true,
                page_running: true,
                open_or_done: false,
                addr,
            };
            assert_eq!(sta_ota_start(&s, || Err(code)), Err(code));
        }
    }
}

/// The `handheld-ota` feature's list in `fw-esp/Cargo.toml`.
fn handheld_features() -> std::vec::Vec<&'static str> {
    const MANIFEST: &str = include_str!("../../Cargo.toml");
    let start = MANIFEST
        .find("\nhandheld-ota = [")
        .expect("the handheld-ota feature");
    let list = &MANIFEST[start..];
    let list = &list[list.find('[').expect("[") + 1..list.find(']').expect("]")];
    list.split(',')
        .map(|f| f.trim().trim_matches('"'))
        .filter(|f| !f.is_empty())
        .collect()
}

/// The T-Deck's `start ota` is refused ("no OTA in this build"): its build has neither the
/// hotspot (a reboot into it would install without the device's decision) nor a station path,
/// and the firmware asserts the same at compile time (`board.rs`).
#[test]
fn the_handheld_build_offers_no_start_ota() {
    let features = handheld_features();
    for f in [
        "ota-ap",
        "wifi",
        "wifi-station",
        "companion-wifi",
        "coex-spike",
        "coex-spike-sta-ota",
    ] {
        assert!(!features.contains(&f), "handheld-ota enables {f}");
    }
    assert!(features.contains(&"tdeck-ui") && features.contains(&"ota"));
    // What `OtaBuild::current()` is with those features.
    let handheld = OtaBuild {
        hotspot: false,
        station: false,
        coex_sta: false,
    };
    assert!(!hotspot_role(OtaRole::Companion, handheld));
    assert!(!station_role(OtaRole::Companion, handheld));
}
