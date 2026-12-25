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
//! | `wifi sta` / `wifi hotspot` / `wifi off` | `want(Station)`, `want(Hotspot)`, `want(Off)` (off also wipes a hotspot key) |
//! | `wifi hold` / `wifi release` | takes a `Hold::Fetch` / drops the newest hold |
//! | `wifi status` | the WiFi state (the address, never a key), the holds and the internal heap |
//! | `wifi mem` / `wifi mem reset` | internal heap free and lowest (`verbose-logs`), main stack |
//!
//! With `ota-bench` (the update bench; bench only, never in an image for use), the update
//! flow can be driven with no hand on the device (`super::ota_bench`):
//!
//! | line | does |
//! |---|---|
//! | `wifi creds` | the next two lines are the WiFi name and password (never echoed), saved as the update page's form saves them; an empty name line, or [`CREDS_TIMEOUT_S`] without a line, cancels the entry |
//! | `ota url` | the next two lines are the update URL and its expected SHA-256 (64 hex digits, or an empty line for none; never echoed), saved as the form saves them; an empty URL line clears the URL |
//! | `ui key <name>` | one event into the UI's input queue: `enter`, `esc`, `bksp`, `space`, `wake`, `up`, `down`, `left`, `right`, `click`. `bksp` cancels a dialog or sheet; `esc` leaves a page, but does nothing on a question such as "Use this card?" |
//! | `ui type <text>` | one key per character of `<text>` |
//! | `ui state` | the update state, the WiFi, the booted slot and the UI's sheet, with `layers=` (which sheet, dialog or toast shows, by kind only) and `shot=` (whether `ui shot` would take this page); BENCH ONLY: the web window's address WITH its code |
//! | `ui shot` | a picture of what the UI draws, as `EMSHOT` lines (`em_ui::shot`, `super::ota_shot`): the UI's drawing, not the panel or the backlight. Refused with one line on a page or dialog that can show a secret (backup passphrase, update page with its web upload code, hotspot key and WiFi password form, QR code, Bluetooth PIN). The picture shows whatever the allowed pages show: messages, contact names and positions, and anything typed or received (a password somebody wrote in a chat included): keep it out of shared logs, issues and commits. Host side: `tdeck-ota.sh shot [--allow-git] <MAC> [file.png]` |
//! | `ui shot resend <list>` / `ui shot done` | the lines asked for again (`3,5-9` or `all`; the picture is held for a short time), / drop the held picture |
//! | `bench panic` | panics (a new image that fails its boots rolls back) |
//! | `bench wrong <n>` | counts `n` wrong web codes from `n` made-up addresses (the window's total limit on a one-host bench) |
//!
//! With `ota-bench` or `lua-bench`, `ui strips 1` and `ui strips 2` draw with one or two strip
//! buffers and log the times of every full frame, and `ui strips off` ends the log
//! (`super::strips::bench`).
//!
//! With `lua-bench` (bench only), `lua ...` lines drive the test apps (`super::app_bench`).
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
    /// When the `wifi creds` entry last moved on (it is dropped after [`CREDS_TIMEOUT_S`]).
    #[cfg(feature = "ota-bench")]
    creds_at: embassy_time::Instant,
}

/// Seconds a `wifi creds` entry waits for its next line before it is dropped, so an
/// interrupted entry never takes a later command line as a name or password.
#[cfg(feature = "ota-bench")]
pub const CREDS_TIMEOUT_S: u64 = 15;

