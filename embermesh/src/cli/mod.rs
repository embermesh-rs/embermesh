//! The ZephCore CLI: upstream command names and ZephCore's reply texts.
//!
//! One entry point, [`handle`], runs a command line for a role and returns the
//! [`Effects`](crate::effects::Effects) the firmware must perform after the reply is out. It
//! ports `helpers/CommonCLI.cpp`, the role wrappers in `app/RepeaterMesh.cpp` and
//! `app/RoomServerMesh.cpp`, and the companion's front end in `app/CompanionMesh.cpp`,
//! `src/main_companion.cpp`, `app/PowerPolicy.cpp` and `app/CompanionWifi.cpp`.
//!
//! # Who may run what
//!
//! The CLI itself decides only between *local* (`sender_ts == 0`: USB console, the companion
//! app's CLI command) and *remote* (non-zero `sender_ts`: a text message over the mesh). The
//! caller checks who is allowed to send remote commands at all, as ZephCore does:
//!
//! * repeater and room server: only a client whose ACL entry is **admin**
//!   (`client->isAdmin()`, `PERM_ACL_ADMIN`); guests get login and telemetry, never the CLI. The
//!   caller also drops a replayed or older `sender_timestamp` and only accepts text types
//!   plain, CLI-data and CLI-command.
//! * companion: only a contact whose flags carry the remote-CLI permission
//!   (`isRemoteCLIAllowed`, flag `0x10`). Even then [`handle`] answers `Unknown command` to
//!   every command outside upstream's companion set (see `roles::is_upstream_companion_command`).
//!
//! Commands that [`handle`] refuses when `sender_ts != 0` (they fall through exactly as in
//! ZephCore, so most reply `Unknown command`, `??: <key>` or `unknown config: ...`):
//! `get acl`, `get prv.key`, `set freq`, `log` (dump), `stats-core`, `stats-radio`,
//! `stats-packets`, `erase`, `start gdfu.proxy`.
//! On a companion also every ZephCore-only command (`start ota`, `erase`, `get/set prv.key`,
//! `clkreboot`, `v.*`, `autoshutdown`, `help`, ...). `get public.key`, `set prv.key`,
//! `password`, `reboot`, `poweroff` and the rest are open to a remote admin.
//!
//! # Replies
//!
//! The reply is truncated to the caller's buffer: 160 bytes for a remote reply
//! ([`REMOTE_REPLY_MAX`], the packet's text field), 255 for a local one ([`LOCAL_REPLY_MAX`]).
//! A request tag (`ab|cmd`, third byte `|`, command longer than four bytes) is stripped from the
//! command and reflected at the start of the reply.

use heapless::String;
use meshcore::txt::is_blank;

use crate::effects::{Effects, SaveMask};

mod common;
#[cfg(any(test, feature = "pa-fan"))]
mod fan;
pub mod host;
mod low_batt;
pub mod offgrid;
mod region;
mod roles;
pub(crate) mod util;

pub use host::{
    CliCaps, CliHost, CoreStats, DcState, DfuSupport, GpsFixStats, GpsInfo, GpsState, Neighbor,
    OTA_AP_KEY_LEN, OtaApKey, OtaReply, OtaStart, OtaStartedReply, OtaStop, PacketStats,
    PowerSaving, RadioActive, RadioStats, Role, RotateError, SettingValue,
};
pub use region::{RegionLoad, RegionState};

use util::Rep;

/// Reply size of a remote command: the text of one mesh message.
pub const REMOTE_REPLY_MAX: usize = 160;
/// Reply size of a local command (`CLI_REPLY_SIZE` less the terminator).
pub const LOCAL_REPLY_MAX: usize = 255;

/// The companion's reply to `get wifi.pwd` from the app's CLI over TCP (WiFi), which has no
/// authentication: the password is never sent there. An EmberMesh addition; over USB and
/// Bluetooth the command answers as upstream.
pub const WIFI_PWD_REFUSED: &str = "> Err - not available over WiFi";

/// The companion's reply to a CLI command it refuses from the app over TCP (WiFi), which has no
/// authentication (`set find.allow`, `set wifi.keyexport`, `erase`).
pub const REFUSED_OVER_WIFI: &str = "Err - not available over WiFi";

/// The companion's reply to `start dfu`, `poweroff` and `shutdown` from the app over TCP (WiFi):
/// after these somebody may have to go to the node, so a link without authentication cannot run
/// them. An EmberMesh addition; over USB and Bluetooth they answer as upstream.
pub const HALT_REFUSED_OVER_WIFI: &str = "Err - not available over WiFi, use USB or Bluetooth";

