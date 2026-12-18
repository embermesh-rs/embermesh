//! Argument parsing of `cargo xtask backup | restore | recover`.

use std::path::PathBuf;

use crate::table::Board;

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

/// The options of `restore` that choose the application to put back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreOpts {
    /// `--app backup|none|<role>`.
    pub app: Option<String>,
    /// `--image <file>`.
    pub image: Option<PathBuf>,
    /// `--data-only`.
    pub data_only: bool,
    /// `--safety-backup <dir>`.
    pub safety_backup: Option<PathBuf>,
    /// `--clone-identity`: accept a backup made from another node (two nodes then share one
    /// identity).
    pub clone_identity: bool,
    /// `--allow-unknown-bootloader`: accept a bootloader whose Board-ID this tool does not know.
    pub allow_unknown_bootloader: bool,
}

impl RestoreOpts {
    /// The options that were given, by their command-line names, in usage order.
    pub fn given(&self) -> Vec<&'static str> {
        [
            (self.app.is_some(), "--app"),
            (self.image.is_some(), "--image"),
            (self.data_only, "--data-only"),
            (self.safety_backup.is_some(), "--safety-backup"),
            (self.clone_identity, "--clone-identity"),
            (self.allow_unknown_bootloader, "--allow-unknown-bootloader"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect()
    }
}

/// A parsed `backup`, `restore` or `recover` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupCommand {
    /// Read the board's windows into a new directory.
    Backup {
        board: Board,
        serial: Option<String>,
        /// `--port`: the by-id port of a board behind a USB-UART bridge (the Heltec V3).
        port: Option<PathBuf>,
        dir: PathBuf,
        /// `--allow-unknown-bootloader` (nRF52840).
        allow_unknown_bootloader: bool,
    },
    /// Put a backup back.
    Restore {
        board: Board,
        serial: Option<String>,
        /// `--port` (the Heltec V3).
        port: Option<PathBuf>,
        dir: PathBuf,
        opts: RestoreOpts,
    },
    /// Erase what the board needs erased and restore from a backup.
    Recover {
        board: Board,
        serial: Option<String>,
        /// `--port` (the Heltec V3).
        port: Option<PathBuf>,
        dir: PathBuf,
        image: RecoverImage,
        /// `--clone-identity` (nRF52840 and ESP32-S3).
        clone_identity: bool,
        /// `--allow-unknown-bootloader` (nRF52840).
        allow_unknown_bootloader: bool,
    },
}

impl BackupCommand {
    /// The board the command is about.
    pub fn board(&self) -> Board {
        match self {
            BackupCommand::Backup { board, .. }
            | BackupCommand::Restore { board, .. }
            | BackupCommand::Recover { board, .. } => *board,
        }
    }

    /// The command word, as typed.
    pub fn verb(&self) -> &'static str {
        match self {
            BackupCommand::Backup { .. } => "backup",
            BackupCommand::Restore { .. } => "restore",
            BackupCommand::Recover { .. } => "recover",
        }
    }

    /// The backup directory.
    pub fn dir(&self) -> &std::path::Path {
        match self {
            BackupCommand::Backup { dir, .. }
            | BackupCommand::Restore { dir, .. }
            | BackupCommand::Recover { dir, .. } => dir,
        }
    }

    /// The `--serial` value, if one was given.
    pub fn serial(&self) -> Option<&str> {
        match self {
            BackupCommand::Backup { serial, .. }
            | BackupCommand::Restore { serial, .. }
            | BackupCommand::Recover { serial, .. } => serial.as_deref(),
        }
    }

    /// The `--port` value, if one was given.
    pub fn port(&self) -> Option<&std::path::Path> {
        match self {
            BackupCommand::Backup { port, .. }
            | BackupCommand::Restore { port, .. }
            | BackupCommand::Recover { port, .. } => port.as_deref(),
        }
    }

    /// Sets the `--serial` value.
    pub fn set_serial(&mut self, value: String) {
        match self {
            BackupCommand::Backup { serial, .. }
            | BackupCommand::Restore { serial, .. }
            | BackupCommand::Recover { serial, .. } => *serial = Some(value),
        }
    }
}

