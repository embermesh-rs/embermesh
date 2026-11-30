//! `cargo xtask backup | restore | recover`: one command line for every board.
//!
//! A backup is a directory of files named and sized by the board's [`layout`], plus `board.txt`
//! and the manifest `.crc`, which is written last. Each chip has its own backend; so far only the
//! nRF54L15 (over SWD) has one.

pub mod args;
#[cfg(test)]
mod e2e;
mod hash;
pub mod layout;
mod manifest;
mod nrf52;
mod nrf54;
mod probe;
mod safety;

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
    // Only a chip with a backend gets past here, whatever `implemented` says.
    match layout(board).chip {
        layout::NRF54L15 => run_nrf54(root, board, cmd),
        layout::NRF52840 => nrf52::run(root, cmd),
        chip => Err(Error::from(format!(
            "{verb} for {board} ({chip}) has no backend"
        ))),
    }
}

fn run_nrf54(root: &Path, board: Board, cmd: &BackupCommand) -> Result<()> {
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
            "--clone-identity and --allow-unknown-bootloader are nRF52840 options, not for {board}"
        )));
    }
    safety::install_signal_cleanup()?;
    match cmd {
        BackupCommand::Backup { serial, dir, .. } => nrf54::run_backup(serial.as_deref(), dir),
        BackupCommand::Restore { serial, dir, .. } => nrf54::run_restore(serial.as_deref(), dir),
        BackupCommand::Recover {
            serial, dir, image, ..
        } => nrf54::run_recover(root, serial.as_deref(), dir, *image),
    }
}

/// Flashes the ELF `elf` to `board` through its backend (`flash <board> --image <elf>`, and the
/// built images of the nRF54L15).
pub fn flash_elf(root: &Path, board: Board, elf: &Path, serial: Option<&str>) -> Result<()> {
    match layout(board).chip {
        layout::NRF54L15 => {
            safety::install_signal_cleanup()?;
            nrf54::run_flash(root, serial, elf)
        }
        _ => Err(Error::from(format!(
            "flash --image for {board} is not implemented yet"
        ))),
    }
}

/// The nRF54L15 restore puts `full.bin` back and has no options yet.
fn check_restore_opts(board: Board, opts: &RestoreOpts) -> Result<()> {
    if opts.is_empty() {
        Ok(())
    } else {
        Err(Error::from(format!(
            "restore for {board} takes no --app, --image, --data-only or --safety-backup: \
             it puts back the backup's full.bin"
        )))
    }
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
            let e = flash_elf(Path::new("/"), board, Path::new("a.elf"), None)
                .unwrap_err()
                .to_string();
            assert!(e.contains("not implemented yet"), "{board}: {e}");
        }
    }

    #[test]
    fn xiao54_restore_takes_no_app_options() {
        let c = args::parse("restore", ["xiao54", "d", "--data-only"].map(String::from)).unwrap();
        let e = run(Path::new("/"), &c).unwrap_err().to_string();
        assert!(e.contains("takes no --app"), "{e}");
    }
}
