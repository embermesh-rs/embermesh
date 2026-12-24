//! The nRF54L15 backend of `cargo xtask backup | restore | recover`, over SWD.
//!
//! These are Rust ports of `fw-nrf/tools/nrf54-{backup,recover}.sh` (and the parts of
//! `nrf54-common.sh` and `words2bin.py` they use). Contracts, as in the scripts:
//!
//! - every `probe-rs` command is pinned to one probe (`--serial`, else `NRF54_PROBE`) and the
//!   nRF54L15, and runs with a time limit;
//! - nothing writes UICR (0x00FFD000) or anything outside the windows a command names;
//! - only `recover` erases the whole chip, and only after the backup has been verified.

use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::thread::sleep;
use std::time::Duration;

use super::args::RecoverImage;
use super::layout::{FileSpec, Layout, layout};
use super::manifest::{
    BOARD_FILE, MANIFEST, board_text, check_board, crc_hex, lists, make_manifest, verify_manifest,
};
use super::probe::{DEFAULT_PROBE, Format, Probe, limit};
use super::safety::{
    BackupCleanup, PrivateDir, git_state, git_verdict, read_regular, write_private,
};
use crate::flash::run_bounded;
use crate::platform;
use crate::table::Board;
use crate::{Error, Result};

/// `POWER.GPREGRET[1]` (POWER_S 0x5010E000 + 0x504): the boot marker the next image would see.
const GPREGRET1_ADDR: u32 = 0x5010_E504;
/// The marker word of `.em_retained`, the fourth word of the 32-byte block right below the main
/// stack, for each stack size of the nRF54L15 images (`Image::stack_kib`): 24 KiB, 25 KiB (the
/// companion's `-dev` image) and 27 KiB (the companion). All are cleared, since a restored or
/// foreign image does not say which it uses; in an image with another size the word is free RAM
/// or stack, and the reset follows at once. The three clock words stay, so the clock carries
/// across a reflash with an image of the same stack size.
const MARKER_ADDRS: [u32; 3] = [0x2003_9FEC, 0x2003_9BEC, 0x2003_93EC];
/// Default seconds to wait before the attach check after a flash.
const ATTACH_WAIT_S: u64 = 60;

