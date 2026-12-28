//! The ESP32-S3 backend of `cargo xtask backup | restore | recover`, over `espflash` on the
//! board's USB-Serial-JTAG port, or on the Heltec V3 its CP2102 USB-UART bridge.
//!
//! The board is found by its MAC address only (`--serial`, the by-id port); the Heltec V3, whose
//! bridge's port name carries no MAC, also needs `--port`, its by-id path. Every job starts by
//! checking what `board-info` reports: an ESP32-S3, that MAC, and the layout's flash size, and
//! on the Heltec boards the embedded PSRAM of the chip's eFuse
//! (`em_flashrules::esp_psram_check`).
//!
//! - **backup:** read the whole flash twice into a private scratch directory; the two reads must
//!   agree. `full.bin` is that read, `bond.bin` and `lfs.bin` are cut from it. Then `board.txt`
//!   (with `device=<MAC>`) and, last, the manifest. Then reset the board.
//! - **restore:** verify a private copy of the backup, which must be for this board and, unless
//!   `--clone-identity`, this node; an image for another board in it stops a clone. Take a
//!   safety backup of the board as it is (stop if that fails; this node's own `full.bin` goes
//!   back whatever board the image on it is for), write `full.bin` from 0 in chunks, erasing its
//!   long erased runs (see [`chunks`]) (with `--data-only`: `bond.bin`, then `lfs.bin`), read
//!   each written window back and compare SHA-256, reset.
//! - **recover:** as restore of `full.bin`, but erase the whole flash first and read all of it
//!   back. There is no safety backup of the backup's own node: use `restore` while that works.
//!
//! Nothing here writes outside the flash, and the only partial erase is of the bond store and
//! `/lfs` ([`erase_data`], for `flash --erase-data`).

mod chunks;
pub mod espflash;
#[cfg(test)]
mod sim;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub use espflash::{ChipInfo, EspTool, Espflash, mac_arg, mac_colon, mac_hex, port_for, uart_port};

use super::args::{BackupCommand, RecoverImage};
use super::hash::sha256_hex;
use super::layout::{ESP32S3, Layout, check_csv};
use super::manifest::{BOARD_FILE, lists};
use super::nrf52::utc_stamp;
use super::safety::check_device as safety_check_device;
use super::safety::{
    OutDir, PrivateDir, TEXT_MAX, allow_no_git_from_env, copy_verified, install_signal_cleanup,
    private_in, read_regular_max, safety_dir_for, write_private,
};
use crate::platform;
use crate::table::Board;
use crate::{Error, Result};
use espflash::window;

/// The files of an ESP32-S3 backup, in the order they are staged.
const FILES: [&str; 3] = ["lfs.bin", "bond.bin", "full.bin"];

/// The names an ESP32-S3 backup may contain, which an interrupted one removes again.
fn backup_names() -> Vec<&'static str> {
    FILES.into_iter().chain([BOARD_FILE]).collect()
}

/// What a refusal of the wrong board says. The board is not reset: that would write a register
/// of a chip that is not the one asked for.
const LEFT: &str = "the board was left in its ROM loader; press its reset button";

/// Checks what the board says it is: an ESP32-S3, with this MAC and the layout's flash size,
/// and on the boards that are checked against it, the PSRAM of the board (a PSRAM that could
/// not be read only warns).
///
/// # Errors
///
/// The board does not answer, or it is not the board asked for. Nothing has been written then.
/// A board behind a USB-UART bridge is reset into its firmware (the reset writes nothing to the
/// chip); one on its USB-Serial-JTAG port is left in its ROM loader.
pub fn check_target(tool: &dyn EspTool, l: &Layout, mac: &[u8; 6]) -> Result<ChipInfo> {
    let (_, size) = window(l, "full.bin")?;
    let info = tool.board_info()?;
    match target_refusal(l, size, mac, &info) {
        None => Ok(info),
        Some(why) => Err(match tool.reset_refused() {
            Ok(true) => Error::from(format!("{why}; the board was reset")),
            Ok(false) => Error::from(format!("{why}; {LEFT}")),
            Err(e) => Error::from(format!(
                "{why}; also, the reset failed ({e}): press the reset button"
            )),
        }),
    }
}

/// Why `info` is not the board `l` with this MAC and `size` bytes of flash, if it is not. Prints
/// the warning of a PSRAM that was not read.
fn target_refusal(l: &Layout, size: u32, mac: &[u8; 6], info: &ChipInfo) -> Option<String> {
    use em_flashrules::PsramCheck;
    if info.chip != ESP32S3 {
        return Some(format!("the board is an {}, not an {ESP32S3}", info.chip));
    }
    if info.mac != *mac {
        return Some(format!(
            "the board reports MAC {}, not {}",
            mac_colon(&info.mac),
            mac_colon(mac)
        ));
    }
    if info.flash_size != size {
        return Some(format!(
            "the board has {} KiB of flash, a {} has {} KiB: is this the right board?",
            info.flash_size / 1024,
            l.board,
            size / 1024
        ));
    }
    let spec = em_flashrules::board(l.board.name())?;
    match em_flashrules::esp_psram_check(spec, info.psram) {
        PsramCheck::NotChecked | PsramCheck::Match => None,
        PsramCheck::Unread { expected } => {
            eprintln!(
                "warning: the chip's embedded PSRAM is unknown, so it was not checked against \
                 {}'s ({}). What still stands is the flash size check (it tells an 8 MB board \
                 such as the V3 from a 16 MB one such as the V4) and the image's own boot guard \
                 (it halts the image only on a chip whose octal PSRAM does not fit it): make \
                 sure this is a {}",
                l.board,
                expected.label(),
                l.board
            );
            None
        }
        PsramCheck::Contradiction {
            expected,
            found,
            looks_like,
        } => {
            let like = looks_like.map_or_else(
                || "none of the Heltec boards".to_owned(),
                |b| format!("a {b}"),
            );
            // A chip with no PSRAM is a Heltec V3's or a T-Beam Supreme's: the eFuse cannot
            // tell them apart.
            let twin = if found == em_flashrules::EmbeddedPsram::Absent {
                " (a lilygo-tbeam-supreme has the same chip as a heltec-v3)"
            } else {
                ""
            };
            Some(format!(
                "the chip reports {} in its eFuse, but a {} has {}: this looks like {like}, not \
                 a {}{twin}. Nothing was written",
                found.label(),
                l.board,
                expected.label(),
                l.board
            ))
        }
    }
}

/// Reads `len` bytes at `addr` through a new file in `dir`, which is removed again.
fn read_window(tool: &dyn EspTool, dir: &Path, tag: &str, addr: u32, len: u32) -> Result<Vec<u8>> {
    let path = dir.join(format!("{tag}.read"));
    tool.read_flash(addr, len, &path)?;
    let data = read_regular_max(&path, u64::from(len));
    let _ = fs::remove_file(&path);
    let data = data?;
    if data.len() != len as usize {
        return Err(Error::from(format!(
            "{tag}: read {} bytes, expected {len}",
            data.len()
        )));
    }
    Ok(data)
}

/// Reads the whole flash twice; the reads must agree.
fn read_twice(tool: &dyn EspTool, l: &Layout, dir: &Path) -> Result<Vec<u8>> {
    let (addr, len) = window(l, "full.bin")?;
    eprintln!("reading full.bin ({len} bytes), twice");
    let t = Instant::now();
    let a = read_window(tool, dir, "full-a", addr, len)?;
    eprintln!("first read: {:.1} s", t.elapsed().as_secs_f64());
    let b = read_window(tool, dir, "full-b", addr, len)?;
    if a != b {
        return Err(Error::from(
            "full.bin: two reads of the flash differ; nothing was kept",
        ));
    }
    Ok(a)
}

/// The bytes of `name`'s window within a read of the whole flash.
fn cut<'a>(l: &Layout, full: &'a [u8], name: &str) -> Result<&'a [u8]> {
    let (a, n) = window(l, name)?;
    full.get(a as usize..(a + n) as usize)
        .ok_or_else(|| Error::from(format!("{name}: outside the read")))
}

/// Reads the board into the staging area of `dir` and finishes the backup there. `any_image`: do
/// not check which board the image on it is for ([`check_label`]).
fn read_into(
    tool: &dyn EspTool,
    l: &Layout,
    mac: &[u8; 6],
    mut dir: OutDir,
    source: &str,
    any_image: bool,
) -> Result<PathBuf> {
    let full = read_twice(tool, l, dir.scratch())?;
    if !any_image {
        check_label(l, &full, mac)?;
    }
    for name in FILES {
        let data = cut(l, &full, name)?;
        dir.stage(name, data)?;
    }
    dir.finish(l, source, &mac_hex(mac))
}

/// After a failure that changed nothing: try to start the firmware again, and report the
/// failure either way. The chip is in its ROM loader after every `espflash` step, so every
/// refusal and failure once the board has been talked to goes through here.
fn reset_after(tool: &dyn EspTool, e: Error) -> Error {
    match tool.hard_reset() {
        Ok(()) => Error::from(format!("{e}; the board was reset")),
        Err(e2) => Error::from(format!(
            "{e}; also, the reset failed ({e2}): press the reset button"
        )),
    }
}

/// Runs `f`, which talks to the board; a failure resets the board ([`reset_after`]).
fn contacting<T>(tool: &dyn EspTool, f: impl FnOnce() -> Result<T>) -> Result<T> {
    f().map_err(|e| reset_after(tool, e))
}

/// `backup`: see the module docs. Returns the backup directory.
///
/// # Errors
///
/// The directory is not new and empty or git could track it, the board is not the one asked for,
/// or a read fails or two reads differ. No file of an unfinished backup stays behind.
pub fn backup(
    tool: &dyn EspTool,
    l: &Layout,
    mac: &[u8; 6],
    out: &Path,
    allow_no_git: bool,
) -> Result<PathBuf> {
    window(l, "full.bin")?;
    let dir = OutDir::prepare(out, backup_names(), allow_no_git)?;
    check_target(tool, l, mac)?;
    let path = contacting(tool, || {
        read_into(tool, l, mac, dir, "xtask backup (espflash)", false)
    })?;
    tool.hard_reset().map_err(|e| {
        Error::from(format!(
            "the backup in {} is complete and verified, but the reset failed ({e}): press the \
             reset button",
            path.display()
        ))
    })?;
    Ok(path)
}

// ---------------------------------------------------------------------------------------------
// A verified private copy of a backup

/// A backup, copied into a private directory inside it and verified there.
pub struct Verified {
    tmp: PrivateDir,
    /// The `device` line of `board.txt`: the MAC of the node the backup was read from.
    device: Option<String>,
}

impl Verified {
    fn path(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn has(&self, l: &Layout, name: &str) -> Result<bool> {
        lists(self.tmp.path(), l, name)
    }

    /// The verified bytes of the file `name` of the backup.
    ///
    /// # Errors
    ///
    /// The file cannot be read.
    pub fn read(&self, l: &Layout, name: &str) -> Result<Vec<u8>> {
        let (_, n) = window(l, name)?;
        read_regular_max(&self.path(name), u64::from(n))
    }
}

/// Copies the backup into a private directory in it, verifies the manifest and `board.txt` on
/// the copies, and checks that `full.bin` agrees with `bond.bin` and `lfs.bin`. What is verified
/// is what is written; every read is capped at the size of the layout.
fn load_verified(dir: &Path, l: &Layout) -> Result<Verified> {
    let (tmp, device) = copy_verified(dir, l, &FILES, dir, ".xtask-esp32s3.")?;
    let v = Verified { tmp, device };
    if v.has(l, "full.bin")? {
        let full = v.read(l, "full.bin")?;
        for name in ["bond.bin", "lfs.bin"] {
            if v.has(l, name)? && v.read(l, name)? != cut(l, &full, name)? {
                return Err(Error::from(format!(
                    "the backup's {name} differs from its window in full.bin; refusing"
                )));
            }
        }
    }
    Ok(v)
}

/// A backup belongs to the node it was read from; see [`super::safety::check_device`].
fn check_device(v: &Verified, mac: &[u8; 6], clone: bool) -> Result<()> {
    safety_check_device(v.device.as_deref(), &mac_hex(mac), clone)
}

/// Whether the backup was read from the node `mac`.
fn is_of(v: &Verified, mac: &[u8; 6]) -> bool {
    v.device.as_deref() == Some(mac_hex(mac).as_str())
}

/// Checks the image in the backup before the backup goes to the node `mac`. The safety backup that
/// [`restore`] takes can hold an image for another board. That may go back to its own node, with a
/// warning, but not to another one, whose pins it would drive wrongly. `data_only`: the image is
/// not written, so it is enough that it keeps its data where `l` has it.
///
/// # Errors
///
/// The backup holds an image for another board, and is of another node or, with `data_only`, has
/// the bond store and `/lfs` elsewhere.
fn check_image(l: &Layout, v: &Verified, mac: &[u8; 6], data_only: bool) -> Result<()> {
    if !v.has(l, "full.bin")? {
        return Ok(());
    }
    let full = v.read(l, "full.bin")?;
    let Some(wrong) = wrong_image(l, &full)? else {
        return Ok(());
    };
    let (board, image) = (l.board, wrong.name(l));
    let our_table = full
        .get(TABLE_ADDR as usize..(TABLE_ADDR + TABLE_LEN) as usize)
        .is_some_and(|t| check_table(l, t) == TableVerdict::Ours);
    const KEEP: &str = "Nothing was touched. Keep the backup, it may be the only copy of that \
                        node's identity";
    if data_only {
        return if our_table {
            Ok(())
        } else {
            Err(Error::from(format!(
                "restore --data-only: this backup holds {image}, which keeps its data elsewhere \
                 than one for {board}, so its bond.bin and lfs.bin may not be the node's bond \
                 store and /lfs. {KEEP}"
            )))
        };
    }
    if is_of(v, mac) {
        eprintln!(
            "warning: this backup holds {image}, not one for {board}, and puts it back as it was. \
             For an image for {board} use a backup from before that image"
        );
        return Ok(());
    }
    let data = if our_table {
        format!(
            ". `cargo xtask restore {board} {} <dir> --data-only --clone-identity` moves its \
             identity and data alone, to a node that runs an image for {board}",
            node_args(board, mac)
        )
    } else {
        String::new()
    };
    Err(Error::from(format!(
        "this backup holds {image}, not one for {board}: on another node it would drive the pins \
         wrongly. {KEEP}{data}"
    )))
}

/// Checks that `dir` is a verified full backup of this very node (no clone): the gate before
/// anything replaces or erases the node's data (`flash --erase-data --backup <dir>`, and a flash
/// over a foreign image). Returns the verified backup, so the caller can compare it with what
/// the node holds now.
///
/// # Errors
///
/// The backup does not verify, is for another board or node, or has no `full.bin`.
pub fn check_backup_for(l: &Layout, dir: &Path, mac: &[u8; 6]) -> Result<Verified> {
    let v = load_verified(dir, l)
        .map_err(|e| Error::from(format!("--backup {}: {e}", dir.display())))?;
    if !is_of(&v, mac) {
        return Err(Error::from(format!(
            "--backup {}: not a backup of {}; nothing was touched",
            dir.display(),
            mac_colon(mac)
        )));
    }
    if !v.has(l, "full.bin")? {
        return Err(Error::from(format!(
            "--backup {}: has no full.bin; nothing was touched",
            dir.display()
        )));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------------------------
// restore and recover

/// The options of a `restore` run.
#[derive(Debug, Clone)]
pub struct RestoreRun<'a> {
    /// The backup directory.
    pub dir: &'a Path,
    /// Write only `bond.bin` and `lfs.bin`, not `full.bin`.
    pub data_only: bool,
    /// Where the safety backup goes (default: `<dir>.before-<UTC>`).
    pub safety: Option<&'a Path>,
    /// Whether a directory git cannot be asked about is accepted.
    pub allow_no_git: bool,
    /// The UTC stamp for the safety directory name.
    pub stamp: String,
    /// Accept a backup read from another node.
    pub clone_identity: bool,
}

/// Writes `name` of the verified backup and reads its window back. Returns an error that says
/// which window differs. The read-back goes to `scratch`. `full.bin` goes in steps, see
/// [`write_full`]; the data windows are written whole.
/// `erased` says the flash was erased whole just before (`recover`), so erase steps are skipped.
fn write_and_check(
    tool: &dyn EspTool,
    l: &Layout,
    v: &Verified,
    scratch: &Path,
    name: &str,
    erased: bool,
) -> Result<()> {
    let (addr, len) = window(l, name)?;
    let image = v.read(l, name)?;
    if name == "full.bin" {
        write_full(tool, addr, &image, scratch, erased)?;
    } else {
        tool.write_bin(addr, &v.path(name))?;
    }
    let back = read_window(tool, scratch, name, addr, len)?;
    if sha256_hex(&back) != sha256_hex(&image) {
        let at = chunks::first_difference(&image, &back).map_or(String::new(), |d| {
            format!(
                " (first difference in the sector at {:#x})",
                u64::from(addr) + d as u64
            )
        });
        return Err(Error::from(format!(
            "{name} reads back differently from the backup{at}"
        )));
    }
    eprintln!("{name}: written, read back, SHA-256 matches");
    Ok(())
}

/// Writes the whole-flash `image` that starts at flash address `base`, by the plan of
/// [`chunks::plan`]: runs of erased flash are erased, the rest is written in chunks, each from a
/// private file in `scratch`. Nothing but the image's own window is touched, and the steps cover
/// it all, so the flash then holds the image whatever it held before. With `erased` (the whole
/// flash was just erased) the erase steps are skipped, as they would change nothing.
///
/// # Errors
///
/// A step fails. The error names the address range from the start of that step to the end of the
/// image: that is what may not be written; everything before it is. The chip is left in its ROM
/// loader with a mixed image, so the caller must not reset it. Running the same command again
/// writes it all again.
fn write_full(
    tool: &dyn EspTool,
    base: u32,
    image: &[u8],
    scratch: &Path,
    erased: bool,
) -> Result<()> {
    let steps = chunks::plan(image);
    let total = steps.len();
    let to_u32 = |n: usize| {
        u32::try_from(n).map_err(|_| Error::from("full.bin: a step is outside the address space"))
    };
    let file = scratch.join("chunk.write");
    for (i, step) in steps.iter().enumerate() {
        let (addr, len) = (base + to_u32(step.addr())?, to_u32(step.len())?);
        let done = match *step {
            chunks::Step::Erase { .. } if erased => continue,
            chunks::Step::Erase { .. } => {
                // The plan only erases what the image holds as 0xFF; check it once more, as an
                // erase is the one step that destroys what is there.
                if image[step.addr()..step.end()].iter().any(|b| *b != 0xFF) {
                    return Err(Error::from(format!(
                        "restore plan error: erase of {addr:#x} (+{len:#x}) over data; \
                         nothing was erased"
                    )));
                }
                tool.erase_blank(addr, len)
            }
            chunks::Step::Write { .. } => {
                let data = &image[step.addr()..step.end()];
                let _ = fs::remove_file(&file);
                let written = write_private(&file, data).and_then(|()| tool.write_bin(addr, &file));
                let _ = fs::remove_file(&file);
                written
            }
        };
        if let Err(e) = done {
            return Err(Error::from(format!(
                "{e} (step {} of {total}: {} {addr:#x}..{:#x}). Flash from {addr:#x} to {:#x} may \
                 not be written, and the flash now holds a mix of old and new data. Do not reset \
                 or unplug the board; run the same command again to finish",
                i + 1,
                if matches!(step, chunks::Step::Erase { .. }) {
                    "erase"
                } else {
                    "write"
                },
                u64::from(addr) + u64::from(len),
                u64::from(base) + image.len() as u64,
            )));
        }
        eprintln!(
            "step {} of {total}: {} {addr:#x}..{:#x}",
            i + 1,
            if matches!(step, chunks::Step::Erase { .. }) {
                "erased"
            } else {
                "written"
            },
            u64::from(addr) + u64::from(len)
        );
    }
    Ok(())
}

/// Takes the safety backup of the board as it is into `safety` (stop if that fails). `any_image` as
/// in [`read_into`].
fn take_safety(
    tool: &dyn EspTool,
    l: &Layout,
    mac: &[u8; 6],
    safety: OutDir,
    path: &Path,
    any_image: bool,
) -> Result<()> {
    check_target(tool, l, mac)?;
    contacting(tool, || {
        read_into(
            tool,
            l,
            mac,
            safety,
            "xtask restore (safety backup, espflash)",
            any_image,
        )
        .map_err(|e| {
            Error::from(format!(
                "the safety backup failed, nothing was changed: {e}"
            ))
        })
    })?;
    eprintln!("safety backup: {}", path.display());
    Ok(())
}

/// `restore`: see the module docs.
///
/// # Errors
///
/// The backup does not verify, does not belong here or would put an image for another board on
/// another node, the safety backup fails (nothing is changed then), `--data-only` finds an image
/// for another board or a partition table that is not ours, or a write does not read back as the
/// backup.
pub fn restore(tool: &dyn EspTool, l: &Layout, mac: &[u8; 6], run: &RestoreRun<'_>) -> Result<()> {
    // Nothing touches the board before the backup and the safety directory are in order.
    let v = load_verified(run.dir, l)?;
    check_device(&v, mac, run.clone_identity)?;
    let names: &[&str] = if run.data_only {
        &["bond.bin", "lfs.bin"]
    } else {
        &["full.bin"]
    };
    for name in names {
        if !v.has(l, name)? {
            return Err(Error::from(format!(
                "the backup has no {name}; nothing was touched"
            )));
        }
    }
    check_image(l, &v, mac, run.data_only)?;
    let safety_path = match run.safety {
        Some(p) => p.to_path_buf(),
        None => safety_dir_for(run.dir, &run.stamp),
    };
    let safety = OutDir::prepare(&safety_path, backup_names(), run.allow_no_git)?;
    // The node's own backup says which board this is, so a wrong image on the node must not stop
    // the way back. A clone has only the image to tell, and --data-only would leave the wrong
    // image on the node and start it.
    let any_image = is_of(&v, mac) && !run.clone_identity && !run.data_only;
    take_safety(tool, l, mac, safety, &safety_path, any_image)?;

    let scratch = private_in(run.dir)?;
    if run.data_only {
        // The backup's windows are where the firmware that wrote them kept the data. If the node
        // now has another layout, they are not the bond store and /lfs of this node.
        contacting(tool, || {
            let table = read_window(tool, scratch.path(), "table", TABLE_ADDR, TABLE_LEN)?;
            match check_table(l, &table) {
                TableVerdict::Ours => Ok(()),
                TableVerdict::Foreign(why) => Err(Error::from(format!(
                    "restore --data-only: the node runs a foreign layout ({why}), so the \
                     backup's windows are not its bond store and /lfs. Nothing was written; the \
                     board as it is, is in {}. Use a full restore (without --data-only)",
                    safety_path.display()
                ))),
            }
        })?;
    }
    for name in names {
        write_and_check(tool, l, &v, scratch.path(), name, false).map_err(|e| {
            Error::from(format!(
                "restore stopped: {e}. Run the same command again to finish; the board as it \
                 was is in {}",
                safety_path.display()
            ))
        })?;
    }
    tool.hard_reset().map_err(|e| {
        Error::from(format!(
            "the backup is restored and verified, but the reset failed ({e}): press the reset \
             button"
        ))
    })?;
    Ok(())
}

/// The options of a `recover` run.
#[derive(Debug, Clone)]
pub struct RecoverRun<'a> {
    /// The backup directory.
    pub dir: &'a Path,
    /// Accept a backup read from another node (the board is then backed up first).
    pub clone_identity: bool,
    /// Whether a directory git cannot be asked about is accepted.
    pub allow_no_git: bool,
    /// The UTC stamp for the safety directory name.
    pub stamp: String,
}

/// `recover`: see the module docs.
///
/// # Errors
///
/// The backup does not verify, does not belong here or would put an image for another board on
/// another node, the safety backup of a cloned recover fails (nothing is changed then), or the
/// flash does not read back as `full.bin` after the write.
pub fn recover(tool: &dyn EspTool, l: &Layout, mac: &[u8; 6], run: &RecoverRun<'_>) -> Result<()> {
    let v = load_verified(run.dir, l)?;
    check_device(&v, mac, run.clone_identity)?;
    if !v.has(l, "full.bin")? {
        return Err(Error::from(
            "recover: full.bin is not in the manifest; nothing was touched",
        ));
    }
    check_image(l, &v, mac, false)?;
    // A backup of another node replaces this node's identity: keep the board as it is first.
    let own = is_of(&v, mac);
    let safety_path = safety_dir_for(run.dir, &run.stamp);
    if own {
        check_target(tool, l, mac)?;
    } else {
        let safety = OutDir::prepare(&safety_path, backup_names(), run.allow_no_git)?;
        take_safety(tool, l, mac, safety, &safety_path, false)?;
    }
    let scratch = private_in(run.dir)?;
    eprintln!("erasing the whole flash, then writing full.bin");
    tool.erase_flash()
        .and_then(|()| write_and_check(tool, l, &v, scratch.path(), "full.bin", true))
        .map_err(|e| {
            Error::from(format!(
                "recover stopped: {e}. Run the same command again to finish"
            ))
        })?;
    tool.hard_reset().map_err(|e| {
        Error::from(format!(
            "the flash is recovered and verified, but the reset failed ({e}): press the reset \
             button"
        ))
    })?;
    Ok(())
}

/// A window of the flash that [`check_current`] compares: a name for messages, address, length.
type Window = (&'static str, u32, u32);

/// The window of the backup file `name` (`bond.bin`, `lfs.bin`) as a [`Window`].
fn data_window(l: &Layout, name: &'static str) -> Result<Window> {
    let (addr, len) = window(l, name)?;
    Ok((name, addr, len))
}

/// Checks that the backup is as current as the node: each window of the flash must hold what
/// the backup's `full.bin` holds there. Returns what was read, in the order of `windows`. `what`
/// completes the refusal ("Nothing was erased", "Nothing was written").
///
/// # Errors
///
/// A read fails, a window is outside `full.bin`, or the node holds something else than the
/// backup in a window.
fn check_current(
    tool: &dyn EspTool,
    full: &[u8],
    scratch: &Path,
    windows: &[Window],
    what: &str,
) -> Result<Vec<Vec<u8>>> {
    let mut read = Vec::with_capacity(windows.len());
    for &(name, addr, len) in windows {
        let then = full
            .get(addr as usize..addr as usize + len as usize)
            .ok_or_else(|| Error::from(format!("{name}: outside the backup's full.bin")))?;
        let now = read_window(tool, scratch, name, addr, len)?;
        if sha256_hex(&now) != sha256_hex(then) {
            return Err(Error::from(format!(
                "{name}: the backup is older than the node's data; run cargo xtask backup \
                 again. Nothing was {what}"
            )));
        }
        read.push(now);
    }
    Ok(read)
}

/// Erases the bond store and `/lfs` (and checks they read back erased), for `flash --erase-data`:
/// a first install over a firmware whose data does not fit, or a fresh identity. `backup` must be
/// a verified full backup of this node ([`check_backup_for`]), and as current as the node: the
/// bond store and `/lfs` of the node must be what the backup holds, or nothing is erased. The
/// chip is left in its ROM loader, for the flash that follows.
///
/// # Errors
///
/// The backup is not of this node or is older than its data, the board is not the one asked for,
/// or an erase fails. A failure resets the board.
#[cfg(test)]
pub fn erase_data(tool: &dyn EspTool, l: &Layout, mac: &[u8; 6], backup: &Path) -> Result<()> {
    let v = check_backup_for(l, backup, mac)?;
    check_target(tool, l, mac)?;
    contacting(tool, || erase_data_of(tool, l, &v, backup))
}

/// [`erase_data`] after the backup is verified and the board checked.
fn erase_data_of(tool: &dyn EspTool, l: &Layout, v: &Verified, backup: &Path) -> Result<()> {
    let full = v.read(l, "full.bin")?;
    let scratch = private_in(backup)?;
    // Nothing is erased unless the backup holds what is about to be erased.
    let data = [data_window(l, "bond.bin")?, data_window(l, "lfs.bin")?];
    check_current(tool, &full, scratch.path(), &data, "erased")?;
    for name in ["bond.bin", "lfs.bin"] {
        let (addr, len) = window(l, name)?;
        tool.erase_region(addr, len)?;
        let back = read_window(tool, scratch.path(), name, addr, len)?;
        if back.iter().any(|b| *b != 0xFF) {
            return Err(Error::from(format!("{name}: not erased after the erase")));
        }
        eprintln!("{name}: erased");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// flash

/// Where the ESP-IDF partition table is, and how long.
const TABLE_ADDR: u32 = 0x8000;
const TABLE_LEN: u32 = 0x1000;
/// An entry of the table: 32 bytes, starting with these magic bytes.
const ENTRY_LEN: usize = 32;
const ENTRY_MAGIC: [u8; 2] = [0xAA, 0x50];

/// The options of `flash` that only the ESP32-S3 has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FlashOpts<'a> {
    /// Erase the bond store and `/lfs` before flashing (needs `backup`).
    pub erase_data: bool,
    /// A verified full backup of this node.
    pub backup: Option<&'a Path>,
    /// `--port`: the by-id port of a board behind a USB-UART bridge ([`needs_port`]).
    pub port: Option<&'a Path>,
}

impl FlashOpts<'_> {
    /// Whether `--erase-data` or `--backup` was given.
    pub fn any(&self) -> bool {
        self.erase_data || self.backup.is_some()
    }

    /// The one place that says where these options belong: they are for the ESP32-S3 boards,
    /// `--erase-data` needs `--backup`, and `--port` is only for a bridge board.
    ///
    /// # Errors
    ///
    /// An option is given for another chip or board, or `--erase-data` has no backup.
    pub fn check_board(&self, board: Board) -> Result<()> {
        if self.port.is_some() && !needs_port(board) {
            check_port_arg(board, None, self.port)?;
        }
        if self.any() && super::layout::layout(board).chip != ESP32S3 {
            return Err(Error::from(format!(
                "--erase-data and --backup are for the ESP32-S3 boards, not {board}"
            )));
        }
        if self.erase_data && self.backup.is_none() {
            return Err(Error::from(
                "--erase-data needs --backup <dir>, a verified backup of the node (cargo xtask \
                 backup)",
            ));
        }
        Ok(())
    }
}

/// What the partition table of the flash says about the image on the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableVerdict {
    /// An ESP-IDF table whose `bonds` and `lfs` rows are this layout's windows.
    Ours,
    /// Anything else, with the reason.
    Foreign(String),
}

/// Reads the ESP-IDF partition table in `table` (the 0x1000 bytes at 0x8000) and compares its
/// `bonds` and `lfs` rows with the layout's windows. The reason holds offsets and sizes only,
/// never flash content.
pub fn check_table(l: &Layout, table: &[u8]) -> TableVerdict {
    let mut rows: Vec<(&[u8], u32, u32)> = Vec::new();
    let mut found = false;
    for e in table.as_chunks::<ENTRY_LEN>().0 {
        if e[..2] != ENTRY_MAGIC {
            break;
        }
        found = true;
        let word = |i: usize| u32::from_le_bytes([e[i], e[i + 1], e[i + 2], e[i + 3]]);
        let label = e[12..28].split(|b| *b == 0).next().unwrap_or(&[]);
        rows.push((label, word(4), word(8)));
    }
    if !found {
        return TableVerdict::Foreign("it has no ESP-IDF partition table".to_owned());
    }
    for (label, name) in [("bonds", "bond.bin"), ("lfs", "lfs.bin")] {
        let Ok((addr, len)) = window(l, name) else {
            return TableVerdict::Foreign(format!("{} has no {name} window", l.board));
        };
        match rows.iter().find(|r| r.0 == label.as_bytes()) {
            Some(r) if (r.1, r.2) == (addr, len) => {}
            Some(r) => {
                return TableVerdict::Foreign(format!(
                    "its `{label}` partition is at {:#x} (size {:#x}), ours at {addr:#x} (size \
                     {len:#x})",
                    r.1, r.2
                ));
            }
            None => {
                return TableVerdict::Foreign(format!("its partition table has no `{label}` row"));
            }
        }
    }
    TableVerdict::Ours
}

/// The prefix of the names of the images built for `board`.
fn bin_prefix(board: Board) -> &'static str {
    match board {
        Board::XiaoEsp32s3 => "xiao_esp32s3",
        Board::Rak3112 => "rak3112",
        Board::LilygoTdeck => "lilygo_tdeck",
        Board::HeltecV3 => "heltec_v3",
        Board::HeltecV4 => "heltec_v4",
        Board::HeltecV4R8 => "heltec_v4r8",
        Board::LilygoTbeam1w => "lilygo_tbeam_1w",
        Board::StationG2 => "station_g2",
        Board::LilygoTbeamSupreme => "lilygo_tbeam_supreme",
        _ => "",
    }
}

