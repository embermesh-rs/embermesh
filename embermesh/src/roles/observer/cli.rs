//! The observer's serial console (ZephCore `main_observer.cpp:131-293`) and its commands
//! (`ObserverMesh::handleCLI`, `ObserverMesh.cpp:292-576`).
//!
//! The console works byte for byte as ZephCore's: each character is echoed, backspace erases
//! (`"\b \b"`), CR and LF each end a line (so a CRLF terminal sends a command and then an empty
//! line, which prints a bare `"\r\n"`), a line holds at most 255 characters and the rest are
//! dropped without echo; the value typed after `set wifi.psk ` or `set mqtt.password ` echoes
//! as `*` (ZephCore echoes it in clear). A finished line runs and prints
//! `"\r\n  -> <reply>\r\n"` (nothing for an empty reply, the banner for `help`), then `"\r\n"`.
//! Replies are cut at 255 bytes, as the 256-byte `snprintf` buffer cuts them.
//!
//! Beyond ZephCore: `set mqtt.tls 2` (TLS with the certificate checked against a stored CA),
//! `set mqtt.ca begin|clear` and `get mqtt.ca`. After `set mqtt.ca begin` the lines that follow
//! are the PEM text, up to an empty line (ESC or Ctrl-C aborts); while pasting, a CRLF pair
//! counts as one line end. A pasted private key is refused.
//! The banner's title says EmberMesh.
//!
//! Also beyond ZephCore: `start ota` and `stop ota` open and close the firmware upload page on
//! the observer's WiFi address (the platform's `Board::ota_start`/`ota_stop`), with the replies
//! of the other roles' CLI.
//!
//! And: `help brokers` and the extra brokers' commands (`mqttN.*`, `mqtt.transport`,
//! `mqtt.auth`, `mqtt.audience`, `mqtt.path`; see [`broker_cli`](crate::uplink::broker_cli)),
//! answered by the uplink add-on. The value typed after `set mqttN.password ` echoes as `*`.

use core::fmt::{self, Write};

use heapless::{String as HString, Vec};
use meshcore::radio::Radio;
use zeroize::Zeroize;

use super::{ObserverRole, modem_of};
use crate::cli::OtaReply;
use crate::cli::util::{atof, atoi, c_str, write_fixed};
use crate::effects::{RebootKind, SaveMask};
use crate::link::Console;
use crate::prefs::{RADIO_BW_MIN_KHZ, cstr_bytes};
use crate::role::{Slot, Sys};
use crate::uplink::addon::{CLI_REPLY_MAX, CliOutcome, UplinkHook};
use crate::uplink::broker_cli::BROKER_HELP;
use crate::uplink::{CA_MAX, ObserverCreds, Reconnect, UplinkPort};

/// ZephCore's `CLI_LINE_BUF_SIZE`.
const LINE_BUF: usize = 256;
/// ZephCore's `CLI_REPLY_SIZE`.
const REPLY_BUF: usize = 256;
/// The banner's `char line[192]`.
const BANNER_LINE_BUF: usize = 192;
/// The lines of the banner before [`BANNER_HELP`]: title, node, key, radio, blank, WiFi, MQTT,
/// IATA.
const BANNER_HEAD: usize = 8;
/// How soon to try again when the console had no room for the next banner line.
pub(super) const BANNER_RETRY_MS: u32 = 10;

/// The banner on its way out. It is longer than a platform's console buffer (the ESP32-S3 USB
/// pipe holds 2 KiB), so it is written a whole line at a time while the console has room, and
/// the rest on later steps. Console input waits until it is out, so replies never land inside
/// it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct BannerOut {
    /// The next line to write, plus one; 0 when no banner is pending (all-zero blank).
    next: u8,
    /// Whether a `"\r\n"` follows the banner (a `help` command ends with it).
    trailer: bool,
    /// The extra brokers' help (`help brokers`) instead of the banner.
    brokers: bool,
}

impl BannerOut {
    /// No banner pending.
    pub(super) const NONE: Self = Self {
        next: 0,
        trailer: false,
        brokers: false,
    };

    /// Whether part of a banner is still to be written.
    pub(super) fn is_active(&self) -> bool {
        self.next != 0
    }
}

