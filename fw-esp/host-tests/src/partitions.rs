//! The partition tables in `fw-esp/partitions/` against the windows the firmware is built with.

use crate::pure::partition::{
    APP_ALIGN, BONDS_LEN, Entry, HELTEC_V3_BONDS, HELTEC_V3_LFS, HELTEC_V3_OTA, LFS_LEN,
    LILYGO_TDECK_BONDS, LILYGO_TDECK_LFS, LILYGO_TDECK_OTA, OtaParts, Part, RAK3112_BONDS,
    RAK3112_LFS, RAK3112_OTA, Row, SECTOR, XIAO_ESP32S3_BONDS, XIAO_ESP32S3_LFS, XIAO_ESP32S3_OTA,
    check_layout, check_ota_layout, find, rows,
};

const XIAO: &str = include_str!("../../partitions/xiao_esp32s3.csv");
const RAK: &str = include_str!("../../partitions/rak3112.csv");
const TDECK: &str = include_str!("../../partitions/lilygo_tdeck.csv");
const HELTEC_V3: &str = include_str!("../../partitions/heltec_v3.csv");

/// The bootloader's partition table sits at 0x8000; the first partition starts after it.
const TABLE_END: u32 = 0x9000;

fn row<'a>(csv: &'a str, label: &str) -> Row<'a> {
    find(csv, label)
        .expect("the table parses")
        .unwrap_or_else(|| panic!("no `{label}` row"))
}

fn check_window(csv: &str, want: Part) {
    let r = row(csv, want.label);
    assert!(
        want.matches(r.offset, r.len),
        "`{}`: table {:#x}+{:#x}, firmware {:#x}+{:#x}",
        want.label,
        r.offset,
        r.len,
        want.offset,
        want.len
    );
}

/// Every row parses, is sector aligned, lies after the table and inside the flash, and no two
/// rows overlap.
fn check_table(csv: &str, flash_size: u32) {
    let all: std::vec::Vec<Row<'_>> = rows(csv).map(|r| r.expect("row parses")).collect();
    assert!(!all.is_empty());
    for r in &all {
        assert_eq!(r.offset % SECTOR, 0, "{r:?}");
        assert!(r.offset >= TABLE_END, "{r:?}");
        let end = r.offset.checked_add(r.len).expect("no overflow");
        assert!(end <= flash_size, "{r:?} passes the end of flash");
    }
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            assert!(
                a.offset + a.len <= b.offset || b.offset + b.len <= a.offset,
                "{a:?} overlaps {b:?}"
            );
        }
    }
}

/// The OTA rows have the firmware's windows and the ESP-IDF types the bootloader and
/// `OtaUpdater` look for; there is no `factory` row, so a blank `otadata` boots `ota_0`.
fn check_ota_rows(csv: &str, o: &OtaParts) {
    for (w, kind, subtype) in [
        (o.otadata, "data", "ota"),
        (o.ota0, "app", "ota_0"),
        (o.ota1, "app", "ota_1"),
    ] {
        check_window(csv, w);
        let r = row(csv, w.label);
        assert_eq!((r.kind, r.subtype), (kind, subtype), "{r:?}");
    }
    for r in rows(csv).map(|r| r.expect("row parses")) {
        assert_ne!(r.subtype, "factory", "{r:?}");
        if r.kind == "app" {
            assert_eq!(r.offset % APP_ALIGN, 0, "{r:?} is not on a 64 KiB page");
        }
    }
    // The bootloader expects the two otadata copies right after the NVS.
    assert_eq!(
        row(csv, "nvs").offset + row(csv, "nvs").len,
        o.otadata.offset
    );
}

#[test]
fn xiao_windows_match_the_table() {
    check_window(XIAO, XIAO_ESP32S3_BONDS);
    check_window(XIAO, XIAO_ESP32S3_LFS);
    check_table(XIAO, 0x80_0000);
    check_ota_rows(XIAO, &XIAO_ESP32S3_OTA);
    let app = row(XIAO, "ota_0");
    assert_eq!(
        (app.kind, app.offset, app.len),
        ("app", 0x1_0000, 0x1C_6000)
    );
    let app = row(XIAO, "ota_1");
    assert_eq!((app.offset, app.len), (0x1E_0000, 0x1B_C000));
    assert_eq!(row(XIAO, "lfs").subtype, "littlefs");
}