/// Checks that `elf` is an ELF for the Xtensa and that it was built for `board`: its file name
/// starts with the board's image prefix (`xiao_esp32s3_`, `rak3112_`, `lilygo_tdeck_`;
/// `bringup_esp` is for any). An image for another board would pass every other check, since
/// all have an ESP32-S3.
///
/// # Errors
///
/// It is not an Xtensa ELF, or its name is not the board's.
pub fn check_elf(board: Board, elf: &Path) -> Result<()> {
    use std::io::Read;
    let mut head = Vec::new();
    fs::File::open(elf)
        .and_then(|f| f.take(20).read_to_end(&mut head))
        .map_err(|e| Error::from(format!("{}: {e}", elf.display())))?;
    // "\x7fELF", little-endian 32-bit (bytes 4 and 5), e_machine (bytes 18..20) EM_XTENSA = 94.
    if head.len() < 20
        || head[..4] != *b"\x7fELF"
        || head[4] != 1
        || head[5] != 1
        || u16::from_le_bytes([head[18], head[19]]) != 94
    {
        return Err(Error::from(format!(
            "{} is not an Xtensa ELF; refusing",
            elf.display()
        )));
    }
    let stem = elf
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = bin_prefix(board);
    if !(stem.starts_with(&format!("{prefix}_")) || stem.starts_with("bringup_esp")) {
        return Err(Error::from(format!(
            "{} is not an image for {board}: its name does not start with `{prefix}_`; refusing",
            elf.display()
        )));
    }
    Ok(())
}

/// The `otadata` row of the partition CSV `text` as `(offset, size)`, or `None` for a table
/// without OTA rows (one `factory` app). The window is the table's own, not a constant here.
///
/// # Errors
///
/// More than one `otadata` row, a row that is not `data, ota` with five columns and a numeric
/// offset and size, or a window [`espflash::check_otadata_window`] refuses.
fn otadata_window(l: &Layout, text: &str) -> Result<Option<(u32, u32)>> {
    fn num(s: &str) -> Option<u32> {
        match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            Some(h) => u32::from_str_radix(h, 16).ok(),
            None => s.parse().ok(),
        }
    }
    let mut found = None;
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if cols[0] != "otadata" {
            continue;
        }
        let window = match cols[..] {
            [_, "data", "ota", off, size] => num(off).zip(num(size)),
            _ => None,
        };
        let (Some(window), None) = (window, found) else {
            return Err(Error::from(
                "the partition table has a repeated or malformed `otadata` row (want one `data, \
                 ota, <offset>, <size>` row); refusing",
            ));
        };
        found = Some(window);
    }
    if let Some((addr, len)) = found {
        espflash::check_otadata_window(l, addr, len)?;
    }
    Ok(found)
}

/// The project name the T-Deck images carry in their app descriptor (`fw-esp`'s
/// `TDECK_PROJECT_NAME`). The RAK3112 has the same partition table, so the table check cannot
/// tell the two boards apart; this name can.
pub const TDECK_PROJECT: &str = "embermesh-tdeck-companion";
/// The project name of the T-Deck images built before the descriptor carried the firmware
/// version: a node flashed with one of those still counts as a T-Deck.
pub const TDECK_PROJECT_LEGACY: &str = "lilygo-tdeck";
/// The ESP-IDF app descriptor's magic word (the tests build descriptors).
#[cfg(test)]
const APP_DESC_MAGIC: u32 = 0xABCD_5432;
/// Where the app descriptor sits in an app image (the tests build descriptors).
#[cfg(test)]
const APP_DESC_AT: usize = 0x20;
/// Where the descriptor's 32-byte project name sits in the image (the tests build descriptors).
#[cfg(test)]
const PROJECT_AT: usize = APP_DESC_AT + 0x30;
/// How much of an app slot is read to see its descriptor.
const APP_HEAD_LEN: u32 = em_flashrules::ESP_APP_HEAD_LEN as u32;

/// The rules of `board` in `em-flashrules`.
fn rules_spec(board: Board) -> Result<&'static em_flashrules::BoardSpec> {
    em_flashrules::board(board.name())
        .ok_or_else(|| Error::from(format!("the flash rules do not know {board}")))
}

/// The other ESP32-S3 boards, of `l`'s flash size, whose own partition table `table` is (by its
/// bond store and `/lfs` rows, as [`check_table`] compares them): an EmberMesh node of another
/// board, such as a Heltec V3 (its own 8 MB table) read as a XIAO ESP32-S3. Boards that share a
/// table (the RAK3112, the T-Deck, the Heltec V4 and V4-R8) list each other.
fn other_boards_of_table(l: &Layout, table: &[u8]) -> Vec<Board> {
    let size = window(l, "full.bin").ok();
    Board::ALL
        .into_iter()
        .filter(|b| *b != l.board)
        .filter(|b| {
            let o = super::layout::layout(*b);
            o.chip == ESP32S3
                && window(o, "full.bin").ok() == size
                && check_table(o, table) == TableVerdict::Ours
        })
        .collect()
}

/// The refusal for a node whose partition table is another board's (`others`, from
/// [`other_boards_of_table`]) and whose active app is not marked for `l`'s board.
fn other_table_error(l: &Layout, others: &[Board], mac: &[u8; 6], done: &str) -> Error {
    let names: Vec<String> = others.iter().map(ToString::to_string).collect();
    let first = others.first().map_or_else(String::new, ToString::to_string);
    Error::from(format!(
        "the node {} has the partition table of {} (its bond store and /lfs are where that \
         board keeps them), not {}'s: it runs an EmberMesh image for another board. {done}. Name \
         the board `{first}` in the command instead. {}",
        mac_colon(mac),
        names.join(", "),
        l.board,
        way_back(l.board, mac),
    ))
}

/// Whether `board` is reached through a USB-UART bridge (the Heltec V3's CP2102), and so needs
/// `--port` besides `--serial`: the bridge's by-id name carries no MAC. Every other ESP32-S3
/// board is found by the MAC in the by-id name of its own USB-Serial-JTAG port.
pub fn needs_port(board: Board) -> bool {
    board == Board::HeltecV3
}

/// The `--serial` and `--port` words that name the node `mac` of `board` in a command the user
/// is told to run.
fn node_args(board: Board, mac: &[u8; 6]) -> String {
    if needs_port(board) {
        format!("--serial {} --port {}", mac_colon(mac), platform::PORT_HINT)
    } else {
        format!("--serial {}", mac_colon(mac))
    }
}

/// Checks `--serial` and `--port` against the board, before anything is looked for: `--port` is
/// only for a board behind a USB-UART bridge ([`needs_port`]), and such a board needs both.
/// The port itself is checked by [`uart_port`] when the command runs.
///
/// # Errors
///
/// `--port` for another board, or a bridge board without `--serial` or `--port`.
pub fn check_port_arg(board: Board, serial: Option<&str>, port: Option<&Path>) -> Result<()> {
    if needs_port(board) {
        if serial.is_none() || port.is_none() {
            return Err(Error::from(format!(
                "{board} needs both --serial <MAC> and --port {}: its USB \
                 port is a CP2102 USB-UART bridge, whose name does not carry the MAC (it is \
                 checked once the chip answers). Nothing was touched",
                platform::PORT_HINT
            )));
        }
    } else if port.is_some() {
        return Err(Error::from(format!(
            "--port is only for heltec-v3 (a CP2102 USB-UART bridge); {board} is found by \
             --serial alone. Nothing was touched"
        )));
    }
    Ok(())
}

/// The tool for the node `mac` of the board with layout `l`: on the board's USB-Serial-JTAG port
/// found by the MAC, or on the checked bridge port `port` ([`needs_port`]).
///
/// # Errors
///
/// See [`check_port_arg`], [`port_for`] and [`uart_port`]; or the tool cannot be set up.
fn open_tool(l: &'static Layout, mac: &[u8; 6], port: Option<&Path>) -> Result<Espflash> {
    match port {
        Some(p) if needs_port(l.board) => Espflash::over_uart(uart_port(p)?, l, *mac),
        None if !needs_port(l.board) => Espflash::new(port_for(mac)?, l, *mac),
        _ => Err(check_port_arg(l.board, Some(&mac_colon(mac)), port)
            .err()
            .unwrap_or_else(|| Error::from("--port does not fit this board"))),
    }
}

/// One row of a binary ESP-IDF partition table: type, subtype, offset, size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TableRow {
    kind: u8,
    sub: u8,
    addr: u32,
    len: u32,
}

/// The rows of the binary partition table `table`, up to the first entry without the magic.
fn table_rows(table: &[u8]) -> Vec<TableRow> {
    table
        .as_chunks::<ENTRY_LEN>()
        .0
        .iter()
        .take_while(|e| e[..2] == ENTRY_MAGIC)
        .map(|e| {
            let word = |i: usize| u32::from_le_bytes([e[i], e[i + 1], e[i + 2], e[i + 3]]);
            TableRow {
                kind: e[2],
                sub: e[3],
                addr: word(4),
                len: word(8),
            }
        })
        .collect()
}

/// The `otadata` row (`data`, subtype `ota`) of `rows`.
fn otadata_row(rows: &[TableRow]) -> Option<TableRow> {
    rows.iter().copied().find(|r| r.kind == 1 && r.sub == 0)
}

/// The OTA app slots (`app`, subtypes `ota_0`, `ota_1`, ...) of `rows`, in slot order.
fn ota_slots(rows: &[TableRow]) -> Vec<TableRow> {
    let mut slots: Vec<TableRow> = rows
        .iter()
        .copied()
        .filter(|r| r.kind == 0 && (0x10..0x20).contains(&r.sub))
        .collect();
    slots.sort_by_key(|r| r.sub);
    slots
}

/// The CRC the ESP-IDF bootloader keeps over an `otadata` entry's sequence number: CRC-32
/// (reflected, polynomial 0xEDB88320) with initial value 0 and the result inverted, as the ROM's
/// `crc32_le(u32::MAX, ..)`.
fn otadata_crc(seq: u32) -> u32 {
    let mut crc = 0u32;
    for b in seq.to_le_bytes() {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The sequence number of the usable `otadata` entry with the highest one, or `None` if neither
/// entry is usable (blank, a wrong CRC, or an image the bootloader marked invalid or aborted).
/// The entries are 32 bytes at the start of each of the two 4 KiB sectors of `otadata`.
pub fn otadata_seq(otadata: &[u8]) -> Option<u32> {
    [0usize, 0x1000]
        .into_iter()
        .filter_map(|at| otadata.get(at..at + 32))
        .filter_map(|e| {
            let word = |i: usize| u32::from_le_bytes([e[i], e[i + 1], e[i + 2], e[i + 3]]);
            let (seq, state, crc) = (word(0), word(24), word(28));
            // ESP_OTA_IMG_INVALID (3) and ESP_OTA_IMG_ABORTED (4) are never booted.
            let usable = seq != u32::MAX && !matches!(state, 3 | 4) && crc == otadata_crc(seq);
            usable.then_some(seq)
        })
        .max()
}

/// The address of the app the bootloader starts, from the binary partition table `table` and
/// the `otadata` bytes (`None` when the table has no `otadata`): the OTA slot the highest usable
/// sequence number selects; with none, a `factory` app if there is one, else `ota_0`. `None` if
/// the table has no app at all.
fn active_app(table: &[u8], otadata: Option<&[u8]>) -> Option<u32> {
    let rows = table_rows(table);
    let slots = ota_slots(&rows);
    if let (Some(seq), false) = (otadata.and_then(otadata_seq), slots.is_empty()) {
        let i = (seq.wrapping_sub(1) as usize) % slots.len();
        return Some(slots[i].addr);
    }
    rows.iter()
        .find(|r| r.kind == 0 && r.sub == 0)
        .or(slots.first())
        .map(|r| r.addr)
}

/// The first bytes of the app a node starts: reads `otadata` (if the table has one) and the
/// first bytes of the active slot. Empty if the table has no app (it reads as
/// [`em_flashrules::AppBoard::None`]).
fn node_app(tool: &dyn EspTool, scratch: &Path, table: &[u8]) -> Result<Vec<u8>> {
    let otadata = match otadata_row(&table_rows(table)) {
        Some(r) => Some(read_window(tool, scratch, "otadata", r.addr, r.len)?),
        None => None,
    };
    let Some(addr) = active_app(table, otadata.as_deref()) else {
        return Ok(Vec::new());
    };
    read_window(tool, scratch, "app", addr, APP_HEAD_LEN)
}

/// The T-Deck's manufacturer string, which every T-Deck image carries (from before the board
/// marker too) and a RAK3112 image does not.
const TDECK_NAME_IN_IMAGE: &[u8] = b"LilyGo T-Deck";

/// What a refusal says to the owner of a node of `board` that another board's image got onto:
/// `restore` first, because `recover` erases what may be the only copy of the node's identity.
fn way_back(board: Board, mac: &[u8; 6]) -> String {
    let node = node_args(board, mac);
    format!(
        "If this is a {board} that got a wrong image, `cargo xtask restore {board} {node} <dir>` \
         (without --data-only and --clone-identity) puts an earlier backup of this very node \
         back, and first saves the node as it is, its data too. Only if restore cannot do it: \
         `cargo xtask recover {board} {node} <dir>`, which erases the whole flash and saves \
         nothing of it. Without a backup, erase nothing: the node has the only copy of its \
         identity"
    )
}

/// Why the active app of a node of ours is not an image for the board it is read as
/// ([`wrong_image`]).
enum WrongImage<'a> {
    /// It is marked for this other board (its alias).
    Marked(&'a str),
    /// The node has the partition table of these other boards, and the app has no marker.
    OtherTable(Vec<Board>),
    /// It has no marker, and the images for the board it is read as have one.
    Unmarked,
}

impl WrongImage<'_> {
    /// How a message names the image, on a node or in a backup read as `l`'s board.
    fn name(&self, l: &Layout) -> String {
        match self {
            WrongImage::Marked(m) => marked_image(m),
            WrongImage::OtherTable(others) => {
                let names: Vec<String> = others.iter().map(ToString::to_string).collect();
                format!(
                    "an EmberMesh image with the partition table of {}",
                    names.join(", ")
                )
            }
            WrongImage::Unmarked if l.board == Board::LilygoTdeck => {
                "an EmberMesh image that is not a T-Deck's (no board marker, no T-Deck name in \
                 it; a RAK3112 has the same partition table)"
                    .to_owned()
            }
            WrongImage::Unmarked => format!(
                "an EmberMesh image that is not {}'s (no board marker for it)",
                l.board
            ),
        }
    }
}

/// Looks for an image of another board in `full`, a node's whole flash read as `l`'s board. On a
/// node of ours (this board's partition table, or another ESP32-S3 board's) the active app's
/// marker must not name another board. A node whose active app says `lilygo-tdeck` is a T-Deck; an
/// unmarked one is a T-Deck only if its app holds the T-Deck's manufacturer string (an image from
/// before the marker). A node with another board's table counts as that board's unless its app is
/// marked for `l`'s board. A foreign node (no board's table) is read as asked: nothing on it says
/// which board it is.
///
/// # Errors
///
/// The flash rules do not know `l`'s board.
fn wrong_image<'a>(l: &Layout, full: &'a [u8]) -> Result<Option<WrongImage<'a>>> {
    let (ta, tl) = (TABLE_ADDR as usize, TABLE_LEN as usize);
    let Some(table) = full.get(ta..ta + tl) else {
        return Ok(None);
    };
    let ours = check_table(l, table) == TableVerdict::Ours;
    let others = if ours {
        Vec::new()
    } else {
        other_boards_of_table(l, table)
    };
    if !ours && others.is_empty() {
        return Ok(None);
    }
    let otadata = otadata_row(&table_rows(table))
        .and_then(|r| full.get(r.addr as usize..(r.addr + r.len) as usize));
    let Some(addr) = active_app(table, otadata) else {
        return Ok(None);
    };
    let a = addr as usize;
    let head = full.get(a..a + APP_HEAD_LEN as usize).unwrap_or(&[]);
    let app = em_flashrules::esp_app_board(head);
    let slot_len = table_rows(table)
        .iter()
        .find(|r| r.addr == addr)
        .map_or(0, |r| r.len as usize);
    let image = full.get(a..(a + slot_len).min(full.len())).unwrap_or(&[]);
    let names_tdeck = image
        .windows(TDECK_NAME_IN_IMAGE.len())
        .any(|w| w == TDECK_NAME_IN_IMAGE);
    let spec = rules_spec(l.board)?;
    Ok(match app {
        em_flashrules::AppBoard::Marked(m) if m != spec.alias && m != spec.name => {
            Some(WrongImage::Marked(m))
        }
        // Another board's table, and no marker for this board on the app: that board's node.
        em_flashrules::AppBoard::Unmarked | em_flashrules::AppBoard::None if !ours => {
            Some(WrongImage::OtherTable(others))
        }
        // An image from before the marker counts as a T-Deck's when it holds the T-Deck's name.
        em_flashrules::AppBoard::Unmarked
            if spec.marker_prefix.is_some() && !(spec.alias == "tdeck" && names_tdeck) =>
        {
            Some(WrongImage::Unmarked)
        }
        _ => None,
    })
}

