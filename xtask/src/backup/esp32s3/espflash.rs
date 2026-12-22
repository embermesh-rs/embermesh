//! The ESP32-S3 boards seen through `espflash`: the [`EspTool`] the backend works with, the real
//! one ([`Espflash`]), MAC addresses, the by-id port, and the parse of `espflash board-info`.
//!
//! Every `espflash` run names the chip and the board's by-id port, never asks anything, and is
//! killed if it overruns its time limit. Reads and writes stay inside the layout's `full.bin`
//! window, and the only partial erase allowed is of the bond store or `/lfs`.
//!
//! Two kinds of port ([`Link`]): the chip's own USB-Serial-JTAG, found by the MAC in its by-id
//! name ([`port_for`]), and a USB-UART bridge in front of UART0 (the Heltec V3's CP2102), whose
//! name carries no MAC, so the user names it (`--port`, checked by [`uart_port`]) and the MAC
//! is checked once the chip answers. Only the given port is ever opened: opening a bridge's port
//! resets the board behind it.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::super::layout::{ESP32S3, Layout};
use super::super::probe::{capture, capture_max};
use super::super::safety::PrivateDir;
use crate::flash::run_bounded;
use crate::platform;
use crate::table::Board;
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
    /// How long to wait for the port to come back after the chip was reset. Only the
    /// USB-Serial-JTAG port goes away on a reset; a bridge's port stays and is not waited for.
    pub const PORT: u64 = 10;
}

/// The by-id name of an ESP32-S3 USB-Serial-JTAG port is this, the MAC, then [`PORT_SUFFIX`].
pub const PORT_PREFIX: &str = "usb-Espressif_USB_JTAG_serial_debug_unit_";
/// See [`PORT_PREFIX`].
pub const PORT_SUFFIX: &str = "-if00";
/// The start of the by-id name of a Silicon Labs CP210x USB-UART bridge (the CP2102 of the
/// Heltec V3: `usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00-port0`).
pub const CP210X_PREFIX: &str = "usb-Silicon_Labs_CP210";
/// The longest by-id name [`uart_port`] accepts.
const MAX_PORT_NAME: usize = 160;
/// The speed of the reads and writes over a USB-UART bridge. `espflash` connects at 115200 baud
/// and then switches the flasher stub to this. Only the transfers use it: after `board-info` the
/// stub stays at 115200, where `esptool` (which always starts at 115200) can still talk to it.
pub const UART_BAUD: u32 = 921_600;
/// The `espflash` commands that run at [`UART_BAUD`] over a USB-UART bridge.
const FAST: [&str; 3] = ["read-flash", "write-bin", "flash"];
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
    /// The PSRAM in the chip's package, from its eFuse; `None` when it was not read (it is read
    /// only for the boards that are checked against it, `em_flashrules::expected_psram`) or
    /// could not be.
    pub psram: Option<em_flashrules::EmbeddedPsram>,
}

/// How the host reaches the chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// The ESP32-S3's own USB-Serial-JTAG port. A reset re-enumerates it, and the reset into the
    /// firmware does not clear `FORCE_DOWNLOAD_BOOT`, which is cleared first.
    UsbJtag,
    /// A USB-UART bridge on UART0 (the Heltec V3's CP2102). `espflash` resets the chip through
    /// DTR and RTS (the EN and GPIO0 lines). The port stays while the chip resets.
    UartBridge,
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
    /// Starts the firmware of a board that was refused, without writing anything to the chip.
    /// Only a USB-UART bridge can (its reset pulls EN); returns `false` and does nothing on the
    /// USB-Serial-JTAG port, whose reset first writes a register, so the board stays in its ROM
    /// loader there.
    ///
    /// # Errors
    ///
    /// The reset fails.
    fn reset_refused(&self) -> Result<bool>;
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
/// See [`choose_port`]; or the port is not a serial device.
pub fn port_for(mac: &[u8; 6]) -> Result<PathBuf> {
    let name = choose_port(&platform::all_serial_names(), mac, platform::SERIAL_DIR)?;
    platform::serial_device(&name)
}

