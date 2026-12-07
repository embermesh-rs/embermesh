//! The rules of each chip, on synthetic images that mirror the stock MeshCore and ZephCore files.

mod common;

use common::*;
use em_flashrules::{BOARDS, Code, Confirm, Format, NodeFacts, Region, Step, check};

/// Every confirmation, as a user who gave every flag would.
const ALL: &[Confirm] = &[Confirm::ReplaceBootloader, Confirm::BoardUnverified];
const NRF52: [&str; 4] = ["xiao", "t1", "rak", "techo"];
const NRF54: [&str; 2] = ["xiao54", "xiao54lr"];
const ESP: [&str; 2] = ["xiaos3", "rak3112"];

fn program(format: Format, spans: &[Region]) -> Vec<Step> {
    vec![Step::Program {
        format,
        spans: spans.to_vec(),
    }]
}

// ---------------------------------------------------------------------------------------------
// Any chip

#[test]
fn identity_at_risk_is_always_given() {
    for b in BOARDS {
        for img in [
            &b""[..],
            b"PK\x03\x04",
            b"hello",
            &uf2_range(0x26000, 0x27000, NRF52_FAMILY),
        ] {
            let v = check(b, img, &NodeFacts::default());
            assert!(v.has(Code::IdentityAtRisk), "{}", b.name);
            assert_eq!(v.warnings[0].code, Code::IdentityAtRisk);
        }
    }
}

#[test]
fn empty_unknown_and_zip_are_refused_everywhere() {
    for b in BOARDS {
        let n = NodeFacts::default();
        assert_eq!(refusals(&check(b, b"", &n)), ["E_EMPTY"]);
        assert_eq!(
            refusals(&check(b, b"hello world", &n)),
            ["E_FORMAT_UNKNOWN"]
        );
        assert_eq!(refusals(&check(b, &[0u8; 4096], &n)), ["E_FORMAT_UNKNOWN"]);
        let v = check(b, b"PK\x03\x04\x14\x00manifest.json", &n);
        assert_eq!(refusals(&v), ["E_DFU_ZIP"]);
        assert!(v.refusals[0].detail.contains(".uf2"));
        assert_eq!((v.format, v.plan), (None, None));
    }
}

#[test]
fn a_finding_detail_never_carries_image_bytes() {
    // A label and data that would be visible if a detail quoted the image.
    let mut rows = stock_rows();
    rows[2] = row(0, 0x10, 0x10000, 0x330000, "SECRETLABEL");
    for (name, img) in [
        ("xiaos3", merged(&rows, 3, 0x10000, 0x1000)),
        ("xiao54", b":SECRETSECRET\r\n".to_vec()),
    ] {
        let v = judge(name, &img);
        for f in v.warnings.iter().chain(&v.refusals) {
            assert!(!f.detail.contains("SECRET"), "{f}");
        }
    }
}

#[test]
fn verdict_plan_follows_the_refusals() {
    let v = judge("xiao", &uf2_range(0x27000, 0x28000, NRF52_FAMILY));
    assert!(v.is_allowed(ALL));
    let v = judge("rak", &uf2_range(0x27000, 0x28000, NRF52_FAMILY));
    assert!(!v.is_allowed(ALL) && v.plan.is_none());
    assert_eq!(
        v.format,
        Some(Format::Uf2),
        "the format is known even when refused"
    );
}

// ---------------------------------------------------------------------------------------------
// nRF52840

#[test]
fn xiao_stock_uf2_fits_only_the_xiao() {
    let img = uf2_range(0x27000, 0x80C00, NRF52_FAMILY);
    assert_eq!(img.len() / 512, 1436);
    let v = judge("xiao", &img);
    assert_eq!(refusals(&v), Vec::<&str>::new());
    assert_eq!(warnings(&v), ["W_IDENTITY_AT_RISK", "W_BOARD_NOT_IN_IMAGE"]);
    let plan = v.plan.expect("accepted");
    let span = Region::new(0x27000, 0x80C00 - 0x27000);
    assert_eq!(plan.steps, program(Format::Uf2, &[span]));
    assert_eq!(plan.touches, [span]);
    for other in ["rak", "t1", "techo"] {
        assert_eq!(refusals(&judge(other, &img)), ["E_UF2_BASE"], "{other}");
    }
}

#[test]
fn rak_stock_uf2_fits_the_s140_v6_boards_only() {
    let img = uf2_range(0x26000, 0x91800, NRF52_FAMILY);
    assert_eq!(img.len() / 512, 1720);
    for name in ["rak", "t1", "techo"] {
        assert!(judge(name, &img).is_allowed(ALL), "{name}");
    }
    let v = judge("xiao", &img);
    assert_eq!(refusals(&v), ["E_UF2_BASE"]);
    assert!(v.refusals[0].detail.contains("0x26000"));
}

