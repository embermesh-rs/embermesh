//! Linux: udev's by-id names, sysfs, `lsblk`, `udisksctl` and `stty`, and Unix owners and modes.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::{
    DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::DriveTools;
use crate::backup::esp32s3::espflash::{CP210X_PREFIX, UartPort, check_bridge_name, clean};
use crate::backup::probe::capture;
use crate::flash::run_bounded;
use crate::image::ExportFormat;
use crate::pick::UsbDev;
use crate::{Error, Result};

/// Where udev names the serial ports by device.
pub const SERIAL_DIR: &str = "/dev/serial/by-id";
/// Where udev names the drives by device.
const DISK_DIR: &str = "/dev/disk/by-id";
/// Where the kernel lists the USB devices.
const SYSFS_USB: &str = "/sys/bus/usb/devices";
/// What a `--port` value looks like, for messages.
pub const PORT_HINT: &str = "/dev/serial/by-id/usb-Silicon_Labs_CP210x_...";
/// Where the user finds the MAC of an ESP32-S3 board, for messages.
pub const MAC_HINT: &str = "as in its /dev/serial/by-id name";
/// Printed after the usage text.
pub const USAGE_NOTE: &str = "";
/// Seconds for `lsblk` and `udisksctl` with [`DriveTools::Timed`].
const TOOL_S: u64 = 30;
/// Linux `O_NOFOLLOW`, `O_NONBLOCK`: a symlink on the drive is refused, and opening a device or a
/// pipe the drive offers does not block.
const O_NOFOLLOW: i32 = 0o400000;
const O_NONBLOCK: i32 = 0o4000;
/// Linux `O_NOCTTY`: the opened port does not become the controlling terminal.
const O_NOCTTY: i32 = 0o400;

// ---------------------------------------------------------------------------------------------
// Finding ports and drives

/// The names in the directory `dir` that are UTF-8; none if it cannot be read.
fn names(dir: &str) -> Vec<String> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// The by-id names of the serial ports.
pub fn serial_names() -> Vec<String> {
    names(SERIAL_DIR)
}

/// The by-id names of the drives.
pub fn disk_names() -> Vec<String> {
    names(DISK_DIR)
}

/// The port called `name`.
pub fn serial_path(name: &str) -> PathBuf {
    Path::new(SERIAL_DIR).join(name)
}

/// The drive called `name`.
pub fn disk_path(name: &str) -> PathBuf {
    Path::new(DISK_DIR).join(name)
}

/// The port called `name`, for messages.
pub fn serial_label(name: &str) -> String {
    format!("{SERIAL_DIR}/{name}")
}

/// The drive called `name`, for messages.
pub fn disk_label(name: &str) -> String {
    format!("{DISK_DIR}/{name}")
}

/// Whether the port or drive is there now.
pub fn present(path: &Path) -> bool {
    path.exists()
}

/// The USB devices, for the board picker.
pub fn usb_devices() -> Vec<UsbDev> {
    read_usb(Path::new(SYSFS_USB))
}

/// Reads the USB devices under `dir` (sysfs layout). An entry that cannot be read is skipped.
fn read_usb(dir: &Path) -> Vec<UsbDev> {
    let text = |p: &Path| {
        fs::read_to_string(p)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    let hex = |p: &Path| u16::from_str_radix(&text(p), 16).ok();
    let mut devs: Vec<(String, UsbDev)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let e = e.ok()?;
            let name = e.file_name().into_string().ok()?;
            // Interfaces (`1-2:1.0`) have no ids of their own.
            if name.contains(':') {
                return None;
            }
            let p = e.path();
            Some((
                name,
                UsbDev {
                    vid: hex(&p.join("idVendor"))?,
                    pid: hex(&p.join("idProduct"))?,
                    manufacturer: text(&p.join("manufacturer")),
                    product: text(&p.join("product")),
                    serial: text(&p.join("serial")),
                },
            ))
        })
        .collect();
    devs.sort_by(|a, b| a.0.cmp(&b.0));
    devs.into_iter().map(|(_, d)| d).collect()
}

/// Every name in the serial by-id directory, one that is not UTF-8 included (made printable), so
/// that a name that mentions a board's MAC always counts.
pub fn all_serial_names() -> Vec<String> {
    all_names_in(Path::new(SERIAL_DIR))
}

/// [`all_serial_names`] of the by-id directory `dir`.
pub fn all_names_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

