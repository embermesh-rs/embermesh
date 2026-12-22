//! The linker script set, the firmware version facts and the OTA public key block.

use std::env;
use std::fmt::Write as _;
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
    // The app descriptor's date and time (ISO 8601, `YYYY-MM-DD` and `HH:MM:SS`, UTC), from the
    // same epoch, so identical sources and `SOURCE_DATE_EPOCH` give an identical image.
    println!(
        "cargo:rustc-env=EM_BUILD_ISO_DATE={y:04}-{:02}-{d:02}",
        m + 1
    );
    let secs = epoch % 86_400;
    println!(
        "cargo:rustc-env=EM_BUILD_ISO_TIME={:02}:{:02}:{:02}",
        secs / 3_600,
        secs % 3_600 / 60,
        secs % 60
    );

    // esp-rtos gives each thread stack at least 6 KiB extra when it is built at opt-level 0 or 1
    // (its own build.rs). It has no profile override here, so it builds at this crate's level:
    // the network thread's heap probe sizes its block the same way.
    let rtos_debug = matches!(env::var("OPT_LEVEL").as_deref(), Ok("0" | "1"));
    println!(
        "cargo:rustc-env=EM_RTOS_DEBUG_BUILD={}",
        u8::from(rtos_debug)
    );

    ota_key();

    // esp-hal's linker script set (memory layout, interrupt vectors, esp-rtos sections), for the
    // chip build only.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!("cargo:rustc-link-arg=-Tlinkall.x");
        // The ESP32-S3 runs code from RAM that is also writable (IRAM, the RTC fast memory):
        // the RWX load segments are by design, so ld's warning about them is noise.
        println!("cargo:rustc-link-arg=-Wl,--no-warn-rwx-segments");
    }
}

// --- the OTA public key ---------------------------------------------------------------------------

/// The environment variable that holds the OTA release public key (64 hex digits).
const PUBKEY_ENV: &str = "EM_OTA_PUBKEY";
/// The key block marker (`embermesh::ota_image::KEY_MARKER`; the firmware asserts they match).
const KEY_MARKER: &[u8; 8] = b"EMOTAPK1";
/// Flavour byte of a release image (`embermesh::ota_image::FLAVOUR_RELEASE`).
const FLAVOUR_RELEASE: u8 = 0;
/// Flavour byte of a bench image (`embermesh::ota_image::FLAVOUR_BENCH`).
const FLAVOUR_BENCH: u8 = 1;
/// Features (as in `CARGO_FEATURE_<NAME>`) that make an image a bench image, never signed for
/// release.
const BENCH_FEATURES: &[&str] = &[
    "DEV_STATS",
    "DMG_TEST",
    "FAULT_TEST",
    "NET_SPIKE",
    "OTA_SPIKE",
    "OTA_TEST",
    "RADIO_TEST",
    "BRINGUP_RAK3112",
    "SETTINGS_PROBE",
    "OTA_BENCH",
    "LUA_BENCH",
    // Not for use before a user can choose an app and what it may do.
    "LUA_APPS",
];

/// The 32 bytes of 64 hex digits, or `None`.
fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (o, pair) in out.iter_mut().zip(s.chunks_exact(2)) {
        let hi = char::from(pair[0]).to_digit(16)?;
        let lo = char::from(pair[1]).to_digit(16)?;
        *o = u8::try_from(hi * 16 + lo).ok()?;
    }
    Some(out)
}

/// The OTA public key from `EM_OTA_PUBKEY`: `None` when unset or empty (a dev build). Fails the
/// build for anything that is not a usable Ed25519 public key, with the rules of `cargo xtask`'s
/// check: 64 hex digits, not all zero, a valid curve point, not of small order.
fn pubkey() -> Option<[u8; 32]> {
    let raw = match env::var(PUBKEY_ENV) {
        Ok(v) => v,
        Err(env::VarError::NotPresent) => return None,
        Err(env::VarError::NotUnicode(_)) => panic!("{PUBKEY_ENV} is not 64 hex digits"),
    };
    let v = raw.trim();
    if v.is_empty() {
        return None;
    }
    // The value is never echoed: a secret put there by mistake must not reach a build log.
    let key = parse_hex32(v).unwrap_or_else(|| panic!("{PUBKEY_ENV} is not 64 hex digits"));
    assert!(
        key != [0; 32],
        "{PUBKEY_ENV} is all zero (the dev-image marker); unset it for a dev build"
    );
    match ed25519_dalek::VerifyingKey::from_bytes(&key) {
        Ok(k) if !k.is_weak() => Some(key),
        _ => panic!("{PUBKEY_ENV} is not a valid Ed25519 public key"),
    }
}

/// Comma-separated hex literals of `b`.
fn byte_list(b: &[u8]) -> String {
    b.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:#04x}, ");
        s
    })
}

/// Writes `$OUT_DIR/ota_key.rs`: `OTA_KEY`, `OTA_FLAVOUR` and the key block `OTA_KEY_BLOCK`
/// (marker, key or 32 zero bytes, flavour), which the packaging tools find in the image.
fn ota_key() {
    println!("cargo:rerun-if-env-changed={PUBKEY_ENV}");
    let key = pubkey();
    let bench = BENCH_FEATURES
        .iter()
        .any(|f| env::var_os(format!("CARGO_FEATURE_{f}")).is_some());
    let flavour = if bench {
        FLAVOUR_BENCH
    } else {
        FLAVOUR_RELEASE
    };
    let key_const = match key {
        Some(k) => format!("Some([{}])", byte_list(&k)),
        None => "None".to_owned(),
    };
    let mut block = Vec::with_capacity(41);
    block.extend_from_slice(KEY_MARKER);
    block.extend_from_slice(&key.unwrap_or([0; 32]));
    block.push(flavour);
    let src = format!(
        "/// The OTA release public key built in from `EM_OTA_PUBKEY`; `None` for a dev build, which\n\
         /// accepts unsigned packages.\n\
         pub const OTA_KEY: Option<[u8; 32]> = {key_const};\n\
         /// The image flavour: `FLAVOUR_BENCH` when a bench-only feature is on.\n\
         pub const OTA_FLAVOUR: u8 = {flavour};\n\
         /// The key block's bytes. Used only in constant evaluation and as the initialiser of\n\
         /// [`OTA_KEY_BLOCK`]: a run-time use would put a second marker into the image.\n\
         const OTA_KEY_BLOCK_BYTES: [u8; 41] = [{}];\n\
         /// The key block in the image: marker, public key (zero for a dev build), flavour.\n\
         #[used]\n\
         pub static OTA_KEY_BLOCK: [u8; 41] = OTA_KEY_BLOCK_BYTES;\n",
        byte_list(&block)
    );
    let out = Path::new(&env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("ota_key.rs");
    std::fs::write(&out, src).expect("write ota_key.rs");
}