/// A file of the layout; the names used here are all in it (every nRF54L15 layout has the same
/// files).
fn win(l: &'static Layout, name: &str) -> &'static FileSpec {
    l.file(name)
        .expect("an nRF54L15 layout has every file this backend names")
}

fn addr(l: &'static Layout, name: &str) -> u32 {
    win(l, name).addr
}

fn size(l: &'static Layout, name: &str) -> u32 {
    win(l, name).size.expect("a window has a size")
}

/// The probe for `board`: `serial` (a `VID:PID:SERIAL` selector), else `NRF54_PROBE`, else the
/// maintainers' default probe. A board that does not wire like the maintainers' XIAO (see
/// [`Board::requires_probe_serial`]) has no default: an image run on the wrong board drives pins
/// against another radio's outputs, so `--serial` is required and `NRF54_PROBE` is not used.
fn probe_for(board: Board, serial: Option<&str>) -> Result<Probe> {
    require_serial(board, serial)?;
    Probe::from_env(layout(board).chip, serial)
}

/// Refuses a missing `--serial` for a board that has no default probe. The commands run this
/// first, before they install handlers or read any file.
///
/// It also refuses the maintainers' default probe ([`DEFAULT_PROBE`], on the SX1262 XIAO) for such
/// a board, so the default cannot be passed by hand either.
pub(super) fn require_serial(board: Board, serial: Option<&str>) -> Result<()> {
    if !board.requires_probe_serial() {
        return Ok(());
    }
    match serial {
        None => Err(Error::from(format!(
            "--serial <VID:PID:SERIAL> is required for {board}: there is no default probe \
             (NRF54_PROBE is not used for this board). Find it with `probe-rs list`"
        ))),
        Some(s) if s.eq_ignore_ascii_case(DEFAULT_PROBE) => Err(Error::from(format!(
            "--serial {s} is the default probe of the xiao-nrf54l15 (SX1262) board, not a probe \
             of {board}; refusing. Pass the probe of the LR2021 carrier (`probe-rs list`)"
        ))),
        Some(_) => Ok(()),
    }
}

/// Says which board and probe a command that writes to the target is about to use.
fn announce(board: Board, probe: &Probe, what: &str) {
    eprintln!("{what}: board {board}, probe {}", probe.selector());
}

/// Runs `backup` on the probe named by `serial`.
pub fn run_backup(board: Board, serial: Option<&str>, dir: &Path) -> Result<()> {
    let probe = probe_for(board, serial)?;
    backup(
        layout(board),
        &probe,
        dir,
        super::safety::allow_no_git_from_env(),
    )
}

/// Flashes `elf` on the probe named by `serial`, then checks that the target still attaches.
pub fn run_flash(root: &Path, board: Board, serial: Option<&str>, elf: &Path) -> Result<()> {
    let probe = probe_for(board, serial)?;
    announce(board, &probe, "flash");
    let wait = attach_wait(std::env::var("NRF54_ATTACH_WAIT_S").ok().as_deref())?;
    flash(&probe, root, elf, wait)
}

/// Runs `restore` on the probe named by `serial`.
pub fn run_restore(board: Board, serial: Option<&str>, dir: &Path) -> Result<()> {
    let probe = probe_for(board, serial)?;
    announce(board, &probe, "restore");
    let wait = attach_wait(std::env::var("NRF54_ATTACH_WAIT_S").ok().as_deref())?;
    restore(layout(board), &probe, dir, wait)
}

/// Runs `recover` on the probe named by `serial`.
pub fn run_recover(
    root: &Path,
    board: Board,
    serial: Option<&str>,
    dir: &Path,
    image: RecoverImage,
) -> Result<()> {
    let probe = probe_for(board, serial)?;
    announce(board, &probe, "recover");
    check_recover_program(
        std::env::var("PROBE_RS").ok().as_deref(),
        std::env::var("NRF54_TEST").ok().as_deref(),
    )?;
    recover(layout(board), &probe, root, dir, image)
}

/// Runs the image guard on an ELF (`--hex`: a HEX file): the unmodified `elf-guard.py`, so one
/// definition of the allowed windows serves the scripts and the xtask commands.
fn guard(root: &Path, hex: bool, file: &Path) -> Result<()> {
    let mut c = platform::python()?;
    c.arg("-I").arg(root.join("fw-nrf/tools/elf-guard.py"));
    if hex {
        c.arg("--hex");
    }
    c.arg(file).stdin(Stdio::null());
    run_bounded(&mut c, limit::CHECK)
}

/// The files a backup writes, which an interrupted backup removes again.
fn backup_names(l: &'static Layout) -> Vec<&'static str> {
    l.regions().map(|f| f.name).chain([BOARD_FILE]).collect()
}

pub(super) fn backup(
    l: &'static Layout,
    probe: &Probe,
    out: &Path,
    allow_no_git: bool,
) -> Result<()> {
    probe.check()?;
    if out.exists() {
        if !out.is_dir() {
            return Err(Error::from(format!(
                "{} exists and is not a directory",
                out.display()
            )));
        }
        if fs::read_dir(out)?.next().is_some() {
            return Err(Error::from(format!(
                "{} is not empty; refusing to mix backups",
                out.display()
            )));
        }
    }
    platform::create_private_dir_all(out)?;
    // Holds the directory to the end of the backup.
    let guard = platform::make_private(out)?;
    // Absolute, so git sees the real location whatever the working directory is.
    let abs = platform::canonicalize(out)?;
    guard.check(&abs)?;
    let mut cleanup = BackupCleanup::new(&abs, backup_names(l));
    git_verdict(git_state(&abs)?, allow_no_git, out)?;
    if !probe.has_read() {
        return Err(Error::from("this probe-rs has no 'read' subcommand"));
    }

    let tmp = PrivateDir::create_in(&abs, ".tmp.")?;
    let tmp_path = tmp.path().to_path_buf();
    cleanup.tmp = Some(tmp);
    for f in l.regions() {
        let (name, addr, words) = (f.name, f.addr, f.size.expect("a window has a size") / 4);
        eprintln!("reading {name} ({words} words at {addr:#X}), twice");
        let a = probe.read_words(addr, words)?;
        let b = probe.read_words(addr, words)?;
        if a != b {
            return Err(Error::from(format!(
                "{name}: two reads differ ({} vs {})",
                crc_hex(&a),
                crc_hex(&b)
            )));
        }
        write_private(&tmp_path.join(name), &a)?;
    }
    for f in l.regions() {
        fs::rename(tmp_path.join(f.name), abs.join(f.name))?;
    }
    write_private(&abs.join(BOARD_FILE), board_text(l).as_bytes())?;
    // The manifest goes in last: a partial backup has no .crc and recover refuses it.
    let mut names: Vec<&str> = l.regions().map(|f| f.name).collect();
    names.push(BOARD_FILE);
    make_manifest(&abs, l, &names)?;
    verify_manifest(&abs, l).map_err(|_| Error::from("manifest does not verify"))?;
    eprintln!("backup ok: {}", out.display());
    Ok(())
}

/// Seconds of `NRF54_ATTACH_WAIT_S` (unset or empty: 60).
fn attach_wait(value: Option<&str>) -> Result<u64> {
    match value {
        None | Some("") => Ok(ATTACH_WAIT_S),
        Some(v) if v.bytes().all(|c| c.is_ascii_digit()) => v
            .parse()
            .map_err(|_| Error::from("NRF54_ATTACH_WAIT_S must be a number of seconds")),
        Some(_) => Err(Error::from(
            "NRF54_ATTACH_WAIT_S must be a number of seconds",
        )),
    }
}

/// Clears the leftover boot marker, `POWER.GPREGRET[1]` and its copy in the retained RAM, by RAM
/// and POWER register writes only, never UICR.
fn clear_boot_marker(probe: &Probe) -> Result<()> {
    probe.write_word(GPREGRET1_ADDR, 0)?;
    for addr in MARKER_ADDRS {
        probe.write_word(addr, 0)?;
    }
    Ok(())
}

/// Flashes an ELF: the image guard checks a private copy, and that same copy is downloaded
/// (with read-back verify and sector erase only), so nobody can swap the file in between. Then
/// the leftover boot marker is cleared, the target reset, and the attach check run.
pub(super) fn flash(probe: &Probe, root: &Path, elf: &Path, wait_s: u64) -> Result<()> {
    if !elf.is_file() {
        return Err(Error::from(format!("{}: no such file", elf.display())));
    }
    let tmp = PrivateDir::create_in(&std::env::temp_dir(), "xtask-nrf54-")?;
    let copy = tmp.path().join("image.elf");
    write_private(&copy, &fs::read(elf)?)?;
    guard(root, false, &copy)
        .map_err(|e| Error::from(format!("elf-guard refused {}: {e}", elf.display())))?;
    probe.check()?;
    probe.download(Format::Elf, &copy)?;
    clear_boot_marker(probe)?;
    probe.reset()?;
    attach_check(probe, wait_s, "flashed")?;
    eprintln!("flash ok, attach ok after {wait_s}s");
    Ok(())
}

/// Waits `wait_s` seconds after a reset, then reads a word: the target must still be reachable
/// over SWD while idle.
fn attach_check(probe: &Probe, wait_s: u64, what: &str) -> Result<()> {
    sleep(Duration::from_secs(wait_s));
    probe.read_words(0, 1).map(drop).map_err(|_| {
        Error::from(format!(
            "{what}, but the target cannot be attached after {wait_s}s (SWD unreachable in idle)"
        ))
    })
}

/// Copies the backup files into a private directory and verifies the manifest on the copies, so
/// what is verified is what is written.
fn private_verified_copy(l: &'static Layout, dir: &Path) -> Result<PrivateDir> {
    if !dir.is_dir() {
        return Err(Error::from(format!("{}: not a directory", dir.display())));
    }
    let tmp = PrivateDir::create_in(&std::env::temp_dir(), "xtask-nrf54-")?;
    let names = [MANIFEST, BOARD_FILE]
        .into_iter()
        .chain(l.files.iter().map(|f| f.name));
    for name in names {
        let src = dir.join(name);
        match fs::symlink_metadata(&src) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(Error::from(format!(
                    "{} is a symlink; refusing",
                    src.display()
                )));
            }
            Ok(m) if !m.is_file() => {
                return Err(Error::from(format!(
                    "{} is not a regular file",
                    src.display()
                )));
            }
            Ok(_) => write_private(&tmp.path().join(name), &read_regular(&src)?)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::from(format!("{}: {e}", src.display()))),
        }
    }
    // The gate: nothing touches the board before this passes.
    verify_manifest(tmp.path(), l)
        .map_err(|e| Error::from(format!("backup does not verify; refusing ({e})")))?;
    check_board(tmp.path(), l)?;
    Ok(tmp)
}