#[test]
fn uf2_must_stay_below_the_bond_store() {
    assert!(judge("rak", &uf2_range(0x26000, 0xD0000, NRF52_FAMILY)).is_allowed(ALL));
    let v = judge("rak", &uf2_range(0x26000, 0xD0100, NRF52_FAMILY));
    assert_eq!(refusals(&v), ["E_UF2_RANGE"]);
    // A block in the bootloader, far above the app (which also leaves a hole).
    let v = judge("rak", &uf2(&[0x26000, 0xF4000], NRF52_FAMILY));
    assert_eq!(refusals(&v), ["E_UF2_RANGE", "E_UF2_MALFORMED"]);
    // A block in the SoftDevice, below the base.
    let v = judge("rak", &uf2(&[0x1000, 0x26000], NRF52_FAMILY));
    assert_eq!(refusals(&v), ["E_UF2_BASE", "E_UF2_MALFORMED"]);
    assert!(!v.has(Code::OverwritesData));
}

#[test]
fn uf2_family_is_checked_on_every_block() {
    let mut img = uf2_range(0x26000, 0x26400, NRF52_FAMILY);
    put32(&mut img, 2 * 512 + 28, 0x6851_5BE5);
    assert_eq!(refusals(&judge("rak", &img)), ["E_UF2_FAMILY"]);
    // Without the family flag the block has no family.
    let mut img = uf2_range(0x26000, 0x26400, NRF52_FAMILY);
    put32(&mut img, 8, 0);
    assert_eq!(refusals(&judge("rak", &img)), ["E_UF2_FAMILY"]);
}

#[test]
fn malformed_uf2_is_refused() {
    let good = uf2_range(0x26000, 0x26400, NRF52_FAMILY);
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    cases.push(("truncated", good[..good.len() - 1].to_vec()));
    let mut m = good.clone();
    put32(&mut m, 512 + 508, 0);
    cases.push(("end magic", m));
    let mut m = good.clone();
    put32(&mut m, 512 + 16, 255);
    cases.push(("payload size", m));
    let mut m = good.clone();
    put32(&mut m, 512 + 12, 0x26080);
    cases.push(("misaligned", m));
    let mut m = good.clone();
    put32(&mut m, 512 + 20, 7);
    cases.push(("sequence", m));
    let mut m = good.clone();
    put32(&mut m, 512 + 24, 9);
    cases.push(("count", m));
    let mut m = good.clone();
    put32(&mut m, 512 + 8, 0x2001);
    cases.push(("not main flash", m));
    let mut m = good.clone();
    put32(&mut m, 512 + 8, 0x3000);
    cases.push(("file container", m));
    let mut m = uf2(&[0x26000, 0x26100, 0x26000], NRF52_FAMILY);
    m[2 * 512 + 40] ^= 1;
    cases.push(("conflicting duplicate", m));
    for (what, img) in cases {
        let v = judge("rak", &img);
        assert_eq!(refusals(&v), ["E_UF2_MALFORMED"], "{what}");
        assert!(v.plan.is_none(), "{what}");
    }
}

#[test]
fn identical_duplicate_blocks_are_accepted() {
    // The fixture derives the data from the address, so a repeated address repeats the data.
    let img = uf2(&[0x26000, 0x26100, 0x26000], NRF52_FAMILY);
    let v = judge("rak", &img);
    assert!(v.is_allowed(ALL), "{:?}", v.refusals);
    assert_eq!(v.plan.unwrap().touches, [Region::new(0x26000, 0x200)]);
}

#[test]
fn uf2_is_for_the_nrf52_only() {
    let img = uf2_range(0x26000, 0x27000, NRF52_FAMILY);
    for name in NRF54.iter().chain(&ESP) {
        assert_eq!(refusals(&judge(name, &img)), ["E_WRONG_CHIP"], "{name}");
    }
}

#[test]
fn hex_elf_and_raw_are_the_wrong_format_on_the_nrf52() {
    let raw = vector_table(0x2004_0000, 0x0002_7101, 0x1000);
    for img in [
        ihex_range(0x27000, 0x28000),
        elf32_arm(&[(0x27000, 0x100)]),
        raw,
    ] {
        assert_eq!(refusals(&judge("xiao", &img)), ["E_WRONG_FORMAT"]);
    }
}

// ---------------------------------------------------------------------------------------------
// ESP32-S3

const MERGED_REPEATER_LEN: usize = 0x11F820;

