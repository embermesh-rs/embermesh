//! `cargo xtask backup | restore | recover`: one command line for every board.
//!
//! A backup is a directory of files named and sized by the board's [`layout`], plus `board.txt`
//! and the manifest `.crc`, which is written last. Each chip has its own backend: the nRF54L15
//! over SWD, the nRF52840 over its UF2 bootloader, and the ESP32-S3 over espflash.

pub mod args;
// The stand-in for `probe-rs` is a shell script.
#[cfg(all(test, unix))]
mod e2e;
pub mod esp32s3;
pub(crate) mod hash;
pub mod layout;
mod manifest;
pub mod nrf52;
mod nrf54;
pub(crate) mod probe;
pub(crate) mod safety;
pub mod sealed;

use std::path::Path;

use args::{BackupCommand, RestoreOpts};
use layout::layout;

use crate::table::Board;
use crate::{Error, Result};

/// Runs one `backup`, `restore` or `recover` command.
pub fn run(root: &Path, cmd: &BackupCommand) -> Result<()> {
    let (board, verb) = match cmd {
        BackupCommand::Backup { board, .. } => (*board, "backup"),
        BackupCommand::Restore { board, .. } => (*board, "restore"),
        BackupCommand::Recover { board, .. } => (*board, "recover"),
    };
    if !layout(board).implemented {
        return Err(Error::from(format!(
            "{verb} for {board} is not implemented yet"
        )));
    }
    // `--port` is for the Heltec V3 alone, which needs it.
    esp32s3::check_port_arg(board, cmd.serial(), cmd.port())?;
    // Only a chip with a backend gets past here, whatever `implemented` says.
    match layout(board).chip {
        layout::NRF54L15 => run_nrf54(root, board, cmd),
        layout::NRF52840 => nrf52::run(root, cmd),
        layout::ESP32S3 => esp32s3::run(root, layout(board), cmd),
        chip => Err(Error::from(format!(
            "{verb} for {board} ({chip}) has no backend"
        ))),
    }
}

fn run_nrf54(root: &Path, board: Board, cmd: &BackupCommand) -> Result<()> {
    let serial = match cmd {
        BackupCommand::Backup { serial, .. }
        | BackupCommand::Restore { serial, .. }
        | BackupCommand::Recover { serial, .. } => serial.as_deref(),
    };
    nrf54::require_serial(board, serial)?;
    if let BackupCommand::Restore { opts, .. } = cmd {
        check_restore_opts(board, opts)?;
    }
    let nrf52_only = match cmd {
        BackupCommand::Backup {
            allow_unknown_bootloader,
            ..
        } => *allow_unknown_bootloader,
        BackupCommand::Restore { .. } => false,
        BackupCommand::Recover {
            clone_identity,
            allow_unknown_bootloader,
            ..
        } => *clone_identity || *allow_unknown_bootloader,
    };
    if nrf52_only {
        return Err(Error::from(format!(
            "--clone-identity (nRF52840 and ESP32-S3) and --allow-unknown-bootloader (nRF52840) \
             are not for {board}"
        )));
    }
    safety::install_signal_cleanup()?;
    match cmd {
        BackupCommand::Backup { serial, dir, .. } => {
            nrf54::run_backup(board, serial.as_deref(), dir)
        }
        BackupCommand::Restore { serial, dir, .. } => {
            nrf54::run_restore(board, serial.as_deref(), dir)
        }
        BackupCommand::Recover {
            serial, dir, image, ..
        } => nrf54::run_recover(root, board, serial.as_deref(), dir, *image),
    }
}

/// Refuses a missing `--serial` for an nRF54L15 board that has no default probe (the AB Labs
/// XIAO LR2021 carrier); every other board passes.
pub fn require_probe_serial(board: Board, serial: Option<&str>) -> Result<()> {
    nrf54::require_serial(board, serial)
}

/// Flashes the ELF `elf` to `board` through its backend (`flash <board> --image <elf>`, and the
/// built images of the nRF54L15 and the ESP32-S3). `esp` holds the options only the ESP32-S3
/// has; any other chip refuses them.
pub fn flash_elf(
    root: &Path,
    board: Board,
    elf: &Path,
    serial: Option<&str>,
    esp: &esp32s3::FlashOpts<'_>,
) -> Result<()> {
    esp.check_board(board)?;
    match layout(board).chip {
        layout::NRF54L15 => {
            nrf54::require_serial(board, serial)?;
            safety::install_signal_cleanup()?;
            nrf54::run_flash(root, board, serial, elf)
        }
        layout::ESP32S3 => esp32s3::flash(root, board, elf, serial, esp),
        _ => Err(Error::from(format!(
            "flash --image for {board} is not implemented yet"
        ))),
    }
}

