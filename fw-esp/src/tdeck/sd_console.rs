//! The T-Deck dev and bench builds' USB console (features `verbose-logs`, `sd-bench`; never in
//! the normal image): `sd ...` lines drive the storage task the way the Storage screen does, every
//! other line goes on to the node's CLI unchanged.
//!
//! | line | does |
//! |---|---|
//! | `sd status` | prints the card state and figures |
//! | `sd use` | `UseCard`: create this node's folder on the card |
//! | `sd accept` | `AcceptRollback`: go on with an older card |
//! | `sd backup` / `sd backup id` | `Backup`, without / with the node key |
//! | `sd delete-backup` | `DeleteBackup`: the backup just written (or cancel the running one) |
//! | `sd delete-old` | `DeleteOtherIds` |
//! | `sd dump <n>` | (`sd-bench` only) hex-dumps `BACKUPS/BACKUPnn.AGE` to the log |
//! | `sd rm <n>` | (`sd-bench` only) deletes `BACKUPS/BACKUPnn.AGE` |
//!
//! With `handheld-ota`, `wifi ...` lines drive the on-demand WiFi directly for bench tests
//! (`crate::handheld::wifi`; the UI drives it through the update page's web window):
//!
//! | line | does |
//! |---|---|
//! | `wifi sta` / `wifi hotspot` / `wifi off` | `want(Station)`, `want(Hotspot)`, `want(Off)` |
//! | `wifi hold` / `wifi release` | takes a `Hold::Fetch` / drops the newest hold |
//! | `wifi status` | the WiFi state (the address, never a key), the holds and the internal heap |
//! | `wifi mem` / `wifi mem reset` | internal heap free and lowest (`verbose-logs`), main stack |
//!
//! With `ota-bench` (the update bench; bench only, never in an image for use), the update
//! flow can be driven with no hand on the device (`super::ota_bench`):
//!
//! | line | does |
//! |---|---|
//! | `wifi creds` | the next two lines are the WiFi name and password (never echoed), saved as the update page's form saves them |
//! | `ui key <name>` | one event into the UI's input queue: `enter`, `esc`, `bksp`, `space`, `wake`, `up`, `down`, `left`, `right`, `click` |
//! | `ui type <text>` | one key per character of `<text>` |
//! | `ui state` | the update state, the WiFi, the booted slot and the UI's sheet; BENCH ONLY: the web window's address WITH its code |
//! | `bench panic` | panics (a new image that fails its boots rolls back) |
//!
//! The passphrase of a backup is shown on the screen only (and logged in the `sd-bench` build).

use core::fmt::Write as _;

use em_app::link::UsbConsole;
use em_app::ui_bridge::UI_BRIDGE;
use em_ui::model::{StorageCommand, UiNode as _};
use embermesh::link::Console;

/// Longest line kept.
const LINE_MAX: usize = 200;
/// Bytes waiting for the CLI: room for two whole lines.
const FWD_MAX: usize = 2 * (LINE_MAX + 1);

/// The USB console with the `sd` commands in front of the CLI.
pub struct SdConsole {
    inner: UsbConsole,
    line: heapless::Vec<u8, LINE_MAX>,
    fwd: heapless::Deque<u8, FWD_MAX>,
    last_cr: bool,
    /// The holds taken with `wifi hold`.
    #[cfg(feature = "handheld-ota")]
    holds: heapless::Vec<crate::handheld::wifi::HoldGuard, 4>,
    /// `wifi creds`: the lines still to come (the name, then the password).
    #[cfg(feature = "ota-bench")]
    creds: Creds,
}

/// Where a `wifi creds` entry is.
#[cfg(feature = "ota-bench")]
enum Creds {
    /// No entry.
    Idle,
    /// The next line is the WiFi name.
    Ssid,
    /// The next line is the password; the name came (`None`: longer than a WiFi name).
    Pwd(Option<heapless::Vec<u8, { em_ui::update::SSID_MAX }>>),
}

impl core::fmt::Debug for SdConsole {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SdConsole").finish_non_exhaustive()
    }
}

impl SdConsole {
    /// Wraps `inner`.
    pub fn new(inner: UsbConsole) -> Self {
        Self {
            inner,
            line: heapless::Vec::new(),
            fwd: heapless::Deque::new(),
            last_cr: false,
            #[cfg(feature = "handheld-ota")]
            holds: heapless::Vec::new(),
            #[cfg(feature = "ota-bench")]
            creds: Creds::Idle,
        }
    }

    fn reply(&mut self, text: &[u8]) {
        self.inner.write(b"\r\n  -> ");
        self.inner.write(text);
        self.inner.write(b"\r\n\r\n");
    }

