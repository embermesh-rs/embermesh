//! Windows: ports and drives from the device tree, the COM port calls, and private files by ACL.
//!
//! The calls into Windows are in the submodules, each in a small safe function: [`device`] (what
//! is plugged in), [`serial`] (COM ports), [`acl`] (who may open a file) and [`console`] (the end
//! of the session).

mod acl;
mod console;
mod device;
mod serial;

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsHandle;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

use super::names::{com_name, has_left, strip_ci, strip_verbatim};
use super::{DriveTools, bounded};
use crate::backup::esp32s3::espflash::UartPort;
use crate::image::ExportFormat;
use crate::pick::UsbDev;
use crate::{Error, Result};

pub use console::on_session_end;
pub use serial::SerialPort;

/// Where the by-id names come from, for messages.
pub const SERIAL_DIR: &str = "the USB serial ports";
/// What a `--port` value looks like, for messages.
pub const PORT_HINT: &str = "COMn";
/// Where the user finds the MAC of an ESP32-S3 board, for messages.
pub const MAC_HINT: &str = "as `espflash board-info` prints it";
/// Printed after the usage text.
pub const USAGE_NOTE: &str = "\nOn Windows, --port is the bridge's port as COMn (Device Manager \
     shows it). It must be a CP210x.\nsign --key-file, sign-manifest --key-file and ota-keygen work \
     on Linux only; --key-stdin works here.\n";
/// Seconds for a port to open or take its settings.
const PORT_S: u64 = 5;
/// How long a drive may still be listed after a write to it failed because the board reset.
const LEAVE: Duration = Duration::from_secs(3);
/// How long a drive that has just appeared may be not ready to be read.
const READY: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------------------------
// Finding ports and drives

/// The by-id names of the serial ports. A name two devices share is there twice.
pub fn serial_names() -> Vec<String> {
    device::ports().serial_names()
}

/// The same as [`serial_names`]: every name is made here and is text.
pub fn all_serial_names() -> Vec<String> {
    serial_names()
}

/// The by-id names of the drives.
pub fn disk_names() -> Vec<String> {
    device::volumes().disk_names()
}

/// The port called `name`: the name itself, looked up at every use.
pub fn serial_path(name: &str) -> PathBuf {
    PathBuf::from(name)
}

/// The drive called `name`: the name itself, looked up at every use.
pub fn disk_path(name: &str) -> PathBuf {
    PathBuf::from(name)
}

/// The port called `name`, for messages: with its COM port, if it is there.
pub fn serial_label(name: &str) -> String {
    match device::ports().port(name) {
        Ok(p) => format!("{} ({name})", p.com),
        Err(_) => name.to_owned(),
    }
}

/// The drive called `name`, for messages: with its drive letter, if it is there.
pub fn disk_label(name: &str) -> String {
    match device::volumes().volume(name) {
        Ok(v) => format!("{} ({name})", v.root),
        Err(_) => name.to_owned(),
    }
}

/// Whether the port or drive (from [`serial_path`] or [`disk_path`]) is there now.
pub fn present(path: &Path) -> bool {
    let Some(name) = path.to_str() else {
        return false;
    };
    let is = |n: &String| n.eq_ignore_ascii_case(name);
    serial_names().iter().any(is) || disk_names().iter().any(is)
}

/// The USB devices, for the board picker.
pub fn usb_devices() -> Vec<UsbDev> {
    device::usb().usb_devices()
}

/// The `COMn` that the port called `path` is on now.
fn com_of(path: &Path) -> Result<String> {
    let name = path.to_str().ok_or("the port name is not text")?;
    device::ports().port(name).map(|p| p.com.clone())
}

/// The port called `name`, checked to be there once.
///
/// # Errors
///
/// It is gone, or two devices have the name.
pub fn serial_device(name: &str) -> Result<PathBuf> {
    let path = serial_path(name);
    com_of(&path)?;
    Ok(path)
}

/// Whether [`tool_port`] of an ESP32-S3's own USB port names the board: a `COMn` does not.
pub const TOOL_PORT_HAS_MAC: bool = false;

/// How `espflash` and `esptool` are told to open `port`: the `COMn` it is on now. A port that is
/// not there keeps its by-id name, which the tools cannot open.
pub fn tool_port(port: &Path) -> OsString {
    match port.to_str().and_then(com_name) {
        Some(com) => com.into(),
        None => com_of(port).map_or_else(|_| port.as_os_str().to_owned(), OsString::from),
    }
}

/// The identity of the device on the bridge port `port` (`COMn`) now, to compare with
/// [`UartPort::device`].
pub fn port_device(port: &Path) -> io::Result<PathBuf> {
    port.to_str()
        .and_then(com_name)
        .and_then(|com| device::ports().identity(&com))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such port"))
}

/// Checks a `--port` for a board behind a CP210x USB-UART bridge: a present `COMn` that is one.
/// Nothing is opened.
///
/// # Errors
///
/// It is anything else.
pub fn uart_port(port: &Path) -> Result<UartPort> {
    let (com, device) = device::ports().bridge(&port.to_string_lossy())?;
    Ok(UartPort {
        by_id: com.into(),
        device,
    })
}