#[test]
fn rak3112_windows_match_the_table() {
    check_window(RAK, RAK3112_BONDS);
    check_window(RAK, RAK3112_LFS);
    check_table(RAK, 0x100_0000);
    check_ota_rows(RAK, &RAK3112_OTA);
    let app = row(RAK, "ota_0");
    assert_eq!(
        (app.kind, app.offset, app.len),
        ("app", 0x1_0000, 0x7C_6000)
    );
    let app = row(RAK, "ota_1");
    assert_eq!((app.offset, app.len), (0x7E_0000, 0x7B_C000));
}

#[test]
fn heltec_v3_windows_match_the_table() {
    check_window(HELTEC_V3, HELTEC_V3_BONDS);
    check_window(HELTEC_V3, HELTEC_V3_LFS);
    check_table(HELTEC_V3, 0x80_0000);
    check_ota_rows(HELTEC_V3, &HELTEC_V3_OTA);
    // ZephCore's V3 map (`partitions.overlay`): slot0 at 0x10000 for 0x3C6000, the settings NVS
    // (our bond store) at 0x79C000 for 0x4000, /lfs at 0x7A0000 for 0x60000, up to the end of the
    // 8 MB flash. ota_1 is ours: the first 64 KiB page after ota_0, up to the bond store.
    let app = row(HELTEC_V3, "ota_0");
    assert_eq!(
        (app.kind, app.offset, app.len),
        ("app", 0x1_0000, 0x3C_6000)
    );
    let app = row(HELTEC_V3, "ota_1");
    assert_eq!((app.offset, app.len), (0x3E_0000, 0x3B_C000));
    let bonds = row(HELTEC_V3, "bonds");
    assert_eq!((bonds.offset, bonds.len), (0x79_C000, 0x4000));
    let lfs = row(HELTEC_V3, "lfs");
    assert_eq!(
        (lfs.offset, lfs.len, lfs.subtype),
        (0x7A_0000, 0x6_0000, "littlefs")
    );
    assert_eq!(lfs.offset + lfs.len, 0x80_0000);
}

#[test]
fn the_v3_and_xiao_tables_refuse_each_other() {
    let (v, x) = (entries(HELTEC_V3), entries(XIAO));
    assert_eq!(
        check_layout(HELTEC_V3_BONDS, HELTEC_V3_LFS, 0x80_0000, v.iter().copied()),
        Ok(())
    );
    assert_eq!(
        check_ota_layout(&HELTEC_V3_OTA, 0x80_0000, v.iter().copied()),
        Ok(())
    );
    assert!(check_layout(HELTEC_V3_BONDS, HELTEC_V3_LFS, 0x80_0000, x.iter().copied()).is_err());
    assert!(check_ota_layout(&HELTEC_V3_OTA, 0x80_0000, x.iter().copied()).is_err());
    assert!(
        check_layout(
            XIAO_ESP32S3_BONDS,
            XIAO_ESP32S3_LFS,
            0x80_0000,
            v.iter().copied()
        )
        .is_err()
    );
    assert!(check_ota_layout(&XIAO_ESP32S3_OTA, 0x80_0000, v.iter().copied()).is_err());
}

#[test]
fn the_tdeck_table_is_the_rak3112_table() {
    // The T-Deck runs ZephCore's 16 MB map, byte for byte the RAK3112's file.
    assert_eq!(TDECK, RAK);
    check_window(TDECK, LILYGO_TDECK_BONDS);
    check_window(TDECK, LILYGO_TDECK_LFS);
    check_table(TDECK, 0x100_0000);
    check_ota_rows(TDECK, &LILYGO_TDECK_OTA);
    assert_eq!(
        (LILYGO_TDECK_BONDS, LILYGO_TDECK_LFS, LILYGO_TDECK_OTA),
        (RAK3112_BONDS, RAK3112_LFS, RAK3112_OTA)
    );
}

#[test]
fn both_tables_share_the_image_limit() {
    // The build's ESP32-S3 size limit (xtask) is the smallest slot of any board: the XIAO's
    // ota_1.
    let limit = XIAO_ESP32S3_OTA
        .max_image()
        .min(RAK3112_OTA.max_image())
        .min(HELTEC_V3_OTA.max_image());
    assert_eq!(limit, 0x1B_C000);
    assert_eq!(HELTEC_V3_OTA.max_image(), 0x3B_C000);
    assert_eq!(RAK3112_OTA.max_image(), 0x7B_C000);
}

#[test]
fn window_sizes_are_the_store_geometry() {
    // em-app's bond store: 4 blocks of 4 KiB; /lfs: 96 blocks of 4 KiB.
    assert_eq!(BONDS_LEN / SECTOR, 4);
    assert_eq!(LFS_LEN / SECTOR, 96);
}

