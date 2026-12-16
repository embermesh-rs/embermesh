//! The ESP32-S3 boards seen through `espflash`: the [`EspTool`] the backend works with, the real
//! one ([`Espflash`]), MAC addresses, the by-id port, and the parse of `espflash board-info`.
//!
//! Every `espflash` run names the chip and the board's by-id port, never asks anything, and is
//! killed if it overruns its time limit. Reads and writes stay inside the layout's `full.bin`
//! window, and the only partial erase allowed is of the bond store or `/lfs`.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::super::layout::{ESP32S3, Layout};
use super::super::probe::capture_max;
use super::super::safety::{PrivateDir, current_uid};
use crate::flash::run_bounded;
use crate::{Error, Result};

/// Time limits, in seconds, for the `espflash` commands.
pub mod limit {
    /// `board-info`, `--version`, `reset`.
    pub const INFO: u64 = 30;
    /// One read of the whole flash.
    pub const READ: u64 = 600;
    /// A write (`write-bin`, `flash`).
    pub const WRITE: u64 = 600;
    /// An erase, of the whole chip or of a region.
    pub const ERASE: u64 = 180;
    /// How long to wait for the port to come back after the chip was reset.
    pub const PORT: u64 = 10;
}

/// Where udev names the serial ports by device.
pub const BY_ID: &str = "/dev/serial/by-id";
/// The by-id name of an ESP32-S3 USB-Serial-JTAG port is this, the MAC, then [`PORT_SUFFIX`].
pub const PORT_PREFIX: &str = "usb-Espressif_USB_JTAG_serial_debug_unit_";
/// See [`PORT_PREFIX`].
pub const PORT_SUFFIX: &str = "-if00";
/// `RTC_CNTL_OPTION1` of the ESP32-S3. Its bit 0, `FORCE_DOWNLOAD_BOOT`, makes the ROM start the
/// download mode at every reset but a power cycle. The firmware's `dfu` sets it, and `espflash`
/// does not clear it, so it is cleared (through the ROM loader's write-register command, by
/// `esptool write-mem`) before every reset this tool makes.
pub const RTC_OPTION1: u32 = 0x6000_812C;
/// The oldest `esptool` major version whose `write-mem` command line this backend uses.
pub const MIN_ESPTOOL_MAJOR: u32 = 5;
/// The oldest `espflash` major version whose command line this backend uses.
pub const MIN_ESPFLASH_MAJOR: u32 = 4;
/// The most bytes of `board-info` output that are parsed.
const MAX_INFO: usize = 16 * 1024;
/// The longest value of a `board-info` line that is accepted.
const MAX_VALUE: usize = 64;

/// What `espflash board-info` says about the board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChipInfo {
    /// The chip, as `board.txt` names it (`ESP32-S3`), or the cleaned name of another chip.
    pub chip: String,
    /// The base MAC address.
    pub mac: [u8; 6],
    /// The size of the SPI flash in bytes.
    pub flash_size: u32,
}

/// The operations the backend needs from a board. The real one is [`Espflash`]; the tests have a
/// simulated one.
pub trait EspTool {
    /// Reads the chip type, MAC and flash size.
    ///
    /// # Errors
    ///
    /// The board does not answer, or its answer cannot be parsed.
    fn board_info(&self) -> Result<ChipInfo>;
    /// Reads `len` bytes from `addr` into the new file `out`.
    ///
    /// # Errors
    ///
    /// The window is outside the flash, or the read fails.
    fn read_flash(&self, addr: u32, len: u32, out: &Path) -> Result<()>;
    /// Writes `file` at `addr` (erasing the sectors it covers first).
    ///
    /// # Errors
    ///
    /// The file does not fit the flash, or the write fails.
    fn write_bin(&self, addr: u32, file: &Path) -> Result<()>;
    /// Erases the whole flash.
    ///
    /// # Errors
    ///
    /// The erase fails.
    fn erase_flash(&self) -> Result<()>;
    /// Erases `len` bytes at `addr`: 4 KiB aligned, and only inside the bond store or `/lfs`.
    ///
    /// # Errors
    ///
    /// The window is refused (see [`check_erase_window`]), or the erase fails.
    fn erase_region(&self, addr: u32, len: u32) -> Result<()>;
    /// Erases the `otadata` partition at `addr`, `len` bytes, which the caller read from the
    /// partition table it flashed: 4 KiB aligned and inside the data area between the partition
    /// table and the first application slot (see [`check_otadata_window`]). It is a separate
    /// operation so that [`erase_region`](EspTool::erase_region) stays limited to the bond store
    /// and `/lfs`.
    ///
    /// # Errors
    ///
    /// The window is refused, or the erase fails.
    fn erase_otadata(&self, addr: u32, len: u32) -> Result<()>;
    /// Erases `len` bytes at `addr` of the flash, 4 KiB aligned, for a full restore: the backup's
    /// `full.bin` holds `0xFF` there. Only [`restore`](super::restore) and
    /// [`recover`](super::recover) call it, with the runs of the plan of
    /// [`chunks::plan`](super::chunks::plan); `erase_region` stays limited to the bond store and
    /// `/lfs`.
    ///
    /// # Errors
    ///
    /// The window is not whole sectors or is outside the flash, or the erase fails.
    fn erase_blank(&self, addr: u32, len: u32) -> Result<()>;
    /// Flashes an ELF with the partition table `table` (what `espflash flash` does), leaving the
    /// chip in its ROM loader: no stale slot boots before the caller has blanked `otadata` and
    /// called [`hard_reset`](EspTool::hard_reset).
    ///
    /// # Errors
    ///
    /// The flash size is not the layout's, or the flash fails.
    fn flash_elf(&self, elf: &Path, table: &Path, flash_size: &str) -> Result<()>;
    /// Resets the chip into its firmware.
    ///
    /// # Errors
    ///
    /// The reset fails.
    fn hard_reset(&self) -> Result<()>;
}

// ---------------------------------------------------------------------------------------------
// MAC addresses and the port

