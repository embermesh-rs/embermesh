//! The partition tables in `fw-esp/partitions/` against the windows the firmware is built with.

use crate::pure::partition::{
    BONDS_LEN, LFS_LEN, Part, RAK3112_BONDS, RAK3112_LFS, Row, SECTOR, XIAO_ESP32S3_BONDS,
    XIAO_ESP32S3_LFS, find, rows,
};

const XIAO: &str = include_str!("../../partitions/xiao_esp32s3.csv");
const RAK: &str = include_str!("../../partitions/rak3112.csv");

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

#[test]
fn xiao_windows_match_the_table() {
    check_window(XIAO, XIAO_ESP32S3_BONDS);
    check_window(XIAO, XIAO_ESP32S3_LFS);
    check_table(XIAO, 0x80_0000);
    let app = row(XIAO, "factory");
    assert_eq!(
        (app.kind, app.offset, app.len),
        ("app", 0x1_0000, 0x1C_6000)
    );
    assert_eq!(row(XIAO, "lfs").subtype, "littlefs");
}

#[test]
fn rak3112_windows_match_the_table() {
    check_window(RAK, RAK3112_BONDS);
    check_window(RAK, RAK3112_LFS);
    check_table(RAK, 0x100_0000);
    let app = row(RAK, "factory");
    assert_eq!(
        (app.kind, app.offset, app.len),
        ("app", 0x1_0000, 0x7C_6000)
    );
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

/// The CSV rows, as the chip's table reader would list them, pass the board check; the other
/// board's table does not.
#[test]
fn csv_tables_pass_the_layout_check_for_their_board_only() {
    use crate::pure::partition::{Entry, check_layout};
    let entries = |csv| {
        rows(csv)
            .map(|r| r.expect("row parses"))
            .map(|r| Entry {
                label: r.label,
                offset: r.offset,
                len: r.len,
            })
            .collect::<std::vec::Vec<_>>()
    };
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