/// A `char buf[N]` filled by `snprintf`: at most `N - 1` bytes, the rest dropped. Wiped on drop
/// (a line can hold a password).
pub(super) struct Snp<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Snp<N> {
    pub(super) const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    pub(super) fn bytes(&mut self, b: &[u8]) {
        let room = N.saturating_sub(1).saturating_sub(self.len);
        let n = b.len().min(room);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
    }

    pub(super) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Lets `f` fill the buffer as a `snprintf`-style formatter (at most `N - 1` bytes, its
    /// return value the length written).
    fn fill(&mut self, f: impl FnOnce(&mut [u8]) -> usize) {
        self.len = f(&mut self.buf).min(N.saturating_sub(1));
    }
}

impl<const N: usize> Drop for Snp<N> {
    fn drop(&mut self) {
        self.buf.zeroize();
    }
}

impl<const N: usize> Write for Snp<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.bytes(s.as_bytes());
        Ok(())
    }
}

/// What [`ObsConsole::poll_line`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LineEvent {
    /// A finished line of this many bytes, copied out.
    Line(usize),
    /// ESC or Ctrl-C during a CA paste.
    Abort,
}

/// The console line editor of `process_cli_rx`.
pub(super) struct ObsConsole {
    buf: Vec<u8, LINE_BUF>,
    /// The terminator that ended the last line, until another byte arrives (0 otherwise).
    last_term: u8,
}

impl fmt::Debug for ObsConsole {
    /// The line typed so far can hold a password: only its length is shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObsConsole")
            .field("len", &self.buf.len())
            .finish_non_exhaustive()
    }
}

impl Drop for ObsConsole {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl ObsConsole {
    pub(super) const fn new() -> Self {
        Self {
            buf: Vec::new(),
            last_term: 0,
        }
    }

    fn wipe(&mut self) {
        self.buf.as_mut_slice().zeroize();
        self.buf.clear();
    }

    /// Reads bytes until a line ends, moves it into `out` (empty lines included) and wipes
    /// its own copy; `None` when the input runs out first. Bytes after the line stay in the
    /// console. With `collapse`, the second byte of a CRLF or LFCR pair is skipped instead of
    /// ending an empty line. With `paste`, ESC or Ctrl-C aborts (the line so far is wiped).
    pub(super) fn poll_line(
        &mut self,
        io: &mut dyn Console,
        collapse: bool,
        paste: bool,
        out: &mut [u8; LINE_BUF],
    ) -> Option<LineEvent> {
        let mut one = [0u8; 1];
        while io.read(&mut one) == 1 {
            let byte = one[0];
            match byte {
                0x03 | 0x1B if paste => {
                    self.last_term = 0;
                    self.wipe();
                    return Some(LineEvent::Abort);
                }
                b'\r' | b'\n' => {
                    let prev = core::mem::replace(&mut self.last_term, byte);
                    if collapse && prev != 0 && prev != byte {
                        self.last_term = 0;
                        continue;
                    }
                    let n = self.buf.len();
                    out[..n].copy_from_slice(&self.buf);
                    self.wipe();
                    return Some(LineEvent::Line(n));
                }
                0x7F | 0x08 => {
                    self.last_term = 0;
                    if let Some(last) = self.buf.last_mut() {
                        *last = 0;
                        self.buf.pop();
                        io.write(b"\x08 \x08");
                    }
                }
                _ => {
                    self.last_term = 0;
                    let secret = is_secret_entry(&self.buf);
                    if self.buf.len() < LINE_BUF - 1 && self.buf.push(byte).is_ok() {
                        io.write(if secret {
                            b"*"
                        } else {
                            core::slice::from_ref(&byte)
                        });
                    }
                }
            }
        }
        None
    }
}

/// Commands whose value is a secret: the console echoes `*` for each character typed after
/// them (ZephCore echoes the password itself). `set mqttN.password ` is one too.
const SECRET_PREFIXES: [&[u8]; 2] = [b"set wifi.psk ", b"set mqtt.password "];

/// Whether the next character typed into `line` is part of a secret.
pub(super) fn is_secret_entry(line: &[u8]) -> bool {
    if SECRET_PREFIXES.iter().any(|p| line.starts_with(p)) {
        return true;
    }
    // `set mqtt<digits>.password `.
    line.strip_prefix(b"set mqtt")
        .map(|r| {
            let digits = r.iter().take_while(|b| b.is_ascii_digit()).count();
            digits > 0 && r[digits..].starts_with(b".password ")
        })
        .unwrap_or(false)
}

/// What a command asks the console to print after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listing {
    /// Only the reply.
    Reply,
    /// The banner (`help`, or an empty command).
    Banner,
    /// The extra brokers' help (`help brokers`).
    Brokers,
}