/// The words of a command line, split into options and positionals.
struct Words {
    serial: Option<String>,
    port: Option<String>,
    positional: Vec<String>,
    flags: Vec<String>,
    values: Vec<(String, String)>,
}

/// Splits `args`. `flags` and `valued` name the options the command accepts besides `--serial`
/// and `--port`.
fn split(
    mut it: impl Iterator<Item = String>,
    usage: &str,
    flags: &[&str],
    valued: &[&str],
) -> Result<Words, String> {
    let mut w = Words {
        serial: None,
        port: None,
        positional: Vec::new(),
        flags: Vec::new(),
        values: Vec::new(),
    };
    while let Some(a) = it.next() {
        if a == "--serial" {
            let v = it.next().ok_or("--serial needs a value")?;
            if w.serial.replace(v).is_some() {
                return Err("--serial given twice".into());
            }
        } else if a == "--port" {
            let v = it.next().ok_or("--port needs a value")?;
            if v.is_empty() || v.starts_with('-') {
                return Err("--port needs a path that does not start with '-'".into());
            }
            if w.port.replace(v).is_some() {
                return Err("--port given twice".into());
            }
        } else if flags.contains(&a.as_str()) {
            if w.flags.contains(&a) {
                return Err(format!("{a} given twice"));
            }
            w.flags.push(a);
        } else if valued.contains(&a.as_str()) {
            let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
            if w.values.iter().any(|(k, _)| *k == a) {
                return Err(format!("{a} given twice"));
            }
            w.values.push((a, v));
        } else if a.starts_with("--") {
            return Err(format!("unknown option `{a}`\n{usage}"));
        } else {
            w.positional.push(a);
        }
    }
    Ok(w)
}

impl Words {
    fn has(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f == flag)
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// `<board> <dir>`, with `--serial` and `--port` checked against the board (see
    /// `esp32s3::check_port_arg`).
    fn board_and_dir(&self, usage: &str) -> Result<(Board, PathBuf), String> {
        let [board, dir] = self.positional.as_slice() else {
            return Err(usage.into());
        };
        let b = Board::parse(board).ok_or_else(|| format!("unknown board `{board}`"))?;
        crate::backup::esp32s3::check_port_arg(
            b,
            self.serial.as_deref(),
            self.port.as_deref().map(std::path::Path::new),
        )
        .map_err(|e| e.to_string())?;
        Ok((b, dir_arg(dir)?))
    }

    fn port(&self) -> Option<PathBuf> {
        self.port.as_ref().map(PathBuf::from)
    }
}

fn dir_arg(dir: &str) -> Result<PathBuf, String> {
    if dir.starts_with('-') {
        return Err("directory must not start with '-'".into());
    }
    Ok(PathBuf::from(dir))
}

const BACKUP_USAGE: &str = "usage: cargo xtask backup <board> [--serial S] [--port P] <dir> \
     [--allow-unknown-bootloader]";
const RESTORE_USAGE: &str = "usage: cargo xtask restore <board> [--serial S] [--port P] <dir> \
     [--app backup|none|<role> | --image <file>] [--data-only] [--safety-backup <dir>] [--clone-identity] [--allow-unknown-bootloader]";
const RECOVER_USAGE: &str = "usage: cargo xtask recover <board> [--serial S] [--port P] <dir> [--restore-full | --stock-hex] \
     [--clone-identity] [--allow-unknown-bootloader]";