/// The port called `name`, checked to be a serial device.
///
/// # Errors
///
/// It is gone or leads to something else.
pub fn serial_device(name: &str) -> Result<PathBuf> {
    serial_device_in(Path::new(SERIAL_DIR), name)
}

/// [`serial_device`] in the by-id directory `dir`.
pub fn serial_device_in(dir: &Path, name: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    let meta = fs::metadata(&path).map_err(|e| Error::from(format!("{}: {e}", path.display())))?;
    if !meta.file_type().is_char_device() {
        return Err(Error::from(format!(
            "{} is not a serial device; refusing",
            path.display()
        )));
    }
    Ok(path)
}

/// Whether [`tool_port`] of an ESP32-S3's own USB port names the board: here the by-id path carries
/// its MAC.
pub const TOOL_PORT_HAS_MAC: bool = true;

/// How `espflash` and `esptool` are told to open `port`.
pub fn tool_port(port: &Path) -> OsString {
    port.as_os_str().to_owned()
}

/// The device `port` leads to now, to compare with [`UartPort::device`].
pub fn port_device(port: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(port)
}

/// Checks a `--port` for a board behind a CP210x USB-UART bridge. See [`uart_port_in`].
///
/// # Errors
///
/// See [`uart_port_in`].
pub fn uart_port(port: &Path) -> Result<UartPort> {
    uart_port_in(Path::new(SERIAL_DIR), Path::new("/dev"), port)
}

/// Checks `port` against the by-id directory `by_id`, with devices under `dev`: it must be an
/// entry of `by_id` itself (an absolute path, no `.` or `..`), with the by-id name of a CP210x
/// bridge (not of an ESP32-S3's own USB-Serial-JTAG port), a symlink that exists and leads to a
/// character device under `dev`. Only `port` is looked at: no other port is listed or opened.
///
/// # Errors
///
/// Any of those is not so. Nothing has been opened then.
pub fn uart_port_in(by_id: &Path, dev: &Path, port: &Path) -> Result<UartPort> {
    let shown = clean(&port.to_string_lossy(), 200);
    // Byte for byte `<by_id>/<name>`: no `.`, `..`, doubled or trailing `/`.
    let under = port
        .file_name()
        .is_some_and(|n| by_id.join(n).as_os_str() == port.as_os_str());
    if !under {
        return Err(Error::from(format!(
            "--port `{shown}` is not an entry of {}: give the bridge's by-id path, \
             {}/{CP210X_PREFIX}x_...",
            by_id.display(),
            by_id.display()
        )));
    }
    let name = port
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::from(format!("--port `{shown}`: the name is not text")))?;
    check_bridge_name(&shown, name)?;
    let meta = fs::symlink_metadata(port)
        .map_err(|e| Error::from(format!("--port {shown}: {e}; is the board plugged in?")))?;
    if !meta.file_type().is_symlink() {
        return Err(Error::from(format!(
            "--port {shown} is not a symlink, as udev makes them; refusing"
        )));
    }
    let device = fs::canonicalize(port)
        .map_err(|e| Error::from(format!("--port {shown}: {e}; is the board plugged in?")))?;
    if !device.starts_with(dev) {
        return Err(Error::from(format!(
            "--port {shown} leads to {}, outside {}; refusing",
            clean(&device.to_string_lossy(), 120),
            dev.display()
        )));
    }
    let is_char = fs::metadata(&device)
        .map(|m| m.file_type().is_char_device())
        .unwrap_or(false);
    if !is_char {
        return Err(Error::from(format!(
            "--port {shown} leads to {}, which is not a serial device; refusing",
            clean(&device.to_string_lossy(), 120)
        )));
    }
    Ok(UartPort {
        by_id: port.to_path_buf(),
        device,
    })
}

// ---------------------------------------------------------------------------------------------
// The UF2 drive

/// The UF2 drive of one board: the block device its by-id name led to when it was opened.
#[derive(Debug, Clone)]
pub struct Drive {
    by_id: PathBuf,
    dev: PathBuf,
    tools: DriveTools,
}

impl Drive {
    /// Looks up the drive at `path` (from [`disk_path`]).
    ///
    /// # Errors
    ///
    /// It is not there.
    pub fn open(path: &Path, tools: DriveTools) -> Result<Drive> {
        let dev = fs::canonicalize(path).map_err(|e| match tools {
            DriveTools::Plain => Error::from(e),
            DriveTools::Timed => Error::from(format!("the UF2 drive is not there: {e}")),
        })?;
        Ok(Drive {
            by_id: path.to_path_buf(),
            dev,
            tools,
        })
    }