/// Puts the backup's raw `full.bin` window back at its base address, with sector erase only: no
/// whole-chip erase, so nothing outside `0x0..0x165000` is touched and UICR never is.
pub(super) fn restore(l: &'static Layout, probe: &Probe, dir: &Path, wait_s: u64) -> Result<()> {
    let tmp = private_verified_copy(l, dir)?;
    if !lists(tmp.path(), l, "full.bin")? {
        return Err(Error::from("restore: full.bin is not in the manifest"));
    }
    probe.check()?;
    probe.download(
        Format::Bin(addr(l, "full.bin")),
        &tmp.path().join("full.bin"),
    )?;
    clear_boot_marker(probe)?;
    probe.reset()?;
    attach_check(probe, wait_s, "restored")?;
    eprintln!("restore ok: full.bin written and verified, attach ok after {wait_s}s");
    Ok(())
}

/// The download format of a foreign image of `format`, and the file name of its private copy.
fn foreign_format(format: em_flashrules::Format) -> Result<(Format, &'static str)> {
    match format {
        em_flashrules::Format::IntelHex => Ok((Format::Hex, "foreign.hex")),
        em_flashrules::Format::Elf => Ok((Format::Elf, "foreign.elf")),
        em_flashrules::Format::RawBin => Ok((Format::Bin(0), "foreign.bin")),
        other => Err(Error::from(format!(
            "{other} is not a format the nRF54L15 takes"
        ))),
    }
}

