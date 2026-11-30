//! The real board: the UF2 bootloader drive and the USB ports, found by serial number.
//!
//! Boards are addressed only through `/dev/disk/by-id` and `/dev/serial/by-id`, never by a
//! `/dev/sdX` or `/dev/ttyACMn` name. Every external command and every wait has a time limit.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::Station;
use super::maint::{Link, SerialLink, Timeouts};
use crate::backup::probe::capture;
use crate::flash::{SERIAL_DIR, drive_path, names, run_bounded, unescape, valid_serial, wait_for};
use crate::{Error, Result};

/// Seconds for the UF2 drive to appear after a touch or a reset.
const DRIVE_WAIT_S: u64 = 30;
/// Seconds for a port to appear after a flash.
const PORT_WAIT_S: u64 = 30;
/// Seconds for `lsblk` and `udisksctl`.
const TOOL_S: u64 = 30;
/// Seconds to read a file from the drive (`CURRENT.UF2` is generated on the fly).
const READ_S: u64 = 180;
/// Seconds to write a UF2 to the drive.
const WRITE_S: u64 = 300;

/// Most bytes read from `CURRENT.UF2` (the real file is 1.9 MB).
const CURRENT_MAX: u64 = 4 * 1024 * 1024;
/// Most bytes read from `INFO_UF2.TXT`.
const INFO_MAX: u64 = 16 * 1024;
/// Linux `O_NOFOLLOW`, `O_NONBLOCK`: a symlink on the drive is refused, and opening a device or a
/// pipe the drive offers does not block.
const O_NOFOLLOW: i32 = 0o400000;
const O_NONBLOCK: i32 = 0o4000;

/// One board, by its USB serial.
pub struct UsbStation {
    serial: String,
    write_error: Option<String>,
}

/// Whether `lsblk -no FSTYPE` output names a FAT drive, the only file system the bootloader has.
pub fn is_vfat(lsblk_out: &str) -> bool {
    let mut lines = lsblk_out.lines().map(str::trim).filter(|l| !l.is_empty());
    lines.next() == Some("vfat") && lines.all(|l| l == "vfat")
}

/// Reads a regular file of a drive the board controls: no symlink, no blocking open, a regular
/// file, and at most `cap` bytes (longer is refused, not cut).
pub fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>> {
    let cannot =
        |e: &dyn std::fmt::Display| Error::from(format!("cannot read {}: {e}", path.display()));
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
        .map_err(|e| cannot(&e))?;
    if !f.metadata().map_err(|e| cannot(&e))?.is_file() {
        return Err(cannot(&"not a regular file"));
    }
    let mut data = Vec::new();
    f.take(cap + 1)
        .read_to_end(&mut data)
        .map_err(|e| cannot(&e))?;
    if data.len() as u64 > cap {
        return Err(cannot(&format!("longer than {cap} bytes")));
    }
    Ok(data)
}

/// Writes `data` to a new file `path` on the drive: any file of that name is removed first, the
/// new one is created exclusively and a symlink is never followed.
pub fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)?;
    f.write_all(data)?;
    f.sync_all()
}

impl UsbStation {
    /// A station for the board with this serial (already validated by the caller).
    pub fn new(serial: &str) -> UsbStation {
        UsbStation {
            serial: serial.to_owned(),
            write_error: None,
        }
    }

    fn drive(&self) -> PathBuf {
        drive_path(&self.serial)
    }

    fn device(&self) -> Result<PathBuf> {
        fs::canonicalize(self.drive())
            .map_err(|e| Error::from(format!("the UF2 drive is not there: {e}")))
    }

