//! The real board: the UF2 bootloader drive and the USB ports, found by serial number.
//!
//! Boards are addressed only through `/dev/disk/by-id` and `/dev/serial/by-id`, never by a
//! `/dev/sdX` or `/dev/ttyACMn` name. Every external command and every wait has a time limit.

use std::fs;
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

/// One board, by its USB serial.
pub struct UsbStation {
    serial: String,
}

impl UsbStation {
    /// A station for the board with this serial (already validated by the caller).
    pub fn new(serial: &str) -> UsbStation {
        UsbStation {
            serial: serial.to_owned(),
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
        let path = self.mount()?.join(name);
        let shown = path.clone();
        bounded(&format!("reading {}", shown.display()), READ_S, move || {
            fs::read(&path)
        })?
        .map_err(|e| Error::from(format!("cannot read {}: {e}", shown.display())))
    }

    fn flash_uf2(&mut self, uf2: &[u8]) -> Result<()> {
        let dest = self.mount()?.join("EMBER.UF2");
        let data = uf2.to_vec();
        let drive = self.drive();
        let res = bounded("writing the UF2 to the drive", WRITE_S, move || {
            fs::write(&dest, data)
        })?;
        if let Err(e) = res {
            // The bootloader resets when the last block lands, so the drive can vanish under
            // the write.
            if drive.exists() {
                return Err(Error::from(format!("cannot write the UF2: {e}")));
            }
            eprintln!(
                "note: the drive went away during the write ({e}); checking the board restarts"
            );
        }
        wait_for("the UF2 drive to leave", DRIVE_WAIT_S, || !drive.exists())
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
