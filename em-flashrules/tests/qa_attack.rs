//! QA attacks on the foreign-image rules, on synthetic images built in memory. The same attacks
//! on real release files are in `stock.rs`, ignored unless `EM_FLASHRULES_STOCK` names them.

mod common;

use common::*;
use em_flashrules::{Code, Confirm, NodeFacts, check};

fn accepted(v: &em_flashrules::Verdict) -> bool {
    v.refusals.is_empty() && v.plan.is_some()
}

/// A merged image shaped like the stock XIAO ESP32-S3 file: default_8MB table, app at 0x10000.
fn stock_like_merged() -> Vec<u8> {
    merged(&stock_rows(), 3, 0x10000, 0x2_0000)
}

/// An app image shaped like a stock `.bin`.
fn stock_like_app() -> Vec<u8> {
    esp_header(9, 3, true, 0x2_0000)
}

// ---- ESP: truncated / corrupted images ---------------------------------------------------

#[test]
fn truncated_merged_image_is_not_accepted() {
    let img = stock_like_merged();
    assert!(accepted(&judge("xiaos3", &img)));
    // Cut the merged image in the middle of the app, as a cancelled download would.
    for cut in [img.len() / 2 + 0x8000, img.len() - 1, 0x10000 + 0x40] {
        let v = judge("xiaos3", &img[..cut]);
        assert!(
            !accepted(&v),
            "truncated to {cut} of {} bytes was accepted",
            img.len()
        );
        assert!(
            v.has(Code::EspImageCorrupt),
            "cut {cut}: {:?}",
            refusals(&v)
        );
    }
}

#[test]
fn truncated_app_image_is_not_accepted() {
    let img = stock_like_app();
    let t = table(&stock_rows());
    let node = NodeFacts {
        esp_table: Some(&t),
    };
    assert!(accepted(&check(b("xiaos3"), &img, &node)));
    for cut in [img.len() / 2, img.len() - 1] {
        let v = check(b("xiaos3"), &img[..cut], &node);
        assert!(
            !accepted(&v),
            "app truncated to {cut} of {} was accepted",
            img.len()
        );
        assert_eq!(refusals(&v), ["E_ESP_IMAGE_CORRUPT"]);
    }
    // Refused before the node table is asked for.
    let v = judge("xiaos3", &img[..img.len() / 2]);
    assert!(!v.needs_node_table && v.has(Code::EspImageCorrupt));
}

