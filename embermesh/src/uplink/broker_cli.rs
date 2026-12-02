//! The console commands of the extra brokers, shared by every role that embeds the uplink.
//!
//! Two key forms:
//!
//! * `mqttN.<field>` for broker slot `N` (1 up to the board's limit): `enable`, `host`, `port`,
//!   `transport`, `verify`, `auth`, `user`, `password`, `audience`, `path`, and `status`
//!   (read only). `mqtt0.status` reads the state of the main broker, and `mqtt0.enable` turns
//!   the main broker on or off on its own (it is on by default). That switch is kept with the
//!   extra settings, which ZephCore ignores: ZephCore's own `uplink.enable` still turns the
//!   whole uplink on or off on a forwarding node, and a node moved back to ZephCore uses its
//!   main broker again.
//! * `mqtt.transport`, `mqtt.auth`, `mqtt.audience`, `mqtt.path` and `mqtt.verify`: the
//!   settings of the main broker (slot 0) that ZephCore's credential file has no room for (and
//!   its certificate check, which is TLS byte 2). Its host, port, user, password and TLS byte
//!   stay ZephCore's own `mqtt.*` commands, which the role answers.
//!
//! `get <key>` replies with the bare value (`(not set)` for an empty text, `***` for a set
//! password); `set <key> <value>` replies `<key>=<value> (reconnecting)`, the password as
//! `***`. A role whose changes wait for the next boot (the repeater and room server) gets
//! `(reboot to apply)` in place of `(reconnecting)` and `(stopped)`. A slot at or over the
//! limit gives `ERR broker limit <n>`.
//!
//! The main broker's TLS stays in the credential file's TLS byte, so a node moved back to
//! ZephCore keeps plain or TLS: `set mqtt.transport tls` or `wss` sets the byte to 1 (2 is
//! kept), `tcp` or `ws` sets it to 0; the WebSocket part is kept in the extra settings.
//! `set mqtt.verify on` sets the byte to 2 (TLS with the certificate check), `off` from 2 to 1.
//!
//! Security:
//!
//! * A slot from 1 up whose transport becomes `tls` or `wss` checks the certificate unless
//!   `verify off` is set after. The replies to a transport change and `get mqttN.status` say
//!   `verify=off` for a TLS slot that does not check.
//! * A token sent where the broker is not proven (plain TCP or WebSocket, or TLS without the
//!   check; see [`BrokerCfg::token_exposed`]) can be replayed by whoever reads it until it
//!   expires. Token login is allowed there, but the replies to `auth`, `transport` and `verify`
//!   end with a warning, and `get mqttN.status` says `insecure`.
//! * A remote admin (a command over the mesh) cannot change where a token goes or how it
//!   travels: `audience`, `auth`, `transport` and `verify off` answer `ERR local console only`.
//!   A remote host change clears the slot's audience, so the token names the host dialled.

use core::fmt::Write;

use heapless::String as HString;

use super::addon::CLI_REPLY_MAX;
use super::{
    Auth, BrokerCfg, MAX_BROKERS, ObserverCreds, SlotState, Transport, broker0_from_creds,
    broker0_transport,
};
use crate::cli::util::{atoi, utf8_prefix};
use crate::prefs::cstr_bytes;

/// The help for these commands, one console line each (each under 192 bytes).
pub const BROKER_HELP: &[&str] = &[
    "",
    "--- Extra brokers: N from 1 up to the board's limit ---",
    "set mqttN.enable    <on|off>       Use broker N",
    "set mqttN.host      <hostname>     Broker hostname",
    "set mqttN.port      <port>         Broker port (default: 1883 tcp, 8883 tls, 80 ws, 443 wss)",
    "set mqttN.transport <tcp|tls|ws|wss> Plain, TLS, WebSocket, WebSocket over TLS",
    "set mqttN.verify    <on|off>       Check the certificate against mqtt.ca",
    "set mqttN.auth      <none|password|token> No login, user and password, or a signed token",
    "set mqttN.user      <username>     MQTT username (password login)",
    "set mqttN.password  <pass>         MQTT password (password login)",
    "set mqttN.audience  <aud>          Token audience (empty = the host)",
    "set mqttN.path      <path>         WebSocket path (empty = /mqtt)",
    "get mqttN.<key>                    Any key above; a set password shows as ***",
    "get mqttN.status                   Connection state and queue overruns",
    "get mqtt0.status                   The same for the main broker",
    "set mqtt0.enable    <on|off>       Main broker (default on)",
    "",
    "--- Main broker extras ---",
    "set mqtt.transport  <tcp|tls|ws|wss> tls and wss keep mqtt.tls 2 (CA check)",
    "set mqtt.verify     <on|off>       on: TLS with the CA check (mqtt.tls 2)",
    "set mqtt.auth       <none|password|token> Login mode (default password)",
    "set mqtt.audience   <aud>          Token audience (empty = mqtt.host)",
    "set mqtt.path       <path>         WebSocket path (empty = /mqtt)",
    "",
    "Token login signs with the node key. It waits for network time and needs mqtt.iata.",
    "Send tokens only over tls or wss with verify on: elsewhere they can be replayed.",
    "audience, auth, transport and verify off are set from the local console only.",
    "Every broker shares WiFi, mqtt.iata, the topics and mqtt.ca.",
];

