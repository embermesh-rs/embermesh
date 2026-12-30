//! `cargo xtask`: builds and flashes the firmware images of `fw-nrf` and `fw-esp`.
//!
//! This program runs on the stable host toolchain. It starts cargo inside `fw-nrf`, where
//! `rust-toolchain.toml` selects the pinned nightly, or inside `fw-esp` (the Espressif toolchain). The board and role table is in [`table`].

mod appdesc;
mod autobuild;
mod backup;
mod cli;
mod dfu_pkg;
mod elf;
mod flash;
mod gdfu;
mod image;
mod menu;
mod ota;
mod otafix;
mod pick;
mod platform;
mod sign_manifest;
mod table;

use std::fmt;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use cli::{BuildArgs, Selection};
use image::{EspTools, Options, Tools};
use table::{Chip, IMAGES, Image};

/// An error with a message for the user.
#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(s: String) -> Error {
        Error(s)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Error {
        Error(s.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error(e.to_string())
    }
}

/// Result with [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// Runs a command with inherited output and fails on a non-zero exit.
pub fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd
        .status()
        .map_err(|e| Error(format!("{:?}: {e}", cmd.get_program())))?;
    if status.success() {
        Ok(())
    } else {
        Err(Error(format!("{:?} failed ({status})", cmd.get_program())))
    }
}

/// The repository root: the parent of this crate.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits one level below the repository root")
        .to_path_buf()
}

/// `SOURCE_DATE_EPOCH`, if set, must be Unix seconds. The firmware build script rejects a date
/// before the firmware existed.
fn check_epoch(value: Option<&str>) -> Result<()> {
    match value {
        Some(v) if v.trim().parse::<u64>().is_err() => Err(Error(format!(
            "SOURCE_DATE_EPOCH must be Unix seconds, got `{v}`"
        ))),
        _ => Ok(()),
    }
}

/// `EM_RELEASE_TAG` must be the tag this program was built with (`built`): the images read the
/// variable when they are built, and the OTA packages and the check of the ESP32-S3 app descriptor
/// use the version in this program. `embermesh/src/version.rs` checks the tag itself.
fn check_release_tag(value: Option<&str>, built: Option<&str>) -> Result<()> {
    let value = value.filter(|v| !v.is_empty());
    if value == built {
        return Ok(());
    }
    let show = |tag: Option<&str>| tag.map_or("no tag".to_owned(), |t| format!("`{t}`"));
    Err(Error(format!(
        "EM_RELEASE_TAG says {}, but this xtask was built for {}: build xtask again with the same \
         EM_RELEASE_TAG (`cargo xtask` does it)",
        show(value),
        show(built)
    )))
}

/// [`check_release_tag`] for this program and its environment.
fn check_env_release_tag() -> Result<()> {
    check_release_tag(
        std::env::var("EM_RELEASE_TAG").ok().as_deref(),
        embermesh::version::RELEASE_TAG,
    )
}

