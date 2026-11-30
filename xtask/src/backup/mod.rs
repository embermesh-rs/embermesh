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
    debug_assert_eq!(board, Board::Xiao54);
    if let BackupCommand::Restore { opts, .. } = cmd {
        check_restore_opts(board, opts)?;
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
    fn boards_without_a_backend_say_so() {
        for board in ["xiao", "t1", "rak", "techo"] {
            for sub in ["backup", "restore", "recover"] {
                let e = run(Path::new("/"), &cmd(sub, board))
                    .unwrap_err()
                    .to_string();
                assert!(e.contains("not implemented yet"), "{sub} {board}: {e}");
            }
        }
    }

    #[test]
    fn xiao54_restore_takes_no_app_options() {
        let c = args::parse("restore", ["xiao54", "d", "--data-only"].map(String::from)).unwrap();
        let e = run(Path::new("/"), &c).unwrap_err().to_string();
        assert!(e.contains("takes no --app"), "{e}");
    }
}