#[test]
fn corrupted_app_byte_is_not_accepted() {
    let mut img = stock_like_app();
    let mid = img.len() / 2;
    img[mid] ^= 0xFF;
    let t = table(&stock_rows());
    let v = check(
        b("xiaos3"),
        &img,
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert_eq!(refusals(&v), ["E_ESP_IMAGE_CORRUPT"]);
}

#[test]
fn corrupted_bootloader_or_merged_app_is_not_accepted() {
    for at in [0x100, 0x10000 + 0x100] {
        let mut img = stock_like_merged();
        img[at] ^= 0x01;
        let v = judge("xiaos3", &img);
        assert_eq!(refusals(&v), ["E_ESP_IMAGE_CORRUPT"], "{at:#x}");
    }
}

#[test]
fn merged_with_wrong_chip_ids_is_refused() {
    let img = stock_like_merged();
    let mut a = img.clone();
    a[12] = 0; // bootloader says ESP32
    assert!(judge("xiaos3", &a).has(Code::EspChipId));
    let mut b2 = img.clone();
    b2[0x10000 + 12] = 5; // app says ESP32-C3
    assert!(judge("xiaos3", &b2).has(Code::EspTable));
    let mut c = img.clone();
    c[0x8000] = 0; // table magic gone: reclassified as app, never a plan
    assert!(!accepted(&judge("xiaos3", &c)));
}

#[test]
fn concatenated_merged_images_stay_gated() {
    let img = stock_like_merged();
    let mut two = img.clone();
    two.extend_from_slice(&img);
    let v = judge("xiaos3", &two);
    assert!(!v.is_allowed(&[Confirm::BoardUnverified]));
}

#[test]
fn merged_image_without_replace_bootloader_is_never_allowed() {
    let img = stock_like_merged();
    for bd in ["xiaos3", "rak3112"] {
        let v = judge(bd, &img);
        assert!(v.is_allowed(&[Confirm::ReplaceBootloader, Confirm::BoardUnverified]));
        assert!(!v.is_allowed(&[Confirm::BoardUnverified]), "{bd}");
    }
}

// ---- ESP: app over a node table ----------------------------------------------------------

#[test]
fn app_over_a_shifted_embermesh_table_is_refused() {
    // EmberMesh's table with bonds/lfs moved by one sector.
    let rows = vec![
        row(1, 2, 0x9000, 0x4000, "nvs"),
        row(1, 0, 0xD000, 0x2000, "otadata"),
        row(1, 1, 0xF000, 0x1000, "phy_init"),
        row(0, 0x10, 0x10000, 0x1C6000, "ota_0"),
        row(0, 0x11, 0x1E0000, 0x1BC000, "ota_1"),
        row(1, 0x06, 0x39D000, 0x4000, "bonds"),
        row(1, 0x83, 0x3A1000, 0x5F000, "lfs"),
    ];
    let t = table(&rows);
    let v = check(
        b("xiaos3"),
        &stock_like_app(),
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert_eq!(refusals(&v), ["E_ESP_NODE_TABLE"]);
}

#[test]
fn app_over_embermesh_table_of_the_other_esp_board_is_refused() {
    let t = table(&embermesh_xiao_rows());
    let v = check(
        b("rak3112"),
        &stock_like_app(),
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert_eq!(refusals(&v), ["E_ESP_NODE_TABLE"]);
}

#[test]
fn app_over_embermesh_shaped_rows_with_other_labels_is_refused() {
    // Renamed rows, but the bond store (data/undefined) directly below /lfs (data/littlefs).
    let rows = vec![
        row(1, 0, 0xD000, 0x2000, "otadata"),
        row(0, 0x10, 0x10000, 0x1C6000, "ota_0"),
        row(1, 0x06, 0x500000, 0x4000, "x"),
        row(1, 0x83, 0x504000, 0x60000, "y"),
    ];
    let t = table(&rows);
    let v = check(
        b("xiaos3"),
        &stock_like_app(),
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert_eq!(refusals(&v), ["E_ESP_NODE_TABLE"]);
    // A littlefs partition alone is common in other firmware: not taken for EmberMesh.
    let rows = vec![
        row(1, 0, 0xD000, 0x2000, "otadata"),
        row(0, 0x10, 0x10000, 0x1C6000, "ota_0"),
        row(1, 0x83, 0x504000, 0x60000, "littlefs"),
    ];
    let t = table(&rows);
    let v = check(
        b("xiaos3"),
        &stock_like_app(),
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert!(accepted(&v), "{:?}", refusals(&v));
}

#[test]
fn app_over_the_exact_embermesh_table_is_refused() {
    let img = stock_like_app();
    let t = table(&embermesh_xiao_rows());
    let v = check(
        b("xiaos3"),
        &img,
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert!(v.has(Code::EspNodeTable));
    let t2 = table(&[
        row(1, 0x83, 0x3A0000, 0x60000, "lfs"),
        row(0, 0x10, 0x10000, 0x100000, "app"),
    ]);
    assert!(
        check(
            b("xiaos3"),
            &img,
            &NodeFacts {
                esp_table: Some(&t2)
            }
        )
        .has(Code::EspNodeTable)
    );
}

#[test]
fn app_whose_own_bytes_run_over_the_data_windows_only_warns() {
    let rows = vec![
        row(1, 0, 0xE000, 0x2000, "otadata"),
        row(0, 0x10, 0x10000, 0x3B0000, "app0"),
    ];
    let t = table(&rows);
    let big = esp_header(9, 3, true, 0x3A8000); // runs over 0x39C000..0x3A8000
    let v = check(
        b("xiaos3"),
        &big,
        &NodeFacts {
            esp_table: Some(&t),
        },
    );
    assert!(v.has(Code::OverwritesData));
    // Design: a warning only (stock tables overlap the windows too).
    assert!(v.is_allowed(&[Confirm::BoardUnverified]));
}

#[test]
fn wrong_chip_text_reads_cleanly() {
    let v = judge("xiao", &stock_like_merged());
    let d = &v.refusals[0].detail;
    assert_eq!(v.refusals[0].code, Code::WrongChip);
    assert!(
        !d.contains("image images") && !d.contains("of this kind"),
        "{d}"
    );
    assert!(
        d.starts_with("this ESP-IDF merged image is for the ESP32-S3"),
        "{d}"
    );
}

// ---- UF2 -------------------------------------------------------------------------------

#[test]
fn uf2_with_a_hole_is_refused() {
    let base = 0x2_7000u32;
    let mut addrs: Vec<u32> = (0..16).map(|i| base + i * 256).collect();
    addrs.extend((0..16).map(|i| base + 0x1_0000 + i * 256));
    let v = judge("xiao", &uf2(&addrs, NRF52_FAMILY));
    assert_eq!(refusals(&v), ["E_UF2_MALFORMED"]);
    assert!(
        v.refusals[0].detail.contains("0x28000..0x37000"),
        "{}",
        v.refusals[0].detail
    );
    // A single missing block is a hole too.
    let mut addrs: Vec<u32> = (0..16).map(|i| base + i * 256).collect();
    addrs.remove(7);
    let v = judge("xiao", &uf2(&addrs, NRF52_FAMILY));
    assert_eq!(refusals(&v), ["E_UF2_MALFORMED"]);
}

#[test]
fn uf2_one_foreign_family_block_is_refused() {
    let img = uf2_range(0x27000, 0x80C00, NRF52_FAMILY);
    assert!(accepted(&judge("xiao", &img)));
    let n = img.len() / 512;
    for blk in [0, n / 2, n - 1] {
        let mut m = img.clone();
        put32(&mut m, blk * 512 + 28, 0xADA5_2841);
        assert!(judge("xiao", &m).has(Code::Uf2Family), "block {blk}");
        let mut m = img.clone();
        put32(&mut m, blk * 512 + 8, 0);
        assert!(!accepted(&judge("xiao", &m)), "flag cleared block {blk}");
    }
    let mut m = img.clone();
    m[0] ^= 1;
    assert!(!accepted(&judge("xiao", &m)));
}

#[test]
fn uf2_truncated_and_concatenated_are_refused() {
    let x = uf2_range(0x27000, 0x80C00, NRF52_FAMILY);
    let r = uf2_range(0x26000, 0x91800, NRF52_FAMILY);
    for cut in [
        512,
        x.len() / 2 / 512 * 512,
        x.len() - 512,
        x.len() - 1,
        x.len() - 511,
    ] {
        assert!(!accepted(&judge("xiao", &x[..cut])), "cut {cut}");
    }
    let mut cat = x.clone();
    cat.extend_from_slice(&r);
    assert!(!accepted(&judge("xiao", &cat)));
    assert!(!accepted(&judge("rak", &cat)));
    let mut twice = x.clone();
    twice.extend_from_slice(&x);
    assert!(!accepted(&judge("xiao", &twice)));
}

#[test]
fn uf2_dropping_the_first_block_loses_the_base() {
    let x = uf2_range(0x27000, 0x80C00, NRF52_FAMILY);
    assert!(!accepted(&judge("xiao", &x[512..])));
    let addrs: Vec<u32> = (1..40).map(|i| 0x2_7000 + i * 256).collect();
    assert!(judge("xiao", &uf2(&addrs, NRF52_FAMILY)).has(Code::Uf2Base));
}

#[test]
fn uf2_for_the_xiao_is_refused_on_every_other_board() {
    let x = uf2_range(0x27000, 0x80C00, NRF52_FAMILY);
    for bd in [
        "t1", "rak", "techo", "xiao54", "xiao54lr", "xiaos3", "rak3112",
    ] {
        assert!(!accepted(&judge(bd, &x)), "{bd}");
    }
}

// ---- nRF54 -----------------------------------------------------------------------------

#[test]
fn hex_mutations() {
    let h = ihex_range(0, 0x5000);
    assert!(accepted(&judge("xiao54", &h)));
    assert!(!accepted(&judge("xiao", &h)));
    assert!(!accepted(&judge("xiaos3", &h)));
    let cut = h.len() / 2;
    assert!(!accepted(&judge("xiao54", &h[..cut])));
    let s = String::from_utf8_lossy(&h).to_string();
    let no_eof: String = s
        .lines()
        .filter(|l| *l != ":00000001FF")
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(!accepted(&judge("xiao54", no_eof.as_bytes())));
    let mut m = h.clone();
    let i = m.iter().position(|c| *c == b'\n').unwrap() + 12;
    m[i] = if m[i] == b'0' { b'1' } else { b'0' };
    assert!(!accepted(&judge("xiao54", &m)));
    let mut two = h.clone();
    two.extend_from_slice(&h);
    assert!(!accepted(&judge("xiao54", &two)));
}

#[test]
fn hex_touching_the_bond_store_is_refused() {
    for (lo, hi) in [
        (0x14_9F00u32, 0x14_A100u32),
        (0x14_A000, 0x14_A010),
        (0xFF_D000, 0xFF_D010),
        (0, 0x14_A001),
    ] {
        let v = judge("xiao54", &ihex_range(lo, hi));
        assert!(v.has(Code::Nrf54Range), "{lo:#x}..{hi:#x}");
    }
    assert!(accepted(&judge("xiao54", &ihex_range(0, 0x14_A000))));
}
