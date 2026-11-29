//! `cargo xtask`: builds and flashes the firmware images of `fw-nrf`.
//!
//! This program runs on the stable host toolchain. It starts cargo inside `fw-nrf`, where
//! `rust-toolchain.toml` selects the pinned nightly. The board and role table is in [`table`].

mod cli;
mod elf;
mod flash;
mod image;
mod table;

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use cli::{BuildArgs, Selection};
use image::{Options, Tools};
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

/// Images `build all` builds, in order, with whether each is the `-dev` variant.
fn plan(extras: &[&'static Image], only: &[String]) -> Vec<(&'static Image, bool)> {
    let wanted = |i: &Image| only.is_empty() || only.iter().any(|o| o == i.bin);
    let mut steps = Vec::new();
    let shipped = |chip| IMAGES.iter().filter(move |i| i.shipped && i.chip == chip);
    steps.extend(shipped(Chip::Nrf52840).map(|i| (i, false)));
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
    steps.retain(|(i, _)| wanted(i));
    steps
}

fn build(args: &BuildArgs) -> Result<()> {
    check_epoch(std::env::var("SOURCE_DATE_EPOCH").ok().as_deref())?;
    let root = root();
    let tools = Tools::locate(&root, std::env::var_os("UF2CONV").map(PathBuf::from))?;
    let opts = Options {
        verbose: std::env::var_os("VERBOSE").is_some_and(|v| !v.is_empty()),
        target_kib: args.target_kib,
        fail_kib: args.fail_kib,
    };
    let steps = match &args.selection {
        Selection::All => {
            let only: Vec<String> = std::env::var("ONLY")
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            plan(&args.extras, &only)
        }
        Selection::One(img, dev) => vec![(*img, *dev)],
    };
    let (mut warned, mut rows) = (false, Vec::new());
    for (img, dev) in steps {
        let built = image::build(&tools, img, dev, &opts)?;
        warned |= built.warned;
        rows.extend(built.row);
    }
    println!("images in {}", tools.out.display());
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

fn list() {
    println!(
        "{:<14} {:<14} {:<28} {:<9} {:>8} {:>7}  {:<7} features",
        "board", "role", "binary", "chip", "base", "target", "ship"
    );
    for i in &IMAGES {
        let target = if i.target_kib == 0 {
            "-".to_string()
        } else {
            format!("{} KiB", i.target_kib)
        };
        println!(
            "{:<14} {:<14} {:<28} {:<9} {:>#8x} {:>7}  {:<7} {}",
            i.board.name(),
            i.role.name(),
            i.bin,
            i.chip.feature(),
            i.base,
            target,
            if i.shipped { "shipped" } else { "debug" },
            i.features.join(",")
        );
    }
}

fn dispatch() -> Result<()> {
    match cli::parse(std::env::args().skip(1))? {
        cli::Command::Help => println!("{}", cli::USAGE),
        cli::Command::List => list(),
        cli::Command::Build(args) => build(&args)?,
        cli::Command::Flash(args) => flash::flash(&root(), &args)?,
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
    fn plan_all_is_the_shipped_set_in_order() {
        let steps = plan(&[], &[]);
        assert_eq!(steps.len(), 17 + 5 + 5);
        assert_eq!(steps[0].0.bin, "xiao_nrf52840_repeater");
        assert!(
            steps[..17]
                .iter()
                .all(|(i, d)| i.chip == Chip::Nrf52840 && !d)
        );
        assert!(
            steps[17..22]
                .iter()
                .all(|(i, d)| i.chip == Chip::Nrf54l15 && !d)
        );
        assert!(steps[22..].iter().all(|(_, d)| *d));
    }

    #[test]
    fn plan_adds_debug_images() {
        let extras = [
            table::find(Board::Xiao54, Role::P256Selftest).unwrap(),
            table::find(Board::HeltecT1, Role::P256Selftest).unwrap(),
            table::find(Board::Xiao54, Role::Bringup).unwrap(),
        ];
        let steps = plan(&extras, &[]);
        assert_eq!(steps.len(), 17 + 1 + 5 + 5 + 2);
        assert_eq!(steps[17].0.bin, "p256_selftest");
        assert_eq!(steps[17].0.chip, Chip::Nrf52840);
        let tail: Vec<_> = steps[28..].iter().map(|(i, d)| (i.bin, *d)).collect();
        assert_eq!(tail, [("bringup_nrf54", true), ("p256_selftest", true)]);
    }

    #[test]
    fn only_filters_by_bin_name() {
        let only = vec![
            "rak3401_1w_companion".to_string(),
            "xiao_nrf54l15_kiss".to_string(),
        ];
        let steps = plan(&[], &only);
        let got: Vec<_> = steps.iter().map(|(i, d)| (i.bin, *d)).collect();
        assert_eq!(
            got,
            [
                ("rak3401_1w_companion", false),
                ("xiao_nrf54l15_kiss", false),
                ("xiao_nrf54l15_kiss", true)
            ]
        );
        assert!(plan(&[], &["nothing".to_string()]).is_empty());
    }

    #[test]
    fn epoch_check() {
        assert!(check_epoch(None).is_ok());
        assert!(check_epoch(Some("1790000000")).is_ok());
        assert!(check_epoch(Some("")).is_err());
        assert!(check_epoch(Some("yesterday")).is_err());
        assert!(check_epoch(Some("-5")).is_err());
    }
}
