//! The nRF52840 backend of `cargo xtask backup | restore | recover`, over the UF2 bootloader and
//! the `maint` tool image.
//!
//! These boards have no probe. The bootloader's `CURRENT.UF2` gives the app, and a small `maint`
//! image, flashed into the app area, serves the bond store, `/lfs` and the QSPI `/ext` over USB
//! (see `em-maint`). The flows:
//!
//! - **backup:** touch into the bootloader (the drive serial must match `--serial`), read
//!   `INFO_UF2.TXT` and `CURRENT.UF2`, flash `maint`, read every region twice and compare with
//!   the device's SHA-256, write the manifest last, then flash the app back.
//! - **restore:** verify a private copy of the backup, take a safety backup of the board as it
//!   is (abort if that fails), write `ext`, `bond`, then `lfs` (identity last) changing only the
//!   sectors that differ, compare SHA-256 of whole regions, then put the chosen app on.
//! - **recover:** restore, starting from a drive the user entered by double-tapping reset.
//!
//! Nothing here erases the whole chip, writes UICR, or writes outside the host's layout.

mod drive;
pub mod maint;
pub mod uf2;

#[cfg(test)]
mod e2e;
#[cfg(test)]
mod sim;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::args::{BackupCommand, RecoverImage, RestoreOpts};
use super::hash::sha256_hex;
use super::layout::{Layout, layout};
use super::manifest::{
    BOARD_FILE, MANIFEST, board_text_from, check_board, lists, make_manifest, valid_device,
    verify_manifest,
};
use super::safety::{
    BackupCleanup, PrivateDir, git_state, git_verdict, install_signal_cleanup, read_regular_max,
    write_private,
};
use crate::flash::valid_serial;
use crate::table::{self, Board, Role};
use crate::{Error, Result};
use maint::{
    Checked, Client, Link, Timeouts, check_info, clean_name, region_of, write_disabled_error,
};
use uf2::{APP_LIMIT, AppImage, Block, app_from_current, app_to_uf2, check_app};

/// The bootloader's description file.
const INFO_FILE: &str = "INFO_UF2.TXT";
/// The bootloader's image of its flash.
const CURRENT_FILE: &str = "CURRENT.UF2";
/// The most bytes read for a user-supplied or built UF2.
const MAX_UF2: u64 = 8 * 1024 * 1024;

/// A board as seen from the host: the bootloader drive and the USB ports. The real one is
/// [`drive::UsbStation`]; the tests have a simulated one.
pub trait Station {
    /// The time limits to use with the device.
    fn timeouts(&self) -> Timeouts;
    /// Whether this board's UF2 drive is there.
    fn drive_present(&mut self) -> bool;
    /// The 1200-baud touch of whichever port the board has.
    ///
    /// # Errors
    ///
    /// The board has no port, or the touch failed.
    fn touch(&mut self) -> Result<()>;
    /// Waits (bounded) for the UF2 drive.
    ///
    /// # Errors
    ///
    /// The drive did not appear in time.
    fn wait_drive(&mut self) -> Result<()>;
    /// The USB serial the drive itself reports.
    ///
    /// # Errors
    ///
    /// The drive cannot be queried.
    fn drive_serial(&mut self) -> Result<String>;
    /// Reads a file of the drive.
    ///
    /// # Errors
    ///
    /// The file cannot be read in time.
    fn read_drive_file(&mut self, name: &str) -> Result<Vec<u8>>;
    /// Copies a UF2 to the drive and waits until the bootloader has taken it and the drive is
    /// gone.
    ///
    /// # Errors
    ///
    /// The copy failed or the drive did not leave.
    fn flash_uf2(&mut self, uf2: &[u8]) -> Result<()>;
    /// Waits for the maint port and opens it.
    ///
    /// # Errors
    ///
    /// The port did not appear or cannot be opened.
    fn open_maint(&mut self) -> Result<Box<dyn Link>>;
    /// Waits (bounded) for the board's own port to reappear after an app was flashed.
    fn wait_app(&mut self) -> bool;
    /// The write error the last [`Station::flash_uf2`] tolerated because the drive had gone
    /// (the bootloader resets when the last block lands), if there was one.
    fn last_write_error(&mut self) -> Option<String> {
        None
    }
}

// ---------------------------------------------------------------------------------------------
// INFO_UF2.TXT

/// What `INFO_UF2.TXT` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootInfo {
    /// The bootloader version line, for example `UF2 Bootloader 0.6.1`.
    pub version: String,
    /// The `Model:` line.
    pub model: String,
    /// The `Board-ID:` line.
    pub board_id: String,
}

/// Parses `INFO_UF2.TXT`. Everything is cleaned of control characters.
///
/// # Errors
///
/// The text has neither a Model nor a Board-ID line, so it is not a bootloader's description.
pub fn parse_boot_info(text: &str) -> Result<BootInfo> {
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| clean_name(v.trim()))
            .unwrap_or_default()
    };
    let version = text
        .lines()
        .next()
        .map(|l| l.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .map(|l| clean_name(&l))
        .unwrap_or_default();
    let info = BootInfo {
        version,
        model: value("Model:"),
        board_id: value("Board-ID:"),
    };
    if info.model.is_empty() && info.board_id.is_empty() {
        return Err(Error::from(
            "INFO_UF2.TXT has no Model or Board-ID line: not an Adafruit UF2 bootloader drive",
        ));
    }
    Ok(info)
}

/// The words that put a Model or Board-ID in a board's family.
fn family_words(board: Board) -> &'static [&'static str] {
    match board {
        Board::Xiao => &["xiao", "seeed"],
        Board::HeltecT1 => &["heltec", "mesh-node-t1"],
        Board::Rak3401 => &["rak"],
        Board::Techo => &["techo", "t-echo", "t_echo", "lilygo"],
        Board::Xiao54 => &[],
    }
}

