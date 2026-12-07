//! `esp_table_kind` and `esp_release_layout`: EmberMesh's own ESP32-S3 tables and releases, and
//! everything that is not.

mod common;

use common::*;
use em_flashrules::{
    BOARDS, Code, EspReleaseLayout, Region, TableKind, esp_release_layout, esp_table_kind,
};

const APP_LEN: usize = 0x2340;

fn rak_rows() -> Vec<[u8; 32]> {
    vec![
        row(1, 2, 0x9000, 0x4000, "nvs"),
        row(1, 0, 0xD000, 0x2000, "otadata"),
        row(1, 1, 0xF000, 0x1000, "phy_init"),
        row(0, 0x10, 0x10000, 0x7C6000, "ota_0"),
        row(0, 0x11, 0x7E0000, 0x7BC000, "ota_1"),
        row(1, 0x06, 0xF9C000, 0x4000, "bonds"),
        row(1, 0x83, 0xFA0000, 0x60000, "lfs"),
    ]
}

fn xiao_merged() -> Vec<u8> {
    merged(&embermesh_xiao_rows(), 3, 0x10000, APP_LEN)
}

fn padded(mut img: Vec<u8>, to: usize, fill: u8) -> Vec<u8> {
    img.resize(to, fill);
    img
}

fn want_xiao() -> EspReleaseLayout {
    EspReleaseLayout {
        boot: Region::new(0, 0x9000),
        app_slot: Region::new(0x10000, 0x1C6000),
        app_in_merged: Region::new(0x10000, APP_LEN as u32),
        otadata: Region::new(0xD000, 0x2000),
    }
}

#[test]
fn tables_are_ours_foreign_or_blank() {
    let xiao = b("xiaos3");
    let rak = b("rak3112");
    assert_eq!(
        esp_table_kind(xiao, &table(&embermesh_xiao_rows())),
        TableKind::Ours
    );
    assert_eq!(esp_table_kind(rak, &table(&rak_rows())), TableKind::Ours);
    // Each board's own table is foreign to the other board.
    assert!(matches!(
        esp_table_kind(rak, &table(&embermesh_xiao_rows())),
        TableKind::Foreign(_)
    ));
    assert!(matches!(
        esp_table_kind(xiao, &table(&rak_rows())),
        TableKind::Foreign(_)
    ));
    assert!(matches!(
        esp_table_kind(xiao, &table(&stock_rows())),
        TableKind::Foreign(_)
    ));
    assert_eq!(esp_table_kind(xiao, &[0xFF; 0x1000]), TableKind::Blank);
    assert_eq!(esp_table_kind(xiao, &[0xFF; 0x20]), TableKind::Blank);
    // Bytes past 0x1000 are not looked at.
    let mut long = table(&embermesh_xiao_rows());
    long.extend_from_slice(&[0u8; 100]);
    assert_eq!(esp_table_kind(xiao, &long), TableKind::Ours);
}

#[test]
fn odd_tables_are_foreign() {
    let xiao = b("xiaos3");
    let foreign = |t: &[u8]| matches!(esp_table_kind(xiao, t), TableKind::Foreign(_));
    assert!(foreign(&[]));
    assert!(foreign(&[0u8; 0x1000]));
    assert!(foreign(&[0xAA]));
    assert!(foreign(&[0xAA, 0x50]));
    let mut t = table(&embermesh_xiao_rows());
    t[0] = 0x00;
    assert!(foreign(&t), "no first entry");
    // The right labels in the wrong windows.
    let mut rows = embermesh_xiao_rows();
    rows[5] = row(1, 0x06, 0x380000, 0x4000, "bonds");
    assert!(foreign(&table(&rows)));
    // The right windows without the labels.
    let mut rows = embermesh_xiao_rows();
    rows[6] = row(1, 0x83, 0x3A0000, 0x60000, "other");
    assert!(foreign(&table(&rows)));
    // Wrong subtype.
    let mut rows = embermesh_xiao_rows();
    rows[5] = row(1, 0x02, 0x39C000, 0x4000, "bonds");
    assert!(foreign(&table(&rows)));
    // Overlapping rows.
    let mut rows = embermesh_xiao_rows();
    rows.push(row(1, 2, 0x39C000, 0x1000, "x"));
    assert!(foreign(&table(&rows)));
    // The words say why.
    let TableKind::Foreign(why) = esp_table_kind(xiao, &table(&rak_rows())) else {
        panic!("foreign");
    };
    assert!(!why.is_empty());
}

#[test]
fn a_nrf_board_has_no_esp_table() {
    for b in BOARDS
        .iter()
        .filter(|b| b.chip != em_flashrules::Chip::Esp32s3)
    {
        assert!(matches!(
            esp_table_kind(b, &table(&embermesh_xiao_rows())),
            TableKind::Foreign(_)
        ));
        assert_eq!(esp_release_layout(b, &xiao_merged()), Err(Code::WrongChip));
    }
}

