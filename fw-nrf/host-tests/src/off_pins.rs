//! The power-off pin list (`BoardSpec::off_pins`) of every nRF board against its LEDs.
//!
//! At power-off the LED task has stopped and a GPIO keeps its level through System OFF, so an LED
//! that is lit at that moment stays lit until the node is woken or the battery is empty. Every
//! LED the board hands to that task must therefore be in the board's list, at its off level. The
//! board modules only build for the chip, so this reads their source.

use std::string::String;
use std::vec::Vec;

/// `(port, pin, off level is high)`.
type Pin = (u8, u8, bool);

/// `(module, source, LEDs)`: the pins and polarities of ZephCore's devicetrees (`led0`,
/// `lora-tx-led`), checked against MeshCore's `variant.h` for the boards it has.
const BOARDS: &[(&str, &str, &[Pin])] = &[
    (
        "ablabs_xiao_nrf54l15_lr2021",
        include_str!("../../src/boards/ablabs_xiao_nrf54l15_lr2021.rs"),
        &[(2, 0, true)],
    ),
    (
        "elecrow_thinknode_m1",
        include_str!("../../src/boards/elecrow_thinknode_m1.rs"),
        &[(1, 4, false), (0, 13, false)],
    ),
    (
        "elecrow_thinknode_m3",
        include_str!("../../src/boards/elecrow_thinknode_m3.rs"),
        &[(1, 3, true)],
    ),
    (
        "heltec_t096",
        include_str!("../../src/boards/heltec_t096.rs"),
        &[(0, 28, false)],
    ),
    (
        "heltec_t1",
        include_str!("../../src/boards/heltec_t1.rs"),
        &[(0, 16, true)],
    ),
    (
        "heltec_t114",
        include_str!("../../src/boards/heltec_t114.rs"),
        &[(1, 3, true)],
    ),
    (
        "lilygo_techo",
        include_str!("../../src/boards/lilygo_techo.rs"),
        &[(0, 14, true), (0, 15, true)],
    ),
    (
        "lilygo_techo_lite",
        include_str!("../../src/boards/lilygo_techo_lite.rs"),
        &[(1, 5, true), (1, 7, true)],
    ),
    (
        "rak3401_1w",
        include_str!("../../src/boards/rak3401_1w.rs"),
        &[(1, 4, false), (1, 3, false)],
    ),
    (
        "rak4631",
        include_str!("../../src/boards/rak4631.rs"),
        &[(1, 3, false), (1, 4, false)],
    ),
    (
        "rak_wismesh_tag",
        include_str!("../../src/boards/rak_wismesh_tag.rs"),
        &[(1, 3, false)],
    ),
    (
        "seeed_sensecap_solar",
        include_str!("../../src/boards/seeed_sensecap_solar.rs"),
        &[(0, 15, false), (0, 19, false)],
    ),
    (
        "seeed_t1000e",
        include_str!("../../src/boards/seeed_t1000e.rs"),
        &[(0, 24, false)],
    ),
    (
        "seeed_wio_tracker_l1",
        include_str!("../../src/boards/seeed_wio_tracker_l1.rs"),
        &[(1, 1, false)],
    ),
    (
        "xiao_nrf52840",
        include_str!("../../src/boards/xiao_nrf52840.rs"),
        &[(0, 6, true), (0, 26, true)],
    ),
    (
        "xiao_nrf54l15",
        include_str!("../../src/boards/xiao_nrf54l15.rs"),
        &[(2, 0, true)],
    ),
];

const MODULES: &str = include_str!("../../src/boards/mod.rs");

/// The source without its comments.
fn code(src: &str) -> String {
    src.lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The text between `open` and the next `close` after it.
fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let rest = &s[s.find(open)? + open.len()..];
    Some(&rest[..rest.find(close)?])
}

fn is_high(level: &str) -> bool {
    match level.trim() {
        "Level::High" => true,
        "Level::Low" => false,
        other => panic!("not a level: `{other}`"),
    }
}

/// The board's `off_pins`.
fn off_pins(code: &str) -> Vec<Pin> {
    let list = between(code, "off_pins: &[", "]").expect("an `off_pins` list");
    list.split('(')
        .skip(1)
        .map(|t| {
            let t = t.split(')').next().expect("a closed tuple");
            let mut f = t.split(',').map(str::trim);
            let mut next = || f.next().expect("three fields");
            let (port, pin, level) = (next(), next(), next());
            (
                port.parse().expect("a port"),
                pin.parse().expect("a pin"),
                is_high(level),
            )
        })
        .collect()
}

/// The LEDs `take` hands to the LED task, with the level it creates them at (off).
fn leds(code: &str) -> Vec<Pin> {
    let parts = between(code, "leds: Leds {", "}").expect("the `Leds`");
    ["heartbeat: Some(", "radio: Some("]
        .iter()
        .filter_map(|field| between(parts, field, ")"))
        .map(|name| {
            let open = std::format!("let {name} = Output::new(p.P");
            let args = between(code, &open, ")").unwrap_or_else(|| panic!("no `{open}`"));
            let mut f = args.split(',');
            let (port, pin) = f.next().and_then(|p| p.split_once('_')).expect("a pin");
            (
                port.parse().expect("a port"),
                pin.parse().expect("a pin"),
                is_high(f.next().expect("a level")),
            )
        })
        .collect()
}

