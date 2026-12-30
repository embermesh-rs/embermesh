//! `helpers/CommonCLI.cpp`: the commands every role shares.
//!
//! The branches keep ZephCore's order and its prefix matching (`memcmp(cmd, "ver", 3)` also
//! takes `version`), because both decide what a given line does.

use core::fmt::Write;

use meshcore::acl::{PERM_ACL_GUEST, PERM_ACL_READ_ONLY};
use meshcore::identity::LocalIdentity;
use meshcore::time::TimeSource;

use super::host::{DfuSupport, GpsInfo, GpsState, OtaReply, PowerSaving, Role, RotateError};
use super::offgrid::{OffgridResult, offgrid_freq_edited};
use super::util::{
    Buf, Capped, atof, atoi, atoi_u32, c_str, cli_double, cli_float, cli_num, cli_on_off, from_hex,
    is_default, parse_text_parts, skip_space, strtof, strtol, utf8_prefix, write_fixed, write_hex,
    write_utc,
};
use super::{Cx, region, reply, say};
use crate::bootloader::GdfuBootloader;
use crate::effects::{
    AdvertRequest, ModemConfig, RadioChange, RebootKind, SaveMask, TEMPRADIO_MAX_MINS,
};
#[cfg(any(test, feature = "gps-guard"))]
use crate::gps::guard::FENCE_MAX_M;
use crate::prefs::{
    ADVERT_LOC_NONE, ADVERT_LOC_PREFS, AIRTIME_FACTOR_MAX, BLE_NAME_PREFIX, CAD_CEILING_MAX_S,
    CAD_CEILING_MIN_S, CAD_OFFSET_MAX, CAD_OFFSET_MIN, EXTRA_SF_MAX, FLOOD_ADVERT_GAP_MAX_MIN,
    FLOOD_RETRY_COMPANION, FLOOD_RETRY_MAX, FLOOD_RETRY_WAIT_MAX_MS, FLOOD_RETRY_WAIT_MIN_MS,
    GPS_INTERVAL_MAX_SEC, GPS_STANDBY_MAX_DEFAULT_SEC, LOOP_DETECT_MINIMAL, LOOP_DETECT_MODERATE,
    LOOP_DETECT_STRICT, NodePrefs, RADIO_FREQ_MAX_MHZ, RADIO_FREQ_MIN_MHZ, RadioKind,
    clamp_gps_interval, radio_bw_valid, radio_freq_valid, tz_offset_minutes, tz_offset_sanitize,
};
use meshcore::txt::{strip_trailing_zeros, strncpy, strzcpy};

/// `tmp[PRV_KEY_SIZE * 2 + 4]` less the terminator: how much argument text `set radio`,
/// `tempradio` and `sensor set` look at.
const TMP_TEXT: usize = 131;
/// `MIN_LOCAL_ADVERT_INTERVAL`.
const MIN_LOCAL_ADVERT_INTERVAL: i64 = 60;
/// `TZ_OFFSET_MIN` / `TZ_OFFSET_MAX`.
const TZ_MIN: i32 = -12;
const TZ_MAX: i32 = 14;
/// 15 May 2024, the `clkreboot` reference time.
const CLKREBOOT_TIME: u32 = 1_715_770_351;
/// `LEDS_RADIO_*` and `LEDS_HB_*` names, indexed by value.
const LEDS_RADIO_NAMES: [&str; 4] = ["tx", "rx", "all", "off"];
const LEDS_HB_NAMES: [&str; 4] = ["all", "hb", "unread", "off"];

/// The admin, guest and read-only passwords, in that order (the `which` of
/// [`store_password`]).
const PW_ADMIN: usize = 0;
const PW_GUEST: usize = 1;
const PW_RO: usize = 2;

/// MeshCore 1.19: stores `arg` (cut to 15 bytes, as `StrHelper::strncpy`) as password `which`
/// and saves the prefs, unless it is non-empty and equal to one of the other two, which replies
/// `err` and changes nothing. Returns whether it was stored.
///
/// A new guest or read-only password also ends the shared logins of that role (unlike
/// upstream, which keeps them until they are evicted), so whoever learnt the old password loses
/// the session it opened.
fn store_password(cx: &mut Cx<'_>, which: usize, arg: &[u8], err: &str) -> bool {
    let mut pw = zeroize::Zeroizing::new([0u8; 16]);
    strzcpy(&mut pw[..], arg);
    let p = cx.host.prefs();
    let mine = crate::prefs::cstr_bytes(&pw[..]);
    let clash = !mine.is_empty()
        && [&p.password, &p.guest_password, &p.ro_password]
            .iter()
            .enumerate()
            .any(|(i, o)| i != which && crate::prefs::cstr_bytes(&o[..]) == mine);
    if clash {
        say!(cx, err);
        return false;
    }
    let p = cx.host.prefs_mut();
    let slot = match which {
        PW_ADMIN => &mut p.password,
        PW_GUEST => &mut p.guest_password,
        _ => &mut p.ro_password,
    };
    let changed = *slot != *pw;
    *slot = *pw;
    cx.save_prefs();
    if changed {
        match which {
            PW_GUEST => cx.host.end_shared_logins(PERM_ACL_GUEST),
            PW_RO => cx.host.end_shared_logins(PERM_ACL_READ_ONLY),
            _ => {}
        }
    }
    true
}

/// `cliDefaults()`: the prefs of a factory-fresh node.
fn defaults(cx: &Cx<'_>) -> NodePrefs {
    NodePrefs::new(&cx.host.caps().build)
}

fn bw_max(cx: &Cx<'_>) -> f32 {
    cx.host.caps().build.bw_max_khz
}

/// The build's radio.
fn radio_kind(cx: &Cx<'_>) -> RadioKind {
    cx.host.caps().build.radio_kind
}

/// [`radio_bw_valid`] for this build's radio.
fn bw_valid(cx: &Cx<'_>, khz: f32) -> bool {
    let b = &cx.host.caps().build;
    radio_bw_valid(khz, b.bw_max_khz, b.radio_kind)
}

/// An LR1110 has no 7.8 kHz, so a range starting at 7 would not be true for it.
fn is_lr1110(cx: &Cx<'_>) -> bool {
    radio_kind(cx) == RadioKind::Lr1110
}