/// Prints `"\r\n  -> <reply>\r\n\r\n"`.
fn finish(io: &mut dyn Console, reply: &[u8]) {
    io.write(b"\r\n  -> ");
    io.write(reply);
    io.write(b"\r\n\r\n");
}

/// `strncpy(dst, val, sizeof(dst) - 1)` into a zeroed field.
fn set_field(dst: &mut [u8], val: &[u8]) {
    dst.fill(0);
    let n = val.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&val[..n]);
}

/// `find_val`: the text after `key` and one space.
fn find_val<'a>(rest: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    rest.strip_prefix(key)?.strip_prefix(b" ")
}

/// A field as `%s` prints it, or `(not set)` when its first byte is NUL.
fn or_not_set(field: &[u8]) -> &[u8] {
    match cstr_bytes(field) {
        [] => b"(not set)",
        s => s,
    }
}

/// `set` bandwidth shorthand: index 0-5.
const BW_TABLE: [f32; 6] = [125.0, 250.0, 500.0, 62.5, 41.7, 31.25];

/// The PEM a CA paste must hold.
const PEM_BEGIN: &[u8] = b"-----BEGIN CERTIFICATE-----";
const PEM_END: &[u8] = b"-----END CERTIFICATE-----";
/// A paste holding this is a private key pasted by mistake: refused, never stored.
const PEM_PRIVATE: &[u8] = b"PRIVATE KEY";

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Where a CA paste stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CaPaste {
    active: bool,
    overflow: bool,
    /// A paste just ended: the LF of its closing CRLF is not an empty line.
    tail: bool,
}

impl CaPaste {
    /// No paste.
    pub(super) const NONE: Self = Self {
        active: false,
        overflow: false,
        tail: false,
    };
}

impl<R: Radio, U: UplinkPort> ObserverRole<R, U> {
    /// Runs every finished console line.
    pub(super) fn service_console(&mut self, sys: &mut Sys<'_>) {
        // A banner still going out comes first; typed lines wait in the console until it is
        // done, so neither their echo nor their reply lands inside it.
        self.pump_banner(&mut *sys.console);
        if self.banner.is_active() {
            return;
        }
        let mut buf = [0u8; LINE_BUF];
        loop {
            let pasting = self.paste.active;
            let collapse = pasting || self.paste.tail;
            let ev = self
                .console
                .poll_line(&mut *sys.console, collapse, pasting, &mut buf);
            let n = match ev {
                None => break,
                Some(LineEvent::Abort) => {
                    self.paste = CaPaste::NONE;
                    self.core.addon.wipe_ca();
                    self.out_save |= SaveMask::UPLINK;
                    finish(&mut *sys.console, b"mqtt.ca paste aborted, CA cleared");
                    continue;
                }
                Some(LineEvent::Line(n)) => n,
            };
            self.paste.tail = false;
            if pasting {
                self.paste_line(&buf[..n], sys);
                buf.zeroize();
                continue;
            }
            if n == 0 {
                sys.console.write(b"\r\n");
                continue;
            }
            let mut reply = Snp::<REPLY_BUF>::new();
            let listing = self.run_command(c_str(&buf[..n]), &mut reply, sys);
            buf.zeroize();
            if listing != Listing::Reply {
                // The banner ends with the line's `"\r\n"`; further input waits for it.
                self.banner = BannerOut {
                    next: 1,
                    trailer: true,
                    brokers: listing == Listing::Brokers,
                };
                self.pump_banner(&mut *sys.console);
                if self.banner.is_active() {
                    break;
                }
                continue;
            } else if !reply.is_empty() {
                sys.console.write(b"\r\n  -> ");
                sys.console.write(reply.as_bytes());
                sys.console.write(b"\r\n");
            }
            sys.console.write(b"\r\n");
        }
    }

