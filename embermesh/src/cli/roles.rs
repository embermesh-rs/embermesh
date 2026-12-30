//! The role front ends around the common CLI: the repeater's and room server's
//! `handleCommand` (`app/RepeaterMesh.cpp`, `app/RoomServerMesh.cpp`) and the companion's
//! (`app/CompanionMesh.cpp`, `src/main_companion.cpp`, `app/PowerPolicy.cpp`,
//! `app/CompanionWifi.cpp`).

use core::fmt::Write;

use super::common::handle_command;
use super::host::Role;
use super::region;
use super::util::{
    WIFI_PSK_RANGE, WIFI_SSID_RANGE, atoi, from_hex, skip_space, strtol, utf8_prefix, wifi_psk_ok,
    wifi_ssid_ok, write_hex,
};
use super::{Buf, Cx, is_blank_line, reply, say};
use crate::effects::SaveMask;
use crate::ext::power_policy::{
    ALERT_MAX_CELL_MV, AutoShutdownError, PowerConfig, parse_auto_shutdown_mv, per_pack,
};
use crate::prefs::BATTERY_ALERT_BOARD_DEFAULT;
use meshcore::txt::strncpy;

/// Splits a request tag: a command longer than four bytes whose third byte is `|` has its first
/// three bytes reflected at the start of the reply.
fn take_tag(command: &[u8]) -> (&[u8], &[u8]) {
    if command.len() > 4 && command[2] == b'|' {
        command.split_at(3)
    } else {
        (&[], command)
    }
}

fn skip_leading_spaces(s: &[u8]) -> &[u8] {
    skip_space(s)
}

/// Repeater, room server and sensor: `RepeaterMesh::handleCommand`,
/// `RoomServerMesh::handleCommand` and the upstream sensor's `SensorMesh::handleCommand` (`io`;
/// there is no "magic" example command). `setperm` takes both formats and `get acl` is local.
pub(crate) fn server<const FILTER: bool>(cx: &mut Cx<'_>, command: &[u8], role: Role) {
    // A `region load` in progress takes every line first; an unindented name-like line aborts
    // it and runs as a command.
    let mut command = command;
    let active = cx.host.regions().is_some_and(|s| s.load.is_active());
    if active {
        match region::load_line(cx, command) {
            Some(cmd) => command = cmd,
            None => return,
        }
    }
    // Blank line: nothing to run (the USB reader forwards them so `region load` can commit).
    if is_blank_line(command) {
        return;
    }
    let command = skip_leading_spaces(command);
    let (tag, command) = take_tag(command);
    cx.set_tag(tag);

    if FILTER && filter_cli(cx, command) {
        // answered
    } else if command.starts_with(b"setperm ") {
        setperm(cx, &command[8..]);
    } else if cx.sender_ts == 0 && command == b"get acl" {
        cx.host.console_write(b"ACL:\r\n");
        let mut lines = heapless::Vec::<(u8, [u8; 32]), 64>::new();
        cx.host.for_each_acl(&mut |perms, key| {
            if perms != 0 {
                let _ = lines.push((perms, *key));
            }
        });
        for (perms, key) in &lines {
            let mut line = Buf::<100>::new(100);
            let _ = write!(line, "{perms:02X} ");
            write_hex(&mut line, key);
            let _ = line.write_char('\n');
            cx.host.console_write(line.as_str().as_bytes());
        }
        cx.r.truncate(cx.base);
    } else if role == Role::Repeater && command.starts_with(b"discover.neighbors") {
        let sub = skip_space(&command[18..]);
        if sub.is_empty() && super::common::refuse_tx(cx) {
            // refused: the reply is set
        } else if sub.is_empty() {
            cx.fx.discover_neighbors = true;
            say!(cx, "OK - Discover sent");
        } else {
            say!(cx, "Err - discover.neighbors has no options");
        }
    } else if role == Role::Sensor && (command == b"io" || command.starts_with(b"io ")) {
        sensor_io(cx, command);
    } else if matches!(role, Role::Sensor | Role::RoomServer) && command.starts_with(b"neighbors") {
        // `SensorMesh::formatNeighborsReply` / ZephCore `RoomServerMesh::formatNeighborsReply`
        // (RoomServerMesh.cpp:1123): neither keeps a neighbour table.
        say!(cx, "not supported");
    } else if role == Role::RoomServer && command.starts_with(b"room.post") {
        let msg = skip_space(&command[9..]);
        if msg.is_empty() {
            say!(cx, "Err - empty message");
        } else {
            cx.host.room_post(utf8_prefix(msg));
            say!(cx, "OK");
        }
    } else if matches!(role, Role::Sensor | Role::RoomServer)
        && command.starts_with(b"set repeat on")
    {
        // Neither ever forwards (upstream 8579c667, 481f72ca; ZephCore `SensorMesh.cpp:656`).
        say!(cx, "ERR - repeat now deprecated");
    } else {
        handle_command(cx, command);
    }
}