#[test]
fn rak3112_stock_merged_is_accepted_with_the_smaller_flash_warning() {
    let img = merged(&stock_rows(), 3, 0x10000, MERGED_REPEATER_LEN);
    let v = judge("rak3112", &img);
    assert_eq!(v.format, Some(Format::EspMerged));
    assert_eq!(refusals(&v), Vec::<&str>::new());
    assert!(v.has(Code::EspFlashSmaller));
    assert!(v.has(Code::ReplacesBootloader));
    assert!(v.has(Code::BoardNotInImage), "a XIAO image looks the same");
    assert!(
        !v.has(Code::DataUnderPartition),
        "0xF9C000 is outside the 8 MB table"
    );
    assert!(!v.has(Code::OverwritesData));
    assert_eq!(
        v.confirm,
        [Confirm::ReplaceBootloader, Confirm::BoardUnverified]
    );
    let plan = v.plan.expect("accepted");
    let len = img.len() as u32;
    assert_eq!(
        plan.steps,
        [Step::WriteBytes {
            addr: 0,
            from: 0,
            len
        }]
    );
    assert_eq!(plan.touches, [Region::new(0, len)]);
}

#[test]
fn xiao_stock_merged_warns_that_app1_covers_the_data() {
    let img = merged(&stock_rows(), 3, 0x10000, 0x117BE0);
    let v = judge("xiaos3", &img);
    assert_eq!(refusals(&v), Vec::<&str>::new());
    assert!(v.has(Code::DataUnderPartition));
    assert!(!v.has(Code::EspFlashSmaller));
    assert!(v.plan.is_some());
    let d = &v
        .warnings
        .iter()
        .find(|w| w.code == Code::DataUnderPartition)
        .unwrap()
        .detail;
    assert!(d.contains("0x340000") && d.contains("0x39c000"), "{d}");
}

#[test]
fn a_merged_image_over_the_data_windows_warns() {
    // One large app partition, so the app itself may run over 0x39C000.
    let rows = [
        row(1, 2, 0x9000, 0x5000, "nvs"),
        row(1, 0, 0xE000, 0x2000, "otadata"),
        row(0, 0x10, 0x10000, 0x3F0000, "app0"),
    ];
    let img = merged(&rows, 3, 0x10000, 0x3A0000);
    let v = judge("xiaos3", &img);
    assert!(v.has(Code::OverwritesData), "{:?}", v.refusals);
    assert!(v.plan.is_some());
}

#[test]
fn esp_flash_size_and_chip_id_are_checked() {
    let v = judge("xiaos3", &merged(&stock_rows(), 4, 0x10000, 0x1000));
    assert_eq!(refusals(&v), ["E_ESP_FLASH_SIZE"]);
    assert!(judge("rak3112", &merged(&stock_rows(), 4, 0x10000, 0x1000)).is_allowed(ALL));
    let v = judge("rak3112", &merged(&stock_rows(), 8, 0x10000, 0x1000));
    assert_eq!(refusals(&v), ["E_ESP_FLASH_SIZE"]);
    let mut img = merged(&stock_rows(), 3, 0x10000, 0x1000);
    img[12] = 2; // ESP32-S2
    assert_eq!(refusals(&judge("xiaos3", &img)), ["E_ESP_CHIP_ID"]);
    let v = judge("xiaos3", &esp_header(0, 3, true, 0x1000));
    assert_eq!(refusals(&v), ["E_ESP_CHIP_ID"]);
}

#[test]
fn merged_tables_are_checked() {
    let mut past = stock_rows();
    past[5] = row(1, 3, 0x7F0000, 0x20000, "coredump");
    let mut no_app = stock_rows();
    no_app.remove(2);
    no_app.remove(2);
    let mut overlap = stock_rows();
    overlap[3] = row(0, 0x11, 0x330000, 0x330000, "app1");
    for (what, rows) in [
        ("past the flash", past),
        ("no app", no_app),
        ("overlap", overlap),
    ] {
        let v = judge("xiaos3", &merged(&rows, 3, 0x10000, 0x1000));
        assert_eq!(refusals(&v), ["E_ESP_TABLE"], "{what}");
    }
    // The slot holds no app header.
    let mut img = merged(&stock_rows(), 3, 0x10000, 0x1000);
    img[0x10000] = 0;
    assert_eq!(refusals(&judge("xiaos3", &img)), ["E_ESP_TABLE"]);
    // The image ends before the slot.
    let img = merged(&stock_rows(), 3, 0x10000, 0x1000);
    assert_eq!(refusals(&judge("xiaos3", &img[..0x10010])), ["E_ESP_TABLE"]);
    // An app header for another chip in the slot.
    let mut img = merged(&stock_rows(), 3, 0x10000, 0x1000);
    img[0x10000 + 12] = 5;
    assert_eq!(refusals(&judge("xiaos3", &img)), ["E_ESP_TABLE"]);
}