    /// One line of a CA paste; the empty line ends it.
    fn paste_line(&mut self, line: &[u8], sys: &mut Sys<'_>) {
        if !line.is_empty() {
            let ca = self.core.addon.ca_mut();
            if ca.extend_from_slice(line).is_err() || ca.push(b'\n').is_err() {
                self.paste.overflow = true;
            }
            sys.console.write(b"\r\n");
            return;
        }
        let paste = core::mem::replace(
            &mut self.paste,
            CaPaste {
                tail: true,
                ..CaPaste::NONE
            },
        );
        let mut reply = Snp::<REPLY_BUF>::new();
        let ca = self.core.addon.ca();
        if paste.overflow {
            let _ = write!(
                reply,
                "ERR mqtt.ca too large (max {CA_MAX} bytes), CA cleared"
            );
        } else if contains(ca, PEM_PRIVATE) {
            reply.bytes(b"ERR mqtt.ca: that is a private key, refused, CA cleared");
        } else if !(contains(ca, PEM_BEGIN) && contains(ca, PEM_END)) {
            reply.bytes(b"ERR mqtt.ca: no PEM certificate, CA cleared");
        } else {
            let _ = write!(reply, "mqtt.ca={} bytes (saved, reconnecting)", ca.len());
        }
        if reply.as_bytes().starts_with(b"ERR") {
            self.core.addon.wipe_ca();
        }
        self.core.addon.mark_ca_dirty();
        self.out_save |= SaveMask::UPLINK;
        self.core.addon.hand_over_ca();
        self.core.addon.reconfigure(Reconnect::Mqtt);
        finish(&mut *sys.console, reply.as_bytes());
    }

    /// `handleCLI` plus the `reboot` and `erase` of `cli_system_command`, the extra brokers'
    /// commands (answered by the uplink add-on) and `help brokers`.
    fn run_command(&mut self, cmd: &[u8], r: &mut Snp<REPLY_BUF>, sys: &mut Sys<'_>) -> Listing {
        match cmd {
            b"reboot" => {
                r.bytes(b"OK - rebooting");
                self.out_reboot = Slot::Full(RebootKind::Normal);
            }
            b"erase" => {
                // The reply goes out before the volume is formatted (after this step).
                r.bytes(b"File system erase: OK - rebooting");
                self.out_factory_reset = true;
                self.out_reboot = Slot::Full(RebootKind::Normal);
            }
            b"start ota" => self.ota_reply(OtaReply::Start(sys.board.ota_start()), r),
            b"stop ota" => self.ota_reply(OtaReply::Stop(sys.board.ota_stop()), r),
            b"help" | b"" => return Listing::Banner,
            b"help brokers" => return Listing::Brokers,
            _ => {
                if self.addon_command(cmd, r) {
                    // Answered by the uplink add-on.
                } else if let Some(key) = cmd.strip_prefix(b"get ") {
                    self.cli_get(key, r, sys);
                } else if let Some(rest) = cmd.strip_prefix(b"set ") {
                    self.cli_set(rest, r, sys);
                } else {
                    r.bytes(b"ERR unknown command (type 'help')");
                }
            }
        }
        Listing::Reply
    }

    /// Offers `cmd` to the uplink add-on (the extra brokers' commands); true when it answered.
    fn addon_command(&mut self, cmd: &[u8], r: &mut Snp<REPLY_BUF>) -> bool {
        let Ok(line) = core::str::from_utf8(cmd) else {
            return false;
        };
        let mut reply = HString::<CLI_REPLY_MAX>::new();
        let out = self.core.addon.cli(line, &mut reply);
        r.bytes(reply.as_bytes());
        // A reply never holds a password, but can hold a user name: wiped like the line.
        let mut bytes = reply.into_bytes();
        bytes.as_mut_slice().zeroize();
        match out {
            CliOutcome::NotMine => false,
            CliOutcome::Done { save } => {
                if save {
                    self.out_save |= SaveMask::UPLINK;
                }
                true
            }
        }
    }

    /// `start ota` / `stop ota`: the replies and reboots of the shared CLI (`cli::OtaReply`).
    fn ota_reply(&mut self, reply: OtaReply, r: &mut Snp<REPLY_BUF>) {
        let _ = write!(r, "{reply}");
        if let Some(k) = reply.reboot() {
            self.out_reboot = Slot::Full(k);
        }
    }

