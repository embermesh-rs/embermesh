//! Builds the images that `flash`, `backup`, `restore` and `recover` need and that are not built
//! yet, before any board is touched.
//!
//! An image that is there is used if it reports the version that a build would give it now
//! ([`FIRMWARE_VERSION`]); its version and age are printed, because it does not follow the source
//! tree. One of another version is built again: it may be left from a build for a release tag
//! (`EM_RELEASE_TAG`), and a node must not show a release's number for a plain build.
//! `flash --build` always builds.

use std::path::Path;
use std::time::{Duration, SystemTime};

use embermesh::version::FIRMWARE_VERSION;

use crate::backup::args::BackupCommand;
use crate::backup::nrf52::{self, AppPlan, uf2};
use crate::cli::{BuildArgs, FlashArgs, Selection};
use crate::flash::{image_path, precheck};
use crate::table::{self, Board, Chip, Image, Role};
use crate::{Error, Result};

/// Builds one image; `crate::build` outside the tests.
pub type Builder<'a> = &'a mut dyn FnMut(&BuildArgs) -> Result<()>;

/// Makes sure the image of `flash <board> <role>` exists and is of this version.
///
/// `key_set` says whether the build would find an OTA public key; it is asked only when an ESP32-S3
/// image that is missing or of another version is about to be built. Without a key an ESP32-S3
/// image accepts unsigned updates from anyone in range, so it is only built when the user asked
/// with `--build`.
///
/// # Errors
///
/// A refusal of `flash` that does not depend on the board, an ESP32-S3 image to build without a
/// key, an image that cannot be read, or a failed build.
pub fn for_flash(
    root: &Path,
    args: &FlashArgs,
    key_set: &dyn Fn() -> Result<bool>,
    build: Builder<'_>,
) -> Result<()> {
    precheck(args)?;
    let path = image_path(root, args);
    let why = if args.build {
        None
    } else {
        let Some(why) = why_build(&path, args.image, "add --build to rebuild it")? else {
            return Ok(());
        };
        if args.image.chip == Chip::Esp32s3 && !key_set()? {
            return Err(Error::from(format!(
                "{why}, and {} is not set: an image built now would accept unsigned OTA \
                 updates from anyone in range. Set {} to your key's public half (docs/ota.md), or \
                 add --build to build it without a key",
                crate::ota::PUBKEY_ENV,
                crate::ota::PUBKEY_ENV
            )));
        }
        Some(why)
    };
    let wanted = BuildArgs {
        dmg_test: args.dmg_test,
        crypto_v2: args.crypto_v2,
        settings_probe: args.settings_probe,
        ota_bench: args.ota_bench,
        lua_bench: args.lua_bench,
        ext_probe: args.ext_probe,
        ..plain(args.image, args.dev)
    };
    run(&path, why.as_deref(), &wanted, build)
}

/// Makes sure the images of a `backup`, `restore` or `recover` exist: on nRF52840 the `maint`
/// tool image, and the image of `--app <role>`, which must be of this version. The other chips
/// need none.
///
/// # Errors
///
/// Arguments the command would refuse whatever the board says, an image that cannot be read, or a
/// failed build.
pub fn for_backup(root: &Path, cmd: &BackupCommand, build: Builder<'_>) -> Result<()> {
    let board = cmd.board();
    if !is_nrf52(board) {
        return Ok(());
    }
    nrf52::check_args(cmd)?;
    let app = match cmd {
        BackupCommand::Restore { opts, .. } => match AppPlan::from_opts(opts)? {
            AppPlan::Role(role) => Some(role),
            _ => None,
        },
        _ => None,
    };
    for_maint(root, board, build)?;
    app.map_or(Ok(()), |role| nrf52_image(root, board, role, build))
}