    fn run(&self, cmd: &mut Command) -> Result<String> {
        match self.tools {
            DriveTools::Plain => output(cmd),
            DriveTools::Timed => {
                capture(cmd, TOOL_S).map(|out| String::from_utf8_lossy(&out).into_owned())
            }
        }
    }

    fn lsblk(&self, column: &str) -> Result<String> {
        self.run(Command::new("lsblk").args(["-rno", column]).arg(&self.dev))
    }

    /// The serial number the drive reports, one line for each block device of it.
    ///
    /// # Errors
    ///
    /// `lsblk` fails.
    pub fn serial(&self) -> Result<String> {
        self.lsblk("SERIAL")
    }

    /// The mount point of the drive, mounting it first if needed.
    ///
    /// # Errors
    ///
    /// The drive is not FAT ([`DriveTools::Timed`]), or cannot be mounted.
    pub fn mount(&self) -> Result<PathBuf> {
        // The bootloader's drive is FAT. Anything else is not it, and is not mounted or read.
        if self.tools == DriveTools::Timed && !is_vfat(&self.lsblk("FSTYPE")?) {
            return Err(Error::from(
                "the drive is not a FAT volume: not reading it (is it a UF2 bootloader?)",
            ));
        }
        let find = || -> Result<Option<String>> {
            Ok(self
                .lsblk("MOUNTPOINT")?
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(unescape))
        };
        if let Some(m) = find()? {
            return Ok(PathBuf::from(m));
        }
        self.run(
            Command::new("udisksctl")
                .args(["mount", "--no-user-interaction", "-b"])
                .arg(&self.dev),
        )?;
        find()?
            .map(PathBuf::from)
            .ok_or_else(|| Error::from("the drive is not mounted after udisksctl mount"))
    }

    /// `path`, below what [`Drive::mount`] gave, for messages.
    pub fn shown(&self, path: &Path) -> String {
        path.display().to_string()
    }

    /// Checks right before a write that `mount` is still this drive. Nothing to do here: a mount
    /// point keeps its device while it is mounted.
    ///
    /// # Errors
    ///
    /// None on Linux.
    pub fn recheck(&self, _mount: &Path) -> Result<()> {
        Ok(())
    }

    /// Checks that a file just made below `mount` is on this drive. Nothing to do here: see
    /// [`Drive::recheck`].
    ///
    /// # Errors
    ///
    /// None on Linux.
    pub fn check_file(&self, _file: &File, _mount: &Path) -> Result<()> {
        Ok(())
    }

    /// Checks that a file just opened below `mount` for reading is on this drive. Nothing to do
    /// here: see [`Drive::recheck`].
    ///
    /// # Errors
    ///
    /// None on Linux.
    pub fn check_read(&self, _file: &File, _mount: &Path) -> Result<()> {
        Ok(())
    }

    /// Opens the file `path`, below `mount`, for reading.
    ///
    /// # Errors
    ///
    /// It cannot be opened.
    pub fn open_file(&self, path: &Path, _mount: &Path) -> Result<File> {
        Ok(File::open(path)?)
    }

    /// Prepares the copy of the UF2 file `from` to `to`, below `mount`. [`DriveCopy::finish`]
    /// makes it.
    ///
    /// # Errors
    ///
    /// None on Linux.
    pub fn start_copy(&self, from: &Path, _mount: &Path, to: &Path) -> Result<DriveCopy> {
        Ok(DriveCopy {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        })
    }

    /// Whether the drive has gone.
    pub fn left(&self) -> bool {
        !self.by_id.exists()
    }

    /// Whether the drive has gone, asked after a write to it failed.
    pub fn left_after_error(&self) -> bool {
        self.left()
    }

    /// Whether the port called `name` is the bootloader's own, not the firmware's. Never said
    /// here.
    pub fn has_port(&self, _name: &str) -> bool {
        false
    }
}

/// A copy to the drive, ready to be made.
#[derive(Debug)]
pub struct DriveCopy {
    from: PathBuf,
    to: PathBuf,
}