/// Flashes a foreign image (`flash <board> --foreign <file>`), which `em-flashrules` has
/// accepted: Intel HEX, ELF or a raw binary from 0.
///
/// The order: the backup is copied privately and verified, and must hold `full.bin`, `bond.bin`
/// and `lfs.bin`; the image is copied privately and, if HEX or ELF, checked by `elf-guard.py`;
/// the probe must be there once; the node's bond store and `/lfs` must be what the backup holds
/// (a backup older than the node, or of another node, is refused); `before_write` runs and may
/// refuse. Only then is the private copy downloaded (read-back verify, sector erase only), the
/// boot marker cleared, the target reset and the attach check run.
///
/// # Errors
///
/// Any check failing (nothing is written then), or the download or the reset failing (the error
/// names the restore command). An attach check that fails after a verified download is only a
/// warning: the other firmware may keep SWD unreachable.
pub(super) fn flash_foreign(
    l: &'static Layout,
    probe: &Probe,
    root: &Path,
    image: &super::ForeignImage<'_>,
    backup: &Path,
    wait_s: u64,
    before_write: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    let (fmt, name) = foreign_format(image.format)?;
    let tmp = private_verified_copy(l, backup)?;
    for f in ["full.bin", "bond.bin", "lfs.bin"] {
        if !lists(tmp.path(), l, f)? {
            return Err(Error::from(format!(
                "--backup {}: {f} is not in the manifest; nothing was touched",
                backup.display()
            )));
        }
    }
    // The file that is checked is the file that is written.
    let copy = tmp.path().join(name);
    write_private(&copy, image.bytes)?;
    if matches!(fmt, Format::Elf | Format::Hex) {
        guard(root, fmt == Format::Hex, &copy)
            .map_err(|e| Error::from(format!("elf-guard refused the image: {e}")))?;
    }
    probe.check()?;
    for f in ["bond.bin", "lfs.bin"] {
        let now = probe.read_words(addr(l, f), size(l, f) / 4)?;
        if now != read_regular(&tmp.path().join(f))? {
            return Err(Error::from(format!(
                "{f}: the node's data differs from the backup (the backup is older than the \
                 node, or of another node); run cargo xtask backup again. Nothing was written"
            )));
        }
    }
    before_write()?;
    let restore = format!(
        "Put EmberMesh back with `cargo xtask restore {} --serial {} {}`",
        l.board,
        probe.selector(),
        backup.display()
    );
    probe.download(fmt, &copy).map_err(|e| {
        Error::from(format!(
            "flash --foreign: the download failed ({e}). {restore}"
        ))
    })?;
    clear_boot_marker(probe)
        .and_then(|()| probe.reset())
        .map_err(|e| {
            Error::from(format!(
                "flash --foreign: the image is written and verified, but clearing the boot marker \
                 or the reset failed ({e}). {restore}"
            ))
        })?;
    // The download was verified. The other firmware may keep SWD unreachable while it runs (it
    // may sleep or reuse the pins), so an attach failure here is not an error of the flash.
    match attach_check(probe, wait_s, "flashed") {
        Ok(()) => eprintln!("flash --foreign ok, attach ok after {wait_s}s"),
        Err(e) => eprintln!(
            "warning: {e}. The image was written and verified; the other firmware may keep SWD \
             unreachable. {restore}"
        ),
    }
    Ok(())
}