    /// The mount point of the drive, mounting it first if needed.
    fn mount(&self) -> Result<PathBuf> {
        let dev = self.device()?;
        // The bootloader's drive is FAT. Anything else is not it, and is not mounted or read.
        let fstype = capture(
            Command::new("lsblk").args(["-rno", "FSTYPE"]).arg(&dev),
            TOOL_S,
        )?;
        if !is_vfat(&String::from_utf8_lossy(&fstype)) {
            return Err(Error::from(
                "the drive is not a FAT volume: not reading it (is it a UF2 bootloader?)",
            ));
        }
        let find = |dev: &Path| -> Result<Option<String>> {
            let out = capture(
                Command::new("lsblk").args(["-rno", "MOUNTPOINT"]).arg(dev),
                TOOL_S,
            )?;
            Ok(String::from_utf8_lossy(&out)
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(unescape))
        };
        if let Some(m) = find(&dev)? {
            return Ok(PathBuf::from(m));
        }
        capture(
            Command::new("udisksctl")
                .args(["mount", "--no-user-interaction", "-b"])
                .arg(&dev),
            TOOL_S,
        )?;
        find(&dev)?
            .map(PathBuf::from)
            .ok_or_else(|| Error::from("the drive is not mounted after udisksctl mount"))
    }

    /// The by-id name of a port of this board whose name passes `want`: the companion interface
    /// `-if00` first, else the lowest name, so the choice is stable.
    fn port(&self, want: impl Fn(&str) -> bool) -> Option<PathBuf> {
        let mut same: Vec<String> = names(SERIAL_DIR)
            .into_iter()
            .filter(|n| port_serial(n) == Some(self.serial.as_str()) && want(n))
            .collect();
        same.sort();
        let i = same.iter().position(|n| n.ends_with("-if00")).unwrap_or(0);
        (i < same.len()).then(|| Path::new(SERIAL_DIR).join(same.swap_remove(i)))
    }

    /// The by-id name of the maint port of this board, if there is one.
    fn maint_port(&self) -> Option<PathBuf> {
        self.port(|n| n.contains("_Maint_"))
    }
}

/// The serial in any `/dev/serial/by-id` name of the form `usb-<vendor>_<product>_<S>-ifNN`,
/// whatever the vendor: stock images name their port differently from EmberMesh.
pub fn port_serial(name: &str) -> Option<&str> {
    let (head, _interface) = name.strip_prefix("usb-")?.rsplit_once("-if")?;
    let (_, serial) = head.rsplit_once('_')?;
    valid_serial(serial).then_some(serial)
}

/// Runs `f` on another thread and gives up after `secs`: a read or write on a drive that has
/// vanished can hang in the kernel, and the tool must not hang with it.
fn bounded<T: Send + 'static>(
    what: &str,
    secs: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .map_err(|_| Error::from(format!("{what} did not finish within {secs} s")))
}

impl Link for Box<dyn Link> {
    fn send(&mut self, data: &[u8]) -> Result<()> {
        (**self).send(data)
    }
    fn recv(&mut self, buf: &mut [u8], wait: Duration) -> Result<usize> {
        (**self).recv(buf, wait)
    }
}

impl Station for UsbStation {
    fn timeouts(&self) -> Timeouts {
        Timeouts::DEVICE
    }

    fn drive_present(&mut self) -> bool {
        self.drive().exists()
    }

    fn touch(&mut self) -> Result<()> {
        let port = self.port(|_| true).ok_or_else(|| {
            Error::from(format!(
                "board {} has neither a CDC port nor a UF2 drive; double-tap reset to enter the \
                 bootloader",
                self.serial
            ))
        })?;
        eprintln!("1200-baud touch on {}", port.display());
        run_bounded(Command::new("stty").arg("-F").arg(&port).arg("1200"), 5).map_err(|e| {
            Error::from(format!(
                "1200-baud touch of board {} on {} failed: {e}",
                self.serial,
                port.display()
            ))
        })
    }

    fn wait_drive(&mut self) -> Result<()> {
        let drive = self.drive();
        wait_for("the UF2 drive", DRIVE_WAIT_S, || drive.exists())
    }