// ---------------------------------------------------------------------------------------------
// The UF2 drive

/// Runs `f` again until it succeeds; after `limit` its last error stands.
fn retry<T>(limit: Duration, mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let end = Instant::now() + limit;
    loop {
        match f() {
            Err(_) if Instant::now() < end => sleep(Duration::from_millis(100)),
            r => return r,
        }
    }
}

/// The UF2 drive of one board, by the path of the volume that was on the board when it was opened
/// (`\\?\Volume{<guid>}\`). A drive letter can go to another drive at any time; this path cannot, so
/// every file of the drive is reached through it.
#[derive(Debug, Clone)]
pub struct Drive {
    name: String,
    /// The drive letter it had when it was opened, for messages.
    root: String,
    volume: String,
    serial: String,
    /// The instance id of the bootloader's USB device.
    device: String,
}

impl Drive {
    /// Looks up the drive at `path` (from [`disk_path`]).
    ///
    /// # Errors
    ///
    /// It is not there, or two drives have its name.
    pub fn open(path: &Path, _tools: DriveTools) -> Result<Drive> {
        let name = path.to_str().ok_or("the drive name is not text")?;
        let sys = device::volumes();
        let v = sys
            .volume(name)
            .map_err(|e| Error::from(format!("the UF2 drive is not there: {e}")))?;
        Ok(Drive {
            name: name.to_owned(),
            root: v.root.clone(),
            volume: v.path.clone(),
            serial: v.serial().unwrap_or_default(),
            device: v
                .device()
                .ok_or("the UF2 drive is not on a USB device")?
                .to_owned(),
        })
    }

    /// The serial number of the USB device that the volume is on now.
    ///
    /// # Errors
    ///
    /// No USB drive is there any more.
    pub fn serial(&self) -> Result<String> {
        device::volumes()
            .volume_at(&self.volume)
            .and_then(super::names::Volume::serial)
            .ok_or_else(|| Error::from(format!("the UF2 drive {} is gone", self.root)))
    }

    /// The root of the drive, as the path of its volume. Windows has mounted it already.
    ///
    /// # Errors
    ///
    /// It cannot be read, it is not a FAT volume, the only kind the bootloader has, or it is no
    /// longer the board's.
    pub fn mount(&self) -> Result<PathBuf> {
        let root = PathBuf::from(&self.volume);
        self.recheck(&root)?;
        // Windows says `FAT` for FAT12 and FAT16.
        let fs = retry(READY, || device::file_system(&self.volume))
            .map_err(|e| Error::from(format!("cannot read the UF2 drive {}: {e}", self.root)))?;
        if !matches!(fs.as_str(), "FAT" | "FAT32") {
            return Err(Error::from(
                "the drive is not a FAT volume: not reading it (is it a UF2 bootloader?)",
            ));
        }
        Ok(root)
    }

    /// `path`, below what [`Drive::mount`] gave, for messages: with the drive letter.
    pub fn shown(&self, path: &Path) -> String {
        match path.strip_prefix(&self.volume) {
            Ok(below) => format!("{}{}", self.root, below.display()),
            Err(_) => path.display().to_string(),
        }
    }

    /// Whether `mount` is the volume of this drive and still on the board.
    fn still_there(&self, mount: &Path) -> Result<()> {
        let sys = device::volumes();
        let v = sys.volume(&self.name)?;
        if Path::new(&v.path) != mount || v.serial().as_deref() != Some(self.serial.as_str()) {
            return Err(Error::from(format!(
                "{} is no longer the UF2 drive {}",
                self.root, self.name
            )));
        }
        Ok(())
    }

    /// Whether the open `file` is on this drive, and the drive still on the board.
    fn holds(&self, file: &File, mount: &Path) -> Result<()> {
        let same = device::on_same_disk(file, &self.volume)
            .map_err(|e| Error::from(format!("cannot tell which drive the file is on ({e})")))?;
        if !same {
            return Err(Error::from(format!(
                "the file is on another drive than {}",
                self.root
            )));
        }
        self.still_there(mount)
    }

    /// Checks right before a write that `mount` is still this drive.
    ///
    /// # Errors
    ///
    /// It is not.
    pub fn recheck(&self, mount: &Path) -> Result<()> {
        self.still_there(mount)
            .map_err(|e| Error::from(format!("{e}; nothing was written")))
    }

    /// Checks that `file`, just made below `mount` and still empty, is on this drive.
    ///
    /// # Errors
    ///
    /// It is not, or Windows does not say.
    pub fn check_file(&self, file: &File, mount: &Path) -> Result<()> {
        self.holds(file, mount)
            .map_err(|e| Error::from(format!("{e}; nothing was written")))
    }

    /// Checks that `file`, just opened below `mount` for reading, is on this drive.
    ///
    /// # Errors
    ///
    /// It is not, or Windows does not say.
    pub fn check_read(&self, file: &File, mount: &Path) -> Result<()> {
        self.holds(file, mount)
    }