/// `filter ...` (ZephCore 1.19.1 `RepeaterMesh::handleCommand`, before every other command): the
/// dead-pair filter. The switch is a pref; the table is kept and grows whether it is on or off.
/// The reply has the room of a remote reply less the request tag, for a local command too. False
/// if the line is not a filter command.
fn filter_cli(cx: &mut Cx<'_>, command: &[u8]) -> bool {
    let Some((save, text)) = cx.host.filter_command(command, cx.base) else {
        return false;
    };
    cx.fx.save |= save;
    cx.r.set_str(cx.base, text);
    true
}

/// The sensor's `io` (MeshCore 1.19: the whole word, `io` or `io <args>`): `io` replies the
/// board's GPIO word in hex; `io <hex>` writes it, `io r|s|t <hex>` resets, sets or toggles the
/// given bits; all reply the word read back. Unreadable hex is `Err - bad params`. A board
/// without GPIO ignores writes and reads 0, as upstream's base class does.
fn sensor_io(cx: &mut Cx<'_>, command: &[u8]) {
    if let Some(args) = command.strip_prefix(b"io ") {
        let g = cx.host.gpio();
        let op = args.first().copied().unwrap_or(0);
        let bits = if matches!(op, b'r'..=b't') {
            &args[1..]
        } else {
            args
        };
        let (v, ok) = strtoul_hex(bits);
        if !ok {
            say!(cx, "Err - bad params");
            return;
        }
        cx.host.set_gpio(match op {
            b'r' => g & !v,
            b's' => v | g,
            b't' => v ^ g,
            _ => v,
        });
    }
    let g = cx.host.gpio();
    reply!(cx, "{g:x}");
}

/// `setperm <perms hex> <pubkey hex>` (app) or `setperm <pubkey hex> <perms decimal>` (Arduino).
fn setperm(cx: &mut Cx<'_>, args: &[u8]) {
    let Some(sp) = args.iter().position(|&b| b == b' ') else {
        say!(cx, "Err - bad params");
        return;
    };
    let (first, second) = (&args[..sp], &args[sp + 1..]);
    // A first part of one or two characters is the permissions.
    let (hex, perms) = if first.len() <= 2 {
        (second, strtoul_hex(first).0 as u8)
    } else {
        (first, atoi(second) as u8)
    };
    let hex_len = hex.len().min(64);
    let key_len = hex_len / 2;
    let mut key = [0u8; 32];
    if from_hex(&mut key[..key_len], hex) {
        if cx.host.apply_permissions(&key[..key_len], perms) {
            cx.fx.save |= SaveMask::ACL;
            say!(cx, "OK");
        } else {
            say!(cx, "Err - invalid params");
        }
    } else {
        say!(cx, "Err - bad pubkey");
    }
}

