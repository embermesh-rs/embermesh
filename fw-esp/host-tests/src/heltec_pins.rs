//! The Heltec board modules take their pins from the peripherals; `HeltecVariant::driven` and
//! `never_driven` are lists kept by hand. This reads the board sources and checks the pins they
//! take against those lists, so a pin added to a board module cannot slip past them.

use crate::pure::board_hw::HeltecVariant;
use std::collections::BTreeSet;
use std::string::String;
use std::vec::Vec;

const V3: &str = include_str!("../../src/boards/heltec_v3.rs");
const V4: &str = include_str!("../../src/boards/heltec_v4.rs");
const V4R8: &str = include_str!("../../src/boards/heltec_v4r8.rs");
const FEM: &str = include_str!("../../src/boards/heltec_fem.rs");
const BATTERY: &str = include_str!("../../src/chip/battery.rs");

/// Pins a board module takes as inputs or analog pads, not outputs: boot button 0, battery ADC 1,
/// MISO 11, BUSY 13, DIO1 14, the V3's UART0 RX 44, and the battery-divider switch 37 (driven
/// only by the battery reading, on the boards that have the switch).
fn declared_inputs(v: HeltecVariant) -> &'static [u8] {
    match v {
        HeltecVariant::V3 => &[0, 1, 11, 13, 14, 37, 44],
        HeltecVariant::V4 => &[0, 1, 11, 13, 14, 37],
        HeltecVariant::V4R8 => &[0, 1, 11, 13, 14],
    }
}

/// The code of `src` without comment text (line comments only; the sources use no block comments).
pub(crate) fn code(src: &str) -> String {
    src.lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every `GPIO<n>` token in the code of `src` whose preceding text is `prefix` (empty: any).
pub(crate) fn gpios(src: &str, prefix: &str) -> BTreeSet<u8> {
    let code = code(src);
    let needle = std::format!("{prefix}GPIO");
    let mut out = BTreeSet::new();
    let mut rest = code.as_str();
    while let Some(at) = rest.find(&needle) {
        rest = &rest[at + needle.len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(n) = digits.parse() {
            out.insert(n);
        }
    }
    out
}

fn check(v: HeltecVariant, src: &str) {
    let taken = gpios(src, "p.");
    assert!(!taken.is_empty(), "{v:?}: found no pins; parser broken");
    for pin in &taken {
        assert!(
            v.driven().contains(pin) || declared_inputs(v).contains(pin),
            "{v:?} takes GPIO{pin}, which is neither driven nor a declared input"
        );
        assert!(
            !v.never_driven().contains(pin),
            "{v:?} takes GPIO{pin}, which it must never touch"
        );
    }
}

#[test]
fn each_board_takes_only_pins_it_lists() {
    check(HeltecVariant::V3, V3);
    check(HeltecVariant::V4, V4);
    check(HeltecVariant::V4R8, V4R8);
}

#[test]
fn the_shared_modules_name_no_other_pin() {
    // The FEM module gets its pins as arguments; the battery module's own pins are GPIO1 (the
    // Heltec boards' pad) and GPIO4 (the T-Beam 1W's, taken only by `BatteryHw::new_gpio4`).
    assert!(gpios(FEM, "").is_empty());
    assert_eq!(gpios(BATTERY, ""), BTreeSet::from([1, 4]));
    for src in [V3, V4, V4R8] {
        assert!(!code(src).contains("new_gpio4"));
    }
}

#[test]
fn the_parser_sees_a_forbidden_pin() {
    let extra = std::format!("{V4}\nlet x = p.GPIO36;\n");
    assert!(gpios(&extra, "p.").contains(&36));
    assert!(HeltecVariant::V4.never_driven().contains(&36));
    // In a comment it does not count.
    let commented = std::format!("{V4}\n// p.GPIO36\n");
    assert!(!gpios(&commented, "p.").contains(&36));
}