/// A foreign image for the nRF54L15: its bytes and the format `em-flashrules` detected.
#[derive(Debug, Clone, Copy)]
pub struct ForeignImage<'a> {
    /// The image bytes, as read once from the file.
    pub bytes: &'a [u8],
    /// The detected format.
    pub format: em_flashrules::Format,
}

/// What `flash --foreign` hands the chip backends.
#[derive(Debug, Clone, Copy)]
pub struct Foreign<'a> {
    /// The board.
    pub board: Board,
    /// Board serial (nRF52840), probe selector (nRF54L15) or MAC (ESP32-S3).
    pub serial: &'a str,
    /// `--port`: the by-id port of a board behind a USB-UART bridge (the Heltec V3).
    pub port: Option<&'a Path>,
    /// The board's rules.
    pub spec: &'static em_flashrules::BoardSpec,
    /// The image, already judged once without node facts.
    pub image: ForeignImage<'a>,
    /// `--backup <dir>`.
    pub backup: &'a Path,
    /// The confirmations the user gave (`--replace-bootloader`, ...).
    pub given: &'a [em_flashrules::Confirm],
}

/// Flashes a foreign image through the board's backend (`flash <board> --foreign <file>`). Each
/// backend checks the backup and that it is as current as the node, then calls `announce` with
/// the final verdict (on the ESP32-S3, the one judged with the node's partition table; on the
/// nRF chips, `first`) before it writes anything; an error from `announce` stops the run.
///
/// # Errors
///
/// See the backends' `flash_foreign`.
pub fn flash_foreign(
    root: &Path,
    f: &Foreign<'_>,
    first: &em_flashrules::Verdict,
    announce: &mut dyn FnMut(&em_flashrules::Verdict) -> Result<()>,
) -> Result<()> {
    esp32s3::check_port_arg(f.board, Some(f.serial), f.port)?;
    match layout(f.board).chip {
        layout::NRF54L15 => {
            nrf54::require_serial(f.board, Some(f.serial))?;
            safety::install_signal_cleanup()?;
            nrf54::run_flash_foreign(root, f.board, f.serial, &f.image, f.backup, &mut || {
                announce(first)
            })
        }
        layout::NRF52840 => nrf52::run_flash_foreign(
            root,
            f.board,
            f.serial,
            f.image.bytes,
            f.backup,
            &mut || announce(first),
        ),
        layout::ESP32S3 => {
            let run = esp32s3::ForeignRun {
                spec: f.spec,
                image: f.image.bytes,
                given: f.given,
                backup: f.backup,
            };
            esp32s3::flash_foreign(f.board, f.serial, f.port, &run, announce)
        }
        chip => Err(Error::from(format!(
            "flash --foreign for {} ({chip}) has no backend",
            f.board
        ))),
    }
}