/// Whether `w` occurs in `text` at the start of a word (`rak` is in `rak4631`, not in `tracker`).
fn has_word(text: &str, w: &str) -> bool {
    text.match_indices(w).any(|(i, _)| {
        text[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric())
    })
}

/// Checks the bootloader's Model and Board-ID against the board. Vendor builds differ, so an
/// unknown ID is accepted (the caller records it); one that clearly belongs to another nRF52840
/// board family is refused. Returns whether the ID was recognised as this board's.
///
/// # Errors
///
/// The Model or Board-ID names another board.
pub fn check_boot_info(info: &BootInfo, board: Board) -> Result<bool> {
    let text = format!("{} {}", info.model, info.board_id).to_ascii_lowercase();
    let hits = |b: Board| family_words(b).iter().any(|w| has_word(&text, w));
    if hits(board) {
        return Ok(true);
    }
    let other = [Board::Xiao, Board::HeltecT1, Board::Rak3401, Board::Techo]
        .into_iter()
        .find(|b| *b != board && hits(*b));
    match other {
        Some(b) => Err(Error::from(format!(
            "the bootloader says Model `{}`, Board-ID `{}`: that is a {b}, not a {board}; \
             nothing was written",
            info.model, info.board_id
        ))),
        None => Ok(false),
    }
}

impl BootInfo {
    /// The `source` line of `board.txt`.
    fn source(&self, what: &str) -> String {
        format!(
            "{what}; bootloader={}; board-id={}; model={}",
            self.version, self.board_id, self.model
        )
    }
}

// ---------------------------------------------------------------------------------------------
// The maint image and the board's app

/// The maint tool image for one board, checked.
struct MaintImage {
    uf2: Vec<u8>,
    /// End of the image (exclusive).
    end: u32,
    blocks: Vec<Block>,
}

/// Loads `fw-nrf/out/<maint>.uf2` for `board` and checks it like the build does.
fn load_maint(root: &Path, board: Board) -> Result<MaintImage> {
    let img = table::find(board, Role::Maint)
        .ok_or_else(|| Error::from(format!("{board} has no maint image")))?;
    let base = app_base(layout(board));
    let path = root.join("fw-nrf/out").join(format!("{}.uf2", img.bin));
    let uf2 = read_image_file(&path).map_err(|e| {
        Error::from(format!(
            "{e}; build it first: cargo xtask build {board} maint"
        ))
    })?;
    if img.base != base {
        return Err(Error::from(format!(
            "{board}: maint base differs from the layout"
        )));
    }
    let span = check_app(&uf2, base, APP_LIMIT)
        .map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
    let blocks = uf2::parse(&uf2)?;
    Ok(MaintImage {
        uf2,
        end: span.hi,
        blocks,
    })
}

/// The first address of a board's app, from its layout.
fn app_base(l: &Layout) -> u32 {
    l.file("app.bin")
        .expect("every nRF52840 layout has app.bin")
        .addr
}

/// Reads a UF2 file: a regular file, not a symlink, of bounded size.
fn read_image_file(path: &Path) -> Result<Vec<u8>> {
    read_regular_max(path, MAX_UF2)
}

/// What is in a board's app area.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AppState {
    /// An app (anything that is not maint and not blank).
    Present(AppImage),
    /// Erased flash.
    Empty,
    /// The maint image: an earlier run was interrupted. The image is what the app area held,
    /// so the tail of the old app (past maint) is known.
    Maint(AppImage),
}

