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
//! table: only the binaries of the chip feature that is on get a `memory.x`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The chips this crate builds for (Cargo features `nrf52840` and `nrf54l15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Chip {
    Nrf52,
    Nrf54l,
}

/// Flash and RAM layout of one chip. Build scripts cannot import the crate, so this is a copy of
/// `chip/<chip>/layout.rs`; for the nRF52 `layout.rs` asserts at compile time that its constants
/// equal the `EM_NRF52_*` values this script exports, and the nRF54L copy the `EM_NRF54L_*` ones.
#[derive(Clone, Copy, Debug)]
struct Layout {
    /// End of the application (exclusive): where the bond store starts.
    app_end: u32,
    /// Start of the bond store.
    bond_start: u32,
    ram_start: u32,
    ram_end: u32,
    /// Lowest address that survives a soft reset.
    retained_min: u32,
    /// What lies above `app_end`, for the linker script comment.
    flash_note: &'static str,
}

impl Chip {
    fn layout(self) -> Layout {
        match self {
            Chip::Nrf52 => Layout {
                app_end: 0x000D_0000,
                bond_start: 0x000D_0000,
                // The MBR keeps 8 bytes at the bottom of RAM.
                ram_start: 0x2000_0008,
                ram_end: 0x2004_0000,
                // The bootloader/MBR wipes RAM from the bottom up to about 0x2000D000 on every
                // soft reset (measured with a debugger), so the retained block must live above.
                retained_min: 0x2000_D000,
                flash_note: "0xD0000..0xD4000 bonds (A/B slots), 0xD4000..0xF4000 /lfs, 0xF4000.. UF2\n\
                             \x20  bootloader",
            },
            Chip::Nrf54l => Layout {
                app_end: 0x0014_A000,
                bond_start: 0x0014_A000,
                ram_start: 0x2000_0000,
                ram_end: 0x2004_0000,
                retained_min: 0x2000_0000,
                flash_note: "0x14A000..0x14E000 bonds, 0x14E000..0x165000 /lfs",
            },
        }
    }
}

/// Main stack (MSP) of a binary, bytes: the top of RAM down. `cargo xtask` reports the free RAM
/// between the statics and the stack, and refuses a stack that differs from its image table
/// (`Image::stack_kib` in `xtask/src/table.rs`, which says why each size).
///
/// `dev` is an nRF54L15 `-dev` image, whose RTT buffer leaves less RAM. A new size on the
/// nRF54L15 also needs its boot marker address in the flash tools (`MARKER_ADDRS` in
/// `xtask/src/backup/nrf54.rs` and `tools/nrf54-flash.sh`).
fn stack_bytes(bin: &str, chip: Chip, dev: bool) -> u32 {
    let kib = match chip {
        _ if !bin.ends_with("_companion") => 24,
        Chip::Nrf52 => 32,
        Chip::Nrf54l if dev => 25,
        Chip::Nrf54l => 27,
    };
    kib * 1024
}

/// The retained-clock block, a fixed 32 bytes just below the stack. The linker asserts it lies
/// above `Layout::retained_min`.
const RETAINED_BYTES: u32 = 32;

/// Binary name, chip and application start address. Only the bins of the chip feature that is on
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

/// The chip the Cargo features select.
fn active_chip() -> Chip {
    if env::var_os("CARGO_FEATURE_NRF54L15").is_some() {
        Chip::Nrf54l
    } else {
        Chip::Nrf52
    }
}

/// The `memory.x` of a binary.
fn memory_x(bin: &str, chip: Chip, app_start: u32, stack_bytes: u32) -> String {
    let l = chip.layout();
    let ret_start = l.ram_end - stack_bytes - RETAINED_BYTES;
    let flash_len = l.app_end - app_start;
    let ram_len = ret_start - l.ram_start;
    let (ram_start, ram_end, app_end, bond_start) =
        (l.ram_start, l.ram_end, l.app_end, l.bond_start);
    let (retained_min, note) = (l.retained_min, l.flash_note);
    assert!(
        app_end <= bond_start,
        "{bin}: the app region overlaps the bond store"
    );
    assert!(
        ret_start >= retained_min,
        "{bin}: the retained block is in RAM the bootloader wipes"
    );
    if chip == Chip::Nrf54l {
        assert_eq!(app_start, 0, "{bin}: the nRF54L image starts at flash 0");
    }
    format!(
        "/* Generated by build.rs for {bin}. */\n\
         MEMORY\n\
         {{\n\
         \x20 FLASH : ORIGIN = {app_start:#010X}, LENGTH = {flash_len:#X}\n\
         \x20 RAM : ORIGIN = {ram_start:#010X}, LENGTH = {ram_len:#X}\n\
         \x20 RETAINED : ORIGIN = {ret_start:#010X}, LENGTH = {RETAINED_BYTES:#X}\n\
         }}\n\
         \n\
         /* {note}: never part of the image. */\n\
         ASSERT(ORIGIN(FLASH) + LENGTH(FLASH) <= {bond_start:#010X}, \"app overlaps bond store\");\n\
         \n\
         /* RAM ends below the retained block, which ends where the {stack_bytes}-byte main\n\
         \x20  stack begins (top of RAM): statics | RETAINED | stack. The retained-clock block\n\
         \x20  is NOLOAD: the startup code never writes it, so it survives soft resets. The\n\
         \x20  clock block (.em_retained) comes first, so its address is the same in every\n\
         \x20  build with this stack; chip extras (.em_retained.*) follow it. */\n\
         _stack_start = {ram_end:#010X};\n\
         _stack_end = _stack_start - {stack_bytes};\n\
         SECTIONS\n\
         {{\n\
         \x20 .em_retained (NOLOAD) : ALIGN(4)\n\
         \x20 {{\n\
         \x20   KEEP(*(.em_retained));\n\
         \x20   KEEP(*(.em_retained.*));\n\
         \x20 }} > RETAINED\n\
         }}\n\
         ASSERT(__euninit <= ORIGIN(RAM) + LENGTH(RAM), \"statics overlap the retained block\");\n\
         ASSERT(ORIGIN(RETAINED) >= {retained_min:#010X}, \"retained block is in RAM the bootloader wipes\");\n\
         ASSERT(ORIGIN(RETAINED) + LENGTH(RETAINED) <= _stack_end, \"retained block overlaps the stack\");\n",
    )
}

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

    // Host builds of the library (none today) need no layout.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("none") {
        return;
    }

    let chip = active_chip();
    let dev = env::var_os("CARGO_FEATURE_RTT").is_some();
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for build scripts"));
    for (bin, bin_chip, app_start) in BINS {
        if bin_chip != chip {
            continue;
        }
        let dir = out.join(bin);
        fs::create_dir_all(&dir).expect("OUT_DIR is writable");
        let stack = stack_bytes(bin, chip, dev);
        fs::write(dir.join("memory.x"), memory_x(bin, chip, app_start, stack))
            .expect("OUT_DIR is writable");
        println!("cargo:rustc-link-arg-bin={bin}=-L{}", dir.display());
    }
}
