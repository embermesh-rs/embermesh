//! Windows: ports and drives from the device tree, the COM port calls, and private files by ACL.
//!
//! The calls into Windows are in the submodules, each in a small safe function: [`device`] (what
//! is plugged in), [`serial`] (COM ports) and [`acl`] (who may open a file).

mod acl;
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

use super::names::{com_name, strip_verbatim};
use super::{DriveTools, bounded};
use crate::backup::esp32s3::espflash::UartPort;
use crate::image::ExportFormat;
use crate::pick::UsbDev;
use crate::{Error, Result};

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

/// The UF2 drive of one board, by the drive letter it had when it was opened.
#[derive(Debug)]
pub struct Drive {
    name: String,
    root: String,
    serial: String,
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
            serial: v.serial().unwrap_or_default(),
        })
    }

    /// The serial number of the USB device that is behind the drive letter now.
    ///
    /// # Errors
    ///
    /// No USB drive is there any more.
    pub fn serial(&self) -> Result<String> {
        device::volumes()
            .volume_at(&self.root)
            .and_then(super::names::Volume::serial)
            .ok_or_else(|| Error::from(format!("the UF2 drive {} is gone", self.root)))
    }

    /// The root of the drive. Windows has mounted it already.
    ///
    /// # Errors
    ///
    /// It is not a FAT volume, the only kind the bootloader has, or another drive took its letter.
    pub fn mount(&self) -> Result<PathBuf> {
        let root = PathBuf::from(&self.root);
        self.recheck(&root)?;
        // Windows says `FAT` for FAT12 and FAT16.
        let fs = device::file_system(&self.root);
        if !matches!(fs.as_deref(), Ok("FAT" | "FAT32")) {
            return Err(Error::from(
                "the drive is not a FAT volume: not reading it (is it a UF2 bootloader?)",
            ));
        }
        Ok(root)
    }

    /// Checks right before a write that `mount` is still this drive: Windows can give a letter to
    /// another drive at any time.
    ///
    /// # Errors
    ///
    /// It is not.
    pub fn recheck(&self, mount: &Path) -> Result<()> {
        let sys = device::volumes();
        let v = sys.volume(&self.name)?;
        if Path::new(&v.root) != mount || v.serial().as_deref() != Some(self.serial.as_str()) {
            return Err(Error::from(format!(
                "{} is no longer the UF2 drive {}; nothing was written",
                mount.display(),
                self.name
            )));
        }
        Ok(())
    }
}

/// Writes the UF2 file `from` to `to` on the drive, through to the device.
pub fn copy_to_drive(from: &Path, to: &Path) -> io::Result<()> {
    let data = fs::read(from)?;
    let mut f = File::create(to)?;
    f.write_all(&data)?;
    f.sync_all()
}

/// Whether the drive at `path` has gone, asked after a write to it failed. The error can come a
/// moment before Windows takes the drive off its list.
pub fn drive_left(path: &Path) -> bool {
    let end = Instant::now() + LEAVE;
    while present(path) {
        if Instant::now() >= end {
            return false;
        }
        sleep(Duration::from_millis(100));
    }
    true
}

// ---------------------------------------------------------------------------------------------
// Serial ports

/// Touches `port` at 1200 baud, which sends the firmware into its bootloader.
///
/// # Errors
///
/// The port cannot be opened or set. The board resetting under the call is not an error.
pub fn touch_1200(port: &Path) -> Result<()> {
    let com = com_of(port)?;
    bounded(&format!("the touch of {com}"), PORT_S, move || {
        serial::touch(&com)
    })??;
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

/// Opens the regular file `path` for reading; a symlink or any other reparse point is refused,
/// and the opened file must be the one that was checked (volume serial number and file index).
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
    // index cannot be given to another file in between.
    let checked = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .and_then(refuse_reparse)
        .map_err(|e| cannot(&e))?;
    let f = open_nofollow(path).map_err(|e| cannot(&e))?;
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
    acl::create_dir(path)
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

/// Closes the existing directory `path` to everyone but the user and the system.
///
/// # Errors
///
/// It is not the user's, or its access rights cannot be set and read back.
pub fn make_private(path: &Path) -> io::Result<()> {
    acl::protect_dir(path)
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

/// Checks that [`EXPORT_FILE`] is a regular file (not a symlink) that only the user, the system
/// and the administrators can change. `meta` is of the path itself.
///
/// # Errors
///
/// It is not.
pub fn check_export_file(path: &Path, meta: &Metadata) -> Result<()> {
    let safe = meta.is_file()
        && open_nofollow(path)
            .and_then(|f| acl::only_user_can_write(&f))
            .unwrap_or(false);
    if !safe {
        return Err(Error::from(format!(
            "{} is not a regular file that only you can write; not reading it. Fix its \
             permissions, or run it before running xtask",
            path.display()
        )));
    }
    Ok(())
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

/// A directory of `PATH` with `/` between its parts.
pub fn with_slashes(dir: &Path) -> String {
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
        make_private(&open).unwrap();
        assert!(is_private(&open));
        assert!(make_private(&d.join("missing")).is_err());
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
        drop(create_private_file(&f).unwrap());
        let meta = |p: &Path| fs::symlink_metadata(p).unwrap();
        check_export_file(&f, &meta(&f)).unwrap();
        assert!(check_export_file(&d, &meta(&d)).is_err(), "a directory");
        let shared = d.join("shared.ps1");
        acl::create_open_to_everyone(&shared).unwrap();
        let e = check_export_file(&shared, &meta(&shared))
            .unwrap_err()
            .to_string();
        assert!(e.contains("only you can write"), "{e}");
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn ports_and_drives_that_are_not_there() {
        let name = Path::new("usb-EmberMesh_EmberMesh_Companion_0000000000000000-if00");
        assert!(!present(name));
        assert!(drive_left(name));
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
