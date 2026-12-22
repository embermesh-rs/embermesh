//! The Station G2's board module against the hand-kept lists of `board_hw::station_g2`, as
//! `tbeam_pins` does for the T-Beam 1W, and the facts that protect its PA.

use crate::heltec_pins::{code, gpios};
use crate::pure::board_hw::station_g2::{
    BUTTON_GPIO, DEFAULT_TX_DBM, DRIVEN, INPUTS, LORA_NRESET_GPIO, MAX_TX_DBM, NEVER_DRIVEN,
};
use crate::pure::board_hw::{
    EmbeddedPsram, PsramKind, PsramVerdict, default_tx_power_dbm, psram_verdict,
};
use std::collections::BTreeSet;

const BOARD: &str = include_str!("../../src/boards/station_g2.rs");
const BOARDS: &str = include_str!("../../src/boards/mod.rs");
const CARGO: &str = include_str!("../../Cargo.toml");
const OTHERS: [&str; 7] = [
    include_str!("../../src/boards/heltec_v3.rs"),
    include_str!("../../src/boards/heltec_v4.rs"),
    include_str!("../../src/boards/heltec_v4r8.rs"),
    include_str!("../../src/boards/lilygo_tbeam_1w.rs"),
    include_str!("../../src/boards/lilygo_tbeam_supreme.rs"),
    include_str!("../../src/boards/rak3112.rs"),
    include_str!("../../src/boards/xiao_esp32s3.rs"),
];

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
    // The octal PSRAM's bus.
    for pin in 33..=37 {
        assert!(never.contains(&pin));
    }
}

#[test]
fn the_radio_pins_are_the_references() {
    // ZephCore `board.overlay` and MeshCore `platformio.ini`.
    let code = code(BOARD);
    for line in [
        "sck: p.GPIO12.into()",
        "miso: p.GPIO14.into()",
        "mosi: p.GPIO13.into()",
        "nss: p.GPIO11.into()",
        "reset: p.GPIO21.into()",
        "busy: p.GPIO47.into()",
        "dio1: p.GPIO48.into()",
    ] {
        assert!(code.contains(line), "{line}");
    }
    assert_eq!(LORA_NRESET_GPIO, 21);
}

#[test]
fn the_button_is_no_deep_sleep_wake_source() {
    // The ESP32-S3's RTC GPIOs are 0 to 21.
    const { assert!(BUTTON_GPIO > 21) };
    assert!(code(BOARD).contains("wake_button: None"));
}

#[test]
fn the_pa_is_capped_at_19_dbm() {
    assert_eq!((MAX_TX_DBM, DEFAULT_TX_DBM), (19, 7));
    // Even with the default missing, a fresh node stays at the cap.
    assert_eq!(
        default_tx_power_dbm(Some(DEFAULT_TX_DBM), 22, MAX_TX_DBM),
        7
    );
    assert_eq!(default_tx_power_dbm(None, 22, MAX_TX_DBM), 19);
    let code = code(BOARD);
    assert!(code.contains("max_power_dbm: MAX_TX_DBM"));
    assert!(code.contains("pa_mode: PaMode::External"));
    assert!(code.contains("assert!(SPEC.lora.max_power_dbm == 19)"));
}

#[test]
fn the_board_is_built_only_with_the_external_pa_setting() {
    assert!(BOARDS.contains("#[cfg(feature = \"external-pa\")]\npub mod station_g2;"));
    assert!(CARGO.contains("\nexternal-pa = [\"em-radio/external-pa\"]\n"));
    let bins: std::vec::Vec<&str> = CARGO
        .split("[[bin]]")
        .filter(|b| b.contains("name = \"station_g2_"))
        .collect();
    assert_eq!(bins.len(), 9);
    for b in bins {
        assert!(b.contains("\"external-pa\""), "{b}");
    }
}

#[test]
fn only_the_g2_starts_with_the_rx_gain_boost_off() {
    assert!(code(BOARD).contains("rx_boost_default: false"));
    for other in OTHERS {
        assert!(code(other).contains("rx_boost_default: true"));
    }
}

#[test]
fn the_image_runs_on_an_octal_part_only() {
    assert!(code(BOARD).contains("psram: PsramKind::Octal8M"));
    assert!(code(BOARD).contains("efuse_guard: true"));
    assert_eq!(
        psram_verdict(PsramKind::Octal8M, EmbeddedPsram::None),
        PsramVerdict::Halt
    );
}