/// The board label check of a backup, and of the safety backup of a restore, except where the
/// node's own `full.bin` replaces the image ([`restore`]): `full` is the node's whole flash, which
/// must hold no image of another board ([`wrong_image`]).
///
/// # Errors
///
/// The node runs an image for another board than `l`'s.
pub fn check_label(l: &Layout, full: &[u8], mac: &[u8; 6]) -> Result<()> {
    let Some(wrong) = wrong_image(l, full)? else {
        return Ok(());
    };
    let (node, name) = (mac_colon(mac), wrong.name(l));
    let way_back = way_back(l.board, mac);
    Err(match wrong {
        WrongImage::Marked(m) => Error::from(format!(
            "the node {node} runs {name} (app descriptor {}): read it as `{}`, not {}. Nothing \
             was kept. {way_back}",
            descriptor_names(m),
            em_flashrules::board(m).map_or(m, |b| b.name),
            l.board,
        )),
        WrongImage::OtherTable(others) => other_table_error(l, &others, mac, "Nothing was kept"),
        WrongImage::Unmarked => Error::from(format!(
            "the node {node} runs {name}: read it as its own board. Nothing was kept. {way_back}"
        )),
    })
}

/// The project names a message gives as the marker of `alias`.
fn descriptor_names(alias: &str) -> String {
    if alias == "tdeck" {
        format!("`{TDECK_PROJECT}` or `{TDECK_PROJECT_LEGACY}`")
    } else {
        "with a board marker".to_owned()
    }
}

/// How a message names an image marked for `alias`.
fn marked_image(alias: &str) -> String {
    if alias == "tdeck" {
        "a LilyGo T-Deck image".to_owned()
    } else {
        format!("an EmberMesh image marked for `{alias}`")
    }
}

pub use em_flashrules::BoardGate;

/// The board gate for an image for `board` onto a node of ours (the table check said so) whose
/// active app starts with `app_head` ([`node_app`]); the rules are
/// [`em_flashrules::esp_board_gate`].
///
/// # Errors
///
/// A node whose image is marked for another board gets an image for `board`: refused, backup or
/// not (`E_ESP_OTHER_BOARD`).
pub fn board_gate(board: Board, app_head: &[u8], mac: &[u8; 6]) -> Result<BoardGate> {
    let node = em_flashrules::esp_app_board(app_head);
    em_flashrules::esp_board_gate(rules_spec(board)?, node).map_err(|_| {
        let marked = match node {
            em_flashrules::AppBoard::Marked(m) => m,
            _ => "",
        };
        // The board's canonical name, for the command to run instead.
        let name = em_flashrules::board(marked).map_or(marked, |b| b.name);
        Error::from(format!(
            "the node {} runs {} (app descriptor {}): an image for {board} has another pin map \
             and would drive the other board's bus wrongly. Nothing was touched. Flash it with \
             `cargo xtask flash {name} ...`",
            mac_colon(mac),
            marked_image(marked),
            descriptor_names(marked),
        ))
    })
}

/// Blanks `otadata` (every byte 0xFF) after the image was flashed, so the bootloader starts
/// `ota_0`, where `espflash` wrote the image, whatever slot the node ran last or whatever an old
/// image left in `otadata`; then reads it back. The chip stays in its ROM loader.
fn blank_otadata(tool: &dyn EspTool, addr: u32, len: u32) -> Result<()> {
    let scratch = PrivateDir::create_in(&std::env::temp_dir(), "xtask-esp32s3-")?;
    tool.erase_otadata(addr, len)?;
    let back = read_window(tool, scratch.path(), "otadata", addr, len)?;
    if back.iter().any(|b| *b != 0xFF) {
        return Err(Error::from("otadata is not blank after the erase"));
    }
    eprintln!("otadata: blanked ({len:#x} bytes at {addr:#x})");
    Ok(())
}

/// Flashes `elf` with the partition table `csv`: the checks, the foreign-image gate, the optional
/// erase of the data windows, then `espflash flash`, and, when the table has an `otadata` row,
/// the blanking of `otadata` once the flash succeeded. See [`flash`].
///
/// # Errors
///
/// The ELF is not for this board, or `csv` does not put the bond store and `/lfs` where the
/// layout has them; the board is not the one asked for; the node runs a foreign image and
/// `opts.backup` is not a verified, current backup of it; `--erase-data` without a backup; or an
/// `espflash` step fails. A refusal after the board was talked to resets it.
pub fn flash_with(
    tool: &dyn EspTool,
    l: &Layout,
    mac: &[u8; 6],
    elf: &Path,
    csv: &Path,
    opts: &FlashOpts<'_>,
) -> Result<()> {
    if opts.erase_data && opts.backup.is_none() {
        return Err(Error::from(
            "--erase-data erases the bond store and /lfs: it needs --backup <dir>, a verified \
             backup of this node (cargo xtask backup)",
        ));
    }
    check_elf(l.board, elf)?;
    let size_arg = espflash::flash_size_arg(l)?;
    // The table that is flashed must be the one the layout (and so backup and restore) assumes.
    let text = read_regular_max(csv, TEXT_MAX)?;
    let text = String::from_utf8_lossy(&text);
    check_csv(l, &text).map_err(|e| Error::from(format!("{}: {e}", csv.display())))?;
    let otadata =
        otadata_window(l, &text).map_err(|e| Error::from(format!("{}: {e}", csv.display())))?;
    check_target(tool, l, mac)?;
    let erased = contacting(tool, || {
        let scratch = match opts.backup {
            Some(dir) => private_in(dir)?,
            None => PrivateDir::create_in(&std::env::temp_dir(), "xtask-esp32s3-")?,
        };
        let table = read_window(tool, scratch.path(), "table", TABLE_ADDR, TABLE_LEN)?;
        let verdict = check_table(l, &table);
        // A node of ours (this board's table, or another ESP32-S3 board's): the app's descriptor
        // says which board it is. Boards with one partition table between them are told apart
        // only by it; a node with another board's table (a Heltec V3's, read as a XIAO
        // ESP32-S3) is refused unless its app is marked for this board.
        // Only the app the bootloader starts counts: a stale image in the other slot neither
        // refuses nor passes the flash.
        let others = if verdict == TableVerdict::Ours {
            Vec::new()
        } else {
            other_boards_of_table(l, &table)
        };
        let mut gate = BoardGate::Pass;
        if verdict == TableVerdict::Ours || !others.is_empty() {
            let head = node_app(tool, scratch.path(), &table)?;
            gate = board_gate(l.board, &head, mac)?;
            if !others.is_empty()
                && !matches!(
                    em_flashrules::esp_app_board(&head),
                    em_flashrules::AppBoard::Marked(_)
                )
            {
                return Err(other_table_error(l, &others, mac, "Nothing was touched"));
            }
        }
        let needs_backup = gate == BoardGate::NeedsBackup;
        if !opts.erase_data && verdict == TableVerdict::Ours && !needs_backup {
            return Ok(false);
        }
        let Some(dir) = opts.backup else {
            if needs_backup {
                let (what, other) = if l.board == Board::LilygoTdeck {
                    (
                        "a LilyGo T-Deck image (a RAK3112's has the same partition table, as had \
                         T-Deck images built before the marker)"
                            .to_owned(),
                        "a RAK3112",
                    )
                } else {
                    (
                        format!("an image for {} (no board marker for it)", l.board),
                        "another board",
                    )
                };
                return Err(Error::from(format!(
                    "the node {} runs an EmberMesh image that is not marked as {what}: flashing \
                     an image for {} onto {other} would drive its pins wrongly. Nothing was \
                     touched. If this is a {}, back it up with \
                     `cargo xtask backup {} {} <dir>`, then flash again with --backup <dir>. If \
                     that is refused, a wrong image is on it. {}",
                    mac_colon(mac),
                    l.board,
                    if l.board == Board::LilygoTdeck {
                        "T-Deck".to_owned()
                    } else {
                        l.board.to_string()
                    },
                    l.board,
                    node_args(l.board, mac),
                    way_back(l.board, mac)
                )));
            }
            let TableVerdict::Foreign(why) = verdict else {
                unreachable!("--erase-data has a backup")
            };
            return Err(Error::from(format!(
                "the node {} runs a foreign image ({why}): flashing would put another layout over \
                 its data. Nothing was touched. Back it up with `cargo xtask backup {} {} \
                 <dir>`, then flash again with --backup <dir>",
                mac_colon(mac),
                l.board,
                node_args(l.board, mac)
            )));
        };
        if let TableVerdict::Foreign(why) = &verdict {
            eprintln!(
                "the node runs a foreign image ({why}); checking the backup {}",
                dir.display()
            );
        }
        let v = check_backup_for(l, dir, mac)?;
        if matches!(verdict, TableVerdict::Foreign(_)) || needs_backup {
            // The backup must be of the node as it is now, not of an earlier image.
            let (a, n) = (TABLE_ADDR as usize, TABLE_LEN as usize);
            if v.read(l, "full.bin")?.get(a..a + n) != Some(&table[..]) {
                return Err(Error::from(
                    "--backup: the partition table of the backup differs from the node's (the \
                     image was changed since the backup, so it is not a backup of the node as it \
                     is); run cargo xtask backup again. Nothing was touched",
                ));
            }
        }
        if opts.erase_data {
            erase_data_of(tool, l, &v, dir)?;
        }
        Ok(opts.erase_data)
    })?;
    tool.flash_elf(elf, csv, size_arg).map_err(|e| {
        let e = if erased {
            let dir = opts.backup.map_or_else(String::new, |d| d.display().to_string());
            Error::from(format!(
                "{e}. The bond store and /lfs were erased first: their data is in the backup {dir}. \
                 Put it back with `cargo xtask restore {} {} {dir} --data-only` once \
                 the node runs an image of this layout, or without --data-only for the whole flash",
                l.board,
                node_args(l.board, mac)
            ))
        } else {
            e
        };
        reset_after(tool, e)
    })?;
    // Only an image that is on the node gets here; a failed flash left otadata as it was. The
    // flash left the chip in its ROM loader, so no slot has run since: blank otadata, then reset.
    // On the USB-Serial-JTAG port the reset clears FORCE_DOWNLOAD_BOOT first (`esptool
    // write-mem`); behind a USB-UART bridge it is the EN-line reset alone, which clears it.
    if let Some((addr, len)) = otadata {
        blank_otadata(tool, addr, len).map_err(|e| {
            reset_after(
                tool,
                Error::from(format!(
                    "{e}. The image was flashed but otadata was not blanked, so the node may \
                     start another slot or an older image: run the flash again"
                )),
            )
        })?;
    }
    tool.hard_reset().map_err(|e| {
        let blanked = if otadata.is_some() {
            "otadata was blanked, but "
        } else {
            ""
        };
        Error::from(format!(
            "{blanked}the reset failed ({e}): press the reset button"
        ))
    })?;
    eprintln!("flash ok");
    Ok(())
}

/// Flashes `elf` to an ESP32-S3 board (`flash <board> <role>`, `flash <board> --image <elf>`).
/// `serial` is the board's MAC, required. The partition table is the board's CSV in `fw-esp`.
///
/// # Errors
///
/// See [`flash_with`]; also a missing or bad `--serial` (or, on the Heltec V3, `--port`), a
/// missing ELF or CSV, no port for the MAC, or no usable `espflash`.
pub fn flash(
    root: &Path,
    board: Board,
    elf: &Path,
    serial: Option<&str>,
    opts: &FlashOpts<'_>,
) -> Result<()> {
    let l = super::layout::layout(board);
    if l.chip != ESP32S3 {
        return Err(Error::from(format!("{board} is not an ESP32-S3 board")));
    }
    check_port_arg(board, serial, opts.port)?;
    let mac = serial_mac(serial)?;
    if !elf.is_file() {
        return Err(Error::from(format!("{} is not a file", elf.display())));
    }
    // The tools run in a private working directory: hand them resolved, absolute paths.
    check_elf(board, elf)?;
    let elf =
        &platform::canonicalize(elf).map_err(|e| Error::from(format!("{}: {e}", elf.display())))?;
    let csv = crate::image::partition_csv(&root.join("fw-esp"), board)?;
    let csv =
        platform::canonicalize(&csv).map_err(|e| Error::from(format!("{}: {e}", csv.display())))?;
    let tool = open_tool(l, &mac, opts.port)?;
    tool.check_version()?;
    install_signal_cleanup()?;
    flash_with(&tool, l, &mac, elf, &csv, opts)
}

// ---------------------------------------------------------------------------------------------
// flash --foreign

/// A foreign image to flash (`flash <board> --foreign <file>`), already judged once by
/// [`em_flashrules::check`] without node facts.
#[derive(Debug, Clone, Copy)]
pub struct ForeignRun<'a> {
    /// The board's rules.
    pub spec: &'static em_flashrules::BoardSpec,
    /// The image bytes, as read once from the file.
    pub image: &'a [u8],
    /// The confirmations the user gave (`--replace-bootloader`, ...).
    pub given: &'a [em_flashrules::Confirm],
    /// `--backup <dir>`: a verified, current backup of this node.
    pub backup: &'a Path,
}

/// The flash sector `espflash write-bin` erases in: a write erases every sector it touches.
const SECTOR: u32 = 0x1000;

/// The plan of the final verdict, checked once more here: nothing refused or pending, the
/// merged image only with `--replace-bootloader`, and every write starting on a sector whose
/// erase (rounded up to whole sectors) reaches no EmberMesh data window the write itself does not.
fn foreign_plan(v: &em_flashrules::Verdict, run: &ForeignRun<'_>) -> Result<em_flashrules::Plan> {
    use em_flashrules::{Confirm, Format, Region, Step};
    if let Some(f) = v.refusals.first() {
        return Err(Error::from(format!("refused: {f}; nothing was written")));
    }
    // `is_allowed` also holds every confirmation the verdict asks for to those given.
    let plan = match &v.plan {
        Some(p) if v.is_allowed(run.given) => p.clone(),
        _ => {
            return Err(Error::from(
                "no write plan for this image, or a confirmation it needs was not given; \
                 nothing was written",
            ));
        }
    };
    let merged = plan.format == Format::EspMerged;
    if merged && !run.given.contains(&Confirm::ReplaceBootloader) {
        return Err(Error::from(
            "this image replaces the bootloader and the partition table: it needs \
             --replace-bootloader; nothing was written",
        ));
    }
    for step in &plan.steps {
        match *step {
            Step::WriteBytes { addr, len, .. } => {
                let erased_end = (u64::from(addr) + u64::from(len)).next_multiple_of(SECTOR.into());
                let exact = Region::new(addr, len);
                let erased = u32::try_from(erased_end - u64::from(addr))
                    .ok()
                    .map(|n| Region::new(addr, n));
                let bad = match erased {
                    Some(e)
                        if addr.is_multiple_of(SECTOR) && e.end() <= run.spec.flash_size.into() =>
                    {
                        run.spec
                            .data
                            .iter()
                            .any(|w| e.overlaps(w) && !exact.overlaps(w))
                    }
                    _ => true,
                };
                if bad {
                    return Err(Error::from(format!(
                        "the write at {exact} would erase sectors outside the image or the \
                         flash; nothing was written"
                    )));
                }
            }
            Step::EraseOtadata { .. } => {}
            Step::Program { .. } => {
                return Err(Error::from(
                    "the plan has a step the ESP32-S3 cannot run; nothing was written",
                ));
            }
        }
    }
    Ok(plan)
}

/// Runs the steps of a checked plan: each write goes through a private file, is read back and
/// compared by SHA-256; each `otadata` erase is bounded and read back blank.
fn run_foreign_plan(
    tool: &dyn EspTool,
    plan: &em_flashrules::Plan,
    image: &[u8],
    scratch: &Path,
) -> Result<()> {
    use em_flashrules::Step;
    for (i, step) in plan.steps.iter().enumerate() {
        match *step {
            Step::WriteBytes { addr, from, len } => {
                let data = image
                    .get(from as usize..from as usize + len as usize)
                    .ok_or_else(|| Error::from("a write of the plan is outside the image"))?;
                let tag = format!("foreign-{i}");
                // In chunks, with the erased runs of the image erased: a merged image can be as
                // long as the app slot (several MB), the case that timed out on a restore.
                write_full(tool, addr, data, scratch, false)?;
                let back = read_window(tool, scratch, &tag, addr, len)?;
                if sha256_hex(&back) != sha256_hex(data) {
                    return Err(Error::from(format!(
                        "{:#x}..{:#x} reads back differently from the image",
                        addr,
                        u64::from(addr) + u64::from(len)
                    )));
                }
                eprintln!(
                    "{:#x}..{:#x}: written, read back, SHA-256 matches",
                    addr,
                    u64::from(addr) + u64::from(len)
                );
            }
            Step::EraseOtadata { addr, len } => blank_otadata(tool, addr, len)?,
            Step::Program { .. } => {
                return Err(Error::from("the plan has a step the ESP32-S3 cannot run"));
            }
        }
    }
    Ok(())
}

/// Flashes a foreign image (`flash <board> --foreign <file>`) to the ESP32-S3 with layout `l`.
///
/// The order: the backup must be a verified full backup of this node; the board must be the one
/// asked for; the node's partition table, bond store and `/lfs` must be what the backup holds (a
/// backup older than the node is refused); the image is judged again with the node's partition
/// table (an app alone goes to its slot); `announce` sees the final verdict and may refuse. Only
/// then is anything written: each write is read back and compared, `otadata` is erased for an
/// app-only plan, and the board is reset. A failure resets the board.
///
/// # Errors
///
/// Any check failing (nothing is written then), or a write, read-back or erase failing (the
/// error names the restore command).
pub fn flash_foreign_with(
    tool: &dyn EspTool,
    l: &Layout,
    mac: &[u8; 6],
    run: &ForeignRun<'_>,
    announce: &mut dyn FnMut(&em_flashrules::Verdict) -> Result<()>,
) -> Result<()> {
    let v = check_backup_for(l, run.backup, mac)?;
    check_target(tool, l, mac)?;
    let (plan, scratch) = contacting(tool, || {
        let full = v.read(l, "full.bin")?;
        let scratch = private_in(run.backup)?;
        let windows = [
            ("partition-table", TABLE_ADDR, TABLE_LEN),
            data_window(l, "bond.bin")?,
            data_window(l, "lfs.bin")?,
        ];
        let now = check_current(tool, &full, scratch.path(), &windows, "written")?;
        let node = em_flashrules::NodeFacts {
            esp_table: Some(&now[0]),
        };
        let verdict = em_flashrules::check(run.spec, run.image, &node);
        let plan = foreign_plan(&verdict, run)?;
        announce(&verdict)?;
        Ok((plan, scratch))
    })?;
    run_foreign_plan(tool, &plan, run.image, scratch.path()).map_err(|e| {
        reset_after(
            tool,
            Error::from(format!(
                "flash --foreign stopped part-way: {e}. The node may not start. Put EmberMesh \
                 back with `cargo xtask restore {} {} {}`",
                l.board,
                node_args(l.board, mac),
                run.backup.display()
            )),
        )
    })?;
    tool.hard_reset().map_err(|e| {
        Error::from(format!(
            "the image is written and verified, but the reset failed ({e}): press the reset \
             button"
        ))
    })?;
    eprintln!("flash --foreign ok");
    Ok(())
}

/// Flashes a foreign image to the ESP32-S3 `board` at the MAC `serial` (and, on the Heltec V3,
/// the bridge port `port`), over `espflash`.
///
/// # Errors
///
/// See [`flash_foreign_with`]; also a bad MAC or `--port`, no port for it, or no usable
/// `espflash`.
pub fn flash_foreign(
    board: Board,
    serial: &str,
    port: Option<&Path>,
    run: &ForeignRun<'_>,
    announce: &mut dyn FnMut(&em_flashrules::Verdict) -> Result<()>,
) -> Result<()> {
    let l = super::layout::layout(board);
    if l.chip != ESP32S3 {
        return Err(Error::from(format!("{board} is not an ESP32-S3 board")));
    }
    check_port_arg(board, Some(serial), port)?;
    let mac = mac_arg(serial)?;
    let tool = open_tool(l, &mac, port)?;
    tool.check_version()?;
    install_signal_cleanup()?;
    flash_foreign_with(&tool, l, &mac, run, announce)
}

// ---------------------------------------------------------------------------------------------
// the command line

/// Refuses the options that are for other chips, before anything else happens.
fn check_opts(l: &Layout, cmd: &BackupCommand) -> Result<()> {
    let board = l.board;
    let refuse =
        |opt: &str, why: &str| Err(Error::from(format!("{opt} is not for {board}: {why}")));
    match cmd {
        BackupCommand::Backup {
            allow_unknown_bootloader: true,
            ..
        }
        | BackupCommand::Recover {
            allow_unknown_bootloader: true,
            ..
        } => refuse("--allow-unknown-bootloader", "it is an nRF52840 option"),
        BackupCommand::Restore { opts, .. } if opts.allow_unknown_bootloader => {
            refuse("--allow-unknown-bootloader", "it is an nRF52840 option")
        }
        BackupCommand::Restore { opts, .. } if opts.app.is_some() || opts.image.is_some() => {
            let opt = if opts.app.is_some() {
                "--app"
            } else {
                "--image"
            };
            refuse(
                opt,
                "restore puts back the backup's full.bin (or, with --data-only, its bond.bin and \
                 lfs.bin); flash an app with `cargo xtask flash`",
            )
        }
        BackupCommand::Recover {
            image: RecoverImage::StockHex,
            ..
        } => refuse(
            "--stock-hex",
            "recover writes the backup's full.bin (--restore-full is the default)",
        ),
        _ => Ok(()),
    }
}

/// The MAC of `--serial`, which is required.
pub(crate) fn serial_mac(serial: Option<&str>) -> Result<[u8; 6]> {
    let s = serial.ok_or_else(|| {
        Error::from(format!(
            "--serial is required for the ESP32-S3 boards: the board's MAC address \
             (AA:BB:CC:DD:EE:FF), {}",
            platform::MAC_HINT
        ))
    })?;
    mac_arg(s)
}

/// Runs one `backup`, `restore` or `recover` command on the ESP32-S3 board with layout `l`.
///
/// # Errors
///
/// See [`backup`], [`restore`] and [`recover`]; also a missing or bad `--serial` (or, on the
/// Heltec V3, `--port`), an option for another chip, no port for the MAC, or no usable
/// `espflash`.
pub fn run(_root: &Path, l: &'static Layout, cmd: &BackupCommand) -> Result<()> {
    check_port_arg(l.board, cmd.serial(), cmd.port())?;
    check_opts(l, cmd)?;
    let mac = serial_mac(cmd.serial())?;
    let tool = open_tool(l, &mac, cmd.port())?;
    tool.check_version()?;
    install_signal_cleanup()?;
    let allow_no_git = allow_no_git_from_env();
    match cmd {
        BackupCommand::Backup { dir, .. } => {
            let path = backup(&tool, l, &mac, dir, allow_no_git)?;
            eprintln!("backup ok: {}", path.display());
        }
        BackupCommand::Restore { dir, opts, .. } => {
            let stamp = utc_stamp(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs()),
            );
            let r = RestoreRun {
                dir,
                data_only: opts.data_only,
                safety: opts.safety_backup.as_deref(),
                allow_no_git,
                stamp,
                clone_identity: opts.clone_identity,
            };
            restore(&tool, l, &mac, &r)?;
            eprintln!("restore ok");
        }
        BackupCommand::Recover {
            dir,
            clone_identity,
            ..
        } => {
            let r = RecoverRun {
                dir,
                clone_identity: *clone_identity,
                allow_no_git,
                stamp: utc_stamp(
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs()),
                ),
            };
            recover(&tool, l, &mac, &r)?;
            eprintln!("recover ok");
        }
    }
    Ok(())
}

/// Well-formed ESP-IDF images and partition tables for the tests (`flash --foreign`).
#[cfg(test)]
pub(crate) mod fixtures {
    use super::sim::noise;
    use super::{ENTRY_LEN, ENTRY_MAGIC, TABLE_LEN};
    use sha2::{Digest, Sha256};

    /// A partition table with typed rows `(type, subtype, offset, size, label)`.
    pub fn typed_table(rows: &[(u8, u8, u32, u32, &str)]) -> Vec<u8> {
        let mut t = vec![0xFFu8; TABLE_LEN as usize];
        for (i, (ty, sub, off, size, label)) in rows.iter().enumerate() {
            let e = &mut t[i * ENTRY_LEN..(i + 1) * ENTRY_LEN];
            e.fill(0);
            e[..2].copy_from_slice(&ENTRY_MAGIC);
            e[2] = *ty;
            e[3] = *sub;
            e[4..8].copy_from_slice(&off.to_le_bytes());
            e[8..12].copy_from_slice(&size.to_le_bytes());
            e[12..12 + label.len()].copy_from_slice(label.as_bytes());
        }
        t
    }