/// Where a `wifi creds` entry is.
#[cfg(feature = "ota-bench")]
enum Creds {
    /// No entry.
    Idle,
    /// The next line is the WiFi name.
    Ssid,
    /// The next line is the password; the name came (`None`: longer than a WiFi name). The
    /// name is wiped when the entry ends.
    Pwd(Option<zeroize::Zeroizing<heapless::Vec<u8, { em_ui::update::SSID_MAX }>>>),
    /// `ota url`: the next line is the update URL.
    Url,
    /// `ota url`: the next line is the expected SHA-256 (empty: none); the URL came (wiped
    /// when the entry ends).
    UrlSha(zeroize::Zeroizing<heapless::Vec<u8, LINE_MAX>>),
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
            #[cfg(feature = "ota-bench")]
            creds_at: embassy_time::Instant::MIN,
        }
    }

    /// The bench writes a reply in one piece, so that a log line of another task cannot land in
    /// the middle of it (a picture's lines must not be mixed with it). Images for use keep the
    /// three writes.
    #[cfg(feature = "ota-bench")]
    fn reply(&mut self, text: &[u8]) {
        let mut out: heapless::Vec<u8, 1024> = heapless::Vec::new();
        if out.extend_from_slice(b"\r\n  -> ").is_ok()
            && out.extend_from_slice(text).is_ok()
            && out.extend_from_slice(b"\r\n\r\n").is_ok()
        {
            self.inner.write(&out);
        } else {
            self.reply_parts(text);
        }
    }

    #[cfg(not(feature = "ota-bench"))]
    fn reply(&mut self, text: &[u8]) {
        self.reply_parts(text);
    }

    fn reply_parts(&mut self, text: &[u8]) {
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
            use zeroize::Zeroize as _;
            let mut line = self.line.clone();
            // A take would leave the bytes in the buffer: wipe all of it (the copy is wiped by
            // `creds_line`).
            self.line.zeroize();
            self.creds_line(&mut line);
            return;
        }
        let line = core::mem::take(&mut self.line);
        #[cfg(any(feature = "ota-bench", feature = "lua-bench"))]
        if let Some(arg) = line.strip_prefix(b"ui strips") {
            self.reply(super::strips::bench::command(arg));
            return;
        }
        #[cfg(feature = "ota-bench")]
        if let Some(cmd) = line.strip_prefix(b"ui ") {
            self.ui_command(cmd);
            return;
        }
        #[cfg(feature = "ota-bench")]
        if line.as_slice() == b"bench panic" {
            panic!("ota bench: panic on request");
        }
        #[cfg(feature = "ota-bench")]
        if let Some(n) = line.strip_prefix(b"bench wrong ") {
            self.bench_wrong(n);
            return;
        }
        #[cfg(feature = "ota-bench")]
        if line.as_slice() == b"ota url" {
            self.creds = Creds::Url;
            self.creds_at = embassy_time::Instant::now();
            self.reply(b"OK send the URL, then the SHA-256 (or an empty line), one line each");
            return;
        }
        #[cfg(feature = "lua-bench")]
        if let Some(cmd) = line.strip_prefix(b"lua ") {
            let r = super::app_bench::command(core::str::from_utf8(cmd).unwrap_or(""));
            self.reply(r.as_bytes());
            return;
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
            // Off also wipes a live hotspot's key, as every hotspot close does.
            #[cfg(feature = "handheld-hotspot")]
            b"off" => {
                wifi::want(WifiWant::Off);
                wifi::stop_hotspot();
            }
            #[cfg(not(feature = "handheld-hotspot"))]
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
                self.creds_at = embassy_time::Instant::now();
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
            wifi::now_keyless(),
            wifi::holds(),
            wifi::internal_free()
        );
        self.reply(r.as_bytes());
    }
}

#[cfg(feature = "ota-bench")]
impl SdConsole {
    /// A line of a `wifi creds` entry: the name, then the password. Neither is echoed or
    /// logged; the line and the name are wiped where they lie (never moved, so no copy stays
    /// behind). An empty name cancels the entry (an empty password is an open network's).
    fn creds_line(&mut self, line: &mut heapless::Vec<u8, LINE_MAX>) {
        use zeroize::Zeroize as _;
        match &mut self.creds {
            Creds::Idle => {}
            Creds::Ssid if line.is_empty() => {
                self.end_creds();
                self.reply(b"ERR wifi creds: cancelled (no name)");
            }
            Creds::Ssid => {
                // Built in place, so the name is never copied through a temporary.
                self.creds = Creds::Pwd(Some(zeroize::Zeroizing::new(heapless::Vec::new())));
                if let Creds::Pwd(slot) = &mut self.creds
                    && let Some(v) = slot.as_mut()
                    && v.extend_from_slice(line).is_err()
                {
                    // Longer than a WiFi name: refused when the password comes.
                    *slot = None;
                }
                self.creds_at = embassy_time::Instant::now();
                self.reply(b"OK name taken; now the password");
            }
            Creds::Url => {
                self.creds = Creds::UrlSha(zeroize::Zeroizing::new(heapless::Vec::new()));
                if let Creds::UrlSha(url) = &mut self.creds {
                    // A line is at most LINE_MAX bytes: it fits.
                    let _ = url.extend_from_slice(line);
                }
                self.creds_at = embassy_time::Instant::now();
                self.reply(b"OK URL taken; now the SHA-256 or an empty line");
            }
            Creds::UrlSha(url) => {
                let r = super::ota_bench::queue_url(url, line);
                self.end_creds();
                let mut t = heapless::String::<80>::new();
                let _ = match r {
                    Ok(()) => write!(t, "OK queued for the update page's save (see the log)"),
                    Err(e) => write!(t, "ERR {e:?}"),
                };
                self.reply(t.as_bytes());
            }
            Creds::Pwd(ssid) => {
                let r = match ssid.as_deref() {
                    Some(ssid) => super::ota_bench::queue_creds(ssid, line),
                    None => Err(super::ota_bench::CredsError::Ssid),
                };
                self.end_creds();
                let mut t = heapless::String::<80>::new();
                let _ = match r {
                    Ok(()) => write!(t, "OK queued for the update page's save (see the log)"),
                    Err(e) => write!(t, "ERR {e:?}"),
                };
                self.reply(t.as_bytes());
            }
        }
        line.zeroize();
    }