#[test]
fn a_merged_image_larger_than_the_flash_is_refused() {
    let img = merged(&stock_rows(), 3, 0x10000, 0x80_0000);
    assert_eq!(refusals(&judge("xiaos3", &img)), ["E_TOO_BIG"]);
}

#[test]
fn esp_images_without_an_app_descriptor_or_table_are_refused() {
    let v = judge("xiaos3", &esp_header(9, 3, false, 0x9000));
    assert_eq!(refusals(&v), ["E_ESP_APP_HEADER"]);
    let v = judge("xiaos3", &[0xE9, 3, 2, 0x3F, 0, 0]);
    assert_eq!(refusals(&v), ["E_ESP_APP_HEADER"]);
    let v = judge("xiaos3", &[0xE9]);
    assert_eq!(refusals(&v), ["E_ESP_APP_HEADER"]);
}

#[test]
fn esp_images_are_for_the_esp32s3_only() {
    for name in NRF52.iter().chain(&NRF54) {
        let v = judge(name, &merged(&stock_rows(), 3, 0x10000, 0x1000));
        assert_eq!(refusals(&v), ["E_WRONG_CHIP"], "{name}");
        assert_eq!(v.format, Some(Format::EspMerged));
        let v = judge(name, &esp_header(9, 3, true, 0x1000));
        assert_eq!(refusals(&v), ["E_WRONG_CHIP"], "{name}");
    }
}

#[test]
fn hex_elf_and_raw_are_the_wrong_chip_on_the_esp32s3() {
    let xtensa = elf32(94, &[(0x4200_0000, 0x100)]);
    for name in ESP {
        for img in [
            ihex_range(0, 0x100),
            elf32_arm(&[(0, 0x100)]),
            xtensa.clone(),
            vector_table(0x2004_0000, 0x1001, 0x2000),
        ] {
            assert_eq!(refusals(&judge(name, &img)), ["E_WRONG_CHIP"], "{name}");
        }
    }
}

#[test]
fn an_app_needs_the_node_table() {
    let img = esp_header(9, 3, true, 0x11F820);
    let v = judge("rak3112", &img);
    assert_eq!(v.format, Some(Format::EspApp));
    assert!(v.needs_node_table);
    assert_eq!((refusals(&v), v.plan.as_ref()), (vec![], None));
    assert!(!v.is_allowed(ALL));
}