/// One setting of a broker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// The slot is in use.
    Enable,
    /// Host name.
    Host,
    /// TCP port.
    Port,
    /// `tcp`, `tls`, `ws` or `wss`.
    Transport,
    /// Check the certificate against the CA.
    Verify,
    /// `none`, `password` or `token`.
    Auth,
    /// MQTT user name.
    User,
    /// MQTT password.
    Password,
    /// Token audience.
    Audience,
    /// WebSocket path.
    Path,
    /// The connection state (read only).
    Status,
}

impl Field {
    const ALL: [(&'static str, Self); 11] = [
        ("enable", Self::Enable),
        ("host", Self::Host),
        ("port", Self::Port),
        ("transport", Self::Transport),
        ("verify", Self::Verify),
        ("auth", Self::Auth),
        ("user", Self::User),
        ("password", Self::Password),
        ("audience", Self::Audience),
        ("path", Self::Path),
        ("status", Self::Status),
    ];

    fn from_name(s: &str) -> Option<Self> {
        Self::ALL.iter().find(|(n, _)| *n == s).map(|&(_, f)| f)
    }
}

/// A key these commands own: the slot and the field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BrokerKey {
    /// The broker slot; may be over the board's limit (the command then refuses it).
    pub slot: usize,
    /// The setting.
    pub field: Field,
}

/// Parses a key: `mqtt.transport|auth|audience|path|verify` (slot 0), `mqtt0.status|enable`, or
/// `mqttN.<field>` with `N` a decimal number from 1 without leading zeros (a number too large
/// to read counts as [`usize::MAX`]). `None` for every other key.
pub fn parse_key(key: &str) -> Option<BrokerKey> {
    let rest = key.strip_prefix("mqtt")?;
    let (num, name) = rest.split_once('.')?;
    let field = Field::from_name(name)?;
    if num.is_empty() {
        return matches!(
            field,
            Field::Transport | Field::Auth | Field::Audience | Field::Path | Field::Verify
        )
        .then_some(BrokerKey { slot: 0, field });
    }
    if !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if num == "0" {
        return matches!(field, Field::Status | Field::Enable)
            .then_some(BrokerKey { slot: 0, field });
    }
    if num.starts_with('0') {
        return None;
    }
    let slot = num.parse::<usize>().unwrap_or(usize::MAX);
    Some(BrokerKey { slot, field })
}

/// The settings the commands read and change.
#[derive(Debug)]
pub struct BrokerTable<'a> {
    /// ZephCore's credential file: the main broker's host, port, login and TLS byte.
    pub creds: &'a mut ObserverCreds,
    /// The broker slots; entry 0 holds the main broker's extra settings only.
    pub brokers: &'a mut [BrokerCfg; MAX_BROKERS],
    /// How many slots the board runs (1..=[`MAX_BROKERS`]).
    pub cap: usize,
    /// A change reconnects the brokers at once (the observer); otherwise it applies at the
    /// next boot (the repeater and room server), and the replies say so.
    pub live: bool,
}

/// What a command did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    /// Not one of these commands.
    NotMine,
    /// Answered; nothing changed (a read, a refused value, or a set to the value it had).
    Shown,
    /// A setting changed: save it and reconnect the brokers whose settings moved.
    Changed {
        /// A byte of the broker slots changed.
        brokers: bool,
        /// A byte of the credential file changed (the main broker's TLS byte).
        creds: bool,
    },
}

/// Who sent a command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sender {
    /// The local console (USB serial, or a companion app's CLI).
    Local,
    /// A remote admin, over the mesh.
    Remote,
}

/// The reply of a setting a remote admin may not change.
pub const LOCAL_ONLY: &str = "ERR local console only";
/// Appended to the replies that leave a token sent where the broker is not proven.
pub const TOKEN_WARNING: &str = "; WARN token exposed: use tls or wss with verify on";

/// The port a transport uses when none is set.
pub const fn default_port(t: Transport) -> u16 {
    match t {
        Transport::Tcp => 1883,
        Transport::Tls => 8883,
        Transport::Ws => 80,
        Transport::Wss => 443,
    }
}

/// The CLI name of a transport.
pub const fn transport_name(t: Transport) -> &'static str {
    match t {
        Transport::Tcp => "tcp",
        Transport::Tls => "tls",
        Transport::Ws => "ws",
        Transport::Wss => "wss",
    }
}

/// The CLI name of a login mode.
pub const fn auth_name(a: Auth) -> &'static str {
    match a {
        Auth::None => "none",
        Auth::Password => "password",
        Auth::Token => "token",
    }
}

fn parse_transport(v: &str) -> Option<Transport> {
    match v {
        "tcp" => Some(Transport::Tcp),
        "tls" => Some(Transport::Tls),
        "ws" => Some(Transport::Ws),
        "wss" => Some(Transport::Wss),
        _ => None,
    }
}

fn parse_auth(v: &str) -> Option<Auth> {
    match v {
        "none" => Some(Auth::None),
        "password" => Some(Auth::Password),
        "token" => Some(Auth::Token),
        _ => None,
    }
}

