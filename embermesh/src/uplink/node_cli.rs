//! ZephCore's `uplink.*` console commands of a forwarding node (`app/RepeaterUplink.cpp`,
//! `RepeaterMesh::handleUplinkCommand`), byte for byte.
//!
//! They read and change ZephCore's credential file: WiFi, the main broker and the IATA code,
//! and the enable bit (bit 0 of its `reserved` byte). A change is saved and applies at the next
//! boot (`OK - reboot to apply`); `get uplink.status` says whether one is pending. The WiFi
//! password and the MQTT password can be set but never read back.
//!
//! The line is the bytes received, and a value is stored as given, as ZephCore stores it (a
//! WiFi name need not be UTF-8). A `get` shows a value up to its first byte that is not
//! UTF-8.

use core::fmt::Write;

use heapless::String as HString;

use super::addon::CLI_REPLY_MAX;
use super::{LinkState, ObserverCreds};
use crate::cli::util::{
    WIFI_PSK_RANGE, WIFI_SSID_RANGE, atoi, utf8_prefix, wifi_psk_ok, wifi_ssid_ok,
};
use crate::prefs::cstr_bytes;

/// The help for these commands, one console line each.
pub const NODE_HELP: &[&str] = &[
    "",
    "--- Uplink (saved; applies at the next reboot) ---",
    "set uplink.enable        <on|off>   Publish what this node hears over WiFi and MQTT",
    "set uplink.wifi.ssid     <ssid>     WiFi network",
    "set uplink.wifi.psk      <psk>      WiFi password",
    "set uplink.mqtt.host     <hostname> Main broker",
    "set uplink.mqtt.port     <port>     Main broker port",
    "set uplink.mqtt.tls      <0|1>      Plain or TLS",
    "set uplink.mqtt.user     <username> MQTT username",
    "set uplink.mqtt.password <pass>     MQTT password",
    "set uplink.mqtt.iata     <code>     Location code in the topics",
    "get uplink.<key>                    Any key above but the passwords",
    "get uplink.status                   Enabled, WiFi, MQTT, reboot pending",
];

/// What a command did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeApplied {
    /// Not an `uplink.*` command.
    NotMine,
    /// Answered; nothing changed (a read, or a refused value).
    Shown,
    /// A setting changed: save it; it applies at the next boot.
    Changed,
}

/// `StrHelper::strncpy(dst, val, sizeof(dst))`: at most `dst.len() - 1` bytes, NUL padded.
fn copy_field(dst: &mut [u8], val: &[u8]) {
    dst.fill(0);
    let n = val.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&val[..n]);
}

/// `> %s` of a text field, `(not set)` when its first byte is NUL.
fn shown(r: &mut HString<CLI_REPLY_MAX>, field: &[u8]) {
    let _ = r.push_str("> ");
    match cstr_bytes(field) {
        [] => push_cut(r, "(not set)"),
        s => push_cut(r, utf8_prefix(s)),
    }
}