impl MaintImage {
    /// Whether `app` holds this image.
    fn is_in(&self, app: &AppImage) -> bool {
        self.blocks.iter().all(|b| {
            b.addr
                .checked_sub(app.base)
                .map(|at| at as usize)
                .and_then(|at| app.bytes.get(at..at + uf2::PAYLOAD))
                == Some(&b.data[..])
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The output directory of a backup

/// A new backup directory: files go into a private scratch directory first and move into place
/// when the data is verified; the manifest comes last. An unfinished one is removed, on error and
/// on Ctrl-C.
struct OutDir {
    abs: PathBuf,
    cleanup: Option<BackupCleanup>,
    tmp: PathBuf,
    staged: Vec<&'static str>,
    created: bool,
}

impl OutDir {
    fn prepare(out: &Path, names: Vec<&'static str>, allow_no_git: bool) -> Result<OutDir> {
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
        let created = !out.exists();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(out)?;
        fs::set_permissions(out, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        // Absolute, so git sees the real location whatever the working directory is.
        let abs = fs::canonicalize(out)?;
        let mut dir = OutDir {
            cleanup: Some(BackupCleanup::new(&abs, names)),
            tmp: PathBuf::new(),
            abs,
            staged: Vec::new(),
            created,
        };
        git_verdict(git_state(&dir.abs)?, allow_no_git, out)?;
        let tmp = PrivateDir::create_in(&dir.abs, ".tmp.")?;
        dir.tmp = tmp.path().to_path_buf();
        if let Some(c) = dir.cleanup.as_mut() {
            c.tmp = Some(tmp);
        }
        Ok(dir)
    }

    /// Writes one file into the scratch directory.
    fn stage(&mut self, name: &'static str, data: &[u8]) -> Result<()> {
        write_private(&self.tmp.join(name), data)?;
        self.staged.push(name);
        Ok(())
    }

    /// Moves the staged files into place, then writes `board.txt` and, last, the manifest.
    fn finish(self, l: &Layout, source: &str, device: &str) -> Result<PathBuf> {
        self.finish_with(l, source, device, verify_manifest)
    }

    /// [`OutDir::finish`] with the final check as a parameter. A backup that does not verify is
    /// removed, manifest first, so nothing that looks finished stays behind.
    fn finish_with(
        self,
        l: &Layout,
        source: &str,
        device: &str,
        verify: fn(&Path, &Layout) -> Result<()>,
    ) -> Result<PathBuf> {
        for name in &self.staged {
            fs::rename(self.tmp.join(name), self.abs.join(name))?;
        }
        write_private(
            &self.abs.join(BOARD_FILE),
            board_text_from(l, source, Some(device)).as_bytes(),
        )?;
        let mut names: Vec<&str> = self.staged.clone();
        names.push(BOARD_FILE);
        make_manifest(&self.abs, l, &names)?;
        if verify(&self.abs, l).is_err() {
            // Without the manifest, dropping `self` removes every file of the backup.
            let _ = fs::remove_file(self.abs.join(MANIFEST));
            return Err(Error::from(
                "the manifest of the new backup does not verify; the backup was removed",
            ));
        }
        Ok(self.abs.clone())
    }
}

impl Drop for OutDir {
    fn drop(&mut self) {
        // Removes the unfinished files, then the directory if this run made it and it is empty.
        drop(self.cleanup.take());
        if self.created && !self.abs.join(MANIFEST).exists() {
            let _ = fs::remove_dir(&self.abs);
        }
    }
}

/// The names an nRF52840 backup may contain, which an interrupted one removes again.
fn backup_names(l: &Layout) -> Vec<&'static str> {
    l.files
        .iter()
        .map(|f| f.name)
        .filter(|n| *n != "stock.uf2")
        .chain([BOARD_FILE])
        .collect()
}

// ---------------------------------------------------------------------------------------------
// A verified private copy of a backup

/// The files of a verified backup, in memory.
struct Loaded {
    files: BTreeMap<&'static str, Vec<u8>>,
    /// The `source` line of `board.txt`, if there is one.
    source: Option<String>,
    /// The `device` line of `board.txt`: the node the backup was read from.
    device: Option<String>,
}

/// The most bytes of `.crc` and `board.txt` that are read.
const TEXT_MAX: u64 = 64 * 1024;

/// Copies the backup into a private directory, verifies the manifest and `board.txt` on the
/// copies, and loads only the files the manifest lists, so what is verified is what is written.
/// (The verification works on a directory, so the copy is a mode-700 directory in the temporary
/// directory, removed on exit and on Ctrl-C; every read is capped at the size of the layout.)
fn load_verified(dir: &Path, l: &'static Layout) -> Result<Loaded> {
    if !dir.is_dir() {
        return Err(Error::from(format!("{}: not a directory", dir.display())));
    }
    let tmp = PrivateDir::create_in(&std::env::temp_dir(), "xtask-nrf52-")?;
    let cap = |name: &str| {
        l.file(name)
            .and_then(|f| f.size)
            .map_or(TEXT_MAX, u64::from)
    };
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
            Ok(_) => write_private(
                &tmp.path().join(name),
                &read_regular_max(&src, cap(name).max(1))?,
            )?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::from(format!("{}: {e}", src.display()))),
        }
    }
    // The gate: nothing touches the board before this passes.
    verify_manifest(tmp.path(), l)
        .map_err(|e| Error::from(format!("backup does not verify; refusing ({e})")))?;
    let device = check_board(tmp.path(), l)?;
    let mut files = BTreeMap::new();
    for f in l.files.iter().filter(|f| f.name != "stock.uf2") {
        if lists(tmp.path(), l, f.name)? {
            files.insert(
                f.name,
                read_regular_max(&tmp.path().join(f.name), cap(f.name))?,
            );
        }
    }
    let source = if lists(tmp.path(), l, BOARD_FILE)? {
        let text =
            String::from_utf8_lossy(&read_regular_max(&tmp.path().join(BOARD_FILE), TEXT_MAX)?)
                .into_owned();
        text.lines()
            .find_map(|x| x.strip_prefix("source="))
            .map(str::to_owned)
    } else {
        None
    };
    Ok(Loaded {
        files,
        source,
        device,
    })
}

// ---------------------------------------------------------------------------------------------
// The job

type Dev = Client<Box<dyn Link>>;

/// What to do with the app at the end of a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppPlan {
    /// `--app backup`: the backup's `app.bin`.
    Backup,
    /// No option given: `app.bin` if the backup has one, else an error that asks for a choice.
    Default,
    /// `recover`: `app.bin` if the backup has one, else leave the board in the bootloader.
    BackupOrNone,
    /// `--app none`: flash nothing; leave the board in the bootloader.
    None,
    /// `--app <role>`: a built image from `fw-nrf/out`.
    Role(Role),
    /// `--image <file>`.
    Image(PathBuf),
    /// `--data-only`: the app that was on the board before.
    Original,
}

impl AppPlan {
    /// Reads the options of `restore`.
    ///
    /// # Errors
    ///
    /// An unknown role, or a role that is not an app.
    pub fn from_opts(opts: &RestoreOpts) -> Result<AppPlan> {
        if opts.data_only {
            return Ok(AppPlan::Original);
        }
        if let Some(p) = &opts.image {
            return Ok(AppPlan::Image(p.clone()));
        }
        match opts.app.as_deref() {
            None => Ok(AppPlan::Default),
            Some("backup") => Ok(AppPlan::Backup),
            Some("none") => Ok(AppPlan::None),
            Some(r) => {
                let role = Role::parse(r).ok_or_else(|| {
                    Error::from(format!(
                        "--app wants backup, none or a role (companion, repeater, room-server, \
                         sensor, kiss), not `{r}`"
                    ))
                })?;
                if role.is_tool() || role.is_dev() {
                    return Err(Error::from(format!(
                        "--app {role}: not an app image to run"
                    )));
                }
                Ok(AppPlan::Role(role))
            }
        }
    }
}