    /// Opens the file `path`, below `mount`, for reading: a regular file on this drive, and no
    /// link.
    ///
    /// # Errors
    ///
    /// It is anything else, or cannot be opened.
    pub fn open_file(&self, path: &Path, mount: &Path) -> Result<File> {
        let f = open_nofollow(path)?;
        if !f.metadata()?.is_file() {
            return Err(Error::from("not a regular file"));
        }
        self.check_read(&f, mount)?;
        Ok(f)
    }

    /// Reads the UF2 file `from` and opens `to`, below `mount`, on the drive for it, checked to be
    /// on this drive. [`DriveCopy::finish`] writes it.
    ///
    /// # Errors
    ///
    /// Any of that fails: nothing was written.
    pub fn start_copy(&self, from: &Path, mount: &Path, to: &Path) -> Result<DriveCopy> {
        // Read first: `from` can be slow, and the check must be right before the write.
        let data = fs::read(from)
            .map_err(|e| Error::from(format!("cannot read {}: {e}", from.display())))?;
        self.recheck(mount)?;
        let cannot = |e: io::Error| {
            Error::from(format!(
                "cannot open {}: {e}; nothing was written",
                self.shown(to)
            ))
        };
        // Not cut to nothing before it is known to be on the right drive.
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(to)
            .map_err(cannot)?;
        self.check_file(&file, mount)?;
        file.set_len(0).map_err(cannot)?;
        Ok(DriveCopy { file, data })
    }

    /// Whether the bootloader has gone: its USB device is no longer there. A drive letter that is
    /// missing (ejected, or a query about it failed) is not enough, nor is a failed query.
    pub fn left(&self) -> bool {
        has_left(&device::usb_ids(), &self.device)
    }

    /// Whether the bootloader has gone, asked after a write to the drive failed. The error can
    /// come a moment before Windows takes the device off its list.
    pub fn left_after_error(&self) -> bool {
        let end = Instant::now() + LEAVE;
        while !self.left() {
            if Instant::now() >= end {
                return false;
            }
            sleep(Duration::from_millis(100));
        }
        true
    }

    /// Whether the port called `name` is the bootloader's own, not the firmware's. One that
    /// cannot be looked up counts as the bootloader's: it does not prove that the firmware runs.
    pub fn has_port(&self, name: &str) -> bool {
        device::ports()
            .port(name)
            .map_or(true, |p| p.is_on(&self.device))
    }
}

/// A UF2 file and the open file on the drive it goes to.
#[derive(Debug)]
pub struct DriveCopy {
    file: File,
    data: Vec<u8>,
}

impl DriveCopy {
    /// Writes the data, through to the device.
    pub fn finish(mut self) -> io::Result<()> {
        self.file.write_all(&self.data)?;
        self.file.sync_all()
    }
}

// ---------------------------------------------------------------------------------------------
// Serial ports

/// Touches `port` at 1200 baud, which sends the firmware into its bootloader.
///
/// # Errors
///
/// The port cannot be opened, or its driver refuses the settings. After the open, any other failure
/// or a call that does not return can be the board resetting: the wait for its drive decides.
pub fn touch_1200(port: &Path) -> Result<()> {
    let com = com_of(port)?;
    let f = bounded(&format!("opening {com}"), PORT_S, move || {
        serial::open(&com)
    })??;
    if let Ok(done) = bounded("the touch", PORT_S, move || serial::touch(f)) {
        done?;
    }
    Ok(())
}

/// Opens `path` raw at 115200 (a CDC port ignores the rate).
///
/// # Errors
///
/// The port is not there, or cannot be opened and set up in time.
pub fn open_serial(path: &Path) -> Result<SerialPort> {
    let com = com_of(path)?;
    let shown = com.clone();
    bounded(&format!("opening {com}"), PORT_S, move || {
        SerialPort::open(&com)
    })?
    .map_err(|e| Error::from(format!("cannot open {shown}: {e}")))
}

// ---------------------------------------------------------------------------------------------
// Files

/// The absolute path of `path`, with every link resolved, without the `\\?\` prefix where it is
/// not needed.
pub fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let full = fs::canonicalize(path)?;
    Ok(full
        .to_str()
        .map(|s| PathBuf::from(strip_verbatim(s)))
        .unwrap_or(full))
}

fn refuse_reparse(f: File) -> io::Result<File> {
    if f.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::other("is a symlink or another reparse point"));
    }
    Ok(f)
}

/// Opens a file for reading that may be on a drive the board controls: a symlink or any other
/// reparse point is refused.
pub fn open_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .and_then(refuse_reparse)
}

