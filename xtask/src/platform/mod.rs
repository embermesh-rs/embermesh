//! Everything that differs between Linux and Windows: finding USB ports and drives, the 1200-baud
//! touch, the serial link, private files and directories, safe opens, and the build tools' names
//! and environment.
//!
//! Both systems offer the same functions under the same names, so the callers have no `cfg` of
//! their own. A port or drive is handled as the path [`serial_path`] or [`disk_path`] gives: on
//! Linux its entry under `/dev/serial/by-id` or `/dev/disk/by-id`, on Windows the same by-id name
//! made by [`names`] and looked up again at every use. A board is never handled by a `COMn` or a
//! drive letter alone.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::{Error, Result};

#[cfg(any(windows, test))]
mod names;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

/// How the Linux drive tools are run. Windows needs no tools and makes every check either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveTools {
    /// For `flash`: no time limit, and an error quotes what the tool said.
    Plain,
    /// For `backup`, `restore` and `recover`: a time limit, and only a FAT volume is mounted.
    Timed,
}

/// Runs `f` on another thread and gives up after `secs`: a read or write on a drive or port that
/// has vanished can hang in the kernel, and the tool must not hang with it.
pub fn bounded<T: Send + 'static>(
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
