//! Builds the images that `flash`, `backup`, `restore` and `recover` need and that are not built
//! yet, before any board is touched.
//!
//! An image that is there is used as it is: it may be one the user put there on purpose. Its age
//! is printed, because it does not follow the source tree. `flash --build` always builds.

use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::backup::args::BackupCommand;
use crate::backup::nrf52::{self, AppPlan};
use crate::cli::{BuildArgs, FlashArgs, Selection};
use crate::flash::{image_path, precheck};
use crate::table::{self, Board, Chip, Image, Role};
use crate::{Error, Result};

/// Builds one image; `crate::build` outside the tests.
pub type Builder<'a> = &'a mut dyn FnMut(&BuildArgs) -> Result<()>;

/// Makes sure the image of `flash <board> <role>` exists.
///
/// `key_set` says whether the build would find an OTA public key; it is asked only when a missing
/// ESP32-S3 image is about to be built. Without a key an ESP32-S3 image accepts
/// unsigned updates from anyone in range, so it is only built when the user asked with `--build`.
///
/// # Errors
///
/// A refusal of `flash` that does not depend on the board, a missing ESP32-S3 image without a
/// key, or a failed build.
pub fn for_flash(
    root: &Path,
    args: &FlashArgs,
    key_set: &dyn Fn() -> Result<bool>,
    build: Builder<'_>,
) -> Result<()> {
    precheck(args)?;
    let path = image_path(root, args);
    if !args.build {
        if path.is_file() {
            return found(&path, "add --build to rebuild it");
        }
        if args.image.chip == Chip::Esp32s3 && !key_set()? {
            return Err(Error::from(format!(
                "{} not found, and {} is not set: an image built now would accept unsigned OTA \
                 updates from anyone in range. Set {} to your key's public half (docs/ota.md), or \
                 add --build to build it without a key",
                path.display(),
                crate::ota::PUBKEY_ENV,
                crate::ota::PUBKEY_ENV
            )));
        }
    }
    let wanted = BuildArgs {
        dmg_test: args.dmg_test,
        crypto_v2: args.crypto_v2,
        settings_probe: args.settings_probe,
        ota_bench: args.ota_bench,
        lua_bench: args.lua_bench,
        ..plain(args.image, args.dev)
    };
    run(&path, args.build, &wanted, build)
}

/// Makes sure the images of a `backup`, `restore` or `recover` exist: on nRF52840 the `maint`
/// tool image, and the image of `--app <role>`. The other chips need none.
///
/// # Errors
///
/// Arguments the command would refuse whatever the board says, or a failed build.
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
/// A failed build.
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
    if path.is_file() {
        return found(
            &path,
            &format!("`cargo xtask build {board} {role}` rebuilds it"),
        );
    }
    run(&path, false, &plain(img, false), build)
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
    }
}

fn run(path: &Path, asked: bool, args: &BuildArgs, build: Builder<'_>) -> Result<()> {
    if asked {
        eprintln!("building {}", path.display());
    } else {
        eprintln!("{} not found: building it first", path.display());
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

/// Says which existing file is used and how old it is.
fn found(path: &Path, hint: &str) -> Result<()> {
    let age = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map_or_else(String::new, |d| format!(", built {} ago", age_text(d)));
    eprintln!("using {}{age}; {hint}", path.display());
    Ok(())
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

    /// Creates `path` and its directories.
    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }

    /// Runs `for_flash` with a builder that writes the file; returns the result and what was
    /// built.
    fn flash_run(root: &Path, line: &str, key: bool) -> (Result<()>, Vec<BuildArgs>) {
        let args = flash_args(line);
        let mut built = Vec::new();
        let r = for_flash(root, &args, &|| Ok(key), &mut |b| {
            touch(&image_path(root, &args));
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
                touch(&image_path(&dir.0, &args));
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
                    touch(&dir.0.join(format!("fw-nrf/out/{}.uf2", img.bin)));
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
