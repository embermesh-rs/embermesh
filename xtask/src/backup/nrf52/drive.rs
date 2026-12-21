//! The real board: the UF2 bootloader drive and the USB ports, found by serial number.
//!
//! Boards are addressed only through `/dev/disk/by-id` and `/dev/serial/by-id`, never by a
//! `/dev/sdX` or `/dev/ttyACMn` name (on Windows by the same names, see [`crate::platform`]).
//! Every external command and every wait has a time limit.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::Station;
use super::maint::{Link, SerialLink, Timeouts};
use crate::flash::{drive_path, valid_serial, wait_for};
use crate::platform::{self, DriveTools, bounded};
use crate::{Error, Result};

/// Seconds for the UF2 drive to appear after a touch or a reset.
const DRIVE_WAIT_S: u64 = 30;
/// Seconds for a port to appear after a flash.
const PORT_WAIT_S: u64 = 30;
/// Seconds to read a file from the drive (`CURRENT.UF2` is generated on the fly).
const READ_S: u64 = 180;
/// Seconds to write a UF2 to the drive.
const WRITE_S: u64 = 300;

/// Most bytes read from `CURRENT.UF2` (the real file is 1.9 MB).
const CURRENT_MAX: u64 = 4 * 1024 * 1024;
/// Most bytes read from `INFO_UF2.TXT`.
const INFO_MAX: u64 = 16 * 1024;
/// One board, by its USB serial.
pub struct UsbStation {
    serial: String,
    write_error: Option<String>,
    /// The bootloader's drive that took the last UF2.
    flashed: Option<platform::Drive>,
}

/// Reads a regular file of a drive the board controls: no symlink, no blocking open, a regular
/// file, and at most `cap` bytes (longer is refused, not cut). `check` sees the open file before
/// anything is read from it. `shown` is the path for messages.
pub fn read_capped(
    path: &Path,
    shown: &str,
    cap: u64,
    check: impl FnOnce(&fs::File) -> Result<()>,
) -> Result<Vec<u8>> {
    let cannot = |e: &dyn std::fmt::Display| Error::from(format!("cannot read {shown}: {e}"));
    let f = platform::open_nofollow(path).map_err(|e| cannot(&e))?;
    if !f.metadata().map_err(|e| cannot(&e))?.is_file() {
        return Err(cannot(&"not a regular file"));
    }
    check(&f).map_err(|e| cannot(&e))?;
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
/// new one is created exclusively and a symlink is never followed. `check` sees the new file
/// before any data goes into it.
///
/// # Errors
///
/// The outer error is that of `check`: nothing was written, and the file is removed again. The
/// inner one is a failed write, which can also mean that the board has taken the UF2 and reset.
pub fn write_new(
    path: &Path,
    data: &[u8],
    check: impl FnOnce(&fs::File) -> Result<()>,
) -> Result<std::io::Result<()>> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Ok(Err(e)),
        _ => {}
    }
    let mut f = match platform::create_nofollow(path) {
        Ok(f) => f,
        Err(e) => return Ok(Err(e)),
    };
    if let Err(e) = check(&f) {
        drop(f);
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(f.write_all(data).and_then(|()| f.sync_all()))
}

impl UsbStation {
    /// A station for the board with this serial (already validated by the caller).
    pub fn new(serial: &str) -> UsbStation {
        UsbStation {
            serial: serial.to_owned(),
            write_error: None,
            flashed: None,
        }
    }

    fn drive(&self) -> PathBuf {
        drive_path(&self.serial)
    }

    fn device(&self) -> Result<platform::Drive> {
        platform::Drive::open(&self.drive(), DriveTools::Timed)
    }

    /// The by-id name of a port of this board whose name passes `want`: the companion interface
    /// `-if00` first, else the lowest name, so the choice is stable.
    fn port(&self, want: impl Fn(&str) -> bool) -> Option<PathBuf> {
        let mut same: Vec<String> = platform::serial_names()
            .into_iter()
            .filter(|n| port_serial(n) == Some(self.serial.as_str()) && want(n))
            .collect();
        same.sort();
        let i = same.iter().position(|n| n.ends_with("-if00")).unwrap_or(0);
        (i < same.len()).then(|| platform::serial_path(&same.swap_remove(i)))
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
        platform::present(&self.drive())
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
        platform::touch_1200(&port).map_err(|e| {
            Error::from(format!(
                "1200-baud touch of board {} on {} failed: {e}",
                self.serial,
                port.display()
            ))
        })
    }