#[test]
fn an_app_goes_to_ota_0_of_a_stock_table_and_blanks_otadata() {
    let img = esp_header(9, 3, true, 0x11F820);
    let t = table(&stock_rows());
    let v = check(
        b("rak3112"),
        &img,
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert!(!v.needs_node_table);
    assert_eq!(refusals(&v), Vec::<&str>::new());
    assert!(v.has(Code::BoardNotInImage));
    assert_eq!(v.confirm, [Confirm::BoardUnverified]);
    let plan = v.plan.expect("accepted");
    assert_eq!(
        plan.steps,
        [
            Step::WriteBytes {
                addr: 0x10000,
                from: 0,
                len: 0x11F820
            },
            Step::EraseOtadata {
                addr: 0xE000,
                len: 0x2000
            },
        ]
    );
    assert_eq!(
        plan.touches,
        [Region::new(0x10000, 0x11F820), Region::new(0xE000, 0x2000)]
    );
    // The XIAO's stock table covers the data with app1.
    let v = check(
        b("xiaos3"),
        &img,
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert!(v.has(Code::DataUnderPartition) && v.plan.is_some());
}

#[test]
fn an_app_prefers_factory_and_skips_a_missing_otadata() {
    let img = esp_header(9, 3, true, 0x1000);
    let t = table(&[
        row(1, 2, 0x9000, 0x6000, "nvs"),
        row(0, 0x00, 0x10000, 0x100000, "factory"),
        row(0, 0x10, 0x110000, 0x100000, "ota_0"),
    ]);
    let v = check(
        b("xiaos3"),
        &img,
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert_eq!(
        v.plan.expect("accepted").steps,
        [Step::WriteBytes {
            addr: 0x10000,
            from: 0,
            len: 0x1000
        }]
    );
}

#[test]
fn an_app_over_embermesh_or_a_bad_table_is_refused() {
    let img = esp_header(9, 3, true, 0x1000);
    let ours = table(&embermesh_xiao_rows());
    let mut no_slot = stock_rows();
    no_slot.remove(2);
    let mut far_otadata = stock_rows();
    far_otadata[1] = row(1, 0, 0x680000, 0x2000, "otadata");
    far_otadata[4] = row(1, 0x82, 0x690000, 0x160000, "spiffs");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("ours", ours),
        ("erased", vec![0xFF; 0x1000]),
        ("empty", vec![]),
        ("no slot", table(&no_slot)),
        ("otadata outside", table(&far_otadata)),
    ];
    for (what, t) in &cases {
        let v = check(b("xiaos3"), &img, &NodeFacts { esp_table: Some(t) });
        assert_eq!(refusals(&v), ["E_ESP_NODE_TABLE"], "{what}");
        assert!(v.refusals[0].detail.contains("-merged.bin"), "{what}");
        assert!(v.plan.is_none());
    }
    // The RAK3112's own table is ours on the RAK3112 only.
    let rak = table(&[
        row(1, 0, 0xD000, 0x2000, "otadata"),
        row(0, 0x10, 0x10000, 0x7C6000, "ota_0"),
        row(0, 0x11, 0x7E0000, 0x7BC000, "ota_1"),
        row(1, 6, 0xF9C000, 0x4000, "bonds"),
        row(1, 0x83, 0xFA0000, 0x60000, "lfs"),
    ]);
    let v = check(
        b("rak3112"),
        &img,
        &NodeFacts {
            esp_table: Some(&rak),
        },
    );
    assert_eq!(refusals(&v), ["E_ESP_NODE_TABLE"]);
}

#[test]
fn an_app_larger_than_its_slot_is_refused() {
    let t = table(&stock_rows());
    let n = NodeFacts {
        esp_table: Some(&t),
    };
    let fits = esp_header(9, 3, true, 0x330000);
    assert!(check(b("xiaos3"), &fits, &n).is_allowed(ALL));
    let big = esp_header(9, 3, true, 0x330001);
    assert_eq!(
        refusals(&check(b("xiaos3"), &big, &n)),
        ["E_ESP_APP_SLOT_SIZE"]
    );
}

#[test]
fn an_app_slot_over_the_data_windows_warns() {
    let img = esp_header(9, 3, true, 0x30000);
    let t = table(&[
        row(1, 0, 0xE000, 0x2000, "otadata"),
        row(0, 0x00, 0x380000, 0x80000, "factory"),
    ]);
    let v = check(
        b("xiaos3"),
        &img,
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert!(v.has(Code::OverwritesData) && v.has(Code::DataUnderPartition));
    assert!(v.plan.is_some());
}

// ---------------------------------------------------------------------------------------------
// nRF54L15

/// Like ZephCore's `zephyr.hex`: segment base records (type 02), data up to 0x5xxxx, a start
/// segment record (type 03), CRLF line ends.
fn zephcore_like_hex() -> Vec<u8> {
    let mut recs = Vec::new();
    for seg in 0u16..6 {
        recs.push((2u8, 0u16, (seg * 0x1000).to_be_bytes().to_vec()));
        let end: u32 = if seg == 5 { 0x07E8 } else { 0x1_0000 };
        let mut off = 0u32;
        while off < end {
            let n = (end - off).min(16);
            recs.push((0, off as u16, vec![0x11; n as usize]));
            off += n;
        }
    }
    recs.push((3, 0, vec![0, 0, 0x30, 0]));
    ihex(&recs)
}

#[test]
fn zephcore_like_hex_is_accepted_on_both_nrf54_boards() {
    let img = zephcore_like_hex();
    for name in NRF54 {
        let v = judge(name, &img);
        assert_eq!(v.format, Some(Format::IntelHex));
        assert_eq!(refusals(&v), Vec::<&str>::new(), "{name}");
        assert!(v.has(Code::BoardNotInImage));
        let span = Region::new(0, 0x507E8);
        let plan = v.plan.expect("accepted");
        assert_eq!(plan.steps, program(Format::IntelHex, &[span]));
        assert_eq!(plan.touches, [span]);
    }
}

#[test]
fn hex_outside_the_app_area_is_refused() {
    assert!(judge("xiao54", &ihex_range(0x149F00, 0x14A000)).is_allowed(ALL));
    for (lo, hi) in [
        (0x14A000, 0x14A010),
        (0x149FF0, 0x14A001),
        (0x00FF_D000, 0x00FF_D010),
    ] {
        let v = judge("xiao54lr", &ihex_range(lo, hi));
        assert_eq!(refusals(&v), ["E_NRF54_RANGE"], "{lo:#x}");
    }
    // In the app area plus one record in UICR.
    let mut recs = vec![(0u8, 0u16, vec![1u8; 16])];
    recs.push((4, 0, vec![0x00, 0xFF]));
    recs.push((0, 0xD000, vec![0; 4]));
    assert_eq!(refusals(&judge("xiao54", &ihex(&recs))), ["E_NRF54_RANGE"]);
}

#[test]
fn malformed_hex_is_refused() {
    let good = String::from_utf8(ihex_range(0, 0x40)).unwrap();
    let cases: Vec<(&str, String)> = vec![
        ("checksum", good.replacen("5A5A", "5A5B", 1)),
        ("no eof", good.replace(":00000001FF\r\n", "")),
        ("type 6", format!("{}{good}", ihex_record(6, 0, &[]))),
        ("bad digit", good.replacen("5A", "5Z", 1)),
        ("not a record", format!("{good}junk\r\n")),
        (
            "eof with data",
            good.replace(":00000001FF", ":0100000100FE"),
        ),
        ("overlap", {
            let mut s = good.clone();
            s.insert_str(0, &ihex_record(0, 0x10, &[1, 2]));
            s
        }),
        ("short base", format!("{}{good}", ihex_record(4, 0, &[1]))),
        ("only eof", ":00000001FF\r\n".into()),
    ];
    for (what, s) in cases {
        assert_eq!(
            refusals(&judge("xiao54", s.as_bytes())),
            ["E_HEX_MALFORMED"],
            "{what}"
        );
    }
}

#[test]
fn hex_past_4_gib_is_refused_without_overflow() {
    let recs = vec![(4u8, 0u16, vec![0xFF, 0xFF]), (0, 0xFFF8, vec![0; 16])];
    assert_eq!(
        refusals(&judge("xiao54", &ihex(&recs))),
        ["E_HEX_MALFORMED"]
    );
}

#[test]
fn elf_segments_are_checked() {
    let img = elf32_arm(&[(0, 0x1000), (0x1000, 0x200), (0x10000, 0x100)]);
    let v = judge("xiao54", &img);
    assert_eq!(v.format, Some(Format::Elf));
    assert_eq!(
        v.plan.expect("accepted").touches,
        [Region::new(0, 0x1200), Region::new(0x10000, 0x100)]
    );
    let v = judge("xiao54", &elf32_arm(&[(0x149000, 0x2000)]));
    assert_eq!(refusals(&v), ["E_NRF54_RANGE"]);
    let v = judge("xiao54", &elf32(94, &[(0, 0x100)]));
    assert_eq!(refusals(&v), ["E_WRONG_CHIP"]);
    // Segments with no file data (.bss) are skipped.
    let mut img = elf32_arm(&[(0, 0x100), (0x2000_0000, 0)]);
    assert!(judge("xiao54", &img).is_allowed(ALL));
    // 64-bit.
    img[4] = 2;
    assert_eq!(refusals(&judge("xiao54", &img)), ["E_ELF_MALFORMED"]);
}

#[test]
fn malformed_elf_is_refused() {
    let good = elf32_arm(&[(0, 0x100)]);
    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        ("header only", good[..40].to_vec()),
        ("data cut off", good[..good.len() - 1].to_vec()),
        ("no segments", elf32_arm(&[])),
        ("overlap", elf32_arm(&[(0, 0x100), (0x80, 0x100)])),
    ];
    let mut m = good.clone();
    m[5] = 2;
    cases.push(("big endian", m));
    let mut m = good.clone();
    m[42] = 56;
    cases.push(("phentsize", m));
    let mut m = good.clone();
    put32(&mut m, 28, 0xFFFF_FFF0);
    cases.push(("phoff", m));
    let mut m = good.clone();
    m[44..46].copy_from_slice(&0xFFFFu16.to_le_bytes());
    cases.push(("xnum", m));
    let mut m = elf32_arm(&[(0xFFFF_FF80, 0x100)]);
    put32(&mut m, 52 + 12, 0xFFFF_FF80);
    cases.push(("past 4 GiB", m));
    for (what, img) in cases {
        assert_eq!(
            refusals(&judge("xiao54", &img)),
            ["E_ELF_MALFORMED"],
            "{what}"
        );
    }
}

#[test]
fn raw_binaries_need_a_vector_table_and_fit_below_the_bond_store() {
    let img = vector_table(0x2004_0000, 0x0000_0201, 0x4000);
    let v = judge("xiao54", &img);
    assert_eq!(v.format, Some(Format::RawBin));
    let plan = v.plan.expect("accepted");
    assert_eq!(
        plan.steps,
        program(Format::RawBin, &[Region::new(0, 0x4000)])
    );
    let v = judge("xiao54", &vector_table(0x2004_0000, 0x201, 0x14A001));
    assert_eq!(refusals(&v), ["E_NRF54_RANGE"]);
    let v = judge("xiao54", &vector_table(0x2004_0000, 0x201, 0x14A000));
    assert!(v.is_allowed(ALL));
    // No vector table: not a raw binary.
    let v = judge("xiao54", &vector_table(0x1000_0000, 0x201, 0x100));
    assert_eq!(refusals(&v), ["E_FORMAT_UNKNOWN"]);
}

#[test]
fn nothing_for_the_nrf54_reaches_its_data() {
    for name in NRF54 {
        let v = judge(name, &ihex_range(0, 0x14A000));
        assert!(v.is_allowed(ALL) && !v.has(Code::OverwritesData), "{name}");
    }
}

// ---------------------------------------------------------------------------------------------
// Fixes from the security review

/// Board, image, node table, the confirmations it needs.
type Case<'a> = (&'a str, Vec<u8>, Option<&'a [u8]>, &'a [Confirm]);

#[test]
fn every_image_without_a_board_name_needs_the_board_confirmed() {
    let t = table(&stock_rows());
    let cases: Vec<Case<'_>> = vec![
        (
            "xiao",
            uf2_range(0x27000, 0x28000, NRF52_FAMILY),
            None,
            &[Confirm::BoardUnverified],
        ),
        (
            "xiao54",
            ihex_range(0, 0x100),
            None,
            &[Confirm::BoardUnverified],
        ),
        (
            "xiao54lr",
            elf32_arm(&[(0, 0x100)]),
            None,
            &[Confirm::BoardUnverified],
        ),
        (
            "xiao54",
            vector_table(0x2004_0000, 0x201, 0x400),
            None,
            &[Confirm::BoardUnverified],
        ),
        (
            "xiaos3",
            esp_header(9, 3, true, 0x1000),
            Some(&t),
            &[Confirm::BoardUnverified],
        ),
        (
            "rak3112",
            merged(&stock_rows(), 3, 0x10000, 0x1000),
            None,
            &[Confirm::ReplaceBootloader, Confirm::BoardUnverified],
        ),
    ];
    for (name, img, esp_table, want) in cases {
        let v = check(b(name), &img, &NodeFacts { esp_table });
        assert!(v.has(Code::BoardNotInImage), "{name}");
        assert_eq!(v.confirm, want, "{name}");
        assert!(v.plan.is_some(), "{name}");
        assert!(!v.is_allowed(&[]), "{name}");
        assert!(v.is_allowed(want), "{name}");
        if want.len() > 1 {
            assert!(!v.is_allowed(&want[..1]), "{name}");
            assert!(!v.is_allowed(&want[1..]), "{name}");
        }
    }
}

