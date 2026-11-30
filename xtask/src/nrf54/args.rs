//! Argument parsing of `cargo xtask nrf54 ...`.

use std::path::PathBuf;

use crate::table::{Chip, Image};

/// What `recover` restores besides `/lfs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverImage {
    /// Nothing: the user flashes an image afterwards.
    None,
    /// `full.bin`, the raw dump of the whole RRAM window.
    Full,
    /// `stock.hex`, which must be listed in the manifest.
    StockHex,
}

/// What `flash` flashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlashTarget {
    /// An ELF given by path.
    Elf(PathBuf),
    /// An image built in `fw-nrf/out`.
    Image(&'static Image, bool),
}

/// A parsed `nrf54` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Nrf54Command {
    /// Read the RRAM windows into a new directory.
    Backup(PathBuf),
    /// Flash an ELF.
    Flash(FlashTarget),
    /// Put the backup's `full.bin` back, no whole-chip erase.
    Restore(PathBuf),
    /// Erase the chip and restore from a backup.
    Recover(PathBuf, RecoverImage),
}

const RECOVER_USAGE: &str =
    "usage: cargo xtask nrf54 recover --backup <dir> [--restore-full | --stock-hex]";

/// Parses the arguments after `nrf54`.
pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<Nrf54Command, String> {
    let mut it = args.into_iter();
    let sub = it
        .next()
        .ok_or("nrf54 needs backup, flash, restore or recover")?;
    match sub.as_str() {
        "backup" => one_dir(it, "usage: cargo xtask nrf54 backup <dir>").map(Nrf54Command::Backup),
        "restore" => {
            one_dir(it, "usage: cargo xtask nrf54 restore <backup-dir>").map(Nrf54Command::Restore)
        }
        "flash" => parse_flash(it),
        "recover" => parse_recover(it),
        other => Err(format!(
            "unknown nrf54 command `{other}` (backup, flash, restore, recover)"
        )),
    }
}

fn one_dir(it: impl Iterator<Item = String>, usage: &str) -> Result<PathBuf, String> {
    let v: Vec<String> = it.collect();
    let [dir] = v.as_slice() else {
        return Err(usage.into());
    };
    if dir.starts_with('-') {
        return Err("directory must not start with '-'".into());
    }
    Ok(PathBuf::from(dir))
}

fn parse_flash(it: impl Iterator<Item = String>) -> Result<Nrf54Command, String> {
    let (mut dev, mut positional) = (false, Vec::new());
    for a in it {
        match a.as_str() {
            "--dev" => dev = true,
            s if s.starts_with("--") => return Err(format!("unknown option `{s}`")),
            _ => positional.push(a),
        }
    }
    match positional.as_slice() {
        [elf] => {
            if dev {
                return Err("--dev goes with <board> <role>, not with an ELF path".into());
            }
            if elf.starts_with('-') {
                return Err("file name must not start with '-'".into());
            }
            Ok(Nrf54Command::Flash(FlashTarget::Elf(PathBuf::from(elf))))
        }
        [board, role] => {
            let image = crate::cli::image_for(board, role)?;
            if image.chip != Chip::Nrf54l15 {
                return Err(format!(
                    "{} is not an nRF54L15 image; `nrf54 flash` only flashes the nRF54L15",
                    image.bin
                ));
            }
            Ok(Nrf54Command::Flash(FlashTarget::Image(image, dev)))
        }
        _ => Err("usage: cargo xtask nrf54 flash <elf> | <board> <role> [--dev]".into()),
    }
}