#[test]
fn a_release_has_its_layout_padded_or_not() {
    let xiao = b("xiaos3");
    let plain = xiao_merged();
    assert_eq!(esp_release_layout(xiao, &plain), Ok(want_xiao()));
    for (to, fill) in [
        (plain.len() + 1, 0xFF),
        (0x80_0000, 0xFF),
        (0x80_0000, 0x00),
        (0x40_0000, 0xFF),
    ] {
        assert_eq!(
            esp_release_layout(xiao, &padded(plain.clone(), to, fill)),
            Ok(want_xiao()),
            "{to:#x} {fill:#x}"
        );
    }
}

#[test]
fn a_secure_boot_signed_app_is_refused_not_truncated() {
    let xiao = b("xiaos3");
    let plain = xiao_merged();
    let end = 0x10000 + APP_LEN;
    // The v2 block at the 4 KiB boundary after the image, and right at its end.
    for at in [end.next_multiple_of(0x1000), end] {
        let mut img = padded(plain.clone(), 0x10000 + 0x4000, 0xFF);
        img[at..at + 4].copy_from_slice(&[0xE7, 2, 0, 0]);
        assert_eq!(
            esp_release_layout(xiao, &img),
            Err(Code::EspSecureBoot),
            "{at:#x}"
        );
        assert_eq!(Code::EspSecureBoot.as_str(), "E_ESP_SECURE_BOOT");
    }
    // Other bytes after the image are padding, not a signature.
    for junk in [
        [0xE7, 1, 0, 0],
        [0xE7, 2, 1, 0],
        [0xE6, 2, 0, 0],
        [0, 0, 0, 0],
    ] {
        let mut img = padded(plain.clone(), 0x10000 + 0x4000, 0xFF);
        img[end.next_multiple_of(0x1000)..][..4].copy_from_slice(&junk);
        assert_eq!(esp_release_layout(xiao, &img), Ok(want_xiao()), "{junk:?}");
    }
}

#[test]
fn the_rak3112_release_has_its_layout() {
    let img = merged(&rak_rows(), 4, 0x10000, APP_LEN);
    let want = EspReleaseLayout {
        app_slot: Region::new(0x10000, 0x7C6000),
        ..want_xiao()
    };
    assert_eq!(esp_release_layout(b("rak3112"), &img), Ok(want));
    assert_eq!(
        esp_release_layout(b("rak3112"), &padded(img.clone(), 0x100_0000, 0xFF)),
        Ok(want)
    );
    // A XIAO release is not a RAK3112 release, and the reverse.
    assert_eq!(
        esp_release_layout(b("rak3112"), &xiao_merged()),
        Err(Code::EspTable)
    );
    assert_eq!(esp_release_layout(b("xiaos3"), &img), Err(Code::EspTable));
}

#[test]
fn a_release_image_built_by_the_tooling_has_its_layout() {
    // `fw-esp/out` exists only after `cargo xtask build`; without it the synthetic tests above
    // stand in.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp/out");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for f in rd.flatten() {
        let name = f.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix("-merged.bin") else {
            continue;
        };
        let board = if stem.starts_with("Xiao_S3") {
            b("xiaos3")
        } else if stem.to_ascii_lowercase().contains("rak3112") {
            b("rak3112")
        } else {
            continue;
        };
        let img = std::fs::read(f.path()).expect("readable");
        let l = esp_release_layout(board, &img).unwrap_or_else(|c| panic!("{name}: {c}"));
        assert_eq!(l.boot, Region::new(0, 0x9000));
        assert_eq!(l.app_slot.addr, 0x10000);
        assert_eq!(l.app_in_merged.addr, 0x10000);
        assert!(l.app_in_merged.end() <= img.len() as u64, "{name}");
        assert!(l.app_slot.contains(&l.app_in_merged), "{name}");
        let pad = padded(img.clone(), board.flash_size as usize, 0xFF);
        assert_eq!(esp_release_layout(board, &pad), Ok(l), "{name} padded");
    }
}