/// Parses the arguments after `backup`, `restore` or `recover`; `sub` is that word.
pub fn parse<I: IntoIterator<Item = String>>(sub: &str, args: I) -> Result<BackupCommand, String> {
    let it = args.into_iter();
    match sub {
        "backup" => {
            let w = split(it, BACKUP_USAGE, &["--allow-unknown-bootloader"], &[])?;
            let (board, dir) = w.board_and_dir(BACKUP_USAGE)?;
            let allow_unknown_bootloader = w.has("--allow-unknown-bootloader");
            Ok(BackupCommand::Backup {
                board,
                port: w.port(),
                serial: w.serial,
                dir,
                allow_unknown_bootloader,
            })
        }
        "restore" => {
            let w = split(
                it,
                RESTORE_USAGE,
                &[
                    "--data-only",
                    "--clone-identity",
                    "--allow-unknown-bootloader",
                ],
                &["--app", "--image", "--safety-backup"],
            )?;
            let (board, dir) = w.board_and_dir(RESTORE_USAGE)?;
            let opts = RestoreOpts {
                app: w.value("--app").map(str::to_owned),
                image: w.value("--image").map(PathBuf::from),
                data_only: w.has("--data-only"),
                safety_backup: w.value("--safety-backup").map(PathBuf::from),
                clone_identity: w.has("--clone-identity"),
                allow_unknown_bootloader: w.has("--allow-unknown-bootloader"),
            };
            if opts.app.is_some() && opts.image.is_some() {
                return Err("--app and --image are exclusive".into());
            }
            if opts.data_only && (opts.app.is_some() || opts.image.is_some()) {
                return Err("--data-only leaves the app alone: no --app or --image".into());
            }
            Ok(BackupCommand::Restore {
                board,
                port: w.port(),
                serial: w.serial,
                dir,
                opts,
            })
        }
        "recover" => {
            let w = split(
                it,
                RECOVER_USAGE,
                &[
                    "--restore-full",
                    "--stock-hex",
                    "--clone-identity",
                    "--allow-unknown-bootloader",
                ],
                &[],
            )?;
            let (full, hex) = (w.has("--restore-full"), w.has("--stock-hex"));
            if full && hex {
                return Err("--restore-full and --stock-hex are exclusive".into());
            }
            let (board, dir) = w.board_and_dir(RECOVER_USAGE)?;
            let image = match (full, hex) {
                (true, _) => RecoverImage::Full,
                (_, true) => RecoverImage::StockHex,
                _ => RecoverImage::None,
            };
            let (clone_identity, allow_unknown_bootloader) = (
                w.has("--clone-identity"),
                w.has("--allow-unknown-bootloader"),
            );
            Ok(BackupCommand::Recover {
                board,
                port: w.port(),
                serial: w.serial,
                dir,
                image,
                clone_identity,
                allow_unknown_bootloader,
            })
        }
        other => Err(format!("unknown command `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(sub: &str, s: &str) -> Result<BackupCommand, String> {
        parse(sub, s.split_whitespace().map(String::from))
    }

    #[test]
    fn backup_takes_a_board_an_optional_serial_and_one_directory() {
        assert_eq!(
            p("backup", "xiao54 /b/x"),
            Ok(BackupCommand::Backup {
                board: Board::Xiao54,
                serial: None,
                port: None,
                dir: "/b/x".into(),
                allow_unknown_bootloader: false,
            })
        );
        assert_eq!(
            p("backup", "xiao-nrf54l15 --serial 2886:0066:0123ABCD /b/x"),
            Ok(BackupCommand::Backup {
                board: Board::Xiao54,
                serial: Some("2886:0066:0123ABCD".into()),
                port: None,
                dir: "/b/x".into(),
                allow_unknown_bootloader: false,
            })
        );
        // The serial may also follow the directory.
        assert!(matches!(
            p("backup", "rak /b/x --serial 0123456789ABCDEF"),
            Ok(BackupCommand::Backup {
                board: Board::Rak3401,
                serial: Some(_),
                port: None,
                ..
            })
        ));
        for s in ["", "xiao54", "xiao54 a b", "/b/x"] {
            assert!(p("backup", s).is_err(), "{s}");
        }
        assert!(p("backup", "xiao54").unwrap_err().starts_with("usage:"));
    }

    #[test]
    fn backup_refusals() {
        assert!(
            p("backup", "bogus /b/x")
                .unwrap_err()
                .contains("unknown board")
        );
        assert!(
            p("backup", "xiao54 -x")
                .unwrap_err()
                .contains("must not start with '-'")
        );
        assert!(
            p("backup", "xiao54 --serial")
                .unwrap_err()
                .contains("needs a value")
        );
        assert!(
            p("backup", "xiao54 --serial a --serial b d")
                .unwrap_err()
                .contains("twice")
        );
        assert!(
            p("backup", "xiao54 --dev d")
                .unwrap_err()
                .contains("unknown option")
        );
    }

    #[test]
    fn restore_options() {
        let Ok(BackupCommand::Restore { opts, dir, .. }) = p("restore", "xiao54 /b/x") else {
            panic!("parse failed")
        };
        assert!(opts.given().is_empty());
        assert_eq!(dir, PathBuf::from("/b/x"));
        let Ok(BackupCommand::Restore { opts, .. }) = p(
            "restore",
            "t1 --serial 0123456789ABCDEF d --app none --safety-backup s",
        ) else {
            panic!("parse failed")
        };
        assert_eq!(opts.app.as_deref(), Some("none"));
        assert_eq!(opts.safety_backup, Some("s".into()));
        let Ok(BackupCommand::Restore { opts, .. }) = p("restore", "xiao d --data-only") else {
            panic!("parse failed")
        };
        assert!(opts.data_only);
        assert!(
            p("restore", "xiao d --app none --image f")
                .unwrap_err()
                .contains("exclusive")
        );
        assert!(
            p("restore", "xiao d --data-only --app none")
                .unwrap_err()
                .contains("--data-only")
        );
        assert!(p("restore", "xiao").unwrap_err().starts_with("usage:"));
        assert!(
            p("restore", "xiao d --app")
                .unwrap_err()
                .contains("needs a value")
        );
    }

    #[test]
    fn recover_options() {
        let r = |s: &str| p("recover", s).unwrap();
        let image = |c| match c {
            BackupCommand::Recover { image, .. } => image,
            other => panic!("{other:?}"),
        };
        assert_eq!(image(r("xiao54 d")), RecoverImage::None);
        assert_eq!(image(r("xiao54 --stock-hex d")), RecoverImage::StockHex);
        assert_eq!(image(r("xiao54 d --restore-full")), RecoverImage::Full);
        assert!(
            p("recover", "xiao54 d --restore-full --stock-hex")
                .unwrap_err()
                .contains("exclusive")
        );
        assert!(p("recover", "").unwrap_err().starts_with("usage:"));
        assert!(p("recover", "xiao54").unwrap_err().starts_with("usage:"));
        assert!(
            p("recover", "xiao54 d x")
                .unwrap_err()
                .starts_with("usage:")
        );
        assert!(
            p("recover", "xiao54 --backup d")
                .unwrap_err()
                .contains("unknown option")
        );
        assert!(
            p("recover", "xiao54 -d")
                .unwrap_err()
                .contains("must not start with '-'")
        );
    }

    #[test]
    fn identity_and_bootloader_flags() {
        let Ok(BackupCommand::Restore { opts, .. }) = p(
            "restore",
            "xiao d --clone-identity --allow-unknown-bootloader",
        ) else {
            panic!("parse failed")
        };
        assert!(opts.clone_identity && opts.allow_unknown_bootloader);
        assert!(matches!(
            p("recover", "rak d --clone-identity"),
            Ok(BackupCommand::Recover {
                clone_identity: true,
                allow_unknown_bootloader: false,
                ..
            })
        ));
        assert!(matches!(
            p("backup", "rak d --allow-unknown-bootloader"),
            Ok(BackupCommand::Backup {
                allow_unknown_bootloader: true,
                ..
            })
        ));
        assert!(p("backup", "rak d --clone-identity").is_err());
    }

    #[test]
    fn restore_names_the_options_given() {
        let Ok(BackupCommand::Restore { opts, .. }) = p("restore", "xiao54 d") else {
            panic!("parse failed")
        };
        assert!(opts.given().is_empty());
        let Ok(BackupCommand::Restore { opts, .. }) = p(
            "restore",
            "xiao54 d --allow-unknown-bootloader --safety-backup s --clone-identity --app none",
        ) else {
            panic!("parse failed")
        };
        assert_eq!(
            opts.given(),
            [
                "--app",
                "--safety-backup",
                "--clone-identity",
                "--allow-unknown-bootloader"
            ]
        );
    }

    #[test]
    fn unknown_subcommand() {
        assert!(p("erase", "xiao54 d").unwrap_err().contains("erase"));
    }
}