fn parse_recover(mut it: impl Iterator<Item = String>) -> Result<Nrf54Command, String> {
    let (mut dir, mut full, mut hex) = (None, false, false);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--backup" => dir = Some(it.next().ok_or("--backup needs a directory")?),
            "--restore-full" => full = true,
            "--stock-hex" => hex = true,
            _ => return Err(RECOVER_USAGE.into()),
        }
    }
    let dir = dir.ok_or(RECOVER_USAGE)?;
    if full && hex {
        return Err("--restore-full and --stock-hex are exclusive".into());
    }
    if dir.starts_with('-') {
        return Err("directory must not start with '-'".into());
    }
    let image = match (full, hex) {
        (true, _) => RecoverImage::Full,
        (_, true) => RecoverImage::StockHex,
        _ => RecoverImage::None,
    };
    Ok(Nrf54Command::Recover(PathBuf::from(dir), image))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Nrf54Command, String> {
        parse(s.split_whitespace().map(String::from))
    }

    #[test]
    fn backup_and_restore_take_one_directory() {
        assert_eq!(p("backup /b/x"), Ok(Nrf54Command::Backup("/b/x".into())));
        assert_eq!(p("restore /b/x"), Ok(Nrf54Command::Restore("/b/x".into())));
        for s in ["backup", "backup a b", "restore", "restore a b"] {
            assert!(p(s).unwrap_err().starts_with("usage:"), "{s}");
        }
        assert!(
            p("backup -x")
                .unwrap_err()
                .contains("must not start with '-'")
        );
        assert!(
            p("restore --dev")
                .unwrap_err()
                .contains("must not start with '-'")
        );
    }

    #[test]
    fn flash_takes_an_elf_or_a_board_and_role() {
        assert_eq!(
            p("flash out/a.elf"),
            Ok(Nrf54Command::Flash(FlashTarget::Elf("out/a.elf".into())))
        );
        let Ok(Nrf54Command::Flash(FlashTarget::Image(i, dev))) = p("flash xiao54 companion --dev")
        else {
            panic!("parse failed")
        };
        assert_eq!((i.bin, dev), ("xiao_nrf54l15_companion", true));
        let Ok(Nrf54Command::Flash(FlashTarget::Image(_, dev))) = p("flash xiao54 kiss") else {
            panic!("parse failed")
        };
        assert!(!dev);
    }

    #[test]
    fn flash_refusals() {
        assert!(p("flash").unwrap_err().starts_with("usage:"));
        assert!(p("flash a b c").unwrap_err().starts_with("usage:"));
        assert!(
            p("flash -x.elf")
                .unwrap_err()
                .contains("must not start with '-'")
        );
        assert!(p("flash a.elf --dev").unwrap_err().contains("--dev"));
        assert!(
            p("flash a.elf --serial")
                .unwrap_err()
                .contains("unknown option")
        );
        assert!(
            p("flash rak companion")
                .unwrap_err()
                .contains("not an nRF54L15")
        );
        assert!(
            p("flash bogus companion")
                .unwrap_err()
                .contains("unknown board")
        );
        assert!(
            p("flash xiao54 bogus")
                .unwrap_err()
                .contains("unknown role")
        );
    }

    #[test]
    fn recover_options() {
        let r = |s: &str| p(s).unwrap();
        assert_eq!(
            r("recover --backup d"),
            Nrf54Command::Recover("d".into(), RecoverImage::None)
        );
        assert_eq!(
            r("recover --stock-hex --backup d"),
            Nrf54Command::Recover("d".into(), RecoverImage::StockHex)
        );
        assert_eq!(
            r("recover --backup d --restore-full"),
            Nrf54Command::Recover("d".into(), RecoverImage::Full)
        );
        assert!(
            p("recover --backup d --restore-full --stock-hex")
                .unwrap_err()
                .contains("exclusive")
        );
        assert!(p("recover").unwrap_err().starts_with("usage:"));
        assert!(
            p("recover --backup")
                .unwrap_err()
                .contains("needs a directory")
        );
        assert!(p("recover --backup d x").unwrap_err().starts_with("usage:"));
        assert!(
            p("recover --backup -d")
                .unwrap_err()
                .contains("must not start with '-'")
        );
    }

    #[test]
    fn unknown_subcommand() {
        assert!(p("").is_err());
        assert!(p("erase").unwrap_err().contains("erase"));
    }
}