fn parse_on_off(v: &str) -> Option<bool> {
    match v {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// Writes the state of a slot as `get mqttN.status` shows it.
pub fn write_slot_state(r: &mut impl Write, s: SlotState) {
    let _ = match s {
        SlotState::Disabled => r.write_str("disabled"),
        SlotState::Waiting => r.write_str("waiting"),
        SlotState::NoClock => r.write_str("no-clock"),
        SlotState::Connecting => r.write_str("connecting"),
        SlotState::Up => r.write_str("up"),
        SlotState::Backoff(secs) => write!(r, "backoff {secs}s"),
        SlotState::Refused(code) => write!(r, "refused {code}"),
    };
}

/// Copies `val` into a NUL-padded field, cut to `dst.len() - 1` bytes at a character boundary.
pub fn set_text(dst: &mut [u8], val: &str) {
    dst.fill(0);
    let mut n = val.len().min(dst.len().saturating_sub(1));
    while !val.is_char_boundary(n) {
        n -= 1;
    }
    dst[..n].copy_from_slice(&val.as_bytes()[..n]);
}

/// A field as text, up to its NUL and its last whole character.
fn text(f: &[u8]) -> &str {
    utf8_prefix(cstr_bytes(f))
}

fn text_or_not_set(f: &[u8]) -> &str {
    match text(f) {
        "" => "(not set)",
        s => s,
    }
}

/// A host or path goes into the TLS name and the WebSocket request line: no spaces or
/// control characters.
fn is_clean(v: &str) -> bool {
    v.bytes().all(|b| b > b' ' && b != 0x7F)
}

/// Runs `line` (`get <key>` or `set <key> <value>`) from `from` when its key is one of these
/// commands. `status` gives a slot's state and queue overruns for `get mqttN.status`.
pub fn run(
    line: &str,
    t: &mut BrokerTable<'_>,
    status: impl Fn(usize) -> (SlotState, u32),
    from: Sender,
    r: &mut HString<CLI_REPLY_MAX>,
) -> Applied {
    let (is_set, rest) = if let Some(rest) = line.strip_prefix("get ") {
        (false, rest)
    } else if let Some(rest) = line.strip_prefix("set ") {
        (true, rest)
    } else {
        return Applied::NotMine;
    };
    let (key, val) = match rest.split_once(' ') {
        Some((k, v)) => (k, Some(v)),
        None => (rest, None),
    };
    let Some(k) = parse_key(key) else {
        return Applied::NotMine;
    };
    let cap = t.cap.clamp(1, MAX_BROKERS);
    if k.slot >= cap {
        let _ = write!(r, "ERR broker limit {cap}");
        return Applied::Shown;
    }
    if !is_set {
        if val.is_some() {
            // `get` takes no value: the role answers it as an unknown key.
            return Applied::NotMine;
        }
        get(k, t, status, r);
        return Applied::Shown;
    }
    let Some(v) = val.filter(|_| k.field != Field::Status) else {
        // `set` without a value, or of the read-only status: the role's unknown key.
        return Applied::NotMine;
    };
    if from == Sender::Remote && !remote_may_set(k.field, v) {
        let _ = r.push_str(LOCAL_ONLY);
        return Applied::Shown;
    }
    let before = t.brokers[k.slot].clone();
    let tls_before = t.creds.mqtt_tls;
    if !set(key, k, v, t, r) {
        return Applied::Shown;
    }
    if from == Sender::Remote && k.field == Field::Host {
        // The token names the host that is dialled, not one a local admin set for another.
        t.brokers[k.slot].audience.fill(0);
    }
    if matches!(k.field, Field::Auth | Field::Transport | Field::Verify)
        && effective(t, k.slot).token_exposed()
    {
        push_cut(r, TOKEN_WARNING);
    }
    let brokers = t.brokers[k.slot] != before;
    let creds = t.creds.mqtt_tls != tls_before;
    if brokers || creds {
        Applied::Changed { brokers, creds }
    } else {
        Applied::Shown
    }
}

/// Whether a remote admin may set `field` to `v`: not where a token goes or how it travels.
fn remote_may_set(field: Field, v: &str) -> bool {
    match field {
        Field::Audience | Field::Auth | Field::Transport => false,
        Field::Verify => v != "off",
        _ => true,
    }
}

/// The slot as it is dialled: slot 0 with the credential file's host, login and TLS byte.
fn effective(t: &BrokerTable<'_>, slot: usize) -> BrokerCfg {
    if slot == 0 {
        broker0_from_creds(t.creds, &t.brokers[0])
    } else {
        t.brokers[slot].clone()
    }
}

/// Appends as much of `s` as fits.
fn push_cut(r: &mut HString<CLI_REPLY_MAX>, s: &str) {
    let mut n = s.len().min(r.capacity() - r.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    let _ = r.push_str(&s[..n]);
}

fn get(
    k: BrokerKey,
    t: &BrokerTable<'_>,
    status: impl Fn(usize) -> (SlotState, u32),
    r: &mut HString<CLI_REPLY_MAX>,
) {
    let b = &t.brokers[k.slot];
    let _ = match k.field {
        Field::Status => {
            let (s, lost) = status(k.slot);
            write_slot_state(r, s);
            let _ = write!(r, " overruns={lost}");
            let e = effective(t, k.slot);
            if e.transport.is_tls() && !e.verify_ca {
                let _ = r.push_str(" verify=off");
            }
            if e.token_exposed() {
                let _ = r.push_str(" insecure");
            }
            Ok(())
        }
        Field::Enable => r.write_str(if b.enabled { "on" } else { "off" }),
        Field::Host => r.write_str(text_or_not_set(&b.host)),
        Field::Port => write!(r, "{}", b.port),
        Field::Transport if k.slot == 0 => {
            r.write_str(transport_name(broker0_transport(t.creds, b)))
        }
        Field::Transport => r.write_str(transport_name(b.transport)),
        Field::Verify => r.write_str(if effective(t, k.slot).verify_ca {
            "on"
        } else {
            "off"
        }),
        Field::Auth => r.write_str(auth_name(b.auth)),
        Field::User => r.write_str(text_or_not_set(&b.user)),
        Field::Password => r.write_str(if b.password[0] == 0 {
            "(not set)"
        } else {
            "***"
        }),
        Field::Audience => r.write_str(text_or_not_set(&b.audience)),
        Field::Path => r.write_str(text_or_not_set(&b.ws_path)),
    };
}

/// Applies `set <key> <v>` and writes the reply; false when the value was refused (the error
/// is the reply).
fn set(
    key: &str,
    k: BrokerKey,
    v: &str,
    t: &mut BrokerTable<'_>,
    r: &mut HString<CLI_REPLY_MAX>,
) -> bool {
    let (after, stopped, saved) = if t.live {
        ("(reconnecting)", "(stopped)", "(saved, reconnecting)")
    } else {
        (
            "(reboot to apply)",
            "(reboot to apply)",
            "(saved, reboot to apply)",
        )
    };
    let b = &mut t.brokers[k.slot];
    // What the reply shows after `<key>=`; `None` once an error is written.
    let shown: Option<&str> = match k.field {
        // Read only; `run` never passes it.
        Field::Status => return false,
        Field::Enable => match parse_on_off(v) {
            Some(on) => {
                b.enabled = on;
                // The main broker's port is the credential file's.
                if on && k.slot != 0 && b.port == 0 {
                    b.port = default_port(b.transport);
                }
                if !on {
                    let _ = write!(r, "{key}=off {stopped}");
                    return true;
                }
                Some("on")
            }
            None => err(r, "ERR must be on or off"),
        },
        Field::Host if !is_clean(v) && !v.is_empty() => {
            err(r, "ERR host must have no spaces or control characters")
        }
        Field::Host => {
            set_text(&mut b.host, v);
            Some(text(&b.host))
        }
        Field::Port => {
            let port = atoi(v.as_bytes());
            match u16::try_from(port) {
                Ok(p) if p != 0 => {
                    b.port = p;
                    let _ = write!(r, "{key}={p} {after}");
                    return true;
                }
                _ => err(r, "ERR port must be 1-65535"),
            }
        }
        Field::Transport => match parse_transport(v) {
            Some(tr) if k.slot == 0 => {
                let c = &mut *t.creds;
                c.mqtt_tls = match (tr.is_tls(), c.mqtt_tls) {
                    (false, _) => 0,
                    (true, 2) => 2,
                    (true, _) => 1,
                };
                b.transport = if tr.is_ws() {
                    Transport::Ws
                } else {
                    Transport::Tcp
                };
                Some(transport_name(tr))
            }
            Some(tr) => {
                // A slot that turns to TLS checks the broker's certificate unless told not to.
                if tr.is_tls() && !b.transport.is_tls() {
                    b.verify_ca = true;
                }
                b.transport = tr;
                if b.port == 0 {
                    b.port = default_port(tr);
                }
                Some(transport_name(tr))
            }
            None => err(r, "ERR transport must be tcp, tls, ws or wss"),
        },
        Field::Verify => match parse_on_off(v) {
            Some(on) if k.slot == 0 => {
                let c = &mut *t.creds;
                c.mqtt_tls = match (on, c.mqtt_tls) {
                    (true, _) => 2,
                    (false, 2) => 1,
                    (false, other) => other,
                };
                Some(if on { "on" } else { "off" })
            }
            Some(on) => {
                b.verify_ca = on;
                Some(if on { "on" } else { "off" })
            }
            None => err(r, "ERR must be on or off"),
        },
        Field::Auth => match parse_auth(v) {
            Some(a) => {
                b.auth = a;
                Some(auth_name(a))
            }
            None => err(r, "ERR auth must be none, password or token"),
        },
        Field::User => {
            set_text(&mut b.user, v);
            Some(text(&b.user))
        }
        Field::Password => {
            set_text(&mut b.password, v);
            let _ = write!(r, "{key}=*** {saved}");
            return true;
        }
        Field::Audience => {
            set_text(&mut b.audience, v);
            Some(text(&b.audience))
        }
        Field::Path if !v.is_empty() && !(v.starts_with('/') && is_clean(v)) => err(
            r,
            "ERR path must start with / and have no spaces or control characters",
        ),
        Field::Path => {
            set_text(&mut b.ws_path, v);
            Some(text(&b.ws_path))
        }
    };
    let Some(s) = shown else {
        return false;
    };
    let _ = write!(r, "{key}={s} {after}");
    if k.field == Field::Transport {
        let e = effective(t, k.slot);
        if e.transport.is_tls() && !e.verify_ca {
            push_cut(r, " verify=off");
        }
    }
    true
}

/// Writes an error reply; `None` so the caller's match arm reads as "no value to show".
fn err(r: &mut HString<CLI_REPLY_MAX>, msg: &str) -> Option<&'static str> {
    let _ = r.push_str(msg);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`Applied`] without the detail of what changed.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum K {
        NotMine,
        Shown,
        Changed,
    }

    struct T {
        creds: ObserverCreds,
        brokers: [BrokerCfg; MAX_BROKERS],
        cap: usize,
        live: bool,
        from: Sender,
    }

    impl T {
        fn new(cap: usize) -> Self {
            Self {
                creds: ObserverCreds::defaults(),
                brokers: core::array::from_fn(|_| BrokerCfg::BLANK),
                cap,
                live: true,
                from: Sender::Local,
            }
        }

        fn run(&mut self, line: &str) -> (K, std::string::String) {
            let (a, r) = self.run_full(line);
            let k = match a {
                Applied::NotMine => K::NotMine,
                Applied::Shown => K::Shown,
                Applied::Changed { .. } => K::Changed,
            };
            (k, r)
        }

        fn run_full(&mut self, line: &str) -> (Applied, std::string::String) {
            let mut r = HString::new();
            let mut t = BrokerTable {
                creds: &mut self.creds,
                brokers: &mut self.brokers,
                cap: self.cap,
                live: self.live,
            };
            let a = run(
                line,
                &mut t,
                |s| (SlotState::Backoff(30), 7 + s as u32),
                self.from,
                &mut r,
            );
            (a, r.as_str().into())
        }

        fn reply(&mut self, line: &str) -> std::string::String {
            self.run(line).1
        }
    }

    #[test]
    fn parse_key_forms() {
        let k = |slot, field| Some(BrokerKey { slot, field });
        assert_eq!(parse_key("mqtt1.host"), k(1, Field::Host));
        assert_eq!(parse_key("mqtt5.status"), k(5, Field::Status));
        assert_eq!(parse_key("mqtt12.port"), k(12, Field::Port));
        assert_eq!(
            parse_key("mqtt99999999999999999999999.port"),
            k(usize::MAX, Field::Port)
        );
        assert_eq!(parse_key("mqtt.transport"), k(0, Field::Transport));
        assert_eq!(parse_key("mqtt.auth"), k(0, Field::Auth));
        assert_eq!(parse_key("mqtt.audience"), k(0, Field::Audience));
        assert_eq!(parse_key("mqtt.path"), k(0, Field::Path));
        assert_eq!(parse_key("mqtt0.status"), k(0, Field::Status));
        assert_eq!(parse_key("mqtt0.enable"), k(0, Field::Enable));
        // ZephCore's own keys and malformed ones are not these commands.
        for bad in [
            "mqtt.host",
            "mqtt.port",
            "mqtt.user",
            "mqtt.password",
            "mqtt.tls",
            "mqtt.iata",
            "mqtt.status",
            "mqtt.ca",
            "mqtt.enable",
            "mqtt0.host",
            "mqtt01.host",
            "mqttx.host",
            "mqtt1.bogus",
            "mqtt1",
            "mqtt1.",
            "wifi.ssid",
            "",
        ] {
            assert_eq!(parse_key(bad), None, "{bad}");
        }
    }

    #[test]
    fn slots_over_the_cap_are_refused() {
        let mut t = T::new(3);
        assert_eq!(
            t.run("set mqtt3.host h"),
            (K::Shown, "ERR broker limit 3".into())
        );
        assert_eq!(t.reply("get mqtt3.status"), "ERR broker limit 3");
        assert_eq!(t.reply("set mqtt6.enable on"), "ERR broker limit 3");
        assert_eq!(t.reply("set mqtt999.host h"), "ERR broker limit 3");
        assert_eq!(t.run("set mqtt2.host h").0, K::Changed);
        assert!(t.brokers[3].host.iter().all(|&b| b == 0));
        // The cap is clamped to the slots there are.
        let mut t = T::new(99);
        assert_eq!(t.reply("set mqtt6.host h"), "ERR broker limit 6");
        assert_eq!(t.run("set mqtt5.host h").0, K::Changed);
        let mut t = T::new(0);
        assert_eq!(t.reply("set mqtt1.host h"), "ERR broker limit 1");
        assert_eq!(
            t.reply("get mqtt0.status"),
            "backoff 30s overruns=7 verify=off"
        );
    }

    #[test]
    fn every_field_of_a_slot() {
        let mut t = T::new(6);
        let cases = [
            (
                "set mqtt2.host broker.example",
                "mqtt2.host=broker.example (reconnecting)",
            ),
            ("set mqtt2.port 8443", "mqtt2.port=8443 (reconnecting)"),
            ("set mqtt2.verify on", "mqtt2.verify=on (reconnecting)"),
            (
                "set mqtt2.transport wss",
                "mqtt2.transport=wss (reconnecting)",
            ),
            ("set mqtt2.auth token", "mqtt2.auth=token (reconnecting)"),
            (
                "set mqtt2.user someone",
                "mqtt2.user=someone (reconnecting)",
            ),
            (
                "set mqtt2.password hunter2",
                "mqtt2.password=*** (saved, reconnecting)",
            ),
            (
                "set mqtt2.audience aud.example",
                "mqtt2.audience=aud.example (reconnecting)",
            ),
            ("set mqtt2.path /mqtt", "mqtt2.path=/mqtt (reconnecting)"),
            ("set mqtt2.enable on", "mqtt2.enable=on (reconnecting)"),
        ];
        for (line, want) in cases {
            assert_eq!(t.run(line), (K::Changed, want.into()), "{line}");
        }
        let b = &t.brokers[2];
        assert!(b.enabled && b.verify_ca);
        assert_eq!(
            (b.transport, b.auth, b.port),
            (Transport::Wss, Auth::Token, 8443)
        );
        for (line, want) in [
            ("get mqtt2.host", "broker.example"),
            ("get mqtt2.port", "8443"),
            ("get mqtt2.transport", "wss"),
            ("get mqtt2.verify", "on"),
            ("get mqtt2.auth", "token"),
            ("get mqtt2.user", "someone"),
            ("get mqtt2.password", "***"),
            ("get mqtt2.audience", "aud.example"),
            ("get mqtt2.path", "/mqtt"),
            ("get mqtt2.enable", "on"),
            ("get mqtt2.status", "backoff 30s overruns=9"),
        ] {
            assert_eq!(t.run(line), (K::Shown, want.into()), "{line}");
        }
        assert_eq!(
            t.run("set mqtt2.enable off"),
            (K::Changed, "mqtt2.enable=off (stopped)".into())
        );
        // An empty slot reads as unset.
        for (line, want) in [
            ("get mqtt1.host", "(not set)"),
            ("get mqtt1.password", "(not set)"),
            ("get mqtt1.audience", "(not set)"),
            ("get mqtt1.path", "(not set)"),
            ("get mqtt1.port", "0"),
            ("get mqtt1.transport", "tcp"),
            ("get mqtt1.auth", "none"),
            ("get mqtt1.enable", "off"),
        ] {
            assert_eq!(t.reply(line), want, "{line}");
        }
    }

    #[test]
    fn the_password_never_shows() {
        let mut t = T::new(3);
        let (_, r) = t.run("set mqtt1.password s3cr3t-value");
        assert!(!r.contains("s3cr3t"));
        let (_, r) = t.run("get mqtt1.password");
        assert_eq!(r, "***");
        assert_eq!(
            ObserverCreds::field_str(&t.brokers[1].password),
            "s3cr3t-value"
        );
        // Clearing it.
        t.run("set mqtt1.password ");
        assert_eq!(t.reply("get mqtt1.password"), "(not set)");
    }

    #[test]
    fn bad_values_change_nothing() {
        let mut t = T::new(3);
        for (line, want) in [
            ("set mqtt1.port 0", "ERR port must be 1-65535"),
            ("set mqtt1.port 65536", "ERR port must be 1-65535"),
            ("set mqtt1.port -1", "ERR port must be 1-65535"),
            ("set mqtt1.port x", "ERR port must be 1-65535"),
            (
                "set mqtt1.transport udp",
                "ERR transport must be tcp, tls, ws or wss",
            ),
            (
                "set mqtt1.auth cert",
                "ERR auth must be none, password or token",
            ),
            ("set mqtt1.verify yes", "ERR must be on or off"),
            ("set mqtt1.enable 1", "ERR must be on or off"),
            (
                "set mqtt1.host a b",
                "ERR host must have no spaces or control characters",
            ),
            (
                "set mqtt1.host a\u{1}",
                "ERR host must have no spaces or control characters",
            ),
            (
                "set mqtt1.path mqtt",
                "ERR path must start with / and have no spaces or control characters",
            ),
            (
                "set mqtt1.path /a b",
                "ERR path must start with / and have no spaces or control characters",
            ),
        ] {
            assert_eq!(t.run(line), (K::Shown, want.into()), "{line}");
        }
        let b = &t.brokers[1];
        assert!(!b.enabled && b.port == 0 && b.host[0] == 0 && b.ws_path[0] == 0);
        // Missing values, extra get values and the read-only status are the role's.
        for line in [
            "set mqtt1.host",
            "set mqtt1.status up",
            "get mqtt1.host x",
            "frob mqtt1.host",
        ] {
            assert_eq!(t.run(line), (K::NotMine, "".into()), "{line}");
        }
    }

    #[test]
    fn defaults_follow_the_transport() {
        let mut t = T::new(6);
        t.run("set mqtt1.transport ws");
        assert_eq!(t.brokers[1].port, 80);
        // A port already set is kept.
        t.run("set mqtt1.transport wss");
        assert_eq!(t.brokers[1].port, 80);
        t.run("set mqtt2.enable on");
        assert_eq!(t.brokers[2].port, 1883);
        t.run("set mqtt3.transport tls");
        assert_eq!(t.brokers[3].port, 8883);
        t.run("set mqtt4.transport wss");
        assert_eq!(t.brokers[4].port, 443);
    }

    #[test]
    fn broker_zero_transport_maps_onto_the_tls_byte() {
        let mut t = T::new(3);
        // Defaults: TLS byte 1, no WebSocket.
        assert_eq!(t.reply("get mqtt.transport"), "tls");
        let steps = [
            ("tcp", 0, Transport::Tcp),
            ("ws", 0, Transport::Ws),
            ("wss", 1, Transport::Ws),
            ("tls", 1, Transport::Tcp),
        ];
        for (v, tls, ext) in steps {
            assert_eq!(
                t.run(&std::format!("set mqtt.transport {v}")),
                (
                    K::Changed,
                    // TLS byte 1 is TLS without the certificate check.
                    std::format!(
                        "mqtt.transport={v} (reconnecting){}",
                        if tls == 1 { " verify=off" } else { "" }
                    )
                )
            );
            assert_eq!(t.creds.mqtt_tls, tls, "{v}");
            assert_eq!(t.brokers[0].transport, ext, "{v}");
            assert_eq!(t.reply("get mqtt.transport"), v);
        }
        // TLS with the CA check is kept by tls and wss.
        t.creds.mqtt_tls = 2;
        t.run("set mqtt.transport wss");
        assert_eq!(t.creds.mqtt_tls, 2);
        t.run("set mqtt.transport tls");
        assert_eq!(t.creds.mqtt_tls, 2);
        t.run("set mqtt.transport ws");
        assert_eq!(t.creds.mqtt_tls, 0);
        // The other broker-0 extras.
        assert_eq!(
            t.reply("set mqtt.auth token"),
            std::format!("mqtt.auth=token (reconnecting){TOKEN_WARNING}")
        );
        assert_eq!(t.reply("get mqtt.auth"), "token");
        assert_eq!(
            t.reply("set mqtt.audience a.example"),
            "mqtt.audience=a.example (reconnecting)"
        );
        assert_eq!(t.reply("get mqtt.audience"), "a.example");
        assert_eq!(t.reply("set mqtt.path /ws"), "mqtt.path=/ws (reconnecting)");
        assert_eq!(t.reply("get mqtt.path"), "/ws");
        assert_eq!(t.brokers[0].ws_path_str(), "/ws");
        // Its host and login stay ZephCore's own commands.
        assert_eq!(t.run("set mqtt.host h").0, K::NotMine);
    }

    #[test]
    fn text_is_cut_at_a_character_boundary() {
        let mut f = [0u8; 4];
        set_text(&mut f, "abcdef");
        assert_eq!(&f, b"abc\0");
        set_text(&mut f, "aé€");
        // "a" + "é" is 3 bytes; the euro sign does not fit.
        assert_eq!(&f, "aé\0".as_bytes());
        set_text(&mut f, "€€");
        assert_eq!(&f, "€\0".as_bytes());
        set_text(&mut f, "");
        assert_eq!(f, [0; 4]);
    }

    #[test]
    fn slot_states_read_as_words() {
        let show = |s| {
            let mut r: HString<32> = HString::new();
            write_slot_state(&mut r, s);
            r
        };
        assert_eq!(show(SlotState::Disabled), "disabled");
        assert_eq!(show(SlotState::Waiting), "waiting");
        assert_eq!(show(SlotState::NoClock), "no-clock");
        assert_eq!(show(SlotState::Connecting), "connecting");
        assert_eq!(show(SlotState::Up), "up");
        assert_eq!(show(SlotState::Backoff(300)), "backoff 300s");
        assert_eq!(show(SlotState::Refused(5)), "refused 5");
    }

    #[test]
    fn a_boot_applied_table_says_reboot_to_apply() {
        let mut t = T::new(3);
        t.live = false;
        let cases = [
            (
                "set mqtt1.host b.example",
                "mqtt1.host=b.example (reboot to apply)",
            ),
            ("set mqtt1.port 1884", "mqtt1.port=1884 (reboot to apply)"),
            (
                "set mqtt1.password pw",
                "mqtt1.password=*** (saved, reboot to apply)",
            ),
            ("set mqtt1.enable on", "mqtt1.enable=on (reboot to apply)"),
            ("set mqtt1.enable off", "mqtt1.enable=off (reboot to apply)"),
            (
                "set mqtt.auth token",
                "mqtt.auth=token (reboot to apply); WARN token exposed: use tls or wss with verify on",
            ),
        ];
        for (line, want) in cases {
            assert_eq!(t.run(line), (K::Changed, want.into()), "{line}");
        }
        // Reads and errors are the same either way.
        assert_eq!(t.reply("get mqtt1.port"), "1884");
        assert_eq!(t.reply("set mqtt1.port 0"), "ERR port must be 1-65535");
    }

    #[test]
    fn a_tls_slot_checks_the_certificate_unless_told_not_to() {
        let mut t = T::new(6);
        // A new TLS slot: verify on.
        assert_eq!(
            t.reply("set mqtt1.transport tls"),
            "mqtt1.transport=tls (reconnecting)"
        );
        assert!(t.brokers[1].verify_ca);
        // Turned off: the transport reply and the status say so.
        t.run("set mqtt1.verify off");
        assert_eq!(
            t.reply("set mqtt1.transport wss"),
            "mqtt1.transport=wss (reconnecting) verify=off"
        );
        assert!(!t.brokers[1].verify_ca, "TLS to TLS keeps the choice");
        assert_eq!(
            t.reply("get mqtt1.status"),
            "backoff 30s overruns=8 verify=off"
        );
        // Back through plain: on again.
        t.run("set mqtt1.transport ws");
        t.run("set mqtt1.transport wss");
        assert!(t.brokers[1].verify_ca);
        // A plain slot shows no verify flag.
        t.run("set mqtt2.transport tcp");
        assert_eq!(t.reply("get mqtt2.status"), "backoff 30s overruns=9");
    }

    #[test]
    fn main_broker_verify_is_tls_byte_two() {
        let mut t = T::new(3);
        assert_eq!(t.reply("get mqtt.verify"), "off");
        assert_eq!(
            t.run_full("set mqtt.verify on"),
            (
                Applied::Changed {
                    brokers: false,
                    creds: true
                },
                "mqtt.verify=on (reconnecting)".into()
            )
        );
        assert_eq!(t.creds.mqtt_tls, 2);
        assert_eq!(t.reply("get mqtt.verify"), "on");
        assert_eq!(t.reply("get mqtt0.status"), "backoff 30s overruns=7");
        t.run("set mqtt.verify off");
        assert_eq!(t.creds.mqtt_tls, 1);
        // Off on a plain broker stays plain; on turns TLS on with the check.
        t.creds.mqtt_tls = 0;
        assert_eq!(t.run("set mqtt.verify off").0, K::Shown);
        assert_eq!(t.creds.mqtt_tls, 0);
        t.run("set mqtt.verify on");
        assert_eq!(t.creds.mqtt_tls, 2);
        assert_eq!(t.reply("set mqtt.verify x"), "ERR must be on or off");
    }

    #[test]
    fn a_token_over_an_unproven_link_is_warned_about() {
        let mut t = T::new(6);
        let warned = |r: &str| r.ends_with(TOKEN_WARNING);
        assert!(warned(&t.reply("set mqtt1.auth token")), "plain tcp");
        assert_eq!(
            t.reply("get mqtt1.status"),
            "backoff 30s overruns=8 insecure"
        );
        assert!(!warned(&t.reply("set mqtt1.transport wss")), "verified wss");
        assert_eq!(t.reply("get mqtt1.status"), "backoff 30s overruns=8");
        assert!(warned(&t.reply("set mqtt1.verify off")));
        assert_eq!(
            t.reply("get mqtt1.status"),
            "backoff 30s overruns=8 verify=off insecure"
        );
        assert!(!warned(&t.reply("set mqtt1.verify on")));
        // Other fields do not warn; password login never does.
        assert!(!warned(&t.reply("set mqtt2.host h")));
        assert!(!warned(&t.reply("set mqtt2.auth password")));
        // The main broker: ZephCore's default TLS byte 1 does not check.
        assert!(warned(&t.reply("set mqtt.auth token")));
        assert!(!warned(&t.reply("set mqtt.verify on")));
        assert!(warned(&t.reply("set mqtt.transport ws")));
        assert_eq!(
            t.reply("get mqtt0.status"),
            "backoff 30s overruns=7 insecure"
        );
    }

    #[test]
    fn a_remote_admin_cannot_redirect_a_token() {
        let mut t = T::new(6);
        t.run("set mqtt1.audience aud.one");
        t.run("set mqtt1.transport wss");
        t.run("set mqtt1.auth token");
        t.from = Sender::Remote;
        for line in [
            "set mqtt1.audience evil",
            "set mqtt1.auth password",
            "set mqtt1.transport ws",
            "set mqtt1.verify off",
            "set mqtt.audience evil",
            "set mqtt.auth none",
            "set mqtt.transport tcp",
            "set mqtt.verify off",
        ] {
            assert_eq!(t.run(line), (K::Shown, LOCAL_ONLY.into()), "{line}");
        }
        let b = &t.brokers[1];
        assert_eq!(
            (b.audience_str(), b.auth, b.transport, b.verify_ca),
            ("aud.one", Auth::Token, Transport::Wss, true)
        );
        // Reads, and the rest of the settings, stay open.
        assert_eq!(t.reply("get mqtt1.audience"), "aud.one");
        assert_eq!(t.run("set mqtt1.verify on").0, K::Shown);
        assert_eq!(t.run("set mqtt1.port 8443").0, K::Changed);
        // A remote host change clears the audience: the token names the host dialled.
        assert_eq!(
            t.run_full("set mqtt1.host other.example"),
            (
                Applied::Changed {
                    brokers: true,
                    creds: false
                },
                "mqtt1.host=other.example (reconnecting)".into()
            )
        );
        assert_eq!(t.reply("get mqtt1.audience"), "(not set)");
        // Locally the audience stays.
        t.from = Sender::Local;
        t.run("set mqtt1.audience aud.one");
        t.run("set mqtt1.host third.example");
        assert_eq!(t.reply("get mqtt1.audience"), "aud.one");
    }

    #[test]
    fn a_set_to_the_value_it_had_changes_nothing() {
        let mut t = T::new(3);
        assert_eq!(
            t.run_full("set mqtt1.host h"),
            (
                Applied::Changed {
                    brokers: true,
                    creds: false
                },
                "mqtt1.host=h (reconnecting)".into()
            )
        );
        assert_eq!(
            t.run_full("set mqtt1.host h"),
            (Applied::Shown, "mqtt1.host=h (reconnecting)".into())
        );
        // The main broker's transport touches both files.
        assert_eq!(
            t.run_full("set mqtt.transport ws").0,
            Applied::Changed {
                brokers: true,
                creds: true
            }
        );
    }

    #[test]
    fn help_lines_fit_the_console_line() {
        for l in BROKER_HELP {
            assert!(l.len() < 190, "{l}");
        }
    }
}