/// What the app step does, decided before the board is touched.
enum AppSource {
    /// Flash this app (a UF2 is built from it once the board's own app is known).
    Flash(AppImage, String),
    /// Put back the app that was on the board.
    Original,
    /// Leave the board in the bootloader.
    Leave,
}

struct Job<'a> {
    st: &'a mut dyn Station,
    board: Board,
    layout: &'static Layout,
    serial: String,
    maint: MaintImage,
    base: u32,
    /// Accept a bootloader whose Board-ID is not known.
    allow_unknown: bool,
}

impl<'a> Job<'a> {
    fn new(
        st: &'a mut dyn Station,
        root: &Path,
        board: Board,
        serial: &str,
        allow_unknown: bool,
    ) -> Result<Job<'a>> {
        let layout = layout(board);
        Ok(Job {
            st,
            board,
            layout,
            serial: serial.to_owned(),
            maint: load_maint(root, board)?,
            base: app_base(layout),
            allow_unknown,
        })
    }

    /// Gets the board to the bootloader (touching it unless `require_drive`), checks that the
    /// drive is this board's and that the bootloader is for this kind of board.
    fn enter_bootloader(&mut self, require_drive: bool) -> Result<BootInfo> {
        if !self.st.drive_present() {
            if require_drive {
                return Err(Error::from(format!(
                    "no UF2 drive for serial {}: double-tap reset so the board shows its drive, \
                     then run this again",
                    self.serial
                )));
            }
            self.st.touch()?;
            self.st.wait_drive()?;
        }
        let ds = self.st.drive_serial()?;
        if !ds.eq_ignore_ascii_case(&self.serial) {
            return Err(Error::from(format!(
                "the drive reports serial `{}`, not {}; nothing was written",
                clean_name(&ds),
                self.serial
            )));
        }
        let raw = self.st.read_drive_file(INFO_FILE)?;
        let info = parse_boot_info(&String::from_utf8_lossy(&raw))?;
        let known = check_boot_info(&info, self.board)?;
        eprintln!(
            "bootloader: {}, Model `{}`, Board-ID `{}`",
            info.version, info.model, info.board_id
        );
        if !known {
            if !self.allow_unknown {
                return Err(Error::from(format!(
                    "Board-ID `{}` is not one this tool knows for a {}; nothing was written. If \
                     this really is a {}, run again with --allow-unknown-bootloader",
                    info.board_id, self.board, self.board
                )));
            }
            eprintln!(
                "warning: Board-ID `{}` is not one this tool knows for a {}; it is recorded in \
                 board.txt",
                info.board_id, self.board
            );
        }
        Ok(info)
    }

    /// Reads `CURRENT.UF2` twice (the two must agree) and cuts the app out of it. Every block
    /// of the app area must be there: a short file would read as erased flash.
    fn snapshot(&mut self) -> Result<AppState> {
        let first = self.st.read_drive_file(CURRENT_FILE)?;
        let second = self.st.read_drive_file(CURRENT_FILE)?;
        if first != second {
            return Err(Error::from(
                "CURRENT.UF2 reads differently the second time; nothing was written",
            ));
        }
        let app = app_from_current(&first, self.base, APP_LIMIT, true)?;
        Ok(if app.is_empty() {
            AppState::Empty
        } else if self.maint.is_in(&app) {
            AppState::Maint(app)
        } else {
            AppState::Present(app)
        })
    }

    /// Flashes maint, opens it and checks INFO against the layout.
    fn start_maint(&mut self) -> Result<(Dev, Checked)> {
        eprintln!("flashing the maint tool image");
        self.st.flash_uf2(&self.maint.uf2)?;
        let link = self.st.open_maint()?;
        let mut dev = Client::new(link, self.st.timeouts());
        let info = dev.info()?;
        let checked = check_info(&info, self.layout, &self.serial)?;
        eprintln!(
            "maint: board `{}`{}{}",
            checked.board,
            if checked.has_ext { ", ext offered" } else { "" },
            if checked.wdt_ms > 0 {
                format!(", watchdog {} ms", checked.wdt_ms)
            } else {
                String::new()
            }
        );
        Ok((dev, checked))
    }

    /// Reads every region twice, compares the reads with each other and with the device's
    /// SHA-256, and hands each verified region to `keep`. Sizes come from the layout.
    fn read_board(
        &self,
        dev: &mut Dev,
        keep: &mut dyn FnMut(&'static str, &[u8]) -> Result<()>,
    ) -> Result<Vec<(&'static str, Vec<u8>)>> {
        let mut all = Vec::new();
        for f in self.layout.regions() {
            let Some(region) = region_of(f.name) else {
                continue;
            };
            let len = f.size.expect("a window has a size");
            eprintln!("reading {} ({len} bytes), twice", f.name);
            let a = dev.read_region(region, len, |_| ())?;
            let b = dev.read_region(region, len, |_| ())?;
            if a != b {
                return Err(Error::from(format!("{}: two reads differ", f.name)));
            }
            let want = sha256_hex(&a);
            let got = dev.sha(region, 0, len)?;
            if want != got {
                return Err(Error::from(format!(
                    "{}: the device's SHA-256 differs from what was read",
                    f.name
                )));
            }
            keep(f.name, &a)?;
            all.push((f.name, a));
        }
        Ok(all)
    }

    /// Leaves maint for the bootloader: TO_BOOTLOADER on the working client, or a touch (only if
    /// the drive is not already there) when that does not work.
    fn leave_maint(&mut self, dev: Option<Dev>) -> Result<()> {
        let asked = dev
            .map(|mut d| d.request_bootloader().is_ok())
            .unwrap_or(false);
        if asked && self.st.wait_drive().is_ok() {
            return Ok(());
        }
        if !self.st.drive_present() {
            self.st.touch()?;
        }
        self.st.wait_drive()
    }

    /// Flashes an app UF2 and waits for the board to come back. A write that failed with no port
    /// coming back is a failed app step.
    fn put_app(&mut self, uf2: &[u8]) -> Result<()> {
        eprintln!("flashing the app");
        self.st.flash_uf2(uf2)?;
        let write_error = self.st.last_write_error();
        if self.st.wait_app() {
            eprintln!("the board restarted");
        } else if let Some(e) = write_error {
            return Err(Error::from(format!(
                "the app write failed ({e}) and no USB port came back"
            )));
        } else {
            eprintln!("warning: no USB port came back within the wait; the app may not enumerate");
        }
        Ok(())
    }

    /// Best effort after a failure before anything was changed: the board's own app again.
    fn return_original(&mut self, dev: Option<Dev>, app: &AppState) -> Result<()> {
        self.leave_maint(dev)?;
        match app {
            AppState::Present(a) => {
                let uf2 = app_to_uf2(a, self.maint.end)?;
                self.put_app(&uf2)
            }
            _ => {
                eprintln!("there was no app to put back; the board stays in the bootloader");
                Ok(())
            }
        }
    }

    /// Runs `step`; if it fails, puts the original app back and reports both.
    fn or_return<T>(&mut self, app: &AppState, step: Result<T>) -> Result<T> {
        self.or_return_with(None, app, step)
    }

    /// [`Job::or_return`], leaving maint through the working client `dev`.
    fn or_return_with<T>(
        &mut self,
        dev: Option<Dev>,
        app: &AppState,
        step: Result<T>,
    ) -> Result<T> {
        step.map_err(|e| match self.return_original(dev, app) {
            Ok(()) => e,
            Err(e2) => Error::from(format!(
                "{e}; also, putting the app back failed ({e2}): flash it by hand"
            )),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// backup

/// `backup`: see the module docs.
pub fn backup(
    st: &mut dyn Station,
    root: &Path,
    board: Board,
    serial: &str,
    out: &Path,
    allow_no_git: bool,
    allow_unknown: bool,
) -> Result<()> {
    let mut job = Job::new(st, root, board, serial, allow_unknown)?;
    let mut dir = OutDir::prepare(out, backup_names(job.layout), allow_no_git)?;
    let boot = job.enter_bootloader(false)?;
    let app = match job.snapshot()? {
        AppState::Present(a) => a,
        AppState::Empty => {
            return Err(Error::from(
                "the board has no app (its app area is blank): flash one first, then back up",
            ));
        }
        AppState::Maint(_) => {
            return Err(Error::from(
                "the board is running the maint tool image (an earlier run was interrupted), so \
                 its own app is not there to back up: finish that run with `restore` or \
                 `recover`, or flash an app",
            ));
        }
    };
    let state = AppState::Present(app);
    let AppState::Present(app) = &state else {
        unreachable!("just built as Present")
    };
    dir.stage("app.bin", &app.bytes)?;
    let data = (|| -> Result<Dev> {
        let (mut dev, _checked) = job.start_maint()?;
        job.read_board(&mut dev, &mut |name, data| dir.stage(name, data))?;
        Ok(dev)
    })();
    let dev = job.or_return(&state, data)?;
    let source = boot.source("xtask backup");
    let device = job.serial.to_ascii_uppercase();
    let done = dir.finish(job.layout, &source, &device);
    let path = match done {
        Ok(p) => p,
        Err(e) => return job.or_return_with(Some(dev), &state, Err(e)),
    };
    // The data is safe; now the app goes back.
    let back = job
        .leave_maint(Some(dev))
        .and_then(|()| app_to_uf2(app, job.maint.end))
        .and_then(|uf2| job.put_app(&uf2));
    back.map_err(|e| {
        Error::from(format!(
            "the backup in {} is complete and verified, but putting the app back failed: {e}. \
             Flash it with `cargo xtask restore {board} --serial {serial} <dir> --app backup`",
            path.display()
        ))
    })?;
    eprintln!("backup ok: {}", path.display());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// restore and recover

/// The options of a `restore` or `recover` run.
pub struct RestoreRun<'a> {
    /// The backup directory.
    pub dir: &'a Path,
    /// The app step.
    pub plan: AppPlan,
    /// Where the safety backup goes (default: `<dir>.before-<UTC>`).
    pub safety: Option<&'a Path>,
    /// `recover`: the drive must already be there (the user double-tapped).
    pub require_drive: bool,
    /// Whether a git work tree around the directories is accepted.
    pub allow_no_git: bool,
    /// The UTC stamp for the safety directory name.
    pub stamp: String,
    /// Accept a backup read from another node (`--clone-identity`).
    pub clone_identity: bool,
    /// Accept an unknown bootloader Board-ID.
    pub allow_unknown: bool,
}

/// Decides the app step from the plan, and builds its UF2, before the board is touched.
fn resolve_app(job: &Job<'_>, root: &Path, plan: &AppPlan, backup: &Loaded) -> Result<AppSource> {
    let from_image = |bytes: &[u8], what: &str| -> Result<AppSource> {
        // Normalised through an app image: every gap is filled, every block is inside the app
        // area, and the pages the maint image used are covered.
        check_app(bytes, job.base, APP_LIMIT).map_err(|e| Error::from(format!("{what}: {e}")))?;
        let img = app_from_current(bytes, job.base, APP_LIMIT, false)?;
        if img.is_empty() {
            return Err(Error::from(format!("{what}: the app image is empty")));
        }
        Ok(AppSource::Flash(img, what.to_owned()))
    };
    let from_backup = || -> Result<AppSource> {
        let bytes = backup
            .files
            .get("app.bin")
            .ok_or_else(|| Error::from("the backup has no app.bin"))?;
        let img = AppImage {
            base: job.base,
            bytes: bytes.clone(),
        };
        if img.is_empty() {
            return Err(Error::from("the backup's app.bin is empty"));
        }
        Ok(AppSource::Flash(img, "the backup's app.bin".to_owned()))
    };
    match plan {
        AppPlan::Backup => from_backup(),
        AppPlan::Default if backup.files.contains_key("app.bin") => from_backup(),
        AppPlan::Default => Err(Error::from(
            "the backup has no app.bin: choose the app with --app none, --app <role>, --image \
             <file> or --data-only",
        )),
        AppPlan::BackupOrNone if backup.files.contains_key("app.bin") => from_backup(),
        AppPlan::BackupOrNone | AppPlan::None => Ok(AppSource::Leave),
        AppPlan::Original => Ok(AppSource::Original),
        AppPlan::Role(r) => {
            let img = table::find(job.board, *r)
                .ok_or_else(|| Error::from(format!("{} has no {r} image", job.board)))?;
            let path = root
                .join("fw-nrf/out")
                .join(format!("{}.uf2", img.stem(false)));
            let bytes = read_image_file(&path).map_err(|e| {
                Error::from(format!(
                    "{e}; build it first: cargo xtask build {} {r}",
                    job.board
                ))
            })?;
            from_image(&bytes, &format!("the {r} image"))
        }
        AppPlan::Image(p) => {
            let bytes = read_image_file(p)?;
            from_image(&bytes, &format!("{}", p.display()))
        }
    }
}

/// Makes the target region equal to `target`, writing only the sectors that differ from
/// `current`, then compares the SHA-256 of the whole region (with one repair pass from a fresh
/// read if it differs). Returns the sectors written and the sectors in the region.
fn sync_region(dev: &mut Dev, name: &str, target: &[u8], current: &[u8]) -> Result<(usize, usize)> {
    let region = region_of(name).ok_or_else(|| Error::from(format!("{name}: not a region")))?;
    let sector = em_maint::SECTOR_LEN;
    if target.len() != current.len() || !target.len().is_multiple_of(sector) {
        return Err(Error::from(format!("{name}: sizes do not fit the layout")));
    }
    let len = u32::try_from(target.len()).map_err(|_| Error::from("region too large"))?;
    let want = sha256_hex(target);
    let mut written = 0;
    let pass = |dev: &mut Dev, have: &[u8]| -> Result<usize> {
        let mut n = 0;
        for (i, (t, h)) in target.chunks(sector).zip(have.chunks(sector)).enumerate() {
            if t != h {
                dev.write_sector(region, (i * sector) as u32, t)?;
                n += 1;
            }
        }
        Ok(n)
    };
    written += pass(dev, current)?;
    if dev.sha(region, 0, len)? != want {
        // Something differs from what was assumed: look at the region itself, once.
        let now = dev.read_region(region, len, |_| ())?;
        written += pass(dev, &now)?;
        if dev.sha(region, 0, len)? != want {
            return Err(Error::from(format!(
                "{name}: the region does not match the backup after writing"
            )));
        }
    }
    Ok((written, target.len() / sector))
}

/// `restore` and `recover`: see the module docs.
pub fn restore(
    st: &mut dyn Station,
    root: &Path,
    board: Board,
    serial: &str,
    run: &RestoreRun<'_>,
) -> Result<()> {
    let mut job = Job::new(st, root, board, serial, run.allow_unknown)?;
    // Nothing touches the board before the backup, the app choice and the safety directory are
    // all in order.
    let backup = load_verified(run.dir, job.layout)?;
    check_device(&backup, serial, run.clone_identity)?;
    for f in job.layout.regions().filter(|f| region_of(f.name).is_some()) {
        if !backup.files.contains_key(f.name) {
            return Err(Error::from(format!(
                "the backup has no {}: a restore needs every region of the board; nothing was \
                 touched",
                f.name
            )));
        }
    }
    let app_source = resolve_app(&job, root, &run.plan, &backup)?;
    let safety_path = match run.safety {
        Some(p) => p.to_path_buf(),
        None => safety_dir_for(run.dir, &run.stamp),
    };
    let mut safety = OutDir::prepare(&safety_path, backup_names(job.layout), run.allow_no_git)?;
    if let Some(src) = &backup.source {
        eprintln!("backup source: {}", clean_name(src));
    }

    let boot = job.enter_bootloader(run.require_drive)?;
    let original = job.snapshot()?;
    if matches!(original, AppState::Maint(_)) {
        eprintln!("the board is running maint (an earlier run was interrupted); carrying on");
    }
    if let AppState::Present(a) = &original {
        safety.stage("app.bin", &a.bytes)?;
    }
    let started = job.start_maint();
    let (mut dev, checked) = job.or_return(&original, started)?;
    if checked.write_disabled {
        let e = write_disabled_error(&checked);
        return job.or_return_with(Some(dev), &original, Err(e));
    }
    // The safety backup: the board as it is, verified, before a byte is written.
    let current = (|| -> Result<Vec<(&'static str, Vec<u8>)>> {
        let cur = job.read_board(&mut dev, &mut |n, d| safety.stage(n, d))?;
        let me = job.serial.to_ascii_uppercase();
        safety.finish(
            job.layout,
            &boot.source("xtask restore (safety backup)"),
            &me,
        )?;
        Ok(cur)
    })();
    let current = job.or_return(&original, current).map_err(|e| {
        Error::from(format!(
            "the safety backup failed, nothing was changed: {e}"
        ))
    })?;
    eprintln!("safety backup: {}", safety_path.display());

    // From here on the data is changing: a failure leaves the board on maint, and running the
    // same command again finishes the job.
    let written = (|| -> Result<()> {
        for name in ["ext.bin", "bond.bin", "lfs.bin"] {
            let Some(target) = backup.files.get(name) else {
                continue;
            };
            let have = current
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, d)| d.as_slice())
                .ok_or_else(|| Error::from(format!("{name}: the board has no such region")))?;
            let (w, total) = sync_region(&mut dev, name, target, have)?;
            eprintln!("{name}: wrote {w} of {total} sectors, SHA-256 matches");
        }
        Ok(())
    })();
    if let Err(e) = written {
        return Err(Error::from(format!(
            "restore stopped part-way: {e}. The board is still running maint: run the same \
             command again to finish. The board as it was is in {}",
            safety_path.display()
        )));
    }
    eprintln!("data restored and verified");

    // Every page maint used, and every page of the old app, is rewritten or erased.
    let cover = match &original {
        AppState::Present(a) | AppState::Maint(a) => a.end_addr().max(job.maint.end),
        AppState::Empty => job.maint.end,
    };
    let finish = |job: &mut Job<'_>, dev: Dev| -> Result<()> {
        job.leave_maint(Some(dev))?;
        match &app_source {
            AppSource::Flash(img, what) => {
                eprintln!("app: {what}");
                let uf2 = app_to_uf2(img, cover)?;
                job.put_app(&uf2)
            }
            AppSource::Original => match &original {
                AppState::Present(a) => {
                    let uf2 = app_to_uf2(a, cover)?;
                    job.put_app(&uf2)
                }
                AppState::Maint(_) => Err(Error::from(format!(
                    "the board was running maint (an earlier run was interrupted), so there is \
                     no app of its own to put back. The data is restored and verified, and the \
                     board waits in the bootloader. The board as it was just before this run is \
                     in {}; the earlier run's safety backup, {}.before-*, may hold the app. Run \
                     again with --app backup or --image <file>",
                    safety_path.display(),
                    run.dir.display()
                ))),
                AppState::Empty => {
                    eprintln!("there was no app on the board; it stays in the bootloader");
                    Ok(())
                }
            },
            AppSource::Leave => {
                eprintln!(
                    "no app flashed: the board is in the bootloader (UF2 drive); flash one with \
                     `cargo xtask flash`"
                );
                Ok(())
            }
        }
    };
    finish(&mut job, dev).map_err(|e| {
        Error::from(format!(
            "the data is restored and verified, but the app step failed: {e}. Flash an app with \
             `cargo xtask flash {board} <role> --serial {serial}`"
        ))
    })?;
    eprintln!("restore ok");
    Ok(())
}

/// A backup belongs to the node it was read from: its identity is in `/lfs`. Putting it on
/// another node gives two nodes one identity, so that needs `--clone-identity`.
fn check_device(backup: &Loaded, serial: &str, clone: bool) -> Result<()> {
    let me = serial.to_ascii_uppercase();
    let problem = match backup.device.as_deref() {
        Some(d) if d == me => return Ok(()),
        Some(d) if valid_device(d) => {
            format!("this backup was read from node {d}, not from {me}")
        }
        _ => "this backup does not say which node it was read from (board.txt has no device \
              id)"
        .to_owned(),
    };
    if clone {
        eprintln!(
            "warning: {problem}. --clone-identity: after this, two nodes will share one identity \
             (the same key); the mesh will not tell them apart"
        );
        return Ok(());
    }
    Err(Error::from(format!(
        "{problem}; restoring it would give two nodes one identity. Nothing was touched. To do it \
         anyway, run again with --clone-identity"
    )))
}

/// `<dir>.before-<stamp>`, next to `dir`.
fn safety_dir_for(dir: &Path, stamp: &str) -> PathBuf {
    let mut name = dir
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "backup".into());
    name.push(format!(".before-{stamp}"));
    dir.with_file_name(name)
}