/// `strtoul(s, nullptr, 16)` and whether it read a digit, so that `sscanf(s, "%x") == 1` is the
/// flag: leading white space, an optional sign and `0x`, then hex digits; the rest is ignored.
/// A value over 32 bits saturates; a minus sign negates.
fn strtoul_hex(s: &[u8]) -> (u32, bool) {
    let mut i = s
        .iter()
        .take_while(|b| matches!(**b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r'))
        .count();
    let neg = s.get(i) == Some(&b'-');
    if matches!(s.get(i), Some(b'-' | b'+')) {
        i += 1;
    }
    if s.get(i) == Some(&b'0')
        && matches!(s.get(i + 1), Some(b'x' | b'X'))
        && s.get(i + 2).is_some_and(u8::is_ascii_hexdigit)
    {
        i += 2;
    }
    let start = i;
    let mut v: u32 = 0;
    while let Some(d) = s.get(i).and_then(|&b| char::from(b).to_digit(16)) {
        v = v.saturating_mul(16).saturating_add(d);
        i += 1;
    }
    (if neg { v.wrapping_neg() } else { v }, i > start)
}

/// The commands upstream's companion handles; a remote contact reaches nothing else.
fn is_upstream_companion_command(cmd: &[u8]) -> bool {
    // `get wifi.pwd` is left out (upstream has it): a remote contact never reads the WiFi
    // password.
    const EXACT: [&[u8]; 39] = [
        b"get radio",
        b"get freq",
        b"get af",
        b"get dutycycle",
        b"get int.thresh",
        b"get cad",
        b"get radio.rxgain",
        b"get tx",
        b"get rxdelay",
        b"get agc.reset.interval",
        b"get path.hash.mode",
        b"get multi.acks",
        b"get txdelay",
        b"get direct.txdelay",
        b"reboot",
        b"poweroff",
        b"shutdown",
        b"get name",
        b"set wifi.clear",
        b"get wifi.ssid",
        b"get wifi.enabled",
        b"get wifi.status",
        b"get wifi.ip",
        b"board",
        b"ver",
        b"get tz.offset",
        // MeshCore 1.19 also reaches the Bluetooth name, the ADC multiplier, the buzzer (boards
        // without one answer `Unknown command`) and the gps commands.
        b"get ble.name",
        b"set ble.name",
        b"get adc.multiplier",
        b"get buzzer",
        b"gps",
        b"gps fix",
        b"gps period",
        b"gps firstfix",
        b"gps fix_stats",
        b"gps diag",
        // The GPS guard's read-only forms (ZephCore's `CompanionMesh` list, its guard builds).
        b"gps guard",
        b"gps fence",
        b"gps ref",
    ];
    const PREFIX: [&[u8]; 27] = [
        b"set radio ",
        b"set af ",
        b"set dutycycle ",
        b"set int.thresh ",
        b"set cad ",
        b"set radio.rxgain ",
        b"get tx ",
        b"set tx ",
        b"set rxdelay ",
        b"set agc.reset.interval ",
        b"set path.hash.mode ",
        b"set multi.acks ",
        b"set txdelay ",
        b"set direct.txdelay ",
        b"set name ",
        b"set pin ",
        b"set wifi.ssid ",
        b"set wifi.pwd ",
        b"set wifi.enabled ",
        b"set tz.offset ",
        b"set ble.name ",
        // Upstream matches these three by prefix too (`memcmp`), so any tail is its form.
        b"gps once",
        b"gps on",
        b"gps off",
        b"gps period ",
        b"gps firstfix ",
        b"gps sync",
    ];
    if let Some(arg) = cmd.strip_prefix(b"set adc.multiplier ") {
        // Upstream reads a number; the calibration forms are this port's.
        return !(arg.starts_with(b"target") || arg.starts_with(b"full"));
    }
    if let Some(arg) = cmd.strip_prefix(b"set buzzer ") {
        // Upstream takes `on` and `off` only; the modes are this port's (see `companion`).
        return arg == b"on" || arg == b"off";
    }
    EXACT.contains(&cmd) || PREFIX.iter().any(|p| cmd.starts_with(p))
}

/// Companion: `CompanionMesh::handleCommand` and `companion_cli_exec`.
pub(crate) fn companion(cx: &mut Cx<'_>, command: &[u8]) {
    let command = skip_leading_spaces(command);
    let (tag, command) = take_tag(command);
    cx.set_tag(tag);
    let remote = cx.sender_ts != 0;

    if remote
        && cx.host.caps().buzzer
        && command.starts_with(b"set buzzer ")
        && !is_upstream_companion_command(command)
    {
        // Upstream's reply to any other `set buzzer` form; this port's modes stay local.
        say!(cx, "Error: state must be on or off");
    } else if remote && !is_upstream_companion_command(command) {
        // The caller appends `Unknown command` to whatever (the reflected tag) is there.
    } else if !companion_extras(cx, command) {
        handle_command(cx, command);
    }
    // A remote command that leaves no reply is answered `Unknown command` by the caller;
    // locally the empty reply is simply not printed.
    if remote && cx.r.len() == cx.base {
        cx.r.push_str("Unknown command");
    }
}

/// `handle_vcontact_cli`, `PowerPolicy::handleCommand` and `companion_wifi_cli`, in that order.
/// True if the line was one of them.
fn companion_extras(cx: &mut Cx<'_>, line: &[u8]) -> bool {
    vcontact_cli(cx, line)
        || power_policy_cli(cx, line)
        || wifi_cli(cx, line)
        || screen_wake_cli(cx, line)
}

const HELP_HEAD: &str = "Companion extras (get|set):\r\n";

fn vcontact_cli(cx: &mut Cx<'_>, line: &[u8]) -> bool {
    if line == b"help" || line == b"?" {
        // There is no global help: only the companion extras are listed.
        cx.r.truncate(cx.base);
        cx.r.push_str(HELP_HEAD);
        if cx.host.caps().auto_shutdown {
            cx.r.push_str(" autoshutdown <mV>, 0 = off\r\n");
        }
        cx.r.push_str(" v.contact on|off\r\n v.batteryalert <mV>|0|default");
        if cx.host.caps().screen_wake {
            cx.r.push_str("\r\n screen.wake on|off");
        }
        return true;
    }
    if line == b"get v.contact" {
        let on = cx.host.prefs().v_contact_enabled != 0;
        say!(
            cx,
            if on {
                "v.contact: on"
            } else {
                "v.contact: off"
            }
        );
        return true;
    }
    if let Some(arg) = line.strip_prefix(b"set v.contact ") {
        let arg = skip_space(arg);
        let en = match arg {
            b"on" | b"1" => true,
            b"off" | b"0" => false,
            _ => {
                say!(cx, "ERROR: use on|off|1|0");
                return true;
            }
        };
        let was = cx.host.prefs().v_contact_enabled != 0;
        cx.host.prefs_mut().v_contact_enabled = u8::from(en);
        cx.fx.save |= SaveMask::PREFS;
        if en != was {
            cx.host.vcontact_changed(en);
            if !en {
                // The app drops the contact, and its flags with it.
                cx.host.prefs_mut().v_contact_flags = 0;
            }
        }
        say!(
            cx,
            if en {
                "OK - v.contact on"
            } else {
                "OK - v.contact off"
            }
        );
        return true;
    }
    // The contact overflow exists only on the on-device UI build (the T-Deck); elsewhere these
    // are unknown commands, as on ZephCore. The pref itself is read and written everywhere.
    #[cfg(any(test, feature = "ui-tap"))]
    if overflow_cli(cx, line) {
        return true;
    }
    if line == b"get v.batteryalert" {
        let pref = cx.host.prefs().v_battery_alert_mv;
        if pref == 0 {
            say!(cx, "v.batteryalert: off");
        } else if pref == BATTERY_ALERT_BOARD_DEFAULT {
            let t = alert_threshold_mv(cx);
            reply!(cx, "v.batteryalert: default ({t} mV)");
        } else {
            reply!(cx, "v.batteryalert: {pref} mV");
        }
        return true;
    }
    if let Some(arg) = line.strip_prefix(b"set v.batteryalert ") {
        let arg = skip_space(arg);
        let v: u16 = if arg.starts_with(b"default") {
            BATTERY_ALERT_BOARD_DEFAULT
        } else {
            // Numbers only, as for autoshutdown. The limit is one cell's; the reading and the
            // threshold are the whole pack's.
            let max = per_pack(ALERT_MAX_CELL_MV, cx.host.caps().battery_cells());
            let (n, used) = strtol(arg);
            let tail_ok = arg[used..]
                .iter()
                .all(|b| matches!(b, b' ' | b'\r' | b'\n' | b'\t'));
            if !arg.first().is_some_and(u8::is_ascii_digit) || !tail_ok || n > max.into() {
                reply!(cx, "ERROR: use 0 (off), 1-{max} mV, or default");
                return true;
            }
            n as u16
        };
        cx.host.prefs_mut().v_battery_alert_mv = v;
        cx.fx.save |= SaveMask::PREFS;
        cx.fx.rearm_battery_alert = true;
        if v == 0 {
            say!(cx, "OK - v.batteryalert off");
        } else if v == BATTERY_ALERT_BOARD_DEFAULT {
            let t = alert_threshold_mv(cx);
            reply!(cx, "OK - v.batteryalert default ({t} mV)");
        } else {
            reply!(cx, "OK - v.batteryalert {v} mV");
        }
        return true;
    }
    false
}

/// `get`/`set contacts.overflow` (on-device UI builds only). Returns whether `line` was one.
#[cfg(any(test, feature = "ui-tap"))]
fn overflow_cli(cx: &mut Cx<'_>, line: &[u8]) -> bool {
    if line == b"get contacts.overflow" {
        let on = cx.host.prefs().contact_overflow != 0;
        say!(
            cx,
            if on {
                "contacts.overflow: on"
            } else {
                "contacts.overflow: off"
            }
        );
        return true;
    }
    if let Some(arg) = line.strip_prefix(b"set contacts.overflow ") {
        let en = match skip_space(arg) {
            b"on" | b"1" => true,
            b"off" | b"0" => false,
            _ => {
                say!(cx, "ERROR: use on|off|1|0");
                return true;
            }
        };
        cx.host.prefs_mut().contact_overflow = u8::from(en);
        cx.fx.save |= SaveMask::PREFS;
        say!(
            cx,
            if en {
                "OK - contacts.overflow on"
            } else {
                "OK - contacts.overflow off"
            }
        );
        return true;
    }
    false
}

fn alert_threshold_mv(cx: &Cx<'_>) -> u16 {
    let p = cx.host.prefs();
    PowerConfig {
        auto_shutdown_mv: if cx.host.caps().auto_shutdown {
            p.auto_shutdown_mv
        } else {
            0
        },
        v_battery_alert_mv: p.v_battery_alert_mv,
        alert_enabled: true,
        cells: cx.host.caps().battery_cells(),
    }
    .alert_threshold_mv()
}

fn power_policy_cli(cx: &mut Cx<'_>, line: &[u8]) -> bool {
    if !cx.host.caps().auto_shutdown {
        return false;
    }
    if line == b"get autoshutdown" {
        let mv = cx.host.prefs().auto_shutdown_mv;
        if mv == 0 {
            say!(cx, "autoshutdown: off");
        } else {
            reply!(cx, "autoshutdown: {mv} mV");
        }
        return true;
    }
    if let Some(arg) = line.strip_prefix(b"set autoshutdown ") {
        match parse_auto_shutdown_mv(utf8_prefix(arg)) {
            Err(AutoShutdownError::NotANumber) => {
                say!(cx, "ERROR: numbers only (0 = off, 1-5000 mV)")
            }
            Err(AutoShutdownError::OutOfRange) => say!(cx, "ERROR: must be 0 (off) or 1-5000 mV"),
            Ok(v) => {
                let p = cx.host.prefs_mut();
                p.auto_shutdown_mv = v;
                p.auto_shutdown_set = 1;
                cx.fx.save |= SaveMask::PREFS;
                cx.fx.reset_shutdown_count = true;
                if v == 0 {
                    say!(cx, "OK - autoshutdown off");
                } else {
                    reply!(cx, "OK - autoshutdown {v} mV");
                }
            }
        }
        return true;
    }
    false
}

/// `get`/`set screen.wake`: whether an incoming message turns the screen on (`wake_on_msg`). Only
/// where the screen obeys it. Returns whether `line` was one.
fn screen_wake_cli(cx: &mut Cx<'_>, line: &[u8]) -> bool {
    if !cx.host.caps().screen_wake {
        return false;
    }
    if line == b"get screen.wake" {
        let on = cx.host.prefs().wake_on_msg != 0;
        say!(
            cx,
            if on {
                "screen.wake: on"
            } else {
                "screen.wake: off"
            }
        );
        return true;
    }
    if let Some(arg) = line.strip_prefix(b"set screen.wake ") {
        let en = match skip_space(arg) {
            b"on" | b"1" => true,
            b"off" | b"0" => false,
            _ => {
                say!(cx, "ERROR: use on|off|1|0");
                return true;
            }
        };
        cx.host.prefs_mut().wake_on_msg = u8::from(en);
        cx.fx.save |= SaveMask::PREFS;
        say!(
            cx,
            if en {
                "OK - screen.wake on"
            } else {
                "OK - screen.wake off"
            }
        );
        return true;
    }
    false
}

fn wifi_cli(cx: &mut Cx<'_>, command: &[u8]) -> bool {
    if !cx.host.caps().companion_wifi {
        return false;
    }
    if let Some(arg) = command.strip_prefix(b"set wifi.ssid ") {
        if !wifi_ssid_ok(arg) {
            reply!(cx, "Error: {WIFI_SSID_RANGE}");
            return true;
        }
        strncpy(&mut cx.host.prefs_mut().wifi_ssid, arg);
        cx.fx.save |= SaveMask::PREFS;
        cx.r.set_str(cx.base, "> wifi.ssid is now ");
        let s = cx.host.prefs().wifi_ssid;
        cx.r.push_bytes(&s);
        cx.r.push_str(" (set wifi.pwd too, then reboot)");
    } else if let Some(arg) = command.strip_prefix(b"set wifi.pwd ") {
        if !wifi_psk_ok(arg) {
            reply!(cx, "Error: {WIFI_PSK_RANGE}");
            return true;
        }
        strncpy(&mut cx.host.prefs_mut().wifi_pwd, arg);
        cx.fx.save |= SaveMask::PREFS;
        say!(cx, "> wifi.pwd updated (reboot to apply)");
    } else if command == b"get wifi.pwd" && !cx.host.wifi_password_readable() {
        say!(cx, crate::cli::WIFI_PWD_REFUSED);
    } else if command == b"get wifi.pwd" {
        cx.host.note_secret_reply();
        cx.r.set_str(cx.base, "> ");
        let s = cx.host.prefs().wifi_pwd;
        cx.r.push_bytes(&s);
    } else if command == b"set wifi.clear" {
        let p = cx.host.prefs_mut();
        p.wifi_ssid[0] = 0;
        p.wifi_pwd[0] = 0;
        cx.fx.save |= SaveMask::PREFS;
        say!(cx, "> wifi config cleared (reboot to apply)");
    } else if command == b"get wifi.ssid" {
        cx.r.set_str(cx.base, "> ");
        let s = cx.host.prefs().wifi_ssid;
        if s[0] != 0 {
            cx.r.push_bytes(&s);
        } else {
            cx.r.push_str("(not set)");
        }
    } else if let Some(arg) = command.strip_prefix(b"set wifi.enabled ") {
        let on = u8::from(atoi(arg) != 0);
        cx.host.prefs_mut().wifi_enabled = on;
        cx.fx.save |= SaveMask::PREFS;
        reply!(cx, "> wifi.enabled is now {on} (reboot to apply)");
    } else if command == b"get wifi.enabled" {
        reply!(cx, "> {}", cx.host.prefs().wifi_enabled);
    } else if command == b"get wifi.status" {
        let up = cx.host.wifi_connected();
        say!(cx, if up { "> connected" } else { "> disconnected" });
    } else if command == b"get wifi.ip" {
        cx.r.set_str(cx.base, "> ");
        let base = cx.r.len();
        let mut ip = Buf::<16>::new(15);
        if cx.host.wifi_ip(&mut ip) {
            cx.r.push_str(ip.as_str());
        } else {
            cx.r.truncate(base);
            cx.r.push_str("(not connected)");
        }
    } else {
        return false;
    }
    true
}