#[test]
fn is_allowed_needs_a_plan_whatever_is_given() {
    let v = judge("rak", &uf2_range(0x27000, 0x28000, NRF52_FAMILY));
    assert!(v.confirm.contains(&Confirm::BoardUnverified));
    assert!(!v.is_allowed(ALL), "refused");
    let v = judge("rak3112", &esp_header(9, 3, true, 0x1000));
    assert!(v.needs_node_table && !v.is_allowed(ALL), "pending");
}

/// `n` small data rows from 0x400000 up, after one app row: `n + 1` entries in all.
fn many_rows(n: u32) -> Vec<[u8; 32]> {
    let mut rows = vec![row(0, 0x10, 0x10000, 0x100000, "ota_0")];
    rows.extend((0..n).map(|i| row(1, 0x81, 0x400000 + i * 0x1000, 0x1000, "d")));
    rows
}

#[test]
fn tables_the_bootloader_reads_differently_are_refused() {
    let mut two_ota0 = stock_rows();
    two_ota0[3] = row(0, 0x10, 0x340000, 0x330000, "app1");
    let mut two_factory = stock_rows();
    two_factory[2] = row(0, 0x00, 0x10000, 0x330000, "f1");
    two_factory[3] = row(0, 0x00, 0x340000, 0x330000, "f2");
    let mut two_otadata = stock_rows();
    two_otadata[0] = row(1, 0, 0x9000, 0x2000, "otadata2");
    let cases = [
        ("two ota_0", two_ota0),
        ("two factory", two_factory),
        ("two otadata", two_otadata),
        ("97 entries", many_rows(96)),
    ];
    let app = esp_header(9, 3, true, 0x1000);
    for (what, rows) in &cases {
        let v = judge("xiaos3", &merged(rows, 3, 0x10000, 0x1000));
        assert_eq!(refusals(&v), ["E_ESP_TABLE"], "{what}");
        let t = table(rows);
        let v = check(
            b("xiaos3"),
            &app,
            &NodeFacts {
                esp_table: Some(&t),
            },
        );
        assert_eq!(refusals(&v), ["E_ESP_NODE_TABLE"], "{what}");
    }
    // 96 entries, the most the bootloader reads, are fine.
    let v = judge("xiaos3", &merged(&many_rows(95), 3, 0x10000, 0x1000));
    assert!(v.is_allowed(ALL), "{:?}", v.refusals);
}