    /// Arduino's `default_8MB` table, as the stock MeshCore files carry it.
    pub fn stock_table() -> Vec<u8> {
        typed_table(&[
            (1, 0x02, 0x9000, 0x5000, "nvs"),
            (1, 0x00, 0xE000, 0x2000, "otadata"),
            (0, 0x10, 0x10000, 0x33_0000, "app0"),
            (0, 0x11, 0x34_0000, 0x33_0000, "app1"),
            (1, 0x82, 0x67_0000, 0x18_0000, "spiffs"),
            (1, 0x03, 0x7F_0000, 0x1_0000, "coredump"),
        ])
    }

    /// A well-formed ESP32-S3 image (8 MB header) with one segment of `data_len` bytes of filler
    /// (rounded up to 4), its checksum and appended SHA-256. `app` puts the app descriptor at the
    /// start of the segment, where ESP-IDF has it (0x20).
    pub fn esp_image(seed: u64, data_len: usize, app: bool) -> Vec<u8> {
        let data_len = data_len.next_multiple_of(4);
        let mut v = vec![0u8; 24];
        v[0] = 0xE9;
        v[1] = 1;
        v[2] = 2;
        v[3] = 0x3F;
        v[4..8].copy_from_slice(&0x4037_5000u32.to_le_bytes());
        v[12..14].copy_from_slice(&9u16.to_le_bytes());
        v[23] = 1;
        v.extend_from_slice(&0x3C00_0020u32.to_le_bytes());
        v.extend_from_slice(&u32::try_from(data_len).unwrap().to_le_bytes());
        let mut data = noise(seed, data_len);
        let desc = if app { 0xABCD_5432u32 } else { 0 };
        data[..4].copy_from_slice(&desc.to_le_bytes());
        let sum = data.iter().fold(0xEFu8, |s, b| s ^ b);
        v.extend_from_slice(&data);
        while v.len() % 16 != 15 {
            v.push(0);
        }
        v.push(sum);
        let digest = Sha256::digest(&v);
        v.extend_from_slice(&digest);
        v
    }

    /// A merged image: a bootloader at 0, the stock table at 0x8000, an app at 0x10000.
    pub fn merged_image() -> Vec<u8> {
        let mut v = esp_image(5, 0x4000, false);
        v.resize(0x8000, 0xFF);
        v.extend_from_slice(&stock_table());
        v.resize(0x10000, 0xFF);
        v.extend_from_slice(&esp_image(6, 0x2345, true));
        v
    }
}

#[cfg(test)]
mod tests {

    use super::sim::{Call, SimEsp, noise};
    use super::*;
    use crate::backup::args;
    use crate::backup::layout::{
        HELTEC_V3, HELTEC_V4, HELTEC_V4R8, LILYGO_TBEAM_1W, LILYGO_TBEAM_SUPREME, LILYGO_TDECK,
        RAK3112, STATION_G2, XIAO_S3,
    };
    use crate::backup::manifest::{board_text_from, make_manifest, verify_manifest};
    use crate::backup::safety::cleanup_under;