    fn cli_get(&mut self, key: &[u8], r: &mut Snp<REPLY_BUF>, sys: &mut Sys<'_>) {
        let addon = &self.core.addon;
        let c = addon.creds();
        let p = &self.core.prefs;
        match key {
            b"role" => r.bytes(b"observer"),
            b"name" => r.bytes(cstr_bytes(&p.node_name)),
            b"public.key" => r.bytes(addon.pub_hex()),
            b"board" => r.bytes(self.facts.model.unwrap_or("unknown").as_bytes()),
            b"version" => {
                let _ = write!(
                    r,
                    "{} ({})",
                    self.facts.version.unwrap_or_default(),
                    self.facts.build_date.unwrap_or_default()
                );
            }
            b"radio" => {
                r.bytes(b"freq=");
                let _ = write_fixed(r, f64::from(p.freq), 3);
                r.bytes(b" bw=");
                let _ = write_fixed(r, f64::from(p.bw), 1);
                let _ = write!(r, " sf={} cr={} tx={}dBm", p.sf, p.cr, p.tx_power_dbm);
            }
            b"wifi.ssid" => r.bytes(or_not_set(&c.wifi_ssid)),
            b"wifi.status" => r.bytes(if addon.port().link().wifi_ready {
                b"connected"
            } else {
                b"disconnected"
            }),
            b"mqtt.status" => r.bytes(if addon.port().link().mqtt_connected {
                b"connected"
            } else {
                b"disconnected"
            }),
            b"mqtt.host" => r.bytes(or_not_set(&c.mqtt_host)),
            b"mqtt.user" => r.bytes(or_not_set(&c.mqtt_user)),
            b"mqtt.iata" => r.bytes(or_not_set(&c.mqtt_iata)),
            b"mqtt.port" => {
                let _ = write!(r, "{}", c.mqtt_port);
            }
            b"meshtimesync" => {
                let now = sys.env.ms.millis();
                let wall = sys.env.rtc.now();
                let on = p.meshtimesync != 0;
                let ts = &self.core.timesync;
                r.fill(|buf| ts.format_status(now, wall, on, buf));
            }
            b"mqtt.tls" => {
                let _ = write!(r, "{}", c.mqtt_tls);
            }
            b"mqtt.ca" => {
                if addon.ca().is_empty() {
                    r.bytes(b"(not set)");
                } else {
                    let _ = write!(r, "{} bytes", addon.ca().len());
                }
            }
            b"lat" | b"lon" => {
                let v = if key == b"lat" { c.lat_e6 } else { c.lon_e6 };
                if v == 0 {
                    r.bytes(b"(not set)");
                } else {
                    let _ = write_fixed(r, f64::from(v) / 1e6, 6);
                }
            }
            _ => {
                r.bytes(b"ERR unknown key: ");
                r.bytes(key);
            }
        }
    }

    /// The radio settings changed: save the prefs and retune.
    fn radio_changed(&mut self, sys: &mut Sys<'_>) {
        self.out_save |= SaveMask::PREFS;
        sys.radio.set_modem(modem_of(&self.core.prefs));
    }

    /// A credentials field changed: save them and tell the network side.
    fn creds_changed(&mut self, reconnect: Reconnect) {
        self.out_save |= SaveMask::UPLINK;
        self.core.addon.reconfigure(reconnect);
    }