/// Flashes a foreign image to the nRF54L15 `board` on the probe `serial`; see [`flash_foreign`].
///
/// # Errors
///
/// See [`flash_foreign`]; also a probe selector that is missing or refused for the board.
pub fn run_flash_foreign(
    root: &Path,
    board: Board,
    serial: &str,
    image: &super::ForeignImage<'_>,
    backup: &Path,
    before_write: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    let probe = probe_for(board, Some(serial))?;
    announce(board, &probe, "flash --foreign");
    let wait = attach_wait(std::env::var("NRF54_ATTACH_WAIT_S").ok().as_deref())?;
    flash_foreign(
        layout(board),
        &probe,
        root,
        image,
        backup,
        wait,
        before_write,
    )
}

/// One step of `recover`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Erase the whole chip.
    EraseAll,
    /// Download a file of the verified copy, with readback verify.
    Download(Format, &'static str),
    /// Read `/lfs` back and compare with `lfs.bin`.
    CheckLfs,
    /// Reset the target.
    Reset,
    /// Tell the user something.
    Note(&'static str),
}

/// The steps of `recover`, in order. `/lfs` goes last, so nothing else can overwrite it.
fn recover_plan(l: &'static Layout, image: RecoverImage) -> Vec<Step> {
    let mut plan = vec![Step::EraseAll];
    match image {
        RecoverImage::StockHex => plan.push(Step::Download(Format::Hex, "stock.hex")),
        RecoverImage::Full => {
            plan.push(Step::Download(Format::Bin(addr(l, "full.bin")), "full.bin"))
        }
        RecoverImage::None => plan.push(Step::Note(
            "no stock image restored (no --stock-hex, no --restore-full): flash one before booting",
        )),
    }
    plan.extend([
        Step::Download(Format::Bin(addr(l, "lfs.bin")), "lfs.bin"),
        Step::CheckLfs,
        Step::Reset,
    ]);
    plan
}

/// `recover` refuses a `PROBE_RS` other than `probe-rs` unless `NRF54_TEST=1`.
fn check_recover_program(probe_rs: Option<&str>, test: Option<&str>) -> Result<()> {
    match probe_rs {
        Some(p) if !p.is_empty() && p != "probe-rs" && test != Some("1") => {
            Err(Error::from("refusing a non-default PROBE_RS"))
        }
        _ => Ok(()),
    }
}

pub(super) fn recover(
    l: &'static Layout,
    probe: &Probe,
    root: &Path,
    dir: &Path,
    image: RecoverImage,
) -> Result<()> {
    let tmp = private_verified_copy(l, dir)?;
    let t = tmp.path();
    match image {
        RecoverImage::Full if !lists(t, l, "full.bin")? => {
            return Err(Error::from(
                "--restore-full: full.bin is not in the manifest",
            ));
        }
        RecoverImage::StockHex => {
            if !lists(t, l, "stock.hex")? {
                return Err(Error::from("--stock-hex: stock.hex is not in the manifest"));
            }
            guard(root, true, &t.join("stock.hex"))
                .map_err(|_| Error::from("elf-guard refused stock.hex"))?;
        }
        _ => {}
    }
    probe.check()?;
    for step in recover_plan(l, image) {
        match step {
            Step::EraseAll => probe.erase_all()?,
            Step::Download(fmt, name) => probe.download(fmt, &t.join(name))?,
            Step::CheckLfs => {
                let back = probe.read_words(addr(l, "lfs.bin"), size(l, "lfs.bin") / 4)?;
                if back != read_regular(&t.join("lfs.bin"))? {
                    return Err(Error::from("/lfs readback differs from the backup"));
                }
            }
            Step::Reset => probe.reset()?,
            Step::Note(msg) => eprintln!("{msg}"),
        }
    }
    eprintln!("recover ok: /lfs restored and verified");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lay() -> &'static Layout {
        layout(Board::Xiao54)
    }

    #[test]
    fn the_lr2021_carrier_has_no_default_probe() {
        let lr = Board::Xiao54Lr2021;
        let e = require_serial(lr, None).unwrap_err().to_string();
        assert!(e.contains("--serial") && e.contains("is required"), "{e}");
        assert!(
            e.contains("no default probe") && e.contains(lr.name()),
            "{e}"
        );
        // probe_for refuses it too, whatever NRF54_PROBE says.
        assert!(probe_for(lr, None).is_err());
        // The xiao54 default probe is refused by hand too, in either case.
        for s in [DEFAULT_PROBE, &DEFAULT_PROBE.to_lowercase()] {
            let e = require_serial(lr, Some(s)).unwrap_err().to_string();
            assert!(e.contains("default probe of the xiao-nrf54l15"), "{e}");
            assert!(probe_for(lr, Some(s)).is_err());
        }
        assert!(require_serial(Board::Xiao54, Some(DEFAULT_PROBE)).is_ok());
        // A serial is accepted, and checked for form.
        assert!(probe_for(lr, Some("2886:0066:0123ABCD")).is_ok());
        let e = probe_for(lr, Some("nope")).unwrap_err().to_string();
        assert!(
            e.contains("VID:PID:SERIAL") && !e.contains("is required"),
            "{e}"
        );
        // The maintainers' xiao54 keeps its default.
        assert!(require_serial(Board::Xiao54, None).is_ok());
        assert!(require_serial(Board::Xiao54, Some("x")).is_ok());
    }

    #[test]
    fn attach_wait_parsing() {
        assert_eq!(attach_wait(None).unwrap(), 60);
        assert_eq!(attach_wait(Some("")).unwrap(), 60);
        assert_eq!(attach_wait(Some("0")).unwrap(), 0);
        assert_eq!(attach_wait(Some("7")).unwrap(), 7);
        for bad in ["-1", "5s", " 5", "99999999999999999999999"] {
            assert!(attach_wait(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn recover_plan_orders_the_steps() {
        use Step::*;
        assert_eq!(
            recover_plan(lay(), RecoverImage::StockHex),
            [
                EraseAll,
                Download(Format::Hex, "stock.hex"),
                Download(Format::Bin(addr(lay(), "lfs.bin")), "lfs.bin"),
                CheckLfs,
                Reset
            ]
        );
        assert_eq!(
            recover_plan(lay(), RecoverImage::Full)[1],
            Download(Format::Bin(0), "full.bin")
        );
        let none = recover_plan(lay(), RecoverImage::None);
        assert!(matches!(none[1], Note(m) if m.contains("flash one before booting")));
        // /lfs is the last write, and every plan erases first.
        for image in [
            RecoverImage::None,
            RecoverImage::Full,
            RecoverImage::StockHex,
        ] {
            let p = recover_plan(lay(), image);
            assert_eq!(p[0], EraseAll);
            assert_eq!(
                p[p.len() - 3],
                Download(Format::Bin(addr(lay(), "lfs.bin")), "lfs.bin")
            );
            assert_eq!(p.iter().filter(|s| **s == EraseAll).count(), 1);
        }
    }

    #[test]
    fn no_write_reaches_uicr() {
        const UICR: u32 = 0x00FF_D000;
        for f in lay().regions() {
            assert!(f.addr + f.size.unwrap() <= UICR);
        }
        const { assert!(GPREGRET1_ADDR > 0x5000_0000) };
        for addr in MARKER_ADDRS {
            assert!((0x2000_0000..0x2004_0000).contains(&addr), "{addr:#x}");
        }
    }

    /// The marker of every nRF54L15 image is cleared. The build holds each image to the stack
    /// size of the table, so an address worked out from it is the image's own.
    #[test]
    fn the_marker_of_every_image_is_cleared() {
        let marker = |stack_kib: u32| 0x2004_0000 - stack_kib * 1024 - 32 + 3 * 4;
        let mut used: Vec<u32> = crate::table::IMAGES
            .iter()
            .filter(|i| i.chip == crate::table::Chip::Nrf54l15)
            .flat_map(|i| [i.stack_kib(false), i.stack_kib(true)].map(marker))
            .collect();
        used.sort_unstable();
        used.dedup();
        let mut cleared = MARKER_ADDRS;
        cleared.sort_unstable();
        assert_eq!(used, cleared);
    }

    #[test]
    fn recover_refuses_a_foreign_probe_rs() {
        assert!(check_recover_program(None, None).is_ok());
        assert!(check_recover_program(Some(""), None).is_ok());
        assert!(check_recover_program(Some("probe-rs"), None).is_ok());
        let e = check_recover_program(Some("/x/stub"), None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("non-default PROBE_RS"));
        assert!(check_recover_program(Some("/x/stub"), Some("0")).is_err());
        assert!(check_recover_program(Some("/x/stub"), Some("1")).is_ok());
    }

    #[test]
    fn unverified_backups_are_refused_before_any_probe_use() {
        let d = std::env::temp_dir().join(format!("xtask-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let err = |d: &Path| {
            private_verified_copy(lay(), d)
                .err()
                .map(|e| e.to_string())
                .unwrap()
        };
        assert!(err(&d.join("missing")).contains("not a directory"));
        assert!(err(&d).contains("does not verify"));
        fs::write(
            d.join("lfs.bin"),
            vec![1u8; size(lay(), "lfs.bin") as usize],
        )
        .unwrap();
        make_manifest(&d, lay(), &["lfs.bin"]).unwrap();
        assert!(private_verified_copy(lay(), &d).is_ok());
        // A symlinked window and a wrong-size window are refused.
        fs::write(d.join("real"), vec![0u8; size(lay(), "bond.bin") as usize]).unwrap();
        if platform::try_symlink(&d.join("real"), &d.join("bond.bin")) {
            assert!(err(&d).contains("symlink"));
            fs::remove_file(d.join("bond.bin")).unwrap();
        }
        // A file the manifest does not list is not trusted: restore and recover check `lists`.
        fs::write(d.join("full.bin"), [0u8; 16]).unwrap();
        let tmp = private_verified_copy(lay(), &d).unwrap();
        assert!(!lists(tmp.path(), lay(), "full.bin").unwrap());
        // A listed file that was changed after the backup is refused.
        fs::write(
            d.join("lfs.bin"),
            vec![2u8; size(lay(), "lfs.bin") as usize],
        )
        .unwrap();
        assert!(err(&d).contains("SHA-256 mismatch"));
        fs::remove_dir_all(&d).unwrap();
    }
}