#[test]
fn every_led_goes_off_at_power_off() {
    let mut missing = Vec::new();
    for &(name, src, want) in BOARDS {
        let code = code(src);
        assert_eq!(leds(&code), want, "{name}: the LEDs in `take`");
        // The LED task lights an LED at the other level than the one it is created at.
        assert_eq!(
            code.contains("set_leds_active_high();"),
            want.iter().all(|l| !l.2),
            "{name}: polarity"
        );
        let off = off_pins(&code);
        missing.extend(want.iter().filter(|l| !off.contains(l)).map(|&l| (name, l)));
    }
    assert!(missing.is_empty(), "LEDs not switched off: {missing:?}");
}

#[test]
fn no_pin_is_listed_twice_or_shared() {
    for &(name, src, leds) in BOARDS {
        let code = code(src);
        let mut pins: Vec<(u8, u8)> = off_pins(&code).iter().map(|p| (p.0, p.1)).collect();
        pins.sort_unstable();
        let n = pins.len();
        pins.dedup();
        assert_eq!(pins.len(), n, "{name}: a pin twice in `off_pins`");
        // `take` uses an LED's pin for nothing else (a rail, the radio, a bus).
        for (port, pin, _) in leds {
            let uses = code.matches(&std::format!("p.P{port}_{pin:02}")).count();
            assert_eq!(uses, 1, "{name}: P{port}.{pin:02}");
        }
        // The two pins `power_off` sets up itself: the LoRa reset, held low before the list, and
        // the wake button, armed after it.
        let mut own = Vec::new();
        let reset = between(&code, "lora_nreset: (", ")").expect("the LoRa reset");
        own.push(reset.split_once(',').expect("a pin"));
        if let Some(wake) = between(&code, "wake_button: Some(WakePin {", "}") {
            let field = |f: &str| between(wake, f, ",").expect("a wake pin field");
            own.push((field("port:"), field("pin:")));
        }
        for (port, pin) in own {
            let own = (
                port.trim().parse().expect("a port"),
                pin.trim().parse().expect("a pin"),
            );
            assert!(!pins.contains(&own), "{name}: P{}.{:02}", own.0, own.1);
        }
    }
}

/// The RAK boards' rails at power-off: 3V3_S (P1.02, on the RAK3401 also the PA's 5 V boost) and the
/// supply of the radio's front end (P1.05, P0.21) low, and nothing else but the LEDs.
#[test]
fn the_rak_boards_drop_their_rails_and_the_leds_only() {
    let list = |board: &str| {
        let b = BOARDS.iter().find(|b| b.0 == board).expect("the board");
        off_pins(&code(b.1))
    };
    assert_eq!(
        list("rak4631"),
        [(1, 5, false), (1, 2, false), (1, 3, false), (1, 4, false)]
    );
    assert_eq!(
        list("rak3401_1w"),
        [(0, 21, false), (1, 2, false), (1, 3, false), (1, 4, false)]
    );
}

/// The board's `hibernate_keep`.
fn hibernate_keep(code: &str) -> Vec<(u8, u8)> {
    let list = between(code, "hibernate_keep: &[", "]").expect("a `hibernate_keep` list");
    list.split('(')
        .skip(1)
        .map(|t| {
            let (port, pin) = t
                .split(')')
                .next()
                .and_then(|t| t.split_once(','))
                .expect("a pin");
            (
                port.trim().parse().expect("a port"),
                pin.trim().parse().expect("a pin"),
            )
        })
        .collect()
}

/// A divider that is on all the time is not raised for a reading. The hibernation reads the
/// battery after the off pins, so without the divider it would never see it recover.
#[test]
fn the_hibernation_keeps_the_battery_divider_on() {
    let mut dividers = 0;
    for &(name, src, _) in BOARDS {
        let code = code(src);
        let off: Vec<(u8, u8)> = off_pins(&code).iter().map(|p| (p.0, p.1)).collect();
        let keep = hibernate_keep(&code);
        for pin in &keep {
            assert!(off.contains(pin), "{name}: {pin:?} is no off pin");
        }
        if !code.contains("EnableMode::AlwaysOn") {
            continue;
        }
        dividers += 1;
        let pin = between(&code, "let vbat_enable = Output::new(p.P", ",").expect("the divider");
        let (port, pin) = pin.split_once('_').expect("a pin");
        let pin = (
            port.parse().expect("a port"),
            pin.parse().expect("a pin number"),
        );
        assert!(
            !off.contains(&pin) || keep.contains(&pin),
            "{name}: the divider {pin:?} goes off"
        );
    }
    // The XIAO nRF52840 and the SenseCAP Solar, and the two nRF54L15 boards.
    assert_eq!(dividers, 4);
}

#[test]
fn every_board_module_is_covered() {
    let modules: Vec<&str> = MODULES
        .lines()
        .filter_map(|l| l.strip_prefix("pub mod ")?.strip_suffix(';'))
        .collect();
    assert!(!modules.is_empty());
    for m in &modules {
        assert!(BOARDS.iter().any(|b| b.0 == *m), "{m} is not in `BOARDS`");
    }
    assert_eq!(modules.len(), BOARDS.len());
}