/// Creates the new file `path` for writing; a symlink is never followed.
pub fn create_nofollow(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

/// Opens the regular file `path` of the user for reading; a symlink or junction is refused, and the
/// opened file must be the one that was checked (volume serial number and file index). Another
/// kind of reparse point is not refused: it leads nowhere else, and every file that OneDrive keeps
/// is one.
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
    if !link.is_file() {
        return Err(Error::from(format!(
            "{}: not a regular file",
            path.display()
        )));
    }
    // A handle that can only read attributes, held while the file is opened for reading, so its
    // index cannot be given to another file in between. It is of what is at `path` itself. The
    // second open does follow a link, as OneDrive fetches a file only for a normal open; a link
    // put there meanwhile then leads to a file with another index.
    let checked = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| cannot(&e))?;
    if !checked.metadata().map_err(|e| cannot(&e))?.is_file() {
        return Err(cannot(&"changed while opening"));
    }
    let f = File::open(path).map_err(|e| cannot(&e))?;
    let id = |f: &File| device::file_id(f).map_err(|e| cannot(&e));
    if id(&checked)? != id(&f)? {
        return Err(cannot(&"changed while opening"));
    }
    Ok(f)
}

/// Creates the new directory `path` that only the user and the system can open, and the same for
/// everything made in it.
///
/// # Errors
///
/// It exists, or the volume does not keep access rights (FAT): backups hold private keys.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    acl::create_dir(path).map(drop)
}

/// A private directory, held open so that it stays where it is: while this lives, nobody can rename
/// or remove the directory, nor rename a directory above it and put another one in its place. (A
/// folder below `C:\` can often be renamed by every user.) It must be let go before the directory
/// itself is renamed or removed; what is in it can be changed at any time.
#[derive(Debug)]
#[must_use = "the directory is held only while this lives"]
pub struct DirGuard(File);

impl DirGuard {
    /// Checks that `path` leads to the held directory.
    ///
    /// # Errors
    ///
    /// It leads to another one, or cannot be opened.
    pub fn check(&self, path: &Path) -> io::Result<()> {
        if device::file_id(&acl::open_dir(path)?)? != device::file_id(&self.0)? {
            return Err(io::Error::other(format!(
                "{} is no longer the directory that was made private",
                path.display()
            )));
        }
        Ok(())
    }

    /// Lets the directory go, so that it can be renamed or removed.
    pub fn release(self) {}
}

/// The same as [`create_private_dir`], and holds the new directory. The directory that is held is
/// the one whose access rights were checked.
///
/// # Errors
///
/// See [`create_private_dir`].
pub fn create_held_dir(path: &Path) -> io::Result<DirGuard> {
    acl::create_dir(path).map(DirGuard)
}

/// Creates `path` and its missing parents, each as [`create_private_dir`]. A directory that is
/// there already is left as it is.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    match create_private_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        r => r,
    }
}

/// Closes the existing directory `path` to everyone but the user and the system, and holds it. The
/// directory that is held is the one whose access rights were checked.
///
/// # Errors
///
/// It is not the user's, or its access rights cannot be set and read back.
pub fn make_private(path: &Path) -> io::Result<DirGuard> {
    acl::protect_dir(path).map(DirGuard)
}

/// Creates the new file `path` for a secret: only the user and the system can open it.
///
/// # Errors
///
/// It exists, or the volume does not keep access rights.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    acl::create_file(path, true)
}

/// Creates the new file `path` for encrypted data: as [`create_private_file`], but a volume that
/// does not keep access rights (a FAT stick) is accepted.
pub fn create_sealed_file(path: &Path) -> io::Result<File> {
    acl::create_file(path, false)
}

/// Where the working directory of `espflash` may go: the user's local application data.
pub fn tool_dir_bases() -> Vec<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("EmberMesh"))
        .into_iter()
        .collect()
}

/// Creates the directory `dir`, in which the working directories of `espflash` are made, and closes
/// it to others also when it was there already.
pub fn create_tool_dir(dir: &Path) -> io::Result<()> {
    create_private_dir_all(dir)?;
    make_private(dir).map(DirGuard::release)
}

/// Whether the environment variable `name` starts with `prefix`, in any letter case: Windows does
/// not tell the names apart by it.
pub fn env_has_prefix(name: &str, prefix: &str) -> bool {
    strip_ci(name, prefix).is_some()
}

