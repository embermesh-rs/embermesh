//! The T-Beam 1W board module takes its pins from the peripherals; `board_hw::tbeam_1w` lists
//! them by hand. This reads the board source and checks the two agree, so a pin added to the
//! board module cannot slip past the lists.

use crate::heltec_pins::{code, gpios};
use crate::pure::battery_adc::{AdcCtrl, CHANNEL_GPIO4};
use crate::pure::board_hw::tbeam_1w::{
    BATTERY, BATTERY_FULL_MV, BATTERY_GPIO, DRIVEN, FAN_GPIO, INPUTS, LED_GPIO, LORA_NRESET_GPIO,
    NEVER_DRIVEN, NTC_GPIO, RADIO_POWER_GPIO, RXEN_GPIO, SD_CS_GPIO,
};
use std::collections::BTreeSet;

const BOARD: &str = include_str!("../../src/boards/lilygo_tbeam_1w.rs");
const FAN: &str = include_str!("../../src/fan.rs");

fn set(pins: &[u8]) -> BTreeSet<u8> {
    pins.iter().copied().collect()
}

#[test]
fn the_board_takes_exactly_the_listed_pins() {
    let taken = gpios(BOARD, "p.");
    let listed: BTreeSet<u8> = set(DRIVEN).union(&set(INPUTS)).copied().collect();
    assert_eq!(taken, listed);
    for pin in NEVER_DRIVEN {
        assert!(!taken.contains(pin), "the T-Beam 1W takes GPIO{pin}");
    }
}

#[test]
fn the_lists_do_not_overlap() {
    let driven = set(DRIVEN);
    let inputs = set(INPUTS);
    let never = set(NEVER_DRIVEN);
    assert!(driven.is_disjoint(&inputs));
    assert!(driven.is_disjoint(&never));
    assert!(inputs.is_disjoint(&never));
    assert_eq!(driven.len(), DRIVEN.len());
    assert_eq!(inputs.len(), INPUTS.len());
}

/// The default and the limit of `v.batteryalert` are per cell: the CLI must see the pack's two.
#[test]
fn the_cli_counts_two_cells_in_series() {
    assert!(code(BOARD).contains("battery_full_mv: BATTERY_FULL_MV"));
    let caps = embermesh::cli::CliCaps {
        battery_full_mv: BATTERY_FULL_MV,
        ..embermesh::cli::CliCaps::repeater()
    };
    assert_eq!(caps.battery_cells(), 2);
}

#[test]
fn the_octal_psram_pins_are_never_driven() {
    for pin in 33..=37 {
        assert!(NEVER_DRIVEN.contains(&pin));
    }
}

#[test]
fn rxen_is_driven_low_before_the_radio_supply_comes_up() {
    let code = code(BOARD);
    let low = code
        .find("unsafe { rxen.clone_unchecked() },\n            Level::Low")
        .expect("RXEN driven low in take()");
    let supply = code
        .find("Output::new(p.GPIO40, Level::High")
        .expect("the radio supply");
    assert!(low < supply);
    assert!(code.contains("rx_en: Some(rxen)"));
}

#[test]
fn the_named_pins_are_where_the_board_takes_them() {
    let code = code(BOARD);
    for (pin, what) in [
        (RADIO_POWER_GPIO, "Output::new(p.GPIO40, Level::High"),
        (FAN_GPIO, "Output::new(p.GPIO41, Level::High"),
        (LED_GPIO, "Output::new(p.GPIO18, Level::Low"),
        (
            SD_CS_GPIO,
            "park(&mut parked, p.GPIO10.into(), Level::High)",
        ),
        (RXEN_GPIO, "let rxen: AnyPin<'static> = p.GPIO21.into()"),
        (LORA_NRESET_GPIO, "reset: p.GPIO3.into()"),
        (NTC_GPIO, "FanHw::new(fan_out, p.GPIO14)"),
        (BATTERY_GPIO, "BatteryHw::new_gpio4(p.GPIO4)"),
    ] {
        assert!(
            code.contains(what),
            "GPIO{pin}: `{what}` not in the board module"
        );
        assert!(what.contains(&std::format!("GPIO{pin}")));
    }
}

#[test]
fn the_deep_sleep_levels_turn_the_lna_fan_led_and_radio_supply_off() {
    let code = code(BOARD);
    for name in ["RXEN_GPIO", "FAN_GPIO", "LED_GPIO", "RADIO_POWER_GPIO"] {
        assert!(
            code.contains(&std::format!("({name}, Level::Low)")),
            "{name} is not held low in deep sleep"
        );
    }
    // The radio's supply is not parked: a parked pin is held at its run level (high) in deep
    // sleep, which would keep the radio powered.
    assert!(!code.contains("p.GPIO40.into(), Level::High"));
}

#[test]
fn the_fan_module_reads_the_thermistor_pad_only() {
    // GPIO14 is ADC2 channel 3; the fan output arrives as an argument.
    assert_eq!(gpios(FAN, ""), BTreeSet::from([NTC_GPIO]));
    assert!(code(FAN).contains("NTC_CHANNEL: u8 = 3"));
}

#[test]
fn the_battery_reads_gpio4_on_adc1_channel_3_without_a_switch() {
    assert_eq!(CHANNEL_GPIO4, 3);
    assert_eq!(BATTERY.channel, CHANNEL_GPIO4);
    assert_eq!(BATTERY.ctrl, AdcCtrl::None);
}