    fn cli_set(&mut self, rest: &[u8], r: &mut Snp<REPLY_BUF>, sys: &mut Sys<'_>) {
        type Field = fn(&mut ObserverCreds) -> &mut [u8];
        // The text settings of the credentials: key, field, reply shows the value, reconnect.
        const TEXT: [(&[u8], Field, bool, Reconnect); 6] = [
            (b"wifi.ssid", |c| &mut c.wifi_ssid, true, Reconnect::Wifi),
            (b"wifi.psk", |c| &mut c.wifi_psk, false, Reconnect::Wifi),
            (b"mqtt.host", |c| &mut c.mqtt_host, true, Reconnect::Mqtt),
            (b"mqtt.user", |c| &mut c.mqtt_user, true, Reconnect::Mqtt),
            (
                b"mqtt.password",
                |c| &mut c.mqtt_password,
                false,
                Reconnect::Mqtt,
            ),
            (b"mqtt.iata", |c| &mut c.mqtt_iata, true, Reconnect::Mqtt),
        ];
        let build_bw_max = self.facts.build.as_ref().map_or(500.0, |b| b.bw_max_khz);
        let p = &mut self.core.prefs;
        if let Some(val) = find_val(rest, b"name") {
            set_field(&mut p.node_name, val);
            r.bytes(b"name=");
            r.bytes(cstr_bytes(&p.node_name));
            self.out_save |= SaveMask::PREFS;
            // The JSON takes the name at once, the client id at the next connect.
            self.core.addon.set_name(cstr_bytes(&p.node_name));
            self.core.addon.reconfigure(Reconnect::None);
        } else if let Some(val) = find_val(rest, b"freq") {
            let mut f = atof(val) as f32;
            // Hz or MHz.
            if f > 1_000_000.0 {
                f /= 1_000_000.0;
            }
            // What the prefs loader accepts back at boot.
            if (300.0..=1000.0).contains(&f) {
                p.freq = f;
                r.bytes(b"freq=");
                let _ = write_fixed(r, f64::from(f), 3);
                r.bytes(b" MHz");
                self.radio_changed(sys);
            } else {
                r.bytes(b"ERR freq must be 300-1000 MHz");
            }
        } else if let Some(val) = find_val(rest, b"sf") {
            let sf = atoi(val);
            if (7..=12).contains(&sf) {
                p.sf = sf as u8;
                let _ = write!(r, "sf={sf}");
                self.radio_changed(sys);
            } else {
                r.bytes(b"ERR sf must be 7-12");
            }
        } else if let Some(val) = find_val(rest, b"bw") {
            let idx = atoi(val);
            let bw = usize::try_from(idx)
                .ok()
                .and_then(|i| BW_TABLE.get(i).copied())
                .unwrap_or_else(|| atof(val) as f32);
            if bw >= RADIO_BW_MIN_KHZ && bw <= build_bw_max {
                p.bw = bw;
                r.bytes(b"bw=");
                let _ = write_fixed(r, f64::from(bw), 2);
                r.bytes(b" kHz");
                self.radio_changed(sys);
            } else {
                r.bytes(b"ERR bw must be 7-500 kHz (or index 0-5)");
            }
        } else if let Some(val) = find_val(rest, b"cr") {
            let cr = atoi(val);
            if (5..=8).contains(&cr) {
                p.cr = cr as u8;
                let _ = write!(r, "cr={cr}");
                self.radio_changed(sys);
            } else {
                r.bytes(b"ERR cr must be 5-8");
            }
        } else if let Some(val) = find_val(rest, b"meshtimesync") {
            match val {
                b"on" | b"off" => {
                    p.meshtimesync = u8::from(val == b"on");
                    r.bytes(b"meshtimesync=");
                    r.bytes(val);
                    self.out_save |= SaveMask::PREFS;
                }
                _ => r.bytes(b"ERR must be on or off"),
            }
        } else if let Some(val) = find_val(rest, b"mqtt.iata")
            && !val.iter().all(u8::is_ascii_alphanumeric)
        {
            // The code goes into the topic: letters and digits only (ZephCore takes anything,
            // `/`, `+` and `#` included).
            r.bytes(b"ERR iata must be letters and digits");
        } else if let Some((key, field, shown, reconnect, val)) = TEXT
            .iter()
            .find_map(|&(k, f, s, rc)| find_val(rest, k).map(|v| (k, f, s, rc, v)))
        {
            let dst = field(self.core.addon.creds_mut());
            set_field(dst, val);
            r.bytes(key);
            if shown {
                r.bytes(b"=");
                r.bytes(cstr_bytes(dst));
                if key == b"mqtt.iata" {
                    r.bytes(b" (topics updated, reconnecting)");
                } else {
                    r.bytes(b" (reconnecting)");
                }
            } else {
                r.bytes(b"=*** (saved, reconnecting)");
            }
            self.creds_changed(reconnect);
        } else if let Some(val) = find_val(rest, b"mqtt.port") {
            let port = atoi(val);
            if (1..=65535).contains(&port) {
                self.core.addon.creds_mut().mqtt_port = port as u16;
                let _ = write!(r, "mqtt.port={port} (reconnecting)");
                self.creds_changed(Reconnect::Mqtt);
            } else {
                r.bytes(b"ERR port must be 1-65535");
            }
        } else if let Some(val) = find_val(rest, b"mqtt.tls") {
            // 0 plain, 2 verify against the CA, anything else TLS without verification.
            let tls = match atoi(val) {
                0 => 0,
                2 => 2,
                _ => 1,
            };
            self.core.addon.creds_mut().mqtt_tls = tls;
            let _ = write!(r, "mqtt.tls={tls} (reconnecting)");
            self.creds_changed(Reconnect::Mqtt);
        } else if let Some(val) = find_val(rest, b"mqtt.ca") {
            match val {
                b"begin" => {
                    // The old CA goes at once, here and on the network side; the paste (or
                    // nothing, if it is aborted) replaces it.
                    self.core.addon.wipe_ca();
                    self.core.addon.hand_over_ca();
                    self.out_save |= SaveMask::UPLINK;
                    self.paste = CaPaste {
                        active: true,
                        ..CaPaste::NONE
                    };
                    r.bytes(b"mqtt.ca: paste the PEM certificate, then an empty line (ESC aborts)");
                }
                b"clear" => {
                    self.core.addon.wipe_ca();
                    self.core.addon.hand_over_ca();
                    r.bytes(b"mqtt.ca cleared (reconnecting)");
                    self.creds_changed(Reconnect::Mqtt);
                }
                _ => r.bytes(b"ERR mqtt.ca: use begin or clear"),
            }
        } else if let Some((is_lat, val)) = find_val(rest, b"lat")
            .map(|v| (true, v))
            .or_else(|| find_val(rest, b"lon").map(|v| (false, v)))
        {
            let d = atof(val);
            let lim = if is_lat { 90.0 } else { 180.0 };
            // ZephCore lets a NaN through (and its int conversion is undefined); it is refused
            // here with the range error.
            if d.is_nan() || d < -lim || d > lim {
                r.bytes(if is_lat {
                    b"ERR lat must be -90..90"
                } else {
                    b"ERR lon must be -180..180"
                });
            } else {
                // Truncates toward zero, as the C cast does.
                let e6 = (d * 1e6) as i32;
                if is_lat {
                    self.core.addon.creds_mut().lat_e6 = e6;
                    r.bytes(b"lat=");
                } else {
                    self.core.addon.creds_mut().lon_e6 = e6;
                    r.bytes(b"lon=");
                }
                let _ = write_fixed(r, d, 6);
                // The position only goes into the self-advert: no reconnect.
                self.creds_changed(Reconnect::None);
            }
        } else {
            r.bytes(b"ERR unknown key");
        }
    }