/// Checks that no directory from `dir` up holds one of `configs`, whoever owns it.
///
/// # Errors
///
/// One does.
pub fn check_tool_dir(dir: &Path, configs: &[&str]) -> Result<()> {
    for d in dir.ancestors() {
        for name in configs {
            let f = d.join(name);
            // Anything but a clear "not there" counts as there.
            match fs::symlink_metadata(&f) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => {
                    return Err(Error::from(format!(
                        "{} exists; espflash or esptool could read it. Remove it; refusing",
                        f.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The OTA signing key

const NO_KEY_FILES: &str = "OTA and manifest signing keys in files work on Linux only (xtask \
     checks the owner and mode of the file there): use Linux, or --key-stdin to sign";

/// Whether signing keys can be kept in files here: not on Windows, where the owner, mode and link
/// checks of the key file do not exist.
///
/// # Errors
///
/// Always.
pub fn key_files_supported() -> Result<()> {
    Err(Error::from(NO_KEY_FILES))
}

/// Refuses every key file: see [`key_files_supported`].
///
/// # Errors
///
/// Always.
pub fn check_key_file(_shown: &dyn std::fmt::Display, _meta: &Metadata) -> Result<()> {
    key_files_supported()
}

/// Whether the file or directory is the current user's: never said here, as only the key files
/// ask (see [`key_files_supported`]).
pub fn is_mine(_meta: &Metadata) -> bool {
    false
}

/// See [`is_mine`].
pub fn is_mine_alone(_meta: &Metadata) -> bool {
    false
}

/// Fills `buf` from the system's random source.
///
/// # Errors
///
/// The source fails.
pub fn random(buf: &mut [u8]) -> Result<()> {
    getrandom::fill(buf).map_err(|e| Error::from(format!("no random numbers from the system: {e}")))
}

/// An unbuffered handle on standard input: the buffer of `io::stdin()` would keep a copy of a key
/// that is never wiped.
pub fn stdin_file() -> io::Result<File> {
    io::stdin().as_handle().try_clone_to_owned().map(File::from)
}

// ---------------------------------------------------------------------------------------------
// Build tools

/// What to do when the Espressif toolchain is missing.
pub const ESP_HELP: &str = "install the Espressif toolchain with `espup install --toolchain-version 1.97.0.0`, \
     then open a new terminal (or stay in this one: xtask reads export-esp.ps1 in your user \
     directory); `build all --no-esp` skips the ESP32-S3 images";
/// The file `espup` writes in the user's directory.
pub const EXPORT_FILE: &str = "export-esp.ps1";
/// The language of [`EXPORT_FILE`].
pub const EXPORT_FORMAT: ExportFormat = ExportFormat::Ps1;

/// Opens [`EXPORT_FILE`], a regular file (not a symlink) that only the user, the system and the
/// administrators can change. The file returned is the one that was checked.
///
/// # Errors
///
/// It is not that, or it cannot be opened.
pub fn open_export_file(path: &Path, _meta: &Metadata) -> Result<File> {
    open_regular(path)
        .ok()
        .filter(|f| acl::only_user_can_write(f).unwrap_or(false))
        .ok_or_else(|| {
            Error::from(format!(
                "{} is not a regular file that only you can write; not reading it. Fix its \
                 permissions, or run it before running xtask",
                path.display()
            ))
        })
}

/// The user's directory. `HOME` is usually not set here.
pub fn home_dir() -> Option<OsString> {
    std::env::var_os("USERPROFILE").filter(|h| !h.is_empty())
}

/// The file name of the program `name`.
pub fn exe_name(name: &str) -> String {
    format!("{name}.exe")
}

/// A Python 3 to run a script with: the first of `py -3`, `python` and `python3` that runs. The
/// last two are often the Microsoft Store's stand-ins, which only open the Store, so each is
/// tried once.
///
/// # Errors
///
/// None of them is a Python 3.
pub fn python() -> Result<Command> {
    static FOUND: OnceLock<Option<&[&str]>> = OnceLock::new();
    const TRY: [&[&str]; 3] = [&["py", "-3"], &["python"], &["python3"]];
    let command = |words: &[&str]| {
        let mut c = Command::new(words[0]);
        c.args(&words[1..]);
        c
    };
    let found = FOUND.get_or_init(|| {
        TRY.into_iter().find(|words| {
            command(words)
                .args(["-I", "-c", "import sys; print(sys.version_info[0])"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .is_ok_and(|o| o.status.success() && o.stdout.trim_ascii() == b"3")
        })
    });
    found.map(command).ok_or_else(|| {
        Error::from(
            "no Python 3 found (tried `py -3`, `python` and `python3`): install it from \
             python.org or with `winget install Python.Python.3.13`; the Microsoft Store stand-in \
             is not enough",
        )
    })
}

/// The `PATH` the builds start from: this process's, with rustup's programs in front. A toolchain
/// directory that comes before them would run its own `cargo`, not the pinned one of `fw-nrf`.
pub fn build_path() -> Option<OsString> {
    let old = std::env::var_os("PATH")?;
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| Path::new(&h).join(".cargo")));
    let bin = cargo_home
        .map(|h| h.join("bin"))
        .filter(|b| b.is_absolute() && b.join("rustup.exe").is_file());
    let dirs = bin.into_iter().chain(std::env::split_paths(&old));
    Some(std::env::join_paths(dirs).unwrap_or(old))
}

/// `clang` as the C compiler: from `PATH`, else where the LLVM installer puts it (it does not
/// always change `PATH`).
fn clang() -> Result<OsString> {
    // The builds do not see the Espressif directories, so a clang there does not count.
    let path = std::env::var_os("PATH")
        .map(|p| crate::image::without_esp_path(&p))
        .unwrap_or_default();
    if std::env::split_paths(&path).any(|d| d.join("clang.exe").is_file()) {
        return Ok("clang".into());
    }
    std::env::var_os("ProgramFiles")
        .map(|p| Path::new(&p).join(r"LLVM\bin\clang.exe"))
        .filter(|p| p.is_file())
        .map(PathBuf::into_os_string)
        .ok_or_else(|| {
            Error::from(
                "clang not found (the firmware has C code): install LLVM, for example with \
                 `winget install LLVM.LLVM`",
            )
        })
}

/// The variables that select the C compiler of the `fw-nrf` build. `.cargo/config.toml` names a
/// shell script that adds the shim headers to clang; Windows cannot run it, so clang is named
/// itself and gets the headers as a flag. The archiver is the pinned toolchain's (`llvm_bin`), as
/// Windows has none of its own.
///
/// # Errors
///
/// There is no clang.
pub fn c_compiler_env(root: &Path, llvm_bin: &Path) -> Result<Vec<(String, OsString)>> {
    let clang = clang()?;
    // Quoted, with `/`: the flags are split as a shell does, where `\` is an escape.
    let shim = with_slashes(&root.join("vendor").join("cshim"));
    let flags = format!("-isystem \"{shim}\"");
    let ar = llvm_bin.join("llvm-ar.exe");
    let mut env = vec![("CC_SHELL_ESCAPED_FLAGS".to_owned(), OsString::from("1"))];
    for target in ["thumbv7em_none_eabihf", "thumbv8m_main_none_eabihf"] {
        env.push((format!("CC_{target}"), clang.clone()));
        env.push((format!("CFLAGS_{target}"), flags.clone().into()));
        env.push((format!("AR_{target}"), ar.clone().into_os_string()));
    }
    Ok(env)
}

/// A directory of `PATH` as text to look for a part in: with `/` between its parts, and in lower
/// case, as Windows does not tell paths apart by it.
pub fn path_key(dir: &Path) -> String {
    with_slashes(dir).to_ascii_lowercase()
}

/// `dir` with `/` between its parts.
fn with_slashes(dir: &Path) -> String {
    dir.to_string_lossy().replace('\\', "/")
}

/// For the tests: whether only the user and the system can open `path`.
#[cfg(test)]
pub fn is_private(path: &Path) -> bool {
    acl::is_private(path).unwrap()
}

/// For the tests: makes `link` a symlink to the file `to`. `false` if this user may not: it takes
/// the developer mode or an administrator.
#[cfg(test)]
pub fn try_symlink(to: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(to, link).is_ok()
        && fs::symlink_metadata(link).is_ok_and(|m| m.is_symlink())
}

/// For the tests: a command that does nothing for `secs` seconds.
#[cfg(test)]
pub fn sleep_command(secs: u32) -> Command {
    let mut c = Command::new("ping");
    c.args(["-n", &(secs + 1).to_string(), "127.0.0.1"])
        .stdout(Stdio::null());
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::probe::{capture, capture_max};
    use crate::flash::run_bounded;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-win-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn private_directories_and_files() {
        let d = dir("private");
        assert!(
            !is_private(&d),
            "the temporary directory inherits its rights"
        );
        let p = d.join(r"a\b");
        create_private_dir_all(&p).unwrap();
        assert!(is_private(&d.join("a")) && is_private(&p));
        assert_eq!(
            create_private_dir(&p).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        create_private_dir_all(&p).unwrap();
        for (name, make) in [
            ("k", create_private_file as fn(&Path) -> io::Result<File>),
            ("s", create_sealed_file),
        ] {
            let k = p.join(name);
            make(&k).unwrap().write_all(b"key").unwrap();
            assert!(is_private(&k), "{name}");
            assert_eq!(fs::read(&k).unwrap(), b"key");
            assert_eq!(
                make(&k).unwrap_err().kind(),
                io::ErrorKind::AlreadyExists,
                "never overwritten"
            );
        }
        // A file that is still being written can be deleted: the cleanup after Ctrl-C does it.
        let half = p.join("half");
        let f = create_private_file(&half).unwrap();
        fs::remove_file(&half).unwrap();
        drop(f);
        assert!(!half.exists());
        // An existing directory is closed too.
        let open = d.join("open");
        fs::create_dir(&open).unwrap();
        assert!(!is_private(&open));
        make_private(&open).unwrap().release();
        assert!(is_private(&open));
        assert!(make_private(&d.join("missing")).is_err());
        // A junction is not the directory it leads to.
        let junction = d.join("junction");
        let made = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([&junction, &open])
            .output();
        if made.is_ok_and(|o| o.status.success())
            && fs::symlink_metadata(&junction).is_ok_and(|m| m.is_symlink())
        {
            let e = make_private(&junction).unwrap_err().to_string();
            assert!(e.contains("not a plain directory"), "{e}");
            fs::remove_dir(&junction).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_held_directory_and_the_ones_above_it_stay_where_they_are() {
        let d = dir("held");
        let (parent, moved) = (d.join("parent"), d.join("moved"));
        let p = parent.join("private");
        fs::create_dir(&parent).unwrap();
        for existing in [false, true] {
            let guard = if existing {
                fs::create_dir(&p).unwrap();
                make_private(&p).unwrap()
            } else {
                create_held_dir(&p).unwrap()
            };
            guard.check(&p).unwrap();
            // Another directory, also a private one, is not the held one.
            let other = d.join("other");
            create_private_dir(&other).unwrap();
            assert!(guard.check(&other).is_err() && guard.check(&d.join("none")).is_err());
            fs::remove_dir(&other).unwrap();
            assert!(fs::rename(&p, parent.join("x")).is_err(), "itself");
            assert!(fs::remove_dir(&p).is_err());
            assert!(fs::rename(&parent, &moved).is_err(), "its parent");
            assert!(p.is_dir() && !moved.exists());
            // Files in it are made, renamed and removed as before, also by another program.
            fs::write(p.join("a"), b"x").unwrap();
            fs::rename(p.join("a"), p.join("b")).unwrap();
            let out = Command::new("cmd")
                .args(["/C", "echo x> c"])
                .current_dir(&p)
                .status();
            assert!(out.unwrap().success() && p.join("c").is_file());
            fs::remove_file(p.join("b")).unwrap();
            fs::remove_file(p.join("c")).unwrap();
            // Let go, it can be moved and removed.
            guard.release();
            fs::rename(&parent, &moved).unwrap();
            fs::rename(&moved, &parent).unwrap();
            fs::remove_dir(&p).unwrap();
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_long_path_can_be_made_private() {
        let d = dir("long");
        let mut p = canonicalize(&d).unwrap();
        while p.as_os_str().len() < 300 {
            p.push("a-directory-with-a-rather-long-name");
        }
        create_private_dir_all(&p).unwrap();
        assert!(is_private(&p));
        let f = p.join("key");
        create_private_file(&f).unwrap().write_all(b"key").unwrap();
        assert!(is_private(&f));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_regular_file_is_opened_and_nothing_else() {
        let d = dir("regular");
        let f = d.join("f");
        fs::write(&f, b"x").unwrap();
        open_regular(&f).unwrap();
        let e = open_regular(&d).unwrap_err().to_string();
        assert!(e.contains("not a regular file"), "{e}");
        assert!(open_regular(&d.join("missing")).is_err());
        assert!(open_nofollow(&d).is_err());
        let link = d.join("link");
        if try_symlink(&f, &link) {
            let e = open_regular(&link).unwrap_err().to_string();
            assert!(e.contains("symlink"), "{e}");
            let e = open_nofollow(&link).unwrap_err().to_string();
            assert!(e.contains("reparse point"), "{e}");
        }
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_config_file_above_the_tool_directory_is_refused() {
        let d = dir("tooldir");
        let sub = d.join(r"a\b");
        fs::create_dir_all(&sub).unwrap();
        check_tool_dir(&sub, &["espflash.toml"]).unwrap();
        fs::write(d.join("espflash.toml"), b"").unwrap();
        let e = check_tool_dir(&sub, &["espflash.toml"])
            .unwrap_err()
            .to_string();
        assert!(e.contains("espflash.toml exists"), "{e}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_export_file_others_can_write_is_refused() {
        let d = dir("export");
        let f = d.join(EXPORT_FILE);
        create_private_file(&f).unwrap().write_all(b"x").unwrap();
        let meta = |p: &Path| fs::symlink_metadata(p).unwrap();
        let open = open_export_file(&f, &meta(&f)).unwrap();
        // What is read is the file that was checked, whatever is at the path by then.
        fs::rename(&f, d.join("old")).unwrap();
        fs::write(&f, b"other").unwrap();
        assert_eq!(io::read_to_string(open).unwrap(), "x");
        assert!(open_export_file(&d, &meta(&d)).is_err(), "a directory");
        let shared = d.join("shared.ps1");
        acl::create_open_to_everyone(&shared).unwrap();
        let e = open_export_file(&shared, &meta(&shared))
            .unwrap_err()
            .to_string();
        assert!(e.contains("only you can write"), "{e}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn ports_and_drives_that_are_not_there() {
        let name = Path::new("usb-EmberMesh_EmberMesh_Companion_0000000000000000-if00");
        assert!(!present(name));
        assert!(touch_1200(name).is_err());
        assert!(open_serial(name).is_err());
        assert!(Drive::open(name, DriveTools::Timed).is_err());
        // The tools then get a name they cannot open, never another port.
        assert_eq!(tool_port(name), name.as_os_str());
        assert_eq!(tool_port(Path::new("com12")), "COM12");
        assert!(port_device(Path::new("COM250")).is_err());
        assert!(uart_port(Path::new(r"\\.\COM3")).is_err());
        // Listing what is there works, whatever it is.
        let _ = (serial_names(), disk_names(), usb_devices());
    }

    #[test]
    fn a_failure_is_retried_until_the_limit_and_then_shown() {
        // ERROR_NOT_READY
        let not_ready = || io::Error::from_raw_os_error(21);
        let mut left = 3;
        let r = retry(Duration::from_secs(60), || {
            left -= 1;
            if left == 0 {
                Ok("FAT")
            } else {
                Err(not_ready())
            }
        });
        assert_eq!(r.unwrap(), "FAT");
        let r: io::Result<()> = retry(Duration::ZERO, || Err(not_ready()));
        assert_eq!(r.unwrap_err().raw_os_error(), Some(21));
    }

    #[test]
    fn a_file_is_on_the_disk_of_its_drive_letter() {
        let d = dir("disk");
        let f = d.join("f");
        fs::write(&f, b"").unwrap();
        let full = canonicalize(&f).unwrap();
        let root = &full.to_str().unwrap()[..3];
        let volume = device::volume_path(root).unwrap();
        assert!(volume.starts_with(r"\\?\Volume{") && volume.ends_with(r"}\"));
        // The volume path leads to the same files as the letter, for all that is done on a drive.
        let same = Path::new(&volume).join(&full.to_str().unwrap()[3..]);
        let id = |p: &Path| device::file_id(&open_nofollow(p).unwrap()).unwrap();
        assert_eq!(id(&same), id(&f));
        device::file_system(&volume).unwrap();
        let new = same.with_file_name("new");
        create_nofollow(&new).unwrap().write_all(b"uf2").unwrap();
        assert_eq!(fs::read(d.join("new")).unwrap(), b"uf2");
        fs::remove_file(&new).unwrap();
        assert!(!d.join("new").exists());
        // Not every volume has a disk number (a spanned one, or any under Wine).
        match device::on_same_disk(&File::open(&f).unwrap(), &volume) {
            Ok(same) => assert!(same, "{volume}"),
            Err(e) => eprintln!("not checked: {e}"),
        }
        assert!(device::on_same_disk(&File::open(&f).unwrap(), root).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_drive_is_shown_by_its_letter() {
        let volume = r"\\?\Volume{0000-e}\".to_owned();
        let d = Drive {
            name: "usb-x".into(),
            root: r"E:\".into(),
            serial: "1".into(),
            device: "USB".into(),
            volume: volume.clone(),
        };
        let mount = Path::new(&volume);
        assert_eq!(d.shown(&mount.join("INFO_UF2.TXT")), r"E:\INFO_UF2.TXT");
        assert_eq!(d.shown(mount), r"E:\");
        assert_eq!(d.shown(Path::new(r"C:\x")), r"C:\x");
        // It is not connected: nothing is taken for it.
        let e = d.recheck(mount).unwrap_err().to_string();
        assert!(e.contains("nothing was written"), "{e}");
    }

    #[test]
    fn environment_names_are_compared_in_any_letter_case() {
        for name in ["ESPFLASH_PORT", "espflash_port", "EspFlash_"] {
            assert!(env_has_prefix(name, "ESPFLASH_"), "{name}");
        }
        assert!(!env_has_prefix("ESPFLASH", "ESPFLASH_"));
        assert!(!env_has_prefix("MY_ESPFLASH_PORT", "ESPFLASH_"));
    }

    #[test]
    fn the_tool_directory_is_closed_also_when_it_was_there() {
        let d = dir("tool-private");
        assert!(!is_private(&d));
        create_tool_dir(&d).unwrap();
        assert!(is_private(&d));
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn key_files_are_refused_with_the_way_out() {
        let e = key_files_supported().unwrap_err().to_string();
        assert!(e.contains("Linux") && e.contains("--key-stdin"), "{e}");
    }

    #[test]
    fn the_compiler_flags_name_the_shim_directory_once_quoted() {
        // Without clang (as under Wine) there is nothing to check.
        let Ok(env) = c_compiler_env(Path::new(r"C:\a b\em"), Path::new(r"C:\llvm")) else {
            return;
        };
        let get = |k: &str| {
            env.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.to_str().unwrap())
        };
        assert_eq!(
            get("CFLAGS_thumbv7em_none_eabihf"),
            Some("-isystem \"C:/a b/em/vendor/cshim\"")
        );
        assert_eq!(get("CC_SHELL_ESCAPED_FLAGS"), Some("1"));
        assert_eq!(
            get("AR_thumbv8m_main_none_eabihf"),
            Some(r"C:\llvm\llvm-ar.exe")
        );
    }

    #[test]
    fn a_command_is_captured_with_limits_and_killed_when_it_is_stuck() {
        let echo = || {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo abc"]);
            c
        };
        assert_eq!(capture(&mut echo(), 10).unwrap(), b"abc\r\n");
        assert!(capture_max(&mut echo(), 10, 4).is_err());
        assert!(capture(Command::new("cmd").args(["/C", "exit 1"]), 10).is_err());
        assert!(capture(&mut Command::new(r"C:\nonexistent\probe-rs"), 1).is_err());
        let t = Instant::now();
        for e in [
            capture(&mut sleep_command(30), 1).unwrap_err(),
            run_bounded(&mut sleep_command(30), 1).unwrap_err(),
        ] {
            assert!(e.to_string().contains("did not finish"), "{e}");
        }
        assert!(t.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn canonical_paths_have_no_prefix() {
        let d = dir("canon");
        let c = canonicalize(&d).unwrap();
        assert!(!c.to_str().unwrap().starts_with(r"\\?\"), "{c:?}");
        assert!(c.is_dir());
        fs::remove_dir_all(&d).unwrap();
    }
}