impl DriveCopy {
    /// Copies the file.
    pub fn finish(self) -> io::Result<()> {
        fs::copy(self.from, self.to).map(drop)
    }
}

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(Error::from(format!(
            "{:?} failed: {}",
            cmd.get_program(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether `lsblk -no FSTYPE` output names a FAT drive, the only file system the bootloader has.
fn is_vfat(lsblk_out: &str) -> bool {
    let mut lines = lsblk_out.lines().map(str::trim).filter(|l| !l.is_empty());
    lines.next() == Some("vfat") && lines.all(|l| l == "vfat")
}

/// Undoes the escapes of `lsblk -r`: `\xHH` (a space is `\x20`); `\NNN` octal is accepted too.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        let decoded = if b[i] == b'\\' {
            let hex = (b.get(i + 1) == Some(&b'x'))
                .then(|| s.get(i + 2..i + 4))
                .flatten()
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            let oct = s
                .get(i + 1..i + 4)
                .filter(|o| o.bytes().all(|c| (b'0'..=b'7').contains(&c)))
                .and_then(|o| u8::from_str_radix(o, 8).ok());
            hex.map(|v| (v, 4)).or(oct.map(|v| (v, 4)))
        } else {
            None
        };
        if let Some((v, len)) = decoded {
            out.push(v);
            i += len;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------------------------
// Serial ports

/// Touches `port` at 1200 baud, which sends the firmware into its bootloader.
///
/// # Errors
///
/// `stty` fails or takes too long.
pub fn touch_1200(port: &Path) -> Result<()> {
    run_bounded(Command::new("stty").arg("-F").arg(port).arg("1200"), 5)
}

/// An open serial port. Reads and writes never block: with nothing to do they fail with
/// [`io::ErrorKind::WouldBlock`].
pub type SerialPort = File;

/// Sets `path` raw at 115200 (a CDC port ignores the rate) and opens it non-blocking.
///
/// # Errors
///
/// `stty` fails or takes too long, or the port cannot be opened.
pub fn open_serial(path: &Path) -> Result<SerialPort> {
    run_bounded(
        Command::new("stty")
            .arg("-F")
            .arg(path)
            .args(["115200", "raw", "-echo", "-hupcl"]),
        5,
    )
    .map_err(|e| Error::from(format!("cannot set up {}: {e}", path.display())))?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NONBLOCK | O_NOCTTY)
        .open(path)
        .map_err(|e| Error::from(format!("cannot open {}: {e}", path.display())))
}

// ---------------------------------------------------------------------------------------------
// Files

/// The absolute path of `path`, with every symlink resolved.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

/// Opens a file for reading that may be on a drive the board controls: a symlink is refused, and
/// a device or pipe does not block.
pub fn open_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
}

/// Creates the new file `path` for writing; a symlink is never followed.
pub fn create_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

/// Opens the regular file `path` for reading; a symlink is refused, and the opened file must be
/// the one that was checked.
///
/// # Errors
///
/// As said, or the file cannot be opened.
pub fn open_regular(path: &Path) -> Result<File> {
    let cannot =
        |e: &dyn std::fmt::Display| Error::from(format!("cannot open {}: {e}", path.display()));
    let link = fs::symlink_metadata(path).map_err(|e| cannot(&e))?;
    if link.file_type().is_symlink() {
        return Err(cannot(&"is a symlink"));
    }
    let f = File::open(path).map_err(|e| cannot(&e))?;
    let meta = f.metadata().map_err(|e| cannot(&e))?;
    if !meta.is_file() {
        return Err(Error::from(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    if (meta.dev(), meta.ino()) != (link.dev(), link.ino()) {
        return Err(cannot(&"changed while opening"));
    }
    Ok(f)
}

/// Creates the new directory `path` that only the user can enter (mode 700).
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)
}

/// Creates `path` and its missing parents, each as [`create_private_dir`]. A directory that is
/// there already is left as it is.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// A private directory that is in use. Nothing is held here: it stands for the open handle that
/// Windows needs.
#[derive(Debug)]
pub struct DirGuard;

impl DirGuard {
    /// Checks that `path` leads to the directory. Nothing to do here.
    ///
    /// # Errors
    ///
    /// None on Linux.
    pub fn check(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Lets the directory go, so that it can be renamed or removed.
    pub fn release(self) {}
}

/// The same as [`create_private_dir`], for a directory that stays in use.
pub fn create_held_dir(path: &Path) -> io::Result<DirGuard> {
    create_private_dir(path).map(|()| DirGuard)
}

/// Closes the existing directory `path` to everyone but the user (mode 700).
pub fn make_private(path: &Path) -> io::Result<DirGuard> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map(|()| DirGuard)
}

/// Creates the new file `path` for a secret: only the user can read it (mode 600).
pub fn create_private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Creates the new file `path` for encrypted data. The same as [`create_private_file`] here.
pub fn create_sealed_file(path: &Path) -> io::Result<File> {
    create_private_file(path)
}

/// The user id this process runs as: the owner of `/proc/self`.
pub fn current_uid() -> Option<u32> {
    fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// Where the working directory of `espflash` may go, best first: places whose parents are yours.
pub fn tool_dir_bases() -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Some(x) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && x.is_absolute()
    {
        bases.push(x);
    }
    bases.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../target"));
    bases
}

/// Creates the directory `dir`, in which the working directories of `espflash` are made.
pub fn create_tool_dir(dir: &Path) -> io::Result<()> {
    create_private_dir_all(dir)
}

/// Whether the environment variable `name` starts with `prefix`.
pub fn env_has_prefix(name: &str, prefix: &str) -> bool {
    name.starts_with(prefix)
}

/// Runs `cleanup` when the console window is closed. Nothing to do here: that comes as a signal.
///
/// # Errors
///
/// None on Linux.
pub fn on_session_end(_cleanup: fn()) -> io::Result<()> {
    Ok(())
}

/// Checks that every directory from `dir` up is the user's or root's and not writable by
/// everyone, and holds none of `configs` that someone else owns.
///
/// # Errors
///
/// A directory of the chain is not safe, or a config file of someone else is in it.
pub fn check_tool_dir(dir: &Path, configs: &[&str]) -> Result<()> {
    let uid = current_uid().ok_or("cannot tell which user this is")?;
    check_chain_as(dir, configs, uid, uid)
}

/// [`check_tool_dir`] with the owner of the directories (`uid`) and of the config files given.
pub fn check_chain_as(cwd: &Path, configs: &[&str], uid: u32, file_uid: u32) -> Result<()> {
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
        for name in configs {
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

// ---------------------------------------------------------------------------------------------
// The OTA signing key

/// Whether signing keys can be kept in files here: always on Linux.
///
/// # Errors
///
/// None on Linux.
pub fn key_files_supported() -> Result<()> {
    Ok(())
}

/// Checks a signing key file, named `shown`: a regular file with one link, of the current user,
/// that group and others cannot access at all.
///
/// # Errors
///
/// As said.
pub fn check_key_file(shown: &dyn std::fmt::Display, meta: &Metadata) -> Result<()> {
    if !meta.is_file() {
        return Err(Error::from(format!("{shown} is not a regular file")));
    }
    if meta.nlink() != 1 {
        return Err(Error::from(format!(
            "{shown} has other hard links; keep the key in a single file"
        )));
    }
    if !is_mine(meta) {
        return Err(Error::from(format!("{shown} is not your file")));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(Error::from(format!(
            "{shown} is open to group or others (mode {:03o}): `chmod 600` it, and treat the \
             key as exposed if others could read it",
            meta.mode() & 0o777
        )));
    }
    Ok(())
}

/// Whether the file or directory is the current user's.
pub fn is_mine(meta: &Metadata) -> bool {
    Some(meta.uid()) == current_uid()
}

/// Whether the file or directory is the current user's and closed to everyone else.
pub fn is_mine_alone(meta: &Metadata) -> bool {
    is_mine(meta) && meta.mode() & 0o077 == 0
}

/// Fills `buf` from the kernel's random source.
///
/// # Errors
///
/// The source cannot be read.
pub fn random(buf: &mut [u8]) -> Result<()> {
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .map_err(|e| Error::from(format!("/dev/urandom: {e}")))
}

/// An unbuffered handle on standard input: the buffer of `io::stdin()` would keep a copy of a key
/// that is never wiped.
pub fn stdin_file() -> io::Result<File> {
    io::stdin().as_fd().try_clone_to_owned().map(File::from)
}

// ---------------------------------------------------------------------------------------------
// Build tools

/// What to do when the Espressif toolchain is missing.
pub const ESP_HELP: &str = "install the Espressif toolchain with `espup install --toolchain-version 1.97.0.0`, \
     then `source ~/export-esp.sh` (or leave it: xtask reads that file); `build all --no-esp` \
     skips the ESP32-S3 images";
/// The file `espup` writes in the home directory.
pub const EXPORT_FILE: &str = "export-esp.sh";
/// The language of [`EXPORT_FILE`].
pub const EXPORT_FORMAT: ExportFormat = ExportFormat::Sh;

/// Opens [`EXPORT_FILE`], a regular file (not a symlink) of the current user that group and others
/// cannot write. `meta` is of the path itself.
///
/// # Errors
///
/// It is not that, or it cannot be opened.
pub fn open_export_file(path: &Path, meta: &Metadata) -> Result<File> {
    if !meta.file_type().is_file() || !is_mine(meta) || meta.mode() & 0o022 != 0 {
        return Err(Error::from(format!(
            "{} is not a regular file of yours that only you can write; not reading it. Fix its \
             owner and mode, or `source` it before running xtask",
            path.display()
        )));
    }
    File::open(path).map_err(|e| Error::from(format!("{}: {e}", path.display())))
}

/// The home directory.
pub fn home_dir() -> Option<OsString> {
    std::env::var_os("HOME")
}

/// The file name of the program `name`.
pub fn exe_name(name: &str) -> String {
    name.to_owned()
}

/// A Python 3 to run a script with.
///
/// # Errors
///
/// None on Linux: a missing `python3` shows when it is run.
pub fn python() -> Result<Command> {
    Ok(Command::new("python3"))
}

/// The `PATH` the builds start from, if it must differ from this process's.
pub fn build_path() -> Option<OsString> {
    None
}

/// The variables that select the C compiler of the `fw-nrf` build, if `.cargo/config.toml` does
/// not (`llvm_bin`: the LLVM tools of the pinned toolchain).
///
/// # Errors
///
/// None on Linux.
pub fn c_compiler_env(_root: &Path, _llvm_bin: &Path) -> Result<Vec<(String, OsString)>> {
    Ok(Vec::new())
}

/// A directory of `PATH` as text to look for a part in.
pub fn path_key(dir: &Path) -> String {
    dir.to_string_lossy().into_owned()
}

/// For the tests: whether `path` is a directory of mode 700 or a file of mode 600.
#[cfg(test)]
pub fn is_private(path: &Path) -> bool {
    let m = fs::metadata(path).unwrap();
    m.mode() & 0o777 == if m.is_dir() { 0o700 } else { 0o600 }
}

/// For the tests: makes `link` a symlink to the file `to`; always `true` here.
#[cfg(test)]
pub fn try_symlink(to: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(to, link).unwrap();
    true
}

/// For the tests: a command that does nothing for `secs` seconds.
#[cfg(test)]
pub fn sleep_command(secs: u32) -> Command {
    let mut c = Command::new("sleep");
    c.arg(secs.to_string());
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_fat_drive_is_read() {
        assert!(is_vfat("vfat\n"));
        assert!(is_vfat("vfat\nvfat\n"));
        for bad in ["", "\n", "ext4\n", "vfat\next4\n", "iso9660\n", "exfat\n"] {
            assert!(!is_vfat(bad), "{bad:?}");
        }
    }

    #[test]
    fn mount_escapes() {
        assert_eq!(unescape("/run/media/me/UF2BOOT"), "/run/media/me/UF2BOOT");
        assert_eq!(unescape(r"/run/media/a\x20b"), "/run/media/a b");
        assert_eq!(unescape(r"/m/a\040b"), "/m/a b");
        assert_eq!(unescape(r"/m/caf\xc3\xa9"), "/m/caf\u{e9}");
        assert_eq!(unescape(r"trail\"), r"trail\");
        assert_eq!(unescape(r"\xZZ\x2"), r"\xZZ\x2");
        assert_eq!(unescape(r"\089"), r"\089");
    }

    #[test]
    fn sysfs_is_read_per_device() {
        let d = std::env::temp_dir().join(format!("xtask-pick-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let dev = d.join("1-2");
        fs::create_dir_all(&dev).unwrap();
        fs::create_dir_all(d.join("1-2:1.0")).unwrap();
        fs::create_dir_all(d.join("usb1")).unwrap();
        for (f, v) in [
            ("idVendor", "2fe3\n"),
            ("idProduct", "0006\n"),
            ("manufacturer", "EmberMesh\n"),
            ("product", "EmberMesh Companion\n"),
            ("serial", "0123456789ABCDEF\n"),
        ] {
            fs::write(dev.join(f), v).unwrap();
        }
        // An interface directory with ids is skipped; a directory without ids is too.
        fs::write(d.join("1-2:1.0/idVendor"), "2fe3\n").unwrap();
        let got = read_usb(&d);
        let want = UsbDev {
            vid: 0x2FE3,
            pid: 6,
            manufacturer: "EmberMesh".into(),
            product: "EmberMesh Companion".into(),
            serial: "0123456789ABCDEF".into(),
        };
        assert_eq!(got, [want]);
        assert!(read_usb(&d.join("missing")).is_empty());
        fs::remove_dir_all(&d).unwrap();
    }
}
