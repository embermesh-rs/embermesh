//! The T-Beam Supreme's board module against the hand-kept lists of `board_hw::tbeam_supreme`, as
//! `tbeam_pins` does for the T-Beam 1W, and the order around the radio's supply.

use crate::heltec_pins::{code, gpios};
use crate::pure::board_hw::tbeam_supreme::{
    DRIVEN, INPUTS, LORA_NRESET_GPIO, LORA_NSS_GPIO, MAX_TX_DBM, NEVER_DRIVEN, PMU_SCL_GPIO,
    PMU_SDA_GPIO, RADIO_POWER_SETTLE_MS,
};
use crate::pure::board_hw::{EmbeddedPsram, PsramKind, PsramVerdict, psram_verdict};
use std::collections::BTreeSet;

const BOARD: &str = include_str!("../../src/boards/lilygo_tbeam_supreme.rs");
const BOARDS: &str = include_str!("../../src/boards/mod.rs");
const PMU: &str = include_str!("../../src/chip/pmu.rs");
const LIB: &str = include_str!("../../src/lib.rs");
const CARGO: &str = include_str!("../../Cargo.toml");

fn set(pins: &[u8]) -> BTreeSet<u8> {
    pins.iter().copied().collect()
}

#[test]
fn the_board_takes_exactly_the_listed_pins() {
    let taken = gpios(BOARD, "p.");
    let (driven, inputs, never) = (set(DRIVEN), set(INPUTS), set(NEVER_DRIVEN));
    assert_eq!(taken, driven.union(&inputs).copied().collect());
    assert!(driven.is_disjoint(&inputs));
    assert!(taken.is_disjoint(&never));
    // The SD card's and the IMU's bus and chip selects.
    for pin in [34, 35, 36, 37, 47] {
        assert!(never.contains(&pin));
    }
    // The driver gets its pins as arguments.
    assert!(gpios(PMU, "").is_empty());
}

#[test]
fn the_radio_and_pmu_pins_are_the_references() {
    // MeshCore `TBeamBoard.h` (`TBEAM_SUPREME_SX1262`), Meshtastic `tbeam-s3-core/variant.h`.
    let code = code(BOARD);
    for line in [
        "sck: p.GPIO12.into()",
        "miso: p.GPIO13.into()",
        "mosi: p.GPIO11.into()",
        "nss: p.GPIO10.into()",
        "reset: p.GPIO5.into()",
        "busy: p.GPIO4.into()",
        "dio1: p.GPIO1.into()",
        // SDA first.
        "pmu::init(p.GPIO42.into(), p.GPIO41.into())",
    ] {
        assert!(code.contains(line), "{line}");
    }
    assert_eq!((PMU_SDA_GPIO, PMU_SCL_GPIO), (42, 41));
    assert_eq!((LORA_NSS_GPIO, LORA_NRESET_GPIO), (10, 5));
    assert!(PMU.contains("pub fn init(sda: AnyPin<'static>, scl: AnyPin<'static>)"));
}

#[test]
fn the_radio_supply_settles_before_the_radio_pins_are_taken() {
    let code = code(BOARD);
    let at = |s: &str| code.find(s).unwrap_or_else(|| panic!("no `{s}`"));
    let supply = at("pmu::init(");
    let settle = at("delay_millis(RADIO_POWER_SETTLE_MS)");
    let radio = at("let lora = LoraPins");
    assert!(supply < settle && settle < radio);
    const { assert!(RADIO_POWER_SETTLE_MS >= 10) };
}

#[test]
fn both_sleeps_drop_the_supply_after_the_radio_lines() {
    for name in ["LORA_NSS_GPIO", "LORA_MOSI_GPIO", "LORA_SCK_GPIO"] {
        assert!(code(BOARD).contains(&std::format!("({name}, Level::Low)")));
    }
    let lib = code(LIB);
    let at = |body: &str, s: &str| body.find(s).unwrap_or_else(|| panic!("no `{s}`"));
    let hold = &lib[at(&lib, "fn hold_for_sleep(")..];
    let nreset = at(hold, "chip::hold_pin(spec.lora_nreset, Level::Low)");
    let pins = at(hold, "spec.off_pins");
    let rail = at(hold, "chip::pmu::radio_rail_off()");
    assert!(nreset < pins && pins < rail);
    // The power-off and the hibernation hold the pins, and then sleep.
    let off = &lib[at(&lib, "fn power_off(&mut self) -> !")..];
    assert!(at(off, "hold_for_sleep(") < at(off, "boot::deep_sleep("));
    let hibernate = code(include_str!("../../src/hibernate.rs"));
    assert!(at(&hibernate, "hold_for_sleep(") < at(&hibernate, "boot::deep_sleep_for("));
}

#[test]
fn no_octal_psram_is_ever_set_up() {
    let code = code(BOARD);
    assert!(code.contains("psram: PsramKind::None"));
    assert!(code.contains("efuse_guard: true"));
    assert_eq!(
        psram_verdict(PsramKind::None, EmbeddedPsram::Octal8M),
        PsramVerdict::Halt
    );
    assert_eq!(
        psram_verdict(PsramKind::None, EmbeddedPsram::None),
        PsramVerdict::Match
    );
}

#[test]
fn the_board_is_built_only_with_the_pmu_driver() {
    assert!(BOARDS.contains("#[cfg(feature = \"axp2101\")]\npub mod lilygo_tbeam_supreme;"));
    let bins: std::vec::Vec<&str> = CARGO
        .split("[[bin]]")
        .filter(|b| b.contains("name = \"lilygo_tbeam_supreme_"))
        .collect();
    assert_eq!(bins.len(), 6);
    for b in bins {
        assert!(b.contains("\"axp2101\""), "{b}");
    }
}

#[test]
fn the_bare_sx1262_has_its_own_maximum() {
    assert_eq!(MAX_TX_DBM, 22);
    assert!(code(BOARD).contains("pa_mode: PaMode::Table"));
}