/// The nRF54L15 restore puts `full.bin` back and has no options yet. The refusal names the
/// options that were given.
fn check_restore_opts(board: Board, opts: &RestoreOpts) -> Result<()> {
    let given = opts.given();
    if given.is_empty() {
        return Ok(());
    }
    let (s, them) = if given.len() == 1 {
        ("", "it")
    } else {
        ("s", "them")
    };
    Err(Error::from(format!(
        "restore for {board} takes no option{s} {}: it puts back the backup's full.bin. \
         Run it again without {them}",
        given.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(sub: &str, board: &str) -> BackupCommand {
        args::parse(
            sub,
            [board.to_owned(), "/nonexistent-backup-dir".to_owned()],
        )
        .unwrap()
    }

    #[test]
    fn the_nrf52_boards_need_a_serial_and_never_guess() {
        for board in ["xiao", "t1", "rak", "techo"] {
            for sub in ["backup", "restore", "recover"] {
                let e = run(Path::new("/"), &cmd(sub, board))
                    .unwrap_err()
                    .to_string();
                assert!(e.contains("--serial is required"), "{sub} {board}: {e}");
            }
        }
        let c = args::parse(
            "recover",
            ["rak", "d", "--serial", "../x"].map(String::from),
        )
        .unwrap();
        let e = run(Path::new("/"), &c).unwrap_err().to_string();
        assert!(e.contains("not a board serial"), "{e}");
        let c = args::parse(
            "recover",
            ["rak", "d", "--restore-full", "--serial", "0123456789ABCDEF"].map(String::from),
        )
        .unwrap();
        let e = run(Path::new("/"), &c).unwrap_err().to_string();
        assert!(e.contains("for the nRF54L15"), "{e}");
    }

    #[test]
    fn flash_image_for_an_nrf52_board_says_so() {
        for board in [Board::Xiao, Board::HeltecT1, Board::Rak3401, Board::Techo] {
            let e = flash_elf(
                Path::new("/"),
                board,
                Path::new("a.elf"),
                None,
                &Default::default(),
            )
            .unwrap_err()
            .to_string();
            assert!(e.contains("not implemented yet"), "{board}: {e}");
        }
    }

    #[test]
    fn esp_flash_options_are_refused_on_other_chips() {
        let opts = esp32s3::FlashOpts {
            erase_data: true,
            backup: None,
            port: None,
        };
        for board in [Board::Xiao, Board::Rak3401, Board::Xiao54] {
            let e = flash_elf(Path::new("/"), board, Path::new("a.elf"), None, &opts)
                .unwrap_err()
                .to_string();
            assert!(e.contains("are for the ESP32-S3 boards"), "{board}: {e}");
        }
    }

    #[test]
    fn the_lr2021_carrier_requires_a_serial_and_never_uses_the_default_probe() {
        for sub in ["backup", "restore", "recover"] {
            let e = run(Path::new("/"), &cmd(sub, "xiao54lr"))
                .unwrap_err()
                .to_string();
            assert!(
                e.contains("--serial")
                    && e.contains("is required")
                    && e.contains("no default probe"),
                "{sub}: {e}"
            );
            assert!(e.contains("ablabs-xiao-nrf54l15-lr2021"), "{sub}: {e}");
        }
        let e = flash_elf(
            Path::new("/"),
            Board::Xiao54Lr2021,
            Path::new("a.elf"),
            None,
            &Default::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("--serial") && e.contains("is required"), "{e}");
        // The xiao54's default probe is refused for the carrier, on every command.
        let d = probe::DEFAULT_PROBE;
        let e = flash_elf(
            Path::new("/"),
            Board::Xiao54Lr2021,
            Path::new("a.elf"),
            Some(d),
            &Default::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("default probe of the xiao-nrf54l15"), "{e}");
        for sub in ["backup", "restore", "recover"] {
            let c = args::parse(sub, ["xiao54lr", "d", "--serial", d].map(String::from)).unwrap();
            let e = run(Path::new("/"), &c).unwrap_err().to_string();
            assert!(
                e.contains("default probe of the xiao-nrf54l15"),
                "{sub}: {e}"
            );
        }
    }

    #[test]
    fn xiao54_restore_names_the_refused_option() {
        let cases: [(&[&str], &str); 4] = [
            (&["--data-only"], "takes no option --data-only:"),
            (&["--clone-identity"], "takes no option --clone-identity:"),
            (
                &["--allow-unknown-bootloader"],
                "takes no option --allow-unknown-bootloader:",
            ),
            (
                &["--clone-identity", "--app", "none"],
                "takes no options --app, --clone-identity:",
            ),
        ];
        for (extra, want) in cases {
            let words = ["xiao54", "d"].iter().chain(extra).map(|s| s.to_string());
            let c = args::parse("restore", words).unwrap();
            let e = run(Path::new("/"), &c).unwrap_err().to_string();
            assert!(e.contains(want), "{extra:?}: {e}");
            assert!(!e.contains("--safety-backup"), "{extra:?}: {e}");
        }
    }

    #[test]
    fn an_nrf52_serial_that_board_txt_cannot_record_is_refused() {
        for sub in ["backup", "restore", "recover"] {
            let c = args::parse(sub, ["rak", "d", "--serial", "ABC123"].map(String::from)).unwrap();
            let e = run(Path::new("/"), &c).unwrap_err().to_string();
            assert!(e.contains("16 hex digits"), "{sub}: {e}");
        }
    }
}