fn bw_range_str(cx: &Cx<'_>) -> &'static str {
    if bw_max(cx) > 500.0 {
        "7-1000"
    } else if is_lr1110(cx) {
        "10-500"
    } else {
        "7-500"
    }
}

/// `ota.ap` exists (this port's own pref): on the ESP32-S3 repeater and room server with the OTA
/// hotspot, which is open or WPA2 with a fresh key per `start ota`. Elsewhere the key is unknown,
/// as in ZephCore; so it is on the uplink images, which update over their WiFi station.
fn ota_ap_supported(caps: &super::host::CliCaps) -> bool {
    caps.dfu == DfuSupport::Esp32S3
        && caps.ota_hotspot
        && matches!(caps.role, Role::Repeater | Role::RoomServer)
}

/// The `ota.ap` values, indexed by the pref.
const OTA_AP_NAMES: [&str; 2] = ["open", "password"];

/// Sets the reply of `start ota` / `stop ota` and schedules its reboot.
fn ota_reply(cx: &mut Cx<'_>, r: OtaReply) {
    // The handheld: a reply with the hotspot's key goes to trusted links only.
    #[cfg(feature = "handheld-cli")]
    if matches!(
        r,
        OtaReply::Start(super::host::OtaStart::WifiStarted {
            wpa2_key: Some(_),
            ..
        })
    ) {
        cx.host.note_secret_reply();
    }
    reply!(cx, "{r}");
    if let Some(k) = r.reboot() {
        cx.fx.reboot = Some(k);
    }
}

/// `tz_offset_valid`: in range and a whole number of quarter hours.
fn tz_offset_valid(hours: f32) -> bool {
    if hours.is_nan() || hours < TZ_MIN as f32 || hours > TZ_MAX as f32 {
        return false;
    }
    let d = hours - tz_offset_sanitize(hours);
    d > -0.0001 && d < 0.0001
}

/// `tz_offset_format_hours`: `0.0`, `2.0`, `-3.5`, `5.75`.
pub(crate) fn tz_offset_format_hours(minutes: i16, w: &mut dyn Write) {
    const FRAC: [&str; 4] = ["0", "25", "5", "75"];
    let a = u32::from(minutes.unsigned_abs());
    let _ = write!(
        w,
        "{}{}.{}",
        if minutes < 0 { "-" } else { "" },
        a / 60,
        FRAC[((a % 60) / 15) as usize]
    );
}

/// `tz_offset_format_label`: a zone label of at most 8 characters.
#[cfg(test)]
pub(crate) fn tz_offset_format_label(minutes: i16, w: &mut dyn Write) {
    let a = u32::from(minutes.unsigned_abs());
    let sign = if minutes < 0 { '-' } else { '+' };
    let _ = if a == 0 {
        write!(w, "UTC")
    } else if a % 60 == 0 {
        write!(w, "UTC{sign}{}", a / 60)
    } else if a / 60 < 10 {
        write!(w, "UTC{sign}{}:{:02}", a / 60, a % 60)
    } else {
        write!(w, "UTC{sign}{:02}{:02}", a / 60, a % 60)
    };
}

fn is_valid_name(n: &[u8]) -> bool {
    !n.iter()
        .any(|b| matches!(b, b'[' | b']' | b'\\' | b':' | b',' | b'?' | b'*'))
}

/// `resetCadState`: drop everything the adaptive CAD learned.
pub(crate) fn reset_cad_state(cx: &mut Cx<'_>, preset_pending: bool) {
    let d = defaults(cx);
    let p = cx.host.prefs_mut();
    p.cad_offset = d.cad_offset;
    p.cad_base = 0;
    cx.host.reset_cad_stats();
    cx.host.apply_cad_prefs();
    if preset_pending {
        cx.host.prefs_mut().cad_base = 0;
    }
    cx.save_prefs();
}

fn say_time(cx: &mut Cx<'_>, prefix: &str, t: u32) {
    cx.r.truncate(cx.base);
    cx.r.push_str(prefix);
    write_utc(&mut cx.r, t);
}

/// The reply to a clock set to `target` when the clock showed `curr`: `OK - clock slewing back
/// <n> s` for an earlier time, else the time `shown` (what `time` and `clock sync` report).
fn say_clock_set(cx: &mut Cx<'_>, curr: u32, target: u32, shown: u32) {
    if target < curr {
        cx.r.set(
            cx.base,
            format_args!("OK - clock slewing back {} s", curr - target),
        );
    } else {
        say_time(cx, "OK - clock set: ", shown);
    }
}

/// Formats text into the reply as `snprintf(dst, room, ...)` would: at most `room - 1` bytes.
fn append_room(cx: &mut Cx<'_>, room: usize, args: core::fmt::Arguments<'_>) {
    if room == 0 {
        return;
    }
    let mut tmp = Buf::<200>::new(room.saturating_sub(1).min(200));
    let _ = tmp.write_fmt(args);
    cx.r.push_str(tmp.as_str());
}

/// `CommonCLI::handleCommand`.
pub(crate) fn handle_command(cx: &mut Cx<'_>, command: &[u8]) {
    if handle_radio_cmd(cx, command) {
        return;
    }
    let ts = cx.sender_ts;
    // The handheld: the update commands are local only. A mesh contact gets no reply here (the
    // companion then answers `Unknown command`, as for any command it does not take remotely).
    #[cfg(feature = "handheld-cli")]
    if ts != 0 && (command.starts_with(b"start ota") || command.starts_with(b"stop ota")) {
        return;
    }
    if command == b"start dfu" {
        if refuse_halt(cx) {
            return;
        }
        match cx.host.caps().dfu {
            DfuSupport::Esp32S3 => {
                say!(cx, "OK - rebooting to ESP32 download mode");
                cx.fx.reboot = Some(RebootKind::Bootloader);
            }
            DfuSupport::Nrf52 => {
                say!(cx, "OK - rebooting to UF2 DFU");
                cx.fx.reboot = Some(RebootKind::Bootloader);
            }
            DfuSupport::EspOther => {
                say!(
                    cx,
                    "Err: no DFU mode here - esptool resets this chip itself"
                )
            }
            DfuSupport::None => say!(cx, "Err: no DFU bootloader on this chip - flash over SWD"),
        }
    } else if ts == 0 && command == b"start gdfu.proxy" {
        // Never over the mesh: the proxy waits for somebody at the node.
        if refuse_halt(cx) {
            return;
        }
        // Only the nRF52840 can have the bootloader.
        let bootloader = if cfg!(any(test, feature = "gdfu-proxy")) {
            cx.host.gdfu_bootloader()
        } else {
            GdfuBootloader::None
        };
        let text = match bootloader {
            GdfuBootloader::Proxy => {
                // The Companion Bootloader's proxy starts where the others' BLE update does.
                cx.fx.reboot = Some(RebootKind::BleOta);
                "OK - rebooting to GDFU proxy"
            }
            GdfuBootloader::Target => "Err: GDFU target bootloader - use start ota",
            GdfuBootloader::None => "Err: no GDFU Companion Bootloader",
        };
        say!(cx, text);
    } else if command.starts_with(b"start ota") {
        let r = OtaReply::Start(cx.host.ota_start());
        ota_reply(cx, r);
    } else if command.starts_with(b"stop ota") {
        let r = OtaReply::Stop(cx.host.ota_stop());
        ota_reply(cx, r);
    } else if command.starts_with(b"poweroff") || command.starts_with(b"shutdown") {
        if refuse_halt(cx) {
            return;
        }
        say!(cx, "OK - powering off");
        cx.fx.power_off = true;
    } else if command.starts_with(b"reboot") {
        say!(cx, "OK - rebooting");
        cx.fx.reboot = Some(RebootKind::Normal);
    } else if command.starts_with(b"clkreboot") {
        let _ = cx.host.clock_set(CLKREBOOT_TIME, TimeSource::ClockReboot);
        say!(cx, "OK - clock reset, rebooting");
        cx.fx.reboot = Some(RebootKind::Normal);
    } else if command.starts_with(b"advert") && refuse_tx(cx) {
        // refused: the reply is set
    } else if command.starts_with(b"advert.zerohop") {
        cx.fx.advert = Some(AdvertRequest {
            flood: false,
            delay_ms: 1500,
        });
        say!(cx, "OK - zerohop advert sent");
    } else if command.starts_with(b"advert") {
        cx.fx.advert = Some(AdvertRequest {
            flood: true,
            delay_ms: 1500,
        });
        say!(cx, "OK - Advert sent");
    } else if command.starts_with(b"clock sync") {
        // An earlier time is slewed by the clock, not refused (ZephCore 1.18.3); only a time
        // before the firmware's build day is.
        let curr = cx.host.clock_now();
        // A sender time of `u32::MAX` would wrap to 0 (a slew of the whole clock): refused.
        let target = ts.checked_add(1).unwrap_or(0);
        if target != 0 && (ts > curr || target >= cx.host.build_epoch()) {
            let _ = cx.host.clock_set(target, TimeSource::Manual);
            let shown = cx.host.clock_now();
            say_clock_set(cx, curr, target, shown);
        } else {
            say!(cx, "ERR: clock cannot go before the build day");
        }
    } else if command.starts_with(b"clock") {
        let now = cx.host.clock_now();
        say_time(cx, "", now);
    } else if command.starts_with(b"time ") {
        let secs = atoi_u32(&command[5..]);
        let curr = cx.host.clock_now();
        if secs > curr || secs >= cx.host.build_epoch() {
            let _ = cx.host.clock_set(secs, TimeSource::Manual);
            say_clock_set(cx, curr, secs, secs);
        } else {
            say!(cx, "(ERR: clock cannot go before the build day)");
        }
    } else if command.starts_with(b"region") && cx.host.regions().is_some() {
        region::handle_region_cmd(cx, command);
    } else if command.starts_with(b"neighbors") {
        neighbors(cx);
    } else if command.starts_with(b"neighbor.remove ") {
        let hex = &command[16..];
        let hex_len = hex.len().min(64);
        let key_len = hex_len / 2;
        let mut key = [0u8; 32];
        if from_hex(&mut key[..key_len], hex) {
            cx.host.remove_neighbor(&key[..key_len]);
            say!(cx, "OK");
        } else {
            say!(cx, "ERR: bad pubkey");
        }
    } else if command.starts_with(b"tempradio ") {
        tempradio(cx, &command[10..]);
    } else if command.starts_with(b"password ") && skip_space(&command[9..]).is_empty() {
        // An empty admin password would disable admin login by password (ZephCore's reply).
        // Only spaces are refused here too.
        say!(cx, "Error: empty admin password");
    } else if command.starts_with(b"password ") {
        // MeshCore 1.19: the admin password must differ from the guest password and from a
        // set read-only password, or a login could not tell the roles apart. (It is not empty
        // here, so an empty one of the others never matches.)
        let err = "Error, must differ from guest and ro passwords";
        if store_password(cx, PW_ADMIN, &command[9..], err) {
            cx.r.truncate(cx.base);
            cx.r.push_str("password now: ");
            let pw = cx.host.prefs().password;
            cx.r.push_bytes(&pw);
        }
    } else if command.starts_with(b"clear stats") {
        cx.host.clear_stats();
        say!(cx, "(OK - stats reset)");
    } else if command.starts_with(b"get ") {
        handle_get_cmd(cx, &command[4..]);
    } else if command.starts_with(b"set ") {
        handle_set_cmd(cx, &command[4..]);
    } else if ts == 0 && command == b"erase" {
        if !cx.host.factory_reset_allowed() {
            say!(cx, crate::cli::REFUSED_OVER_WIFI);
            return;
        }
        cx.fx.factory_reset = true;
        cx.fx.reboot = Some(RebootKind::Normal);
        say!(cx, "File system erase: OK - rebooting");
    } else if command.starts_with(b"ver") {
        let (v, d) = (cx.host.firmware_version(), cx.host.build_date());
        cx.r.set(cx.base, format_args!("{v} (Build: {d})"));
    } else if command.starts_with(b"board") {
        let m = cx.host.manufacturer_name();
        cx.r.set(cx.base, format_args!("{m}"));
    } else if command == b"power" {
        power(cx);
    } else if command.starts_with(b"sensor get ") {
        let key = utf8_prefix(&command[11..]);
        match cx.host.sensor_setting_by_key(key) {
            Some(v) => reply!(cx, "> {}", v.as_str()),
            None => say!(cx, "null"),
        }
    } else if command.starts_with(b"sensor set ") {
        let end = command[11..].len().min(TMP_TEXT);
        let (parts, num) = parse_text_parts::<2>(&command[11..11 + end], b' ');
        let key = if num > 0 { utf8_prefix(parts[0]) } else { "" };
        let value = if num > 1 {
            utf8_prefix(parts[1])
        } else {
            "null"
        };
        if cx.host.sensor_set_setting(key, value) {
            say!(cx, "ok");
        } else {
            say!(cx, "can't find custom var");
        }
    } else if command.starts_with(b"sensor list") {
        sensor_list(cx, command);
    } else if command.starts_with(b"gps") && gps_command(cx, command) {
        // MeshCore 1.18's `gps` commands (`CommonGpsPrefs`), see `gps_command`.
    } else if command.starts_with(b"gps setloc") {
        let (lat, lon) = cx.host.sensor_position();
        let p = cx.host.prefs_mut();
        p.node_lat = lat;
        p.node_lon = lon;
        gps_guard_reference(cx);
        cx.save_prefs();
        say!(cx, "OK");
    } else if command.starts_with(b"gps advert") {
        gps_advert(cx, command);
    } else if command.starts_with(b"powersaving on") {
        match cx.host.caps().power_saving {
            PowerSaving::LightSleep => {
                cx.host.prefs_mut().powersaving_enabled = 1;
                cx.save_prefs();
                cx.host.pm_set_powersaving(true);
                let win = cx.host.pm_console_window_remaining_s();
                if win > 0 {
                    reply!(cx, "on - After {win} s (console window)");
                } else {
                    say!(cx, "on - Immediate effect");
                }
            }
            PowerSaving::Stored => {
                cx.host.prefs_mut().powersaving_enabled = 1;
                cx.save_prefs();
                say!(cx, "on - Immediate effect");
            }
            PowerSaving::Unsupported => say!(cx, "Board not supported"),
        }
    } else if command.starts_with(b"powersaving off") {
        cx.host.prefs_mut().powersaving_enabled = 0;
        cx.save_prefs();
        cx.host.pm_set_powersaving(false);
        say!(cx, "off");
    } else if command.starts_with(b"powersaving") {
        let on = cx.host.prefs().powersaving_enabled != 0;
        say!(cx, if on { "on" } else { "off" });
    } else if command.starts_with(b"log start") {
        cx.host.set_logging(true);
        say!(cx, "   logging on");
    } else if command.starts_with(b"log stop") {
        cx.host.set_logging(false);
        say!(cx, "   logging off");
    } else if command.starts_with(b"log erase") {
        cx.host.erase_log();
        say!(cx, "   log erased");
    } else if ts == 0 && command.starts_with(b"log") {
        cx.host.dump_log();
        say!(cx, "   EOF");
    } else if ts == 0 && stats_cmd(command, b"stats-packets") {
        match cx.host.packet_stats() {
            Some(s) => reply!(
                cx,
                "{{\"recv\":{},\"sent\":{},\"flood_tx\":{},\"direct_tx\":{},\"flood_rx\":{},\"direct_rx\":{},\"recv_errors\":{}}}",
                s.recv,
                s.sent,
                s.flood_tx,
                s.direct_tx,
                s.flood_rx,
                s.direct_rx,
                s.recv_errors
            ),
            None => say!(cx, "not available"),
        }
    } else if ts == 0 && stats_cmd(command, b"stats-radio") {
        match cx.host.radio_stats() {
            Some(s) => {
                cx.r.truncate(cx.base);
                let _ = write!(
                    cx.r,
                    "{{\"noise_floor\":{},\"last_rssi\":{},\"last_snr\":",
                    s.noise_floor, s.last_rssi
                );
                let _ = write_fixed(&mut cx.r, f64::from(s.last_snr), 2);
                let _ = write!(
                    cx.r,
                    ",\"tx_air_secs\":{},\"rx_air_secs\":{}}}",
                    s.tx_air_secs, s.rx_air_secs
                );
            }
            None => say!(cx, "not available"),
        }
    } else if ts == 0 && stats_cmd(command, b"stats-core") {
        match cx.host.core_stats() {
            Some(s) => reply!(
                cx,
                "{{\"battery_mv\":{},\"uptime_secs\":{},\"errors\":{},\"queue_len\":{}}}",
                s.battery_mv,
                s.uptime_secs,
                s.errors,
                s.queue_len
            ),
            None => say!(cx, "not available"),
        }
    } else {
        say!(cx, "Unknown command");
    }
}

/// `memcmp(cmd, name, n) == 0 && (cmd[n] == 0 || cmd[n] == ' ')`.
fn stats_cmd(command: &[u8], name: &[u8]) -> bool {
    command.starts_with(name) && matches!(command.get(name.len()), None | Some(b' '))
}

fn neighbors(cx: &mut Cx<'_>) {
    let now = cx.host.clock_now();
    let Some(list) = cx.host.neighbors() else {
        say!(cx, "not available");
        return;
    };
    // Heard entries, newest first, ordered by `simple_sort`'s exchange sort (not stable).
    let mut order = heapless::Vec::<u8, 64>::new();
    for (i, e) in list.iter().enumerate().take(64) {
        if e.heard_timestamp > 0 {
            let _ = order.push(i as u8);
        }
    }
    for i in 0..order.len().saturating_sub(1) {
        for j in i + 1..order.len() {
            let (a, b) = (order[j], order[i]);
            if list[usize::from(a)].heard_timestamp > list[usize::from(b)].heard_timestamp {
                order.swap(i, j);
            }
        }
    }
    cx.r.truncate(cx.base);
    for (n, &idx) in order.iter().enumerate() {
        if cx.r.len() - cx.base >= 134 {
            break;
        }
        if n > 0 {
            cx.r.push_str("\n");
        }
        let e = &list[usize::from(idx)];
        write_hex(&mut cx.r, &e.pub_key[..4]);
        let _ = write!(cx.r, ":{}:{}", now.wrapping_sub(e.heard_timestamp), e.snr);
    }
    if cx.r.len() == cx.base {
        say!(cx, "-none-");
    }
}

/// A typed spreading factor or coding rate. A number that does not fit is 0, which the range
/// checks refuse; a plain cast (as ZephCore) would read 264 as SF8.
fn radio_field(text: &[u8]) -> u8 {
    u8::try_from(atoi(text)).unwrap_or(0)
}

fn tempradio(cx: &mut Cx<'_>, args: &[u8]) {
    let args = &args[..args.len().min(TMP_TEXT)];
    let (parts, num) = parse_text_parts::<5>(args, b',');
    let freq = if num > 0 { strtof(parts[0]).0 } else { 0.0 };
    let bw = if num > 1 { strtof(parts[1]).0 } else { 0.0 };
    let sf = if num > 2 { radio_field(parts[2]) } else { 0 };
    let cr = if num > 3 { radio_field(parts[3]) } else { 0 };
    // A negative count is no count: 0, refused below.
    let mins = u32::try_from(if num > 4 { atoi(parts[4]) } else { 0 }).unwrap_or(0);
    let plausible = (RADIO_FREQ_MIN_MHZ..=RADIO_FREQ_MAX_MHZ).contains(&freq)
        && (5..=12).contains(&sf)
        && (5..=8).contains(&cr)
        && bw_valid(cx, bw)
        && (1..=TEMPRADIO_MAX_MINS).contains(&mins);
    let radio = radio_kind(cx);
    if plausible && radio_freq_valid(freq, radio) {
        cx.fx.radio_reconfigure = Some(RadioChange::Temporary {
            config: ModemConfig {
                freq_mhz: freq,
                bw_khz: bw,
                sf,
                cr,
            },
            timeout_mins: mins,
        });
        reply!(cx, "OK - temp params for {mins} mins");
    } else {
        let r = bw_range_str(cx);
        // A preset refused only for what this radio lacks names the radio's own range.
        let f = if plausible {
            radio.freq_range_str()
        } else {
            "150-2500"
        };
        reply!(
            cx,
            "Error: freq {f}, bw {r} (a LoRa bandwidth), sf 5-12, cr 5-8, timeout 1-{TEMPRADIO_MAX_MINS}"
        );
    }
}

fn power(cx: &mut Cx<'_>) {
    let yn = |v: bool| if v { "yes" } else { "no" };
    let usb = cx.host.usb_powered().map_or("n/a", yn);
    let solar = cx.host.solar_charger_active().map_or("n/a", yn);
    let batt = cx.host.battery_mv();
    let ext = yn(cx.host.external_powered());
    let charger = yn(cx.host.charger_active());
    reply!(
        cx,
        "batt:{batt} mV usb:{usb} solar_chg:{solar} ext:{ext} charger:{charger}"
    );
}

fn sensor_list(cx: &mut Cx<'_>, command: &[u8]) {
    let end = cx.host.sensor_num_settings();
    let mut start: i64 = 0;
    if command.len() > 11 {
        start = i64::from(atoi_u32(command.get(12..).unwrap_or_default()) as i32);
    }
    if start < 0 || start >= end as i64 {
        say!(cx, "no custom var");
        return;
    }
    let reply_max = cx.reply_cap();
    let next_reserve = 16usize;
    cx.r.truncate(cx.base);
    append_room(cx, reply_max, format_args!("{end} vars\n"));
    let mut i = start as usize;
    while i < end {
        let name = cx.host.sensor_setting_name(i).unwrap_or("?");
        let value = cx.host.sensor_setting_value(i);
        let value = value.as_ref().map_or("", |v| v.as_str());
        let used = cx.r.len() - cx.base;
        let room = (reply_max as i64) - next_reserve as i64 - used as i64;
        let need = name.len() + 1 + value.len() + 1;
        if need as i64 >= room && i > start as usize {
            break;
        }
        let room_u = room.max(0) as usize;
        let text = {
            let mut t = Buf::<200>::new(200);
            let _ = writeln!(t, "{name}={value}");
            t
        };
        if room_u > 0 {
            let keep = room_u - 1;
            let mut n = text.as_str().len().min(keep);
            while !text.as_str().is_char_boundary(n) {
                n -= 1;
            }
            cx.r.push_str(&text.as_str()[..n]);
        }
        if need as i64 >= room {
            i += 1;
            break;
        }
        i += 1;
    }
    if i < end {
        let used = cx.r.len() - cx.base;
        append_room(
            cx,
            reply_max.saturating_sub(used),
            format_args!("... next:{i}"),
        );
    } else if cx.r.len() > cx.base && cx.r.as_str().ends_with('\n') {
        let l = cx.r.len() - 1;
        cx.r.truncate(l);
    }
}

/// `ADVERT_LOC_SHARE`: advertise the live GPS position.
const ADVERT_LOC_SHARE: u8 = 1;

/// The `gps` commands in MeshCore 1.18's form (ZephCore `handleGpsCmd`, upstream
/// `CommonGpsPrefs`). False: not one of them (`gps setloc`, `gps advert` and anything else go
/// on). `gps period` is its own pref (`gps.period`), kept with the duty interval of
/// `set gps duty`. Approximate against upstream: `gps once -s` and `gps sync` do not set a flag
/// to take the next fix's time (every validated fix sets the clock here already), and there is
/// no hardware enable switch to report as `Error, gps hw switch off`.
#[inline(never)]
fn gps_command(cx: &mut Cx<'_>, command: &[u8]) -> bool {
    let found = cx.host.gps_detected();
    if command == b"gps" || command == b"gps fix" {
        if !found {
            say!(cx, "Error, gps provider not found");
            return true;
        }
        let g = gps_info(cx);
        let on = cx.host.gps_enabled();
        let period = cx.host.prefs().gps_period_secs();
        if command.len() == 3 {
            gps_status_text(cx, on, &g, period);
        } else {
            gps_fix_text(cx, on, &g);
        }
    } else if command.starts_with(b"gps once") {
        // Before `gps on`, as upstream.
        gps_once(cx, found);
    } else if command.starts_with(b"gps on") || command.starts_with(b"gps off") {
        let on = command[5] == b'n';
        if cx
            .host
            .sensor_set_setting("gps", if on { "1" } else { "0" })
        {
            cx.host.prefs_mut().gps_enabled = u8::from(on);
            cx.save_prefs();
            say!(cx, "OK");
        } else {
            say!(cx, "Error, gps toggle not found");
        }
    } else if command == b"gps period" {
        match cx.host.prefs().gps_period_secs() {
            0 => say!(cx, "> 0 (continuous)"),
            s => reply!(cx, "> {s}"),
        }
    } else if let Some(arg) = command.strip_prefix(b"gps period ") {
        match parse_gps_period(arg) {
            None => say!(cx, "Error, invalid gps period"),
            Some(_) if !found => say!(cx, "Error, gps provider not found"),
            Some(secs) => {
                // As upstream: a period also turns the GPS on. The receiver runs with it
                // clamped, as `set gps duty` does; `gps period` reads back what was given.
                cx.host.prefs_mut().set_gps_period(secs);
                let val = cx.host.prefs().gps_interval;
                cx.host.gps_set_poll_interval_sec(val);
                cx.host.sensor_set_setting("gps", "1");
                cx.host.prefs_mut().gps_enabled = 1;
                cx.save_prefs();
                say!(cx, "OK");
            }
        }
    } else if command == b"gps firstfix" {
        if !found {
            say!(cx, "Error, gps provider not found");
        } else {
            match first_fix_secs(cx.host.prefs().gps_first_fix) {
                0 => say!(cx, "> 0 (no limit)"),
                s => reply!(cx, "> {s}"),
            }
        }
    } else if let Some(arg) = command.strip_prefix(b"gps firstfix ") {
        match parse_gps_period(arg) {
            _ if !found => say!(cx, "Error, gps provider not found"),
            Some(secs) if secs <= GPS_FIRST_FIX_MAX_S => {
                // At most a day: the pref is an `i32`, -1 is the build default.
                cx.host.prefs_mut().gps_first_fix = secs as i32;
                cx.host.gps_set_first_fix_timeout_sec(secs);
                cx.save_prefs();
                say!(cx, "OK");
            }
            _ => say!(cx, "Error, invalid first fix timeout"),
        }
    } else if command.starts_with(b"gps sync") {
        if !found {
            say!(cx, "Error, gps provider not found");
        } else {
            // Upstream flags the next fix's time to be applied, and says `OK` with the GPS off
            // too. Here every validated fix sets the clock; a GPS that is on is woken for one.
            if cx.host.gps_enabled() {
                cx.host.gps_request_fresh_fix();
            }
            say!(cx, "OK");
        }
    } else if command == b"gps fix_stats" {
        if !found {
            say!(cx, "Error, gps provider not found");
        } else {
            gps_fix_stats(cx);
        }
    } else if cfg!(any(test, feature = "gps-guard"))
        && (command.starts_with(b"gps guard")
            || command.starts_with(b"gps fence")
            || command == b"gps ref")
    {
        return gps_guard_command(cx, command, found);
    } else if command == b"gps diag" {
        if found {
            reply!(cx, "> req:{} ", u32::from(cx.host.gps_enabled()));
            let used = cx.r.len() - cx.base;
            let cap = 160usize.saturating_sub(used);
            let limit = cx.base + 159;
            let mut w = Capped {
                inner: &mut cx.r,
                end: limit,
            };
            cx.host.gps_format_diagnostics(&mut w, cap);
        } else {
            say!(cx, "Error, gps provider not found");
        }
    } else {
        return false;
    }
    true
}

/// The GPS guard's commands (ZephCore 1.18.3 `handleGpsCmd` with `CONFIG_ZEPHCORE_GPS_GUARD`):
/// `gps guard [on|off|accept]`, `gps fence [<m>]`, `gps ref`. Only a board with a GPS has the guard
/// (ZephCore builds it only with GNSS); on any other these lines are unknown, as before. False:
/// not one of them (ZephCore matches `gps guard` and `gps fence` by prefix, then the exact forms,
/// and lets any other tail go on). Built with feature `gps-guard` (the images with a GPS).
#[cfg(any(test, feature = "gps-guard"))]
#[inline(never)]
fn gps_guard_command(cx: &mut Cx<'_>, command: &[u8], found: bool) -> bool {
    if !cx.host.gps_guard(&mut |_| {}) {
        return false;
    }
    if !found {
        say!(cx, "Error, gps guard not supported");
    } else if command == b"gps guard" {
        say!(cx, "> ");
        // `formatStatus(reply + 2, cap - 2)`: at most cap - 3 characters after the `> `.
        let end = cx.r.len() + cx.reply_cap().saturating_sub(3);
        let mut w = Capped {
            inner: &mut cx.r,
            end,
        };
        cx.host.gps_guard_status(&mut w);
    } else if command == b"gps guard on" || command == b"gps guard off" {
        let on = command[11] == b'n';
        cx.host.gps_guard(&mut |g| g.set_enabled(on));
        cx.host.prefs_mut().gps_guard = u8::from(on);
        cx.save_prefs();
        say!(cx, "OK");
    } else if command == b"gps guard accept" {
        use super::host::AlertAccept;
        match cx.host.gps_guard_accept() {
            AlertAccept::Accepted => say!(cx, "OK - clock set from GPS"),
            AlertAccept::NoAlert => say!(cx, "Error, no time alert"),
            AlertAccept::NoFix => say!(cx, "Error, no current trusted fix with the alerted time"),
        }
    } else if command == b"gps fence" {
        let mut fence = 0;
        cx.host.gps_guard(&mut |g| fence = g.fence());
        reply!(cx, "> {fence}");
    } else if let Some(arg) = command.strip_prefix(b"gps fence ") {
        // `strtoul` with the first character a digit and nothing after the number: digits only.
        let metres = (!arg.is_empty() && arg.iter().all(u8::is_ascii_digit))
            .then(|| {
                arg.iter().try_fold(0u32, |n, &c| {
                    n.checked_mul(10)?.checked_add(u32::from(c - b'0'))
                })
            })
            .flatten()
            .filter(|&m| m <= FENCE_MAX_M);
        match metres {
            Some(m) => {
                cx.host.gps_guard(&mut |g| g.set_fence(m));
                // At most FENCE_MAX_M, so it fits the pref's `i32`.
                cx.host.prefs_mut().gps_fence = m as i32;
                cx.save_prefs();
                say!(cx, "OK");
            }
            None => say!(cx, "Error, invalid fence"),
        }
    } else if command == b"gps ref" {
        let mut reference = (0.0, 0.0);
        cx.host.gps_guard(&mut |g| reference = g.reference());
        say_fixed(cx, "> ", reference.0, 6);
        cx.r.push_str(", ");
        let _ = write_fixed(&mut cx.r, reference.1, 6);
    } else {
        return false;
    }
    true
}

/// Without feature `gps-guard` (an image without a GPS) the guard's lines are unknown.
#[cfg(not(any(test, feature = "gps-guard")))]
fn gps_guard_command(_cx: &mut Cx<'_>, _command: &[u8], _found: bool) -> bool {
    false
}

/// The GPS guard's fence follows the configured position on a server (`set lat`, `set lon`,
/// `gps setloc`); a companion has none, its position follows the GPS (ZephCore
/// `gpsGuardReference`).
#[cfg(any(test, feature = "gps-guard"))]
fn gps_guard_reference(cx: &mut Cx<'_>) {
    if cx.host.caps().role == Role::Companion {
        return;
    }
    let (lat, lon) = (cx.host.prefs().node_lat, cx.host.prefs().node_lon);
    cx.host.gps_guard(&mut |g| g.set_reference(lat, lon));
}

/// Without feature `gps-guard` there is no guard to tell.
#[cfg(not(any(test, feature = "gps-guard")))]
fn gps_guard_reference(_cx: &mut Cx<'_>) {}

/// The first-fix window when the pref holds -1 (`CONFIG_ZEPHCORE_GPS_FIRST_FIX_TIMEOUT_SEC`).
const GPS_FIRST_FIX_DEFAULT_S: u32 = 300;
/// The longest `gps firstfix` accepts: a day.
const GPS_FIRST_FIX_MAX_S: u32 = 86_400;

/// The first-fix window in seconds for the pref `gps.ffix` (-1: the build default).
fn first_fix_secs(pref: i32) -> u32 {
    u32::try_from(pref).unwrap_or(GPS_FIRST_FIX_DEFAULT_S)
}

/// `gps once [-s]`: one acquisition, whatever the GPS was doing.
#[inline(never)]
fn gps_once(cx: &mut Cx<'_>, found: bool) {
    if !found {
        say!(cx, "Error, gps provider not found");
        return;
    }
    if crate::ext::low_batt::ECO
        && cx.host.caps().role != Role::Companion
        && (cx.host.prefs().eco_on != 0 || cx.host.low_battery_auto_eco())
    {
        // ZephCore's text for a switched-off GPS, from its `gps sync`.
        say!(cx, "Error, gps is off");
        return;
    }
    let state = if !cx.host.gps_enabled() {
        "turning on and acquiring"
    } else if cx.host.prefs().gps_period_secs() > 0 && gps_info(cx).state != GpsState::Acquiring {
        "waking gps"
    } else {
        "gps already on"
    };
    if cx.host.gps_start_once() {
        reply!(cx, "OK - {state}");
    } else {
        say!(cx, "Error, gps once not supported");
    }
}

/// `gps fix_stats`: `> ttf:<last>/<max> ok:<n> miss:<n>`, `-` for the times before any fix.
#[inline(never)]
fn gps_fix_stats(cx: &mut Cx<'_>) {
    let s = cx.host.gps_fix_stats();
    cx.r.truncate(cx.base);
    cx.r.push_str("> ttf:");
    if s.max_ttff_ms > 0 {
        write_gps_duration(&mut cx.r, s.last_ttff_ms.saturating_add(500) / 1000);
        cx.r.push_str("/");
        write_gps_duration(&mut cx.r, s.max_ttff_ms.saturating_add(500) / 1000);
    } else {
        cx.r.push_str("-/-");
    }
    let _ = write!(
        cx.r,
        " ok:{} miss:{}",
        s.consecutive_fixes, s.consecutive_misses
    );
}

/// `gps_cli_parse_period`: digits, then an optional `s`, `m`, `h` or `d`. Saturates at
/// `u32::MAX` seconds; `None` for anything else (empty, a sign, a fraction, junk).
#[inline(never)]
fn parse_gps_period(arg: &[u8]) -> Option<u32> {
    let digits = arg.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let value = arg[..digits].iter().fold(0u32, |v, &d| {
        v.saturating_mul(10).saturating_add(u32::from(d - b'0'))
    });
    let mult = match &arg[digits..] {
        b"" | b"s" => 1,
        b"m" => 60,
        b"h" => 3600,
        b"d" => 86_400,
        _ => return None,
    };
    Some(value.saturating_mul(mult))
}

/// `gps_cli_duration`: one unit, rounded down (`45s`, `12m`, `3h`). Not inlined: it is called
/// from several replies and each copy costs flash.
#[inline(never)]
fn write_gps_duration(out: &mut impl Write, secs: u32) {
    let _ = if secs < 60 {
        write!(out, "{secs}s")
    } else if secs < 3600 {
        write!(out, "{}m", secs / 60)
    } else {
        write!(out, "{}h", secs / 3600)
    };
}

/// The last validated fix, if there is one: a position the receiver reported without a
/// validated fix (no fix age) is not shown as a fix.
fn validated_fix(g: &GpsInfo) -> Option<(i64, i64)> {
    g.position_ndeg.filter(|_| g.last_fix_age_s != u32::MAX)
}

/// The GPS activity word: acquiring is `active`, asleep between fixes is `waiting`.
fn gps_activity(state: GpsState) -> &'static str {
    match state {
        GpsState::Acquiring => "active",
        GpsState::Standby => "waiting",
        _ => "inactive",
    }
}

/// `gps_cli_status`: `> on, active, 7 sats 3m ago, periodic (300s)` or `> off, continuous`.
fn gps_status_text(cx: &mut Cx<'_>, on: bool, g: &GpsInfo, period_s: u32) {
    cx.r.truncate(cx.base);
    cx.r.push_str(if on { "> on, " } else { "> off, " });
    if on {
        cx.r.push_str(gps_activity(g.state));
        cx.r.push_str(", ");
        if validated_fix(g).is_some() {
            let _ = write!(cx.r, "{} sats ", g.satellites);
            write_gps_duration(&mut cx.r, g.last_fix_age_s);
            cx.r.push_str(" ago, ");
        } else {
            cx.r.push_str("no fix, ");
        }
    }
    if period_s == 0 {
        cx.r.push_str("continuous");
    } else {
        let _ = write!(cx.r, "periodic ({period_s}s)");
    }
}

/// `gps_cli_fix`: `> Fix (7 sat): lat, lon` for a live fix, `> Fix 3m ago (7 sat), acq 20s:
/// lat, lon` for an older one, `> No fix, acq 20s` without one (`acq` only while acquiring).
fn gps_fix_text(cx: &mut Cx<'_>, on: bool, g: &GpsInfo) {
    let acquiring = on && g.state == GpsState::Acquiring;
    cx.r.truncate(cx.base);
    let Some((lat, lon)) = validated_fix(g) else {
        cx.r.push_str("> No fix");
        if acquiring {
            cx.r.push_str(", acq ");
            write_gps_duration(&mut cx.r, g.acquiring_s);
        }
        return;
    };
    // Live: still acquiring and the fix from the last 2000 ms (1 Hz NMEA).
    if acquiring && g.fix_live {
        let _ = write!(cx.r, "> Fix ({} sat): ", g.satellites);
    } else {
        cx.r.push_str("> Fix ");
        write_gps_duration(&mut cx.r, g.last_fix_age_s);
        let _ = write!(cx.r, " ago ({} sat)", g.satellites);
        if acquiring {
            cx.r.push_str(", acq ");
            write_gps_duration(&mut cx.r, g.acquiring_s);
        }
        cx.r.push_str(": ");
    }
    let _ = write_fixed(&mut cx.r, lat as f64 / 1e9, 6);
    cx.r.push_str(", ");
    let _ = write_fixed(&mut cx.r, lon as f64 / 1e9, 6);
}

/// `gps advert [none|share|prefs]` and `set advert.loc`: sets the policy, or `None` for an
/// unknown one.
fn advert_loc_policy(arg: &[u8]) -> Option<u8> {
    if arg.starts_with(b"none") {
        Some(ADVERT_LOC_NONE)
    } else if arg.starts_with(b"share") {
        Some(ADVERT_LOC_SHARE)
    } else if arg.starts_with(b"prefs") {
        Some(ADVERT_LOC_PREFS)
    } else {
        None
    }
}

/// The `> none`/`> prefs`/`> share` reply of `gps advert` and `get advert.loc`.
fn say_advert_loc(cx: &mut Cx<'_>) {
    match cx.host.prefs().advert_loc_policy {
        ADVERT_LOC_NONE => say!(cx, "> none"),
        ADVERT_LOC_PREFS => say!(cx, "> prefs"),
        ADVERT_LOC_SHARE => say!(cx, "> share"),
        _ => say!(cx, "Error, invalid policy"),
    }
}

fn gps_advert(cx: &mut Cx<'_>, command: &[u8]) {
    if command.len() == 10 {
        say_advert_loc(cx);
        return;
    }
    match advert_loc_policy(command.get(11..).unwrap_or_default()) {
        Some(p) => {
            cx.host.prefs_mut().advert_loc_policy = p;
            cx.save_prefs();
            say!(cx, "OK");
        }
        None => say!(cx, "Error, invalid policy"),
    }
}

fn gps_info(cx: &Cx<'_>) -> GpsInfo {
    cx.host.gps_info().unwrap_or(GpsInfo {
        state: GpsState::Standby,
        satellites: 0,
        last_fix_age_s: 0,
        next_search_s: 0,
        acquiring_s: 0,
        fix_live: false,
        position_ndeg: None,
    })
}

/// `> %.<prec>f`-style reply of a float.
fn say_fixed(cx: &mut Cx<'_>, prefix: &str, v: f64, prec: u32) {
    cx.r.truncate(cx.base);
    cx.r.push_str(prefix);
    let _ = write_fixed(&mut cx.r, v, prec);
}

/// `x.y%` as ZephCore prints a duty cycle: integer part, then one digit rounded in `float`.
fn duty_text(dc: f32) -> (i32, i32) {
    let int = dc as i32;
    let frac = ((dc - int as f32) * 10.0 + 0.5) as i32;
    (int, frac)
}

/// `handleRadioCmd`: the radio keys, first, as upstream. True if `command` was one.
fn handle_radio_cmd(cx: &mut Cx<'_>, command: &[u8]) -> bool {
    if let Some(config) = command.strip_prefix(b"get ") {
        radio_get(cx, config)
    } else if let Some(config) = command.strip_prefix(b"set ") {
        radio_set(cx, config)
    } else {
        false
    }
}

fn radio_get(cx: &mut Cx<'_>, config: &[u8]) -> bool {
    if config.starts_with(b"dutycycle") {
        let dc = 100.0 / (cx.host.prefs().airtime_factor + 1.0);
        let (i, f) = duty_text(dc);
        reply!(cx, "> {i}.{f}%");
    } else if config.starts_with(b"af") {
        say_fixed(cx, "> ", f64::from(cx.host.prefs().airtime_factor), 2);
    } else if config.starts_with(b"int.thresh") {
        reply!(cx, "> {}", cx.host.prefs().interference_threshold);
    } else if config.starts_with(b"agc.reset.interval") {
        say!(cx, "Removed - Automatic AGC reset is on");
    } else if config.starts_with(b"multi.acks") {
        reply!(cx, "> {}", cx.host.prefs().multi_acks);
    } else if config.starts_with(b"radio.fem.rxgain") {
        let on = cx.host.prefs().fem_rxgain != 0;
        say!(cx, if on { "> on" } else { "> off" });
    } else if config.starts_with(b"radio.rxgain") {
        let on = cx.host.prefs().rx_boost != 0;
        say!(cx, if on { "> on" } else { "> off" });
    } else if config.starts_with(b"radio.active") {
        radio_active(cx);
    } else if let Some(n) = config
        .starts_with(b"mac.throttled")
        .then(|| cx.host.mac_throttled())
        .flatten()
    {
        reply!(cx, "> {n}");
    } else if config.starts_with(b"radio") {
        let p = cx.host.prefs();
        let (freq, bw, sf, cr) = (p.freq, p.bw, p.sf, p.cr);
        let mut b = Buf::<16>::new(15);
        let _ = write_fixed(&mut b, f64::from(bw), 3);
        let mut raw = [0u8; 16];
        raw[..b.as_str().len()].copy_from_slice(b.as_str().as_bytes());
        strip_trailing_zeros(&mut raw);
        let bw_text = utf8_prefix(c_str(&raw));
        say_fixed(cx, "> ", f64::from(freq), 3);
        let _ = write!(cx.r, ",{bw_text},{sf},{cr}");
    } else if config.starts_with(b"rxdelay") {
        say!(cx, "> adaptive (rxdelay deprecated)");
    } else if config.starts_with(b"txdelay") {
        let est = cx.host.contention_estimate();
        let win = cx.host.lbt_window_slots();
        say_fixed(cx, "> slots (est=", f64::from(est), 1);
        let _ = write!(cx.r, " win={win})");
    } else if config.starts_with(b"direct.txdelay") {
        say!(cx, "> adaptive (direct.txdelay deprecated)");
    } else if config.starts_with(b"path.hash.mode") {
        reply!(cx, "> {}", cx.host.prefs().path_hash_mode);
    } else if config == b"tx" {
        reply!(cx, "> {}", cx.host.prefs().tx_power_dbm);
    } else if config.starts_with(b"freqerr") {
        let cap = 256 - 2;
        cx.r.set_str(cx.base, "> ");
        let end = cx.base + 255;
        let mut w = Capped {
            inner: &mut cx.r,
            end,
        };
        if !cx.host.format_freq_error(&mut w, cap) {
            say!(cx, "not available");
        }
    } else if config.starts_with(b"freq") {
        say_fixed(cx, "> ", f64::from(cx.host.prefs().freq), 3);
    } else {
        return false;
    }
    true
}

fn radio_set(cx: &mut Cx<'_>, config: &[u8]) -> bool {
    let ts = cx.sender_ts;
    if let Some(arg) = config.strip_prefix(b"dutycycle ") {
        // The floor is 10 %, not Arduino's 1 %: the stored airtime factor is bounded to 0..9.
        let d = defaults(cx);
        match cli_float(arg, 100.0 / (d.airtime_factor + 1.0)) {
            None => say!(cx, "ERROR: dutycycle must be 10-100, or default"),
            Some(dc) if !(10.0..=100.0).contains(&dc) => {
                say!(cx, "ERROR: dutycycle must be 10-100")
            }
            Some(dc) => {
                let af = (100.0 / dc) - 1.0;
                cx.host.prefs_mut().airtime_factor = af;
                cx.save_prefs();
                let actual = 100.0 / (af + 1.0);
                let (i, f) = duty_text(actual);
                reply!(cx, "OK - {i}.{f}%");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"af ") {
        let d = defaults(cx);
        match cli_float(arg, d.airtime_factor) {
            None => say!(cx, "Error: expected a number or default"),
            Some(af) if !(0.0..=AIRTIME_FACTOR_MAX).contains(&af) => {
                say!(cx, "Error: af must be 0-9")
            }
            Some(af) => {
                cx.host.prefs_mut().airtime_factor = af;
                cx.save_prefs();
                say!(cx, "OK");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"int.thresh ") {
        if cx.host.caps().role == Role::Companion {
            say!(cx, "Error: not supported on companion");
        } else {
            let d = defaults(cx);
            match cli_num(arg, i64::from(d.interference_threshold)).map(u8::try_from) {
                Some(Ok(v)) => {
                    cx.host.prefs_mut().interference_threshold = v;
                    cx.save_prefs();
                    say!(cx, "OK");
                }
                _ => say!(cx, "Error: range 0-255, or default"),
            }
        }
    } else if config.starts_with(b"agc.reset.interval ") {
        say!(cx, "Removed - Automatic AGC reset is on");
    } else if let Some(arg) = config.strip_prefix(b"multi.acks ") {
        let d = defaults(cx);
        match cli_num(arg, i64::from(d.multi_acks)) {
            Some(v @ (0 | 1)) => {
                cx.host.prefs_mut().multi_acks = v as u8;
                cx.save_prefs();
                say!(cx, "OK");
            }
            _ => say!(cx, "Error: must be 0, 1 or default"),
        }
    } else if let Some(arg) = config.strip_prefix(b"radio ") {
        set_radio(cx, arg);
    } else if let Some(arg) = config.strip_prefix(b"rxdelay ") {
        let d = defaults(cx);
        cx.host.prefs_mut().rx_delay_base = if is_default(arg) {
            d.rx_delay_base
        } else {
            atof(arg) as f32
        };
        cx.save_prefs();
        say!(cx, "OK (ignored: rxdelay is now adaptive)");
    } else if let Some(arg) = config.strip_prefix(b"txdelay ") {
        let d = defaults(cx);
        cx.host.prefs_mut().tx_delay_factor = if is_default(arg) {
            d.tx_delay_factor
        } else {
            atof(arg) as f32
        };
        cx.save_prefs();
        say!(cx, "OK (ignored: txdelay is now adaptive)");
    } else if let Some(arg) = config.strip_prefix(b"direct.txdelay ") {
        let d = defaults(cx);
        cx.host.prefs_mut().direct_tx_delay_factor = if is_default(arg) {
            d.direct_tx_delay_factor
        } else {
            atof(arg) as f32
        };
        cx.save_prefs();
        say!(cx, "OK (ignored: direct.txdelay is now adaptive)");
    } else if let Some(arg) = config.strip_prefix(b"path.hash.mode ") {
        let d = defaults(cx);
        match cli_num(arg, i64::from(d.path_hash_mode)) {
            Some(m @ 0..3) => {
                cx.host.prefs_mut().path_hash_mode = m as u8;
                cx.save_prefs();
                say!(cx, "OK");
            }
            _ => say!(cx, "Error, must be 0, 1, 2 or default"),
        }
    } else if let Some(arg) = config.strip_prefix(b"tx ") {
        let d = defaults(cx);
        let max_tx = i64::from(cx.host.caps().build.max_tx_power_dbm.unwrap_or(30));
        match cli_num(arg, i64::from(d.tx_power_dbm)) {
            Some(v) if (-9..=max_tx).contains(&v) => {
                cx.host.prefs_mut().tx_power_dbm = v as i8;
                cx.save_prefs();
                cx.fx.radio_reconfigure = Some(RadioChange::TxPower(v as i8));
                reply!(cx, "OK - tx power={v} dBm");
            }
            _ => reply!(cx, "Error: range -9 to {max_tx} dBm, or default"),
        }
    } else if ts == 0 && config.starts_with(b"freq ") {
        set_freq(cx, &config[5..]);
    } else if let Some(arg) = config.strip_prefix(b"radio.fem.rxgain ") {
        let d = defaults(cx);
        let v = cli_on_off(arg, i32::from(d.fem_rxgain));
        if v == 0 || v == 1 {
            // Always saved, then applied live; the reply says when the radio cannot.
            cx.host.prefs_mut().fem_rxgain = v as u8;
            cx.save_prefs();
            if cx.host.set_fem_rx_gain(v == 1) {
                reply!(cx, "OK - radio.fem.rxgain={v}");
            } else {
                say!(cx, "Error: unsupported");
            }
        } else {
            say!(cx, "Error: must be 0, 1, on, or off");
        }
    } else if let Some(arg) = config.strip_prefix(b"radio.rxgain ") {
        let d = defaults(cx);
        let v = cli_on_off(arg, i32::from(d.rx_boost));
        if v == 0 || v == 1 {
            cx.host.prefs_mut().rx_boost = v as u8;
            cx.save_prefs();
            if cx.host.set_rx_boosted_gain(v == 1) {
                reply!(cx, "OK - radio.rxgain={v}");
            } else {
                say!(cx, "Error: unsupported");
            }
        } else {
            say!(cx, "Error: must be 0, 1, on, or off");
        }
    } else {
        return false;
    }
    true
}

/// Refuses, and returns true, when the command came over the companion's WiFi: the node would not
/// come back by itself.
fn refuse_halt(cx: &mut Cx<'_>) -> bool {
    if cx.host.halt_allowed() {
        return false;
    }
    say!(cx, crate::cli::HALT_REFUSED_OVER_WIFI);
    true
}

/// Replies `Err - ...` and returns true when the transmit gate is closed (a command that would
/// transmit must not claim success).
pub(crate) fn refuse_tx(cx: &mut Cx<'_>) -> bool {
    match cx.host.tx_gate().cli_error() {
        Some(e) => {
            say!(cx, e);
            true
        }
        None => false,
    }
}

/// `get radio.active`: the preset the radio runs now (which `get radio`, the saved preset, may
/// differ from until a reboot), whether transmit is on, and how many frames were refused.
fn radio_active(cx: &mut Cx<'_>) {
    let Some(a) = cx.host.radio_active() else {
        say!(cx, "not available");
        return;
    };
    let Some((m, dbm)) = a.modem else {
        reply!(
            cx,
            "> unknown tx_enabled={} ({}) tx_blocked={} pkt_status_retries={} rssi_zero={} dc:{}",
            u8::from(a.gate.is_open()),
            a.gate.label(),
            a.blocked,
            a.diag.0,
            a.diag.1,
            a.dc.label()
        );
        radio_restarts(cx, a.restarts);
        return;
    };
    let mut b = Buf::<16>::new(15);
    let _ = write_fixed(&mut b, f64::from(m.bw_khz), 3);
    let mut raw = [0u8; 16];
    raw[..b.as_str().len()].copy_from_slice(b.as_str().as_bytes());
    strip_trailing_zeros(&mut raw);
    let bw_text = utf8_prefix(c_str(&raw));
    say_fixed(cx, "> ", f64::from(m.freq_mhz), 3);
    let _ = write!(
        cx.r,
        ",{bw_text},{},{} tx={dbm} tx_enabled={} ({}) tx_blocked={} pkt_status_retries={} rssi_zero={} dc:{}",
        m.sf,
        m.cr,
        u8::from(a.gate.is_open()),
        a.gate.label(),
        a.blocked,
        a.diag.0,
        a.diag.1,
        a.dc.label()
    );
    radio_restarts(cx, a.restarts);
}

/// The end of `get radio.active` once the radio chip had to be restarted; nothing before that.
fn radio_restarts(cx: &mut Cx<'_>, (n, why): (u32, &str)) {
    if n != 0 {
        let _ = write!(cx.r, " restarts={n} ({why})");
    }
}

fn set_radio(cx: &mut Cx<'_>, arg: &[u8]) {
    let arg = &arg[..arg.len().min(TMP_TEXT)];
    let (parts, num) = parse_text_parts::<4>(arg, b',');
    let d = defaults(cx);
    // `set radio default` restores all four together: they are one interop-critical set.
    let want_def = num == 1 && is_default(parts[0]);
    let freq = if want_def {
        d.freq
    } else if num > 0 {
        strtof(parts[0]).0
    } else {
        0.0
    };
    let bw = if want_def {
        d.bw
    } else if num > 1 {
        strtof(parts[1]).0
    } else {
        0.0
    };
    let sf = if want_def {
        d.sf
    } else if num > 2 {
        radio_field(parts[2])
    } else {
        0
    };
    let cr = if want_def {
        d.cr
    } else if num > 3 {
        radio_field(parts[3])
    } else {
        0
    };
    let plausible = (RADIO_FREQ_MIN_MHZ..=RADIO_FREQ_MAX_MHZ).contains(&freq)
        && (5..=12).contains(&sf)
        && (5..=8).contains(&cr)
        && bw_valid(cx, bw);
    let radio = radio_kind(cx);
    if plausible && radio_freq_valid(freq, radio) {
        let p = cx.host.prefs_mut();
        let old = ModemConfig {
            freq_mhz: p.freq,
            bw_khz: p.bw,
            sf: p.sf,
            cr: p.cr,
        };
        p.freq = freq;
        p.bw = bw;
        p.sf = sf;
        p.cr = cr;
        offgrid_freq_edited(p);
        // The prefs take the new preset for the next boot; the radio stays on the old one.
        cx.fx.save |= SaveMask::PREFS;
        cx.fx.radio_reconfigure = Some(RadioChange::KeepRunning(old));
        // A new channel or detPeak table invalidates what the CAD learned; a coding-rate
        // change alone does neither.
        if freq != old.freq_mhz || bw != old.bw_khz || sf != old.sf {
            reset_cad_state(cx, true);
            say!(cx, "OK - reboot to apply (CAD reset)");
        } else {
            say!(cx, "OK - reboot to apply");
        }
    } else {
        // ZephCore names `7-500` here on an LR2021 too.
        let bw = if is_lr1110(cx) { "10-500" } else { "7-500" };
        let f = if plausible {
            radio.freq_range_str()
        } else {
            "150-2500"
        };
        reply!(
            cx,
            "Error: freq {f}, bw {bw} (a LoRa bandwidth), sf 5-12, cr 5-8, or default"
        );
    }
}

fn set_freq(cx: &mut Cx<'_>, arg: &[u8]) {
    let d = defaults(cx);
    let radio = radio_kind(cx);
    match cli_float(arg, d.freq) {
        Some(f) if radio_freq_valid(f, radio) => {
            let p = cx.host.prefs_mut();
            let old = ModemConfig {
                freq_mhz: p.freq,
                bw_khz: p.bw,
                sf: p.sf,
                cr: p.cr,
            };
            p.freq = f;
            offgrid_freq_edited(p);
            cx.save_prefs();
            cx.fx.radio_reconfigure = Some(RadioChange::KeepRunning(old));
            if f != old.freq_mhz {
                reset_cad_state(cx, true);
                say!(cx, "OK - reboot to apply (CAD reset)");
            } else {
                say!(cx, "OK - reboot to apply");
            }
        }
        Some(f) if (RADIO_FREQ_MIN_MHZ..=RADIO_FREQ_MAX_MHZ).contains(&f) => {
            let range = radio.freq_range_str();
            reply!(cx, "Error: range {range} MHz, or default");
        }
        _ => say!(cx, "Error: range 150-2500 MHz, or default"),
    }
}

/// `snprintf("> %s%s")`-style helper for the LED mode names.
fn mode_name(names: &[&'static str; 4], v: u8) -> &'static str {
    names.get(usize::from(v)).copied().unwrap_or("?")
}

fn mode_value(names: &[&str; 4], arg: &[u8], def: u8) -> Option<u8> {
    let s = skip_space(arg);
    if is_default(s) {
        return Some(def);
    }
    names
        .iter()
        .position(|n| n.as_bytes() == s)
        .map(|i| i as u8)
}

/// `handleGetCmd`; `config` is what follows `get `.
pub(crate) fn handle_get_cmd(cx: &mut Cx<'_>, config: &[u8]) {
    let ts = cx.sender_ts;
    let caps = *cx.host.caps();
    // The PA fan of a board with one (MeshCore's T-Beam 1W variant answers before the common
    // commands); every other board falls through.
    #[cfg(any(test, feature = "pa-fan"))]
    if config == b"fan" && super::fan::get(cx) {
        return;
    }
    if caps.role == Role::Companion && companion_get(cx, config) {
        return;
    }
    if super::low_batt::get(cx, config) {
        return;
    }
    if config == b"pm" {
        let cap = 256;
        cx.r.truncate(cx.base);
        let end = cx.base + 255;
        let mut w = Capped {
            inner: &mut cx.r,
            end,
        };
        if !cx.host.format_pm_stats(&mut w, cap) {
            say!(cx, "Error: no light sleep on this build");
        }
        return;
    }
    // "leds.radio", "leds.hb" and "leds.brightness" must stay above "leds": that one compares
    // only four characters.
    if config.starts_with(b"leds.radio") {
        let n = mode_name(&LEDS_RADIO_NAMES, cx.host.prefs().leds_radio_mode);
        let tail = if caps.radio_led {
            ""
        } else {
            " (no radio LED on this board)"
        };
        reply!(cx, "> {n}{tail}");
    } else if config.starts_with(b"leds.hb") {
        let n = mode_name(&LEDS_HB_NAMES, cx.host.prefs().leds_hb_mode);
        let tail = if caps.hb_led {
            ""
        } else {
            " (no heartbeat LED on this board)"
        };
        reply!(cx, "> {n}{tail}");
    } else if config.starts_with(b"leds.brightness") {
        reply!(cx, "> {}%", cx.host.prefs().led_brightness);
    } else if config.starts_with(b"leds") {
        let off = cx.host.prefs().leds_disabled != 0;
        say!(cx, if off { "> off" } else { "> on" });
    } else if caps.buzzer && config.starts_with(b"buzzer") {
        let mode = buzzer_mode_from_prefs(cx.host.prefs().buzzer_quiet);
        reply!(cx, "> {mode} ({})", buzzer_mode_name(mode));
    } else if caps.role == Role::RoomServer && config.starts_with(b"allow.read.only") {
        let on = cx.host.prefs().allow_read_only != 0;
        say!(cx, if on { "> on" } else { "> off" });
    } else if config.starts_with(b"flood.advert.interval") {
        reply!(cx, "> {}", cx.host.prefs().flood_advert_interval);
    } else if config.starts_with(b"advert.interval") {
        reply!(cx, "> {}", u32::from(cx.host.prefs().advert_interval) * 2);
    } else if config.starts_with(b"advert.loc") {
        // As upstream: the same setting as `gps advert`.
        say_advert_loc(cx);
    } else if config.starts_with(b"guest.password") {
        cx.r.set_str(cx.base, "> ");
        let pw = cx.host.prefs().guest_password;
        cx.r.push_bytes(&pw);
    } else if caps.role != Role::Companion && config.starts_with(b"ro.password") {
        // MeshCore 1.19 (`memcmp(config, "ro.password", 11)`).
        cx.r.set_str(cx.base, "> ");
        let pw = cx.host.prefs().ro_password;
        cx.r.push_bytes(&pw);
    } else if ts == 0 && config.starts_with(b"prv.key") && cx.host.private_key_export_allowed() {
        cx.host.note_secret_reply();
        cx.r.set_str(cx.base, "> ");
        let key = cx.host.identity().export();
        write_hex(&mut cx.r, &key[..64]);
    } else if config.starts_with(b"name") {
        cx.r.set_str(cx.base, "> ");
        let n = cx.host.prefs().node_name;
        cx.r.push_bytes(&n);
    } else if config.starts_with(b"repeat") {
        let on = if cx.host.has_offgrid_mode() {
            cx.host.is_offgrid_active()
        } else {
            cx.host.prefs().disable_fwd == 0
        };
        say!(cx, if on { "> on" } else { "> off" });
    } else if config.starts_with(b"lat") {
        say_fixed(cx, "> ", cx.host.prefs().node_lat, 6);
    } else if config.starts_with(b"lon") {
        say_fixed(cx, "> ", cx.host.prefs().node_lon, 6);
    } else if config.starts_with(b"flood.max.advert") {
        reply!(cx, "> {}", cx.host.prefs().flood_max_advert);
    } else if config.starts_with(b"flood.max.unscoped") {
        reply!(cx, "> {}", cx.host.prefs().flood_max_unscoped);
    } else if config.starts_with(b"flood.max") {
        reply!(cx, "> {}", cx.host.prefs().flood_max);
    } else if let Some(s) = config
        .starts_with(b"flood.retry.stats")
        .then(|| cx.host.flood_retry_stats())
        .flatten()
    {
        reply!(
            cx,
            "> tracked={} echoed={} resent={} rescued={} skipped={}",
            s.tracked,
            s.echoed,
            s.resent,
            s.rescued,
            s.skipped
        );
    } else if config.starts_with(b"flood.retry.wait") {
        match cx.host.prefs().flood_retry_wait {
            0 => say!(cx, "> auto"),
            ms => reply!(cx, "> {ms}"),
        }
    } else if config.starts_with(b"flood.retry") && !config.starts_with(b"flood.retry.stats") {
        say_off_or(cx, u32::from(cx.host.prefs().flood_retry));
    } else if config.starts_with(b"flood.advert.gap") {
        if repeater_only(cx) {
            say_off_or(cx, u32::from(cx.host.prefs().flood_advert_gap));
        }
    } else if config.starts_with(b"flood.rate") {
        if repeater_only(cx) {
            say_off_or(cx, u32::from(cx.host.prefs().flood_rate));
        }
    } else if let Some(s) = config
        .starts_with(b"flood.drop.stats")
        .then(|| cx.host.flood_drop_stats())
        .flatten()
    {
        reply!(
            cx,
            "> hops={} loop={} advert={} rate={}",
            s.hops,
            s.loops,
            s.advert,
            s.rate
        );
    } else if config.starts_with(b"owner.info") {
        cx.r.set_str(cx.base, "> ");
        let mut info = cx.host.prefs().owner_info;
        for b in info.iter_mut().filter(|b| **b == b'\n') {
            *b = b'|';
        }
        cx.r.push_bytes(&info);
    } else if config.starts_with(b"loop.detect") {
        let t = match cx.host.prefs().loop_detect {
            0 => "> off",
            LOOP_DETECT_MINIMAL => "> minimal",
            LOOP_DETECT_MODERATE => "> moderate",
            _ => "> strict",
        };
        say!(cx, t);
    } else if config.starts_with(b"public.key") {
        cx.r.set_str(cx.base, "> ");
        let key = cx.host.identity().identity().pub_key;
        write_hex(&mut cx.r, &key);
    } else if config.starts_with(b"role") {
        reply!(cx, "> {}", caps.role.name());
    } else if config.starts_with(b"pwrmgt.support") {
        say!(
            cx,
            if caps.pwrmgt {
                "> supported"
            } else {
                "> unsupported"
            }
        );
    } else if config.starts_with(b"pwrmgt.source") {
        if caps.pwrmgt {
            let ext = cx.host.external_powered();
            say!(cx, if ext { "> external" } else { "> battery" });
        } else {
            say!(cx, "ERROR: Power management not supported");
        }
    } else if config.starts_with(b"pwrmgt.bootreason") {
        let (r, s) = (cx.host.reset_reason(), cx.host.shutdown_reason());
        cx.r.set(cx.base, format_args!("> Reset: {r}; Shutdown: {s}"));
    } else if config.starts_with(b"pwrmgt.bootmv") {
        if caps.pwrmgt {
            reply!(cx, "> {} mV", cx.host.boot_voltage_mv());
        } else {
            say!(cx, "ERROR: Power management not supported");
        }
    } else if config.starts_with(b"bootloader.ver") {
        match cx.host.bootloader_version() {
            Some(v) => {
                // ZephCore copies the version into a `char[32]`, so a longer string (the oracle
                // harness's default `UF2 Bootloader 0.9.2` is 20 bytes; a board may give more)
                // is cut at 31 bytes. Keep the copy so the reply matches byte for byte.
                let mut t = Buf::<32>::new(31);
                let _ = t.write_str(v);
                reply!(cx, "> {}", t.as_str());
            }
            None => say!(cx, "> unknown"),
        }
    } else if config.starts_with(b"adc.multiplier") {
        let mult = cx.host.adc_multiplier();
        if mult == 0.0 {
            say!(cx, "Error: unsupported by this board");
        } else {
            let mv = cx.host.battery_mv();
            say_fixed(cx, "> ", f64::from(mult), 3);
            if mv > 0 {
                let target = caps.battery_full_mv;
                let _ = write!(cx.r, "  ({mv} mV, target >= {target} mV for 100%)");
            } else {
                let _ = write!(cx.r, "  (no ADC reading)");
            }
        }
    } else if config.starts_with(b"rxduty") {
        reply!(cx, "> {}", cx.host.prefs().rx_duty_cycle);
    } else if config.starts_with(b"display.rotate") {
        if caps.display && caps.display_rotate {
            // The live panel state, not the stored byte: they differ only when a rotation was
            // refused, which is the case worth seeing.
            reply!(cx, "> {}", u8::from(cx.host.display_is_rotated()));
        } else {
            say!(cx, "> unsupported (panel cannot rotate)");
        }
    } else if config.starts_with(b"input.rotate") {
        reply!(cx, "> {}", u8::from(cx.host.input_is_flipped()));
    } else if config.starts_with(b"tz.offset") {
        let m = tz_offset_minutes(cx.host.prefs().tz_offset);
        cx.r.set_str(cx.base, "> ");
        tz_offset_format_hours(m, &mut cx.r);
    } else if config.starts_with(b"gps diag") {
        // Self-limiting on the remote path: the report is bounded by what is left of the reply.
        let cap = cx.reply_cap();
        cx.r.set_str(cx.base, "> ");
        let end = cx.base + cap - 1;
        let mut w = Capped {
            inner: &mut cx.r,
            end,
        };
        cx.host.gps_diag_report(&mut w, cap.saturating_sub(2));
    } else if config.starts_with(b"gps standby") {
        reply!(cx, "> {}", cx.host.prefs().gps_standby_max);
    } else if config.starts_with(b"gps duty") {
        let s = cx.host.gps_poll_interval_sec();
        if s == 0 {
            say!(cx, "> always on (0)");
        } else {
            reply!(cx, "> {s}");
        }
    } else if config.starts_with(b"gps") {
        get_gps(cx);
    } else if config.starts_with(b"dc.restarts") {
        reply!(cx, "> {}", cx.host.duty_cycle_restarts());
    } else if config.starts_with(b"probe.interval") {
        reply!(cx, "> {}", cx.host.prefs().probe_interval);
    } else if config.starts_with(b"cad.stats") {
        // ZephCore-only; must stay ahead of the "cad" prefix matches below.
        let cap = cx.reply_cap();
        cx.r.set_str(cx.base, "> ");
        let end = cx.base + cap - 1;
        let mut w = Capped {
            inner: &mut cx.r,
            end,
        };
        if !cx.host.format_cad_status(&mut w, cap.saturating_sub(2)) {
            say!(cx, "not available");
        }
    } else if config.starts_with(b"lbt.stats") {
        // Cut to the remote reply buffer like cad.stats.
        let cap = cx.reply_cap();
        cx.r.set_str(cx.base, "> ");
        let end = cx.base + cap - 1;
        let mut w = Capped {
            inner: &mut cx.r,
            end,
        };
        if !cx.host.format_lbt_stats(&mut w, cap.saturating_sub(2)) {
            say!(cx, "not available");
        }
    } else if config.starts_with(b"cad.auto") {
        let on = cx.host.prefs().cad_auto != 0;
        say!(cx, if on { "> on" } else { "> off" });
    } else if config.starts_with(b"cad.offset") {
        reply!(cx, "> {}", cx.host.prefs().cad_offset);
    } else if config.starts_with(b"cad.ceiling") {
        reply!(cx, "> {}", cx.host.prefs().cad_ceiling);
    } else if config.starts_with(b"cad.busycap") {
        let v = cx.host.prefs().cad_busycap;
        if v == 0 {
            say!(cx, "> 0 (off)");
        } else {
            reply!(cx, "> {v}");
        }
    } else if config == b"cad" {
        // ZephCore always does CAD: a constant, kept for the apps that parse the word.
        say!(cx, "> on");
    } else if config.starts_with(b"extra.sf") {
        // No "> " prefix and a sentence for the empty case, as Arduino MeshCore.
        let sfs = cx.host.prefs().extra_sf;
        cx.r.truncate(cx.base);
        let mut shown = 0;
        for &sf in sfs.iter().take(EXTRA_SF_MAX).take_while(|&&s| s != 0) {
            if shown > 0 {
                cx.r.push_str(",");
            }
            let _ = write!(cx.r, "{sf}");
            shown += 1;
        }
        if shown == 0 {
            say!(cx, "No extra SF configured");
        }
    } else if config.starts_with(b"meshtimesync") {
        if !cx.host.mesh_time_sync_available() {
            say!(cx, "not available");
        } else {
            // Only the local console gets the full evidence table.
            let cap = cx.reply_cap();
            let now = cx.host.clock_now();
            let enabled = cx.host.prefs().meshtimesync != 0;
            cx.r.truncate(cx.base);
            let end = cx.base + cap - 1;
            let mut w = Capped {
                inner: &mut cx.r,
                end,
            };
            cx.host.format_mesh_time_sync(&mut w, cap, now, enabled);
        }
    } else if config == b"ota.ap" && ota_ap_supported(&caps) {
        let v = usize::from(cx.host.prefs().ota_ap.min(1));
        reply!(cx, "> {}", OTA_AP_NAMES[v]);
    } else {
        cx.r.truncate(cx.base);
        cx.r.push_str("??: ");
        cx.r.push_str(utf8_prefix(config));
    }
}

fn get_gps(cx: &mut Cx<'_>) {
    if !cx.host.gps_detected() {
        say!(cx, "> not found");
    } else if !cx.host.gps_enabled() {
        say!(cx, "> off");
    } else {
        let g = gps_info(cx);
        let state = match g.state {
            GpsState::Off => "off",
            GpsState::Standby => "standby",
            GpsState::Acquiring => "acquiring",
            GpsState::Unknown => "unknown",
        };
        if let Some((lat, lon)) = g.position_ndeg {
            cx.r.truncate(cx.base);
            let _ = write!(
                cx.r,
                "> on state={state} sats={} fix={}s ago lat=",
                g.satellites, g.last_fix_age_s
            );
            let _ = write_fixed(&mut cx.r, lat as f64 / 1e9, 6);
            cx.r.push_str(" lon=");
            let _ = write_fixed(&mut cx.r, lon as f64 / 1e9, 6);
        } else if g.next_search_s > 0 {
            reply!(
                cx,
                "> on state={state} sats={} no fix next={}s",
                g.satellites,
                g.next_search_s
            );
        } else {
            reply!(cx, "> on state={state} sats={} no fix", g.satellites);
        }
    }
}

/// `get` commands in the form of MeshCore 1.19's companion (`MyMesh::handleCommand`): the
/// Bluetooth name, the buzzer state, the time zone and the ADC multiplier. True if `config` was
/// one of them; the ZephCore forms and extras behind them (`get buzzer mode`, ...) are reached
/// through the common handler.
#[inline(never)]
fn companion_get(cx: &mut Cx<'_>, config: &[u8]) -> bool {
    match config {
        b"ble.name" => {
            let custom = cx.host.prefs().ble_name;
            cx.r.set_str(cx.base, "> ");
            if c_str(&custom).is_empty() {
                cx.r.push_str(BLE_NAME_PREFIX);
                let node = cx.host.prefs().node_name;
                cx.r.push_bytes(&node);
            } else {
                cx.r.push_bytes(&custom);
            }
        }
        b"buzzer" if cx.host.caps().buzzer => {
            // `> on` while it sounds (the sound-only mode counts), `> off` otherwise.
            let sounds = matches!(buzzer_mode_from_prefs(cx.host.prefs().buzzer_quiet), 1 | 3);
            say!(cx, if sounds { "> on" } else { "> off" });
        }
        b"tz.offset" => {
            // Two decimals for an odd quarter hour (5.75), else one.
            let tz = cx.host.prefs().tz_offset;
            let q = tz * 4.0;
            let odd_quarter = q == (q as i32) as f32 && (q as i32) & 1 != 0;
            say_fixed(cx, "> ", f64::from(tz), if odd_quarter { 2 } else { 1 });
        }
        b"adc.multiplier" => {
            let mult = cx.host.adc_multiplier();
            if mult == 0.0 {
                say!(cx, "Error: unsupported");
            } else {
                say_fixed(cx, "> ", f64::from(mult), 3);
            }
        }
        _ => return false,
    }
    true
}

/// `set` commands in the form of MeshCore 1.19's companion; see [`companion_get`].
#[inline(never)]
fn companion_set(cx: &mut Cx<'_>, config: &[u8]) -> bool {
    if config == b"ble.name" {
        cx.host.prefs_mut().ble_name[0] = 0;
        cx.save_prefs();
        cx.r.set_str(cx.base, "> BLE name reset to ");
        cx.r.push_str(BLE_NAME_PREFIX);
        let node = cx.host.prefs().node_name;
        cx.r.push_bytes(&node);
        cx.r.push_str(" (reboot to apply)");
    } else if let Some(name) = config.strip_prefix(b"ble.name ") {
        if is_valid_name(c_str(name)) {
            strzcpy(&mut cx.host.prefs_mut().ble_name, name);
            cx.save_prefs();
            let now = cx.host.prefs().ble_name;
            cx.r.set_str(cx.base, "> BLE name is now ");
            cx.r.push_bytes(&now);
            cx.r.push_str(" (reboot to apply)");
        } else {
            say!(cx, "Error, bad chars");
        }
    } else if let Some(arg) = config.strip_prefix(b"tz.offset ") {
        // `atof`: text that is no number is 0; `default` is this port's extra. Any float in
        // range is kept as given; the clock rounds it to the quarter hour.
        let tz = if is_default(arg) {
            0.0
        } else {
            atof(arg) as f32
        };
        if tz.is_nan() || tz < TZ_MIN as f32 || tz > TZ_MAX as f32 {
            say!(cx, "Error, must be from -12 to +14");
        } else {
            cx.host.prefs_mut().tz_offset = tz;
            // The screen's named zone gives way to the offset that was just set (the phone
            // app's setting must take effect).
            #[cfg(any(test, feature = "ui-tap"))]
            {
                cx.host.prefs_mut().tz_zone = 0;
            }
            cx.save_prefs();
            say!(cx, "OK");
        }
    } else if let Some(arg) = config.strip_prefix(b"adc.multiplier ") {
        // The calibration forms (`target`, `full`) are this port's; the rest is 1.19's.
        if arg.starts_with(b"target") || arg.starts_with(b"full") {
            return false;
        }
        let mult = if is_default(arg) {
            0.0
        } else {
            atof(arg) as f32
        };
        if mult.is_nan() || !(0.0..=10.0).contains(&mult) {
            say!(cx, "Error, must be from 0 to 10");
        } else if cx.host.set_adc_multiplier(mult) {
            cx.host.prefs_mut().adc_multiplier = mult;
            cx.save_prefs();
            if mult == 0.0 {
                say!(cx, "OK - using default board multiplier");
            } else {
                say_fixed(cx, "OK - multiplier set to ", f64::from(mult), 3);
            }
        } else {
            say!(cx, "Error: unsupported");
        }
    } else {
        return false;
    }
    true
}

fn buzzer_mode_from_prefs(b: u8) -> u8 {
    match b {
        0 => 1,
        2 => 2,
        3 => 3,
        _ => 0,
    }
}

fn buzzer_prefs_from_mode(mode: u8) -> u8 {
    match mode {
        1 => 0,
        2 => 2,
        3 => 3,
        _ => 1,
    }
}

fn buzzer_mode_name(mode: u8) -> &'static str {
    match mode {
        1 => "sound+vib",
        2 => "vibrate",
        3 => "sound",
        _ => "silent",
    }
}

fn strtoul_u32(s: &[u8]) -> (u32, usize) {
    let mut i = s
        .iter()
        .take_while(|b| matches!(**b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r'))
        .count();
    let mut neg = false;
    match s.get(i) {
        Some(b'-') => {
            neg = true;
            i += 1;
        }
        Some(b'+') => i += 1,
        _ => {}
    }
    let start = i;
    let mut v: u64 = 0;
    while let Some(&d) = s.get(i).filter(|d| d.is_ascii_digit()) {
        v = (v * 10 + u64::from(d - b'0')).min(u64::from(u32::MAX));
        i += 1;
    }
    if i == start {
        return (0, 0);
    }
    let v = v as u32;
    (if neg { v.wrapping_neg() } else { v }, i)
}

/// `handleSetCmd`; `config` is what follows `set `.
pub(crate) fn handle_set_cmd(cx: &mut Cx<'_>, config: &[u8]) {
    let ts = cx.sender_ts;
    let caps = *cx.host.caps();
    #[cfg(any(test, feature = "pa-fan"))]
    if config.starts_with(b"fan") && super::fan::set(cx, config) {
        return;
    }
    let companion = caps.role == Role::Companion;
    if companion && companion_set(cx, config) {
        return;
    }
    if super::low_batt::set(cx, config) {
        return;
    }
    if let Some(arg) = config.strip_prefix(b"leds.radio ") {
        let d = defaults(cx);
        match mode_value(&LEDS_RADIO_NAMES, arg, d.leds_radio_mode) {
            None => say!(cx, "Error: must be tx, rx, all, off or default"),
            Some(m) => {
                cx.host.prefs_mut().leds_radio_mode = m;
                cx.host.set_leds_radio_mode(m);
                cx.save_prefs();
                let tail = if caps.radio_led {
                    ""
                } else {
                    " (no radio LED on this board)"
                };
                reply!(cx, "OK{tail}");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"leds.hb ") {
        let d = defaults(cx);
        match mode_value(&LEDS_HB_NAMES, arg, d.leds_hb_mode) {
            None => say!(cx, "Error: must be hb, unread, all, off or default"),
            Some(m) => {
                cx.host.prefs_mut().leds_hb_mode = m;
                cx.host.set_leds_hb_mode(m);
                cx.save_prefs();
                let tail = if caps.hb_led {
                    ""
                } else {
                    " (no heartbeat LED on this board)"
                };
                reply!(cx, "OK{tail}");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"leds.brightness ") {
        let (pct, used) = strtol(arg);
        let rest = &arg[used..];
        let trailing_pct = rest == b"%";
        if used == 0 || (!rest.is_empty() && !trailing_pct) || !(0..=100).contains(&pct) {
            say!(cx, "Error: must be 0-100");
        } else {
            cx.host.prefs_mut().led_brightness = pct as u8;
            cx.host.set_led_brightness_pct(pct as u8);
            cx.save_prefs();
            reply!(cx, "OK - leds.brightness={pct}%");
        }
    } else if let Some(arg) = config.strip_prefix(b"leds ") {
        let d = defaults(cx);
        let on = cli_on_off(arg, if d.leds_disabled != 0 { 0 } else { 1 });
        if on < 0 {
            say!(cx, "Error: must be on, off or default");
        } else {
            let disabled = on == 0;
            cx.host.prefs_mut().leds_disabled = u8::from(disabled);
            cx.host.set_leds_disabled(disabled);
            cx.save_prefs();
            say!(cx, "OK");
        }
    } else if caps.buzzer && config.starts_with(b"buzzer ") {
        set_buzzer(cx, &config[7..]);
    } else if let Some(arg) = config.strip_prefix(b"cad.auto ") {
        let d = defaults(cx);
        let on = cli_on_off(arg, i32::from(d.cad_auto));
        if on >= 0 {
            cx.host.prefs_mut().cad_auto = on as u8;
            cx.host.apply_cad_prefs();
            cx.save_prefs();
            say!(cx, "OK");
        } else {
            say!(cx, "Error: must be on, off or default");
        }
    } else if let Some(arg) = config.strip_prefix(b"cad.offset ") {
        let d = defaults(cx);
        match cli_num(arg, i64::from(d.cad_offset)) {
            None => reply!(
                cx,
                "Error: expected {CAD_OFFSET_MIN}..{CAD_OFFSET_MAX} or default"
            ),
            Some(v) if v < i64::from(CAD_OFFSET_MIN) || v > i64::from(CAD_OFFSET_MAX) => {
                reply!(
                    cx,
                    "Error: offset range is {CAD_OFFSET_MIN}..{CAD_OFFSET_MAX}"
                )
            }
            Some(v) => {
                cx.host.prefs_mut().cad_offset = v as i8;
                cx.host.apply_cad_prefs();
                cx.save_prefs();
                say!(cx, "OK");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"probe.interval ") {
        let d = defaults(cx);
        match cli_num(arg, i64::from(d.probe_interval)) {
            None => say!(
                cx,
                "Error: interval is 0 (probing off), 10-255 seconds, or default"
            ),
            Some(v) if v != 0 && !(10..=255).contains(&v) => {
                say!(cx, "Error: interval is 0 (probing off) or 10-255 seconds")
            }
            Some(v) => {
                cx.host.prefs_mut().probe_interval = v as u8;
                cx.host.apply_cad_prefs();
                cx.save_prefs();
                say!(cx, "OK");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"cad.busycap ") {
        let d = defaults(cx);
        match cli_num(arg, i64::from(d.cad_busycap)) {
            None => say!(cx, "Error: busycap is 0 (off), 10-90 percent, or default"),
            Some(v) if v != 0 && !(10..=90).contains(&v) => {
                say!(cx, "Error: busycap is 0 (off) or 10-90 percent")
            }
            Some(v) => {
                cx.host.prefs_mut().cad_busycap = v as u8;
                cx.host.apply_cad_prefs();
                cx.save_prefs();
                say!(cx, "OK");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"cad.ceiling ") {
        let d = defaults(cx);
        let range = i64::from(CAD_CEILING_MIN_S)..=i64::from(CAD_CEILING_MAX_S);
        match cli_num(arg, i64::from(d.cad_ceiling)) {
            Some(v) if range.contains(&v) => {
                // Read on every transmit, so it applies at once.
                cx.host.prefs_mut().cad_ceiling = v as u8;
                cx.save_prefs();
                say!(cx, "OK");
            }
            _ => say!(cx, "Error: ceiling is 5-59 seconds, or default"),
        }
    } else if config.starts_with(b"cad.reset") {
        // The offset and the base anchor go too, not only the statistics.
        reset_cad_state(cx, false);
        let off = cx.host.prefs().cad_offset;
        reply!(
            cx,
            "OK - CAD probe stats cleared, detPeak offset reset to {off}"
        );
    } else if let Some(arg) = config.strip_prefix(b"extra.sf ") {
        set_extra_sf(cx, arg);
    } else if caps.role == Role::RoomServer && config.starts_with(b"allow.read.only ") {
        let d = defaults(cx);
        let on = cli_on_off(&config[16..], i32::from(d.allow_read_only));
        if on >= 0 {
            cx.host.prefs_mut().allow_read_only = on as u8;
            cx.save_prefs();
            say!(cx, "OK");
        } else {
            say!(cx, "Error: must be on, off or default");
        }
    } else if let Some(arg) = config.strip_prefix(b"flood.advert.interval ") {
        let d = defaults(cx);
        match cli_num(arg, i64::from(d.flood_advert_interval)) {
            None => say!(cx, "Error: expected 0, 3-168 hours, or default"),
            Some(h) if (h > 0 && h < 3) || h > 168 => {
                say!(cx, "Error: interval range is 3-168 hours")
            }
            Some(h) => {
                cx.host.prefs_mut().flood_advert_interval = h as u8;
                cx.host.update_flood_advert_timer();
                cx.save_prefs();
                say!(cx, "OK");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"advert.loc ") {
        // As upstream: the same setting as `gps advert <policy>`.
        match advert_loc_policy(arg) {
            Some(p) => {
                cx.host.prefs_mut().advert_loc_policy = p;
                cx.save_prefs();
                say!(cx, "OK");
            }
            None => say!(cx, "Error, invalid policy"),
        }
    } else if let Some(arg) = config.strip_prefix(b"advert.interval ") {
        let d = defaults(cx);
        match cli_num(arg, i64::from(d.advert_interval) * 2) {
            None => reply!(
                cx,
                "Error: expected 0, {MIN_LOCAL_ADVERT_INTERVAL}-240 minutes, or default"
            ),
            Some(m) if (m > 0 && m < MIN_LOCAL_ADVERT_INTERVAL) || m > 240 => {
                reply!(
                    cx,
                    "Error: interval range is {MIN_LOCAL_ADVERT_INTERVAL}-240 minutes"
                )
            }
            Some(m) => {
                cx.host.prefs_mut().advert_interval = (m / 2) as u8;
                cx.host.update_advert_timer();
                cx.save_prefs();
                say!(cx, "OK");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"guest.password ") {
        // MeshCore 1.19: a set guest password must differ from the admin and read-only ones.
        if store_password(
            cx,
            PW_GUEST,
            arg,
            "Error, must differ from admin and ro passwords",
        ) {
            say!(cx, "OK");
        }
    } else if caps.role != Role::Companion
        && config.starts_with(b"ro.password")
        && matches!(config.get(11), None | Some(&b' '))
    {
        // MeshCore 1.19: `set ro.password` with no value clears it (read-only logins off); a
        // set one must differ from the admin and guest passwords.
        let arg = config.get(12..).unwrap_or_default();
        if store_password(
            cx,
            PW_RO,
            arg,
            "Error, must differ from admin and guest passwords",
        ) {
            say!(cx, "OK");
        }
    } else if let (true, Some(arg)) = (
        cx.host.private_key_import_allowed(),
        config.strip_prefix(b"prv.key "),
    ) {
        let mut prv = zeroize::Zeroizing::new([0u8; 64]);
        if from_hex(&mut prv[..], arg) && LocalIdentity::validate_private_key(&prv) {
            match LocalIdentity::import(&prv[..]) {
                Ok(id) => {
                    let pubk = id.identity().pub_key;
                    cx.host.stage_identity(id);
                    cx.fx.save |= SaveMask::IDENTITY;
                    cx.r.set_str(cx.base, "OK, reboot to apply! New pubkey: ");
                    write_hex(&mut cx.r, &pubk);
                }
                Err(_) => say!(cx, "Error, bad key"),
            }
        } else {
            say!(cx, "Error, bad key");
        }
    } else if let Some(arg) = config.strip_prefix(b"name ") {
        if is_valid_name(c_str(arg)) {
            strncpy(&mut cx.host.prefs_mut().node_name, arg);
            cx.save_prefs();
            say!(cx, "OK");
        } else {
            say!(cx, "Error: name cannot contain [ ] \\ : , ? *");
        }
    } else if let Some(arg) = config.strip_prefix(b"repeat ") {
        set_repeat(cx, arg, ts);
    } else if let Some(arg) = config.strip_prefix(b"lat ") {
        match cli_double(arg, defaults(cx).node_lat) {
            Some(v) if (-90.0..=90.0).contains(&v) => {
                cx.host.prefs_mut().node_lat = v;
                gps_guard_reference(cx);
                cx.save_prefs();
                say!(cx, "OK");
            }
            _ => say!(cx, "Error: range -90 to 90, or default"),
        }
    } else if let Some(arg) = config.strip_prefix(b"lon ") {
        match cli_double(arg, defaults(cx).node_lon) {
            Some(v) if (-180.0..=180.0).contains(&v) => {
                cx.host.prefs_mut().node_lon = v;
                gps_guard_reference(cx);
                cx.save_prefs();
                say!(cx, "OK");
            }
            _ => say!(cx, "Error: range -180 to 180, or default"),
        }
    } else if let Some(arg) = config.strip_prefix(b"flood.max.advert ") {
        set_flood_max(cx, arg, 0);
    } else if let Some(arg) = config.strip_prefix(b"flood.max.unscoped ") {
        set_flood_max(cx, arg, 1);
    } else if let Some(arg) = config.strip_prefix(b"flood.max ") {
        set_flood_max(cx, arg, 2);
    } else if let Some(arg) = config.strip_prefix(b"flood.retry.wait ") {
        let v = if is_word(arg, b"auto") || is_default(arg) {
            Some(0)
        } else {
            cli_num(arg, 0).filter(|v| {
                (i64::from(FLOOD_RETRY_WAIT_MIN_MS)..=i64::from(FLOOD_RETRY_WAIT_MAX_MS))
                    .contains(v)
            })
        };
        match v {
            Some(ms) => {
                cx.host.prefs_mut().flood_retry_wait = ms as u16;
                cx.save_prefs();
                say!(cx, "OK");
            }
            None => say!(cx, "Error: range 500-30000, auto, or default"),
        }
    } else if let Some(arg) = config.strip_prefix(b"flood.retry ") {
        let def = if companion { FLOOD_RETRY_COMPANION } else { 0 };
        match off_or_num(arg, def.into(), FLOOD_RETRY_MAX.into()) {
            Some(n) => {
                cx.host.prefs_mut().flood_retry = n as u8;
                cx.save_prefs();
                say!(cx, "OK");
            }
            None => say!(cx, "Error: range 0-3, off, or default"),
        }
    } else if let Some(arg) = config.strip_prefix(b"flood.advert.gap ") {
        if repeater_only(cx) {
            match off_or_num(arg, 0, FLOOD_ADVERT_GAP_MAX_MIN.into()) {
                Some(n) => {
                    cx.host.prefs_mut().flood_advert_gap = n as u16;
                    cx.save_prefs();
                    say!(cx, "OK");
                }
                None => say!(cx, "Error: range 0-1440, off, or default"),
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"flood.rate ") {
        if repeater_only(cx) {
            match off_or_num(arg, 0, u8::MAX.into()) {
                Some(n) => {
                    cx.host.prefs_mut().flood_rate = n as u8;
                    cx.save_prefs();
                    say!(cx, "OK");
                }
                None => say!(cx, "Error: range 0-255, off, or default"),
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"owner.info ") {
        let p = cx.host.prefs_mut();
        let n = c_str(arg).len().min(p.owner_info.len() - 1);
        p.owner_info.fill(0);
        for (d, &s) in p.owner_info.iter_mut().zip(&arg[..n]) {
            *d = if s == b'|' { b'\n' } else { s };
        }
        cx.save_prefs();
        say!(cx, "OK");
    } else if let Some(arg) = config.strip_prefix(b"loop.detect ") {
        // Loop detection runs only in the forward path of the server roles.
        if companion {
            say!(cx, "Error: not supported on companion");
            return;
        }
        let d = defaults(cx);
        let mode = if arg.starts_with(b"off") {
            Some(0)
        } else if arg.starts_with(b"minimal") {
            Some(LOOP_DETECT_MINIMAL)
        } else if arg.starts_with(b"moderate") {
            Some(LOOP_DETECT_MODERATE)
        } else if arg.starts_with(b"strict") {
            Some(LOOP_DETECT_STRICT)
        } else if is_default(arg) {
            Some(d.loop_detect)
        } else {
            None
        };
        match mode {
            Some(m) => {
                cx.host.prefs_mut().loop_detect = m;
                cx.save_prefs();
                say!(cx, "OK");
            }
            None => say!(
                cx,
                "Error, must be: off, minimal, moderate, strict, or default"
            ),
        }
    } else if config == b"adc.multiplier target" {
        say!(
            cx,
            "Error: need mV target  (e.g. set adc.multiplier target 4173)"
        );
    } else if let Some(arg) = config.strip_prefix(b"adc.multiplier target ") {
        // Calibrate against a voltage measured with a multimeter.
        let target = atoi(arg) as u16;
        let cur = cx.host.battery_mv();
        if cur == 0 {
            say!(cx, "Error: no ADC reading on this board");
        } else if !(3000..=4400).contains(&target) {
            say!(cx, "Error: target out of range (3000-4400 mV)");
        } else {
            calibrate(cx, cur, target);
        }
    } else if config.starts_with(b"adc.multiplier full") {
        // Against the battery curve's 100 % point; the board must be on a full charge.
        let cur = cx.host.battery_mv();
        if cur == 0 {
            say!(cx, "Error: no ADC reading on this board");
        } else {
            calibrate(cx, cur, caps.battery_full_mv);
        }
    } else if let Some(arg) = config.strip_prefix(b"adc.multiplier ") {
        let d = defaults(cx);
        let val = cli_float(arg, d.adc_multiplier);
        let bad = match val {
            None => true,
            Some(v) => (v != 0.0 && v < 100.0) || v > 30000.0 || v < 0.0,
        };
        if let (false, Some(v)) = (bad, val) {
            if cx.host.set_adc_multiplier(v) {
                cx.host.prefs_mut().adc_multiplier = v;
                cx.save_prefs();
                if v == 0.0 {
                    say!(cx, "OK - using default board multiplier");
                } else {
                    say_fixed(cx, "OK - multiplier set to ", f64::from(v), 3);
                }
            } else {
                say!(cx, "Error: unsupported by this board");
            }
        } else {
            say!(
                cx,
                "Error: invalid multiplier (0 to reset, 100-30000, or default)"
            );
        }
    } else if let Some(arg) = config.strip_prefix(b"rxduty ") {
        let d = defaults(cx);
        let v = cli_on_off(arg, i32::from(d.rx_duty_cycle));
        if v == 0 || v == 1 {
            cx.host.prefs_mut().rx_duty_cycle = v as u8;
            cx.save_prefs();
            reply!(cx, "OK - rxduty={v} (reboot to apply)");
        } else {
            say!(cx, "Error: must be 0, 1, on, or off");
        }
    } else if let Some(arg) = config.strip_prefix(b"display.rotate ") {
        // Rotates the panel 180 degrees, applied live.
        let d = defaults(cx);
        let v = cli_on_off(arg, i32::from(d.display_rotate));
        if v != 0 && v != 1 {
            say!(cx, "Error: must be 0, 1, on, or off");
        } else if caps.display {
            match cx.host.set_display_rotated(v == 1) {
                Ok(()) => {
                    // Persist only what the panel did, so a stored value never disagrees with
                    // the screen.
                    cx.host.prefs_mut().display_rotate = v as u8;
                    cx.save_prefs();
                    reply!(cx, "OK - display.rotate={v}");
                }
                Err(RotateError::NotSupported) => say!(cx, "Error: this panel cannot rotate"),
                Err(RotateError::Failed(e)) => reply!(cx, "Error: rotate failed ({e})"),
            }
        } else {
            say!(cx, "Error: no display");
        }
    } else if let Some(arg) = config.strip_prefix(b"input.rotate ") {
        let d = defaults(cx);
        let v = cli_on_off(arg, i32::from(d.input_rotate));
        if v == 0 || v == 1 {
            cx.host.set_input_flipped(v == 1);
            cx.host.prefs_mut().input_rotate = v as u8;
            cx.save_prefs();
            reply!(cx, "OK - input.rotate={v}");
        } else {
            say!(cx, "Error: must be 0, 1, on, or off");
        }
    } else if let Some(arg) = config.strip_prefix(b"tz.offset ") {
        let d = defaults(cx);
        match cli_float(arg, d.tz_offset) {
            None => reply!(cx, "Error: expected {TZ_MIN}..{TZ_MAX} or default"),
            Some(v) if v < TZ_MIN as f32 || v > TZ_MAX as f32 => {
                reply!(cx, "Error: offset range is {TZ_MIN}..{TZ_MAX}")
            }
            Some(v) if !tz_offset_valid(v) => {
                say!(
                    cx,
                    "Error: offset must be whole quarter hours (e.g. 5.5, 5.75)"
                )
            }
            Some(v) => {
                let s = tz_offset_sanitize(v);
                cx.host.prefs_mut().tz_offset = s;
                cx.save_prefs();
                cx.r.set_str(cx.base, "OK - tz.offset=");
                tz_offset_format_hours(tz_offset_minutes(s), &mut cx.r);
            }
        }
    } else if config.starts_with(b"gps diag") {
        // Not persisted, so `default` means the boot state: off.
        let v = cli_on_off(&config[8..], 0);
        if v == 0 || v == 1 {
            cx.host.gps_set_diag(v == 1);
            if v == 1 {
                say!(
                    cx,
                    "OK - gps diag on; run 'gps off' then 'gps on', then 'get gps diag'"
                );
            } else {
                say!(cx, "OK - gps diag off");
            }
        } else {
            say!(cx, "usage: set gps diag <0|1|on|off>");
        }
    } else if config.starts_with(b"gps standby") {
        let arg = skip_space(&config[11..]);
        let (parsed, used) = strtoul_u32(arg);
        let is_def = arg == b"default";
        if !is_def
            && (arg.is_empty() || used == 0 || used != arg.len() || parsed > GPS_INTERVAL_MAX_SEC)
        {
            say!(
                cx,
                "usage: set gps standby <seconds> | default  (0 = always power off)"
            );
        } else {
            let val = if is_def {
                GPS_STANDBY_MAX_DEFAULT_SEC
            } else {
                parsed
            };
            cx.host.prefs_mut().gps_standby_max = val;
            cx.host.gps_set_standby_max_sec(val);
            cx.save_prefs();
            reply!(cx, "OK - gps standby={val} s");
        }
    } else if config.starts_with(b"gps duty") {
        let arg = skip_space(&config[8..]);
        let mut val = 0u32;
        let mut ok = true;
        if arg.is_empty() {
            ok = false;
        } else if arg == b"default" {
            val = cx.host.default_gps_interval_sec();
        } else {
            let (parsed, used) = strtoul_u32(arg);
            if used == 0 || used != arg.len() {
                ok = false;
            } else {
                val = parsed;
            }
        }
        if !ok {
            say!(
                cx,
                "usage: set gps duty <seconds> | default  (0 = always on)"
            );
        } else {
            let val = clamp_gps_interval(val);
            cx.host.prefs_mut().set_gps_period(val);
            cx.host.gps_set_poll_interval_sec(val);
            cx.save_prefs();
            if val == 0 {
                say!(cx, "OK - gps duty=0 (always on)");
            } else {
                reply!(cx, "OK - gps duty={val} s");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"meshtimesync ") {
        let d = defaults(cx);
        let on = cli_on_off(arg, i32::from(d.meshtimesync));
        if !cx.host.mesh_time_sync_available() {
            say!(cx, "not available");
        } else if on < 0 {
            say!(cx, "Error: must be on, off or default");
        } else {
            cx.host.prefs_mut().meshtimesync = on as u8;
            cx.save_prefs();
            reply!(
                cx,
                "OK - meshtimesync {}",
                if on != 0 { "on" } else { "off" }
            );
        }
    } else if let Some(arg) = config
        .strip_prefix(b"ota.ap ")
        .filter(|_| ota_ap_supported(&caps))
    {
        match OTA_AP_NAMES.iter().position(|n| n.as_bytes() == arg) {
            None => say!(cx, "Error: must be open or password"),
            Some(v) => {
                cx.host.prefs_mut().ota_ap = v as u8;
                cx.save_prefs();
                reply!(cx, "OK - ota.ap={}", OTA_AP_NAMES[v]);
            }
        }
    } else {
        cx.r.truncate(cx.base);
        cx.r.push_str("unknown config: ");
        let mut n = config.len().min(230);
        while core::str::from_utf8(&config[..n]).is_err() && n > 0 {
            n -= 1;
        }
        cx.r.push_bytes(&config[..n]);
    }
}

fn calibrate(cx: &mut Cx<'_>, cur_mv: u16, target_mv: u16) {
    let cur_mult = cx.host.adc_multiplier();
    let new_mult = cur_mult * f32::from(target_mv) / f32::from(cur_mv);
    cx.host.prefs_mut().adc_multiplier = new_mult;
    if cx.host.set_adc_multiplier(new_mult) {
        cx.save_prefs();
        cx.r.truncate(cx.base);
        cx.r.push_str("OK - multiplier ");
        let _ = write_fixed(&mut cx.r, f64::from(cur_mult), 3);
        cx.r.push_str(" -> ");
        let _ = write_fixed(&mut cx.r, f64::from(new_mult), 3);
        let _ = write!(cx.r, "  ({cur_mv} -> {target_mv} mV)");
    } else {
        cx.host.prefs_mut().adc_multiplier = 0.0;
        say!(cx, "Error: unsupported by this board");
    }
}

/// True if `arg` is `word`, with only spaces around it.
fn is_word(arg: &[u8], word: &[u8]) -> bool {
    let s = skip_space(arg);
    s.starts_with(word) && skip_space(&s[word.len()..]).is_empty()
}

/// `off` (0), `default` (`def`) or a number in `0..=max`.
fn off_or_num(arg: &[u8], def: i64, max: i64) -> Option<i64> {
    if is_word(arg, b"off") {
        return Some(0);
    }
    cli_num(arg, def).filter(|v| (0..=max).contains(v))
}

/// True on a repeater. Elsewhere replies `Error: not supported on <role>` (the `get role` name)
/// and returns false: the flood spam rules run only in the repeater's forward path.
fn repeater_only(cx: &mut Cx<'_>) -> bool {
    let role = cx.host.caps().role;
    if role != Role::Repeater {
        reply!(cx, "Error: not supported on {}", role.name());
    }
    role == Role::Repeater
}

/// `> off` for 0, else `> <n>`.
fn say_off_or(cx: &mut Cx<'_>, n: u32) {
    if n == 0 {
        say!(cx, "> off");
    } else {
        reply!(cx, "> {n}");
    }
}

fn set_flood_max(cx: &mut Cx<'_>, arg: &[u8], which: u8) {
    let d = defaults(cx);
    let def = match which {
        0 => d.flood_max_advert,
        1 => d.flood_max_unscoped,
        _ => d.flood_max,
    };
    match cli_num(arg, i64::from(def)) {
        Some(m) if (0..=64).contains(&m) => {
            let p = cx.host.prefs_mut();
            match which {
                0 => p.flood_max_advert = m as u8,
                1 => p.flood_max_unscoped = m as u8,
                _ => p.flood_max = m as u8,
            }
            cx.save_prefs();
            say!(cx, "OK");
        }
        _ => say!(cx, "Error: range 0-64, or default"),
    }
}

fn set_repeat(cx: &mut Cx<'_>, arg: &[u8], ts: u32) {
    let on = arg.starts_with(b"on");
    let off = arg.starts_with(b"off");
    if cx.host.has_offgrid_mode() && (on || off) {
        // Local only: it moves the node to another frequency.
        if ts == 0 {
            if cx.host.set_offgrid_mode(on) == OffgridResult::NoBand {
                say!(cx, "Error: no off-grid frequency for this band");
            } else {
                let active = cx.host.is_offgrid_active();
                let freq = cx.host.prefs().freq;
                cx.r.truncate(cx.base);
                let _ = write!(
                    cx.r,
                    "OK - repeat is now {} (",
                    if active { "ON" } else { "OFF" }
                );
                let _ = write_fixed(&mut cx.r, f64::from(freq), 3);
                cx.r.push_str(" MHz)");
            }
        } else {
            say!(cx, "Error: local only");
        }
    } else if on {
        cx.host.prefs_mut().disable_fwd = 0;
        cx.save_prefs();
        say!(cx, "OK - repeat is now ON");
    } else if off {
        cx.host.prefs_mut().disable_fwd = 1;
        cx.save_prefs();
        say!(cx, "OK - repeat is now OFF");
    } else {
        say!(cx, "Error: must be on or off");
    }
}

fn set_buzzer(cx: &mut Cx<'_>, val: &[u8]) {
    // 0 silent, 1 sound + vibration, 2 vibration only, 3 sound only; 2 and 3 need a motor.
    let first = val.first().copied();
    let d = defaults(cx);
    let mode: Option<u8> = if val.starts_with(b"vibrate") || first == Some(b'2') {
        Some(2)
    } else if val.starts_with(b"sound") || first == Some(b'3') {
        Some(3)
    } else if val == b"on" || first == Some(b'1') {
        // `on` and `off` are MeshCore 1.19's, whole words; the numbers are this port's.
        Some(1)
    } else if val == b"off" || first == Some(b'0') {
        Some(0)
    } else if is_default(val) {
        Some(buzzer_mode_from_prefs(d.buzzer_quiet))
    } else {
        None
    };
    match mode {
        None => say!(cx, "Error: state must be on or off"),
        Some(m @ (2 | 3)) if !cx.host.buzzer_has_vibrate() => {
            let _ = m;
            say!(cx, "Error: no vibration motor on this board - use 0 or 1")
        }
        Some(m) => {
            cx.host.prefs_mut().buzzer_quiet = buzzer_prefs_from_mode(m);
            cx.host.set_buzzer_mode(m);
            cx.save_prefs();
            say!(cx, "OK");
        }
    }
}

fn set_extra_sf(cx: &mut Cx<'_>, arg: &[u8]) {
    // LR2021 side detectors: up to three extra SFs; `0` or `off` clears the set.
    let arg = &arg[..arg.len().min(31)];
    let (parts, mut num) = parse_text_parts::<{ EXTRA_SF_MAX + 1 }>(arg, b' ');
    if num == 1 && (parts[0] == b"0" || parts[0] == b"off") {
        num = 0;
    }
    if num > EXTRA_SF_MAX {
        reply!(cx, "Error: at most {EXTRA_SF_MAX} extra SFs");
        return;
    }
    let mut sfs = [0u8; EXTRA_SF_MAX];
    for (s, p) in sfs.iter_mut().zip(parts.iter()).take(num) {
        *s = atoi(p) as u8;
    }
    if cx.host.config_side_detectors(&sfs[..num]) {
        cx.host.prefs_mut().extra_sf = sfs;
        cx.save_prefs();
        say!(
            cx,
            if num > 0 {
                "OK - extra SFs set"
            } else {
                "OK - extra SFs cleared"
            }
        );
    } else {
        say!(cx, "Error: unsupported or invalid extra SF config");
    }
}
