//! The linker script set and the firmware version facts.

use std::env;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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
    // what it is built from changes; otherwise cargo would keep the first build's date forever.
    for dir in [
        "src",
        "../em-app/src",
        "../em-radio/src",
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
    assert!(
        epoch >= MIN_BUILD_EPOCH,
        "SOURCE_DATE_EPOCH={epoch} is before 2026-03-01; unset it or use the commit time (git log -1 --format=%ct)"
    );
    let (y, m, d) = civil_from_days(i64::from(epoch / 86_400));
    println!("cargo:rustc-env=EM_BUILD_EPOCH={epoch}");
    println!("cargo:rustc-env=EM_BUILD_DATE={d} {} {y}", MONTHS[m]);

    // esp-hal's linker script set (memory layout, interrupt vectors, esp-rtos sections), for the
    // chip build only.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!("cargo:rustc-link-arg=-Tlinkall.x");
        // The ESP32-S3 runs code from RAM that is also writable (IRAM, the RTC fast memory):
        // the RWX load segments are by design, so ld's warning about them is noise.
        println!("cargo:rustc-link-arg=-Wl,--no-warn-rwx-segments");
    }
}