    fn feed(&mut self, b: u8) {
        // CR LF is one line end.
        if b == b'\n' && self.last_cr {
            self.last_cr = false;
            return;
        }
        self.last_cr = b == b'\r';
        match b {
            b'\r' | b'\n' => self.end_line(),
            0x08 | 0x7f => {
                self.line.pop();
            }
            // Over-long input is cut.
            _ => {
                let _ = self.line.push(b);
            }
        }
    }

    fn end_line(&mut self) {
        #[cfg(feature = "ota-bench")]
        if !matches!(self.creds, Creds::Idle) {
            let mut line = self.line.clone();
            // A take would leave the bytes in the buffer's spare room: zero all of it.
            self.line.clear();
            let _ = self.line.resize(LINE_MAX, 0);
            self.line.clear();
            self.creds_line(&mut line);
            return;
        }
        let line = core::mem::take(&mut self.line);
        #[cfg(feature = "ota-bench")]
        if let Some(cmd) = line.strip_prefix(b"ui ") {
            self.ui_command(cmd);
            return;
        }
        #[cfg(feature = "ota-bench")]
        if line.as_slice() == b"bench panic" {
            panic!("ota bench: panic on request");
        }
        if let Some(cmd) = line.strip_prefix(b"sd ") {
            self.command(cmd);
            return;
        }
        #[cfg(feature = "handheld-ota")]
        if let Some(cmd) = line.strip_prefix(b"wifi ") {
            self.wifi_command(cmd);
            return;
        }
        for &c in line.iter().chain(core::iter::once(&b'\r')) {
            // Room for a whole line is checked before reading.
            let _ = self.fwd.push_back(c);
        }
    }

    fn command(&mut self, cmd: &[u8]) {
        let mut node = UI_BRIDGE.handle();
        let c = match cmd {
            b"status" => {
                let s = node.storage();
                let mut r = heapless::String::<200>::new();
                let _ = write!(
                    r,
                    "{:?} total_mb={} free_mb={} messages={} backups={} last_backup={:?} warn={} other_ids={}",
                    s.state,
                    s.total_mb,
                    s.free_mb,
                    s.messages,
                    s.backups,
                    s.last_backup,
                    s.warn,
                    s.other_ids
                );
                self.reply(r.as_bytes());
                return;
            }
            b"use" => StorageCommand::UseCard,
            b"accept" => StorageCommand::AcceptRollback,
            b"backup" => StorageCommand::Backup {
                include_identity: false,
            },
            b"backup id" => StorageCommand::Backup {
                include_identity: true,
            },
            b"delete-backup" => StorageCommand::DeleteBackup,
            b"delete-old" => StorageCommand::DeleteOtherIds,
            #[cfg(feature = "sd-bench")]
            _ if cmd.starts_with(b"dump ") || cmd.starts_with(b"rm ") => {
                let (dump, arg) = match cmd.strip_prefix(b"dump ") {
                    Some(a) => (true, a),
                    None => (false, &cmd[3..]),
                };
                let n = core::str::from_utf8(arg)
                    .ok()
                    .and_then(|t| t.trim().parse::<u8>().ok());
                match n {
                    Some(n) => {
                        let queued = super::sd_task::bench(if dump {
                            super::sd_task::Bench::Dump(n)
                        } else {
                            super::sd_task::Bench::Remove(n)
                        });
                        self.reply(if queued {
                            b"OK (see the log)"
                        } else {
                            b"ERR busy"
                        });
                    }
                    None => self.reply(b"ERR sd: dump <n> | rm <n>"),
                }
                return;
            }
            _ => {
                self.reply(
                    b"ERR sd: status, use, accept, backup, backup id, delete-backup, delete-old",
                );
                return;
            }
        };
        let mut r = heapless::String::<80>::new();
        let _ = match node.storage_command(c) {
            Ok(()) => write!(r, "OK {c:?}"),
            Err(e) => write!(r, "ERR {e:?}"),
        };
        self.reply(r.as_bytes());
    }
}