    /// Starts `print_banner` (with EmberMesh in the title) and writes what fits now; `trailer`
    /// adds the `"\r\n"` that ends a command line. A banner already pending starts over.
    pub(super) fn start_banner(&mut self, trailer: bool, out: &mut dyn Console) {
        self.banner = BannerOut {
            next: 1,
            trailer,
            brokers: false,
        };
        self.pump_banner(out);
    }

    /// Writes the pending banner's next lines, each only whole: the lines while the console
    /// has room for them, then the trailer.
    pub(super) fn pump_banner(&mut self, out: &mut dyn Console) {
        while self.banner.is_active() {
            let mut l = Snp::<BANNER_LINE_BUF>::new();
            if self.banner_line(usize::from(self.banner.next - 1), &mut l) {
                if out.write_room() < l.as_bytes().len() + 2 {
                    return;
                }
                out.write(l.as_bytes());
                out.write(b"\r\n");
                self.banner.next += 1;
            } else {
                if self.banner.trailer {
                    if out.write_room() < 2 {
                        return;
                    }
                    out.write(b"\r\n");
                }
                self.banner = BannerOut::NONE;
            }
        }
    }

    /// Line `i` of the banner (without its CRLF) into `l`; false past the last line. The
    /// link state, name, radio and credentials are read when the line is written.
    fn banner_line(&self, i: usize, l: &mut Snp<BANNER_LINE_BUF>) -> bool {
        if self.banner.brokers {
            return match BROKER_HELP.get(i) {
                Some(s) => {
                    l.bytes(s.as_bytes());
                    true
                }
                None => false,
            };
        }
        let p = &self.core.prefs;
        let c = self.core.addon.creds();
        match i {
            0 => l.bytes(b"\r\n=== EmberMesh Observer ==="),
            1 => {
                l.bytes(b"Node:  ");
                l.bytes(cstr_bytes(&p.node_name));
            }
            2 => {
                l.bytes(b"Key:   ");
                l.bytes(&self.core.addon.pub_hex()[..32]);
                l.bytes(b"...");
            }
            3 => {
                l.bytes(b"Radio: ");
                let _ = write_fixed(l, f64::from(p.freq), 3);
                l.bytes(b" MHz  BW");
                let _ = write_fixed(l, f64::from(p.bw), 1);
                let _ = write!(l, "  SF{}  CR{}  TX{}dBm", p.sf, p.cr, p.tx_power_dbm);
            }
            4 => {}
            5 | 6 => {
                let link = self.core.addon.port().link();
                let (label, up, what, field) = if i == 5 {
                    (
                        &b"WiFi:  "[..],
                        link.wifi_ready,
                        &b"SSID"[..],
                        &c.wifi_ssid[..],
                    )
                } else {
                    (
                        &b"MQTT:  "[..],
                        link.mqtt_connected,
                        &b"host"[..],
                        &c.mqtt_host[..],
                    )
                };
                l.bytes(label);
                // `%-14s`.
                let _ = write!(l, "{:<14}", if up { "CONNECTED" } else { "DISCONNECTED" });
                l.bytes(b" (");
                l.bytes(what);
                l.bytes(b": ");
                l.bytes(match cstr_bytes(field) {
                    [] => b"not set",
                    s => s,
                });
                l.bytes(b")");
            }
            7 => {
                l.bytes(b"IATA:  ");
                l.bytes(match cstr_bytes(&c.mqtt_iata) {
                    [] => b"not set",
                    s => s,
                });
            }
            _ => match BANNER_HELP.get(i - BANNER_HEAD) {
                Some(s) => l.bytes(s.as_bytes()),
                None => return false,
            },
        }
        true
    }
}