/// Images `build all` builds, in order, with whether each is the `-dev` variant.
fn plan(extras: &[&'static Image], only: &[String]) -> Result<Vec<(&'static Image, bool)>> {
    if let Some(unknown) = only
        .iter()
        .find(|o| !IMAGES.iter().any(|i| i.bin == o.as_str()))
    {
        return Err(Error(format!(
            "ONLY names `{unknown}`, which is not an image (see `cargo xtask list`)"
        )));
    }
    let wanted = |i: &Image| only.is_empty() || only.iter().any(|o| o == i.bin);
    let mut steps = Vec::new();
    let shipped = |chip| IMAGES.iter().filter(move |i| i.shipped && i.chip == chip);
    steps.extend(shipped(Chip::Nrf52840).map(|i| (i, false)));
    // Tool images (the backup server), always built so a backup can flash them.
    steps.extend(
        IMAGES
            .iter()
            .filter(|i| i.chip == Chip::Nrf52840 && i.role.is_tool())
            .map(|i| (i, false)),
    );
    // Debug-only images, nRF52 first in the order asked for, then the nRF54 ones.
    steps.extend(
        extras
            .iter()
            .filter(|i| i.chip == Chip::Nrf52840)
            .map(|&i| (i, false)),
    );
    steps.extend(shipped(Chip::Nrf54l15).map(|i| (i, false)));
    steps.extend(shipped(Chip::Nrf54l15).map(|i| (i, true)));
    steps.extend(
        IMAGES
            .iter()
            .filter(|i| i.chip == Chip::Nrf54l15 && !i.shipped && extras.contains(i))
            .map(|i| (i, true)),
    );
    // The ESP32-S3 images build in `fw-esp`, last. The RAK3112 ones are for development and test.
    steps.extend(shipped(Chip::Esp32s3).map(|i| (i, false)));
    steps.retain(|(i, _)| wanted(i));
    if steps.is_empty() {
        return Err(Error(format!(
            "ONLY={} matches nothing in this build (debug-only images need their --bringup or --p256-selftest flag)",
            only.join(" ")
        )));
    }
    Ok(steps)
}

fn build(args: &BuildArgs) -> Result<()> {
    check_epoch(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())?;
    check_env_release_tag()?;
    if let Some(tag) = embermesh::version::RELEASE_TAG {
        println!("release build: the images report {tag}");
    }
    let root = root();
    let opts = Options {
        verbose: std::env::var_os("VERBOSE").is_some_and(|v| !v.is_empty()),
        target_kib: args.target_kib,
        fail_kib: args.fail_kib,
        dmg_test: args.dmg_test,
        crypto_v2: args.crypto_v2,
        settings_probe: args.settings_probe,
        ota_bench: args.ota_bench,
        lua_bench: args.lua_bench,
        ext_probe: args.ext_probe,
        rx_fix_8b5: args.rx_fix_8b5,
    };
    let steps = match &args.selection {
        Selection::All => {
            let only: Vec<String> = std::env::var("ONLY")
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            plan(&args.extras, &only)?
        }
        Selection::One(img, dev) => vec![(*img, *dev)],
    };
    let mut steps = steps;
    if args.no_esp {
        let n = steps.len();
        steps.retain(|(i, _)| i.chip != Chip::Esp32s3);
        if steps.len() < n {
            println!("--no-esp: skipping the {} ESP32-S3 images", n - steps.len());
        }
    }
    // Each toolchain is looked for only when an image needs it.
    let has = |esp: bool| steps.iter().any(|(i, _)| (i.chip == Chip::Esp32s3) == esp);
    let nrf = has(false)
        .then(|| Tools::locate(&root, std::env::var_os("UF2CONV").map(PathBuf::from)))
        .transpose()?;
    let esp = has(true).then(|| EspTools::locate(&root)).transpose()?;
    if let Some(t) = &esp {
        match t.ota_pubkey() {
            Some(k) => println!("ESP32-S3 OTA public key ({}): {k}", ota::PUBKEY_ENV),
            None => println!(
                "{} is not set: the ESP32-S3 images are dev builds that accept unsigned OTA packages",
                ota::PUBKEY_ENV
            ),
        }
    }
    let (mut warned, mut rows) = (false, Vec::new());
    for (img, dev) in steps {
        let built = match (&nrf, &esp) {
            (_, Some(esp)) if img.chip == Chip::Esp32s3 => image::build_esp(esp, img, &opts)?,
            (Some(nrf), _) if img.chip != Chip::Esp32s3 => image::build(nrf, img, dev, &opts)?,
            _ => unreachable!("the toolchain of every step was located"),
        };
        warned |= built.warned;
        rows.extend(built.row);
    }
    if let Some(t) = &nrf {
        println!("images in {}", t.out.display());
    }
    if let Some(t) = &esp {
        println!(
            "ESP32-S3 images in {} (.elf, .bin for `cargo xtask flash`, -merged.bin for a blank chip at 0x0)",
            t.out.display()
        );
    }
    if !rows.is_empty() {
        println!("nRF54L15 images (.elf and .hex; flash with `cargo xtask flash <board> <role>`):");
        println!(
            "{:<36} {:>8} {:>9} {:>12}",
            "image", "KiB", "free KiB", "RAM free KiB"
        );
        for r in rows {
            println!(
                "{:<36} {:>8} {:>9} {:>12}  guard ok",
                r.name, r.used_kib, r.free_kib, r.ram_free_kib
            );
        }
    }
    if warned {
        eprintln!("size gates: warnings above");
    }
    Ok(())
}

/// Writes `text` to `out`; a closed pipe (`xtask list | head`) is not an error.
fn write_text(mut out: impl Write, text: &str) -> Result<()> {
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

fn list_text() -> String {
    let mut s = format!(
        "{:<14} {:<18} {:<32} {:<9} {:>8} {:>7}  {:<7} features\n",
        "board", "role", "binary", "chip", "base", "target", "ship"
    );
    for i in &IMAGES {
        let target = if i.target_kib == 0 {
            "-".to_string()
        } else {
            format!("{} KiB", i.target_kib)
        };
        s += &format!(
            "{:<14} {:<18} {:<32} {:<9} {:>#8x} {:>7}  {:<7} {}\n",
            i.board.name(),
            i.role.name(),
            i.bin,
            i.chip.feature(),
            i.base,
            target,
            if i.release {
                "shipped"
            } else if i.shipped {
                "test"
            } else if i.role.is_tool() {
                "tool"
            } else {
                "debug"
            },
            i.features
                .iter()
                .map(|f| f.name())
                .collect::<Vec<_>>()
                .join(",")
        );
    }
    s
}

/// `s` as a JSON string literal. The table holds only ASCII, but the escaping is complete anyway.
fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' '..='~' => out.push(c),
            // Control characters and anything outside ASCII, as UTF-16 `\u` escapes.
            _ => {
                let mut units = [0u16; 2];
                for u in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{u:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// The board and image tables as one JSON document, in table order (`list --json`).
fn list_json() -> String {
    let boards: Vec<String> = table::Board::ALL
        .iter()
        .map(|b| {
            format!(
                "{{\"name\":{},\"alias\":{},\"title\":{},\"chip\":{},\"status\":{}}}",
                json_str(b.name()),
                json_str(b.alias()),
                json_str(b.title()),
                json_str(b.chip().feature()),
                json_str(b.status().name()),
            )
        })
        .collect();
    let images: Vec<String> = IMAGES
        .iter()
        .map(|i| {
            format!(
                "{{\"board\":{},\"role\":{},\"bin\":{},\"shipped\":{},\"release\":{}}}",
                json_str(i.board.name()),
                json_str(i.role.name()),
                json_str(i.bin),
                i.shipped,
                i.release,
            )
        })
        .collect();
    format!(
        "{{\"format\":1,\"boards\":[{}],\"images\":[{}]}}\n",
        boards.join(","),
        images.join(",")
    )
}

/// Asks which board when `--serial` is missing and this is a terminal; otherwise changes nothing.
fn pick_serial(board: table::Board, what: &str, serial: &mut Option<String>) -> Result<()> {
    if serial.is_none() {
        pick::resolve(board, what)?.apply(serial);
    }
    Ok(())
}

/// [`pick_serial`] for `backup`, `restore` and `recover`; the summary names the directory.
fn pick_backup(cmd: &mut backup::args::BackupCommand) -> Result<()> {
    if cmd.serial().is_none() {
        let what = pick::backup_what(cmd.verb(), cmd.board(), cmd.dir());
        let mut serial = None;
        pick::resolve(cmd.board(), &what)?.apply(&mut serial);
        if let Some(s) = serial {
            cmd.set_serial(s);
        }
    }
    Ok(())
}

fn dispatch() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // No command in a terminal: the menu. Anywhere else it prints the usage, as before.
    if args.is_empty() && pick::interactive() {
        return menu::run(&root());
    }
    match cli::parse(args)? {
        cli::Command::Menu => menu::run(&root())?,
        cli::Command::Help => write_text(
            std::io::stdout().lock(),
            &format!("{}\n{}", cli::USAGE, platform::USAGE_NOTE),
        )?,
        cli::Command::List { json } => {
            let text = if json { list_json() } else { list_text() };
            write_text(std::io::stdout().lock(), &text)?;
        }
        cli::Command::Build(args) => build(&args)?,
        cli::Command::Flash(mut args) => {
            // The version that an image already built is compared with.
            check_env_release_tag()?;
            // `xtask flash` refuses the wipe image itself; do not ask about a board first.
            if args.image.role != table::Role::Wipe {
                let what = format!(
                    "flash {} ({}{})",
                    args.image.role,
                    args.image.stem(args.dev),
                    if args.dev { ", DEV build" } else { "" }
                );
                pick_serial(args.image.board, &what, &mut args.serial)?;
            }
            // The key as the build reads it, so the two cannot disagree on whether there is one.
            let key_set = || Ok(ota::pubkey_from_env()?.is_some());
            autobuild::for_flash(&root(), &args, &key_set, &mut build)?;
            flash::flash(&root(), &args)?
        }
        cli::Command::FlashImage(mut a) => {
            let what = format!("flash {}", a.elf.display());
            pick_serial(a.board, &what, &mut a.serial)?;
            if let Some(warning) = image::bench_warning(&a.elf) {
                println!("    {warning}");
            }
            let esp = backup::esp32s3::FlashOpts {
                erase_data: a.erase_data,
                backup: a.backup.as_deref(),
                port: a.port.as_deref(),
            };
            backup::flash_elf(&root(), a.board, &a.elf, a.serial.as_deref(), &esp)?;
        }
        cli::Command::FlashForeign(a) => {
            flash::precheck_foreign(&a)?;
            // The current firmware is read through the maint image.
            autobuild::for_maint(&root(), a.board, &mut build)?;
            flash::flash_foreign(&root(), &a)?
        }
        cli::Command::Backup(mut cmd) => {
            pick_backup(&mut cmd)?;
            autobuild::for_backup(&root(), &cmd, &mut build)?;
            backup::run(&root(), &cmd)?
        }
        cli::Command::BackupSeal(a) => backup::sealed::run_seal(&a.dir, &a.file, a.pass)?,
        cli::Command::BackupOpen(a) => backup::sealed::run_open(&a.file, &a.dir, a.pass)?,
        cli::Command::Sign(a) => ota::sign_files(&a.files, &a.key)?,
        cli::Command::SignManifest(a) => {
            let sig = sign_manifest::sign_file(&a.file, &a.key)?;
            write_text(
                std::io::stdout().lock(),
                &format!("wrote {}\n", sig.display()),
            )?;
        }
        cli::Command::VerifyManifest(a) => {
            sign_manifest::verify_file(&a.pubkey, &a.file)?;
            write_text(std::io::stdout().lock(), "manifest signature ok\n")?;
        }
        cli::Command::OtafixPack(a) => {
            let board = a.board;
            let expect = otafix::Expect {
                board,
                version: &a.version,
                board_id: &a.board_id,
                softdevice: &a.softdevice,
            };
            otafix::pack_file(&a.uf2, &expect, &a.out)?;
        }
        cli::Command::GdfuPack(a) => {
            let expect = gdfu::Expect {
                bootloader: otafix::Expect {
                    board: a.package.board,
                    version: &a.package.version,
                    board_id: &a.package.board_id,
                    softdevice: &a.package.softdevice,
                },
                gdfu_board: a.gdfu_board,
                band: a.band,
            };
            gdfu::pack_file(&a.package.uf2, &expect, &a.package.out)?;
        }
        cli::Command::OtaKeygen(dir) => {
            let (path, public) = ota::keygen(&dir)?;
            write_text(
                std::io::stdout().lock(),
                &format!("{}\n", ota::keygen_instructions(&path, &public)),
            )?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use table::{Board, Role};

    #[test]
    fn json_strings_are_escaped() {
        assert_eq!(json_str("a\"b\\c\n"), r#""a\"b\\c\n""#);
        assert_eq!(json_str("\u{1}\u{e9}"), r#""\u0001\u00e9""#);
    }

    #[test]
    fn list_json_has_the_documented_shape() {
        let j = list_json();
        assert!(j.is_ascii() && j.ends_with("}\n"));
        assert!(j.starts_with(r#"{"format":1,"boards":[{"name":"xiao-nrf52840","alias":"xiao","#));
        assert!(j.contains(
            r#"{"name":"rak3112","alias":"rak3112","title":"RAK3112","chip":"esp32s3","status":"untested"}"#
        ));
        assert!(j.contains(
            r#"{"name":"ablabs-xiao-nrf54l15-lr2021","alias":"xiao54lr","title":"AB Labs XIAO LR2021 carrier","chip":"nrf54l15","status":"unreleased"}"#
        ));
        assert!(j.contains(
            r#"{"board":"rak3112","role":"repeater","bin":"rak3112_repeater","shipped":true,"release":true}"#
        ));
        assert!(j.contains(r#""role":"room-server""#));
        assert_eq!(j.matches(r#"{"board":"#).count(), IMAGES.len());
        assert_eq!(j.matches(r#"{"name":"#).count(), table::Board::ALL.len());
        // Balanced brackets, so the hand-written document is well formed.
        assert_eq!(j.matches('{').count(), j.matches('}').count());
        assert_eq!(j.matches('[').count(), j.matches(']').count());
    }

    #[test]
    fn list_json_shows_the_tbeam_1w_released_with_ten_released_images() {
        let j = list_json();
        assert!(j.contains(
            r#"{"name":"lilygo-tbeam-1w","alias":"tbeam1w","title":"LilyGo T-Beam 1W","chip":"esp32s3","status":"released"}"#
        ));
        assert_eq!(j.matches(r#"{"board":"lilygo-tbeam-1w","#).count(), 10);
    }

    #[test]
    fn list_json_shows_the_station_g2_and_the_supreme_untested() {
        let j = list_json();
        for (name, alias, title, images) in [
            ("station-g2", "g2", "B&Q Station G2", 9),
            (
                "lilygo-tbeam-supreme",
                "tbeams3",
                "LilyGo T-Beam Supreme",
                6,
            ),
        ] {
            assert!(j.contains(&format!(
                r#"{{"name":"{name}","alias":"{alias}","title":"{title}","chip":"esp32s3","status":"untested"}}"#
            )));
            // With the Station G2's ESP-NOW bridge image (released, though no release collects it yet).
            assert_eq!(
                j.matches(&format!(r#"{{"board":"{name}","#)).count(),
                images
            );
        }
    }

    #[test]
    fn list_json_shows_the_heltec_boards_untested_with_six_released_images() {
        let j = list_json();
        for (name, alias, title) in [
            ("heltec-v3", "hv3", "Heltec WiFi LoRa 32 V3"),
            ("heltec-v4", "hv4", "Heltec WiFi LoRa 32 V4"),
            ("heltec-v4r8", "hv4r8", "Heltec WiFi LoRa 32 V4-R8"),
        ] {
            assert!(j.contains(&format!(
                r#"{{"name":"{name}","alias":"{alias}","title":"{title}","chip":"esp32s3","status":"untested"}}"#
            )));
            assert_eq!(
                j.matches(&format!(r#"{{"board":"{name}","#)).count(),
                6,
                "{name}"
            );
            // Every one of the six rows is shipped and released.
            assert_eq!(
                j.matches(&format!(r#"{{"board":"{name}","#)).count(),
                j.lines()
                    .flat_map(|l| l.split("},"))
                    .filter(|r| r.contains(&format!(r#""board":"{name}""#))
                        && r.contains(r#""shipped":true,"release":true"#))
                    .count(),
                "{name}"
            );
        }
    }

    #[test]
    fn list_json_shows_the_t1000e_released_with_its_node_images_released() {
        let j = list_json();
        assert!(j.contains(
            r#"{"name":"seeed-t1000e","alias":"t1000e","title":"Seeed T1000-E","chip":"nrf52840","status":"released"}"#
        ));
        for role in ["companion", "repeater"] {
            assert!(j.contains(&format!(
                r#"{{"board":"seeed-t1000e","role":"{role}","bin":"seeed_t1000e_{role}","shipped":true,"release":true}}"#
            )));
        }
        // The tool images and the bring-up image are never released.
        for (role, bin) in [
            ("maint", "seeed_t1000e_maint"),
            ("wipe", "seeed_t1000e_wipe"),
            ("bringup", "bringup_t1000e"),
        ] {
            assert!(j.contains(&format!(
                r#"{{"board":"seeed-t1000e","role":"{role}","bin":"{bin}","shipped":false,"release":false}}"#
            )));
        }
    }

    #[test]
    fn list_json_shows_the_solar_node_and_the_t114_untested_with_five_released_images() {
        let j = list_json();
        for (name, alias, title, prefix) in [
            (
                "seeed-sensecap-solar",
                "solar-p1",
                "Seeed SenseCAP Solar Node P1",
                "seeed_sensecap_solar",
            ),
            (
                "heltec-t114",
                "t114",
                "Heltec Mesh Node T114",
                "heltec_t114",
            ),
        ] {
            assert!(j.contains(&format!(
                r#"{{"name":"{name}","alias":"{alias}","title":"{title}","chip":"nrf52840","status":"untested"}}"#
            )));
            for role in ["companion", "repeater", "room-server", "sensor", "kiss"] {
                let bin = format!("{prefix}_{}", role.replace('-', "_"));
                assert!(
                    j.contains(&format!(
                        r#"{{"board":"{name}","role":"{role}","bin":"{bin}","shipped":true,"release":true}}"#
                    )),
                    "{bin}"
                );
            }
            // The tool images are never released.
            for role in ["maint", "wipe"] {
                assert!(j.contains(&format!(
                    r#"{{"board":"{name}","role":"{role}","bin":"{prefix}_{role}","shipped":false,"release":false}}"#
                )));
            }
        }
    }

    #[test]
    fn list_json_shows_the_wio_l1_and_the_wismesh_tag_untested_with_five_released_images() {
        let j = list_json();
        for (name, alias, title, prefix) in [
            (
                "seeed-wio-tracker-l1",
                "wio-l1",
                "Seeed Wio Tracker L1",
                "seeed_wio_tracker_l1",
            ),
            (
                "rak-wismesh-tag",
                "wismesh-tag",
                "RAK WisMesh Tag",
                "rak_wismesh_tag",
            ),
        ] {
            assert!(j.contains(&format!(
                r#"{{"name":"{name}","alias":"{alias}","title":"{title}","chip":"nrf52840","status":"untested"}}"#
            )));
            for role in ["companion", "repeater", "room-server", "sensor", "kiss"] {
                let bin = format!("{prefix}_{}", role.replace('-', "_"));
                assert!(
                    j.contains(&format!(
                        r#"{{"board":"{name}","role":"{role}","bin":"{bin}","shipped":true,"release":true}}"#
                    )),
                    "{bin}"
                );
            }
            for role in ["maint", "wipe"] {
                assert!(j.contains(&format!(
                    r#"{{"board":"{name}","role":"{role}","bin":"{prefix}_{role}","shipped":false,"release":false}}"#
                )));
            }
        }
    }

    #[test]
    fn list_json_shows_the_thinknode_m3_untested_with_five_released_images() {
        let j = list_json();
        assert!(j.contains(
            r#"{"name":"elecrow-thinknode-m3","alias":"m3","title":"Elecrow ThinkNode M3","chip":"nrf52840","status":"untested"}"#
        ));
        for role in ["companion", "repeater", "room-server", "sensor", "kiss"] {
            let bin = format!("elecrow_thinknode_m3_{}", role.replace('-', "_"));
            assert!(
                j.contains(&format!(
                    r#"{{"board":"elecrow-thinknode-m3","role":"{role}","bin":"{bin}","shipped":true,"release":true}}"#
                )),
                "{bin}"
            );
        }
        for role in ["maint", "wipe"] {
            assert!(j.contains(&format!(
                r#"{{"board":"elecrow-thinknode-m3","role":"{role}","bin":"elecrow_thinknode_m3_{role}","shipped":false,"release":false}}"#
            )));
        }
    }

    #[test]
    fn list_json_shows_the_thinknode_m1_and_the_techo_lite_untested_with_five_released_images() {
        let j = list_json();
        for (name, alias, title, prefix) in [
            (
                "elecrow-thinknode-m1",
                "m1",
                "Elecrow ThinkNode M1",
                "elecrow_thinknode_m1",
            ),
            (
                "lilygo-techo-lite",
                "techo-lite",
                "LilyGo T-Echo Lite",
                "lilygo_techo_lite",
            ),
        ] {
            assert!(j.contains(&format!(
                r#"{{"name":"{name}","alias":"{alias}","title":"{title}","chip":"nrf52840","status":"untested"}}"#
            )));
            for (role, node) in [
                ("companion", true),
                ("repeater", true),
                ("room-server", true),
                ("sensor", true),
                ("kiss", true),
                ("maint", false),
                ("wipe", false),
            ] {
                let bin = format!("{prefix}_{}", role.replace('-', "_"));
                assert!(
                    j.contains(&format!(
                        r#"{{"board":"{name}","role":"{role}","bin":"{bin}","shipped":{node},"release":{node}}}"#
                    )),
                    "{bin}"
                );
            }
        }
    }

    #[test]
    fn board_status_matches_the_web_flasher() {
        for b in table::Board::ALL {
            assert_eq!(
                em_web::board_status(b.name()),
                Some(b.status().name()),
                "{b:?}"
            );
        }
        assert_eq!(em_web::BOARD_STATUS.len(), table::Board::ALL.len());
    }

    #[test]
    fn plan_all_is_the_shipped_set_in_order() {
        let steps = plan(&[], &[]).unwrap();
        assert_eq!(steps.len(), 66 + 28 + 7 + 7 + 21 + 18 + 10 + 9 + 6);
        assert_eq!(steps[0].0.bin, "xiao_nrf52840_repeater");
        assert!(
            steps[..66]
                .iter()
                .all(|(i, d)| i.chip == Chip::Nrf52840 && i.shipped && !d)
        );
        assert_eq!(steps[17].0.bin, "xiao_nrf52840_repeater_bridge_rs232");
        assert_eq!(steps[18].0.bin, "rak3401_1w_repeater_bridge_rs232");
        // The RAK4631 images (released) and the Heltec T096 images (released)
        // follow, then the tool images.
        assert_eq!(steps[19].0.bin, "rak4631_companion");
        assert_eq!(steps[23].0.bin, "rak4631_kiss");
        assert!(steps[19..24].iter().all(|(i, _)| i.shipped && i.release));
        assert_eq!(steps[24].0.bin, "heltec_t096_companion");
        assert_eq!(steps[28].0.bin, "heltec_t096_kiss");
        assert!(steps[24..29].iter().all(|(i, _)| i.shipped && i.release));
        // The Seeed T1000-E images (released) come after them.
        assert_eq!(steps[29].0.bin, "seeed_t1000e_companion");
        assert_eq!(steps[30].0.bin, "seeed_t1000e_repeater");
        assert!(steps[29..31].iter().all(|(i, _)| i.shipped && i.release));
        // The SenseCAP Solar Node, Heltec T114, Wio Tracker L1 and WisMesh Tag images (released,
        // marked untested) come after them.
        assert_eq!(steps[31].0.bin, "seeed_sensecap_solar_companion");
        assert_eq!(steps[35].0.bin, "seeed_sensecap_solar_kiss");
        assert_eq!(steps[36].0.bin, "heltec_t114_companion");
        assert_eq!(steps[40].0.bin, "heltec_t114_kiss");
        assert_eq!(steps[41].0.bin, "seeed_wio_tracker_l1_companion");
        assert_eq!(steps[45].0.bin, "seeed_wio_tracker_l1_kiss");
        assert_eq!(steps[46].0.bin, "rak_wismesh_tag_companion");
        assert_eq!(steps[50].0.bin, "rak_wismesh_tag_kiss");
        // The ThinkNode M3's images (released, marked untested) follow them.
        assert_eq!(steps[51].0.bin, "elecrow_thinknode_m3_companion");
        assert_eq!(steps[55].0.bin, "elecrow_thinknode_m3_kiss");
        // The ThinkNode M1's and the T-Echo Lite's (released, marked untested) come last.
        assert_eq!(steps[56].0.bin, "elecrow_thinknode_m1_companion");
        assert_eq!(steps[60].0.bin, "elecrow_thinknode_m1_kiss");
        assert_eq!(steps[61].0.bin, "lilygo_techo_lite_companion");
        assert_eq!(steps[65].0.bin, "lilygo_techo_lite_kiss");
        assert!(steps[31..66].iter().all(|(i, _)| i.shipped && i.release));
        // The fourteen maint and the fourteen wipe tool images follow the shipped nRF52840 images.
        assert!(
            steps[66..80]
                .iter()
                .all(|(i, d)| i.chip == Chip::Nrf52840 && i.role == table::Role::Maint && !d)
        );
        assert!(
            steps[80..94]
                .iter()
                .all(|(i, d)| i.chip == Chip::Nrf52840 && i.role == table::Role::Wipe && !d)
        );
        assert!(
            steps[94..101]
                .iter()
                .all(|(i, d)| i.chip == Chip::Nrf54l15 && !d)
        );
        assert!(steps[101..108].iter().all(|(_, d)| *d));
        // The ESP32-S3 images come last, XIAO first.
        assert!(
            steps[108..]
                .iter()
                .all(|(i, d)| i.chip == Chip::Esp32s3 && !d)
        );
        assert_eq!(steps[108].0.bin, "xiao_esp32s3_companion");
        assert_eq!(steps[113].0.bin, "xiao_esp32s3_observer");
        assert_eq!(steps[114].0.bin, "xiao_esp32s3_repeater_uplink");
        assert_eq!(steps[115].0.bin, "xiao_esp32s3_room_server_uplink");
        assert_eq!(steps[116].0.bin, "xiao_esp32s3_repeater_bridge_rs232");
        assert_eq!(steps[117].0.bin, "xiao_esp32s3_repeater_bridge_espnow");
        assert_eq!(steps[122].0.bin, "rak3112_kiss");
        assert_eq!(steps[123].0.bin, "rak3112_observer");
        assert_eq!(steps[127].0.bin, "rak3112_repeater_bridge_espnow");
        // The three Heltec WiFi LoRa 32 boards follow with six images each, then the T-Deck.
        assert_eq!(steps[128].0.bin, "heltec_v3_companion");
        assert_eq!(steps[133].0.bin, "heltec_v3_observer");
        assert_eq!(steps[134].0.bin, "heltec_v4_companion");
        assert_eq!(steps[140].0.bin, "heltec_v4r8_companion");
        assert_eq!(steps[145].0.bin, "heltec_v4r8_observer");
        // The T-Beam 1W follows with the RAK3112's ten images, then the T-Deck.
        assert_eq!(steps[146].0.bin, "lilygo_tbeam_1w_companion");
        assert_eq!(steps[155].0.bin, "lilygo_tbeam_1w_repeater_bridge_espnow");
        // The Station G2's nine images and the T-Beam Supreme's six.
        assert_eq!(steps[156].0.bin, "station_g2_companion");
        assert_eq!(steps[164].0.bin, "station_g2_repeater_bridge_espnow");
        assert_eq!(steps[165].0.bin, "lilygo_tbeam_supreme_companion");
        assert_eq!(steps[170].0.bin, "lilygo_tbeam_supreme_observer");
        assert_eq!(steps[171].0.bin, "lilygo_tdeck_companion");
    }

    #[test]
    fn plan_adds_debug_images() {
        let extras = [
            table::find(Board::Xiao54, Role::P256Selftest).unwrap(),
            table::find(Board::HeltecT1, Role::P256Selftest).unwrap(),
            table::find(Board::Xiao54, Role::Bringup).unwrap(),
        ];
        let steps = plan(&extras, &[]).unwrap();
        assert_eq!(steps.len(), 66 + 28 + 1 + 7 + 7 + 2 + 21 + 18 + 10 + 9 + 6);
        assert_eq!(steps[94].0.bin, "p256_selftest");
        assert_eq!(steps[94].0.chip, Chip::Nrf52840);
        let tail: Vec<_> = steps[109..111].iter().map(|(i, d)| (i.bin, *d)).collect();
        assert_eq!(tail, [("bringup_nrf54", true), ("p256_selftest", true)]);
    }

    #[test]
    fn only_filters_by_bin_name() {
        let only = vec![
            "rak3401_1w_companion".to_string(),
            "xiao_nrf54l15_kiss".to_string(),
        ];
        let steps = plan(&[], &only).unwrap();
        let got: Vec<_> = steps.iter().map(|(i, d)| (i.bin, *d)).collect();
        assert_eq!(
            got,
            [
                ("rak3401_1w_companion", false),
                ("xiao_nrf54l15_kiss", false),
                ("xiao_nrf54l15_kiss", true)
            ]
        );
        let err = plan(&[], &["nothing".to_string()]).unwrap_err().to_string();
        assert!(
            err.contains("nothing") && err.contains("not an image"),
            "{err}"
        );
    }

    #[test]
    fn only_with_no_match_is_an_error() {
        // A known debug-only image without its flag leaves nothing to build.
        let only = vec!["bringup".to_string()];
        let err = plan(&[], &only).unwrap_err().to_string();
        assert!(err.contains("matches nothing"), "{err}");
        let bring = table::find(Board::Xiao, Role::Bringup).unwrap();
        assert_eq!(plan(&[bring], &only).unwrap().len(), 1);
    }

    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct Full;

    impl Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::StorageFull.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_closed_pipe_is_success() {
        assert!(write_text(Closed, &list_text()).is_ok());
        assert!(write_text(Full, "x").is_err());
        let mut buf = Vec::new();
        write_text(&mut buf, "abc").unwrap();
        assert_eq!(buf, b"abc");
        assert_eq!(list_text().lines().count(), IMAGES.len() + 1);
    }

    #[test]
    fn without_a_terminal_the_serial_stays_as_given() {
        // `cargo test` has no terminal on stdin, so the picker is skipped.
        assert!(!pick::interactive());
        let mut s = None;
        pick_serial(Board::Xiao, "flash", &mut s).unwrap();
        assert_eq!(s, None);
        let mut s = Some("X".to_owned());
        pick_serial(Board::Xiao, "flash", &mut s).unwrap();
        assert_eq!(s.as_deref(), Some("X"));
        for sub in ["backup", "restore", "recover"] {
            let mut c = backup::args::parse(sub, ["xiao", "/d"].map(String::from)).unwrap();
            pick_backup(&mut c).unwrap();
            assert_eq!(c.serial(), None, "{sub}");
            let mut c =
                backup::args::parse(sub, ["xiao", "/d", "--serial", "ABCD"].map(String::from))
                    .unwrap();
            pick_backup(&mut c).unwrap();
            assert_eq!(c.serial(), Some("ABCD"), "{sub}");
        }
    }

    #[test]
    fn epoch_check() {
        assert!(check_epoch(None).is_ok());
        assert!(check_epoch(Some("1790000000")).is_ok());
        assert!(check_epoch(Some("")).is_err());
        assert!(check_epoch(Some("yesterday")).is_err());
        assert!(check_epoch(Some("-5")).is_err());
    }

    #[test]
    fn the_images_and_this_program_have_one_release_tag() {
        let rc = Some("v1.19.0.1-rc.8");
        assert!(check_release_tag(None, None).is_ok());
        assert!(check_release_tag(Some(""), None).is_ok());
        assert!(check_release_tag(rc, rc).is_ok());
        for (value, built) in [
            (rc, None),
            (None, rc),
            (Some(""), rc),
            (Some("v1.19.0.1-rc.9"), rc),
            (Some("v1.19.0.1"), rc),
        ] {
            let why = check_release_tag(value, built).unwrap_err().to_string();
            assert!(why.contains("build xtask again"), "{why}");
        }
        let why = check_release_tag(rc, None).unwrap_err().to_string();
        assert!(
            why.contains("says `v1.19.0.1-rc.8`") && why.contains("built for no tag"),
            "{why}"
        );
    }
}