    fn drive_serial(&mut self) -> Result<String> {
        let dev = self.device()?;
        let out = capture(
            Command::new("lsblk").args(["-rno", "SERIAL"]).arg(&dev),
            TOOL_S,
        )?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_owned())
    }

    fn read_drive_file(&mut self, name: &str) -> Result<Vec<u8>> {
        let cap = match name {
            "INFO_UF2.TXT" => INFO_MAX,
            "CURRENT.UF2" => CURRENT_MAX,
            _ => return Err(Error::from(format!("{name}: not a file this tool reads"))),
        };
        let path = self.mount()?.join(name);
        let shown = path.clone();
        bounded(&format!("reading {}", shown.display()), READ_S, move || {
            read_capped(&path, cap)
        })?
    }

    fn flash_uf2(&mut self, uf2: &[u8]) -> Result<()> {
        let dest = self.mount()?.join("EMBER.UF2");
        let data = uf2.to_vec();
        let drive = self.drive();
        self.write_error = None;
        let res = bounded("writing the UF2 to the drive", WRITE_S, move || {
            write_new(&dest, &data)
        })?;
        if let Err(e) = res {
            // The bootloader resets when the last block lands, so the drive can vanish under
            // the write. Whether the app arrived is decided by the port coming back.
            if drive.exists() {
                return Err(Error::from(format!("cannot write the UF2: {e}")));
            }
            eprintln!(
                "note: the drive went away during the write ({e}); checking the board restarts"
            );
            self.write_error = Some(e.to_string());
        }
        wait_for("the UF2 drive to leave", DRIVE_WAIT_S, || !drive.exists())
    }

    fn last_write_error(&mut self) -> Option<String> {
        self.write_error.take()
    }

    fn open_maint(&mut self) -> Result<Box<dyn Link>> {
        wait_for("the maint port", PORT_WAIT_S, || {
            self.maint_port().is_some()
        })?;
        // The port can show up before udev has set its permissions: try for a few seconds.
        let mut last = Error::from("the maint port vanished");
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(300));
            let Some(port) = self.maint_port() else {
                continue;
            };
            match SerialLink::open(&port) {
                Ok(l) => return Ok(Box::new(l)),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn wait_app(&mut self) -> bool {
        wait_for("the board to reappear", PORT_WAIT_S, || {
            self.port(|n| !n.contains("_Maint_")).is_some()
        })
        .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-drive-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn only_a_fat_drive_is_read() {
        assert!(is_vfat("vfat\n"));
        assert!(is_vfat("vfat\nvfat\n"));
        for bad in ["", "\n", "ext4\n", "vfat\next4\n", "iso9660\n", "exfat\n"] {
            assert!(!is_vfat(bad), "{bad:?}");
        }
    }

    #[test]
    fn drive_files_are_read_with_a_cap_and_without_following_links() {
        let d = dir("read");
        fs::write(d.join("INFO"), b"hello").unwrap();
        assert_eq!(read_capped(&d.join("INFO"), 5).unwrap(), b"hello");
        let e = read_capped(&d.join("INFO"), 4).unwrap_err().to_string();
        assert!(e.contains("longer than 4"), "{e}");
        symlink(d.join("INFO"), d.join("LINK")).unwrap();
        assert!(
            read_capped(&d.join("LINK"), 100).is_err(),
            "a symlink is refused"
        );
        fs::create_dir(d.join("DIR")).unwrap();
        assert!(read_capped(&d.join("DIR"), 100).is_err());
        let fifo = d.join("FIFO");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if matches!(made, Ok(s) if s.success()) {
            let e = read_capped(&fifo, 100).unwrap_err().to_string();
            assert!(e.contains("not a regular file"), "{e}");
        }
        assert!(read_capped(&d.join("MISSING"), 100).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_uf2_is_written_to_a_new_file_and_never_through_a_link() {
        let d = dir("write");
        let victim = d.join("victim");
        fs::write(&victim, b"keep").unwrap();
        // A file the drive already had is replaced.
        let dest = d.join("EMBER.UF2");
        fs::write(&dest, b"old old old").unwrap();
        write_new(&dest, b"new").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        // A link of that name is removed, not followed.
        fs::remove_file(&dest).unwrap();
        symlink(&victim, &dest).unwrap();
        write_new(&dest, b"uf2").unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert_eq!(fs::read(&dest).unwrap(), b"uf2");
        assert!(
            !fs::symlink_metadata(&dest)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        fs::remove_dir_all(&d).unwrap();
    }
}