    /// Placeholder MACs (locally administered), not of any real board.
    const MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];
    const OTHER: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];

    struct Rig {
        root: PathBuf,
        l: &'static Layout,
        /// The MAC the commands name (`--serial`).
        mac: [u8; 6],
        sim: SimEsp,
    }

    impl Rig {
        fn new(tag: &str, l: &'static Layout, mac: [u8; 6]) -> Rig {
            let root = std::env::temp_dir().join(format!("xtask-esp-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let seed = u64::from(mac[5]) * 10;
            let rig = Rig {
                root,
                l,
                mac,
                sim: SimEsp::new(l, mac, seed),
            };
            // The node runs an image of this layout.
            let t = our_table(l);
            rig.sim.state().flash[0x8000..0x9000].copy_from_slice(&t);
            rig
        }

        fn elf_in(&self, name: &str) -> PathBuf {
            let p = self.dir(name);
            fs::write(&p, ELF_HEAD).unwrap();
            p
        }

        fn dir(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }

        fn backup(&self, name: &str) -> Result<PathBuf> {
            let mac = self.mac;
            backup(&self.sim, self.l, &mac, &self.dir(name), true)
        }

        fn restore(&self, dir: &Path, data_only: bool, clone: bool, stamp: &str) -> Result<()> {
            let mac = self.mac;
            let run = RestoreRun {
                dir,
                data_only,
                safety: None,
                allow_no_git: true,
                stamp: stamp.to_owned(),
                clone_identity: clone,
            };
            restore(&self.sim, self.l, &mac, &run)
        }

        fn recover(&self, dir: &Path, clone: bool, stamp: &str) -> Result<()> {
            let run = RecoverRun {
                dir,
                clone_identity: clone,
                allow_no_git: true,
                stamp: stamp.to_owned(),
            };
            recover(&self.sim, self.l, &self.mac, &run)
        }

        fn flash(&self) -> Vec<u8> {
            self.sim.state().flash.clone()
        }

        fn win(&self, name: &str) -> std::ops::Range<usize> {
            let (a, n) = window(self.l, name).unwrap();
            a as usize..(a + n) as usize
        }

        fn no_writes(&self) {
            let calls = self.sim.calls();
            assert!(
                !calls.iter().any(|c| matches!(
                    c,
                    Call::Write(..)
                        | Call::EraseFlash
                        | Call::EraseRegion(..)
                        | Call::EraseOtadata(..)
                        | Call::EraseBlank(..)
                        | Call::FlashElf
                )),
                "{calls:?}"
            );
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn err<T: std::fmt::Debug>(r: Result<T>) -> String {
        r.unwrap_err().to_string()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn backup_reads_twice_cuts_the_windows_and_writes_the_manifest_last() {
        for (tag, l) in [("bx", &XIAO_S3), ("br", &RAK3112)] {
            let rig = Rig::new(tag, l, MAC);
            rig.sim.state().watch = Some(rig.dir("b"));
            let dir = rig.backup("b").unwrap();
            assert_eq!(
                names(&dir),
                [".crc", "board.txt", "bond.bin", "full.bin", "lfs.bin"]
            );
            verify_manifest(&dir, l).unwrap();
            let flash = rig.flash();
            assert!(fs::read(dir.join("full.bin")).unwrap() == flash);
            assert!(fs::read(dir.join("lfs.bin")).unwrap() == flash[rig.win("lfs.bin")]);
            assert!(fs::read(dir.join("bond.bin")).unwrap() == flash[rig.win("bond.bin")]);
            let board = fs::read_to_string(dir.join(BOARD_FILE)).unwrap();
            assert!(board.contains(&format!("board={}\n", l.board)), "{board}");
            assert!(board.contains("chip=ESP32-S3\n"), "{board}");
            assert!(board.ends_with("device=020000000001\n"), "{board}");
            for n in names(&dir) {
                assert!(platform::is_private(&dir.join(&n)), "{n}");
            }
            assert!(platform::is_private(&dir));
            // board-info, two whole reads, then the reset; the manifest exists only at the reset.
            let (_, size) = window(l, "full.bin").unwrap();
            let calls = rig.sim.state().calls.clone();
            assert_eq!(
                calls,
                [
                    (Call::BoardInfo, false),
                    (Call::Read(0, size), false),
                    (Call::Read(0, size), false),
                    (Call::Reset, true),
                ]
            );
        }
    }

    #[test]
    fn a_backup_of_the_wrong_board_is_refused_before_reading() {
        type Tamper = fn(&mut super::sim::State);
        let cases: [(&str, Tamper, &str); 4] = [
            (
                "chip",
                |s| s.info.chip = "ESP32-C3".into(),
                "not an ESP32-S3",
            ),
            (
                "mac",
                |s| s.info.mac = OTHER,
                "reports MAC 02:00:00:00:00:02, not 02:00:00:00:00:01",
            ),
            (
                "size",
                |s| s.info.flash_size = 0x100_0000,
                "16384 KiB of flash",
            ),
            ("noinfo", |s| s.info_fails = true, "no answer"),
        ];
        for (tag, tamper, want) in cases {
            let rig = Rig::new(&format!("w{tag}"), &XIAO_S3, MAC);
            tamper(&mut rig.sim.state());
            let e = err(rig.backup("b"));
            assert!(e.contains(want), "{tag}: {e}");
            // A board that is not the one asked for is not written to, not even to reset it.
            assert_eq!(rig.sim.calls(), [Call::BoardInfo], "{tag}");
            assert!(
                e.contains("left in its ROM loader") || tag == "noinfo",
                "{tag}: {e}"
            );
            assert!(!rig.dir("b").exists(), "{tag}: no directory left");
        }
    }

    #[test]
    fn two_reads_that_differ_leave_nothing_behind() {
        let rig = Rig::new("differ", &XIAO_S3, MAC);
        rig.sim.state().flip_read = Some(2);
        let e = err(rig.backup("b"));
        assert!(e.contains("two reads of the flash differ"), "{e}");
        assert!(!rig.dir("b").exists());
        assert_eq!(
            rig.sim.calls().last(),
            Some(&Call::Reset),
            "the firmware is started again"
        );
        rig.no_writes();
    }

    #[test]
    fn ctrl_c_during_a_backup_removes_the_key_files() {
        let rig = Rig::new("ctrlc", &XIAO_S3, MAC);
        let root = rig.root.clone();
        rig.sim.state().on_read = Some((2, Box::new(move || cleanup_under(&root))));
        assert!(rig.backup("b").is_err());
        assert!(!rig.dir("b").exists() || names(&rig.dir("b")).is_empty());
    }

    #[test]
    fn a_backup_into_a_used_directory_is_refused() {
        let rig = Rig::new("used", &XIAO_S3, MAC);
        fs::create_dir_all(rig.dir("b")).unwrap();
        fs::write(rig.dir("b/x"), b"x").unwrap();
        assert!(err(rig.backup("b")).contains("not empty"));
        assert!(rig.sim.calls().is_empty());
    }

    #[test]
    fn restore_takes_a_safety_backup_then_writes_and_reads_back() {
        let rig = Rig::new("restore", &XIAO_S3, MAC);
        let dir = rig.backup("b").unwrap();
        let saved = rig.flash();
        // The node changes after the backup.
        rig.sim.state().flash[rig.win("lfs.bin")].copy_from_slice(&noise(99, 0x6_0000));
        let changed = rig.flash();
        rig.sim.state().calls.clear();
        rig.restore(&dir, false, false, "S1").unwrap();
        assert!(rig.flash() == saved);
        let safety = rig.dir("b.before-S1");
        verify_manifest(&safety, &XIAO_S3).unwrap();
        assert!(fs::read(safety.join("full.bin")).unwrap() == changed);
        let calls = rig.sim.calls();
        let n = calls.len();
        assert_eq!(
            calls[..3],
            [
                Call::BoardInfo,
                Call::Read(0, 0x80_0000),
                Call::Read(0, 0x80_0000)
            ]
        );
        assert_eq!(calls[n - 2..], [Call::Read(0, 0x80_0000), Call::Reset]);
        // Between them: chunked writes and erases of the erased runs, no whole-image write.
        let steps = &calls[3..n - 2];
        assert!(steps.len() > 1);
        assert!(steps.iter().all(|c| match c {
            Call::Write(_, len) => *len <= chunks::CHUNK as u32,
            Call::EraseBlank(..) => true,
            _ => false,
        }));
    }

    #[test]
    fn a_failed_chunk_names_what_is_not_written_and_a_rerun_finishes() {
        let rig = Rig::new("restore-resume", &RAK3112, MAC);
        let dir = rig.backup("b").unwrap();
        let saved = rig.flash();
        // The node changes in the head and in /lfs after the backup.
        rig.sim.state().flash[0x10_0000..0x10_2000].fill(0x11);
        rig.sim.state().flash[0xFA_1000..0xFA_2000].fill(0x22);
        // A write that covers an address in the data window fails, as the timeout did.
        rig.sim.state().fail_write_at = Some(0xFA_0000);
        let e = err(rig.restore(&dir, false, false, "S1"));
        assert!(e.contains("Timeout while running FlashDeflData"), "{e}");
        assert!(
            e.contains("write 0xf9c000..0x1000000") && e.contains("Flash from 0xf9c000"),
            "{e}"
        );
        assert!(
            e.contains("may not be written") && e.contains("Do not reset or unplug"),
            "{e}"
        );
        assert!(e.contains("run the same command again to finish"), "{e}");
        assert!(rig.sim.calls().last() != Some(&Call::Reset));
        // Everything below the failed step is written; the rest is not.
        assert!(rig.flash()[..0xF9_C000] == saved[..0xF9_C000]);
        assert!(rig.flash() != saved);
        // The same command again, with the fault gone, finishes: byte-exact.
        rig.sim.state().fail_write_at = None;
        rig.restore(&dir, false, false, "S2").unwrap();
        assert!(rig.flash() == saved);
    }

    #[test]
    fn a_failed_erase_step_is_named_and_a_rerun_finishes() {
        let rig = Rig::new("restore-erase-fail", &RAK3112, MAC);
        let dir = rig.backup("b").unwrap();
        let saved = rig.flash();
        // Stale data in an erased run of the backup.
        rig.sim.state().flash[0x7E_8000..0x7E_9000].fill(0x33);
        rig.sim.state().fail_write_at = Some(0x7E_8000);
        let e = err(rig.restore(&dir, false, false, "S1"));
        assert!(e.contains("erase 0x700000..0x800000"), "{e}");
        assert!(
            e.contains("Flash from 0x700000 to 0x1000000 may not be written"),
            "{e}"
        );
        assert!(e.contains("Do not reset or unplug"), "{e}");
        assert!(rig.sim.calls().last() != Some(&Call::Reset));
        assert!(rig.flash()[..0x70_0000] == saved[..0x70_0000]);
        assert!(rig.flash() != saved);
        rig.sim.state().fail_write_at = None;
        rig.restore(&dir, false, false, "S2").unwrap();
        assert!(rig.flash() == saved);
    }

    #[test]
    fn recover_skips_the_erase_steps_after_the_whole_flash_erase() {
        let rig = Rig::new("recover-noerase", &RAK3112, MAC);
        let dir = rig.backup("b").unwrap();
        rig.sim.state().calls.clear();
        rig.recover(&dir, false, "S0").unwrap();
        assert!(
            !rig.sim
                .calls()
                .iter()
                .any(|c| matches!(c, Call::EraseBlank(..)))
        );
    }

    #[test]
    fn restore_data_only_writes_the_bond_store_then_lfs() {
        let rig = Rig::new("dataonly", &RAK3112, MAC);
        let dir = rig.backup("b").unwrap();
        let saved = rig.flash();
        {
            let mut s = rig.sim.state();
            let (b, f) = (rig.win("bond.bin"), rig.win("lfs.bin"));
            s.flash[b].fill(0);
            s.flash[f].fill(0);
            s.flash[0x1000] ^= 0xFF; // outside the data: stays as it is
        }
        rig.sim.state().calls.clear();
        rig.restore(&dir, true, false, "S1").unwrap();
        let now = rig.flash();
        assert!(now[rig.win("bond.bin")] == saved[rig.win("bond.bin")]);
        assert!(now[rig.win("lfs.bin")] == saved[rig.win("lfs.bin")]);
        assert_ne!(now[0x1000], saved[0x1000]);
        let writes: Vec<Call> = rig
            .sim
            .calls()
            .into_iter()
            .filter(|c| matches!(c, Call::Write(..)))
            .collect();
        assert_eq!(
            writes,
            [
                Call::Write(0xF9_C000, 0x4000),
                Call::Write(0xFA_0000, 0x6_0000)
            ]
        );
    }

    #[test]
    fn a_write_that_reads_back_wrong_stops_the_restore() {
        let rig = Rig::new("readback", &XIAO_S3, MAC);
        let dir = rig.backup("b").unwrap();
        rig.sim.state().corrupt_writes = true;
        let e = err(rig.restore(&dir, false, false, "S1"));
        assert!(e.contains("full.bin reads back differently"), "{e}");
        assert!(e.contains("b.before-S1"), "{e}");
        assert_ne!(rig.sim.calls().last(), Some(&Call::Reset));
        let e = err(rig.restore(&dir, true, false, "S2"));
        assert!(e.contains("bond.bin reads back differently"), "{e}");
    }

    #[test]
    fn a_backup_of_another_node_needs_clone_identity() {
        let a = Rig::new("idA", &XIAO_S3, MAC);
        let dir = a.backup("b").unwrap();
        let b = Rig::new("idB", &XIAO_S3, OTHER);
        let before = b.flash();
        let e = err(b.restore(&dir, false, false, "S1"));
        assert!(
            e.contains("read from node 020000000001, not from 020000000002"),
            "{e}"
        );
        assert!(e.contains("--clone-identity"), "{e}");
        assert!(b.sim.calls().is_empty(), "the board was not touched");
        let e = err(b.recover(&dir, false, "S0"));
        assert!(e.contains("--clone-identity"), "{e}");
        assert!(b.sim.calls().is_empty());
        assert!(b.flash() == before);
        // With the flag it goes through.
        b.restore(&dir, false, true, "S1").unwrap();
        assert!(b.flash() == a.flash());
    }

    /// A backup made by hand for `board`, with only `lfs.bin`, `bond.bin` and `board.txt`.
    fn hand_backup(rig: &Rig, name: &str, board_txt: &str) -> PathBuf {
        let dir = rig.dir(name);
        fs::create_dir(&dir).unwrap();
        for f in ["lfs.bin", "bond.bin"] {
            let n = window(rig.l, f).unwrap().1 as usize;
            fs::write(dir.join(f), noise(n as u64, n)).unwrap();
        }
        fs::write(dir.join(BOARD_FILE), board_txt).unwrap();
        make_manifest(&dir, rig.l, &["lfs.bin", "bond.bin", BOARD_FILE]).unwrap();
        dir
    }

    #[test]
    fn backups_for_other_boards_or_without_a_node_are_refused() {
        let rig = Rig::new("other", &XIAO_S3, MAC);
        // An RAK3112 backup: board.txt names the other board.
        let rak = hand_backup(
            &rig,
            "rak",
            &board_text_from(&RAK3112, "x", Some("020000000001")),
        );
        let e = err(rig.restore(&rak, true, false, "S1"));
        assert!(e.contains("backup is for board \"rak3112\""), "{e}");
        // An nRF board's backup.
        let nrf = "format=1\nboard=xiao-nrf52840\nchip=nRF52840\nsource=x\n";
        let e = err(rig.restore(&hand_backup(&rig, "nrf", nrf), true, true, "S1"));
        assert!(e.contains("not xiao-esp32s3"), "{e}");
        // No device line: refused without --clone-identity.
        let none = hand_backup(&rig, "none", &board_text_from(&XIAO_S3, "x", None));
        let e = err(rig.restore(&none, true, false, "S1"));
        assert!(e.contains("does not say which node"), "{e}");
        // A full restore needs full.bin.
        let e = err(rig.restore(&none, false, true, "S1"));
        assert!(e.contains("has no full.bin"), "{e}");
        assert!(rig.sim.calls().is_empty());
        // A bad manifest.
        fs::write(rak.join("lfs.bin"), noise(1, 0x6_0000)).unwrap();
        assert!(err(rig.restore(&rak, true, true, "S1")).contains("does not verify"));
        assert!(
            err(rig.restore(&rig.dir("missing"), true, true, "S1")).contains("not a directory")
        );
        assert!(rig.sim.calls().is_empty());
    }

    #[test]
    fn a_backup_whose_files_disagree_is_refused() {
        let rig = Rig::new("disagree", &XIAO_S3, MAC);
        let dir = rig.backup("b").unwrap();
        fs::write(dir.join("lfs.bin"), noise(5, 0x6_0000)).unwrap();
        make_manifest(
            &dir,
            rig.l,
            &["lfs.bin", "bond.bin", "full.bin", BOARD_FILE],
        )
        .unwrap();
        let e = err(rig.restore(&dir, true, false, "S1"));
        assert!(e.contains("differs from its window in full.bin"), "{e}");
    }

    #[test]
    fn a_failed_safety_backup_changes_nothing() {
        let rig = Rig::new("safetyfail", &XIAO_S3, MAC);
        let dir = rig.backup("b").unwrap();
        rig.sim.state().calls.clear();
        rig.sim.state().flip_read = Some(4);
        let e = err(rig.restore(&dir, false, false, "S1"));
        assert!(
            e.contains("the safety backup failed, nothing was changed"),
            "{e}"
        );
        rig.no_writes();
        assert!(!rig.dir("b.before-S1").exists());
        // An existing, non-empty safety directory is refused before the board is touched.
        fs::create_dir_all(rig.dir("b.before-S2/x")).unwrap();
        rig.sim.state().calls.clear();
        assert!(err(rig.restore(&dir, false, false, "S2")).contains("not empty"));
        assert!(rig.sim.calls().is_empty());
    }

    #[test]
    fn recover_erases_writes_and_reads_everything_back() {
        let rig = Rig::new("recover", &XIAO_S3, MAC);
        let dir = rig.backup("b").unwrap();
        let saved = rig.flash();
        rig.sim.state().flash.fill(0x00);
        rig.sim.state().calls.clear();
        rig.recover(&dir, false, "S0").unwrap();
        assert!(rig.flash() == saved);
        let calls = rig.sim.calls();
        let n = calls.len();
        assert_eq!(calls[..2], [Call::BoardInfo, Call::EraseFlash]);
        assert_eq!(calls[n - 2..], [Call::Read(0, 0x80_0000), Call::Reset]);
        assert!(
            calls[2..n - 2]
                .iter()
                .all(|c| matches!(c, Call::Write(..) | Call::EraseBlank(..)))
        );
        rig.sim.state().corrupt_writes = true;
        let e = err(rig.recover(&dir, false, "S0"));
        assert!(
            e.contains("recover stopped") && e.contains("reads back differently"),
            "{e}"
        );
        // The wrong board is refused before the erase.
        let other = Rig::new("recover2", &XIAO_S3, MAC);
        other.sim.state().info.flash_size = 0x40_0000;
        assert!(err(other.recover(&dir, false, "S0")).contains("KiB of flash"));
        assert_eq!(other.sim.calls(), [Call::BoardInfo]);
    }

    #[test]
    fn erase_data_needs_this_nodes_backup_and_erases_only_the_data() {
        let rig = Rig::new("erase", &RAK3112, MAC);
        let dir = rig.backup("b").unwrap();
        let before = rig.flash();
        rig.sim.state().calls.clear();
        erase_data(&rig.sim, rig.l, &MAC, &dir).unwrap();
        let now = rig.flash();
        for name in ["bond.bin", "lfs.bin"] {
            assert!(now[rig.win(name)].iter().all(|b| *b == 0xFF), "{name}");
        }
        let (bond, lfs) = (rig.win("bond.bin"), rig.win("lfs.bin"));
        assert!(now[..bond.start] == before[..bond.start]);
        assert!(now[lfs.end..] == before[lfs.end..]);
        let erases: Vec<Call> = rig
            .sim
            .calls()
            .into_iter()
            .filter(|c| matches!(c, Call::EraseRegion(..) | Call::EraseFlash))
            .collect();
        assert_eq!(
            erases,
            [
                Call::EraseRegion(0xF9_C000, 0x4000),
                Call::EraseRegion(0xFA_0000, 0x6_0000)
            ]
        );

        // Another node's backup, or none at all, is refused before the board is touched.
        let other = Rig::new("erase2", &RAK3112, OTHER);
        let e = err(erase_data(&other.sim, other.l, &OTHER, &dir));
        assert!(e.contains("not a backup of 02:00:00:00:00:02"), "{e}");
        let e = err(erase_data(&other.sim, other.l, &OTHER, &other.dir("none")));
        assert!(e.contains("not a directory"), "{e}");
        assert!(other.sim.calls().is_empty());

        // The sim, like the real tool, refuses an erase outside the data windows.
        assert!(err(rig.sim.erase_region(0x8000, 0x1000)).contains("refused"));
        assert!(err(rig.sim.erase_region(0xF9_B000, 0x2000)).contains("refused"));
    }

    fn cmd(sub: &str, extra: &str) -> BackupCommand {
        let words = format!("xiaos3 /nonexistent-backup-dir {extra}");
        args::parse(sub, words.split_whitespace().map(String::from)).unwrap()
    }

    #[test]
    fn options_of_other_chips_and_a_missing_serial_are_refused_first() {
        let root = Path::new("/");
        for (sub, extra, want) in [
            (
                "restore",
                "--app backup --serial 02:00:00:00:00:01",
                "--app is not for xiao-esp32s3",
            ),
            (
                "restore",
                "--image f.elf --serial 02:00:00:00:00:01",
                "--image is not for",
            ),
            (
                "recover",
                "--stock-hex --serial 02:00:00:00:00:01",
                "--stock-hex is not for",
            ),
            (
                "backup",
                "--allow-unknown-bootloader",
                "--allow-unknown-bootloader is not for",
            ),
            (
                "restore",
                "--allow-unknown-bootloader",
                "--allow-unknown-bootloader is not for",
            ),
            (
                "recover",
                "--allow-unknown-bootloader",
                "--allow-unknown-bootloader is not for",
            ),
            ("backup", "", "--serial is required"),
            ("restore", "--data-only", "--serial is required"),
            (
                "recover",
                "--restore-full --clone-identity",
                "--serial is required",
            ),
            ("backup", "--serial 0123456789ABCDEF", "not a MAC address"),
        ] {
            let e = err(run(root, &XIAO_S3, &cmd(sub, extra)));
            assert!(e.contains(want), "{sub} {extra}: {e}");
        }
        // Accepted options get as far as looking for the port, which no test machine has for
        // a placeholder MAC.
        for (sub, extra) in [
            ("backup", ""),
            ("restore", "--data-only --clone-identity --safety-backup s"),
            ("recover", "--restore-full --clone-identity"),
            ("recover", ""),
        ] {
            let extra = format!("{extra} --serial 02:00:00:00:00:01");
            let e = err(run(root, &XIAO_S3, &cmd(sub, &extra)));
            assert!(e.contains("no USB-Serial-JTAG port"), "{sub} {extra}: {e}");
        }
    }

    /// A partition table sector with the given rows `(label, offset, size)`.
    fn table_of(rows: &[(&str, u32, u32)]) -> Vec<u8> {
        let mut t = vec![0xFFu8; TABLE_LEN as usize];
        for (i, (label, off, size)) in rows.iter().enumerate() {
            let e = &mut t[i * ENTRY_LEN..(i + 1) * ENTRY_LEN];
            e.fill(0);
            e[..2].copy_from_slice(&ENTRY_MAGIC);
            // The type and subtype the firmware's tables give each row.
            let (ty, sub) = match *label {
                "nvs" => (1, 2),
                "otadata" => (1, 0),
                "phy_init" => (1, 1),
                "ota_0" => (0, 0x10),
                "ota_1" => (0, 0x11),
                "factory" => (0, 0),
                "lfs" => (1, 0x83),
                _ => (1, 6),
            };
            e[2] = ty;
            e[3] = sub;
            e[4..8].copy_from_slice(&off.to_le_bytes());
            e[8..12].copy_from_slice(&size.to_le_bytes());
            e[12..12 + label.len()].copy_from_slice(label.as_bytes());
        }
        t
    }

    /// The partition table of the OTA firmware: otadata and two slots, as `fw-esp/partitions`.
    fn our_table(l: &Layout) -> Vec<u8> {
        let (ba, bl) = window(l, "bond.bin").unwrap();
        let (la, ll) = window(l, "lfs.bin").unwrap();
        // The 16 MB boards' slots are larger than the 8 MB boards'; the Heltec V3's 8 MB table
        // fills its flash, the XIAO's stops at 4 MB.
        let (s0, s1) = if window(l, "full.bin").unwrap().1 > 0x80_0000 {
            ((0x10000, 0x7C_6000), (0x7E_0000, 0x7B_C000))
        } else if matches!(l.board, Board::HeltecV3 | Board::LilygoTbeamSupreme) {
            ((0x10000, 0x3C_6000), (0x3E_0000, 0x3B_C000))
        } else {
            ((0x10000, 0x1C_6000), (0x1E_0000, 0x1B_C000))
        };
        table_of(&[
            ("nvs", 0x9000, 0x4000),
            ("otadata", 0xD000, 0x2000),
            ("phy_init", 0xF000, 0x1000),
            ("ota_0", s0.0, s0.1),
            ("ota_1", s1.0, s1.1),
            ("bonds", ba, bl),
            ("lfs", la, ll),
        ])
    }

    /// The partition table of a node flashed before the OTA tables: one `factory` app.
    fn table_before_ota(l: &Layout) -> Vec<u8> {
        let (ba, bl) = window(l, "bond.bin").unwrap();
        let (la, ll) = window(l, "lfs.bin").unwrap();
        table_of(&[
            ("nvs", 0x9000, 0x6000),
            ("phy_init", 0xF000, 0x1000),
            ("factory", 0x10000, 0x1C_6000),
            ("bonds", ba, bl),
            ("lfs", la, ll),
        ])
    }

    #[test]
    fn the_table_check_compares_the_bond_and_lfs_rows() {
        for l in [&XIAO_S3, &RAK3112] {
            assert_eq!(check_table(l, &our_table(l)), TableVerdict::Ours);
            // A node that still has the table before the OTA rows is ours too: only the bond
            // store and /lfs rows are compared.
            assert_eq!(check_table(l, &table_before_ota(l)), TableVerdict::Ours);
        }
        let foreign = |t: &[u8]| match check_table(&XIAO_S3, t) {
            TableVerdict::Foreign(why) => why,
            TableVerdict::Ours => panic!("accepted"),
        };
        assert!(foreign(&[0xFF; 0x1000]).contains("no ESP-IDF partition table"));
        assert!(foreign(&[]).contains("no ESP-IDF partition table"));
        assert!(foreign(&noise(7, 0x1000)).contains("no ESP-IDF"));
        // Another board's windows.
        assert!(foreign(&our_table(&RAK3112)).contains("`bonds` partition is at 0xf9c000"));
        assert!(foreign(&table_of(&[("lfs", 0x3A_0000, 0x6_0000)])).contains("no `bonds` row"));
        assert!(
            foreign(&table_of(&[
                ("bonds", 0x39_C000, 0x4000),
                ("lfs", 0x3A_0000, 0x5_0000)
            ]))
            .contains("`lfs` partition")
        );
        assert!(foreign(&table_of(&[("bonds", 0x39_C000, 0x4000)])).contains("no `lfs` row"));
        // A row's name must match exactly, and a table that ends early has no later rows.
        let mut t = our_table(&XIAO_S3);
        t[5 * ENTRY_LEN + 12 + 5] = b'x';
        assert!(foreign(&t).contains("no `bonds` row"));
        let mut t = our_table(&XIAO_S3);
        t[ENTRY_LEN] = 0xEB;
        t[ENTRY_LEN + 1] = 0xEB;
        assert!(foreign(&t).contains("no `bonds` row"));
    }

    struct FlashRig {
        rig: Rig,
        elf: PathBuf,
        csv: PathBuf,
    }

    /// The first bytes of an ELF for the Xtensa (32-bit, little-endian, `e_machine` 94).
    const ELF_HEAD: [u8; 20] = [
        0x7F, b'E', b'L', b'F', 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 94, 0,
    ];

    /// The partition CSV of the OTA firmware (`fw-esp/partitions/xiao_esp32s3.csv`).
    const OTA_CSV: &str = "nvs,      data, nvs,       0x9000,   0x4000\n\
                           otadata,  data, ota,       0xD000,   0x2000\n\
                           phy_init, data, phy,       0xF000,   0x1000\n\
                           ota_0,    app,  ota_0,     0x10000,  0x1C6000\n\
                           ota_1,    app,  ota_1,     0x1E0000, 0x1BC000\n\
                           bonds,    data, undefined, 0x39C000, 0x4000\n\
                           lfs,      data, littlefs,  0x3A0000, 0x60000\n";
    /// The partition CSV of the Heltec V3 (`fw-esp/partitions/heltec_v3.csv`).
    const V3_CSV: &str = "nvs,      data, nvs,       0x9000,   0x4000\n\
                          otadata,  data, ota,       0xD000,   0x2000\n\
                          phy_init, data, phy,       0xF000,   0x1000\n\
                          ota_0,    app,  ota_0,     0x10000,  0x3C6000\n\
                          ota_1,    app,  ota_1,     0x3E0000, 0x3BC000\n\
                          bonds,    data, undefined, 0x79C000, 0x4000\n\
                          lfs,      data, littlefs,  0x7A0000, 0x60000\n";
    /// The partition CSV from before the OTA rows.
    const FACTORY_CSV: &str =
        "bonds, data, undefined, 0x39C000, 0x4000\nlfs, data, littlefs, 0x3A0000, 0x60000\n";

    fn flash_rig(tag: &str, with_table: bool) -> FlashRig {
        let rig = Rig::new(tag, &XIAO_S3, MAC);
        if !with_table {
            rig.sim.state().flash[0x8000..0x9000].fill(0xFF);
        }
        let elf = rig.elf_in("xiao_esp32s3_repeater.elf");
        let csv = rig.dir("t.csv");
        fs::write(&csv, OTA_CSV).unwrap();
        FlashRig { rig, elf, csv }
    }

    impl FlashRig {
        fn run(&self, opts: &FlashOpts<'_>) -> Result<()> {
            flash_with(
                &self.rig.sim,
                self.rig.l,
                &self.rig.mac,
                &self.elf,
                &self.csv,
                opts,
            )
        }
    }

    #[test]
    fn flash_over_our_own_image_writes_nothing_but_the_image() {
        let f = flash_rig("fown", true);
        let before = f.rig.flash();
        f.run(&FlashOpts::default()).unwrap();
        let calls = f.rig.sim.calls();
        // On a node of ours the active app's descriptor is read (otadata, then the slot's head)
        // for the board gate. The image is flashed first; only then is otadata
        // erased, read back, and the board reset.
        assert_eq!(
            calls,
            [
                Call::BoardInfo,
                Call::Read(0x8000, 0x1000),
                Call::Read(0xD000, 0x2000),
                Call::Read(0x1_0000, APP_HEAD_LEN),
                Call::FlashElf,
                Call::EraseOtadata(0xD000, 0x2000),
                Call::Read(0xD000, 0x2000),
                Call::Reset
            ],
            "{calls:?}"
        );
        // Nothing but otadata changed (the sim's flash_elf writes no image).
        let after = f.rig.flash();
        assert!(after[0xD000..0xF000].iter().all(|b| *b == 0xFF));
        assert!(after[..0xD000] == before[..0xD000]);
        assert!(after[0xF000..] == before[0xF000..]);
    }

    #[test]
    fn flash_with_a_table_before_the_ota_rows_leaves_otadata_alone() {
        let f = flash_rig("ffactory", true);
        fs::write(&f.csv, FACTORY_CSV).unwrap();
        let before = f.rig.flash();
        f.run(&FlashOpts::default()).unwrap();
        assert_eq!(
            f.rig.sim.calls(),
            [
                Call::BoardInfo,
                Call::Read(0x8000, 0x1000),
                Call::Read(0xD000, 0x2000),
                Call::Read(0x1_0000, APP_HEAD_LEN),
                Call::FlashElf,
                Call::Reset
            ]
        );
        assert!(f.rig.flash() == before);
    }

    #[test]
    fn a_node_with_the_table_before_the_ota_rows_is_flashed_without_a_backup() {
        // The old table counts as ours (bond and /lfs rows match), so no backup is needed.
        let f = flash_rig("fold", true);
        let old = table_before_ota(f.rig.l);
        f.rig.sim.state().flash[0x8000..0x9000].copy_from_slice(&old);
        f.run(&FlashOpts::default()).unwrap();
        let calls = f.rig.sim.calls();
        // The old table has no otadata: the head of its one app is read.
        assert_eq!(
            calls[2..],
            [
                Call::Read(0x1_0000, APP_HEAD_LEN),
                Call::FlashElf,
                Call::EraseOtadata(0xD000, 0x2000),
                Call::Read(0xD000, 0x2000),
                Call::Reset
            ],
            "{calls:?}"
        );
    }

    #[test]
    fn otadata_is_untouched_when_the_flash_fails() {
        let f = flash_rig("fnoota", true);
        f.rig.sim.state().flash_fails = true;
        let before = f.rig.flash();
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("espflash flash: failed"), "{e}");
        let calls = f.rig.sim.calls();
        assert!(
            !calls.iter().any(|c| matches!(c, Call::EraseOtadata(..))),
            "{calls:?}"
        );
        assert_eq!(calls.last(), Some(&Call::Reset));
        assert!(f.rig.flash() == before);
    }

    #[test]
    fn a_failed_otadata_erase_is_reported_with_the_state_it_leaves() {
        let f = flash_rig("fotafail", true);
        f.rig.sim.state().otadata_erase_fails = true;
        let before = f.rig.flash();
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("espflash erase-region: failed"), "{e}");
        assert!(e.contains("otadata was not blanked"), "{e}");
        assert!(e.contains("the board was reset"), "{e}");
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
        assert!(f.rig.flash() == before);
        // A reset that fails too is reported with it.
        f.rig.sim.state().reset_fails = true;
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("otadata was not blanked"), "{e}");
        assert!(e.contains("the reset failed"), "{e}");
    }

    #[test]
    fn an_otadata_that_reads_back_non_blank_is_an_error() {
        let f = flash_rig("fnoop", true);
        f.rig.sim.state().otadata_erase_noop = true;
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("otadata is not blank after the erase"), "{e}");
        assert!(e.contains("otadata was not blanked"), "{e}");
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
    }

    #[test]
    fn a_failed_reset_after_blanking_says_otadata_was_blanked() {
        let f = flash_rig("fblankreset", true);
        f.rig.sim.state().reset_fails = true;
        let e = err(f.run(&FlashOpts::default()));
        assert!(
            e.contains("otadata was blanked, but the reset failed"),
            "{e}"
        );
        assert!(f.rig.flash()[0xD000..0xF000].iter().all(|b| *b == 0xFF));
    }

    #[test]
    fn otadata_is_blanked_after_the_erase_of_the_data_windows() {
        let f = flash_rig("forder", true);
        let mine = f.rig.backup("mine").unwrap();
        f.rig.sim.state().calls.clear();
        f.run(&FlashOpts {
            erase_data: true,
            backup: Some(&mine),
            port: None,
        })
        .unwrap();
        let calls = f.rig.sim.calls();
        let at = |c: Call| calls.iter().position(|x| *x == c).unwrap();
        assert!(at(Call::EraseRegion(0x3A_0000, 0x6_0000)) < at(Call::FlashElf));
        assert!(at(Call::FlashElf) < at(Call::EraseOtadata(0xD000, 0x2000)));
        assert_eq!(calls.last(), Some(&Call::Reset));
        // Neither the bond store nor /lfs is touched by the otadata erase: they were erased once.
        let erases = calls
            .iter()
            .filter(|c| matches!(c, Call::EraseRegion(..) | Call::EraseOtadata(..)))
            .count();
        assert_eq!(erases, 3);
    }

    #[test]
    fn the_otadata_window_comes_from_the_table_that_is_flashed() {
        // A table that puts otadata elsewhere (inside the data area) is blanked there.
        let f = flash_rig("fmoved", true);
        fs::write(
            &f.csv,
            OTA_CSV.replace("0xD000,   0x2000", "0xB000,   0x2000"),
        )
        .unwrap();
        f.run(&FlashOpts::default()).unwrap();
        assert!(
            f.rig
                .sim
                .calls()
                .contains(&Call::EraseOtadata(0xB000, 0x2000))
        );
        let after = f.rig.flash();
        assert!(after[0xB000..0xD000].iter().all(|b| *b == 0xFF));
        assert!(after[0xD000..0xF000].iter().any(|b| *b != 0xFF));
    }

    #[test]
    fn a_bad_otadata_row_is_refused_before_the_board_is_touched() {
        let f = flash_rig("fbadota", true);
        for bad in [
            // twice
            OTA_CSV.replace("phy_init,", "otadata, data, ota, 0xD000, 0x2000\nphy_init,"),
            // not a data/ota row
            OTA_CSV.replace("data, ota,       0xD000", "app,  ota,       0xD000"),
            OTA_CSV.replace("0xD000,   0x2000", "0xD000"),
            OTA_CSV.replace("0xD000,   0x2000", "0xD000,   big"),
            // outside the data area below the slots
            OTA_CSV.replace("0xD000,   0x2000", "0x10000,  0x2000"),
            OTA_CSV.replace("0xD000,   0x2000", "0x8000,   0x2000"),
            OTA_CSV.replace("0xD000,   0x2000", "0xE000,   0x3000"),
            OTA_CSV.replace("0xD000,   0x2000", "0xD000,   0x1800"),
            OTA_CSV.replace("0xD000,   0x2000", "0x39C000, 0x4000"),
            OTA_CSV.replace("0xD000,   0x2000", "0xD000,   0"),
        ] {
            fs::write(&f.csv, &bad).unwrap();
            let e = err(f.run(&FlashOpts::default()));
            assert!(e.contains("otadata"), "{bad}: {e}");
            assert!(f.rig.sim.calls().is_empty(), "{bad}");
        }
    }

    #[test]
    fn the_otadata_row_parser_reads_both_boards_tables() {
        let rak = "otadata, data, ota, 0xD000, 0x2000 # c\nota_0, app, ota_0, 0x10000, 0x7C6000\n";
        for l in [&XIAO_S3, &RAK3112] {
            assert_eq!(otadata_window(l, OTA_CSV).unwrap(), Some((0xD000, 0x2000)));
            assert_eq!(otadata_window(l, rak).unwrap(), Some((0xD000, 0x2000)));
            assert_eq!(otadata_window(l, FACTORY_CSV).unwrap(), None);
            assert_eq!(otadata_window(l, "").unwrap(), None);
        }
        // Another name is not otadata.
        assert_eq!(
            otadata_window(&XIAO_S3, "otadata2, data, ota, 0xD000, 0x2000\n").unwrap(),
            None
        );
    }

    #[test]
    fn a_restore_puts_otadata_back_as_it_was() {
        for l in [&XIAO_S3, &RAK3112] {
            let rig = Rig::new(&format!("otarestore-{}", l.board), l, MAC);
            // A node that last ran ota_1: a meaningful otadata, not noise.
            let mut ota = vec![0xFFu8; 0x2000];
            ota[..4].copy_from_slice(&2u32.to_le_bytes());
            ota[0x1000..0x1004].copy_from_slice(&1u32.to_le_bytes());
            rig.sim.state().flash[0xD000..0xF000].copy_from_slice(&ota);
            let table = our_table(l);
            rig.sim.state().flash[0x8000..0x9000].copy_from_slice(&table);
            let dir = rig.backup("b").unwrap();
            let saved = rig.flash();
            // The backup holds otadata and both slots.
            let full = fs::read(dir.join("full.bin")).unwrap();
            assert!(full[0xD000..0xF000] == ota[..]);
            // Blank otadata as flash does, and let the app slots change.
            rig.sim.erase_otadata(0xD000, 0x2000).unwrap();
            rig.sim.state().flash[0x1E_0000..0x1E_1000].fill(0x55);
            rig.restore(&dir, false, false, "S1").unwrap();
            let now = rig.flash();
            assert!(now[0xD000..0xF000] == ota[..], "{}", l.board);
            assert!(now[0x1E_0000..0x1E_1000] == saved[0x1E_0000..0x1E_1000]);
            assert!(now == saved);
        }
    }

    #[test]
    fn a_data_only_restore_leaves_otadata_alone() {
        let rig = Rig::new("otadataonly", &XIAO_S3, MAC);
        let dir = rig.backup("b").unwrap();
        rig.sim.erase_otadata(0xD000, 0x2000).unwrap();
        rig.sim.state().calls.clear();
        rig.restore(&dir, true, false, "S1").unwrap();
        assert!(rig.flash()[0xD000..0xF000].iter().all(|b| *b == 0xFF));
        let calls = rig.sim.calls();
        for c in &calls {
            if let Call::Write(a, n) = c {
                assert!(*a >= 0x39_C000 && a + n <= 0x40_0000, "{calls:?}");
            }
        }
    }

    #[test]
    fn flash_over_a_foreign_image_needs_a_backup_of_this_node() {
        let f = flash_rig("fforeign", false);
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("foreign image") && e.contains("--backup"), "{e}");
        f.rig.no_writes();
        // A backup of another node does not do.
        let other = Rig::new("fforeign-o", &XIAO_S3, OTHER);
        let theirs = other.backup("b").unwrap();
        let e = err(f.run(&FlashOpts {
            erase_data: false,
            backup: Some(&theirs),
            port: None,
        }));
        assert!(e.contains("not a backup of"), "{e}");
        f.rig.no_writes();
        // Neither does a directory that is no backup.
        let e = err(f.run(&FlashOpts {
            erase_data: false,
            backup: Some(&f.rig.root),
            port: None,
        }));
        assert!(e.contains("--backup"), "{e}");
        f.rig.no_writes();
        // This node's own backup does.
        let mine = f.rig.backup("mine").unwrap();
        f.run(&FlashOpts {
            erase_data: false,
            backup: Some(&mine),
            port: None,
        })
        .unwrap();
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
    }

    #[test]
    fn erase_data_needs_a_backup_and_erases_only_the_data_windows() {
        let f = flash_rig("ferase", true);
        let e = err(f.run(&FlashOpts {
            erase_data: true,
            backup: None,
            port: None,
        }));
        assert!(e.contains("needs --backup"), "{e}");
        assert!(
            f.rig.sim.calls().is_empty(),
            "nothing is asked of the board"
        );
        let mine = f.rig.backup("mine").unwrap();
        let before = f.rig.flash();
        f.run(&FlashOpts {
            erase_data: true,
            backup: Some(&mine),
            port: None,
        })
        .unwrap();
        let mut after = f.rig.flash();
        // Apart from the data windows, only otadata changed: it is blank.
        assert!(after[0xD000..0xF000].iter().all(|b| *b == 0xFF));
        after[0xD000..0xF000].copy_from_slice(&before[0xD000..0xF000]);
        for name in ["bond.bin", "lfs.bin"] {
            let w = f.rig.win(name);
            assert!(after[w.clone()].iter().all(|b| *b == 0xFF), "{name}");
        }
        let (b, l) = (f.rig.win("bond.bin"), f.rig.win("lfs.bin"));
        assert!(after[..b.start] == before[..b.start]);
        assert!(after[l.end..] == before[l.end..]);
        let calls = f.rig.sim.calls();
        assert!(
            calls.contains(&Call::EraseRegion(0x39_C000, 0x4000)),
            "{calls:?}"
        );
        assert!(
            calls.contains(&Call::EraseRegion(0x3A_0000, 0x6_0000)),
            "{calls:?}"
        );
        assert!(!calls.contains(&Call::EraseFlash));
        assert_eq!(calls.last(), Some(&Call::Reset));
    }

    /// The RAK3112's and the T-Deck's partition table (one file for both).
    const SIXTEEN_MB_CSV: &str = include_str!("../../../../fw-esp/partitions/rak3112.csv");
    /// Where that table puts `otadata`, `ota_0` and `ota_1`.
    const OTADATA: usize = 0xD000;
    const OTA0: usize = 0x1_0000;
    const OTA1: usize = 0x7E_0000;

    /// The first bytes of an app slot whose descriptor names `project`.
    fn app_head(project: &str) -> Vec<u8> {
        let mut h = vec![0u8; APP_HEAD_LEN as usize];
        h[APP_DESC_AT..APP_DESC_AT + 4].copy_from_slice(&APP_DESC_MAGIC.to_le_bytes());
        h[PROJECT_AT..PROJECT_AT + project.len()].copy_from_slice(project.as_bytes());
        h
    }

    /// One 32-byte `otadata` entry: `seq`, state `state`, and a right or wrong CRC.
    fn ota_entry(seq: u32, state: u32, good_crc: bool) -> [u8; 32] {
        let mut e = [0xFFu8; 32];
        e[..4].copy_from_slice(&seq.to_le_bytes());
        e[24..28].copy_from_slice(&state.to_le_bytes());
        let crc = otadata_crc(seq) ^ u32::from(!good_crc);
        e[28..32].copy_from_slice(&crc.to_le_bytes());
        e
    }

    /// `otadata` (two sectors) with `first` and `second` as its entries (`None`: blank).
    fn otadata_of(first: Option<[u8; 32]>, second: Option<[u8; 32]>) -> Vec<u8> {
        let mut d = vec![0xFFu8; 0x2000];
        if let Some(e) = first {
            d[..32].copy_from_slice(&e);
        }
        if let Some(e) = second {
            d[0x1000..0x1020].copy_from_slice(&e);
        }
        d
    }

    /// A node of ours on a 16 MB board with layout `l`: `ota_0` holds an app named `ota0` and
    /// `ota_1` one named `ota1` (or nothing), `otadata` is blank (so `ota_0` runs), and an ELF named
    /// `elf` to flash with the 16 MB table.
    fn rig16(
        tag: &str,
        l: &'static Layout,
        elf: &str,
        ota0: Option<&str>,
        ota1: Option<&str>,
    ) -> FlashRig {
        let rig = Rig::new(tag, l, MAC);
        {
            let mut s = rig.sim.state();
            let n = APP_HEAD_LEN as usize;
            for (at, app) in [(OTA0, ota0), (OTA1, ota1)] {
                match app {
                    Some(p) => s.flash[at..at + n].copy_from_slice(&app_head(p)),
                    None => s.flash[at..at + n].fill(0xFF),
                }
            }
            s.flash[OTADATA..OTADATA + 0x2000].fill(0xFF);
        }
        let elf = rig.elf_in(elf);
        let csv = rig.dir("t.csv");
        fs::write(&csv, SIXTEEN_MB_CSV).unwrap();
        FlashRig { rig, elf, csv }
    }

    impl FlashRig {
        /// Makes `otadata` select slot `seq`'s (a valid entry with that sequence number).
        fn select(&self, seq: u32) {
            let d = otadata_of(Some(ota_entry(seq, 2, true)), None);
            self.rig.sim.state().flash[OTADATA..OTADATA + 0x2000].copy_from_slice(&d);
        }

        /// Writes the T-Deck's manufacturer string into `ota_0`'s image (as every T-Deck image,
        /// from before the board marker too, carries it).
        fn name_tdeck_in_ota0(&self) {
            let at = OTA0 + 0x1000;
            self.rig.sim.state().flash[at..at + TDECK_NAME_IN_IMAGE.len()]
                .copy_from_slice(TDECK_NAME_IN_IMAGE);
        }
    }

    #[test]
    fn slot_descriptors_are_read_by_magic_and_project_name() {
        use em_flashrules::{AppBoard, esp_app_board};
        let tdeck = AppBoard::Marked("tdeck");
        assert_eq!(esp_app_board(&app_head(TDECK_PROJECT)), tdeck);
        assert_eq!(esp_app_board(&app_head(TDECK_PROJECT_LEGACY)), tdeck);
        // The marker xtask stamps is the one the rules read.
        let spec = em_flashrules::board("tdeck").unwrap();
        assert!(TDECK_PROJECT.starts_with(spec.marker_prefix.unwrap()));
        assert_eq!(esp_app_board(&app_head("fw-esp")), AppBoard::Unmarked);
        // The other EmberMesh images (a RAK3112 runs one of these) are not a T-Deck's.
        for other in [
            "embermesh-companion",
            "embermesh-repeater",
            "embermesh-bridge-espnow",
            "embermesh-bringup",
        ] {
            assert_eq!(
                esp_app_board(&app_head(other)),
                AppBoard::Unmarked,
                "{other}"
            );
        }
        // A longer legacy name, and a name that is only the start of the marker, are other apps.
        assert_eq!(
            esp_app_board(&app_head("lilygo-tdeck2")),
            AppBoard::Unmarked
        );
        assert_eq!(
            esp_app_board(&app_head("embermesh-tdeck")),
            AppBoard::Unmarked
        );
        // The marker is a prefix now (`embermesh-<alias>-<role>`): another role reads as marked.
        assert_eq!(
            esp_app_board(&app_head("embermesh-tdeck-companion2")),
            tdeck
        );
        assert_eq!(
            esp_app_board(&[0xFF; APP_HEAD_LEN as usize]),
            AppBoard::None
        );
        let mut h = app_head(TDECK_PROJECT);
        h[APP_DESC_AT] ^= 1;
        assert_eq!(esp_app_board(&h), AppBoard::None);
        // Too short to hold the name.
        assert_eq!(
            esp_app_board(&app_head(TDECK_PROJECT)[..PROJECT_AT]),
            AppBoard::None
        );
        // The 16 MB boards (the RAK3112, the T-Deck, the V4, the V4-R8 and the T-Beam 1W) share one
        // table; the
        // two 8 MB boards (the XIAO and the V3) each have their own, and neither is the other's.
        let names = |l: &Layout| other_boards_of_table(l, &our_table(l));
        assert_eq!(names(&XIAO_S3), []);
        // The T-Beam Supreme has the V3's table.
        assert_eq!(names(&HELTEC_V3), [Board::LilygoTbeamSupreme]);
        assert_eq!(
            other_boards_of_table(&XIAO_S3, &our_table(&HELTEC_V3)),
            [Board::HeltecV3, Board::LilygoTbeamSupreme]
        );
        assert_eq!(
            other_boards_of_table(&HELTEC_V3, &our_table(&XIAO_S3)),
            [Board::XiaoEsp32s3]
        );
        assert_eq!(
            names(&RAK3112),
            [
                Board::LilygoTdeck,
                Board::HeltecV4,
                Board::HeltecV4R8,
                Board::LilygoTbeam1w,
                Board::StationG2
            ]
        );
        assert_eq!(names(&HELTEC_V4).len(), 5);
        // A 16 MB table on an 8 MB board's layout names no board, nor does a foreign table.
        assert_eq!(other_boards_of_table(&XIAO_S3, &our_table(&RAK3112)), []);
        assert_eq!(other_boards_of_table(&XIAO_S3, &[0xFF; 0x1000]), []);
    }

    #[test]
    fn otadata_picks_the_highest_usable_sequence() {
        // The CRC is the ROM's crc32_le(u32::MAX, ..) over the sequence number (as Python's
        // zlib.crc32(data, 0xFFFFFFFF)).
        assert_eq!(otadata_crc(1), 0x4743_989A);
        assert_eq!(otadata_crc(2), 0x55F6_3774);
        assert_eq!(otadata_seq(&otadata_of(None, None)), None);
        assert_eq!(
            otadata_seq(&otadata_of(Some(ota_entry(1, 2, true)), None)),
            Some(1)
        );
        assert_eq!(
            otadata_seq(&otadata_of(None, Some(ota_entry(2, 2, true)))),
            Some(2)
        );
        let both = otadata_of(Some(ota_entry(3, 2, true)), Some(ota_entry(4, 0, true)));
        assert_eq!(otadata_seq(&both), Some(4));
        // A wrong CRC, an invalid or aborted image: not usable.
        let bad = otadata_of(Some(ota_entry(3, 2, true)), Some(ota_entry(4, 2, false)));
        assert_eq!(otadata_seq(&bad), Some(3));
        for state in [3, 4] {
            let d = otadata_of(Some(ota_entry(1, 2, true)), Some(ota_entry(2, state, true)));
            assert_eq!(otadata_seq(&d), Some(1), "state {state}");
        }
        // The slot: sequence 1 is ota_0, 2 is ota_1, 3 is ota_0 again; none: ota_0.
        let t = our_table(&RAK3112);
        let pick = |d: Option<&[u8]>| active_app(&t, d);
        assert_eq!(pick(None), Some(OTA0 as u32));
        assert_eq!(pick(Some(&otadata_of(None, None))), Some(OTA0 as u32));
        for (seq, want) in [(1, OTA0), (2, OTA1), (3, OTA0)] {
            let d = otadata_of(Some(ota_entry(seq, 2, true)), None);
            assert_eq!(pick(Some(&d)), Some(want as u32), "seq {seq}");
        }
    }

    #[test]
    fn an_image_for_another_board_is_refused_on_a_tdeck() {
        // A RAK3112 image onto a node whose running app says T-Deck: refused.
        let f = rig16(
            "tdk-rak",
            &RAK3112,
            "rak3112_repeater.elf",
            Some(TDECK_PROJECT),
            None,
        );
        let e = err(f.run(&FlashOpts::default()));
        assert!(
            e.contains("LilyGo T-Deck image") && e.contains("lilygo-tdeck"),
            "{e}"
        );
        f.rig.no_writes();
        // ... and it cannot be backed up as a RAK3112 either (so no backup lets the flash by).
        let e = err(f.rig.backup("mine"));
        assert!(e.contains("read it") && e.contains("lilygo-tdeck"), "{e}");
        // When otadata selects the T-Deck image in ota_1, the same.
        let f = rig16(
            "tdk-rak1",
            &RAK3112,
            "rak3112_repeater.elf",
            Some("fw-esp"),
            Some(TDECK_PROJECT),
        );
        f.select(2);
        assert!(err(f.run(&FlashOpts::default())).contains("LilyGo T-Deck image"));
        f.rig.no_writes();
        // A stale T-Deck image in the slot that does not run does not refuse the flash.
        let f = rig16(
            "tdk-rak2",
            &RAK3112,
            "rak3112_repeater.elf",
            Some("fw-esp"),
            Some(TDECK_PROJECT),
        );
        f.run(&FlashOpts::default()).unwrap();
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
    }

    #[test]
    fn a_tdeck_image_onto_an_unmarked_node_needs_its_backup() {
        // A T-Deck image onto a node of ours whose running app is not marked (a T-Deck image
        // from before the marker here): only with a current backup of that node.
        let f = rig16(
            "rak-tdk",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            Some("fw-esp"),
            None,
        );
        f.name_tdeck_in_ota0();
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("not marked") && e.contains("--backup"), "{e}");
        f.rig.no_writes();
        // A backup of another node does not do.
        let other = Rig::new("rak-tdk-o", &LILYGO_TDECK, OTHER);
        let theirs = other.backup("b").unwrap();
        let e = err(f.run(&FlashOpts {
            erase_data: false,
            backup: Some(&theirs),
            port: None,
        }));
        assert!(e.contains("not a backup of"), "{e}");
        f.rig.no_writes();
        let mine = f.rig.backup("mine").unwrap();
        f.run(&FlashOpts {
            erase_data: false,
            backup: Some(&mine),
            port: None,
        })
        .unwrap();
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
        // A marked T-Deck image in the slot that does not run does not count.
        let f = rig16(
            "rak-tdk-s",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            Some("fw-esp"),
            Some(TDECK_PROJECT),
        );
        assert!(err(f.run(&FlashOpts::default())).contains("not marked"));
        f.rig.no_writes();
        // An empty node of ours (no app descriptor) is not marked either.
        let f = rig16(
            "rak-tdk-e",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            None,
            None,
        );
        assert!(err(f.run(&FlashOpts::default())).contains("not marked"));
        f.rig.no_writes();
    }

    #[test]
    fn a_rak3112_cannot_be_backed_up_as_a_tdeck() {
        // An unmarked node of ours without the T-Deck's name in its image is a RAK3112.
        let f = rig16(
            "bk-rak",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            Some("fw-esp"),
            None,
        );
        let e = err(f.rig.backup("b"));
        assert!(
            e.contains("not a T-Deck") && e.contains("Nothing was kept"),
            "{e}"
        );
        assert!(!f.rig.dir("b").join("full.bin").exists());
        // The same node read as a RAK3112 is fine.
        let r = rig16(
            "bk-rak2",
            &RAK3112,
            "rak3112_repeater.elf",
            Some("fw-esp"),
            None,
        );
        r.rig.backup("b").unwrap();
        // A pre-marker T-Deck image (the T-Deck name in it) may be read as a T-Deck.
        f.name_tdeck_in_ota0();
        f.rig.backup("b2").unwrap();
        // A foreign node (another table) is read as asked.
        let g = rig16(
            "bk-foreign",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            Some("fw-esp"),
            None,
        );
        g.rig.sim.state().flash[0x8000..0x9000].fill(0xFF);
        g.rig.backup("b").unwrap();
    }

    #[test]
    fn matching_boards_flash_as_before() {
        // A T-Deck image onto a T-Deck: no backup needed. Only the running slot is read.
        let f = rig16(
            "tdk-tdk",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            Some(TDECK_PROJECT),
            None,
        );
        f.run(&FlashOpts::default()).unwrap();
        let calls = f.rig.sim.calls();
        assert_eq!(
            calls[..4],
            [
                Call::BoardInfo,
                Call::Read(0x8000, 0x1000),
                Call::Read(OTADATA as u32, 0x2000),
                Call::Read(OTA0 as u32, APP_HEAD_LEN),
            ],
            "{calls:?}"
        );
        assert_eq!(calls.last(), Some(&Call::Reset));
        // After an OTA into ota_1, that slot is the one read.
        let f = rig16(
            "tdk-tdk1",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            None,
            Some(TDECK_PROJECT),
        );
        f.select(2);
        f.run(&FlashOpts::default()).unwrap();
        assert!(
            f.rig
                .sim
                .calls()
                .contains(&Call::Read(OTA1 as u32, APP_HEAD_LEN))
        );
        // A RAK3112 image onto a RAK3112 (an app that is not a T-Deck's, or none).
        for ota0 in [Some("fw-esp"), None] {
            let f = rig16("rak-rak", &RAK3112, "rak3112_repeater.elf", ota0, None);
            f.run(&FlashOpts::default()).unwrap();
            assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
        }
    }

    #[test]
    fn the_legacy_and_the_current_tdeck_names_both_mark_a_tdeck() {
        for (i, name) in [TDECK_PROJECT, TDECK_PROJECT_LEGACY]
            .into_iter()
            .enumerate()
        {
            // A T-Deck image onto a T-Deck running either name: no backup needed.
            let f = rig16(
                &format!("both-tdk-{i}"),
                &LILYGO_TDECK,
                "lilygo_tdeck_companion.elf",
                Some(name),
                None,
            );
            f.run(&FlashOpts::default()).unwrap();
            assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset), "{name}");
            // It backs up as a T-Deck.
            let f = rig16(
                &format!("both-tdk-b{i}"),
                &LILYGO_TDECK,
                "lilygo_tdeck_companion.elf",
                Some(name),
                None,
            );
            f.rig.backup("b").unwrap();
            // A RAK3112 image onto it is refused, and it cannot be backed up as a RAK3112.
            let f = rig16(
                &format!("both-rak-{i}"),
                &RAK3112,
                "rak3112_repeater.elf",
                Some(name),
                None,
            );
            let e = err(f.run(&FlashOpts::default()));
            assert!(e.contains("LilyGo T-Deck image"), "{name}: {e}");
            f.rig.no_writes();
            assert!(err(f.rig.backup("b")).contains("read it"), "{name}");
        }
        // A RAK3112 running a current EmberMesh image (`embermesh-<role>`) is not a T-Deck: a
        // T-Deck image onto it needs its backup, and it cannot be backed up as a T-Deck ...
        let f = rig16(
            "both-new-rak",
            &LILYGO_TDECK,
            "lilygo_tdeck_companion.elf",
            Some("embermesh-repeater"),
            None,
        );
        assert!(err(f.run(&FlashOpts::default())).contains("not marked"));
        f.rig.no_writes();
        assert!(err(f.rig.backup("b")).contains("not a T-Deck"));
        // ... but a RAK3112 image flashes onto it as before.
        let r = rig16(
            "both-new-rak2",
            &RAK3112,
            "rak3112_repeater.elf",
            Some("embermesh-companion"),
            None,
        );
        r.run(&FlashOpts::default()).unwrap();
        assert_eq!(r.rig.sim.calls().last(), Some(&Call::Reset));
    }

    /// The Heltec V4 and V4-R8 share the RAK3112's table and tell themselves apart by the app
    /// descriptor's marker: each refuses the other's node, and an image name for one is not an
    /// image for the other (`heltec_v4_` against `heltec_v4r8_`).
    #[test]
    fn the_heltec_v4_and_v4r8_refuse_each_others_images() {
        // A V4 image onto a node that runs a V4-R8 image: refused, backup or not.
        let f = rig16(
            "hv4-on-r8",
            &HELTEC_V4,
            "heltec_v4_repeater.elf",
            Some("embermesh-hv4r8-repeater"),
            None,
        );
        let e = err(f.run(&FlashOpts::default()));
        assert!(
            e.contains("marked for `hv4r8`") && e.contains("cargo xtask flash heltec-v4r8"),
            "{e}"
        );
        f.rig.no_writes();
        // ... and the V4-R8's node cannot be backed up as a V4.
        assert!(err(f.rig.backup("b")).contains("read it"));
        // The other way round.
        let f = rig16(
            "hr8-on-v4",
            &HELTEC_V4R8,
            "heltec_v4r8_repeater.elf",
            Some("embermesh-hv4-companion"),
            None,
        );
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("cargo xtask flash heltec-v4 "), "{e}");
        f.rig.no_writes();
        // A RAK3112 or T-Deck node is refused the same way.
        let f = rig16(
            "hv4-on-tdeck",
            &HELTEC_V4,
            "heltec_v4_repeater.elf",
            Some(TDECK_PROJECT),
            None,
        );
        assert!(err(f.run(&FlashOpts::default())).contains("cargo xtask flash lilygo-tdeck"));
        f.rig.no_writes();
        // Onto a node that runs its own marked image, it flashes.
        let f = rig16(
            "hv4-on-hv4",
            &HELTEC_V4,
            "heltec_v4_repeater.elf",
            Some("embermesh-hv4-repeater"),
            None,
        );
        f.run(&FlashOpts::default()).unwrap();
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
        // Onto a node with an unmarked image of ours (a RAK3112's), only with its backup.
        let f = rig16(
            "hv4-on-rak",
            &HELTEC_V4R8,
            "heltec_v4r8_repeater.elf",
            Some("embermesh-repeater"),
            None,
        );
        let e = err(f.run(&FlashOpts::default()));
        assert!(
            e.contains("not marked") && e.contains("heltec-v4r8") && e.contains("--backup"),
            "{e}"
        );
        f.rig.no_writes();
        // Image names: `heltec_v4_` is not a prefix of `heltec_v4r8_...`.
        let rig = Rig::new("hv4-elf", &HELTEC_V4, MAC);
        let elf = rig.elf_in("heltec_v4r8_repeater.elf");
        assert!(err(check_elf(Board::HeltecV4, &elf)).contains("not an image for heltec-v4"));
        check_elf(Board::HeltecV4R8, &elf).unwrap();
        check_elf(Board::HeltecV4, &rig.elf_in("heltec_v4_kiss.elf")).unwrap();
        assert!(err(check_elf(Board::Rak3112, &elf)).contains("not an image for rak3112"));
    }

    /// A `--port` that cannot exist on any machine: the tests never reach a real port.
    const NO_PORT: &str = if cfg!(windows) {
        "COM999"
    } else {
        "/dev/serial/by-id/usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_\
         Controller_EMBERMESH_TEST_NONEXISTENT-if00-port0"
    };

    /// The Heltec V3 needs `--serial` and `--port`; `--port` is refused for every other board.
    /// Both refusals come before any port is looked for.
    #[test]
    fn the_heltec_v3_needs_serial_and_port_and_no_other_board_takes_a_port() {
        let port = Some(Path::new(NO_PORT));
        let mac = Some("aa:bb:cc:dd:ee:ff");
        check_port_arg(Board::HeltecV3, mac, port).unwrap();
        for (serial, port) in [(mac, None), (None, port), (None, None)] {
            let e = err(check_port_arg(Board::HeltecV3, serial, port));
            assert!(
                e.contains("needs both --serial <MAC> and --port")
                    && e.contains(platform::PORT_HINT)
                    && e.contains("Nothing was touched"),
                "{e}"
            );
        }
        for b in Board::ALL.into_iter().filter(|b| *b != Board::HeltecV3) {
            assert!(!needs_port(b), "{b}");
            check_port_arg(b, mac, None).unwrap();
            check_port_arg(b, None, None).unwrap();
            let e = err(check_port_arg(b, mac, port));
            assert!(e.contains("--port is only for heltec-v3"), "{b}: {e}");
            let opts = FlashOpts {
                port,
                ..FlashOpts::default()
            };
            assert!(
                err(opts.check_board(b)).contains("--port is only for heltec-v3"),
                "{b}"
            );
        }
        assert!(needs_port(Board::HeltecV3));
        // A command the user is told to run names the port for the V3 only.
        assert!(
            node_args(Board::HeltecV3, &MAC).contains(&format!("--port {}", platform::PORT_HINT))
        );
        assert!(!node_args(Board::HeltecV4, &MAC).contains("--port"));
    }

    /// Every entry point refuses a V3 without `--port` (and a native board with one) before a
    /// port is looked for or the board is contacted.
    #[test]
    fn every_entry_point_checks_the_port_first() {
        let root = Path::new("/");
        const WHY: &str = "needs both --serial <MAC> and --port";
        let elf = Path::new("heltec_v3_repeater.elf");
        let e = err(flash(
            root,
            Board::HeltecV3,
            elf,
            Some("aa:bb:cc:dd:ee:ff"),
            &FlashOpts::default(),
        ));
        assert!(e.contains(WHY), "{e}");
        // With no serial either: the port refusal names both.
        let e = err(flash(
            root,
            Board::HeltecV3,
            elf,
            None,
            &FlashOpts::default(),
        ));
        assert!(e.contains(WHY), "{e}");
        // A native board with a port.
        let with_port = FlashOpts {
            port: Some(Path::new(NO_PORT)),
            ..FlashOpts::default()
        };
        for b in [Board::HeltecV4, Board::HeltecV4R8, Board::XiaoEsp32s3] {
            let e = err(flash(root, b, elf, Some("aa:bb:cc:dd:ee:ff"), &with_port));
            assert!(e.contains("--port is only for heltec-v3"), "{b}: {e}");
        }
        // A foreign image.
        let foreign = ForeignRun {
            spec: em_flashrules::board("heltec-v3").unwrap(),
            image: &[],
            given: &[],
            backup: Path::new("/nonexistent-backup-dir"),
        };
        let e = err(flash_foreign(
            Board::HeltecV3,
            "aa:bb:cc:dd:ee:ff",
            None,
            &foreign,
            &mut |_| Ok(()),
        ));
        assert!(e.contains(WHY), "{e}");
        let e = err(flash_foreign(
            Board::HeltecV4,
            "aa:bb:cc:dd:ee:ff",
            Some(Path::new(NO_PORT)),
            &ForeignRun {
                spec: em_flashrules::board("heltec-v4").unwrap(),
                ..foreign
            },
            &mut |_| Ok(()),
        ));
        assert!(e.contains("--port is only for heltec-v3"), "{e}");
        // Backup, restore and recover: the parse refuses a V3 without --port...
        for sub in ["backup", "restore", "recover"] {
            let words = "hv3 /nonexistent-backup-dir --serial 02:00:00:00:00:01";
            let e = args::parse(sub, words.split_whitespace().map(String::from)).unwrap_err();
            assert!(e.contains(WHY), "{sub}: {e}");
            let words =
                format!("hv4 /nonexistent-backup-dir --serial 02:00:00:00:00:01 --port {NO_PORT}");
            let e = args::parse(sub, words.split_whitespace().map(String::from)).unwrap_err();
            assert!(e.contains("--port is only for heltec-v3"), "{sub}: {e}");
            // ... and with one, the run stops at the port, which does not exist.
            let words =
                format!("hv3 /nonexistent-backup-dir --serial 02:00:00:00:00:01 --port {NO_PORT}");
            let c = args::parse(sub, words.split_whitespace().map(String::from)).unwrap();
            assert_eq!(c.port(), Some(Path::new(NO_PORT)));
            let e = err(run(root, &HELTEC_V3, &c));
            assert!(e.contains("is the board plugged in?"), "{sub}: {e}");
        }
    }

    /// A V3 rig: the V3's own table behind a UART bridge, the chip an ESP32-S3FN8 (no PSRAM).
    fn v3_rig(tag: &str) -> Rig {
        let rig = Rig::new(tag, &HELTEC_V3, MAC);
        {
            let mut s = rig.sim.state();
            s.uart = true;
            s.info.psram = Some(em_flashrules::EmbeddedPsram::Absent);
        }
        rig
    }

    /// Over a UART bridge a refused board is reset (that reset writes nothing to the chip) and
    /// nothing is read or written; on the chip's own USB-Serial-JTAG port it is left in its ROM
    /// loader, as before.
    #[test]
    fn a_refused_v3_is_reset_and_nothing_is_read() {
        use em_flashrules::EmbeddedPsram as P;
        type Tamper = fn(&mut super::sim::State);
        let cases: [(&str, Tamper, &str); 6] = [
            ("chip", |s| s.info.chip = "ESP32".into(), "not an ESP32-S3"),
            ("mac", |s| s.info.mac[0] ^= 1, "reports MAC"),
            ("size", |s| s.info.flash_size = 0x100_0000, "16384 KiB"),
            (
                "octal",
                |s| s.info.psram = Some(P::Octal8M),
                "looks like a heltec-v4r8",
            ),
            (
                "quad",
                |s| s.info.psram = Some(P::Quad2M),
                "looks like a heltec-v4",
            ),
            (
                "odd",
                |s| s.info.psram = Some(P::Octal16M),
                "none of the Heltec boards",
            ),
        ];
        for (tag, tamper, want) in cases {
            let rig = v3_rig(&format!("v3r-{tag}"));
            tamper(&mut rig.sim.state());
            let e = err(rig.backup("b"));
            assert!(
                e.contains(want) && e.contains("the board was reset"),
                "{tag}: {e}"
            );
            assert_eq!(rig.sim.calls(), [Call::BoardInfo, Call::Reset], "{tag}");
            assert!(!rig.dir("b").exists());
        }
        // A failing reset is reported with the refusal.
        let rig = v3_rig("v3r-rf");
        {
            let mut s = rig.sim.state();
            s.info.psram = Some(P::Quad2M);
            s.reset_fails = true;
        }
        let e = err(rig.backup("b"));
        assert!(
            e.contains("looks like a heltec-v4") && e.contains("the reset failed"),
            "{e}"
        );
        // The same refusal on the USB-Serial-JTAG port (the V4) leaves the board alone.
        let rig = Rig::new("v4r-oct", &HELTEC_V4, MAC);
        rig.sim.state().info.psram = Some(P::Octal8M);
        let e = err(rig.backup("b"));
        assert!(
            e.contains("looks like a heltec-v4r8") && e.contains("left in its ROM loader"),
            "{e}"
        );
        assert_eq!(rig.sim.calls(), [Call::BoardInfo]);
    }

    /// The V3 backs up, restores and flashes like the other boards once the chip is its own.
    #[test]
    fn the_v3_works_behind_its_bridge() {
        let rig = v3_rig("v3ok");
        let dir = rig.backup("b").unwrap();
        verify_manifest(&dir, &HELTEC_V3).unwrap();
        rig.restore(&dir, true, false, "20261218T000000Z").unwrap();
        assert_eq!(rig.sim.calls().last(), Some(&Call::Reset));
        // A PSRAM that was not read only warns.
        let rig = v3_rig("v3unread");
        rig.sim.state().info.psram = None;
        rig.backup("b").unwrap();
        // Flashing a V3 image over the V3's own marked image.
        let f = FlashRig {
            elf: Rig::elf_in(&rig, "heltec_v3_repeater.elf"),
            csv: {
                let c = rig.dir("t.csv");
                fs::write(&c, V3_CSV).unwrap();
                c
            },
            rig,
        };
        {
            let mut s = f.rig.sim.state();
            let n = APP_HEAD_LEN as usize;
            s.flash[OTA0..OTA0 + n].copy_from_slice(&app_head("embermesh-hv3-repeater"));
            s.flash[0xD000..0xF000].fill(0xFF);
        }
        f.run(&FlashOpts::default()).unwrap();
        let calls = f.rig.sim.calls();
        assert!(calls.contains(&Call::FlashElf), "{calls:?}");
        assert_eq!(calls.last(), Some(&Call::Reset));
    }

    /// A XIAO rig whose `ota_0` holds an app named `project` (blank `otadata`, so it runs), and
    /// a XIAO image to flash with the XIAO's table.
    fn xiao_rig_running(tag: &str, project: &str) -> FlashRig {
        let rig = Rig::new(tag, &XIAO_S3, MAC);
        {
            let mut s = rig.sim.state();
            let n = APP_HEAD_LEN as usize;
            s.flash[OTA0..OTA0 + n].copy_from_slice(&app_head(project));
            s.flash[0xD000..0xF000].fill(0xFF);
        }
        let elf = rig.elf_in("xiao_esp32s3_repeater.elf");
        let csv = rig.dir("t.csv");
        fs::write(&csv, OTA_CSV).unwrap();
        FlashRig { rig, elf, csv }
    }

    /// A node with the XIAO's table that runs a V3 image (a V3 flashed before it had a table of
    /// its own): a XIAO image onto it is refused, backup or not, and it cannot be backed up as a
    /// XIAO.
    #[test]
    fn a_xiao_image_is_refused_on_a_node_marked_for_the_v3() {
        let f = xiao_rig_running("xiao-on-hv3", "embermesh-hv3-repeater");
        let e = err(f.run(&FlashOpts::default()));
        assert!(
            e.contains("marked for `hv3`") && e.contains("cargo xtask flash heltec-v3"),
            "{e}"
        );
        f.rig.no_writes();
        // With a backup too (the refusal comes before the backup is looked at).
        let dir = f.rig.dir("any-backup");
        fs::create_dir_all(&dir).unwrap();
        let opts = FlashOpts {
            backup: Some(&dir),
            ..FlashOpts::default()
        };
        assert!(err(f.run(&opts)).contains("marked for `hv3`"));
        f.rig.no_writes();
        // The backup is refused by the label check, and so is the label check itself.
        let e = err(f.rig.backup("b"));
        assert!(e.contains("read it as `heltec-v3`"), "{e}");
        let full = f.rig.flash();
        let e = err(check_label(&XIAO_S3, &full, &MAC));
        assert!(e.contains("read it as `heltec-v3`"), "{e}");
        // The gate alone says the same.
        let head = app_head("embermesh-hv3-companion");
        assert!(err(board_gate(Board::XiaoEsp32s3, &head, &MAC)).contains("heltec-v3"));
    }

    /// A rig read as `l` whose flash has `table_l`'s partition table and an `ota_0` app named
    /// `project` (blank `otadata`, so it runs), with an image `elf` and the CSV `csv` to flash.
    fn rig_on_table(
        tag: &str,
        l: &'static Layout,
        table_l: &Layout,
        project: &str,
        elf: &str,
        csv: &str,
    ) -> FlashRig {
        let rig = Rig::new(tag, l, MAC);
        {
            let mut s = rig.sim.state();
            s.flash[0x8000..0x9000].copy_from_slice(&our_table(table_l));
            let n = APP_HEAD_LEN as usize;
            s.flash[OTA0..OTA0 + n].copy_from_slice(&app_head(project));
            s.flash[0xD000..0xF000].fill(0xFF);
            if l.board == Board::HeltecV3 {
                s.uart = true;
                s.info.psram = Some(em_flashrules::EmbeddedPsram::Absent);
            }
        }
        let elf = rig.elf_in(elf);
        let path = rig.dir("t.csv");
        fs::write(&path, csv).unwrap();
        FlashRig {
            rig,
            elf,
            csv: path,
        }
    }

    /// The XIAO ESP32-S3 and the Heltec V3 have different 8 MB tables now (the V3's is ZephCore's
    /// V3 map). A XIAO image onto a V3 node (its table, a V3 image) is still refused, backup or
    /// not, by the V3 image's marker; the node cannot be backed up as a XIAO either. The PSRAM
    /// check is left out here (an unread eFuse) to show the table and marker rules alone.
    #[test]
    fn a_xiao_image_is_refused_on_a_v3_node_with_its_own_table() {
        let f = rig_on_table(
            "xiao-on-v3t",
            &XIAO_S3,
            &HELTEC_V3,
            "embermesh-hv3-repeater",
            "xiao_esp32s3_repeater.elf",
            OTA_CSV,
        );
        f.rig.sim.state().info.psram = None;
        let e = err(f.run(&FlashOpts::default()));
        assert!(
            e.contains("marked for `hv3`") && e.contains("cargo xtask flash heltec-v3"),
            "{e}"
        );
        f.rig.no_writes();
        let dir = f.rig.dir("any-backup");
        fs::create_dir_all(&dir).unwrap();
        let opts = FlashOpts {
            backup: Some(&dir),
            ..FlashOpts::default()
        };
        assert!(err(f.run(&opts)).contains("marked for `hv3`"));
        f.rig.no_writes();
        let e = err(f.rig.backup("b"));
        assert!(e.contains("read it as `heltec-v3`"), "{e}");
        let e = err(check_label(&XIAO_S3, &f.rig.flash(), &MAC));
        assert!(e.contains("read it as `heltec-v3`"), "{e}");
        // The same node read as a V3 passes.
        check_label(&HELTEC_V3, &f.rig.flash(), &MAC).unwrap();
    }

    /// A V3 image onto a XIAO node (the XIAO's table, an unmarked XIAO image): refused, backup or
    /// not, because the table says it is a XIAO; nor can it be backed up as a V3.
    #[test]
    fn a_v3_image_is_refused_on_a_xiao_node() {
        let f = rig_on_table(
            "v3-on-xiao",
            &HELTEC_V3,
            &XIAO_S3,
            "embermesh-repeater",
            "heltec_v3_repeater.elf",
            V3_CSV,
        );
        let e = err(f.run(&FlashOpts::default()));
        assert!(
            e.contains("has the partition table of xiao-esp32s3")
                && e.contains("Nothing was touched"),
            "{e}"
        );
        f.rig.no_writes();
        let dir = f.rig.dir("any-backup");
        fs::create_dir_all(&dir).unwrap();
        let opts = FlashOpts {
            backup: Some(&dir),
            ..FlashOpts::default()
        };
        assert!(err(f.run(&opts)).contains("has the partition table of xiao-esp32s3"));
        f.rig.no_writes();
        let e = err(check_label(&HELTEC_V3, &f.rig.flash(), &MAC));
        assert!(
            e.contains("has the partition table of xiao-esp32s3") && e.contains("Nothing was kept"),
            "{e}"
        );
        // An empty app slot on the XIAO's table is no V3 node either.
        let mut full = f.rig.flash();
        full[OTA0..OTA0 + APP_HEAD_LEN as usize].fill(0xFF);
        assert!(err(check_label(&HELTEC_V3, &full, &MAC)).contains("xiao-esp32s3"));
        // Read as a XIAO it is fine.
        check_label(&XIAO_S3, &f.rig.flash(), &MAC).unwrap();
    }

    /// The T-Beam Supreme and the Heltec V3 share the flash size, the partition table and the
    /// eFuse PSRAM reading. On a node of ours the marker alone tells them apart, both ways, with
    /// or without a backup.
    #[test]
    fn the_supreme_and_the_v3_refuse_each_others_marked_nodes() {
        for (l, project, elf, marker, other) in [
            (
                &LILYGO_TBEAM_SUPREME,
                "embermesh-hv3-repeater",
                "lilygo_tbeam_supreme_repeater.elf",
                "hv3",
                "heltec-v3",
            ),
            (
                &HELTEC_V3,
                "embermesh-tbeams3-repeater",
                "heltec_v3_repeater.elf",
                "tbeams3",
                "lilygo-tbeam-supreme",
            ),
        ] {
            let f = rig_on_table(&format!("twin-{marker}"), l, l, project, elf, V3_CSV);
            f.rig.sim.state().info.psram = Some(em_flashrules::EmbeddedPsram::Absent);
            let dir = f.rig.dir("any-backup");
            fs::create_dir_all(&dir).unwrap();
            for backup in [None, Some(dir.as_path())] {
                let e = err(f.run(&FlashOpts {
                    backup,
                    ..FlashOpts::default()
                }));
                assert!(e.contains(&format!("marked for `{marker}`")), "{e}");
                f.rig.no_writes();
            }
            let e = err(check_label(l, &f.rig.flash(), &MAC));
            assert!(e.contains(&format!("read it as `{other}`")), "{e}");
        }
    }

    /// The Station G2 has the RAK3112's table: a node marked for it takes no other board's
    /// image, and a G2 image onto an unmarked node of ours needs a backup first.
    #[test]
    fn the_station_g2_is_told_from_the_other_16_mb_boards() {
        let csv = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp/partitions/rak3112.csv"),
        )
        .unwrap();
        for (l, elf) in [
            (&RAK3112, "rak3112_repeater.elf"),
            (&LILYGO_TBEAM_1W, "lilygo_tbeam_1w_repeater.elf"),
        ] {
            let f = rig_on_table(
                &format!("{}-on-g2", l.board),
                l,
                l,
                "embermesh-g2-repeater",
                elf,
                &csv,
            );
            f.rig.sim.state().info.psram = None;
            let e = err(f.run(&FlashOpts::default()));
            assert!(e.contains("marked for `g2`"), "{e}");
            f.rig.no_writes();
        }
        let f = rig_on_table(
            "g2-on-unmarked",
            &STATION_G2,
            &STATION_G2,
            "embermesh-repeater",
            "station_g2_repeater.elf",
            &csv,
        );
        f.rig.sim.state().info.psram = None;
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("--backup"), "{e}");
        f.rig.no_writes();
    }

    /// A V3 flashed from a build that still used the XIAO's table (its app marked for the V3)
    /// backs up as a V3, and a V3 image onto it is a foreign-layout flash: it needs a backup.
    #[test]
    fn a_v3_on_the_old_xiao_table_backs_up_and_needs_a_backup_to_flash() {
        let f = rig_on_table(
            "v3-old-table",
            &HELTEC_V3,
            &XIAO_S3,
            "embermesh-hv3-repeater",
            "heltec_v3_repeater.elf",
            V3_CSV,
        );
        check_label(&HELTEC_V3, &f.rig.flash(), &MAC).unwrap();
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("foreign image") && e.contains("--backup"), "{e}");
        f.rig.no_writes();
    }

    /// A XIAO node with an unmarked image of ours (or none) still flashes and backs up as
    /// before: the XIAO has no marker, so no backup is asked for.
    #[test]
    fn a_xiao_image_onto_an_unmarked_xiao_passes_as_before() {
        for project in ["embermesh-repeater", "embermesh-companion"] {
            let f = xiao_rig_running(&format!("xiao-on-xiao-{project}"), project);
            check_label(&XIAO_S3, &f.rig.flash(), &MAC).unwrap();
            f.run(&FlashOpts::default()).unwrap();
            let calls = f.rig.sim.calls();
            assert!(calls.contains(&Call::FlashElf), "{calls:?}");
            assert_eq!(calls.last(), Some(&Call::Reset));
        }
        let f = xiao_rig_running("xiao-bk", "embermesh-repeater");
        f.rig.backup("b").unwrap();
        for head in [
            app_head("embermesh-repeater"),
            vec![0xFF; APP_HEAD_LEN as usize],
        ] {
            assert_eq!(
                board_gate(Board::XiaoEsp32s3, &head, &MAC).unwrap(),
                BoardGate::Pass
            );
        }
        // A V3 image onto that XIAO node still needs its backup, as before.
        let head = app_head("embermesh-repeater");
        assert_eq!(
            board_gate(Board::HeltecV3, &head, &MAC).unwrap(),
            BoardGate::NeedsBackup
        );
    }

    /// A XIAO image onto a Heltec V3's chip (same flash size, the XIAO's table, an app without a
    /// marker): refused by the chip's PSRAM before anything is read.
    #[test]
    fn a_xiao_flash_onto_a_v3_chip_is_refused_by_its_psram() {
        let f = xiao_rig_running("xiao-on-v3chip", "fw-esp");
        f.rig.sim.state().info.psram = Some(em_flashrules::EmbeddedPsram::Absent);
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("looks like a heltec-v3"), "{e}");
        assert!(
            e.contains("a lilygo-tbeam-supreme has the same chip"),
            "{e}"
        );
        assert_eq!(f.rig.sim.calls(), [Call::BoardInfo]);
    }

    /// The PSRAM check of the V4 and V4-R8 on their USB-Serial-JTAG port: each refuses the
    /// other's chip, accepts its own, and only warns when the eFuse was not read.
    #[test]
    fn the_v4_and_v4r8_check_the_chips_psram() {
        use em_flashrules::EmbeddedPsram as P;
        for (l, own, other, looks) in [
            (&HELTEC_V4, P::Quad2M, P::Octal8M, "heltec-v4r8"),
            (&HELTEC_V4R8, P::Octal8M, P::Quad2M, "heltec-v4"),
            (&HELTEC_V4, P::Quad2M, P::Absent, "heltec-v3"),
            (&HELTEC_V4R8, P::Octal8M, P::Absent, "heltec-v3"),
        ] {
            let rig = Rig::new(&format!("ps-{}-{looks}", l.board), l, MAC);
            rig.sim.state().info.psram = Some(other);
            let e = err(check_target(&rig.sim, rig.l, &rig.mac));
            assert!(
                e.contains(&format!("looks like a {looks}, not a {}", l.board))
                    && e.contains(other.label())
                    && e.contains(own.label()),
                "{e}"
            );
            rig.sim.state().info.psram = Some(own);
            check_target(&rig.sim, rig.l, &rig.mac).unwrap();
            rig.sim.state().info.psram = None;
            check_target(&rig.sim, rig.l, &rig.mac).unwrap();
        }
        // The RAK3112 is not checked: it accepts any reading.
        let rig = Rig::new("ps-rak3112", &RAK3112, MAC);
        for p in [P::Absent, P::Quad2M, P::Octal8M] {
            rig.sim.state().info.psram = Some(p);
            check_target(&rig.sim, rig.l, &rig.mac).unwrap();
        }
        // The XIAO ESP32-S3 and the T-Deck expect octal PSRAM: a V3's chip (none) or a V4's
        // (quad) is refused before anything is read, an octal one passes, an unread one warns.
        for (l, other, looks) in [
            (&XIAO_S3, P::Absent, "heltec-v3"),
            (&XIAO_S3, P::Quad2M, "heltec-v4"),
            (&LILYGO_TDECK, P::Absent, "heltec-v3"),
            (&LILYGO_TDECK, P::Quad2M, "heltec-v4"),
        ] {
            let rig = Rig::new(&format!("ps-{}-{looks}", l.board), l, MAC);
            rig.sim.state().info.psram = Some(other);
            let e = err(check_target(&rig.sim, rig.l, &rig.mac));
            assert!(
                e.contains(&format!("looks like a {looks}, not a {}", l.board))
                    && e.contains(P::Octal8M.label())
                    && e.contains("Nothing was written"),
                "{e}"
            );
            assert!(err(rig.backup("b")).contains(looks));
            rig.no_writes();
            for ok in [Some(P::Octal8M), Some(P::Octal16M), None] {
                rig.sim.state().info.psram = ok;
                check_target(&rig.sim, rig.l, &rig.mac).unwrap();
            }
        }
    }

    #[test]
    fn flash_refuses_the_wrong_board_before_reading_anything() {
        let f = flash_rig("fwrong", true);
        let mut mac = f.rig.mac;
        mac[5] ^= 1;
        let e = err(flash_with(
            &f.rig.sim,
            f.rig.l,
            &mac,
            &f.elf,
            &f.csv,
            &FlashOpts::default(),
        ));
        assert!(
            e.contains("reports MAC") && e.contains("left in its ROM loader"),
            "{e}"
        );
        assert_eq!(f.rig.sim.calls(), [Call::BoardInfo]);
    }

    #[test]
    fn flash_arguments_are_checked_before_the_port_is_looked_for() {
        let root = Path::new("/");
        let none = FlashOpts::default();
        let e = err(flash(root, Board::Xiao54, Path::new("a.elf"), None, &none));
        assert!(e.contains("not an ESP32-S3 board"), "{e}");
        let e = err(flash(
            root,
            Board::XiaoEsp32s3,
            Path::new("a.elf"),
            None,
            &none,
        ));
        assert!(e.contains("--serial is required"), "{e}");
        let e = err(flash(
            root,
            Board::XiaoEsp32s3,
            Path::new("a.elf"),
            Some("zz"),
            &none,
        ));
        assert!(e.contains("not a MAC address"), "{e}");
        let e = err(flash(
            root,
            Board::XiaoEsp32s3,
            Path::new("/nonexistent/a.elf"),
            Some("02:00:00:00:00:01"),
            &none,
        ));
        assert!(e.contains("is not a file"), "{e}");
    }

    #[test]
    fn a_stale_backup_of_a_foreign_image_is_refused() {
        let f = flash_rig("fstale", false);
        // The node runs a foreign image with a table of its own.
        let foreign = table_of(&[("nvs", 0x9000, 0x6000), ("lfs", 0x20_0000, 0x1_0000)]);
        f.rig.sim.state().flash[0x8000..0x9000].copy_from_slice(&foreign);
        let mine = f.rig.backup("mine").unwrap();
        let opts = FlashOpts {
            erase_data: false,
            backup: Some(&mine),
            port: None,
        };
        f.run(&opts).unwrap();
        // The node changes (another image goes on) after the backup: it is stale now.
        let other = table_of(&[("nvs", 0x9000, 0x6000), ("lfs", 0x30_0000, 0x1_0000)]);
        f.rig.sim.state().flash[0x8000..0x9000].copy_from_slice(&other);
        f.rig.sim.state().calls.clear();
        let e = err(f.run(&opts));
        assert!(e.contains("differs from the node's"), "{e}");
        f.rig.no_writes();
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
    }

    #[test]
    fn erase_data_refuses_a_backup_older_than_the_data() {
        let f = flash_rig("fstale2", true);
        let mine = f.rig.backup("mine").unwrap();
        // The node writes to /lfs after the backup.
        let lfs = f.rig.win("lfs.bin");
        f.rig.sim.state().flash[lfs.start + 100] ^= 0xFF;
        f.rig.sim.state().calls.clear();
        let opts = FlashOpts {
            erase_data: true,
            backup: Some(&mine),
            port: None,
        };
        let e = err(f.run(&opts));
        assert!(
            e.contains("older than the node's data") && e.contains("Nothing was erased"),
            "{e}"
        );
        f.rig.no_writes();
        assert_eq!(f.rig.sim.calls().last(), Some(&Call::Reset));
        let e = err(erase_data(&f.rig.sim, f.rig.l, &MAC, &mine));
        assert!(e.contains("older than the node's data"), "{e}");
        f.rig.no_writes();
    }

    #[test]
    fn a_failed_flash_after_erase_data_names_the_backup() {
        let f = flash_rig("fafter", true);
        let mine = f.rig.backup("mine").unwrap();
        f.rig.sim.state().flash_fails = true;
        let e = err(f.run(&FlashOpts {
            erase_data: true,
            backup: Some(&mine),
            port: None,
        }));
        assert!(e.contains("espflash flash: failed"), "{e}");
        assert!(e.contains("were erased first"), "{e}");
        assert!(e.contains(mine.to_str().unwrap()), "{e}");
        assert!(
            e.contains("restore xiao-esp32s3 --serial 02:00:00:00:00:01") && !e.contains("recover"),
            "{e}"
        );
        assert!(e.contains("the board was reset"), "{e}");
        // Without --erase-data nothing was erased, and the message does not say so.
        let g = flash_rig("fafter2", true);
        g.rig.sim.state().flash_fails = true;
        let e = err(g.run(&FlashOpts::default()));
        assert!(!e.contains("were erased"), "{e}");
    }

    #[test]
    fn a_failed_reset_is_reported_with_the_original_failure() {
        let f = flash_rig("freset", false);
        f.rig.sim.state().reset_fails = true;
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("foreign image"), "{e}");
        assert!(
            e.contains("also, the reset failed") && e.contains("press the reset button"),
            "{e}"
        );
        // A backup whose final reset fails is complete and says so.
        let rig = Rig::new("breset", &XIAO_S3, MAC);
        rig.sim.state().reset_fails = true;
        let e = err(rig.backup("b"));
        assert!(
            e.contains("complete and verified") && e.contains("press the reset button"),
            "{e}"
        );
        verify_manifest(&rig.dir("b"), &XIAO_S3).unwrap();
    }

    #[test]
    fn restore_data_only_refuses_a_foreign_layout() {
        let rig = Rig::new("dofor", &XIAO_S3, MAC);
        let dir = rig.backup("b").unwrap();
        rig.sim.state().flash[0x8000..0x9000].fill(0xFF);
        rig.sim.state().calls.clear();
        let e = err(rig.restore(&dir, true, false, "S1"));
        assert!(
            e.contains("foreign layout") && e.contains("b.before-S1"),
            "{e}"
        );
        rig.no_writes();
        assert!(
            rig.dir("b.before-S1").join(".crc").exists(),
            "the safety backup stays"
        );
        assert_eq!(rig.sim.calls().last(), Some(&Call::Reset));
        // A full restore does not depend on the node's table.
        rig.restore(&dir, false, false, "S2").unwrap();
    }

    /// A Heltec V4 with an image of ours, a backup of it, and then `wrong` flashed over its app by
    /// some other tool.
    fn v4_with_a_wrong_image(tag: &str, wrong: &str) -> (FlashRig, PathBuf) {
        let f = rig16(
            tag,
            &HELTEC_V4,
            "heltec_v4_repeater.elf",
            Some("embermesh-hv4-repeater"),
            None,
        );
        let dir = f.rig.backup("good").unwrap();
        let n = APP_HEAD_LEN as usize;
        f.rig.sim.state().flash[OTA0..OTA0 + n].copy_from_slice(&app_head(wrong));
        f.rig.sim.state().calls.clear();
        (f, dir)
    }

    /// Images that `check_label` refuses on a Heltec V4: marked for another board, and unmarked.
    const WRONG_ON_V4: [(&str, &str); 2] = [
        ("marked", "embermesh-hv4r8-repeater"),
        ("unmarked", "embermesh-repeater"),
    ];

    /// Checks that the refusal `e` of a wrong image on a Heltec V4 sends its owner to `restore`, and
    /// to `recover` only after it, with what that costs.
    fn names_restore_first(e: &str) {
        let at = |s: &str| e.find(s).unwrap_or_else(|| panic!("no \"{s}\" in: {e}"));
        let node = "heltec-v4 --serial 02:00:00:00:00:01 <dir>";
        let restore = at(&format!("cargo xtask restore {node}"));
        let recover = at(&format!("cargo xtask recover {node}"));
        assert!(restore < at("Only if restore cannot do it"), "{e}");
        assert!(at("Only if restore cannot do it") < recover, "{e}");
        assert!(recover < at("erases the whole flash"), "{e}");
    }

    #[test]
    fn a_nodes_own_backup_goes_back_over_a_wrong_image() {
        for (tag, wrong) in WRONG_ON_V4 {
            let (f, dir) = v4_with_a_wrong_image(&format!("ownback-{tag}"), wrong);
            // Data from after the backup.
            let lfs = f.rig.win("lfs.bin");
            f.rig.sim.state().flash[lfs.start + 100] ^= 0xFF;
            let as_it_was = f.rig.flash();
            f.rig.restore(&dir, false, false, "S1").unwrap();
            assert!(f.rig.flash() == fs::read(dir.join("full.bin")).unwrap());
            // The safety backup holds the board as it was, the wrong image too.
            let safety = f.rig.dir("good.before-S1");
            verify_manifest(&safety, &HELTEC_V4).unwrap();
            assert!(fs::read(safety.join("full.bin")).unwrap() == as_it_was);
            // Its data goes onto the right image, and all of it back to its own node.
            f.rig.restore(&safety, true, false, "S2").unwrap();
            assert!(f.rig.flash()[lfs.clone()] == as_it_was[lfs]);
            f.rig.restore(&safety, false, false, "S3").unwrap();
            assert!(f.rig.flash() == as_it_was);
        }
    }

    #[test]
    fn data_only_does_not_leave_a_wrong_image_on_the_node() {
        for (tag, wrong) in WRONG_ON_V4 {
            let (f, dir) = v4_with_a_wrong_image(&format!("owndata-{tag}"), wrong);
            let e = err(f.rig.restore(&dir, true, false, "S1"));
            assert!(e.contains("nothing was changed"), "{e}");
            names_restore_first(&e);
            f.rig.no_writes();
            assert!(!f.rig.dir("good.before-S1").exists());
        }
    }

    #[test]
    fn clone_identity_keeps_the_board_check() {
        for (tag, wrong) in WRONG_ON_V4 {
            let (f, own) = v4_with_a_wrong_image(&format!("cloneback-{tag}"), wrong);
            let other = Rig::new(&format!("cloneback-{tag}-other"), &HELTEC_V4, OTHER);
            let others = other.backup("theirs").unwrap();
            for (i, dir) in [&others, &own].into_iter().enumerate() {
                let e = err(f.rig.restore(dir, false, true, &format!("S{i}")));
                assert!(e.contains("the safety backup failed"), "{e}");
                names_restore_first(&e);
            }
            f.rig.no_writes();
        }
    }

    #[test]
    fn a_wrong_image_in_a_backup_does_not_go_to_another_node() {
        for (tag, wrong) in WRONG_ON_V4 {
            // The safety backup of a restore over a wrong image: labelled as a Heltec V4's.
            let (a, dir) = v4_with_a_wrong_image(&format!("clonewrong-{tag}"), wrong);
            a.rig.restore(&dir, false, false, "S0").unwrap();
            let safety = a.rig.dir("good.before-S0");
            let b = Rig::new(&format!("clonewrong-{tag}-b"), &HELTEC_V4, OTHER);
            b.sim.state().flash[OTA0..OTA0 + APP_HEAD_LEN as usize]
                .copy_from_slice(&app_head("embermesh-hv4-repeater"));
            for e in [
                err(b.restore(&safety, false, true, "S1")),
                err(b.recover(&safety, true, "S2")),
            ] {
                assert!(e.contains("not one for heltec-v4"), "{e}");
                assert!(e.contains("Nothing was touched"), "{e}");
                assert!(e.contains("Keep the backup"), "{e}");
                assert!(e.contains("--data-only --clone-identity"), "{e}");
            }
            assert!(b.sim.calls().is_empty(), "the board was not touched");
            // What the message names works: the data moves, B's image stays.
            let before = b.flash();
            b.restore(&safety, true, true, "S3").unwrap();
            let (now, saved) = (b.flash(), fs::read(safety.join("full.bin")).unwrap());
            for data in ["bond.bin", "lfs.bin"] {
                assert!(now[b.win(data)] == saved[b.win(data)]);
            }
            assert!(now[..OTA1] == before[..OTA1]);
        }
    }

    /// A Heltec V3's image keeps its data elsewhere than a XIAO's, so `lfs.bin` of such a backup may
    /// not be the node's data: only the whole of it goes back, to its own node.
    #[test]
    fn a_backup_with_another_boards_table_only_goes_back_whole_to_its_node() {
        let a = Rig::new("clonetable", &XIAO_S3, MAC);
        let dir = a.backup("good").unwrap();
        a.sim.state().flash[0x8000..0x9000].copy_from_slice(&our_table(&HELTEC_V3));
        a.restore(&dir, false, false, "S0").unwrap();
        let safety = a.dir("good.before-S0");
        let b = Rig::new("clonetable-b", &XIAO_S3, OTHER);
        a.sim.state().calls.clear();
        let clone = err(b.restore(&safety, false, true, "S1"));
        assert!(!clone.contains("--data-only"), "{clone}");
        for e in [
            clone,
            err(b.restore(&safety, true, true, "S1")),
            err(a.restore(&safety, true, false, "S1")),
        ] {
            assert!(e.contains("with the partition table of"), "{e}");
            assert!(e.contains("Nothing was touched. Keep the backup"), "{e}");
        }
        for rig in [&a, &b] {
            assert!(rig.sim.calls().is_empty(), "the board was not touched");
        }
        a.restore(&safety, false, false, "S2").unwrap();
        assert!(a.flash() == fs::read(safety.join("full.bin")).unwrap());
    }

    #[test]
    fn the_refusals_of_a_wrong_image_name_restore_first() {
        for (tag, wrong) in WRONG_ON_V4 {
            let (f, _) = v4_with_a_wrong_image(&format!("names-{tag}"), wrong);
            let e = err(f.rig.backup("b"));
            assert!(e.contains("Nothing was kept"), "{e}");
            names_restore_first(&e);
        }
        // `flash` onto the unmarked node: its advice is `backup`, which refuses it (above).
        let (f, dir) = v4_with_a_wrong_image("names-flash", "embermesh-repeater");
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("cargo xtask backup heltec-v4 "), "{e}");
        names_restore_first(&e);
        // The last way works too.
        f.rig.recover(&dir, false, "S1").unwrap();
        assert!(f.rig.flash() == fs::read(dir.join("full.bin")).unwrap());
    }

    #[test]
    fn recover_with_another_nodes_backup_keeps_the_board_first() {
        let a = Rig::new("rcA", &XIAO_S3, MAC);
        let dir = a.backup("b").unwrap();
        let b = Rig::new("rcB", &XIAO_S3, OTHER);
        let before = b.flash();
        let e = err(b.recover(&dir, false, "S1"));
        assert!(e.contains("--clone-identity"), "{e}");
        assert!(b.sim.calls().is_empty());
        b.recover(&dir, true, "S1").unwrap();
        assert!(b.flash() == a.flash());
        let calls = b.sim.calls();
        let erase = calls.iter().position(|c| *c == Call::EraseFlash).unwrap();
        let safety_reads = calls[..erase]
            .iter()
            .filter(|c| matches!(c, Call::Read(0, 0x80_0000)))
            .count();
        assert_eq!(safety_reads, 2, "{calls:?}");
        let safety = a.dir("b.before-S1");
        verify_manifest(&safety, &XIAO_S3).unwrap();
        assert!(fs::read(safety.join("full.bin")).unwrap() == before);
        // A safety backup that fails stops the recover before the erase.
        let c = Rig::new("rcC", &XIAO_S3, OTHER);
        c.sim.state().flip_read = Some(2);
        let e = err(c.recover(&dir, true, "S2"));
        assert!(e.contains("the safety backup failed"), "{e}");
        c.no_writes();
        // An existing safety directory is refused before the board is touched.
        let d = Rig::new("rcD", &XIAO_S3, OTHER);
        fs::create_dir_all(a.dir("b.before-S3/x")).unwrap();
        let e = err(d.recover(&dir, true, "S3"));
        assert!(e.contains("not empty"), "{e}");
        assert!(d.sim.calls().is_empty());
    }

    #[test]
    fn the_elf_must_be_xtensa_and_for_the_board() {
        let rig = Rig::new("elf", &XIAO_S3, MAC);
        let ok = rig.elf_in("xiao_esp32s3_kiss.elf");
        check_elf(Board::XiaoEsp32s3, &ok).unwrap();
        check_elf(Board::XiaoEsp32s3, &rig.elf_in("bringup_esp.elf")).unwrap();
        let e = err(check_elf(Board::Rak3112, &ok));
        assert!(e.contains("not an image for rak3112"), "{e}");
        let e = err(check_elf(
            Board::XiaoEsp32s3,
            &rig.elf_in("rak3112_kiss.elf"),
        ));
        assert!(e.contains("not an image for xiao-esp32s3"), "{e}");
        for (name, bytes) in [
            ("xiao_esp32s3_a.elf", ELF_HEAD[..19].to_vec()),
            ("xiao_esp32s3_b.elf", {
                let mut b = ELF_HEAD.to_vec();
                b[18] = 40; // ARM
                b
            }),
            ("xiao_esp32s3_c.elf", {
                let mut b = ELF_HEAD.to_vec();
                b[0] = 0;
                b
            }),
            ("xiao_esp32s3_d.elf", {
                let mut b = ELF_HEAD.to_vec();
                b[4] = 2; // 64-bit
                b
            }),
        ] {
            let p = rig.dir(name);
            fs::write(&p, bytes).unwrap();
            assert!(
                err(check_elf(Board::XiaoEsp32s3, &p)).contains("not an Xtensa ELF"),
                "{name}"
            );
        }
        assert!(check_elf(Board::XiaoEsp32s3, &rig.dir("missing.elf")).is_err());
    }

    #[test]
    fn flash_refuses_a_partition_table_that_moves_the_data_before_touching_the_board() {
        let f = flash_rig("fcsv", true);
        fs::write(
            &f.csv,
            "bonds, data, undefined, 0xF9C000, 0x4000\nlfs, data, littlefs, 0xFA0000, 0x60000\n",
        )
        .unwrap();
        let e = err(f.run(&FlashOpts::default()));
        assert!(e.contains("does not have exactly one `bonds` row"), "{e}");
        assert!(f.rig.sim.calls().is_empty());
        // The ELF of the other board is refused first, too.
        let rak = f.rig.elf_in("rak3112_kiss.elf");
        let e = err(flash_with(
            &f.rig.sim,
            f.rig.l,
            &MAC,
            &rak,
            &f.csv,
            &FlashOpts::default(),
        ));
        assert!(e.contains("not an image for xiao-esp32s3"), "{e}");
        assert!(f.rig.sim.calls().is_empty());
    }

    /// `espflash` as a script that records its arguments and working directory.
    #[cfg(unix)]
    fn fake_espflash(rig: &Rig, name: &str) -> (PathBuf, PathBuf) {
        let log = rig.dir(&format!("{name}.log"));
        let prog = rig.dir(name);
        fs::write(
            &prog,
            format!(
                "#!/bin/sh\n{{ pwd; for a in \"$@\"; do echo \"$a\"; done; echo; }} >> {}\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&prog, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        (prog, log)
    }

    #[cfg(unix)]
    #[test]
    fn espflash_is_run_with_exactly_these_arguments_in_an_empty_private_directory() {
        let rig = Rig::new("argv", &XIAO_S3, MAC);
        let (prog, log) = fake_espflash(&rig, "fake-espflash");
        let (tool, tool_log) = fake_espflash(&rig, "fake-esptool");
        // The port must exist for the call to start.
        let port = rig.dir("port");
        fs::write(&port, b"").unwrap();
        let t = Espflash::with_programs(&prog, &tool, port.clone(), &XIAO_S3).unwrap();
        let out = rig.dir("read.out");
        let file = rig.dir("data.bin");
        fs::write(&file, vec![0u8; 16]).unwrap();
        t.read_flash(0x8000, 0x1000, &out).unwrap();
        t.write_bin(0x39_C000, &file).unwrap();
        t.erase_region(0x3A_0000, 0x6_0000).unwrap();
        // Relative paths are handed over absolute: the tool runs in a directory of its own.
        t.flash_elf(Path::new("a.elf"), Path::new("t.csv"), "8mb")
            .unwrap();
        let cwd = std::env::current_dir().unwrap();
        let csv_abs = cwd.join("t.csv").display().to_string();
        let elf_abs = cwd.join("a.elf").display().to_string();
        t.erase_otadata(0xD000, 0x2000).unwrap();
        t.erase_flash().unwrap();
        t.hard_reset().unwrap();
        let text = fs::read_to_string(&log).unwrap();
        let runs: Vec<Vec<&str>> = text
            .split("\n\n")
            .filter(|r| !r.is_empty())
            .map(|r| r.lines().collect())
            .collect();
        assert_eq!(runs.len(), 7);
        let p = port.to_str().unwrap();
        let common = |sub: &'static str, after: &'static str| -> Vec<String> {
            [
                sub,
                "--non-interactive",
                "--skip-update-check",
                "--chip",
                "esp32s3",
                "--before",
                "default-reset",
                "--after",
                after,
                "--port",
                p,
            ]
            .map(String::from)
            .to_vec()
        };
        let want: Vec<Vec<String>> = vec![
            [
                common("read-flash", "no-reset"),
                vec!["0x8000".into(), "0x1000".into(), out.display().to_string()],
            ]
            .concat(),
            [
                common("write-bin", "no-reset"),
                vec!["0x39c000".into(), file.display().to_string()],
            ]
            .concat(),
            [
                common("erase-region", "no-reset"),
                vec!["0x3a0000".into(), "0x60000".into()],
            ]
            .concat(),
            [
                common("flash", "no-reset"),
                ["--flash-size", "8mb", "--partition-table"]
                    .map(String::from)
                    .into_iter()
                    .chain([csv_abs.clone(), elf_abs.clone()])
                    .collect(),
            ]
            .concat(),
            [
                common("erase-region", "no-reset"),
                vec!["0xd000".into(), "0x2000".into()],
            ]
            .concat(),
            common("erase-flash", "no-reset"),
            common("reset", "hard-reset"),
        ];
        for (run, want) in runs.iter().zip(&want) {
            // The first line is the working directory: an empty directory that is not ours.
            let cwd = Path::new(run[0]);
            assert!(
                !cwd.starts_with(std::env::current_dir().unwrap())
                    || cwd.starts_with(std::env::temp_dir())
            );
            assert_eq!(
                &run[1..],
                want.iter().map(String::as_str).collect::<Vec<_>>()
            );
        }
        let cwds: Vec<&str> = runs.iter().map(|r| r[0]).collect();
        assert!(
            cwds.iter()
                .all(|c| *c == cwds[0] && c.contains("xtask-espflash/cwd.")),
            "{cwds:?}"
        );
        // FORCE_DOWNLOAD_BOOT (bit 0 of RTC_CNTL_OPTION1) is cleared before the flash, which ends
        // with a reset, and before the reset: esptool write-mem, value 0 under mask 1.
        let text = fs::read_to_string(&tool_log).unwrap();
        let runs: Vec<Vec<&str>> = text
            .split("\n\n")
            .filter(|r| !r.is_empty())
            .map(|r| r.lines().collect())
            .collect();
        assert_eq!(runs.len(), 2);
        let want = [
            "--chip",
            "esp32s3",
            "--port",
            p,
            "--no-stub",
            "--before",
            "no-reset",
            "--after",
            "no-reset",
            "write-mem",
            "0x6000812c",
            "0",
            "1",
        ];
        for r in &runs {
            assert_eq!(r[0], cwds[0]);
            assert_eq!(&r[1..], want);
        }
        // The directory goes away with the tool.
        drop(t);
        assert!(!Path::new(cwds[0]).exists());
    }

    // -----------------------------------------------------------------------------------------
    // flash --foreign

    use em_flashrules::Confirm;

    use fixtures::{esp_image, merged_image, stock_table};

    /// What `announce` saw: how often it ran, and the calls the board had had by then.
    #[derive(Default)]
    struct Seen {
        runs: usize,
        calls: Vec<Call>,
    }

    fn foreign_run(rig: &Rig, image: &[u8], dir: &Path, given: &[Confirm]) -> (Result<()>, Seen) {
        let run = ForeignRun {
            spec: em_flashrules::board(rig.l.board.name()).unwrap(),
            image,
            given,
            backup: dir,
        };
        let mut seen = Seen::default();
        let r = flash_foreign_with(&rig.sim, rig.l, &rig.mac, &run, &mut |_| {
            seen.runs += 1;
            seen.calls = rig.sim.calls();
            Ok(())
        });
        (r, seen)
    }

    const BOARD_ONLY: &[Confirm] = &[Confirm::BoardUnverified];
    const BOTH: &[Confirm] = &[Confirm::BoardUnverified, Confirm::ReplaceBootloader];

    fn writes(calls: &[Call]) -> Vec<Call> {
        calls
            .iter()
            .copied()
            .filter(|c| {
                matches!(
                    c,
                    Call::Write(..)
                        | Call::EraseFlash
                        | Call::EraseRegion(..)
                        | Call::EraseOtadata(..)
                        | Call::FlashElf
                )
            })
            .collect()
    }

    /// A XIAO running a stock image (Arduino's table), backed up.
    fn stock_rig(tag: &str) -> (Rig, PathBuf) {
        let rig = Rig::new(tag, &XIAO_S3, MAC);
        rig.sim.state().flash[0x8000..0x9000].copy_from_slice(&stock_table());
        let dir = rig.backup("b").unwrap();
        rig.sim.state().calls.clear();
        (rig, dir)
    }

    #[test]
    fn a_foreign_app_goes_to_the_slot_then_otadata_is_erased() {
        let (rig, dir) = stock_rig("ffapp");
        let before = rig.flash();
        let app = esp_image(9, 0x1_2345, true);
        let (r, seen) = foreign_run(&rig, &app, &dir, BOARD_ONLY);
        r.unwrap();
        assert_eq!(seen.runs, 1);
        assert!(writes(&seen.calls).is_empty(), "{:?}", seen.calls);
        let calls = rig.sim.calls();
        assert_eq!(
            writes(&calls),
            [
                Call::Write(0x10000, app.len() as u32),
                Call::EraseOtadata(0xE000, 0x2000)
            ]
        );
        // Each write and the erase are read back; the board is reset last.
        let w = calls
            .iter()
            .position(|c| *c == Call::Write(0x10000, app.len() as u32))
            .unwrap();
        assert_eq!(calls[w + 1], Call::Read(0x10000, app.len() as u32));
        assert_eq!(calls.last(), Some(&Call::Reset));
        let now = rig.flash();
        assert!(now[0x10000..0x10000 + app.len()] == app[..]);
        assert!(now[0xE000..0x10000].iter().all(|b| *b == 0xFF));
        assert!(now[..0xE000] == before[..0xE000]);
        assert!(now[0x10000 + app.len()..] == before[0x10000 + app.len()..]);
    }

    #[test]
    fn nothing_is_written_before_the_backup_and_the_node_agree() {
        let (rig, dir) = stock_rig("ffgate");
        let app = esp_image(9, 0x1_2345, true);
        // No backup, or another node's: the board is not even asked.
        let (r, seen) = foreign_run(&rig, &app, &rig.dir("none"), BOARD_ONLY);
        assert!(err(r).contains("not a directory"));
        let other = Rig::new("ffgate2", &XIAO_S3, OTHER);
        let (r, _) = foreign_run(&other, &app, &dir, BOARD_ONLY);
        assert!(err(r).contains("not a backup of 02:00:00:00:00:02"));
        assert!(rig.sim.calls().is_empty() && other.sim.calls().is_empty());
        assert_eq!(seen.runs, 0);
        // The node's /lfs, bond store or partition table changed after the backup.
        for (what, at) in [
            ("lfs.bin", rig.win("lfs.bin").start + 7),
            ("bond.bin", rig.win("bond.bin").start + 7),
            ("partition-table", 0x8000 + 0x1F0),
        ] {
            rig.sim.state().flash[at] ^= 0xFF;
            rig.sim.state().calls.clear();
            let (r, seen) = foreign_run(&rig, &app, &dir, BOARD_ONLY);
            let e = err(r);
            assert!(
                e.contains(what) && e.contains("older than") && e.contains("Nothing was written"),
                "{e}"
            );
            assert_eq!(seen.runs, 0);
            rig.no_writes();
            assert_eq!(rig.sim.calls().last(), Some(&Call::Reset));
            rig.sim.state().flash[at] ^= 0xFF;
        }
        // An app over an EmberMesh table has no slot to go to.
        let ours = Rig::new("ffours", &XIAO_S3, MAC);
        let mine = ours.backup("b").unwrap();
        ours.sim.state().calls.clear();
        let (r, seen) = foreign_run(&ours, &app, &mine, BOARD_ONLY);
        assert!(err(r).contains("E_ESP_NODE_TABLE"));
        assert_eq!(seen.runs, 0);
        ours.no_writes();
    }

    #[test]
    fn a_foreign_write_that_reads_back_wrong_stops_the_run() {
        let (rig, dir) = stock_rig("ffbad");
        rig.sim.state().corrupt_writes = true;
        let app = esp_image(9, 0x1_2345, true);
        let (r, seen) = foreign_run(&rig, &app, &dir, BOARD_ONLY);
        let e = err(r);
        assert!(e.contains("reads back differently"), "{e}");
        assert!(
            e.contains("cargo xtask restore xiao-esp32s3 --serial 02:00:00:00:00:01"),
            "{e}"
        );
        assert_eq!(seen.runs, 1);
        // Stopped at the bad write: otadata was not erased, and the board was reset.
        let calls = rig.sim.calls();
        assert_eq!(writes(&calls), [Call::Write(0x10000, app.len() as u32)]);
        assert_eq!(calls.last(), Some(&Call::Reset));
    }

    #[test]
    fn a_merged_image_needs_the_bootloader_confirmation() {
        let (rig, dir) = stock_rig("ffmerged");
        let image = merged_image();
        let (r, seen) = foreign_run(&rig, &image, &dir, BOARD_ONLY);
        assert!(
            err(r).contains("confirmation"),
            "refused without --replace-bootloader"
        );
        assert_eq!(seen.runs, 0);
        rig.no_writes();
        // Nor without the board confirmation.
        rig.sim.state().calls.clear();
        let (r, _) = foreign_run(&rig, &image, &dir, &[Confirm::ReplaceBootloader]);
        assert!(err(r).contains("confirmation"));
        rig.no_writes();
        // With both, the image goes on from 0 and reads back.
        rig.sim.state().calls.clear();
        let (r, seen) = foreign_run(&rig, &image, &dir, BOTH);
        r.unwrap();
        assert_eq!(seen.runs, 1);
        let w = writes(&rig.sim.calls());
        // In steps: writes and erases of the image's blank runs, from 0, then the otadata erase.
        assert!(matches!(w[0], Call::Write(0, _)), "{w:?}");
        assert!(
            w.iter().all(|c| matches!(
                c,
                Call::Write(..) | Call::EraseBlank(..) | Call::EraseOtadata(..)
            )),
            "{w:?}"
        );
        assert!(rig.flash()[..image.len()] == image[..]);
    }

    #[test]
    fn an_announce_that_refuses_writes_nothing() {
        let (rig, dir) = stock_rig("ffann");
        let run = ForeignRun {
            spec: em_flashrules::board("xiaos3").unwrap(),
            image: &esp_image(9, 0x1000, true),
            given: BOARD_ONLY,
            backup: &dir,
        };
        let e = err(flash_foreign_with(&rig.sim, rig.l, &MAC, &run, &mut |_| {
            Err(Error::from("no"))
        }));
        assert!(e.starts_with("no"), "{e}");
        rig.no_writes();
        assert_eq!(rig.sim.calls().last(), Some(&Call::Reset));
    }

    /// An app-only verdict with one write, for `foreign_plan`.
    fn one_write(addr: u32, len: u32) -> em_flashrules::Verdict {
        use em_flashrules::{Format, Plan, Region, Step, Verdict};
        Verdict {
            format: Some(Format::EspApp),
            plan: Some(Plan {
                format: Format::EspApp,
                steps: vec![Step::WriteBytes { addr, from: 0, len }],
                touches: vec![Region::new(addr, len)],
            }),
            needs_node_table: false,
            confirm: vec![],
            warnings: vec![],
            refusals: vec![],
        }
    }

    #[test]
    fn the_sector_erase_of_a_write_stays_where_the_write_is() {
        use em_flashrules::{BoardSpec, Region};
        let xiao = em_flashrules::board("xiaos3").unwrap();
        // A made-up board whose data window and flash end are not sector aligned, so that a
        // write's sector erase can reach where the write itself does not.
        let odd: &'static BoardSpec = Box::leak(Box::new(BoardSpec {
            flash_size: 0x2_0800,
            app: Region::new(0, 0x2_0800),
            data: Box::leak(Box::new([Region::new(0x1_0800, 0x800)])),
            ..*xiao
        }));
        let run = |spec: &'static BoardSpec| ForeignRun {
            spec,
            image: &[],
            given: BOARD_ONLY,
            backup: Path::new("/"),
        };
        let refused = |spec, addr, len| {
            let e = err(foreign_plan(&one_write(addr, len), &run(spec)));
            assert!(
                e.contains("would erase sectors outside"),
                "{addr:#x}+{len:#x}: {e}"
            );
        };
        // A write that does not start on a sector.
        refused(xiao, 0x1_0100, 0x100);
        // The erase of the last sector reaches the data window the write stops short of.
        refused(odd, 0x1_0000, 0x400);
        // The erase runs past the end of the flash.
        refused(odd, 0x2_0000, 0x400);
        // Aligned writes whose erase stays in their own sectors pass, also one that ends inside a
        // sector, on a real board.
        foreign_plan(&one_write(0x1_0000, 0x1234), &run(xiao)).unwrap();
        foreign_plan(&one_write(0x1_1000, 0x800), &run(odd)).unwrap();
        // The write itself over the window is the rules' business (W_OVERWRITES_DATA), not this
        // check's.
        foreign_plan(&one_write(0x1_0000, 0x1000), &run(odd)).unwrap();
    }
}