#[test]
fn a_moved_window_is_caught() {
    let moved = XIAO.replace("0x3A0000", "0x3A1000");
    let r = row(&moved, "lfs");
    assert!(!XIAO_ESP32S3_LFS.matches(r.offset, r.len));
}

/// The CSV rows as the chip's table reader would list them.
fn entries(csv: &str) -> std::vec::Vec<Entry<'_>> {
    rows(csv)
        .map(|r| r.expect("row parses"))
        .map(|r| Entry {
            label: r.label,
            offset: r.offset,
            len: r.len,
        })
        .collect()
}

/// The CSV rows pass the OTA check for their board only.
#[test]
fn csv_tables_pass_the_ota_check_for_their_board_only() {
    let x = entries(XIAO);
    let r = entries(RAK);
    assert_eq!(
        check_ota_layout(&XIAO_ESP32S3_OTA, 0x80_0000, x.iter().copied()),
        Ok(())
    );
    assert_eq!(
        check_ota_layout(&RAK3112_OTA, 0x100_0000, r.iter().copied()),
        Ok(())
    );
    assert!(check_ota_layout(&XIAO_ESP32S3_OTA, 0x80_0000, r.iter().copied()).is_err());
    assert!(check_ota_layout(&RAK3112_OTA, 0x100_0000, x.iter().copied()).is_err());
}

/// ZephCore's slot1 offset for `ota_1` is refused: it is not on a 64 KiB page.
#[test]
fn a_sector_aligned_slot_off_its_page_is_caught() {
    let moved = XIAO.replace("0x1E0000, 0x1BC000", "0x1D6000, 0x1C6000");
    assert_ne!(moved, XIAO);
    let o = OtaParts {
        ota1: Part {
            label: "ota_1",
            offset: 0x1D_6000,
            len: 0x1C_6000,
        },
        ..XIAO_ESP32S3_OTA
    };
    let e = entries(&moved);
    assert!(check_ota_layout(&o, 0x80_0000, e.iter().copied()).is_err());
}

/// The CSV rows, as the chip's table reader would list them, pass the board check; the other
/// board's table does not.
#[test]
fn csv_tables_pass_the_layout_check_for_their_board_only() {
    let x = entries(XIAO);
    let r = entries(RAK);
    assert_eq!(
        check_layout(
            XIAO_ESP32S3_BONDS,
            XIAO_ESP32S3_LFS,
            0x80_0000,
            x.iter().copied()
        ),
        Ok(())
    );
    assert_eq!(
        check_layout(RAK3112_BONDS, RAK3112_LFS, 0x100_0000, r.iter().copied()),
        Ok(())
    );
    // The XIAO windows against the RAK table: its labels sit elsewhere.
    assert!(
        check_layout(
            XIAO_ESP32S3_BONDS,
            XIAO_ESP32S3_LFS,
            0x80_0000,
            r.iter().copied()
        )
        .is_err()
    );
}

#[test]
fn the_station_g2_uses_the_rak3112_table_as_zephcore_lays_it_out() {
    let board = include_str!("../../src/boards/station_g2.rs");
    for line in [
        "bonds: RAK3112_BONDS",
        "lfs: RAK3112_LFS",
        "ota: Some(RAK3112_OTA)",
        "flash_size: 0x100_0000",
    ] {
        assert!(board.contains(line), "{line}");
    }
    // ZephCore's Station G2 map (`partitions.overlay`): slot0 at 0x10000 for 0x7C6000, the
    // settings NVS (our bond store) at 0xF9C000 for 0x4000, /lfs at 0xFA0000 for 0x60000. A node
    // upgraded in place keeps both. ota_1 is ours (ZephCore's slot1 is at 0x7D6000).
    assert_eq!(
        (RAK3112_OTA.ota0.offset, RAK3112_OTA.ota0.len),
        (0x1_0000, 0x7C_6000)
    );
    assert_eq!(
        (RAK3112_BONDS.offset, RAK3112_BONDS.len),
        (0xF9_C000, 0x4000)
    );
    assert_eq!((RAK3112_LFS.offset, RAK3112_LFS.len), (0xFA_0000, 0x6_0000));
}

#[test]
fn the_tbeam_supreme_uses_the_heltec_v3_table() {
    let board = include_str!("../../src/boards/lilygo_tbeam_supreme.rs");
    for line in [
        "bonds: HELTEC_V3_BONDS",
        "lfs: HELTEC_V3_LFS",
        "ota: Some(HELTEC_V3_OTA)",
        "flash_size: 0x80_0000",
    ] {
        assert!(board.contains(line), "{line}");
    }
}
