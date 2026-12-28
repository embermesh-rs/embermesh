//! Per-binary `memory.x`, firmware version facts.
//!
//! Both boards ship the Adafruit UF2 bootloader with a resident (never enabled) S140
//! SoftDevice. An application starts right after the SoftDevice and ends below the bond store
//! at 0xD0000:
//!
//! | board           | SoftDevice  | app start | app end |
//! |-----------------|-------------|-----------|---------|
//! | XIAO nRF52840   | S140 v7     | 0x27000   | 0xD0000 |
//! | Heltec T1       | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | RAK3401 1 W     | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | LilyGo T-Echo   | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | RAK4631         | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | Heltec T096     | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | Seeed T1000-E   | S140 v7     | 0x27000   | 0xD0000 |
//! | SenseCAP Solar  | S140 v7     | 0x27000   | 0xD0000 |
//! | Heltec T114     | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | Wio Tracker L1  | S140 v7     | 0x27000   | 0xD0000 |
//! | WisMesh Tag     | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | ThinkNode M3    | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | ThinkNode M1    | S140 v6.1.1 | 0x26000   | 0xD0000 |
//! | T-Echo Lite     | S140 v6.1.1 | 0x26000   | 0xD0000 |
//!
//! RAM starts at 0x20000008: the MBR keeps 8 bytes at the bottom of RAM.
//!
//! This is the only place that maps binaries to boards for the memory layout. [`BINS`] is a chip
//! table: only the binaries of the chip that is built get a `memory.x` (`memory_x.rs`).

use std::env;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use memory_x::Chip;

#[path = "memory_x.rs"]
mod memory_x;