/// `YYYYMMDDTHHMMSSZ` for a time given as Unix seconds.
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

// ---------------------------------------------------------------------------------------------
// the command line

/// Runs one `backup`, `restore` or `recover` command for an nRF52840 board.
pub fn run(root: &Path, cmd: &BackupCommand) -> Result<()> {
    let serial_of = |s: &Option<String>| -> Result<String> {
        let s = s.as_deref().ok_or_else(|| {
            Error::from(
                "--serial is required for the nRF52840 boards: several boards share one flash \
                 layout, so the board is never guessed",
            )
        })?;
        if !valid_serial(s) {
            return Err(Error::from(format!("`{s}` is not a board serial")));
        }
        Ok(s.to_ascii_uppercase())
    };
    let allow_no_git = std::env::var("NRF54_ALLOW_NO_GIT").as_deref() == Ok("1");
    let stamp = utc_stamp(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    );
    match cmd {
        BackupCommand::Backup {
            board,
            serial,
            dir,
            allow_unknown_bootloader,
        } => {
            let serial = serial_of(serial)?;
            install_signal_cleanup()?;
            let mut st = drive::UsbStation::new(&serial);
            backup(
                &mut st,
                root,
                *board,
                &serial,
                dir,
                allow_no_git,
                *allow_unknown_bootloader,
            )
        }
        BackupCommand::Restore {
            board,
            serial,
            dir,
            opts,
        } => {
            let serial = serial_of(serial)?;
            let plan = AppPlan::from_opts(opts)?;
            install_signal_cleanup()?;
            let mut st = drive::UsbStation::new(&serial);
            let r = RestoreRun {
                dir,
                plan,
                safety: opts.safety_backup.as_deref(),
                require_drive: false,
                allow_no_git,
                stamp,
                clone_identity: opts.clone_identity,
                allow_unknown: opts.allow_unknown_bootloader,
            };
            restore(&mut st, root, *board, &serial, &r)
        }
        BackupCommand::Recover {
            board,
            serial,
            dir,
            image,
            clone_identity,
            allow_unknown_bootloader,
        } => {
            if *image != RecoverImage::None {
                return Err(Error::from(
                    "--restore-full and --stock-hex are for the nRF54L15: recover on an nRF52840 \
                     restores the backup's data and its app.bin",
                ));
            }
            let serial = serial_of(serial)?;
            install_signal_cleanup()?;
            let mut st = drive::UsbStation::new(&serial);
            let r = RestoreRun {
                dir,
                plan: AppPlan::BackupOrNone,
                safety: None,
                require_drive: true,
                allow_no_git,
                stamp,
                clone_identity: *clone_identity,
                allow_unknown: *allow_unknown_bootloader,
            };
            restore(&mut st, root, *board, &serial, &r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_stamp(951_782_400), "20000229T000000Z");
        assert_eq!(utc_stamp(1_795_998_245), "20261130T002405Z");
        assert_eq!(utc_stamp(4_102_444_799), "20991231T235959Z");
    }

    #[test]
    fn safety_dir_sits_next_to_the_backup() {
        let p = safety_dir_for(Path::new("/b/x/"), "20261129T000000Z");
        assert_eq!(p, Path::new("/b/x.before-20261129T000000Z"));
        let p = safety_dir_for(Path::new("rel"), "S");
        assert_eq!(p, Path::new("rel.before-S"));
    }

    #[test]
    fn bootloader_text() {
        let t = "UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0) lib/tinyusb\nModel: Seeed XIAO nRF52840 Sense\nBoard-ID: Seeed_XIAO_nRF52840_Sense\nSoftDevice: S140 version 6.1.1\nDate: Sep  2 2020\n";
        let i = parse_boot_info(t).unwrap();
        assert_eq!(i.version, "UF2 Bootloader 0.6.1");
        assert_eq!(i.board_id, "Seeed_XIAO_nRF52840_Sense");
        assert!(check_boot_info(&i, Board::Xiao).unwrap());
        let e = check_boot_info(&i, Board::Rak3401).unwrap_err().to_string();
        assert!(e.contains("not a rak3401-1w"), "{e}");
        assert!(parse_boot_info("").is_err());
        assert!(parse_boot_info("UF2 Bootloader 0.6.1\nDate: x\n").is_err());
        // An unknown ID is accepted and recorded; control characters never survive.
        let u = parse_boot_info("UF2 Bootloader 1\nBoard-ID: Mystery\u{1b}[2J-v9\n").unwrap();
        assert!(!check_boot_info(&u, Board::Techo).unwrap());
        assert!(!u.board_id.chars().any(char::is_control));
        assert!(u.source("x").contains("board-id=Mystery"));
    }

    #[test]
    fn family_words_match_whole_words_only() {
        assert!(has_word("wisblock rak4631 board", "rak"));
        assert!(has_word("seeed_xiao_nrf52840", "xiao"));
        assert!(!has_word("gps tracker 9000", "rak"));
        assert!(!has_word("breakout", "rak"));
        let info = BootInfo {
            version: "UF2 Bootloader 1".into(),
            model: "Tracker 9000".into(),
            board_id: "Tracker-9000".into(),
        };
        // Not a RAK because of "tracker": unknown, which the caller refuses by default.
        assert!(!check_boot_info(&info, Board::Techo).unwrap());
        assert!(!check_boot_info(&info, Board::Rak3401).unwrap());
    }

    #[test]
    fn other_families_are_refused_for_every_board() {
        let ids = [
            (Board::Xiao, "Seeed_XIAO_nRF52840_Sense"),
            (Board::HeltecT1, "mesh-node-t1"),
            (Board::Rak3401, "RAK4631-R"),
            (Board::Techo, "LilyGo-T-Echo-v1"),
        ];
        for (own, id) in ids {
            let info = BootInfo {
                version: "UF2 Bootloader 0.6.1".into(),
                model: String::new(),
                board_id: id.into(),
            };
            for (target, _) in ids {
                let r = check_boot_info(&info, target);
                if target == own {
                    assert!(r.unwrap(), "{own} as {target}");
                } else {
                    assert!(r.is_err(), "{own} id as {target}");
                }
            }
        }
    }

    #[test]
    fn app_options() {
        let o = |app: Option<&str>, image: Option<&str>, data_only| RestoreOpts {
            app: app.map(String::from),
            image: image.map(PathBuf::from),
            data_only,
            safety_backup: None,
            ..RestoreOpts::default()
        };
        assert_eq!(
            AppPlan::from_opts(&o(None, None, false)).unwrap(),
            AppPlan::Default
        );
        assert_eq!(
            AppPlan::from_opts(&o(None, None, true)).unwrap(),
            AppPlan::Original
        );
        assert_eq!(
            AppPlan::from_opts(&o(Some("backup"), None, false)).unwrap(),
            AppPlan::Backup
        );
        assert_eq!(
            AppPlan::from_opts(&o(Some("none"), None, false)).unwrap(),
            AppPlan::None
        );
        assert_eq!(
            AppPlan::from_opts(&o(Some("room-server"), None, false)).unwrap(),
            AppPlan::Role(Role::RoomServer)
        );
        assert!(matches!(
            AppPlan::from_opts(&o(None, Some("f.uf2"), false)).unwrap(),
            AppPlan::Image(_)
        ));
        for bad in ["maint", "bringup", "p256-selftest", "toaster"] {
            assert!(
                AppPlan::from_opts(&o(Some(bad), None, false)).is_err(),
                "{bad}"
            );
        }
    }
}