    fn wait_drive(&mut self) -> Result<()> {
        let drive = self.drive();
        wait_for("the UF2 drive", DRIVE_WAIT_S, || platform::present(&drive))
    }

    fn drive_serial(&mut self) -> Result<String> {
        Ok(self
            .device()?
            .serial()?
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
        let drive = self.device()?;
        let mount = drive.mount()?;
        let path = mount.join(name);
        let shown = drive.shown(&path);
        bounded(&format!("reading {shown}"), READ_S, move || {
            read_capped(&path, &shown, cap, |f| drive.check_read(f, &mount))
        })?
    }

    fn flash_uf2(&mut self, uf2: &[u8]) -> Result<()> {
        let drive = self.device()?;
        let mount = drive.mount()?;
        let data = uf2.to_vec();
        self.write_error = None;
        self.flashed = Some(drive.clone());
        let target = drive.clone();
        let res = bounded("writing the UF2 to the drive", WRITE_S, move || {
            target.recheck(&mount)?;
            write_new(&mount.join("EMBER.UF2"), &data, |f| {
                target.check_file(f, &mount)
            })
        })??;
        if let Err(e) = res {
            // The bootloader resets when the last block lands, so the drive can vanish under
            // the write. Whether the app arrived is decided by the port coming back.
            if !drive.left_after_error() {
                return Err(Error::from(format!("cannot write the UF2: {e}")));
            }
            eprintln!(
                "note: the drive went away during the write ({e}); checking the board restarts"
            );
            self.write_error = Some(e.to_string());
        }
        wait_for("the UF2 drive to leave", DRIVE_WAIT_S, || drive.left())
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
            // The bootloader's own port, where the system still lists it, is not the app's.
            let boot = |n: &str| self.flashed.as_ref().is_some_and(|d| d.has_port(n));
            self.port(|n| !n.contains("_Maint_") && !boot(n)).is_some()
        })
        .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("xtask-drive-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn drive_files_are_read_with_a_cap_and_without_following_links() {
        let read_capped = |p: &Path, cap| super::read_capped(p, "SHOWN", cap, |_| Ok(()));
        let d = dir("read");
        fs::write(d.join("INFO"), b"hello").unwrap();
        assert_eq!(read_capped(&d.join("INFO"), 5).unwrap(), b"hello");
        let e = read_capped(&d.join("INFO"), 4).unwrap_err().to_string();
        assert!(
            e.contains("cannot read SHOWN") && e.contains("longer than 4"),
            "{e}"
        );
        // A file on another drive is not read.
        let e = super::read_capped(&d.join("INFO"), "SHOWN", 5, |_| {
            Err(Error::from("another drive"))
        })
        .unwrap_err()
        .to_string();
        assert!(e.contains("another drive"), "{e}");
        platform::try_symlink(&d.join("INFO"), &d.join("LINK"));
        assert!(
            read_capped(&d.join("LINK"), 100).is_err(),
            "a symlink is refused"
        );
        fs::create_dir(d.join("DIR")).unwrap();
        assert!(read_capped(&d.join("DIR"), 100).is_err());
        #[cfg(unix)]
        {
            let fifo = d.join("FIFO");
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            if matches!(made, Ok(s) if s.success()) {
                let e = read_capped(&fifo, 100).unwrap_err().to_string();
                assert!(e.contains("not a regular file"), "{e}");
            }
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
        write_new(&dest, b"new", |_| Ok(())).unwrap().unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        // A link of that name is removed, not followed.
        fs::remove_file(&dest).unwrap();
        platform::try_symlink(&victim, &dest);
        write_new(&dest, b"uf2", |_| Ok(())).unwrap().unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        assert_eq!(fs::read(&dest).unwrap(), b"uf2");
        assert!(
            !fs::symlink_metadata(&dest)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // A file that turns out to be on another drive gets no data and does not stay.
        let e = write_new(&dest, b"uf2", |f| {
            assert_eq!(f.metadata()?.len(), 0);
            Err(Error::from("another drive"))
        })
        .unwrap_err();
        assert!(e.to_string().contains("another drive"), "{e}");
        assert!(!dest.exists());
        // A failed write is told from a failed check.
        let missing = d.join("missing").join("EMBER.UF2");
        assert!(write_new(&missing, b"uf2", |_| Ok(())).unwrap().is_err());
        fs::remove_dir_all(&d).unwrap();
    }
}