/// Binary name, chip and application start address. Only the bins of the chip that is built
/// get a `memory.x`.
const BINS: [(&str, Chip, u32); 107] = [
    ("xiao_nrf52840_repeater", Chip::Nrf52, 0x0002_7000),
    ("xiao_nrf52840_companion", Chip::Nrf52, 0x0002_7000),
    ("heltec_t1_repeater", Chip::Nrf52, 0x0002_6000),
    ("heltec_t1_companion", Chip::Nrf52, 0x0002_6000),
    ("xiao_nrf52840_room_server", Chip::Nrf52, 0x0002_7000),
    ("xiao_nrf52840_sensor", Chip::Nrf52, 0x0002_7000),
    ("xiao_nrf52840_kiss", Chip::Nrf52, 0x0002_7000),
    ("heltec_t1_room_server", Chip::Nrf52, 0x0002_6000),
    ("heltec_t1_sensor", Chip::Nrf52, 0x0002_6000),
    ("heltec_t1_kiss", Chip::Nrf52, 0x0002_6000),
    ("rak3401_1w_repeater", Chip::Nrf52, 0x0002_6000),
    ("rak3401_1w_companion", Chip::Nrf52, 0x0002_6000),
    (
        "xiao_nrf52840_repeater_bridge_rs232",
        Chip::Nrf52,
        0x0002_7000,
    ),
    ("rak3401_1w_repeater_bridge_rs232", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_repeater", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_companion", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_room_server", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_sensor", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_kiss", Chip::Nrf52, 0x0002_6000),
    ("rak4631_companion", Chip::Nrf52, 0x0002_6000),
    ("rak4631_repeater", Chip::Nrf52, 0x0002_6000),
    ("rak4631_room_server", Chip::Nrf52, 0x0002_6000),
    ("rak4631_sensor", Chip::Nrf52, 0x0002_6000),
    ("rak4631_kiss", Chip::Nrf52, 0x0002_6000),
    ("heltec_t096_companion", Chip::Nrf52, 0x0002_6000),
    ("heltec_t096_repeater", Chip::Nrf52, 0x0002_6000),
    ("heltec_t096_room_server", Chip::Nrf52, 0x0002_6000),
    ("heltec_t096_sensor", Chip::Nrf52, 0x0002_6000),
    ("heltec_t096_kiss", Chip::Nrf52, 0x0002_6000),
    // Tool images (backup and restore server), one per nRF52840 board.
    ("xiao_nrf52840_maint", Chip::Nrf52, 0x0002_7000),
    ("heltec_t1_maint", Chip::Nrf52, 0x0002_6000),
    ("rak3401_1w_maint", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_maint", Chip::Nrf52, 0x0002_6000),
    ("rak4631_maint", Chip::Nrf52, 0x0002_6000),
    ("heltec_t096_maint", Chip::Nrf52, 0x0002_6000),
    // The wipe images, one per nRF52840 board (same app bases as maint).
    ("xiao_nrf52840_wipe", Chip::Nrf52, 0x0002_7000),
    ("heltec_t1_wipe", Chip::Nrf52, 0x0002_6000),
    ("rak3401_1w_wipe", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_wipe", Chip::Nrf52, 0x0002_6000),
    ("rak4631_wipe", Chip::Nrf52, 0x0002_6000),
    ("heltec_t096_wipe", Chip::Nrf52, 0x0002_6000),
    ("seeed_t1000e_companion", Chip::Nrf52, 0x0002_7000),
    ("seeed_t1000e_repeater", Chip::Nrf52, 0x0002_7000),
    ("seeed_t1000e_maint", Chip::Nrf52, 0x0002_7000),
    ("seeed_t1000e_wipe", Chip::Nrf52, 0x0002_7000),
    ("bringup_t1000e", Chip::Nrf52, 0x0002_7000),
    ("seeed_sensecap_solar_companion", Chip::Nrf52, 0x0002_7000),
    ("seeed_sensecap_solar_repeater", Chip::Nrf52, 0x0002_7000),
    ("seeed_sensecap_solar_room_server", Chip::Nrf52, 0x0002_7000),
    ("seeed_sensecap_solar_sensor", Chip::Nrf52, 0x0002_7000),
    ("seeed_sensecap_solar_kiss", Chip::Nrf52, 0x0002_7000),
    ("seeed_sensecap_solar_maint", Chip::Nrf52, 0x0002_7000),
    ("seeed_sensecap_solar_wipe", Chip::Nrf52, 0x0002_7000),
    ("heltec_t114_companion", Chip::Nrf52, 0x0002_6000),
    ("heltec_t114_repeater", Chip::Nrf52, 0x0002_6000),
    ("heltec_t114_room_server", Chip::Nrf52, 0x0002_6000),
    ("heltec_t114_sensor", Chip::Nrf52, 0x0002_6000),
    ("heltec_t114_kiss", Chip::Nrf52, 0x0002_6000),
    ("heltec_t114_maint", Chip::Nrf52, 0x0002_6000),
    ("heltec_t114_wipe", Chip::Nrf52, 0x0002_6000),
    ("seeed_wio_tracker_l1_companion", Chip::Nrf52, 0x0002_7000),
    ("seeed_wio_tracker_l1_repeater", Chip::Nrf52, 0x0002_7000),
    ("seeed_wio_tracker_l1_room_server", Chip::Nrf52, 0x0002_7000),
    ("seeed_wio_tracker_l1_sensor", Chip::Nrf52, 0x0002_7000),
    ("seeed_wio_tracker_l1_kiss", Chip::Nrf52, 0x0002_7000),
    ("seeed_wio_tracker_l1_maint", Chip::Nrf52, 0x0002_7000),
    ("seeed_wio_tracker_l1_wipe", Chip::Nrf52, 0x0002_7000),
    ("rak_wismesh_tag_companion", Chip::Nrf52, 0x0002_6000),
    ("rak_wismesh_tag_repeater", Chip::Nrf52, 0x0002_6000),
    ("rak_wismesh_tag_room_server", Chip::Nrf52, 0x0002_6000),
    ("rak_wismesh_tag_sensor", Chip::Nrf52, 0x0002_6000),
    ("rak_wismesh_tag_kiss", Chip::Nrf52, 0x0002_6000),
    ("rak_wismesh_tag_maint", Chip::Nrf52, 0x0002_6000),
    ("rak_wismesh_tag_wipe", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m3_companion", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m3_repeater", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m3_room_server", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m3_sensor", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m3_kiss", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m3_maint", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m3_wipe", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m1_companion", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m1_repeater", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m1_room_server", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m1_sensor", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m1_kiss", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m1_maint", Chip::Nrf52, 0x0002_6000),
    ("elecrow_thinknode_m1_wipe", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_lite_companion", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_lite_repeater", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_lite_room_server", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_lite_sensor", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_lite_kiss", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_lite_maint", Chip::Nrf52, 0x0002_6000),
    ("lilygo_techo_lite_wipe", Chip::Nrf52, 0x0002_6000),
    ("bringup", Chip::Nrf52, 0x0002_7000),
    // Dev only, never shipped: the on-target P-256 self-test (Heltec T1 layout).
    ("p256_selftest", Chip::Nrf52, 0x0002_6000),
    // The nRF54L15 images link at RRAM 0 (no bootloader). `p256_selftest` is one bin source for both
    // chips: the chip feature picks the entry.
    ("xiao_nrf54l15_repeater", Chip::Nrf54l, 0),
    ("xiao_nrf54l15_companion", Chip::Nrf54l, 0),
    ("xiao_nrf54l15_room_server", Chip::Nrf54l, 0),
    ("xiao_nrf54l15_sensor", Chip::Nrf54l, 0),
    ("xiao_nrf54l15_kiss", Chip::Nrf54l, 0),
    ("bringup_nrf54", Chip::Nrf54l, 0),
    // The AB Labs XIAO LR2021 carrier: the XIAO nRF54L15 layout.
    ("ablabs_xiao_nrf54l15_lr2021_repeater", Chip::Nrf54l, 0),
    ("ablabs_xiao_nrf54l15_lr2021_companion", Chip::Nrf54l, 0),
    ("bringup_nrf54_lr2021", Chip::Nrf54l, 0),
    ("p256_selftest", Chip::Nrf54l, 0),
];

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Civil date (year, month 1..=12, day) of a day count since 1970-01-01 (Howard Hinnant).
fn civil_from_days(days: i64) -> (i64, usize, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, usize::try_from(m - 1).expect("month in range"), d)
}

/// Earliest plausible build time (Unix seconds, 2026-03-01), the same floor the retained clock uses.
const MIN_BUILD_EPOCH: u32 = 1_772_323_200;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    // Without SOURCE_DATE_EPOCH the date is "now", so it must be redone whenever the firmware or
    // what it is built from changes (a directory is scanned recursively for its newest mtime);
    // otherwise cargo would keep the first build's date forever.
    for dir in [
        "src",
        "../em-app/src",
        "../em-radio/src",
        "../em-sensors/src",
        "../embermesh/src",
        "../../ember-meshcore/meshcore/src",
    ] {
        if Path::new(dir).exists() {
            println!("cargo:rerun-if-changed={dir}");
        }
    }

    // Build facts: `SOURCE_DATE_EPOCH` for reproducible builds, else now.
    let epoch: u64 = match env::var("SOURCE_DATE_EPOCH") {
        Ok(v) => v
            .trim()
            .parse()
            .expect("SOURCE_DATE_EPOCH must be Unix seconds"),
        Err(_) => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after 1970")
            .as_secs(),
    };
    let epoch = u32::try_from(epoch).expect("build epoch fits in u32");
    // A build date before the firmware existed is a stale or placeholder SOURCE_DATE_EPOCH. It
    // would stamp a wrong date in the version string and skew the retained-clock upper bound, so refuse it.
    assert!(
        epoch >= MIN_BUILD_EPOCH,
        "SOURCE_DATE_EPOCH={epoch} is before 2026-03-01; unset it or use the commit time (git log -1 --format=%ct)"
    );
    let (y, m, d) = civil_from_days(i64::from(epoch / 86_400));
    println!("cargo:rustc-env=EM_BUILD_EPOCH={epoch}");
    println!("cargo:rustc-env=EM_BUILD_DATE={d} {} {y}", MONTHS[m]);

    // The layout of the chip layer's own copies (`chip/nrf52/layout.rs` and
    // `chip/nrf54l/layout.rs` check them at compile time).
    for (prefix, chip) in [("EM_NRF52", Chip::Nrf52), ("EM_NRF54L", Chip::Nrf54l)] {
        let l = chip.layout();
        println!("cargo:rustc-env={prefix}_APP_END={}", l.app_end);
        println!("cargo:rustc-env={prefix}_BOND_START={}", l.bond_start);
        println!("cargo:rustc-env={prefix}_RAM_START={}", l.ram_start);
        println!("cargo:rustc-env={prefix}_RAM_END={}", l.ram_end);
        println!("cargo:rustc-env={prefix}_RETAINED_MIN={}", l.retained_min);
    }

    memory_x::emit(&BINS);
}