/// Makes sure the `maint` tool image of an nRF52840 `board` exists; does nothing for other chips.
///
/// # Errors
///
/// An image that cannot be read, or a failed build.
pub fn for_maint(root: &Path, board: Board, build: Builder<'_>) -> Result<()> {
    if is_nrf52(board) {
        nrf52_image(root, board, Role::Maint, build)
    } else {
        Ok(())
    }
}

fn is_nrf52(board: Board) -> bool {
    table::find(board, Role::Maint).is_some_and(|i| i.chip == Chip::Nrf52840)
}

fn nrf52_image(root: &Path, board: Board, role: Role, build: Builder<'_>) -> Result<()> {
    // A role the board has no image for is refused by the command itself, with its own message.
    let Some(img) = table::find(board, role) else {
        return Ok(());
    };
    let path = root
        .join("fw-nrf/out")
        .join(format!("{}.uf2", img.stem(false)));
    let hint = format!("`cargo xtask build {board} {role}` rebuilds it");
    match why_build(&path, img, &hint)? {
        Some(why) => run(&path, Some(&why), &plain(img, false), build),
        None => Ok(()),
    }
}

/// The arguments of a plain `build <board> <role>`.
fn plain(img: &'static Image, dev: bool) -> BuildArgs {
    BuildArgs {
        selection: Selection::One(img, dev),
        extras: Vec::new(),
        target_kib: None,
        fail_kib: None,
        no_esp: false,
        dmg_test: false,
        crypto_v2: false,
        settings_probe: false,
        ota_bench: false,
        lua_bench: false,
        ext_probe: false,
        rx_fix_8b5: false,
    }
}

/// Builds the image at `path`; `why` is what [`why_build`] found, `None` when the user asked.
fn run(path: &Path, why: Option<&str>, args: &BuildArgs, build: Builder<'_>) -> Result<()> {
    match why {
        None => eprintln!("building {}", path.display()),
        Some(why) if path.is_file() => eprintln!("{why}: building it again"),
        Some(why) => eprintln!("{why}: building it first"),
    }
    // The build puts the file there only after its last check, so what a failed or interrupted
    // build leaves is never found by a later run.
    build(args).map_err(|e| {
        Error::from(format!(
            "the build failed, so the board was not touched: {e}"
        ))
    })?;
    if path.is_file() {
        Ok(())
    } else {
        Err(Error::from(format!(
            "the build wrote no {}; the board was not touched",
            path.display()
        )))
    }
}

/// Why the image `img` at `path` must be built before it is used, or `None` when the one that is
/// there will do; then its version, its age and `hint` are printed.
fn why_build(path: &Path, img: &Image, hint: &str) -> Result<Option<String>> {
    let file = path.display();
    if !path.is_file() {
        return Ok(Some(format!("{file} not found")));
    }
    let bytes = std::fs::read(path).map_err(|e| Error::from(format!("{file}: {e}")))?;
    let version = match (reported_version(img, &bytes), img.role) {
        (Some(v), _) if v == FIRMWARE_VERSION => format!(" ({v})"),
        (Some(v), _) => return Ok(Some(format!("{file} reports {v}, not {FIRMWARE_VERSION}"))),
        // The tool and bring-up images are not nodes, and hold no version.
        (None, role) if role.is_tool() || role.is_dev() => String::new(),
        (None, _) => return Ok(Some(format!("{file} reports no EmberMesh version"))),
    };
    let age = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map_or_else(String::new, |d| format!(", built {} ago", age_text(d)));
    eprintln!("using {file}{version}{age}; {hint}");
    Ok(None)
}

/// The version that the built image `img` reports (`EmberMesh v1.19.0.1-rc.8`), read from `file`,
/// its UF2 or ELF file. `None` if it holds none, or is damaged.
fn reported_version(img: &Image, file: &[u8]) -> Option<String> {
    if img.chip == Chip::Nrf52840 {
        // The text can lie across two blocks of the UF2.
        let app = uf2::app_from_current(file, img.base, uf2::APP_LIMIT, false).ok()?;
        version_text(&app.bytes)
    } else {
        version_text(file)
    }
}