    /// Ends a `wifi creds` entry: the name is wiped in place, then dropped.
    fn end_creds(&mut self) {
        use zeroize::Zeroize as _;
        match &mut self.creds {
            Creds::Pwd(Some(ssid)) => ssid.zeroize(),
            Creds::UrlSha(url) => url.zeroize(),
            _ => {}
        }
        self.creds = Creds::Idle;
    }

    /// Drops a `wifi creds` entry that waited [`CREDS_TIMEOUT_S`] for its next line, with what
    /// was typed of that line.
    fn expire_creds(&mut self) {
        use zeroize::Zeroize as _;
        if matches!(self.creds, Creds::Idle)
            || self.creds_at.elapsed() < embassy_time::Duration::from_secs(CREDS_TIMEOUT_S)
        {
            return;
        }
        self.end_creds();
        self.line.zeroize();
        self.reply(b"ERR entry timed out; send `wifi creds` or `ota url` again");
    }

    /// `bench wrong <n>` (see the module docs).
    fn bench_wrong(&mut self, n: &[u8]) {
        let n = core::str::from_utf8(n)
            .ok()
            .and_then(|t| t.trim().parse::<u8>().ok());
        let Some(n) = n.filter(|&n| n > 0) else {
            self.reply(b"ERR bench wrong <1..255>");
            return;
        };
        let mut t = heapless::String::<120>::new();
        let _ = match crate::handheld::ota::bench_wrong_codes(n) {
            Some(crate::pure::handheld_ota::web::Route::Reject { status, body }) => {
                write!(t, "OK {n} wrong codes counted; the last: {status} {body}")
            }
            other => write!(t, "OK {n} wrong codes counted; the last: {other:?}"),
        };
        self.reply(t.as_bytes());
    }

    /// A `ui shot ...` line (`sub` is what follows `shot`): the UI task takes the request, and
    /// the lines of the picture follow on their own (see `super::ota_shot`). The reply is at
    /// once; a refusal or a picture comes as `EMSHOT` lines.
    fn shot_command(&mut self, sub: &[u8]) {
        use super::ota_shot::{self, Request};
        let sub = sub.strip_prefix(b" ").unwrap_or(sub);
        match sub {
            b"" => {
                if ota_shot::request(Request::Shot) {
                    self.reply(b"OK shot requested (the picture comes as lines of its own; a refusal as one)");
                } else {
                    self.reply(b"ERR shot: busy, try again");
                }
            }
            b"done" => {
                if ota_shot::request(Request::Done) {
                    self.reply(b"OK");
                } else {
                    self.reply(b"ERR shot: busy, try again");
                }
            }
            _ => {
                let list = sub
                    .strip_prefix(b"resend ")
                    .and_then(|l| core::str::from_utf8(l).ok())
                    .and_then(em_ui::shot::parse_ranges);
                let Some(ranges) = list else {
                    self.reply(b"ERR ui shot: (nothing) | resend <list or all> | done");
                    return;
                };
                if !ota_shot::held() {
                    self.reply(b"ERR shot: no picture held; take one with `ui shot`");
                } else if ota_shot::request(Request::Resend(ranges)) {
                    self.reply(b"OK");
                } else {
                    self.reply(b"ERR shot: busy, try again");
                }
            }
        }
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
        if let Some(sub) = cmd.strip_prefix(b"shot") {
            self.shot_command(sub);
            return;
        }
        self.reply(b"ERR ui: key <name>, type <text>, state, shot, strips");
    }
}

impl Console for SdConsole {
    fn read(&mut self, buf: &mut [u8]) -> usize {
        // One byte at a time, and only while a whole line still fits the forward queue.
        #[cfg(feature = "ota-bench")]
        self.expire_creds();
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