#[test]
fn foreign_and_blank_tables_are_refused() {
    let xiao = b("xiaos3");
    let stock = merged(&stock_rows(), 3, 0x10000, APP_LEN);
    assert_eq!(esp_release_layout(xiao, &stock), Err(Code::EspTable));
    let mut blank = xiao_merged();
    blank[0x8000..0x9000].fill(0xFF);
    assert_eq!(esp_release_layout(xiao, &blank), Err(Code::EspTable));
    // Ours, but with no ota_0 or no otadata row.
    let mut rows = embermesh_xiao_rows();
    let no_ota0: Vec<_> = rows.iter().copied().filter(|r| r[3] != 0x10).collect();
    assert_eq!(
        esp_release_layout(xiao, &merged(&no_ota0, 3, 0x10000, APP_LEN)),
        Err(Code::EspTable)
    );
    let no_otadata: Vec<_> = rows
        .iter()
        .copied()
        .filter(|r| &r[12..19] != b"otadata")
        .collect();
    assert_eq!(
        esp_release_layout(xiao, &merged(&no_otadata, 3, 0x10000, APP_LEN)),
        Err(Code::EspTable)
    );
    // An otadata row outside the area below the slots.
    rows[1] = row(1, 0, 0x300000, 0x2000, "otadata");
    assert_eq!(
        esp_release_layout(xiao, &merged(&rows, 3, 0x10000, APP_LEN)),
        Err(Code::EspTable)
    );
}

#[test]
fn damaged_releases_are_refused_with_their_code() {
    let xiao = b("xiaos3");
    let ok = xiao_merged();
    let err = |img: &[u8]| esp_release_layout(xiao, img).unwrap_err();
    assert_eq!(err(&[]), Code::Empty);
    assert_eq!(err(&vec![0u8; 0x80_0001]), Code::TooBig);
    assert_eq!(err(&[0xE9]), Code::EspAppHeader);
    assert_eq!(err(&[0u8; 0x9000]), Code::EspAppHeader);
    let mut m = ok.clone();
    m[12] = 5;
    assert_eq!(err(&m), Code::EspChipId);
    // The bootloader's checksum.
    let mut m = ok.clone();
    m[0x40] ^= 1;
    assert_eq!(err(&m), Code::EspImageCorrupt);
    // The app's checksum, and a cut-off app.
    let mut m = ok.clone();
    m[0x10000 + 0x40] ^= 1;
    assert_eq!(err(&m), Code::EspImageCorrupt);
    assert_eq!(err(&ok[..0x10000 + APP_LEN - 0x20]), Code::EspImageCorrupt);
    // No app at ota_0.
    assert_eq!(err(&ok[..0x10000]), Code::EspAppHeader);
    assert_eq!(err(&ok[..0x9000]), Code::EspAppHeader);
    let mut m = ok.clone();
    m[0x10000] = 0;
    assert_eq!(err(&m), Code::EspAppHeader);
    // The table cut off.
    assert_eq!(err(&ok[..0x8800]), Code::EspTable);
    // An app bigger than its partition.
    let mut rows = embermesh_xiao_rows();
    rows[3] = row(0, 0x10, 0x10000, 0x1000, "ota_0");
    assert_eq!(
        esp_release_layout(xiao, &merged(&rows, 3, 0x10000, APP_LEN)),
        Err(Code::EspImageCorrupt)
    );
}

#[test]
fn every_truncation_is_refused_without_panic() {
    let xiao = b("xiaos3");
    let ok = xiao_merged();
    for n in (0..ok.len())
        .step_by(7)
        .chain([ok.len() - 1, 0x8fff, 0x9000, 0x10000])
    {
        assert!(esp_release_layout(xiao, &ok[..n]).is_err(), "{n}");
        let _ = esp_table_kind(xiao, &ok[..n.min(0x1000)]);
    }
    assert!(esp_release_layout(xiao, &ok).is_ok());
}

#[test]
fn hostile_mutations_never_panic_and_stay_inside_the_flash() {
    let ok = xiao_merged();
    let mut rng = Rng(0x5EED_0FF1_A5A5);
    for _ in 0..4000 {
        let mut m = ok.clone();
        for _ in 0..1 + rng.below(6) {
            // Aim at the headers, the table and the segment words, where the parsers look.
            let at = match rng.below(3) {
                0 => rng.below(0x40),
                1 => 0x8000 + rng.below(0x100),
                _ => 0x10000 + rng.below(0x40),
            };
            match rng.below(3) {
                0 => m[at] = rng.next() as u8,
                1 => m[at] ^= 1 << rng.below(8),
                _ => {
                    let at = at & !3;
                    put32(&mut m, at, rng.next() as u32);
                }
            }
        }
        for board in BOARDS {
            if let Ok(l) = esp_release_layout(board, &m) {
                let flash = Region::new(0, board.flash_size);
                assert!(flash.contains(&l.app_slot) && l.app_slot.contains(&l.app_in_merged));
                assert!(l.app_in_merged.end() <= m.len() as u64);
                assert!(flash.contains(&l.otadata) && !l.otadata.overlaps(&l.boot));
                assert!(!l.app_slot.overlaps(&l.otadata));
            }
        }
    }
}