/// The fixed part of the banner (`main_observer.cpp:169-215`), with the TLS line and the CA
/// commands of this firmware.
const BANNER_HELP: &[&str] = &[
    "",
    "--- Configure: network ---",
    "set wifi.ssid <name>       WiFi network name",
    "set wifi.psk  <password>   WiFi password (empty = open)",
    "set mqtt.host <hostname>   MQTT broker hostname",
    "set mqtt.port <port>       MQTT broker port (default 8883)",
    "set mqtt.tls  <0|1|2>      TLS: 0 off, 1 on, 2 check the CA (default 1)",
    "set mqtt.ca   <begin|clear> Paste the broker CA (PEM, ends at an empty line) or clear it",
    "set mqtt.user <username>   MQTT username",
    "set mqtt.password <pass>   MQTT password",
    "set mqtt.iata <code>       Location code (e.g. BUD BTS VIE SEA)",
    "help brokers               More brokers, WebSocket and token login",
    "",
    "--- Configure: node ---",
    "set name      <name>       Node display name",
    "set lat       <-90..90>    Latitude, decimal degrees",
    "set lon       <-180..180>  Longitude, decimal degrees",
    "                           (lat+lon+non-default name = self-advert)",
    "set meshtimesync <on|off>  Mesh clock consensus correction",
    "",
    "--- Configure: radio ---",
    "set freq      <MHz|Hz>     300-1000 (e.g. 869.618 or 869618000)",
    "set sf        <7-12>       Spreading factor",
    "set bw        <idx|kHz>    0=125 1=250 2=500 3=62.5 4=41.7 5=31.25",
    "set cr        <5-8>        Coding rate",
    "",
    "--- Query ---",
    "get name                   Node display name",
    "get role                   Node role (observer)",
    "get board                  Board name",
    "get version                Firmware version and build date",
    "get public.key             Node public key (hex)",
    "get radio                  LoRa radio parameters",
    "get lat / get lon          Configured position",
    "get wifi.ssid              Configured WiFi network",
    "get wifi.status            WiFi connection state",
    "get mqtt.status            MQTT connection state",
    "get mqtt.host              MQTT broker hostname",
    "get mqtt.port              MQTT broker port",
    "get mqtt.tls               MQTT TLS on/off",
    "get mqtt.user              MQTT username",
    "get mqtt.iata              Location code",
    "get mqtt.ca                Broker CA size",
    "get meshtimesync           Time-sync consensus state (dry-run)",
    "",
    "--- System ---",
    "reboot                     Restart the node",
    "erase                      Factory reset: erase all settings, then restart",
    "help                       Show this screen",
    "=========================",
];