#[cfg(feature = "handheld-ota")]
impl SdConsole {
    /// A `wifi ...` line (see the module docs). Never prints the SSID, the password or a key.
    fn wifi_command(&mut self, cmd: &[u8]) {
        use crate::handheld::wifi::{self, Hold, WifiWant};
        let mut r = heapless::String::<160>::new();
        match cmd {
            b"sta" => wifi::want(WifiWant::Station),
            b"hotspot" => wifi::want(WifiWant::Hotspot),
            b"off" => wifi::want(WifiWant::Off),
            b"hold" => {
                if self.holds.push(wifi::hold(Hold::Fetch)).is_err() {
                    self.reply(b"ERR wifi: too many holds");
                    return;
                }
            }
            b"release" => {
                self.holds.pop();
            }
            b"status" => {}
            #[cfg(feature = "ota-bench")]
            b"creds" => {
                self.creds = Creds::Ssid;
                self.reply(b"OK send the name, then the password, one line each");
                return;
            }
            b"mem" | b"mem reset" => {
                #[cfg(feature = "verbose-logs")]
                {
                    let (free, low) = wifi::internal_low(cmd == b"mem reset");
                    let _ = write!(r, "internal free={free} low={low}");
                }
                #[cfg(not(feature = "verbose-logs"))]
                let _ = write!(r, "internal free={}", wifi::internal_free());
                if let Some((size, free)) = crate::chip::sysmem::main_stack() {
                    let _ = write!(r, " stack size={size} untouched={free}");
                }
                self.reply(r.as_bytes());
                return;
            }
            _ => {
                self.reply(b"ERR wifi: sta, hotspot, off, hold, release, status, mem, mem reset");
                return;
            }
        }
        let _ = write!(
            r,
            "OK {:?} holds={} internal_free={}",
            wifi::now(),
            wifi::holds(),
            wifi::internal_free()
        );
        self.reply(r.as_bytes());
    }
}

#[cfg(feature = "ota-bench")]
impl SdConsole {
    /// A line of a `wifi creds` entry: the name, then the password. Neither is echoed or
    /// logged; the line buffer is wiped.
    fn creds_line(&mut self, line: &mut heapless::Vec<u8, LINE_MAX>) {
        use zeroize::Zeroize as _;
        match core::mem::replace(&mut self.creds, Creds::Idle) {
            Creds::Idle => {}
            Creds::Ssid => {
                self.creds = Creds::Pwd(heapless::Vec::from_slice(line).ok());
                self.reply(b"OK name taken; now the password");
            }
            Creds::Pwd(ssid) => {
                let r = match ssid {
                    Some(ssid) => super::ota_bench::queue_creds(&ssid, line),
                    None => Err(super::ota_bench::CredsError::Ssid),
                };
                let mut t = heapless::String::<80>::new();
                let _ = match r {
                    Ok(()) => write!(t, "OK queued for the update page's save (see the log)"),
                    Err(e) => write!(t, "ERR {e:?}"),
                };
                self.reply(t.as_bytes());
            }
        }
        line.as_mut_slice().zeroize();
    }

    /// A `ui ...` line (see the module docs).
    fn ui_command(&mut self, cmd: &[u8]) {
        use super::ota_bench;
        if cmd == b"state" {
            let s = ota_bench::state_line();
            self.reply(s.as_bytes());
            return;
        }
        if let Some(name) = cmd.strip_prefix(b"key ") {
            match ota_bench::key(name) {
                Some(ev) if ota_bench::send(ev) => self.reply(b"OK"),
                Some(_) => self.reply(b"ERR input queue full"),
                None => self.reply(
                    b"ERR ui key: enter, esc, bksp, space, wake, up, down, left, right, click",
                ),
            }
            return;
        }
        if let Some(text) = cmd.strip_prefix(b"type ") {
            let mut sent = 0usize;
            for &b in text {
                if let Some(k) = em_ui::Key::from_keyboard_byte(b) {
                    if !ota_bench::send(em_ui::InputEvent::Key(k)) {
                        break;
                    }
                    sent += 1;
                }
            }
            let mut r = heapless::String::<40>::new();
            let _ = if sent == text.len() {
                write!(r, "OK {sent} keys")
            } else {
                write!(r, "ERR input queue full after {sent} keys")
            };
            self.reply(r.as_bytes());
            return;
        }
        self.reply(b"ERR ui: key <name>, type <text>, state");
    }
}

impl Console for SdConsole {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        // One byte at a time, and only while a whole line still fits the forward queue.
        let mut b = [0u8; 1];
        while FWD_MAX - self.fwd.len() > LINE_MAX && self.inner.read(&mut b) == 1 {
            self.feed(b[0]);
        }
        let mut n = 0;
        while n < buf.len() {
            match self.fwd.pop_front() {
                Some(c) => {
                    buf[n] = c;
                    n += 1;
                }
                None => break,
            }
        }
        n
    }

    fn write(&mut self, data: &[u8]) {
        self.inner.write(data);
    }

    fn write_room(&self) -> usize {
        self.inner.write_room()
    }
}