/// The name of the port of the board with this MAC among `names`, the by-id names in `place`:
/// there must be exactly one that names the MAC, and it must be the USB-Serial-JTAG name. A board
/// is never chosen any other way.
///
/// # Errors
///
/// No such port (the board is not plugged in, or its firmware does not use the USB-Serial-JTAG
/// port), or more than one.
pub fn choose_port(names: &[String], mac: &[u8; 6], place: &str) -> Result<String> {
    let colon = mac_colon(mac);
    let want = format!("{PORT_PREFIX}{colon}{PORT_SUFFIX}");
    let hex = mac_hex(mac);
    let found: Vec<&String> = names
        .iter()
        .filter(|n| {
            let name = n.to_ascii_uppercase();
            name.contains(&colon) || name.contains(&hex)
        })
        .collect();
    match found.as_slice() {
        [] => Err(Error::from(format!(
            "no USB-Serial-JTAG port for {colon} in {place}: is the board plugged in? If its firmware \
             uses the native USB port (a stock ZephCore XIAO companion does), hold BOOT while \
             plugging it in, or send `start dfu`, then run this again"
        ))),
        [one] if **one == want => Ok(want),
        more => Err(Error::from(format!(
            "expected exactly the port {want} for {colon}, found {}; refusing",
            more.iter()
                .map(|n| clean(n, 120))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// A USB-UART bridge port given with `--port`, checked by [`uart_port`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UartPort {
    /// The by-id path (on Windows `COMn`), as given: what the tools are told to open.
    pub by_id: PathBuf,
    /// The device it led to when it was checked (`/dev/ttyUSB0`; on Windows the port and the
    /// device's instance id). Before every command the link
    /// must still lead there: a port that moved to another device is not used.
    pub device: PathBuf,
}

pub use crate::platform::uart_port;

/// Checks that `name` is the by-id name of a CP210x bridge, not of an ESP32-S3's own
/// USB-Serial-JTAG port or anything else. `shown` is the `--port` as the messages show it.
///
/// # Errors
///
/// It is not.
pub fn check_bridge_name(shown: &str, name: &str) -> Result<()> {
    if name.starts_with(PORT_PREFIX) {
        return Err(Error::from(format!(
            "--port `{shown}` is an ESP32-S3's own USB-Serial-JTAG port, not a CP210x bridge: \
             a board with that port is found by --serial alone, without --port"
        )));
    }
    if !cp210x_name(name) {
        return Err(Error::from(format!(
            "--port `{shown}` is not the by-id name of a CP210x USB-UART bridge \
             ({CP210X_PREFIX}x_..._<serial>-if00-port0)"
        )));
    }
    Ok(())
}

/// Whether `name` is the by-id name udev gives a CP210x bridge: [`CP210X_PREFIX`], the model and
/// product words, the serial, then `-if<NN>-port<N>`, in letters, digits, `_`, `-` and `.`.
fn cp210x_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(CP210X_PREFIX) else {
        return false;
    };
    let Some((head, port)) = rest.rsplit_once("-port") else {
        return false;
    };
    let Some((_, iface)) = head.rsplit_once("-if") else {
        return false;
    };
    let digits = |s: &str, max: usize| {
        !s.is_empty() && s.len() <= max && s.bytes().all(|c| c.is_ascii_digit())
    };
    name.len() <= MAX_PORT_NAME
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        && digits(iface, 2)
        && digits(port, 2)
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
pub fn clean(s: &str, max: usize) -> String {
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
        psram: None,
    })
}

/// Whether `info` (a new `board-info` read) is still the chip with MAC `want`: an ESP32-S3
/// that reports `want`.
///
/// # Errors
///
/// Another chip, or another MAC.
pub fn same_chip(want: &[u8; 6], info: &ChipInfo) -> Result<()> {
    if info.chip != ESP32S3 {
        return Err(Error::from(format!(
            "the board behind the port is now an {}, not the ESP32-S3 {}: was another board \
             plugged in? This step was not run",
            info.chip,
            mac_colon(want)
        )));
    }
    if info.mac != *want {
        return Err(Error::from(format!(
            "the board behind the port now reports MAC {}, not {}: was another board plugged \
             in? This step was not run",
            mac_colon(&info.mac),
            mac_colon(want)
        )));
    }
    Ok(())
}

/// The MAC that a tool printed about the chip of the session it ran: `espflash` 4 prints it for
/// `read-flash`, `write-bin` and `flash` (`MAC address:`), `esptool` 5 for every command (`MAC:`).
/// `None` if there is no such line.
///
/// # Errors
///
/// A MAC is malformed, or two lines disagree.
pub fn session_mac(raw: &[u8]) -> Result<Option<[u8; 6]>> {
    let text = String::from_utf8_lossy(raw);
    let mut found = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !matches!(key.trim(), "MAC address" | "MAC") {
            continue;
        }
        let mac = mac_arg(value.trim())?;
        if found.replace(mac).is_some_and(|m| m != mac) {
            return Err(Error::from("the tool printed two different MAC addresses"));
        }
    }
    Ok(found)
}

/// Checks `got`, the MAC of the chip that `step` ran on, against the job's chip `want`. For a check
/// after the step: whatever it did is done.
///
/// # Errors
///
/// They differ.
fn ran_on(step: &str, want: &[u8; 6], got: &[u8; 6]) -> Result<()> {
    if got == want {
        return Ok(());
    }
    Err(Error::from(format!(
        "after `{step}` the board behind the port reports MAC {}, not {}: was another board plugged \
         in? What was read is not used; what was written, erased or reset may be on that other \
         board. Check both boards",
        mac_colon(got),
        mac_colon(want)
    )))
}

/// Parses the output of `esptool read-mem <addr>`: exactly one line `0x<addr> = 0x<value>`, as
/// esptool 5 prints it (`cmds.read_mem`: `f"{address:#010x} = {value:#010x}"`); the other lines
/// (`Connecting...`, the chip name) are ignored. The output is bounded like `board-info`'s.
///
/// # Errors
///
/// The output is too long, or has no such line or more than one.
pub fn parse_read_mem(raw: &[u8], addr: u32) -> Result<u32> {
    if raw.len() > MAX_INFO {
        return Err(Error::from(format!(
            "esptool read-mem printed more than {MAX_INFO} bytes; refusing"
        )));
    }
    let text = String::from_utf8_lossy(raw);
    let want = format!("{addr:#010x}");
    let mut found = None;
    for line in text.lines() {
        let Some((a, v)) = line.trim().split_once(" = ") else {
            continue;
        };
        if !a.eq_ignore_ascii_case(&want) {
            continue;
        }
        let v = v
            .strip_prefix("0x")
            .filter(|h| h.len() == 8 && h.bytes().all(|c| c.is_ascii_hexdigit()))
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .ok_or_else(|| {
                Error::from(format!(
                    "esptool read-mem: `{}` is not a 32-bit value",
                    clean(v, 20)
                ))
            })?;
        if found.replace(v).is_some() {
            return Err(Error::from(format!(
                "esptool read-mem: {want} appears twice; refusing"
            )));
        }
    }
    found.ok_or_else(|| Error::from(format!("esptool read-mem: no value for {want}")))
}

/// The config files `espflash` and `esptool` look for in the working directory (and, for
/// `espflash`, in its parent): a bootloader or port named there is run on the board.
const CONFIG_FILES: [&str; 3] = ["espflash.toml", "espflash_ports.toml", "esptool.cfg"];

/// Checks that `cwd` is a safe working directory for the tools: no directory from it up may hold
/// one of the [`CONFIG_FILES`] of someone else, or be open to others who could put one there.
/// `espflash 4.7` reads `espflash.toml` and `espflash_ports.toml` from its working directory, then
/// from that directory's parent, then from `~/.config/espflash`; `esptool` reads `esptool.cfg`
/// from its working directory. The whole chain is checked, so a change in either tool's search
/// does not open a way in.
///
/// # Errors
///
/// See [`platform::check_tool_dir`].
fn check_cwd_chain(cwd: &Path) -> Result<()> {
    platform::check_tool_dir(cwd, &CONFIG_FILES)
}

/// A new empty private working directory for `espflash` and `esptool`, in a place whose parents
/// are yours: `$XDG_RUNTIME_DIR`, else `target/` of this repository (on Windows
/// `%LOCALAPPDATA%`). Not the temporary directory, which anyone can write to and whose files
/// `espflash` would find in the parent.
///
/// # Errors
///
/// No safe place, or the directory cannot be made.
pub fn tool_cwd() -> Result<PrivateDir> {
    let mut last = Error::from("no place for the espflash working directory");
    for base in platform::tool_dir_bases() {
        let dir = base.join("xtask-espflash");
        let made = platform::create_tool_dir(&dir).and_then(|()| platform::canonicalize(&dir));
        let Ok(dir) = made else { continue };
        match check_cwd_chain(&dir).and_then(|()| PrivateDir::create_in(&dir, "cwd.")) {
            Ok(cwd) => {
                check_cwd_chain(cwd.path())?;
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
    if let Some(h) = platform::home_dir() {
        dirs.push(Path::new(&h).join(".local/bin"));
    }
    dirs.into_iter()
        .map(|d| d.join(platform::exe_name("esptool")))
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

/// Whether the chip's MAC is read again before a step that writes: always over a USB-UART bridge,
/// and on the chip's own port unless what the tools open names the board (`port_has_mac`). The
/// by-id path on Linux does; a `COMn` can be another board's by the time it is opened.
fn rechecks_chip(link: Link, port_has_mac: bool) -> bool {
    link == Link::UartBridge || !port_has_mac
}

/// `espflash` on the board at one by-id port.
#[derive(Debug)]
pub struct Espflash {
    program: OsString,
    /// `esptool`, which reads the PSRAM eFuse and clears `FORCE_DOWNLOAD_BOOT` before a reset
    /// on the USB-Serial-JTAG port.
    esptool: OsString,
    port: PathBuf,
    link: Link,
    /// On a USB-UART bridge: the device the by-id port led to when it was checked.
    device: Option<PathBuf>,
    /// The MAC of the chip the job is for, read again before the steps that write where the port
    /// does not carry it ([`Espflash::check_chip_before_write`]).
    mac: Option<[u8; 6]>,
    /// Whether what the tools open names the board ([`platform::TOOL_PORT_HAS_MAC`]).
    port_has_mac: bool,
    layout: &'static Layout,
    /// An empty private directory the tool runs in, so it finds no config file or project of the
    /// caller's working directory (it reads `espflash.toml` and `Cargo.toml` there).
    cwd: PrivateDir,
}

impl Espflash {
    /// The board at `port` (from [`port_for`]), whose flash is `layout`, with the chip `mac`.
    ///
    /// # Errors
    ///
    /// The private working directory cannot be made.
    pub fn new(port: PathBuf, layout: &'static Layout, mac: [u8; 6]) -> Result<Espflash> {
        let mut t = Espflash::with_program("espflash", port, layout)?;
        t.mac = Some(mac);
        Ok(t)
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
            link: Link::UsbJtag,
            device: None,
            mac: None,
            port_has_mac: platform::TOOL_PORT_HAS_MAC,
            layout,
            cwd: tool_cwd()?,
        })
    }

    /// The board behind the USB-UART bridge `port` (from [`uart_port`]), whose flash is
    /// `layout`, with the chip `mac`. Every step that writes first checks that the chip behind
    /// the port still reports `mac`.
    ///
    /// # Errors
    ///
    /// The private working directory cannot be made.
    pub fn over_uart(port: UartPort, layout: &'static Layout, mac: [u8; 6]) -> Result<Espflash> {
        Espflash::over_uart_with("espflash", find_esptool(), port, layout, mac)
    }

    /// [`Espflash::over_uart`] with other programs; for tests of the argument checks.
    pub fn over_uart_with(
        program: impl Into<OsString>,
        esptool: impl Into<OsString>,
        port: UartPort,
        layout: &'static Layout,
        mac: [u8; 6],
    ) -> Result<Espflash> {
        let mut t = Espflash::with_programs(program, esptool, port.by_id, layout)?;
        t.link = Link::UartBridge;
        t.device = Some(port.device);
        t.mac = Some(mac);
        Ok(t)
    }

    /// Before every step that writes or erases, where the port the tools open does not carry the
    /// MAC ([`rechecks_chip`]): reads `board-info` again and refuses unless the chip is still the
    /// ESP32-S3 with the job's MAC. The by-id name of a CP2102 often carries the same serial
    /// (`0001`) on every board, so [`Espflash::check_port`] alone cannot tell that another board
    /// was plugged in mid-job.
    ///
    /// # Errors
    ///
    /// The board does not answer, or it is another chip; the step was not run then.
    fn check_chip_before_write(&self) -> Result<()> {
        let Some(want) = self
            .mac
            .filter(|_| rechecks_chip(self.link, self.port_has_mac))
        else {
            return Ok(());
        };
        same_chip(&want, &self.chip_now("before a write")?)
    }

    /// `board-info` again, for the check of the chip at the moment `when`.
    fn chip_now(&self, when: &str) -> Result<ChipInfo> {
        let out = capture_max(&mut self.command("board-info", &[])?, limit::INFO, MAX_INFO)
            .map_err(|e| {
                Error::from(format!(
                    "espflash board-info, the check of the chip {when}: {e}"
                ))
            })?;
        parse_board_info(&out)
    }

    /// The MAC to check around every step, reads and resets too, where the port that the tools open
    /// does not name the board: a `COMn` on Windows. `None` on Linux, whose by-id path does.
    ///
    /// `espflash` and `esptool` open the port themselves, each in a new process, so what xtask knew
    /// about a `COMn` a moment before says nothing certain about the chip they reach. Before a step
    /// the MAC is read with `board-info`. After it, the MAC that the tool printed in that very
    /// session counts, which proves what the step ran on; for a step that prints none (an erase)
    /// `board-info` runs again.
    ///
    /// What remains: a board that is swapped between the check and the step can still be written,
    /// erased or reset by mistake, which is reported but not prevented, and one that is swapped for
    /// an erase and swapped back before the check after it is not noticed. Boards must not be
    /// unplugged or swapped during an operation; the documentation says so.
    fn unnamed_port_mac(&self) -> Option<[u8; 6]> {
        self.mac.filter(|_| !self.port_has_mac)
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

    /// The arguments of `esptool` for `sub` through the ROM loader or flasher stub the chip is
    /// in (no reset before or after), at 115200 baud.
    fn esptool_base(&self, sub: &str) -> Vec<OsString> {
        let mut a: Vec<OsString> = ["--chip", "esp32s3", "--port"]
            .iter()
            .map(OsString::from)
            .collect();
        a.push(platform::tool_port(&self.port));
        // No stub: the chip is in `espflash`'s flasher stub, which `esptool` would try to replace.
        a.extend(
            [
                "--no-stub",
                "--before",
                "no-reset",
                "--after",
                "no-reset",
                sub,
            ]
            .map(OsString::from),
        );
        a
    }

    /// The arguments of `esptool` that clear bit 0 of [`RTC_OPTION1`]: a write of 0 under the
    /// mask 1, through the ROM loader the chip is in (no reset before or after).
    pub fn esptool_args(&self) -> Vec<OsString> {
        let mut a = self.esptool_base("write-mem");
        a.extend([hex(RTC_OPTION1), "0".into(), "1".into()]);
        a
    }

    /// The arguments of `esptool` that reset the chip into its firmware with the watchdog: a
    /// `read-mac` through the ROM loader the chip is in (no reset before), then a watchdog
    /// reset after it. Only the LilyGo T-Beam 1W uses it, see [`Espflash::resets_by_watchdog`].
    pub fn esptool_watchdog_reset_args(&self) -> Vec<OsString> {
        let mut a = self.esptool_base("read-mac");
        let after = a
            .iter()
            .rposition(|x| x == "no-reset")
            .expect("esptool_base ends with `--after no-reset`");
        a[after] = "watchdog-reset".into();
        a
    }

    /// Whether the final reset of this board is a watchdog reset. The T-Beam 1W stays in its ROM
    /// loader after the `hard-reset` of `espflash` over its USB-Serial-JTAG port (with the
    /// force-download bit cleared), and boots after a watchdog reset. Per board, not for every
    /// USB-Serial-JTAG board: the others boot after `hard-reset` and are left as they are.
    fn resets_by_watchdog(&self) -> bool {
        self.link == Link::UsbJtag && self.layout.board == Board::LilygoTbeam1w
    }

    /// The arguments of `esptool` that read the 32-bit word at `addr`.
    pub fn read_mem_args(&self, addr: u32) -> Vec<OsString> {
        let mut a = self.esptool_base("read-mem");
        a.push(hex(addr));
        a
    }

    /// Clears `FORCE_DOWNLOAD_BOOT` while the chip is in the ROM loader. Not on a USB-UART
    /// bridge, where nothing is written: its reset pulls the chip's EN line, which powers the
    /// chip down and clears the RTC registers, this bit with them. (Over a bridge it could not be
    /// done anyway: after a transfer the stub runs at [`UART_BAUD`], and `esptool` always starts
    /// at 115200.)
    ///
    /// # Errors
    ///
    /// `esptool` is missing or fails.
    pub fn clear_force_download(&self) -> Result<()> {
        if self.link == Link::UartBridge {
            return Ok(());
        }
        self.run_esptool("write-mem", self.esptool_args())
            .map_err(|e| Error::from(format!("clearing FORCE_DOWNLOAD_BOOT: {e}")))
    }

    /// Runs `esptool` with `args`, whose command is `sub`.
    fn run_esptool(&self, sub: &str, args: Vec<OsString>) -> Result<()> {
        let mut c = Command::new(&self.esptool);
        c.args(args)
            .current_dir(self.cwd.path())
            .stdin(Stdio::null());
        self.scrub(&mut c);
        let Some(want) = self.unnamed_port_mac() else {
            return run_bounded(&mut c, limit::INFO);
        };
        // The chip is not asked again if there is no MAC: that would reset it.
        match session_mac(&run_shown(&mut c, limit::INFO)?)? {
            Some(got) => ran_on(&format!("esptool {sub}"), &want, &got),
            None => Ok(()),
        }
    }

    /// Reads the 32-bit word at `addr` through the stub `board-info` left running (at 115200
    /// baud on either link).
    ///
    /// # Errors
    ///
    /// `esptool` is missing or fails, or its output is not understood.
    fn read_mem(&self, addr: u32) -> Result<u32> {
        self.check_port()?;
        let mut c = Command::new(&self.esptool);
        c.args(self.read_mem_args(addr))
            .current_dir(self.cwd.path())
            .stdin(Stdio::null());
        self.scrub(&mut c);
        let out = capture_max(&mut c, limit::INFO, MAX_INFO)
            .map_err(|e| Error::from(format!("esptool read-mem: {e}")))?;
        if let (Some(want), Some(got)) = (self.unnamed_port_mac(), session_mac(&out)?) {
            ran_on("esptool read-mem", &want, &got)?;
        }
        parse_read_mem(&out, addr)
    }

    /// The chip's embedded PSRAM, from its eFuse.
    ///
    /// # Errors
    ///
    /// A read fails.
    fn read_psram(&self) -> Result<em_flashrules::EmbeddedPsram> {
        let w4 = self.read_mem(em_flashrules::ESP32S3_EFUSE_BLOCK1_WORD4)?;
        let w5 = self.read_mem(em_flashrules::ESP32S3_EFUSE_BLOCK1_WORD5)?;
        Ok(em_flashrules::EmbeddedPsram::from_efuse(w4, w5))
    }

    /// The arguments of `sub` on this board. Every command connects through the reset into the
    /// ROM loader and, except a reset or a flash, leaves the chip there, so the firmware does not
    /// run (and cannot change the flash) between two steps of one job. Over a USB-UART bridge
    /// the transfers ([`FAST`]) also ask for [`UART_BAUD`].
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
        a.push(platform::tool_port(&self.port));
        if self.link == Link::UartBridge && FAST.contains(&sub) {
            a.extend(["--baud".into(), UART_BAUD.to_string().into()]);
        }
        a.extend(extra.iter().cloned());
        a
    }

    /// Over a USB-UART bridge: the by-id port must still lead to the device it led to when it
    /// was checked (a bridge's port stays while the chip resets, so it is not waited for). On the
    /// USB-Serial-JTAG port: nothing (see [`Espflash::command`]).
    fn check_port(&self) -> Result<()> {
        let Some(device) = &self.device else {
            return Ok(());
        };
        match platform::port_device(&self.port) {
            Ok(now) if now == *device => Ok(()),
            Ok(_) => Err(Error::from(format!(
                "{} now leads to another device than when it was checked; refusing",
                self.port.display()
            ))),
            Err(e) => Err(Error::from(format!(
                "{}: {e}; is the board still plugged in?",
                self.port.display()
            ))),
        }
    }

    /// A command for `sub`, with the port taken from the arguments only.
    fn command(&self, sub: &str, extra: &[OsString]) -> Result<Command> {
        if self.link == Link::UartBridge {
            self.check_port()?;
            return Ok(self.plain_command(sub, extra));
        }
        // The chip re-enumerates on USB when it resets: give the port a moment to come back.
        let end = Instant::now() + Duration::from_secs(limit::PORT);
        while !platform::present(&self.port) {
            if Instant::now() >= end {
                return Err(Error::from(format!(
                    "{} is gone; is the board still plugged in?",
                    self.port.display()
                )));
            }
            sleep(Duration::from_millis(100));
        }
        Ok(self.plain_command(sub, extra))
    }

    fn plain_command(&self, sub: &str, extra: &[OsString]) -> Command {
        let mut c = Command::new(&self.program);
        c.args(self.args(sub, extra))
            .current_dir(self.cwd.path())
            .stdin(Stdio::null());
        self.scrub(&mut c);
        c
    }

    /// Removes every `ESPFLASH_*` variable: the port, chip and flash options come from the
    /// arguments only.
    fn scrub(&self, c: &mut Command) {
        for (k, _) in std::env::vars_os() {
            let k_s = k.to_string_lossy();
            if ["ESPFLASH_", "ESPTOOL_"]
                .iter()
                .any(|p| platform::env_has_prefix(&k_s, p))
            {
                c.env_remove(k);
            }
        }
    }

    /// Runs `sub`, with no check of the chip it runs on.
    fn run_unchecked(&self, sub: &str, extra: &[OsString], secs: u64) -> Result<()> {
        run_bounded(&mut self.command(sub, extra)?, secs)
            .map_err(|e| Error::from(format!("espflash {sub}: {e}")))
    }

    /// Runs `sub`, which leaves the chip in the ROM loader, and where the port does not name the
    /// board, checks what it ran on ([`Espflash::unnamed_port_mac`]).
    fn run(&self, sub: &str, extra: &[OsString], secs: u64) -> Result<()> {
        let Some(want) = self.unnamed_port_mac() else {
            return self.run_unchecked(sub, extra, secs);
        };
        let out = run_shown(&mut self.command(sub, extra)?, secs)
            .map_err(|e| Error::from(format!("espflash {sub}: {e}")))?;
        let step = format!("espflash {sub}");
        let got = match session_mac(&out)? {
            Some(mac) => mac,
            None => self.chip_now(&format!("after `{step}`"))?.mac,
        };
        ran_on(&step, &want, &got)
    }

    /// After a reset into the firmware, where the port does not name the board: checks that the
    /// job's board is still on the port `opened` that the tool was told to open. The chip is not
    /// asked for its MAC, which would stop the firmware again; its USB port has the MAC in its name.
    /// A bridge has no such name: there it must be the same bridge.
    fn check_after_reset(&self, opened: &OsStr) -> Result<()> {
        if self.link == Link::UartBridge {
            return self.check_port();
        }
        let gone = self.port.as_os_str();
        let end = Instant::now() + Duration::from_secs(limit::PORT);
        loop {
            let now = platform::tool_port(&self.port);
            if now == opened {
                return Ok(());
            }
            if port_moved(&now, opened, gone) {
                return Err(Error::from(format!(
                    "the board was reset through {}, but is on {} now: another board may have been \
                     reset. Check both boards",
                    opened.display(),
                    now.display()
                )));
            }
            if now != gone || Instant::now() >= end {
                // A firmware that is not EmberMesh can leave the chip without this port.
                eprintln!("note: the port the board was reset through could not be checked again");
                return Ok(());
            }
            sleep(Duration::from_millis(100));
        }
    }
}

/// Whether the board called `name` is on another port `now` than the one that was `opened`. Both are
/// what [`platform::tool_port`] gave: `name` itself, which says nothing, if the board was not there.
fn port_moved(now: &OsStr, opened: &OsStr, name: &OsStr) -> bool {
    now != opened && now != name && opened != name
}

/// Runs `c` as [`run_bounded`] does, and returns what it wrote to its standard output, which is also
/// shown, once it has ended.
fn run_shown(c: &mut Command, secs: u64) -> Result<Vec<u8>> {
    let out = capture(c, secs)?;
    // Whether it can be shown does not matter to the board.
    let _ = std::io::stdout().write_all(&out);
    Ok(out)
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
        let mut info = parse_board_info(&out)?;
        // `espflash` 4.7 prints no PSRAM for the ESP32-S3 (its `Chip::chip_features` names only
        // "Embedded PSRAM" on revision 0 chips, without the size), so the eFuse is read with
        // `esptool`, only for the boards that are checked against it. A failed read is reported
        // and leaves the check to warn.
        let spec = em_flashrules::board(self.layout.board.name());
        if info.chip == ESP32S3 && spec.and_then(em_flashrules::expected_psram).is_some() {
            match self.read_psram() {
                Ok(p) => info.psram = Some(p),
                Err(e) => eprintln!("warning: the chip's PSRAM eFuse was not read: {e}"),
            }
        }
        Ok(info)
    }

    fn read_flash(&self, addr: u32, len: u32, out: &Path) -> Result<()> {
        check_in_flash(self.layout, addr, len)?;
        if out.exists() {
            return Err(Error::from(format!("{} exists; refusing", out.display())));
        }
        if let Some(want) = self.unnamed_port_mac() {
            same_chip(&want, &self.chip_now("before a read")?)?;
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
        self.check_chip_before_write()?;
        self.run("write-bin", &[hex(addr), absolute(file)], limit::WRITE)
    }

    fn erase_flash(&self) -> Result<()> {
        self.check_chip_before_write()?;
        self.run("erase-flash", &[], limit::ERASE)
    }

    fn erase_region(&self, addr: u32, len: u32) -> Result<()> {
        check_erase_window(self.layout, addr, len)?;
        self.check_chip_before_write()?;
        self.run("erase-region", &[hex(addr), hex(len)], limit::ERASE)
    }

    fn erase_otadata(&self, addr: u32, len: u32) -> Result<()> {
        check_otadata_window(self.layout, addr, len)?;
        self.check_chip_before_write()?;
        self.run("erase-region", &[hex(addr), hex(len)], limit::ERASE)
    }

    fn erase_blank(&self, addr: u32, len: u32) -> Result<()> {
        check_blank_window(self.layout, addr, len)?;
        self.check_chip_before_write()?;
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
        self.check_chip_before_write()?;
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

    fn reset_refused(&self) -> Result<bool> {
        if self.link != Link::UartBridge {
            return Ok(false);
        }
        // Not checked: a board with another MAC is one of the reasons to be here.
        self.run_unchecked("reset", &[], limit::INFO).map(|()| true)
    }

    fn hard_reset(&self) -> Result<()> {
        let opened = match self.unnamed_port_mac() {
            Some(want) => {
                same_chip(&want, &self.chip_now("before the reset")?)?;
                Some(platform::tool_port(&self.port))
            }
            None => None,
        };
        // A failure to clear the bit does not stop the reset (the chip would stay in the ROM
        // loader), but is reported: the board then needs a power cycle. Over a USB-UART bridge
        // nothing is cleared (see `clear_force_download`).
        let cleared = self.clear_force_download();
        let reset = if self.resets_by_watchdog() {
            self.run_esptool("read-mac", self.esptool_watchdog_reset_args())
                .map_err(|e| Error::from(format!("esptool watchdog reset: {e}")))
        } else {
            self.run_unchecked("reset", &[], limit::INFO)
        };
        let reset = reset.and_then(|()| match &opened {
            Some(port) => self.check_after_reset(port),
            None => Ok(()),
        });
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
    use crate::platform::SERIAL_DIR as BY_ID;
    #[cfg(unix)]
    use crate::platform::unix::{
        all_names_in, check_chain_as, current_uid, serial_device_in, uart_port_in,
    };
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

    #[cfg(unix)]
    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-espport-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// [`port_for`] with the by-id directory given.
    #[cfg(unix)]
    fn port_in(dir: &Path, mac: &[u8; 6]) -> Result<PathBuf> {
        let name = choose_port(&all_names_in(dir), mac, &dir.display().to_string())?;
        serial_device_in(dir, &name)
    }

    #[cfg(unix)]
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
                flash_size: 0x80_0000,
                psram: None,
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

    #[cfg(unix)]
    #[test]
    fn the_tool_directory_has_only_safe_parents() {
        use std::os::unix::fs::PermissionsExt;
        let me = current_uid().unwrap();
        let cwd = tool_cwd().unwrap();
        assert!(
            !cwd.path().starts_with(std::env::temp_dir())
                || std::env::var_os("XDG_RUNTIME_DIR").is_some()
        );
        check_cwd_chain(cwd.path()).unwrap();
        // Someone else's config file in the directory or above it is refused.
        let e = check_chain_as(cwd.path(), &CONFIG_FILES, me + 1, me + 1)
            .unwrap_err()
            .to_string();
        assert!(e.contains("not safe"), "{e}");
        let root = std::env::temp_dir().join(format!("xtask-chain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sub = root.join("a/b");
        fs::create_dir_all(&sub).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        // /tmp itself is world-writable, so the chain from here fails at /tmp; check the part
        // below it by a root that is its own top: the check names the first bad directory.
        let e = check_cwd_chain(&sub).unwrap_err().to_string();
        assert!(e.contains(std::env::temp_dir().to_str().unwrap()), "{e}");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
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
            check_chain_as(dir.path(), &CONFIG_FILES, me, me).unwrap();
            fs::write(&f, b"").unwrap();
            // Our own file is accepted; the same file counts as someone else's for another uid.
            let own = check_chain_as(dir.path(), &CONFIG_FILES, me, me);
            let theirs = check_chain_as(dir.path(), &CONFIG_FILES, me, me + 7);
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
    fn only_the_tbeam_1w_resets_by_watchdog_and_still_clears_force_download() {
        use crate::backup::layout::LILYGO_TBEAM_1W;
        let port = PathBuf::from(format!(
            "{BY_ID}/{PORT_PREFIX}02:00:00:AB:CD:EF{PORT_SUFFIX}"
        ));
        let p = port.to_str().unwrap().to_owned();
        let t = Espflash::new(port.clone(), &LILYGO_TBEAM_1W, MAC).unwrap();
        assert!(t.resets_by_watchdog());
        let s: Vec<String> = t
            .esptool_watchdog_reset_args()
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            s,
            [
                "--chip",
                "esp32s3",
                "--port",
                p.as_str(),
                "--no-stub",
                "--before",
                "no-reset",
                "--after",
                "watchdog-reset",
                "read-mac"
            ]
        );
        // The force-download clear is unchanged and still runs first.
        assert_eq!(t.esptool_args()[8], "no-reset");
        // The other USB-Serial-JTAG boards keep `hard-reset`.
        for l in [&XIAO_S3, &RAK3112] {
            let o = Espflash::new(port.clone(), l, MAC).unwrap();
            assert!(!o.resets_by_watchdog());
        }
    }

    #[test]
    fn every_command_names_the_chip_and_the_port_and_never_erases_partitions() {
        let port = PathBuf::from(format!(
            "{BY_ID}/{PORT_PREFIX}02:00:00:AB:CD:EF{PORT_SUFFIX}"
        ));
        let t = Espflash::new(port.clone(), &XIAO_S3, MAC).unwrap();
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

    /// A by-id directory with entries for the UART port tests. `/dev/null` and `/dev/zero`
    /// stand in for the bridge's tty: character devices under `/dev` that every host has.
    #[cfg(unix)]
    fn by_id_dir(tag: &str) -> PathBuf {
        let d = tmpdir(&format!("uart-{tag}"));
        fs::write(d.join("plain-file"), b"x").unwrap();
        d
    }

    #[cfg(unix)]
    const CP2102: &str = "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00-port0";

    #[cfg(unix)]
    fn link(dir: &Path, name: &str, to: &str) -> PathBuf {
        let p = dir.join(name);
        let _ = fs::remove_file(&p);
        std::os::unix::fs::symlink(to, &p).unwrap();
        p
    }

    #[cfg(unix)]
    #[test]
    fn a_cp210x_by_id_link_to_a_tty_is_accepted() {
        let d = by_id_dir("ok");
        for name in [
            CP2102,
            "usb-Silicon_Labs_CP2102N_USB_to_UART_Bridge_Controller_9a1b2c3d4e5f-if00-port0",
            "usb-Silicon_Labs_CP2104_USB_to_UART_Bridge_Controller_01A2B3C4-if00-port0",
            "usb-Silicon_Labs_CP2105_Dual_USB_to_UART_Bridge_Controller_00F1-if01-port0",
        ] {
            let p = link(&d, name, "/dev/null");
            let u = uart_port_in(&d, Path::new("/dev"), &p).unwrap();
            assert_eq!(u.by_id, p);
            assert_eq!(u.device, Path::new("/dev/null"));
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_port_outside_by_id_or_not_a_cp210x_name_is_refused_before_it_is_looked_at() {
        let d = by_id_dir("name");
        let dev = Path::new("/dev");
        let refused = |p: &Path, want: &str| {
            let e = uart_port_in(&d, dev, p).unwrap_err().to_string();
            assert!(e.contains(want), "{}: {e}", p.display());
        };
        let not_entry = "is not an entry of";
        // Not under the by-id directory: elsewhere, relative, with `..` or `.`, the directory
        // itself, a deeper path.
        let elsewhere = tmpdir("uart-elsewhere");
        let p = link(&elsewhere, CP2102, "/dev/null");
        refused(&p, not_entry);
        refused(Path::new("/dev/ttyUSB0"), not_entry);
        refused(Path::new("/dev/ttyACM0"), not_entry);
        refused(Path::new(CP2102), not_entry);
        refused(
            &d.join("..").join(d.file_name().unwrap()).join(CP2102),
            not_entry,
        );
        refused(&d.join(".").join(CP2102), not_entry);
        refused(Path::new(&format!("{}//{CP2102}", d.display())), not_entry);
        refused(Path::new(&format!("{}/{CP2102}/", d.display())), not_entry);
        refused(&d, not_entry);
        refused(&d.join(CP2102).join("x"), not_entry);
        // An ESP32-S3's own USB-Serial-JTAG port.
        let jtag = format!("{PORT_PREFIX}02:00:00:AB:CD:EF{PORT_SUFFIX}");
        link(&d, &jtag, "/dev/null");
        refused(&d.join(&jtag), "own USB-Serial-JTAG port");
        // Other names: another bridge, a cut CP210x name, odd bytes, an overlong name.
        for name in [
            "usb-FTDI_FT232R_USB_UART_A50285BI-if00-port0",
            "usb-1a86_USB_Single_Serial_54FC012345-if00",
            "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001",
            "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00",
            "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-port0",
            "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-ifxx-port0",
            "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0001-if00-port",
            "usb-Silicon_Labs_CP2102 USB-if00-port0",
            "usb-Silicon_Labs_CP2102_$(id)-if00-port0",
            "usb-silicon_labs_cp2102_usb_to_uart_bridge_controller_0001-if00-port0",
            "Silicon_Labs_CP2102-if00-port0",
        ] {
            refused(&d.join(name), "not the by-id name of a CP210x");
        }
        let long = format!("{CP210X_PREFIX}2_{}-if00-port0", "A".repeat(200));
        refused(&d.join(long), "not the by-id name of a CP210x");
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&elsewhere);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_port_or_a_link_out_of_dev_is_refused() {
        let d = by_id_dir("target");
        let dev = Path::new("/dev");
        let refused = |p: &Path, want: &str| {
            let e = uart_port_in(&d, dev, p).unwrap_err().to_string();
            assert!(e.contains(want), "{}: {e}", p.display());
        };
        // No such entry (the board is not plugged in), and a dangling link.
        refused(&d.join(CP2102), "is the board plugged in?");
        let n = "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0002-if00-port0";
        link(&d, n, "/dev/nonexistent-embermesh-tty");
        refused(&d.join(n), "is the board plugged in?");
        // Not a symlink.
        let n = "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0003-if00-port0";
        fs::write(d.join(n), b"x").unwrap();
        refused(&d.join(n), "not a symlink");
        // A link out of /dev: to a file, to the temporary directory, relative out.
        let n = "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0004-if00-port0";
        link(&d, n, d.join("plain-file").to_str().unwrap());
        refused(&d.join(n), "outside /dev");
        let n = "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0005-if00-port0";
        link(&d, n, "plain-file");
        refused(&d.join(n), "outside /dev");
        // Under /dev, but not a character device.
        let n = "usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_0006-if00-port0";
        link(&d, n, "/dev");
        refused(&d.join(n), "not a serial device");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_port_that_moved_to_another_device_is_not_used() {
        let d = by_id_dir("moved");
        let p = link(&d, CP2102, "/dev/null");
        let u = uart_port_in(&d, Path::new("/dev"), &p).unwrap();
        // The programs do not exist: a call that got past the port check fails to spawn.
        let t = Espflash::over_uart_with(
            "/nonexistent/espflash",
            "/nonexistent/esptool",
            u,
            &XIAO_S3,
            MAC,
        )
        .unwrap();
        let e = t.board_info().unwrap_err().to_string();
        assert!(!e.contains("another device"), "{e}");
        link(&d, CP2102, "/dev/zero");
        for e in [
            t.board_info().unwrap_err().to_string(),
            t.hard_reset().unwrap_err().to_string(),
            t.reset_refused().unwrap_err().to_string(),
            t.read_mem(0x6000_7054).unwrap_err().to_string(),
        ] {
            assert!(e.contains("now leads to another device"), "{e}");
        }
        fs::remove_file(&p).unwrap();
        let e = t.board_info().unwrap_err().to_string();
        assert!(e.contains("is the board still plugged in?"), "{e}");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn over_a_bridge_only_the_transfers_are_fast_and_nothing_clears_the_register() {
        let d = by_id_dir("args");
        let p = link(&d, CP2102, "/dev/null");
        let u = uart_port_in(&d, Path::new("/dev"), &p).unwrap();
        // `false` exits 1: any esptool run would fail.
        let t =
            Espflash::over_uart_with("/nonexistent/espflash", "false", u, &XIAO_S3, MAC).unwrap();
        let jtag = Espflash::with_programs(
            "/nonexistent/espflash",
            "false",
            PathBuf::from(format!(
                "{BY_ID}/{PORT_PREFIX}02:00:00:AB:CD:EF{PORT_SUFFIX}"
            )),
            &XIAO_S3,
        )
        .unwrap();
        for sub in [
            "board-info",
            "read-flash",
            "write-bin",
            "erase-region",
            "erase-flash",
            "flash",
            "reset",
        ] {
            let s: Vec<String> = t
                .args(sub, &[])
                .iter()
                .map(|x| x.to_string_lossy().into_owned())
                .collect();
            let at = |k: &str| s.iter().position(|x| x == k).map(|i| s[i + 1].as_str());
            assert_eq!(at("--port"), Some(p.to_str().unwrap()), "{sub}");
            assert_eq!(at("--before"), Some("default-reset"), "{sub}");
            let want = FAST.contains(&sub).then_some("921600");
            assert_eq!(at("--baud"), want, "{sub}");
            // The USB-Serial-JTAG port never gets a baud.
            assert!(!jtag.args(sub, &[]).iter().any(|a| a == "--baud"), "{sub}");
        }
        // The register is not cleared over a bridge (esptool is not run), but is on the
        // USB-Serial-JTAG port (where `false` fails).
        t.clear_force_download().unwrap();
        assert!(jtag.clear_force_download().is_err());
        // A refused board is reset over the bridge only.
        assert!(!jtag.reset_refused().unwrap());
        let e = t.reset_refused().unwrap_err().to_string();
        assert!(e.contains("espflash reset"), "{e}");
        // The eFuse read goes through the stub at 115200, without a reset.
        let s: Vec<String> = t
            .read_mem_args(em_flashrules::ESP32S3_EFUSE_BLOCK1_WORD4)
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            s,
            [
                "--chip",
                "esp32s3",
                "--port",
                p.to_str().unwrap(),
                "--no-stub",
                "--before",
                "no-reset",
                "--after",
                "no-reset",
                "read-mem",
                "0x60007054"
            ]
        );
        let _ = fs::remove_dir_all(&d);
    }

    /// A stand-in `espflash` in `dir`: it appends its subcommand to `dir/log`, prints
    /// `dir/info` for `board-info`, and succeeds.
    #[cfg(unix)]
    fn fake_espflash(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("espflash");
        fs::write(
            &p,
            "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$1\" >> \"$d/log\"\n\
             if [ \"$1\" = board-info ]; then cat \"$d/info\"; fi\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    /// What the stand-in ran, one subcommand a line, and forgets it.
    #[cfg(unix)]
    fn ran(dir: &Path) -> Vec<String> {
        let log = fs::read_to_string(dir.join("log")).unwrap_or_default();
        let _ = fs::remove_file(dir.join("log"));
        log.lines().map(str::to_owned).collect()
    }

    /// Over a bridge, every step that writes or erases reads the chip's MAC first and is not run
    /// when another board answers; on the USB-Serial-JTAG port (whose name carries the MAC) the
    /// step runs without that read.
    #[cfg(unix)]
    #[test]
    fn over_a_bridge_every_write_checks_the_chip_first() {
        let d = by_id_dir("recheck");
        let p = link(&d, CP2102, "/dev/null");
        let tools = tmpdir("recheck-tools");
        let program = fake_espflash(&tools);
        let file = tools.join("data.bin");
        fs::write(&file, [0u8; 0x1000]).unwrap();
        let (elf, table) = (tools.join("a.elf"), tools.join("t.csv"));
        let u = uart_port_in(&d, Path::new("/dev"), &p).unwrap();
        let t = Espflash::over_uart_with(&program, "false", u, &XIAO_S3, MAC).unwrap();
        type Step<'a> = (&'a str, Box<dyn Fn(&Espflash) -> Result<()> + 'a>);
        let steps: Vec<Step<'_>> = vec![
            ("write-bin", Box::new(|t| t.write_bin(0x1_0000, &file))),
            ("erase-flash", Box::new(|t| t.erase_flash())),
            (
                "erase-region",
                Box::new(|t| t.erase_region(0x3A_0000, 0x1000)),
            ),
            (
                "erase-region",
                Box::new(|t| t.erase_otadata(0xD000, 0x2000)),
            ),
            (
                "erase-region",
                Box::new(|t| t.erase_blank(0x1_0000, 0x1000)),
            ),
            ("flash", Box::new(|t| t.flash_elf(&elf, &table, "8mb"))),
        ];
        // The same chip: the read, then the step.
        fs::write(tools.join("info"), INFO).unwrap();
        for (sub, step) in &steps {
            step(&t).unwrap();
            assert_eq!(ran(&tools), ["board-info", *sub], "{sub}");
        }
        // Another board on the same port name: refused after the read, the step never runs.
        let other = INFO.replace("02:00:00:ab:cd:ef", "02:00:00:ab:cd:e0");
        fs::write(tools.join("info"), &other).unwrap();
        for (sub, step) in &steps {
            let e = step(&t).unwrap_err().to_string();
            assert!(
                e.contains("now reports MAC 02:00:00:AB:CD:E0, not 02:00:00:AB:CD:EF")
                    && e.contains("not run"),
                "{sub}: {e}"
            );
            assert_eq!(ran(&tools), ["board-info"], "{sub}");
        }
        // Another chip, and an answer that is not understood.
        fs::write(tools.join("info"), INFO.replace("esp32s3", "esp32c3")).unwrap();
        let e = t.write_bin(0x1_0000, &file).unwrap_err().to_string();
        assert!(e.contains("now an ESP32-C3"), "{e}");
        fs::write(tools.join("info"), "garbage\n").unwrap();
        assert!(t.erase_flash().is_err());
        assert_eq!(ran(&tools), ["board-info", "board-info"]);
        // The reads do not check (they change nothing).
        fs::write(tools.join("info"), &other).unwrap();
        t.read_flash(0, 0x1000, &tools.join("out.bin")).unwrap();
        assert_eq!(ran(&tools), ["read-flash"]);
        // On the USB-Serial-JTAG port, the step runs alone.
        let mut jtag = Espflash::with_programs(&program, "false", file.clone(), &XIAO_S3).unwrap();
        jtag.mac = Some(MAC);
        jtag.write_bin(0x1_0000, &file).unwrap();
        assert_eq!(ran(&tools), ["write-bin"]);
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&tools);
    }

    /// A stand-in for both tools in `dir`, for a port that does not name the board. It logs its
    /// command, and prints the chip `dir/mac` for the commands that the real tools print it for;
    /// `dir/swap`, if it is there, names a command during which another board is plugged in: after
    /// connecting for a command that prints nothing, before it for one that does.
    #[cfg(unix)]
    fn fake_tools(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("tool");
        let script = r#"#!/bin/sh
d=$(dirname "$0")
case "$1" in --chip) for sub in "$@"; do case "$sub" in write-mem|read-mac) break;; esac; done;; *) sub=$1;; esac
echo "$sub" >> "$d/log"
if [ "$(cat "$d/swap" 2>/dev/null)" = "$sub" ]; then echo 02:00:00:ab:cd:e0 > "$d/mac"; fi
case "$sub" in
board-info|read-flash|write-bin|flash)
  printf 'Chip type:         esp32s3 (revision v0.2)\nFlash size:        8MB\nMAC address:       %s\n' "$(cat "$d/mac")";;
write-mem|read-mac) printf 'MAC:                %s\n' "$(cat "$d/mac")";;
esac
"#;
        fs::write(&p, script).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    /// The tool as it is on Windows, on the board [`MAC`] at first; `swap` is for [`fake_tools`].
    #[cfg(unix)]
    fn on_unnamed_port(dir: &Path, swap: &str) -> Espflash {
        let tool = fake_tools(dir);
        fs::write(dir.join("mac"), "02:00:00:ab:cd:ef").unwrap();
        fs::write(dir.join("swap"), swap).unwrap();
        let port = dir.join("port");
        fs::write(&port, b"").unwrap();
        let mut t = Espflash::with_programs(&tool, &tool, port, &XIAO_S3).unwrap();
        t.mac = Some(MAC);
        t.port_has_mac = false;
        t
    }

    #[cfg(unix)]
    #[test]
    fn on_a_port_that_does_not_name_the_board_every_step_is_checked_before_and_after() {
        let d = tmpdir("unnamed");
        let file = d.join("data.bin");
        fs::write(&file, [0u8; 0x1000]).unwrap();
        type Step<'a> = (
            &'a str,
            &'a [&'a str],
            Box<dyn Fn(&Espflash) -> Result<()> + 'a>,
        );
        let steps: Vec<Step<'_>> = vec![
            (
                "read-flash",
                &["board-info", "read-flash"],
                Box::new(|t| t.read_flash(0, 0x1000, &d.join("out"))),
            ),
            (
                "write-bin",
                &["board-info", "write-bin"],
                Box::new(|t| t.write_bin(0x1_0000, &file)),
            ),
            (
                "flash",
                &["board-info", "write-mem", "flash"],
                Box::new(|t| t.flash_elf(&file, &file, "8mb")),
            ),
            // An erase prints no MAC: it is read again.
            (
                "erase-flash",
                &["board-info", "erase-flash", "board-info"],
                Box::new(|t| t.erase_flash()),
            ),
            (
                "erase-region",
                &["board-info", "erase-region", "board-info"],
                Box::new(|t| t.erase_region(0x3A_0000, 0x1000)),
            ),
        ];
        for (sub, runs, step) in &steps {
            let t = on_unnamed_port(&d, "");
            step(&t).unwrap();
            assert_eq!(ran(&d), *runs, "{sub}");
            // Another board gets plugged in during the step: reported, whatever the tool says.
            let t = on_unnamed_port(&d, sub);
            let e = step(&t).unwrap_err().to_string();
            assert!(
                e.contains(&format!("after `espflash {sub}`"))
                    && e.contains("MAC 02:00:00:AB:CD:E0, not 02:00:00:AB:CD:EF"),
                "{sub}: {e}"
            );
            // It was there before the step: the step is not run.
            let _ = ran(&d);
            let e = step(&t).unwrap_err().to_string();
            assert!(e.contains("This step was not run"), "{sub}: {e}");
            assert_eq!(ran(&d), ["board-info"], "{sub}");
        }
        // The register write before a flash reaches another board: the flash does not run.
        let t = on_unnamed_port(&d, "write-mem");
        let e = t.flash_elf(&file, &file, "8mb").unwrap_err().to_string();
        assert!(e.contains("after `esptool write-mem`"), "{e}");
        assert_eq!(ran(&d), ["board-info", "write-mem"]);
        // A reset is checked before; after it, the chip is not stopped again.
        let t = on_unnamed_port(&d, "");
        t.hard_reset().unwrap();
        assert_eq!(ran(&d), ["board-info", "write-mem", "reset"]);
        fs::write(d.join("mac"), "02:00:00:ab:cd:e0").unwrap();
        assert!(t.hard_reset().is_err());
        assert_eq!(ran(&d), ["board-info"], "another board is not reset");
        // A board that was reset through another port than the one it is on.
        let moved = |now: &str, opened: &str| {
            let os = OsStr::new;
            port_moved(os(now), os(opened), os("usb-x"))
        };
        assert!(moved("COM8", "COM7"));
        assert!(!moved("COM7", "COM7"));
        assert!(!moved("usb-x", "COM7") && !moved("COM7", "usb-x"), "gone");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn a_backup_of_a_board_that_was_swapped_gets_no_manifest() {
        let d = tmpdir("swapped");
        let out = d.join("backup");
        let t = on_unnamed_port(&d, "read-flash");
        let e = super::super::backup(&t, &XIAO_S3, &MAC, &out, true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("after `espflash read-flash`"), "{e}");
        assert!(!out.exists(), "nothing is kept");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_mac_of_a_session_is_read_from_what_the_tools_print() {
        let mac = |s: &str| session_mac(s.as_bytes());
        assert_eq!(mac(INFO).unwrap(), Some(MAC));
        // esptool: once when it connects, and once more for `read-mac`.
        let line = "MAC:                02:00:00:ab:cd:ef\n";
        let out = format!("Connected to ESP32-S3 on COM7:\n{line}\n{line}Staying in bootloader.\n");
        assert_eq!(mac(&out).unwrap(), Some(MAC));
        assert_eq!(mac("").unwrap(), None);
        assert_eq!(mac("Flash has been erased!\r\n").unwrap(), None);
        assert!(mac("MAC address: garbage\n").is_err());
        assert!(mac(&format!("{INFO}{}", line.replace("ef", "e0"))).is_err());
    }

    #[test]
    fn the_chip_is_read_again_where_the_port_does_not_name_it() {
        assert!(rechecks_chip(Link::UartBridge, true));
        assert!(rechecks_chip(Link::UartBridge, false));
        assert!(!rechecks_chip(Link::UsbJtag, true), "a by-id path");
        assert!(rechecks_chip(Link::UsbJtag, false), "a COMn");
        assert_eq!(platform::TOOL_PORT_HAS_MAC, cfg!(unix));
        // The tool knows which chip it is for.
        let t = Espflash::new(PathBuf::from("x"), &XIAO_S3, MAC).unwrap();
        assert_eq!(t.mac, Some(MAC));
    }

    #[test]
    fn same_chip_wants_an_esp32s3_with_the_mac() {
        let info = parse_board_info(INFO.as_bytes()).unwrap();
        same_chip(&MAC, &info).unwrap();
        let mut other = MAC;
        other[0] ^= 2;
        assert!(
            same_chip(&other, &info)
                .unwrap_err()
                .to_string()
                .contains("now reports MAC")
        );
        let c3 = ChipInfo {
            chip: "ESP32-C3".into(),
            ..info
        };
        assert!(
            same_chip(&MAC, &c3)
                .unwrap_err()
                .to_string()
                .contains("ESP32-C3")
        );
    }

    #[test]
    fn esptool_read_mem_output_is_parsed_strictly() {
        const A: u32 = 0x6000_7054;
        // esptool 5.7.0's output around the value line.
        let ok = "esptool v5.7.0\nConnected to ESP32-S3 on /dev/ttyUSB0:\nChip type:          \
                  ESP32-S3 (QFN56) (revision v0.2)\n\n0x60007054 = 0x00000108\n\nStaying in \
                  bootloader.\n";
        assert_eq!(parse_read_mem(ok.as_bytes(), A).unwrap(), 0x108);
        assert_eq!(
            parse_read_mem(b"0X60007054 = 0xFFFFFFFF\n", A).unwrap(),
            u32::MAX
        );
        for (out, want) in [
            ("", "no value for 0x60007054"),
            ("0x60007058 = 0x00000000\n", "no value"),
            ("0x60007054 = 0x0108\n", "not a 32-bit value"),
            ("0x60007054 = 108\n", "not a 32-bit value"),
            ("0x60007054 = 0x0000010g\n", "not a 32-bit value"),
            (
                "0x60007054 = 0x00000108\n0x60007054 = 0x00000000\n",
                "twice",
            ),
        ] {
            let e = parse_read_mem(out.as_bytes(), A).unwrap_err().to_string();
            assert!(e.contains(want), "{out:?}: {e}");
        }
        let long = vec![b'x'; MAX_INFO + 1];
        assert!(
            parse_read_mem(&long, A)
                .unwrap_err()
                .to_string()
                .contains("more than")
        );
    }
}