/// The first text of the form of [`FIRMWARE_VERSION`] in `image`. Older images have no NUL after
/// it, so it ends where the version does.
fn version_text(image: &[u8]) -> Option<String> {
    const NAME: &[u8] = b"EmberMesh v";
    const CANDIDATE: &[u8] = b"-rc.";
    let number = |b: &[u8]| {
        b.iter()
            .take_while(|c| c.is_ascii_digit() || **c == b'.')
            .count()
    };
    let starts = image.windows(NAME.len()).enumerate();
    starts.filter(|(_, w)| *w == NAME).find_map(|(at, _)| {
        let text = &image[at..];
        let mut len = NAME.len() + number(&text[NAME.len()..]);
        if len == NAME.len() {
            return None; // another text that starts the same
        }
        if let Some(n) = text[len..].strip_prefix(CANDIDATE).map(number)
            && n > 0
        {
            len += CANDIDATE.len() + n;
        }
        String::from_utf8(text[..len].to_vec()).ok()
    })
}

/// A rough age: the largest whole unit.
fn age_text(d: Duration) -> String {
    let minutes = d.as_secs() / 60;
    let (n, unit) = match minutes {
        0 => return "less than a minute".to_owned(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    use crate::cli::{Command, parse};

    /// A directory of its own, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let d = std::env::temp_dir().join(format!("xtask-ab-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            Scratch(d)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cmd(s: &str) -> Command {
        parse(s.split_whitespace().map(str::to_owned)).unwrap()
    }

    fn flash_args(s: &str) -> FlashArgs {
        match cmd(s) {
            Command::Flash(a) => a,
            other => panic!("{other:?}"),
        }
    }

    fn backup_cmd(s: &str) -> BackupCommand {
        match cmd(s) {
            Command::Backup(c) => c,
            other => panic!("{other:?}"),
        }
    }

    /// Writes a file to `path` that is an image of `img` as far as this module reads it, with
    /// `text` in it: across two blocks of a UF2, and with another string right behind it.
    fn write_image(path: &Path, img: &Image, text: &str) {
        let mut bytes = vec![0xA5; uf2::PAYLOAD - 5];
        bytes.extend_from_slice(b"EmberMesh vault\0");
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"fw_nrf\0");
        if img.chip == Chip::Nrf52840 {
            bytes.drain(..16); // the text, not the decoy, lies across the blocks
            bytes.resize(bytes.len().next_multiple_of(uf2::PAYLOAD), 0xFF);
            let blocks: Vec<_> = (img.base..)
                .step_by(uf2::PAYLOAD)
                .zip(bytes.as_chunks().0.iter().copied())
                .collect();
            bytes = uf2::encode(&blocks, uf2::FAMILY);
        }
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    /// Versions other than the one a build has now, with or without `EM_RELEASE_TAG`.
    fn other_versions() -> Vec<String> {
        use embermesh::version::{EMBERMESH_REVISION, MESHCORE_BASE};
        let plain = format!("EmberMesh v{MESHCORE_BASE}.{EMBERMESH_REVISION}");
        let mut v = vec![
            "EmberMesh v0.9.0.1".to_owned(),
            format!("{plain}-rc.8"),
            format!("{plain}-rc.80"),
            plain,
        ];
        v.retain(|v| v != FIRMWARE_VERSION);
        v
    }

    /// Runs `for_flash` with a builder that writes an image of this version; returns the result
    /// and what was built.
    fn flash_run(root: &Path, line: &str, key: bool) -> (Result<()>, Vec<BuildArgs>) {
        let args = flash_args(line);
        let mut built = Vec::new();
        let r = for_flash(root, &args, &|| Ok(key), &mut |b| {
            write_image(&image_path(root, &args), args.image, FIRMWARE_VERSION);
            built.push(BuildArgs {
                extras: Vec::new(),
                selection: match &b.selection {
                    Selection::One(i, d) => Selection::One(i, *d),
                    Selection::All => Selection::All,
                },
                ..*b
            });
            Ok(())
        });
        (r, built)
    }

    #[test]
    fn a_missing_image_is_built_and_an_existing_one_is_kept() {
        for (line, file) in [
            (
                "flash t1 companion --serial ABC123",
                "fw-nrf/out/heltec_t1_companion.uf2",
            ),
            (
                "flash t1 companion --crypto-v2 --serial ABC123",
                "fw-nrf/out/heltec_t1_companion-cryptov2.uf2",
            ),
            (
                "flash xiao54 companion --dev",
                "fw-nrf/out/xiao_nrf54l15_companion-dev.elf",
            ),
            (
                "flash xiaos3 repeater --serial AA:BB:CC:DD:EE:FF",
                "fw-esp/out/xiao_esp32s3_repeater.elf",
            ),
            (
                "flash tdeck companion --lua-bench --serial AA:BB:CC:DD:EE:FF",
                "fw-esp/out/lilygo_tdeck_companion-lua-bench.elf",
            ),
            (
                "flash xiao repeater --ext-probe --serial ABC123",
                "fw-nrf/out/xiao_nrf52840_repeater-ext-probe.uf2",
            ),
            (
                "flash xiao54 repeater --ext-probe",
                "fw-nrf/out/xiao_nrf54l15_repeater-ext-probe.elf",
            ),
            (
                "flash xiaos3 repeater --ext-probe --serial AA:BB:CC:DD:EE:FF",
                "fw-esp/out/xiao_esp32s3_repeater-ext-probe.elf",
            ),
        ] {
            let dir = Scratch::new();
            let args = flash_args(line);
            assert_eq!(image_path(&dir.0, &args), dir.0.join(file));
            let (r, built) = flash_run(&dir.0, line, true);
            r.unwrap();
            let [b] = built.as_slice() else {
                panic!("{line}: {built:?}")
            };
            assert_eq!(b.selection, Selection::One(args.image, args.dev));
            assert_eq!(b.crypto_v2, args.crypto_v2);
            assert_eq!(b.lua_bench, args.lua_bench);
            assert_eq!(b.ext_probe, args.ext_probe);
            // Now it is there.
            let (r, built) = flash_run(&dir.0, line, true);
            r.unwrap();
            assert!(built.is_empty(), "{line}");
            // --build builds it all the same.
            let (r, built) = flash_run(&dir.0, &format!("{line} --build"), true);
            r.unwrap();
            assert_eq!(built.len(), 1, "{line}");
        }
    }

    #[test]
    fn an_image_of_another_version_is_built_again() {
        for line in [
            "flash t1 companion --serial ABC123",
            "flash xiao54 companion --dev",
            "flash xiaos3 repeater --serial AA:BB:CC:DD:EE:FF",
        ] {
            let args = flash_args(line);
            // The last one is a node image without a version.
            for old in other_versions().iter().map(String::as_str).chain([""]) {
                let dir = Scratch::new();
                let path = image_path(&dir.0, &args);
                write_image(&path, args.image, old);
                let why = why_build(&path, args.image, "").unwrap().unwrap();
                if old.is_empty() {
                    assert!(why.ends_with("reports no EmberMesh version"), "{why}");
                } else {
                    let said = format!("reports {old}, not {FIRMWARE_VERSION}");
                    assert!(why.ends_with(&said), "{why}");
                }
                let (r, built) = flash_run(&dir.0, line, true);
                r.unwrap();
                let [b] = built.as_slice() else {
                    panic!("{line}: {old:?}: {built:?}")
                };
                assert_eq!(b.selection, Selection::One(args.image, args.dev));
                // The new one is used.
                let (r, built) = flash_run(&dir.0, line, true);
                r.unwrap();
                assert!(built.is_empty(), "{line}: {old:?}");
            }
        }
    }

    #[test]
    fn an_esp32s3_image_of_another_version_needs_a_key_or_build() {
        let dir = Scratch::new();
        let line = "flash xiaos3 repeater --serial AA:BB:CC:DD:EE:FF";
        let args = flash_args(line);
        let old = &other_versions()[0];
        write_image(&image_path(&dir.0, &args), args.image, old);
        let (r, built) = flash_run(&dir.0, line, false);
        let e = r.unwrap_err().to_string();
        assert!(e.contains(old) && e.contains("unsigned"), "{e}");
        assert!(built.is_empty());
        // One of this version needs no key: nothing is built.
        write_image(&image_path(&dir.0, &args), args.image, FIRMWARE_VERSION);
        let (r, built) = flash_run(&dir.0, line, false);
        r.unwrap();
        assert!(built.is_empty());
    }

    #[test]
    fn a_restore_builds_an_app_of_another_version_again() {
        let cmd = backup_cmd("restore t1 --serial 0123456789ABCDEF d --app repeater");
        let dir = Scratch::new();
        let at = |bin: &str| dir.0.join(format!("fw-nrf/out/{bin}.uf2"));
        let find = |role| table::find(Board::HeltecT1, role).unwrap();
        let (maint, app) = (find(Role::Maint), find(Role::Repeater));
        write_image(&at(maint.bin), maint, "EmberMesh Maint");
        write_image(&at(app.bin), app, &other_versions()[0]);
        let mut built = Vec::new();
        for_backup(&dir.0, &cmd, &mut |b| {
            let Selection::One(img, false) = b.selection else {
                panic!("{b:?}")
            };
            built.push(img.bin);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            built,
            [app.bin],
            "the maint image has no version to compare"
        );
    }

    #[test]
    fn a_version_is_read_whole_and_nothing_after_it() {
        for (image, version) in [
            (&b"..EmberMesh v1.19.0.1\0"[..], Some("EmberMesh v1.19.0.1")),
            (b"EmberMesh v1.19.0.1", Some("EmberMesh v1.19.0.1")),
            (b"EmberMesh v1.19.0.1 (x)", Some("EmberMesh v1.19.0.1")),
            (
                b"EmberMesh v1.19.0.1-rc.10\x009",
                Some("EmberMesh v1.19.0.1-rc.10"),
            ),
            (b"EmberMesh v1.19.0.1-rc.x", Some("EmberMesh v1.19.0.1")),
            (
                b"EmberMesh vault EmberMesh v1.2.3.4",
                Some("EmberMesh v1.2.3.4"),
            ),
            (b"EmberMesh v", None),
            (b"EmberMesh", None),
            (b"", None),
        ] {
            assert_eq!(version_text(image).as_deref(), version);
        }
        // A damaged UF2 has none.
        let img = table::find(Board::HeltecT1, Role::Repeater).unwrap();
        assert_eq!(reported_version(img, FIRMWARE_VERSION.as_bytes()), None);
    }

    #[test]
    fn an_esp32s3_image_without_a_key_needs_build() {
        let dir = Scratch::new();
        let line = "flash xiaos3 repeater --serial AA:BB:CC:DD:EE:FF";
        let (r, built) = flash_run(&dir.0, line, false);
        let e = r.unwrap_err().to_string();
        assert!(e.contains("unsigned") && e.contains("--build"), "{e}");
        assert!(built.is_empty());
        let (r, built) = flash_run(&dir.0, &format!("{line} --build"), false);
        r.unwrap();
        assert_eq!(built.len(), 1);
    }

    #[test]
    fn what_flash_refuses_is_refused_before_a_build() {
        let dir = Scratch::new();
        for line in [
            "flash t1 wipe --serial ABC123 --build",
            "flash xiao54lr companion --build",
            "flash xiao54 companion --serial nope --build",
            "flash t1 companion --serial ../x --build",
            "flash xiaos3 repeater --serial nope --build",
            "flash t1 companion --build",
            "flash xiaos3 repeater --build",
        ] {
            let (r, built) = flash_run(&dir.0, line, true);
            assert!(r.is_err() && built.is_empty(), "{line}");
        }
    }

    #[test]
    fn a_failed_build_is_an_error() {
        let dir = Scratch::new();
        // Also with an older image there: --build must not fall back to it.
        for line in [
            "flash t1 companion --serial ABC123",
            "flash t1 companion --serial ABC123 --build",
        ] {
            let args = flash_args(line);
            if args.build {
                write_image(&image_path(&dir.0, &args), args.image, FIRMWARE_VERSION);
            }
            let e = for_flash(&dir.0, &args, &|| Ok(true), &mut |_| {
                Err(Error::from("boom"))
            })
            .unwrap_err()
            .to_string();
            assert!(e.contains("not touched") && e.contains("boom"), "{e}");
        }
        // A build that reports success but leaves no file.
        let cmd = backup_cmd("backup t1 --serial 0123456789ABCDEF d");
        let e = for_backup(&dir.0, &cmd, &mut |_| Ok(()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("wrote no"), "{e}");
    }

    #[test]
    fn backup_commands_build_what_they_need() {
        const MAINT: &str = "heltec_t1_maint";
        for (line, want) in [
            ("backup t1 --serial 0123456789ABCDEF d", vec![MAINT]),
            ("recover t1 --serial 0123456789ABCDEF d", vec![MAINT]),
            ("restore t1 --serial 0123456789ABCDEF d", vec![MAINT]),
            (
                "restore t1 --serial 0123456789ABCDEF d --app none",
                vec![MAINT],
            ),
            (
                "restore t1 --serial 0123456789ABCDEF d --app repeater",
                vec![MAINT, "heltec_t1_repeater"],
            ),
            // No maint image on the other chips.
            ("backup xiao54 d", vec![]),
            ("backup xiaos3 --serial AA:BB:CC:DD:EE:FF d", vec![]),
        ] {
            let dir = Scratch::new();
            let cmd = backup_cmd(line);
            for want in [want, vec![]] {
                let mut built = Vec::new();
                for_backup(&dir.0, &cmd, &mut |b| {
                    let Selection::One(img, false) = b.selection else {
                        panic!("{b:?}")
                    };
                    // As built: the tool image holds no version.
                    let text = if img.role == Role::Maint {
                        "EmberMesh Maint"
                    } else {
                        FIRMWARE_VERSION
                    };
                    write_image(
                        &dir.0.join(format!("fw-nrf/out/{}.uf2", img.bin)),
                        img,
                        text,
                    );
                    built.push(img.bin);
                    Ok(())
                })
                .unwrap();
                assert_eq!(built, want, "{line}");
            }
        }
        // Refused before anything is built.
        let dir = Scratch::new();
        for line in [
            "restore t1 --serial 0123456789ABCDEF d --app wipe",
            "backup t1 --serial ../x d",
            "backup t1 --serial ABC123 d",
            "restore t1 --serial ../x d",
            "recover t1 --serial ../x d",
            "recover t1 --serial 0123456789ABCDEF d --stock-hex",
            "backup t1 d",
        ] {
            let mut calls = 0;
            let r = for_backup(&dir.0, &backup_cmd(line), &mut |_| {
                calls += 1;
                Ok(())
            });
            assert!(r.is_err() && calls == 0, "{line}");
        }
    }

    #[test]
    fn ages_are_rounded_down() {
        for (s, want) in [
            (59, "less than a minute"),
            (60, "1 minute"),
            (3599, "59 minutes"),
            (3600, "1 hour"),
            (86_399, "23 hours"),
            (200_000, "2 days"),
        ] {
            assert_eq!(age_text(Duration::from_secs(s)), want);
        }
    }
}