#[test]
fn hex_records_may_not_run_past_their_segment() {
    let seg = vec![(2u8, 0u16, vec![0x10, 0x00]), (0, 0xFFF8, vec![0; 16])];
    assert_eq!(refusals(&judge("xiao54", &ihex(&seg))), ["E_HEX_MALFORMED"]);
    // Ending exactly at the segment end is fine.
    let seg = vec![(2u8, 0u16, vec![0x10, 0x00]), (0, 0xFFF0, vec![0; 16])];
    assert!(judge("xiao54", &ihex(&seg)).is_allowed(ALL));
    // Under linear addressing the record continues into the next 64 KiB.
    let lin = vec![(4u8, 0u16, vec![0x00, 0x01]), (0, 0xFFF8, vec![0; 16])];
    let v = judge("xiao54", &ihex(&lin));
    assert_eq!(v.plan.unwrap().touches, [Region::new(0x1FFF8, 16)]);
    // A linear base record ends segment addressing.
    let back = vec![
        (2u8, 0u16, vec![0x10, 0x00]),
        (4, 0, vec![0x00, 0x00]),
        (0, 0xFFF8, vec![0; 16]),
    ];
    assert!(judge("xiao54", &ihex(&back)).is_allowed(ALL));
}

#[test]
fn a_raw_reset_vector_must_point_past_the_vectors_into_the_image() {
    for (reset, len) in [(0x21, 0x400), (0x401, 0x400), (0x1001, 0x400)] {
        let v = judge("xiao54", &vector_table(0x2004_0000, reset, len));
        assert_eq!(refusals(&v), ["E_FORMAT_UNKNOWN"], "{reset:#x}");
    }
    assert!(judge("xiao54", &vector_table(0x2004_0000, 0x41, 0x400)).is_allowed(ALL));
    assert!(judge("xiao54", &vector_table(0x2004_0000, 0x3FF, 0x400)).is_allowed(ALL));
}