/// Parses a MAC address: `AA:BB:CC:DD:EE:FF` or 12 hex digits, in any case.
///
/// # Errors
///
/// Anything else.
pub fn mac_arg(s: &str) -> Result<[u8; 6]> {
    let bad = || {
        Error::from(format!(
            "`{}` is not a MAC address (AA:BB:CC:DD:EE:FF or 12 hex digits)",
            clean(s, MAX_VALUE)
        ))
    };
    let digits: String = match s.len() {
        12 => s.to_owned(),
        17 => {
            let b = s.as_bytes();
            if !(2..17).step_by(3).all(|i| b[i] == b':') {
                return Err(bad());
            }
            s.split(':').collect()
        }
        _ => return Err(bad()),
    };
    if digits.len() != 12 || !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(bad());
    }
    let mut mac = [0u8; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        *b = u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).map_err(|_| bad())?;
    }
    Ok(mac)
}

/// The MAC as `board.txt` records it: 12 uppercase hex digits.
pub fn mac_hex(mac: &[u8; 6]) -> String {
    mac.iter().map(|b| format!("{b:02X}")).collect()
}

/// The MAC as `AA:BB:CC:DD:EE:FF`, the form of the by-id port name.
pub fn mac_colon(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The by-id port of the board with this MAC.
///
/// # Errors
///
/// See [`port_in`].
pub fn port_for(mac: &[u8; 6]) -> Result<PathBuf> {
    port_in(Path::new(BY_ID), mac)
}

/// The port of the board with this MAC among the entries of `dir`: there must be exactly one
/// entry that names the MAC, it must be the USB-Serial-JTAG name, and it must lead to a character
/// device. A board is never chosen any other way.
///
/// # Errors
///
/// No such port (the board is not plugged in, or its firmware does not use the USB-Serial-JTAG
/// port), more than one, or not a serial device.
pub fn port_in(dir: &Path, mac: &[u8; 6]) -> Result<PathBuf> {
    let colon = mac_colon(mac);
    let want = format!("{PORT_PREFIX}{colon}{PORT_SUFFIX}");
    let hex = mac_hex(mac);
    let mut found: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_uppercase();
            if name.contains(&colon) || name.contains(&hex) {
                found.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    match found.as_slice() {
        [] => Err(Error::from(format!(
            "no USB-Serial-JTAG port for {colon} in {}: is the board plugged in? If its firmware \
             uses the native USB port (a stock ZephCore XIAO companion does), hold BOOT while \
             plugging it in, or send `start dfu`, then run this again",
            dir.display()
        ))),
        [one] if *one == want => {
            let path = dir.join(one);
            let meta =
                fs::metadata(&path).map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
            if !meta.file_type().is_char_device() {
                return Err(Error::from(format!(
                    "{} is not a serial device; refusing",
                    path.display()
                )));
            }
            Ok(path)
        }
        more => Err(Error::from(format!(
            "expected exactly the port {want} for {colon}, found {}; refusing",
            more.iter()
                .map(|n| clean(n, 120))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

// ---------------------------------------------------------------------------------------------
// Windows

/// The window `addr..addr+len` of the layout's `full.bin` (the whole flash).
fn full_window(l: &Layout) -> Result<(u32, u32)> {
    window(l, "full.bin")
}

/// The window of a file of an ESP32-S3 layout.
pub(super) fn window(l: &Layout, name: &str) -> Result<(u32, u32)> {
    if l.chip != ESP32S3 {
        return Err(Error::from(format!("{} is not an ESP32-S3 board", l.board)));
    }
    l.file(name)
        .and_then(|f| f.size.map(|s| (f.addr, s)))
        .ok_or_else(|| Error::from(format!("{} has no {name} window", l.board)))
}

/// Refuses a read or write that is empty or reaches outside the flash.
///
/// # Errors
///
/// As said.
pub fn check_in_flash(l: &Layout, addr: u32, len: u32) -> Result<()> {
    let (base, size) = full_window(l)?;
    let end = addr.checked_add(len);
    match end {
        Some(end) if len > 0 && addr >= base && end <= base + size => Ok(()),
        _ => Err(Error::from(format!(
            "{addr:#x} (+{len:#x}) is outside the flash of {}; refusing",
            l.board
        ))),
    }
}

/// Refuses an erase that is not 4 KiB aligned or not inside the bond store or `/lfs`: the
/// firmware's own data windows are the only part of the flash a partial erase may touch.
///
/// # Errors
///
/// As said.
pub fn check_erase_window(l: &Layout, addr: u32, len: u32) -> Result<()> {
    const SECTOR: u32 = 0x1000;
    let refuse = |why: &str| {
        Err(Error::from(format!(
            "erase of {addr:#x} (+{len:#x}) refused: {why}"
        )))
    };
    if len == 0 || !addr.is_multiple_of(SECTOR) || !len.is_multiple_of(SECTOR) {
        return refuse("not whole 4 KiB sectors");
    }
    let Some(end) = addr.checked_add(len) else {
        return refuse("past the end of the address space");
    };
    for name in ["bond.bin", "lfs.bin"] {
        let (a, s) = window(l, name)?;
        if addr >= a && end <= a + s {
            return Ok(());
        }
    }
    refuse("only the bond store and /lfs may be erased")
}

/// Refuses a restore erase that is not whole 4 KiB sectors, is longer than
/// [`chunks::MAX_ERASE`](super::chunks::MAX_ERASE), is not inside the flash, or reaches the
/// partition table. For
/// [`EspTool::erase_blank`] only: a full restore or a foreign write, which erase runs their image
/// holds as `0xFF`.
///
/// # Errors
///
/// As said.
pub fn check_blank_window(l: &Layout, addr: u32, len: u32) -> Result<()> {
    const SECTOR: u32 = 0x1000;
    let refuse = |why: &str| {
        Err(Error::from(format!(
            "erase of {addr:#x} (+{len:#x}) refused: {why}"
        )))
    };
    if !addr.is_multiple_of(SECTOR) || !len.is_multiple_of(SECTOR) {
        return refuse("not whole 4 KiB sectors");
    }
    if len as usize > super::chunks::MAX_ERASE {
        return refuse("longer than one erase step");
    }
    // The bootloader is padded with 0xFF up to the table in a merged image, so only the table's
    // own sector is held back.
    if addr < OTADATA_AREA.0 && u64::from(addr) + u64::from(len) > u64::from(super::TABLE_ADDR) {
        return refuse("it reaches the partition table");
    }
    check_in_flash(l, addr, len)
}

/// The part of the flash in which an `otadata` partition may be erased: from the end of the
/// partition table (0x8000 + 0x1000) to the first application slot (0x10000, the first 64 KiB page
/// after the bootloader area). The data partitions before the slots (`nvs`, `otadata`,
/// `phy_init`) live here; the bootloader, the table and the apps do not.
pub const OTADATA_AREA: (u32, u32) = (0x9000, 0x10000);

/// Refuses an `otadata` erase that is not 4 KiB aligned, is empty, or is not inside
/// [`OTADATA_AREA`]. The caller passes the window of the `otadata` row of the partition table it
/// flashed (whose bond and `/lfs` rows `check_csv` holds to the layout), so the window is never a
/// constant of this tool, only bounded by one.
///
/// # Errors
///
/// As said, or `l` is not an ESP32-S3 layout.
pub fn check_otadata_window(l: &Layout, addr: u32, len: u32) -> Result<()> {
    const SECTOR: u32 = 0x1000;
    full_window(l)?;
    let refuse = |why: &str| {
        Err(Error::from(format!(
            "otadata erase of {addr:#x} (+{len:#x}) refused: {why}"
        )))
    };
    if len == 0 || !addr.is_multiple_of(SECTOR) || !len.is_multiple_of(SECTOR) {
        return refuse("not whole 4 KiB sectors");
    }
    let Some(end) = addr.checked_add(len) else {
        return refuse("past the end of the address space");
    };
    let (lo, hi) = OTADATA_AREA;
    if addr < lo || end > hi {
        return refuse("not between the partition table and the first application slot");
    }
    Ok(())
}

/// The `--flash-size` value of `espflash` for the layout's flash.
///
/// # Errors
///
/// The flash size is not a whole number of megabytes `espflash` knows.
pub fn flash_size_arg(l: &Layout) -> Result<&'static str> {
    let (_, size) = full_window(l)?;
    match size {
        0x40_0000 => Ok("4mb"),
        0x80_0000 => Ok("8mb"),
        0x100_0000 => Ok("16mb"),
        0x200_0000 => Ok("32mb"),
        other => Err(Error::from(format!(
            "no espflash flash size for {other:#x}"
        ))),
    }
}

// ---------------------------------------------------------------------------------------------
// board-info

/// Cuts `s` to `max` characters of printable ASCII, for error messages about untrusted text.
fn clean(s: &str, max: usize) -> String {
    s.chars()
        .take(max)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// The `board.txt` name of a chip `espflash` names, for the chips it knows.
fn chip_name(token: &str) -> Option<&'static str> {
    Some(match token {
        "esp32" => "ESP32",
        "esp32c2" => "ESP32-C2",
        "esp32c3" => "ESP32-C3",
        "esp32c5" => "ESP32-C5",
        "esp32c6" => "ESP32-C6",
        "esp32c61" => "ESP32-C61",
        "esp32h2" => "ESP32-H2",
        "esp32h4" => "ESP32-H4",
        "esp32p4" => "ESP32-P4",
        "esp32s2" => "ESP32-S2",
        "esp32s3" => ESP32S3,
        "esp32s31" => "ESP32-S31",
        _ => return None,
    })
}

/// Parses a flash size as `board-info` prints it: `8MB`, `16MB`, `256KB`.
fn flash_size(v: &str) -> Option<u32> {
    let (n, unit) = match v.strip_suffix("MB") {
        Some(n) => (n, 1024 * 1024),
        None => (v.strip_suffix("KB")?, 1024),
    };
    if n.is_empty() || n.len() > 5 || !n.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    n.parse::<u32>().ok()?.checked_mul(unit)
}

/// Parses the output of `espflash board-info`. The output comes from the board and a tool, so it
/// is not trusted: it is bounded in size, each wanted key must appear exactly once, and each value
/// must be short printable ASCII of the expected form. Other lines are ignored.
///
/// # Errors
///
/// The output is too long, a key is missing or repeated, or a value is malformed.
pub fn parse_board_info(raw: &[u8]) -> Result<ChipInfo> {
    if raw.len() > MAX_INFO {
        return Err(Error::from(format!(
            "espflash board-info printed more than {MAX_INFO} bytes; refusing"
        )));
    }
    let text = String::from_utf8_lossy(raw);
    let keys = ["Chip type", "Flash size", "MAC address"];
    let mut values: [Option<&str>; 3] = [None; 3];
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let Some(i) = keys.iter().position(|key| k.trim() == *key) else {
            continue;
        };
        if values[i].replace(v.trim()).is_some() {
            return Err(Error::from(format!(
                "espflash board-info: `{}` appears twice; refusing",
                keys[i]
            )));
        }
    }
    let mut got = [""; 3];
    for (i, v) in values.iter().enumerate() {
        let v = v.ok_or_else(|| {
            Error::from(format!(
                "espflash board-info: no `{}` line; is this an ESP32 board?",
                keys[i]
            ))
        })?;
        if v.len() > MAX_VALUE || !v.bytes().all(|c| c.is_ascii_graphic() || c == b' ') {
            return Err(Error::from(format!(
                "espflash board-info: the `{}` value is too long or not printable; refusing",
                keys[i]
            )));
        }
        got[i] = v;
    }
    let token = got[0].split_whitespace().next().unwrap_or("");
    let chip =
        chip_name(&token.to_ascii_lowercase()).map_or_else(|| clean(token, 32), str::to_owned);
    let flash_size = flash_size(got[1]).ok_or_else(|| {
        Error::from(format!(
            "espflash board-info: flash size `{}` is not understood",
            got[1]
        ))
    })?;
    if got[2].len() != 17 {
        return Err(Error::from(format!(
            "espflash board-info: `{}` is not a MAC address",
            got[2]
        )));
    }
    let mac = mac_arg(got[2])?;
    Ok(ChipInfo {
        chip,
        mac,
        flash_size,
    })
}

/// The config files `espflash` and `esptool` look for in the working directory (and, for
/// `espflash`, in its parent): a bootloader or port named there is run on the board.
const CONFIG_FILES: [&str; 3] = ["espflash.toml", "espflash_ports.toml", "esptool.cfg"];

/// Checks that every directory from `cwd` up is owned by `uid` or root and not writable by
/// everyone, and holds none of the [`CONFIG_FILES`] that `uid` does not own. `espflash 4.7` reads
/// `espflash.toml` and `espflash_ports.toml` from its working directory, then from that
/// directory's parent, then from `~/.config/espflash`; `esptool` reads `esptool.cfg` from its
/// working directory. The whole chain is checked, so a change in either tool's search does not
/// open a way in.
///
/// # Errors
///
/// A directory of the chain is not safe, or a config file of someone else is in it.
pub fn check_cwd_chain(cwd: &Path, uid: u32) -> Result<()> {
    check_chain_as(cwd, uid, uid)
}

/// [`check_cwd_chain`] with the owner of the config files given apart from the owner of the
/// directories.
fn check_chain_as(cwd: &Path, uid: u32, file_uid: u32) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for d in cwd.ancestors() {
        let m =
            fs::symlink_metadata(d).map_err(|e| Error::from(format!("{}: {e}", d.display())))?;
        if (m.uid() != uid && m.uid() != 0) || m.mode() & 0o002 != 0 {
            return Err(Error::from(format!(
                "{} is not safe to run espflash below (not owned by you or root, or writable by \
                 everyone); refusing",
                d.display()
            )));
        }
        for name in CONFIG_FILES {
            match fs::symlink_metadata(d.join(name)) {
                Ok(f) if f.uid() != file_uid => {
                    return Err(Error::from(format!(
                        "{} exists and is not yours; espflash would read it. Remove it, or run \
                         from another account; refusing",
                        d.join(name).display()
                    )));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// A new empty private working directory for `espflash` and `esptool`, in a place whose parents
/// are yours: `$XDG_RUNTIME_DIR`, else `target/` of this repository. Not the temporary
/// directory, which anyone can write to and whose files `espflash` would find in the parent.
///
/// # Errors
///
/// No safe place, or the directory cannot be made.
pub fn tool_cwd() -> Result<PrivateDir> {
    use std::os::unix::fs::DirBuilderExt;
    let uid = current_uid().ok_or("cannot tell which user this is")?;
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Some(x) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && x.is_absolute()
    {
        bases.push(x);
    }
    bases.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../target"));
    let mut last = Error::from("no place for the espflash working directory");
    for base in bases {
        let dir = base.join("xtask-espflash");
        let made = fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .and_then(|()| fs::canonicalize(&dir));
        let Ok(dir) = made else { continue };
        match check_cwd_chain(&dir, uid).and_then(|()| PrivateDir::create_in(&dir, "cwd.")) {
            Ok(cwd) => {
                check_cwd_chain(cwd.path(), uid)?;
                return Ok(cwd);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// The `esptool` to run: the first on `PATH`, else `~/.local/bin/esptool` (where `pipx` puts it),
/// else the bare name, which then fails with a clear message.
fn find_esptool() -> OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .collect();
    if let Some(h) = std::env::var_os("HOME") {
        dirs.push(Path::new(&h).join(".local/bin"));
    }
    dirs.into_iter()
        .map(|d| d.join("esptool"))
        .find(|p| p.is_file())
        .map_or_else(|| "esptool".into(), PathBuf::into_os_string)
}

/// The `(major, minor, patch)` of `espflash --version` output (`espflash 4.7.0`) or `esptool
/// version` output (`esptool v5.6.0`, then the bare version).
fn parse_version(out: &str) -> Option<(u32, u32, u32)> {
    let first = out.trim().lines().next()?;
    let v = first
        .strip_prefix("espflash ")
        .or_else(|| first.strip_prefix("esptool v"))?;
    let mut parts = v.split(['.', '-', '+']);
    let mut next = || parts.next()?.parse::<u32>().ok();
    Some((next()?, next()?, next()?))
}

// ---------------------------------------------------------------------------------------------
// The real tool

/// `espflash` on the board at one by-id port.
#[derive(Debug)]
pub struct Espflash {
    program: OsString,
    /// `esptool`, which clears `FORCE_DOWNLOAD_BOOT` before a reset.
    esptool: OsString,
    port: PathBuf,
    layout: &'static Layout,
    /// An empty private directory the tool runs in, so it finds no config file or project of the
    /// caller's working directory (it reads `espflash.toml` and `Cargo.toml` there).
    cwd: PrivateDir,
}

impl Espflash {
    /// The board at `port` (from [`port_for`]), whose flash is `layout`.
    ///
    /// # Errors
    ///
    /// The private working directory cannot be made.
    pub fn new(port: PathBuf, layout: &'static Layout) -> Result<Espflash> {
        Espflash::with_program("espflash", port, layout)
    }

    /// [`Espflash::new`] with another program; for tests of the argument checks.
    pub fn with_program(
        program: impl Into<OsString>,
        port: PathBuf,
        layout: &'static Layout,
    ) -> Result<Espflash> {
        Espflash::with_programs(program, find_esptool(), port, layout)
    }

    /// [`Espflash::with_program`] with `esptool` given too.
    pub fn with_programs(
        program: impl Into<OsString>,
        esptool: impl Into<OsString>,
        port: PathBuf,
        layout: &'static Layout,
    ) -> Result<Espflash> {
        Ok(Espflash {
            program: program.into(),
            esptool: esptool.into(),
            port,
            layout,
            cwd: tool_cwd()?,
        })
    }

    /// Checks that `espflash` is installed and new enough.
    ///
    /// # Errors
    ///
    /// It is missing, or older than version 4.
    pub fn check_version(&self) -> Result<()> {
        let mut c = Command::new(&self.program);
        c.arg("--version")
            .stdin(Stdio::null())
            .current_dir(self.cwd.path());
        self.scrub(&mut c);
        let out = capture_max(&mut c, limit::INFO, MAX_INFO)
            .map_err(|e| Error::from(format!("{e}; install it with `cargo install espflash`")))?;
        let text = String::from_utf8_lossy(&out);
        match parse_version(&text) {
            Some((major, ..)) if major >= MIN_ESPFLASH_MAJOR => Ok(()),
            _ => Err(Error::from(format!(
                "espflash {MIN_ESPFLASH_MAJOR}.0 or newer is needed, found `{}`",
                clean(text.trim(), 40)
            ))),
        }?;
        let mut c = Command::new(&self.esptool);
        c.arg("version")
            .stdin(Stdio::null())
            .current_dir(self.cwd.path());
        self.scrub(&mut c);
        let out = capture_max(&mut c, limit::INFO, MAX_INFO).map_err(|e| {
            Error::from(format!(
                "{e}; esptool is needed to leave the ROM loader (install it with `pipx install \
                 esptool`)"
            ))
        })?;
        let text = String::from_utf8_lossy(&out);
        match parse_version(&text) {
            Some((major, ..)) if major >= MIN_ESPTOOL_MAJOR => Ok(()),
            _ => Err(Error::from(format!(
                "esptool {MIN_ESPTOOL_MAJOR}.0 or newer is needed, found `{}`",
                clean(text.trim(), 40)
            ))),
        }
    }

    /// The arguments of `esptool` that clear bit 0 of [`RTC_OPTION1`]: a write of 0 under the
    /// mask 1, through the ROM loader the chip is in (no reset before or after).
    pub fn esptool_args(&self) -> Vec<OsString> {
        let mut a: Vec<OsString> = ["--chip", "esp32s3", "--port"]
            .iter()
            .map(OsString::from)
            .collect();
        a.push(self.port.clone().into_os_string());
        // No stub: the chip is in `espflash`'s flasher stub, which `esptool` would try to replace.
        a.extend(
            [
                "--no-stub",
                "--before",
                "no-reset",
                "--after",
                "no-reset",
                "write-mem",
            ]
            .map(OsString::from),
        );
        a.extend([hex(RTC_OPTION1), "0".into(), "1".into()]);
        a
    }

    /// Clears `FORCE_DOWNLOAD_BOOT` while the chip is in the ROM loader.
    ///
    /// # Errors
    ///
    /// `esptool` is missing or fails.
    pub fn clear_force_download(&self) -> Result<()> {
        let mut c = Command::new(&self.esptool);
        c.args(self.esptool_args())
            .current_dir(self.cwd.path())
            .stdin(Stdio::null());
        self.scrub(&mut c);
        run_bounded(&mut c, limit::INFO)
            .map_err(|e| Error::from(format!("clearing FORCE_DOWNLOAD_BOOT: {e}")))
    }

    /// The arguments of `sub` on this board. Every command connects through the reset into the
    /// ROM loader and, except a reset or a flash, leaves the chip there, so the firmware does not
    /// run (and cannot change the flash) between two steps of one job.
    pub fn args(&self, sub: &str, extra: &[OsString]) -> Vec<OsString> {
        let after = if sub == "reset" {
            "hard-reset"
        } else {
            "no-reset"
        };
        let mut a: Vec<OsString> = [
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
        ]
        .iter()
        .map(OsString::from)
        .collect();
        a.push(self.port.clone().into_os_string());
        a.extend(extra.iter().cloned());
        a
    }

    /// A command for `sub`, with the port taken from the arguments only.
    fn command(&self, sub: &str, extra: &[OsString]) -> Result<Command> {
        // The chip re-enumerates on USB when it resets: give the port a moment to come back.
        let end = Instant::now() + Duration::from_secs(limit::PORT);
        while !self.port.exists() {
            if Instant::now() >= end {
                return Err(Error::from(format!(
                    "{} is gone; is the board still plugged in?",
                    self.port.display()
                )));
            }
            sleep(Duration::from_millis(100));
        }
        let mut c = Command::new(&self.program);
        c.args(self.args(sub, extra))
            .current_dir(self.cwd.path())
            .stdin(Stdio::null());
        self.scrub(&mut c);
        Ok(c)
    }

    /// Removes every `ESPFLASH_*` variable: the port, chip and flash options come from the
    /// arguments only.
    fn scrub(&self, c: &mut Command) {
        for (k, _) in std::env::vars_os() {
            let k_s = k.to_string_lossy();
            if k_s.starts_with("ESPFLASH_") || k_s.starts_with("ESPTOOL_") {
                c.env_remove(k);
            }
        }
    }

    fn run(&self, sub: &str, extra: &[OsString], secs: u64) -> Result<()> {
        run_bounded(&mut self.command(sub, extra)?, secs)
            .map_err(|e| Error::from(format!("espflash {sub}: {e}")))
    }
}

/// A path as the tools take it: absolute, because they run in a private working directory of
/// their own, where a relative path would name another file (or none). Not resolved further.
fn absolute(p: &Path) -> OsString {
    std::path::absolute(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .into_os_string()
}

/// A number as `espflash` takes it.
fn hex(n: u32) -> OsString {
    format!("{n:#x}").into()
}

impl EspTool for Espflash {
    fn board_info(&self) -> Result<ChipInfo> {
        let out = capture_max(&mut self.command("board-info", &[])?, limit::INFO, MAX_INFO)
            .map_err(|e| Error::from(format!("espflash board-info: {e}")))?;
        parse_board_info(&out)
    }

    fn read_flash(&self, addr: u32, len: u32, out: &Path) -> Result<()> {
        check_in_flash(self.layout, addr, len)?;
        if out.exists() {
            return Err(Error::from(format!("{} exists; refusing", out.display())));
        }
        self.run(
            "read-flash",
            &[hex(addr), hex(len), absolute(out)],
            limit::READ,
        )
    }

    fn write_bin(&self, addr: u32, file: &Path) -> Result<()> {
        let len = fs::metadata(file)
            .map_err(|e| Error::from(format!("{}: {e}", file.display())))?
            .len();
        let len = u32::try_from(len).map_err(|_| Error::from("file too large"))?;
        check_in_flash(self.layout, addr, len)?;
        self.run("write-bin", &[hex(addr), absolute(file)], limit::WRITE)
    }

    fn erase_flash(&self) -> Result<()> {
        self.run("erase-flash", &[], limit::ERASE)
    }

    fn erase_region(&self, addr: u32, len: u32) -> Result<()> {
        check_erase_window(self.layout, addr, len)?;
        self.run("erase-region", &[hex(addr), hex(len)], limit::ERASE)
    }

    fn erase_otadata(&self, addr: u32, len: u32) -> Result<()> {
        check_otadata_window(self.layout, addr, len)?;
        self.run("erase-region", &[hex(addr), hex(len)], limit::ERASE)
    }

    fn erase_blank(&self, addr: u32, len: u32) -> Result<()> {
        check_blank_window(self.layout, addr, len)?;
        self.run("erase-region", &[hex(addr), hex(len)], limit::ERASE)
    }

    fn flash_elf(&self, elf: &Path, table: &Path, flash_size: &str) -> Result<()> {
        let want = flash_size_arg(self.layout)?;
        // The flash does not reset the chip (the caller blanks otadata first, then resets): clear
        // the bit while the chip is in the ROM loader, as the reset needs it clear.
        if flash_size != want {
            return Err(Error::from(format!(
                "flash size {flash_size} is not {}'s {want}",
                self.layout.board
            )));
        }
        self.clear_force_download()?;
        self.run(
            "flash",
            &[
                "--flash-size".into(),
                want.into(),
                "--partition-table".into(),
                absolute(table),
                absolute(elf),
            ],
            limit::WRITE,
        )
    }

    fn hard_reset(&self) -> Result<()> {
        // A failure to clear the bit does not stop the reset (the chip would stay in the ROM
        // loader), but is reported: the board then needs a power cycle.
        let cleared = self.clear_force_download();
        let reset = self.run("reset", &[], limit::INFO);
        match (cleared, reset) {
            (Ok(()), r) => r,
            (Err(e), Ok(())) => Err(Error::from(format!(
                "{e}: the board may start in the ROM loader again; unplug it and plug it in"
            ))),
            (Err(e), Err(e2)) => Err(Error::from(format!("{e}; {e2}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::layout::{RAK3112, XIAO_S3, layout};
    use crate::table::Board;

    const MAC: [u8; 6] = [0x02, 0x00, 0x00, 0xAB, 0xCD, 0xEF];

    /// The shape of real `board-info` output; the MAC is a placeholder.
    const INFO: &str = "Chip type:         esp32s3 (revision v0.2)\n\
        Crystal frequency: 40 MHz\n\
        Flash size:        8MB\n\
        Features:          WiFi, BLE, Embedded Flash\n\
        MAC address:       02:00:00:ab:cd:ef\n\
        \n\
        Security Information:\n\
        =====================\n\
        Flags: 0x00000000 (0)\n\
        Secure Boot: Disabled\n";

    #[test]
    fn macs() {
        for s in [
            "02:00:00:AB:CD:EF",
            "02:00:00:ab:cd:ef",
            "020000ABCDEF",
            "020000abcdef",
        ] {
            assert_eq!(mac_arg(s).unwrap(), MAC, "{s}");
        }
        for bad in [
            "",
            "02:00:00:AB:CD",
            "02:00:00:AB:CD:EF:01",
            "02-00-00-AB-CD-EF",
            "020:00:0AB:CD:EF:0",
            "02:00:00:AB:CD:EG",
            "020000ABCDE",
            "020000ABCDEF0",
            "+2:00:00:AB:CD:EF",
            "../../../etc/pass",
        ] {
            let e = mac_arg(bad).unwrap_err().to_string();
            assert!(e.contains("not a MAC address"), "{bad}: {e}");
        }
        assert_eq!(mac_hex(&MAC), "020000ABCDEF");
        assert_eq!(mac_colon(&MAC), "02:00:00:AB:CD:EF");
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-espport-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_port_is_found_by_its_mac_only() {
        let d = tmpdir("one");
        let e = port_in(&d, &MAC).unwrap_err().to_string();
        assert!(e.contains("hold BOOT"), "{e}");
        let e = port_in(&d.join("missing"), &MAC).unwrap_err().to_string();
        assert!(e.contains("no USB-Serial-JTAG port"), "{e}");
        let name = format!("{PORT_PREFIX}02:00:00:AB:CD:EF{PORT_SUFFIX}");
        std::os::unix::fs::symlink("/dev/null", d.join(&name)).unwrap();
        // Another board's port is not a candidate.
        std::os::unix::fs::symlink(
            "/dev/null",
            d.join(format!("{PORT_PREFIX}02:00:00:AB:CD:E0{PORT_SUFFIX}")),
        )
        .unwrap();
        assert_eq!(port_in(&d, &MAC).unwrap(), d.join(&name));
        // A second entry naming the MAC is ambiguous.
        std::os::unix::fs::symlink("/dev/null", d.join("usb-Other_020000ABCDEF-if00")).unwrap();
        let e = port_in(&d, &MAC).unwrap_err().to_string();
        assert!(e.contains("expected exactly the port"), "{e}");
        fs::remove_dir_all(&d).unwrap();

        // Only a character device is a port.
        let d = tmpdir("file");
        fs::write(d.join(&name), b"").unwrap();
        let e = port_in(&d, &MAC).unwrap_err().to_string();
        assert!(e.contains("not a serial device"), "{e}");
        fs::remove_dir_all(&d).unwrap();

        // A wrong interface name for the MAC is not taken.
        let d = tmpdir("if01");
        std::os::unix::fs::symlink(
            "/dev/null",
            d.join(format!("{PORT_PREFIX}02:00:00:AB:CD:EF-if01")),
        )
        .unwrap();
        assert!(port_in(&d, &MAC).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn board_info_of_a_real_board() {
        let i = parse_board_info(INFO.as_bytes()).unwrap();
        assert_eq!(
            i,
            ChipInfo {
                chip: "ESP32-S3".into(),
                mac: MAC,
                flash_size: 0x80_0000
            }
        );
        let other = INFO.replace("esp32s3 (revision v0.2)", "esp32c3 (revision v0.4)");
        assert_eq!(parse_board_info(other.as_bytes()).unwrap().chip, "ESP32-C3");
        let big = INFO.replace("8MB", "16MB");
        assert_eq!(
            parse_board_info(big.as_bytes()).unwrap().flash_size,
            0x100_0000
        );
        let small = INFO.replace("8MB", "256KB");
        assert_eq!(
            parse_board_info(small.as_bytes()).unwrap().flash_size,
            0x4_0000
        );
    }

    #[test]
    fn board_info_garbage_is_refused() {
        let e = |t: &[u8]| parse_board_info(t).unwrap_err().to_string();
        assert!(e(b"").contains("no `Chip type` line"));
        assert!(e(&[0xFF, 0xFE, 0x00, 0x13, 0x37]).contains("no `Chip type` line"));
        assert!(e(b"Chip type: esp32s3\nFlash size: 8MB\n").contains("no `MAC address`"));
        let twice = format!("{INFO}MAC address: 02:00:00:00:00:01\n");
        assert!(e(twice.as_bytes()).contains("appears twice"));
        for (from, to, want) in [
            ("8MB", "8 MB", "not understood"),
            ("8MB", "MB", "not understood"),
            ("8MB", "99999999MB", "not understood"),
            ("8MB", "4294967295KB", "not understood"),
            ("8MB", "8GB", "not understood"),
            ("02:00:00:ab:cd:ef", "020000abcdef", "not a MAC address"),
            (
                "02:00:00:ab:cd:ef",
                "02:00:00:ab:cd:eg",
                "not a MAC address",
            ),
            ("02:00:00:ab:cd:ef", "", "not a MAC address"),
        ] {
            let t = INFO.replace(from, to);
            let got = e(t.as_bytes());
            assert!(got.contains(want), "{to}: {got}");
        }
        // An unknown chip is reported by a cleaned name, never accepted as an ESP32-S3.
        let t = INFO.replace("esp32s3 (revision v0.2)", "Esp32-S3-Clone");
        assert_ne!(parse_board_info(t.as_bytes()).unwrap().chip, "ESP32-S3");
    }

    #[test]
    fn board_info_control_characters_and_overlong_output_are_refused() {
        let e = |t: &str| parse_board_info(t.as_bytes()).unwrap_err().to_string();
        let esc = INFO.replace("esp32s3 (revision v0.2)", "esp32s3\u{1b}[2J");
        assert!(e(&esc).contains("not printable"), "{}", e(&esc));
        let tab = INFO.replace("8MB", "8MB\t");
        // A trailing tab is trimmed; one inside a value is refused.
        assert!(parse_board_info(tab.as_bytes()).is_ok());
        let tab = INFO.replace("8MB", "8\tMB");
        assert!(e(&tab).contains("not printable"));
        let nul = INFO.replace("02:00:00:ab:cd:ef", "02:00:00:ab:cd:ef\0");
        assert!(e(&nul).contains("not printable"));
        let long = INFO.replace("(revision v0.2)", &"x".repeat(200));
        assert!(e(&long).contains("too long"));
        let flood = format!("{}{INFO}", "noise line\n".repeat(2000));
        assert!(e(&flood).contains("more than"));
        // Lines that are not ours may hold anything.
        let noisy = format!("\u{1b}[32m[INFO ] Serial port: \u{7}x\n{INFO}");
        assert!(parse_board_info(noisy.as_bytes()).is_ok());
    }

    #[test]
    fn the_force_download_register_is_the_rtc_option1_of_the_s3() {
        assert_eq!(RTC_OPTION1, 0x6000_812C);
    }

    #[test]
    fn esptool_versions() {
        assert_eq!(parse_version("esptool v5.6.0\n5.6.0\n"), Some((5, 6, 0)));
        assert_eq!(parse_version("esptool v4.8.1"), Some((4, 8, 1)));
        assert_eq!(parse_version("esptool 5.6.0"), None);
    }

    #[test]
    fn a_missing_esptool_stops_a_flash_before_it_starts_and_is_named() {
        let port = std::env::temp_dir();
        let t = Espflash::with_programs(
            "/nonexistent/espflash",
            "/nonexistent/esptool",
            port,
            &XIAO_S3,
        )
        .unwrap();
        let e = t.clear_force_download().unwrap_err().to_string();
        assert!(e.contains("FORCE_DOWNLOAD_BOOT"), "{e}");
        // The flash does not run when the bit cannot be cleared.
        let e = t
            .flash_elf(Path::new("a.elf"), Path::new("t.csv"), "8mb")
            .unwrap_err()
            .to_string();
        assert!(e.contains("FORCE_DOWNLOAD_BOOT"), "{e}");
        // A reset still tries, and says the board may need a power cycle.
        let e = t.hard_reset().unwrap_err().to_string();
        assert!(e.contains("FORCE_DOWNLOAD_BOOT"), "{e}");
    }

    #[test]
    fn the_tool_directory_has_only_safe_parents() {
        use std::os::unix::fs::PermissionsExt;
        let me = current_uid().unwrap();
        let cwd = tool_cwd().unwrap();
        assert!(
            !cwd.path().starts_with(std::env::temp_dir())
                || std::env::var_os("XDG_RUNTIME_DIR").is_some()
        );
        check_cwd_chain(cwd.path(), me).unwrap();
        // Someone else's config file in the directory or above it is refused.
        let e = check_cwd_chain(cwd.path(), me + 1).unwrap_err().to_string();
        assert!(e.contains("not safe"), "{e}");
        let root = std::env::temp_dir().join(format!("xtask-chain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sub = root.join("a/b");
        fs::create_dir_all(&sub).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        // /tmp itself is world-writable, so the chain from here fails at /tmp; check the part
        // below it by a root that is its own top: the check names the first bad directory.
        let e = check_cwd_chain(&sub, me).unwrap_err().to_string();
        assert!(e.contains(std::env::temp_dir().to_str().unwrap()), "{e}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_config_file_that_is_not_ours_is_refused() {
        let dir = tool_cwd().unwrap();
        let me = current_uid().unwrap();
        for (name, at) in [
            ("espflash.toml", dir.path().to_path_buf()),
            ("espflash_ports.toml", dir.path().to_path_buf()),
            ("esptool.cfg", dir.path().to_path_buf()),
            ("espflash.toml", dir.path().parent().unwrap().to_path_buf()),
        ] {
            let f = at.join(name);
            check_chain_as(dir.path(), me, me).unwrap();
            fs::write(&f, b"").unwrap();
            // Our own file is accepted; the same file counts as someone else's for another uid.
            let own = check_chain_as(dir.path(), me, me);
            let theirs = check_chain_as(dir.path(), me, me + 7);
            let _ = fs::remove_file(&f);
            own.unwrap();
            let e = theirs.unwrap_err().to_string();
            assert!(e.contains("is not yours") && e.contains(name), "{e}");
        }
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("espflash 4.7.0\n"), Some((4, 7, 0)));
        assert_eq!(parse_version("espflash 4.0.0-rc.1"), Some((4, 0, 0)));
        assert_eq!(parse_version("espflash 3.3.0"), Some((3, 3, 0)));
        assert_eq!(parse_version("cargo-espflash 4.7.0"), None);
        assert_eq!(parse_version("espflash x"), None);
    }

    #[test]
    fn reads_and_writes_stay_in_the_flash() {
        assert!(check_in_flash(&XIAO_S3, 0, 0x80_0000).is_ok());
        assert!(check_in_flash(&XIAO_S3, 0x8000, 0x1000).is_ok());
        assert!(check_in_flash(&XIAO_S3, 0, 0x80_0001).is_err());
        assert!(check_in_flash(&XIAO_S3, 0x7F_F000, 0x2000).is_err());
        assert!(check_in_flash(&XIAO_S3, 0, 0).is_err());
        assert!(check_in_flash(&XIAO_S3, u32::MAX, 2).is_err());
        assert!(check_in_flash(&RAK3112, 0, 0x100_0000).is_ok());
        // Not an ESP32-S3 layout at all.
        assert!(check_in_flash(layout(Board::Xiao54), 0, 4).is_err());
    }

    #[test]
    fn erase_region_is_only_for_the_bond_store_and_lfs() {
        for l in [&XIAO_S3, &RAK3112] {
            let (bond, bl) = window(l, "bond.bin").unwrap();
            let (lfs, ll) = window(l, "lfs.bin").unwrap();
            assert!(check_erase_window(l, bond, bl).is_ok());
            assert!(check_erase_window(l, lfs, ll).is_ok());
            assert!(check_erase_window(l, lfs + 0x1000, 0x1000).is_ok());
            for (a, n) in [
                (0, 0x1000),             // the bootloader
                (0x8000, 0x1000),        // the partition table
                (0x10000, 0x1000),       // the app
                (bond - 0x1000, 0x2000), // reaches below the bond store
                (lfs, ll + 0x1000),      // reaches past /lfs
                (bond, bl + ll),         // spans both windows in one go
                (lfs + 1, 0x1000),       // misaligned start
                (lfs, 0x800),            // misaligned length
                (lfs, 0),                // empty
                (0xFFFF_F000, 0x2000),   // wraps around
            ] {
                let e = check_erase_window(l, a, n).unwrap_err().to_string();
                assert!(e.contains("refused"), "{a:#x}+{n:#x}: {e}");
            }
        }
        assert!(check_erase_window(layout(Board::Xiao54), 0x14_E000, 0x1000).is_err());
    }

    #[test]
    fn otadata_erase_is_bounded_to_the_data_area_below_the_slots() {
        for l in [&XIAO_S3, &RAK3112] {
            assert!(check_otadata_window(l, 0xD000, 0x2000).is_ok());
            assert!(check_otadata_window(l, 0xD000, 0x1000).is_ok());
            for (a, n) in [
                (0, 0x1000),           // the bootloader
                (0x8000, 0x1000),      // the partition table
                (0x8000, 0x2000),      // the table and the data after it
                (0x10000, 0x1000),     // ota_0
                (0xF000, 0x2000),      // reaches into ota_0
                (0xD000, 0),           // empty
                (0xD001, 0x1000),      // misaligned start
                (0xD000, 0x800),       // misaligned length
                (0xFFFF_F000, 0x2000), // wraps around
                (0x39_C000, 0x4000),   // the bond store
                (0x3A_0000, 0x1000),   // /lfs
            ] {
                let e = check_otadata_window(l, a, n).unwrap_err().to_string();
                assert!(e.contains("refused"), "{a:#x}+{n:#x}: {e}");
            }
        }
        assert!(check_otadata_window(layout(Board::Xiao54), 0xD000, 0x2000).is_err());
        // The bond and /lfs erase does not accept the otadata window.
        assert!(check_erase_window(&XIAO_S3, 0xD000, 0x2000).is_err());
    }

    #[test]
    fn the_real_tool_refuses_bad_windows_before_running_anything() {
        // The program does not exist: a call that got past the checks would fail to spawn.
        let port = std::env::temp_dir();
        let t = Espflash::with_program("/nonexistent/espflash", port.clone(), &XIAO_S3).unwrap();
        let e = t.erase_region(0, 0x1000).unwrap_err().to_string();
        assert!(e.contains("refused"), "{e}");
        let e = t.erase_region(0x3A_0000, 0x1000).unwrap_err().to_string();
        assert!(!e.contains("refused"), "{e}");
        // The otadata erase has its own check; the bond and /lfs windows are not otadata.
        let e = t.erase_otadata(0x8000, 0x1000).unwrap_err().to_string();
        assert!(e.contains("refused"), "{e}");
        let e = t.erase_otadata(0x3A_0000, 0x1000).unwrap_err().to_string();
        assert!(e.contains("refused"), "{e}");
        let e = t.erase_otadata(0xD000, 0x2000).unwrap_err().to_string();
        assert!(!e.contains("refused"), "{e}");
        let e = t.erase_region(0xD000, 0x2000).unwrap_err().to_string();
        assert!(e.contains("refused"), "{e}");
        let e = t
            .read_flash(0x7F_F000, 0x2000, Path::new("/x"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("outside the flash"), "{e}");
        let e = t
            .flash_elf(Path::new("a.elf"), Path::new("p.csv"), "16mb")
            .unwrap_err()
            .to_string();
        assert!(e.contains("not xiao-esp32s3's 8mb"), "{e}");
        // An existing output file is never overwritten.
        let e = t.read_flash(0, 0x1000, &port).unwrap_err().to_string();
        assert!(e.contains("exists"), "{e}");
    }

    #[test]
    fn every_command_names_the_chip_and_the_port_and_never_erases_partitions() {
        let port = PathBuf::from(format!(
            "{BY_ID}/{PORT_PREFIX}02:00:00:AB:CD:EF{PORT_SUFFIX}"
        ));
        let t = Espflash::new(port.clone(), &XIAO_S3).unwrap();
        for sub in [
            "board-info",
            "read-flash",
            "write-bin",
            "erase-region",
            "erase-flash",
            "flash",
            "reset",
        ] {
            let a = t.args(sub, &[]);
            let s: Vec<String> = a.iter().map(|x| x.to_string_lossy().into_owned()).collect();
            assert_eq!(s[0], sub);
            let at = |k: &str| s.iter().position(|x| x == k).map(|i| s[i + 1].as_str());
            assert_eq!(at("--chip"), Some("esp32s3"), "{sub}");
            assert_eq!(at("--port"), Some(port.to_str().unwrap()), "{sub}");
            assert!(s.contains(&"--non-interactive".to_owned()), "{sub}");
            let after = if sub == "reset" {
                "hard-reset"
            } else {
                "no-reset"
            };
            assert_eq!(at("--after"), Some(after), "{sub}");
            assert!(!s.iter().any(|x| x.starts_with("--erase")), "{sub}");
        }
        assert_eq!(flash_size_arg(&XIAO_S3).unwrap(), "8mb");
        assert_eq!(flash_size_arg(&RAK3112).unwrap(), "16mb");
    }
}