/// One command in flight.
pub(crate) struct Cx<'a> {
    pub(crate) host: &'a mut dyn CliHost,
    pub(crate) sender_ts: u32,
    pub(crate) r: Rep,
    /// Bytes of the reply the request tag uses; the C code's `reply` pointer sits here.
    pub(crate) base: usize,
    pub(crate) fx: Effects,
}

impl<'a> Cx<'a> {
    fn new(host: &'a mut dyn CliHost, sender_ts: u32) -> Self {
        Self {
            host,
            sender_ts,
            r: Rep::new(LOCAL_REPLY_MAX + 3),
            base: 0,
            fx: Effects::NONE,
        }
    }

    /// `replyCap()`: bytes a handler may write at the reply, terminator included.
    pub(crate) fn reply_cap(&self) -> usize {
        if self.sender_ts == 0 {
            LOCAL_REPLY_MAX + 1
        } else {
            REMOTE_REPLY_MAX + 1 - self.base.min(REMOTE_REPLY_MAX)
        }
    }

    /// Reflects a request tag and sizes the reply limit for it.
    fn set_tag(&mut self, tag: &[u8]) {
        self.r.push_bytes(tag);
        self.base = self.r.len();
        let limit = self.base + self.reply_cap() - 1;
        self.r.set_limit(limit);
    }

    /// `CommonCLI::savePrefs`: a node configured by hand stops sending local adverts it never
    /// asked for (interval under 60 minutes means off).
    pub(crate) fn save_prefs(&mut self) {
        let p = self.host.prefs_mut();
        if u32::from(p.advert_interval) * 2 < 60 {
            p.advert_interval = 0;
        }
        self.fx.save |= SaveMask::PREFS;
    }
}

/// Replaces the reply with formatted text.
macro_rules! reply {
    ($cx:expr, $($arg:tt)*) => {
        $cx.r.set($cx.base, format_args!($($arg)*))
    };
}
pub(crate) use reply;

/// Replaces the reply with a fixed string (`strcpy(reply, ...)`).
macro_rules! say {
    ($cx:expr, $text:expr) => {
        $cx.r.set_str($cx.base, $text)
    };
}
pub(crate) use say;

pub(crate) use util::Buf;

/// Runs one command line.
///
/// `sender_ts` is 0 for a local caller and the sender's timestamp for a mesh message (the
/// caller has checked the sender's permission, see the module docs). The reply text is written
/// to `reply`, cut to its capacity; it is empty when the command has none. Never panics on any
/// input; the work is bounded by the command length (at most the first NUL-terminated part is
/// used).
pub fn handle<const N: usize>(
    cmd: &str,
    sender_ts: u32,
    reply: &mut String<N>,
    host: &mut dyn CliHost,
) -> Effects {
    handle_bytes(cmd.as_bytes(), sender_ts, reply, host)
}

/// As [`handle`] for raw message text. Text after the first byte that is not valid UTF-8 is
/// dropped (ZephCore would process the raw bytes; replies are UTF-8 only).
pub fn handle_bytes<const N: usize>(
    cmd: &[u8],
    sender_ts: u32,
    reply: &mut String<N>,
    host: &mut dyn CliHost,
) -> Effects {
    run::<N, true>(cmd, sender_ts, reply, host)
}

/// As [`handle_bytes`] for a firmware without the repeater's `filter` commands (companion, room
/// server, sensor): the filter's dispatch is not compiled into the image at all.
pub fn handle_bytes_no_filter<const N: usize>(
    cmd: &[u8],
    sender_ts: u32,
    reply: &mut String<N>,
    host: &mut dyn CliHost,
) -> Effects {
    run::<N, false>(cmd, sender_ts, reply, host)
}

fn run<const N: usize, const FILTER: bool>(
    cmd: &[u8],
    sender_ts: u32,
    reply: &mut String<N>,
    host: &mut dyn CliHost,
) -> Effects {
    reply.clear();
    let cmd = util::utf8_prefix(util::c_str(cmd)).as_bytes();
    let role = host.caps().role;
    let mut cx = Cx::new(host, sender_ts);
    match role {
        Role::Companion => roles::companion(&mut cx, cmd),
        // The sensor front end branches inside `server`.
        Role::Repeater | Role::RoomServer | Role::Sensor => {
            roles::server::<FILTER>(&mut cx, cmd, role)
        }
    }
    let text = cx.r.as_str();
    let mut n = text.len().min(N);
    while !text.is_char_boundary(n) {
        n -= 1;
    }
    // `n` is within the capacity of `reply`, which was just cleared.
    let _ = reply.push_str(&text[..n]);
    cx.fx
}

/// Whether the line is empty or only whitespace (`StrHelper::isBlank`).
pub(crate) fn is_blank_line(line: &[u8]) -> bool {
    is_blank(line)
}

#[cfg(test)]
mod tests;