#[test]
fn a_merged_otadata_row_outside_its_area_is_refused() {
    // The image always covers 0x9000..0x10000 (it reaches the app at 0x10000 or later), so an
    // otadata row it does not write can only lie outside the area xtask may erase.
    let mut rows = stock_rows();
    rows[1] = row(1, 0, 0x7F0000, 0x2000, "otadata");
    rows[5] = row(1, 3, 0x7F2000, 0xE000, "coredump");
    let v = judge("xiaos3", &merged(&rows, 3, 0x10000, 0x1000));
    assert_eq!(refusals(&v), ["E_ESP_TABLE"]);
    assert!(v.refusals[0].detail.contains("otadata"));
    // The stock otadata row is inside the image: written with it, no erase step.
    let v = judge("xiaos3", &merged(&stock_rows(), 3, 0x10000, 0x1000));
    let steps = v.plan.unwrap().steps;
    assert!(
        steps
            .iter()
            .all(|s| !matches!(s, Step::EraseOtadata { .. }))
    );
}

#[test]
fn image_length_is_capped_at_48_mib() {
    assert_eq!(em_flashrules::MAX_IMAGE_LEN, 48 * 1024 * 1024);
    let mut img = vec![0u8; em_flashrules::MAX_IMAGE_LEN];
    for name in ["xiao", "xiao54", "xiaos3"] {
        assert_eq!(refusals(&judge(name, &img)), ["E_FORMAT_UNKNOWN"], "{name}");
    }
    img.push(0);
    for name in ["xiao", "xiao54", "xiaos3"] {
        assert_eq!(refusals(&judge(name, &img)), ["E_TOO_BIG"], "{name}");
    }
}

#[test]
fn hex_span_count_is_capped() {
    // One byte every other address: no two records join.
    let sparse = |n: u32| {
        let mut recs = Vec::new();
        for i in 0..n {
            let a = i * 2;
            if a & 0xFFFF == 0 {
                recs.push((4u8, 0u16, ((a >> 16) as u16).to_be_bytes().to_vec()));
            }
            recs.push((0, a as u16, vec![0xA5]));
        }
        ihex(&recs)
    };
    let max = em_flashrules::MAX_SPANS as u32;
    let v = judge("xiao54", &sparse(max));
    assert!(v.is_allowed(ALL), "{:?}", v.refusals);
    assert_eq!(v.plan.unwrap().touches.len(), em_flashrules::MAX_SPANS);
    assert_eq!(
        refusals(&judge("xiao54", &sparse(max + 1))),
        ["E_HEX_MALFORMED"]
    );
}
