//! COM ports: opening and setting one up, the 1200-baud touch, and reads and writes that do not
//! block.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Devices::Communication::{
    CLRDTR, COMMTIMEOUTS, DCB, EscapeCommFunction, GetCommState, NOPARITY, ONESTOPBIT,
    SetCommState, SetCommTimeouts,
};
use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;

/// `DCB` bits: binary mode (always set), DTR on, RTS on; no flow control, nothing replaced.
const DCB_FLAGS: u32 = 1 | 1 << 4 | 1 << 12;
/// Milliseconds one write may take before it ends with what it wrote. Long enough for a busy
/// board: a write cut off with no count of what went out would be sent again.
const WRITE_MS: u32 = 1500;

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Opens `com` (`COMn`) for this process alone. The device path works for `COM10` and up too.
pub fn open(com: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(format!(r"\\.\{com}"))
}

/// Sets `baud`, 8 data bits, no parity, 1 stop bit, no flow control, DTR and RTS on.
fn configure(f: &File, baud: u32) -> io::Result<()> {
    let mut dcb = DCB {
        DCBlength: size_of::<DCB>() as u32,
        ..DCB::default()
    };
    // SAFETY: `f` is open and `dcb` is a valid `DCB` with its length set.
    check(unsafe { GetCommState(f.as_raw_handle(), &mut dcb) })?;
    dcb.BaudRate = baud;
    dcb._bitfield = DCB_FLAGS;
    dcb.ByteSize = 8;
    dcb.Parity = NOPARITY;
    dcb.StopBits = ONESTOPBIT;
    // SAFETY: as above.
    check(unsafe { SetCommState(f.as_raw_handle(), &dcb) })
}

/// Whether `e` says that the driver does not take the settings, not that the port went away.
fn settings_refused(e: &io::Error) -> bool {
    e.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
}

/// Sets the open port `f` to 1200 baud with DTR on, then drops DTR and closes it. The firmware
/// resets on the new baud rate itself, so any call here can fail, with one of many codes, because
/// the touch worked: the caller waits for the bootloader's drive, which decides.
///
/// # Errors
///
/// The driver refuses the settings.
pub fn touch(f: File) -> io::Result<()> {
    match configure(&f, 1200) {
        Err(e) if settings_refused(&e) => return Err(e),
        _ => {}
    }
    // SAFETY: `f` is open. A failure means the board has reset already.
    let _ = unsafe { EscapeCommFunction(f.as_raw_handle(), CLRDTR) };
    Ok(())
}

/// An open serial port. Reads and writes do not block: with nothing to do they fail with
/// [`io::ErrorKind::WouldBlock`], as on Linux.
#[derive(Debug)]
pub struct SerialPort(File);

impl SerialPort {
    /// Opens `com` raw at 115200.
    ///
    /// # Errors
    ///
    /// It cannot be opened or set up.
    pub fn open(com: &str) -> io::Result<SerialPort> {
        let f = open(com)?;
        configure(&f, 115_200)?;
        // These values make a read return at once with the bytes that are there, or none.
        let t = COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: 0,
            ReadTotalTimeoutConstant: 0,
            WriteTotalTimeoutMultiplier: 0,
            WriteTotalTimeoutConstant: WRITE_MS,
        };
        // SAFETY: `f` is open and `t` is valid for the call.
        check(unsafe { SetCommTimeouts(f.as_raw_handle(), &t) })?;
        Ok(SerialPort(f))
    }
}

/// No bytes moved, though some were asked for: the call timed out.
fn or_would_block(n: usize, asked: usize) -> io::Result<usize> {
    if n == 0 && asked > 0 {
        Err(io::ErrorKind::WouldBlock.into())
    } else {
        Ok(n)
    }
}

impl Read for SerialPort {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(buf)?;
        or_would_block(n, buf.len())
    }
}

impl Write for SerialPort {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.0.write(data)?;
        or_would_block(n, data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_read_or_write_would_block() {
        let kind = |r: io::Result<usize>| r.unwrap_err().kind();
        assert_eq!(kind(or_would_block(0, 5)), io::ErrorKind::WouldBlock);
        assert_eq!(or_would_block(3, 5).unwrap(), 3);
        assert_eq!(or_would_block(0, 0).unwrap(), 0);
    }

    #[test]
    fn after_the_open_only_refused_settings_fail_the_touch() {
        assert!(settings_refused(&io::Error::from_raw_os_error(87)));
        // The board reset under the call: not ready, a device that does not work or respond, an
        // aborted call, a semaphore time-out, no such device.
        for code in [5, 21, 22, 31, 121, 433, 995, 1117, 1167] {
            let e = io::Error::from_raw_os_error(code);
            assert!(!settings_refused(&e), "{code}");
        }
        assert!(!settings_refused(&io::Error::other("x")));
        assert!(open("COM250").is_err(), "no such port");
    }
}