/// Appends as much of `s` as fits, cut at a character boundary (`snprintf` cuts too).
fn push_cut(r: &mut HString<CLI_REPLY_MAX>, s: &str) {
    let mut n = s.len().min(r.capacity() - r.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    let _ = r.push_str(&s[..n]);
}

/// `unknown config: uplink.<key>`.
fn unknown(r: &mut HString<CLI_REPLY_MAX>, key: &[u8]) {
    let _ = r.push_str("unknown config: uplink.");
    push_cut(r, utf8_prefix(key));
}

/// Runs `line` when it is `get uplink.<key>` or `set uplink.<key> <value>`. `enabled` is the
/// enable bit, `link` the network state, and `reboot_required` whether a change waits for the
/// next boot.
pub fn run(
    line: &[u8],
    creds: &mut ObserverCreds,
    link: LinkState,
    reboot_required: bool,
    r: &mut HString<CLI_REPLY_MAX>,
) -> NodeApplied {
    if let Some(key) = line.strip_prefix(b"get uplink.") {
        get(key, creds, link, reboot_required, r);
        return NodeApplied::Shown;
    }
    let Some(cfg) = line.strip_prefix(b"set uplink.") else {
        return NodeApplied::NotMine;
    };
    let Some(sp) = cfg.iter().position(|&b| b == b' ') else {
        let _ = r.push_str("Error: value required");
        return NodeApplied::Shown;
    };
    let (key, val) = (&cfg[..sp], &cfg[sp + 1..]);
    match key {
        b"enable" => match val {
            b"on" => creds.reserved |= 1,
            b"off" => creds.reserved &= !1,
            _ => {
                let _ = r.push_str("Error: must be on or off");
                return NodeApplied::Shown;
            }
        },
        b"wifi.ssid" if !wifi_ssid_ok(val) => {
            let _ = write!(r, "Error: {WIFI_SSID_RANGE}");
            return NodeApplied::Shown;
        }
        b"wifi.ssid" => copy_field(&mut creds.wifi_ssid, val),
        b"wifi.psk" if !wifi_psk_ok(val) => {
            let _ = write!(r, "Error: {WIFI_PSK_RANGE}");
            return NodeApplied::Shown;
        }
        b"wifi.psk" => copy_field(&mut creds.wifi_psk, val),
        b"mqtt.host" => copy_field(&mut creds.mqtt_host, val),
        b"mqtt.port" => match u16::try_from(atoi(val)) {
            Ok(p) if p != 0 => creds.mqtt_port = p,
            _ => {
                let _ = r.push_str("Error: port range 1-65535");
                return NodeApplied::Shown;
            }
        },
        b"mqtt.tls" => creds.mqtt_tls = u8::from(atoi(val) != 0),
        b"mqtt.user" => copy_field(&mut creds.mqtt_user, val),
        b"mqtt.password" => copy_field(&mut creds.mqtt_password, val),
        b"mqtt.iata" => copy_field(&mut creds.mqtt_iata, val),
        _ => {
            unknown(r, key);
            return NodeApplied::Shown;
        }
    }
    let _ = r.push_str("OK - reboot to apply");
    NodeApplied::Changed
}

fn get(
    key: &[u8],
    c: &ObserverCreds,
    link: LinkState,
    reboot_required: bool,
    r: &mut HString<CLI_REPLY_MAX>,
) {
    let yes_no = |b: bool| if b { "yes" } else { "no" };
    let up_down = |b: bool| if b { "up" } else { "down" };
    let enabled = c.reserved & 1 != 0;
    match key {
        b"enable" => {
            let _ = r.push_str(if enabled { "> on" } else { "> off" });
        }
        b"wifi.ssid" => shown(r, &c.wifi_ssid),
        b"mqtt.host" => shown(r, &c.mqtt_host),
        b"mqtt.port" => {
            let _ = write!(r, "> {}", c.mqtt_port);
        }
        b"mqtt.tls" => {
            let _ = write!(r, "> {}", c.mqtt_tls);
        }
        b"mqtt.user" => shown(r, &c.mqtt_user),
        b"mqtt.iata" => shown(r, &c.mqtt_iata),
        b"status" => {
            let _ = write!(
                r,
                "> enabled={} wifi={} mqtt={} reboot_required={}",
                yes_no(enabled),
                up_down(link.wifi_ready),
                up_down(link.mqtt_connected),
                yes_no(reboot_required)
            );
        }
        _ => unknown(r, key),
    }
}

#[cfg(test)]
mod tests {
    use std::format;
    use std::string::String;

    use super::*;

    const DOWN: LinkState = LinkState {
        wifi_ready: false,
        mqtt_connected: false,
    };

    fn run_line(c: &mut ObserverCreds, line: &str) -> (NodeApplied, String) {
        let mut r = HString::new();
        let a = run(line.as_bytes(), c, DOWN, false, &mut r);
        (a, r.as_str().into())
    }

    #[test]
    fn other_lines_are_not_mine() {
        let mut c = ObserverCreds::defaults();
        for line in [
            "get uplink",
            "set uplink",
            "get mqtt.host",
            "set mqtt1.host x",
            "uplink.enable on",
            "get uplinkx.enable",
        ] {
            assert_eq!(run_line(&mut c, line).0, NodeApplied::NotMine, "{line}");
        }
    }

    #[test]
    fn get_replies_match_zephcore() {
        let mut c = ObserverCreds::BLANK;
        let cases = [
            ("get uplink.enable", "> off"),
            ("get uplink.wifi.ssid", "> (not set)"),
            ("get uplink.mqtt.host", "> (not set)"),
            ("get uplink.mqtt.port", "> 0"),
            ("get uplink.mqtt.tls", "> 0"),
            ("get uplink.mqtt.user", "> (not set)"),
            ("get uplink.mqtt.iata", "> (not set)"),
            (
                "get uplink.status",
                "> enabled=no wifi=down mqtt=down reboot_required=no",
            ),
            // Secrets are not readable: ZephCore has no getter for them.
            ("get uplink.wifi.psk", "unknown config: uplink.wifi.psk"),
            (
                "get uplink.mqtt.password",
                "unknown config: uplink.mqtt.password",
            ),
            ("get uplink.", "unknown config: uplink."),
            ("get uplink.enable x", "unknown config: uplink.enable x"),
        ];
        for (line, want) in cases {
            assert_eq!(
                run_line(&mut c, line),
                (NodeApplied::Shown, want.into()),
                "{line}"
            );
        }
    }

    #[test]
    fn set_replies_and_fields_match_zephcore() {
        let mut c = ObserverCreds::BLANK;
        let ok = (NodeApplied::Changed, String::from("OK - reboot to apply"));
        assert_eq!(run_line(&mut c, "set uplink.enable on"), ok);
        assert_eq!(c.reserved, 1);
        assert_eq!(run_line(&mut c, "get uplink.enable").1, "> on");
        assert_eq!(run_line(&mut c, "set uplink.wifi.ssid My Net"), ok);
        assert_eq!(cstr_bytes(&c.wifi_ssid), b"My Net");
        assert_eq!(run_line(&mut c, "set uplink.wifi.psk pass word"), ok);
        assert_eq!(cstr_bytes(&c.wifi_psk), b"pass word");
        assert_eq!(run_line(&mut c, "set uplink.mqtt.host mqtt.example"), ok);
        assert_eq!(run_line(&mut c, "get uplink.mqtt.host").1, "> mqtt.example");
        assert_eq!(run_line(&mut c, "set uplink.mqtt.port 8883"), ok);
        assert_eq!(c.mqtt_port, 8883);
        assert_eq!(run_line(&mut c, "set uplink.mqtt.tls 7"), ok);
        assert_eq!(c.mqtt_tls, 1);
        assert_eq!(run_line(&mut c, "set uplink.mqtt.tls 0"), ok);
        assert_eq!(c.mqtt_tls, 0);
        assert_eq!(run_line(&mut c, "set uplink.mqtt.user u1"), ok);
        assert_eq!(run_line(&mut c, "set uplink.mqtt.password secret"), ok);
        assert_eq!(cstr_bytes(&c.mqtt_password), b"secret");
        assert_eq!(run_line(&mut c, "set uplink.mqtt.iata AMS"), ok);
        assert_eq!(run_line(&mut c, "get uplink.mqtt.iata").1, "> AMS");
        // An empty value clears a field.
        assert_eq!(run_line(&mut c, "set uplink.mqtt.user "), ok);
        assert_eq!(run_line(&mut c, "get uplink.mqtt.user").1, "> (not set)");
        assert_eq!(run_line(&mut c, "set uplink.enable off"), ok);
        assert_eq!(c.reserved, 0);
    }

    #[test]
    fn the_enable_bit_keeps_the_other_reserved_bits() {
        let mut c = ObserverCreds::BLANK;
        c.reserved = 0x80;
        run_line(&mut c, "set uplink.enable on");
        assert_eq!(c.reserved, 0x81);
        run_line(&mut c, "set uplink.enable off");
        assert_eq!(c.reserved, 0x80);
    }

    #[test]
    fn set_errors_match_zephcore() {
        let mut c = ObserverCreds::BLANK;
        let cases = [
            ("set uplink.enable", "Error: value required"),
            ("set uplink.", "Error: value required"),
            ("set uplink.enable yes", "Error: must be on or off"),
            ("set uplink.enable ", "Error: must be on or off"),
            ("set uplink.mqtt.port 0", "Error: port range 1-65535"),
            ("set uplink.mqtt.port 65536", "Error: port range 1-65535"),
            ("set uplink.mqtt.port -1", "Error: port range 1-65535"),
            ("set uplink.mqtt.port x", "Error: port range 1-65535"),
            ("set uplink.mqtt.ca x", "unknown config: uplink.mqtt.ca"),
            ("set uplink. x", "unknown config: uplink."),
        ];
        for (line, want) in cases {
            assert_eq!(
                run_line(&mut c, line),
                (NodeApplied::Shown, want.into()),
                "{line}"
            );
        }
        assert_eq!(
            c.to_bytes()[..],
            ObserverCreds::BLANK.to_bytes()[..],
            "nothing changed"
        );
    }

    #[test]
    fn long_values_are_cut_to_the_field() {
        let mut c = ObserverCreds::BLANK;
        let long = "x".repeat(200);
        run_line(&mut c, &format!("set uplink.mqtt.host {long}"));
        assert_eq!(cstr_bytes(&c.mqtt_host).len(), 127);
        run_line(&mut c, &format!("set uplink.mqtt.iata {long}"));
        assert_eq!(cstr_bytes(&c.mqtt_iata), b"xxxxxxx");
        // The reply is cut, not dropped.
        let (_, r) = run_line(&mut c, &format!("get uplink.{long}{long}"));
        assert_eq!(r.len(), CLI_REPLY_MAX);
        assert!(r.starts_with("unknown config: uplink.xxx"));
    }

    #[test]
    fn a_wifi_name_or_password_that_cannot_work_is_refused() {
        let mut c = ObserverCreds::BLANK;
        let ok = (NodeApplied::Changed, String::from("OK - reboot to apply"));
        let ssid = "s".repeat(32);
        let psk = "p".repeat(63);
        assert_eq!(
            run_line(&mut c, &format!("set uplink.wifi.ssid {ssid}")),
            ok
        );
        assert_eq!(run_line(&mut c, &format!("set uplink.wifi.psk {psk}")), ok);
        let kept = (c.wifi_ssid, c.wifi_psk);
        assert_eq!(
            run_line(&mut c, &format!("set uplink.wifi.ssid {ssid}s")),
            (
                NodeApplied::Shown,
                "Error: SSID must be 1-32 characters".into()
            )
        );
        for bad in ["1234567".into(), format!("{psk}p")] {
            assert_eq!(
                run_line(&mut c, &format!("set uplink.wifi.psk {bad}")),
                (
                    NodeApplied::Shown,
                    "Error: password must be 8-63 characters".into()
                )
            );
        }
        assert_eq!((c.wifi_ssid, c.wifi_psk), kept, "nothing changed");
        assert_eq!(run_line(&mut c, "set uplink.wifi.psk 12345678"), ok);
        // An empty value still clears the field (an empty password: an open network).
        assert_eq!(run_line(&mut c, "set uplink.wifi.ssid "), ok);
        assert_eq!(run_line(&mut c, "set uplink.wifi.psk "), ok);
        assert_eq!((c.wifi_ssid[0], c.wifi_psk[0]), (0, 0));
    }

    #[test]
    fn values_are_stored_as_the_bytes_received() {
        let mut c = ObserverCreds::BLANK;
        let mut r = HString::new();
        // A Latin-1 network name, as ZephCore stores it: byte for byte.
        let a = run(
            b"set uplink.wifi.ssid caf\xe9 net",
            &mut c,
            DOWN,
            false,
            &mut r,
        );
        assert_eq!(a, NodeApplied::Changed);
        assert_eq!(cstr_bytes(&c.wifi_ssid), b"caf\xe9 net");
        // Shown up to the first byte that is not UTF-8.
        let mut r = HString::new();
        run(b"get uplink.wifi.ssid", &mut c, DOWN, false, &mut r);
        assert_eq!(r.as_str(), "> caf");
        let mut r = HString::new();
        run(
            b"set uplink.wifi.psk \xff\xfe\xff\xfe\xff\xfe\xff\xfe",
            &mut c,
            DOWN,
            false,
            &mut r,
        );
        assert_eq!(cstr_bytes(&c.wifi_psk), b"\xff\xfe".repeat(4));
        let mut r = HString::new();
        run(b"get uplink.\xffx", &mut c, DOWN, false, &mut r);
        assert_eq!(r.as_str(), "unknown config: uplink.");
    }

    #[test]
    fn status_shows_the_link_and_a_pending_reboot() {
        let mut c = ObserverCreds::BLANK;
        c.reserved = 1;
        let mut r = HString::new();
        let link = LinkState {
            wifi_ready: true,
            mqtt_connected: true,
        };
        run(b"get uplink.status", &mut c, link, true, &mut r);
        assert_eq!(
            r.as_str(),
            "> enabled=yes wifi=up mqtt=up reboot_required=yes"
        );
    }
}
