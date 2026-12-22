//! The companion's side of the on-screen Settings pages ([`UiRole::ui_pref_get`],
//! [`UiRole::ui_pref_set`], [`UiRole::ui_pref_list`]; feature `ui-tap`).
//!
//! A setting with a CLI command is changed by running that command line through the role's own
//! CLI path (`run_cli`, as from the USB console: the screen is physical access), so the checks,
//! the saving and the restart rule are the CLI's and its reply is what the screen shows on a
//! refusal. Lines are only ever built from numbers, fixed words and text that passed the same
//! character rules the CLI applies (no control byte can end or split a line).
//!
//! The few settings with no CLI command (the app's contact and telemetry switches, the BLE PIN,
//! Bluetooth on/off and the display prefs) are checked here against the ranges the app command
//! and the prefs loader enforce, then written to the same prefs fields the app command writes and
//! saved the same way, so the phone app reads back what the screen set.
//!
//! Saves, a restart, a power-off and a factory reset all wait for the role's next step, as the
//! CLI's do. Nothing here logs: a PIN passes through.

use core::fmt::Write as _;

use meshcore::companion::{
    AUTO_ADD_CHAT, AUTO_ADD_OVERWRITE_OLDEST, AUTO_ADD_REPEATER, AUTO_ADD_ROOM_SERVER,
    AUTO_ADD_SENSOR,
};
use meshcore::radio::Radio;
use meshcore::txt::c_str;

use super::{CliSource, CompanionRole};
use crate::effects::{Effects, SaveMask};
use crate::prefs::{
    BATTERY_ALERT_BOARD_DEFAULT, BLE_NAME_PREFIX, DMG_ALL, DMG_ON, TELEM_MODE_ALLOW_ALL,
};
use crate::role::Sys;
use crate::ui_tap::{UI_PREF_TEXT_MAX, UiPref, UiPrefRead, UiPrefReply, UiPrefVal};

/// Longest CLI line a setting makes (`set ble.name ` and a 31-byte name fit with room).
const LINE_MAX: usize = 64;
/// Longest name the CLI keeps (a 32-byte field with its closing NUL).
const NAME_MAX: usize = 31;
/// The auto-add type bits (everything of the app's auto-add byte but "overwrite oldest").
const AUTO_ADD_TYPES: u8 =
    AUTO_ADD_CHAT | AUTO_ADD_REPEATER | AUTO_ADD_ROOM_SERVER | AUTO_ADD_SENSOR;
/// The time zone range of `set tz.offset`, in minutes.
const TZ_MIN_MINUTES: i32 = -12 * 60;
const TZ_MAX_MINUTES: i32 = 14 * 60;
/// The screen timeout range the prefs loader keeps, s.
const SCREEN_OFF_RANGE: core::ops::RangeInclusive<i32> = 5..=300;
/// The brightness range the prefs loader keeps, %.
const BRIGHTNESS_RANGE: core::ops::RangeInclusive<i32> = 10..=100;
/// The screen timeout and brightness a 0 in the prefs stands for (the build defaults).
const SCREEN_OFF_DEFAULT_S: i32 = 60;
const BRIGHTNESS_DEFAULT: i32 = 100;
/// `gps firstfix` with the pref at -1 (the build default), s.
const GPS_FIRST_FIX_DEFAULT_S: i32 = 300;

type Line = heapless::Vec<u8, LINE_MAX>;

/// A CLI line from formatted text (numbers and fixed words only).
fn fmt_line(args: core::fmt::Arguments<'_>) -> Option<Line> {
    let mut s: heapless::String<LINE_MAX> = heapless::String::new();
    s.write_fmt(args).ok()?;
    Line::from_slice(s.as_bytes()).ok()
}

/// `head` and the text `t`, when `t` can ride on a CLI line: not empty, at most [`NAME_MAX`]
/// bytes, no control byte (it would end or split the line) and none of the characters the
/// CLI's name rule refuses (`[ ] \ : , ? *`), checked here too so the refusal names the rule.
fn text_line(head: &[u8], t: &[u8]) -> Result<Line, UiPrefReply> {
    if t.is_empty() {
        return Err(UiPrefReply::refused("Must not be empty"));
    }
    if t.len() > NAME_MAX {
        return Err(UiPrefReply::refused("At most 31 bytes"));
    }
    if t.iter().any(|&b| b < 0x20 || b == 0x7F) {
        return Err(UiPrefReply::refused("No control characters"));
    }
    if core::str::from_utf8(t).is_err() {
        return Err(UiPrefReply::refused("Not valid text"));
    }
    if !meshcore::advert::AdvertDataParser::is_valid_name(t) {
        return Err(UiPrefReply::refused("Cannot contain [ ] \\ : , ? *"));
    }
    let mut l = Line::new();
    l.extend_from_slice(head)
        .and_then(|()| l.extend_from_slice(t))
        .map_err(|_| UiPrefReply::refused("Too long"))?;
    Ok(l)
}

/// A signed decimal number (`-33.8547`, `151`, `.5`) within `-limit..=limit`, for `set lat` /
/// `set lon` (whose `atof` would read any text as 0).
fn decimal_in(t: &[u8], limit: f64) -> bool {
    let Ok(s) = core::str::from_utf8(t) else {
        return false;
    };
    let body = s.strip_prefix('-').unwrap_or(s);
    let digits = body.bytes().filter(u8::is_ascii_digit).count();
    let dots = body.bytes().filter(|&b| b == b'.').count();
    if digits == 0 || dots > 1 || digits + dots != body.len() || s.len() > 12 {
        return false;
    }
    // The CLI's own `atof` (the line was checked to be a plain decimal): no second float parser
    // in the image.
    (-limit..=limit).contains(&crate::cli::util::atof(t))
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

/// MHz or kHz as a float to the next unit down, rounded (prefs hold the radio as floats).
fn milli(x: f32) -> u32 {
    // A float-to-int `as` saturates; negative and NaN become 0.
    (x * 1000.0 + 0.5) as u32
}

fn text_of(b: &[u8]) -> UiPrefVal {
    let b = c_str(b);
    let mut v = heapless::Vec::new();
    // Cut to the capacity: the fields read here are at most 32 bytes.
    let _ = v.extend_from_slice(&b[..b.len().min(UI_PREF_TEXT_MAX)]);
    UiPrefVal::Text(v)
}

/// The refusal for a value of the wrong kind or out of range.
fn bad_value() -> UiPrefReply {
    UiPrefReply::refused("Not a valid value")
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Runs `line` as the USB console would and keeps what it asks for (saves, a restart, a
    /// power-off, a factory reset) for the next step. Returns the reply and whether the CLI
    /// asked for a factory reset.
    fn ui_cli(&mut self, line: &[u8], sys: &mut Sys<'_>) -> (super::CliReply, bool) {
        let mut fx = Effects::NONE;
        // Sender timestamp 0: a local command, as typed on the USB console.
        let reply = self.run_cli(line, 0, CliSource::Console, sys, &mut fx);
        let h = self.h();
        h.ui_save |= fx.save;
        h.ui_reboot |= fx.reboot.is_some();
        h.ui_power_off |= fx.power_off;
        h.ui_factory_reset |= fx.factory_reset;
        (reply, fx.factory_reset)
    }

    /// Runs `line` and turns its reply into the screen's: `ok` on a reply starting with `OK`
    /// (or `ok_prefix`), else a refusal with the reply's words.
    fn ui_cli_reply(
        &mut self,
        line: &[u8],
        ok_prefix: &[u8],
        ok: UiPrefReply,
        sys: &mut Sys<'_>,
    ) -> UiPrefReply {
        let (r, _) = self.ui_cli(line, sys);
        let b = r.as_bytes();
        if b.starts_with(b"OK") || (!ok_prefix.is_empty() && b.starts_with(ok_prefix)) {
            ok
        } else {
            let text = match core::str::from_utf8(b) {
                Ok(s) => s,
                Err(e) => core::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or_default(),
            };
            UiPrefReply::refused(if text.is_empty() { "Refused" } else { text })
        }
    }

    /// Marks the prefs for saving at the next step (the app commands' `fx.save |= PREFS`).
    fn ui_save_prefs(&mut self) {
        self.h().ui_save |= SaveMask::PREFS;
    }

    pub(super) fn pref_get(&mut self, pref: UiPref, sys: &mut Sys<'_>) -> Option<UiPrefRead> {
        let gps = sys.board.gps().is_some_and(|g| g.available());
        let (modem, _) = sys.radio.active();
        let rx_boost_ok = sys.radio.rx_boosted_gain_supported();
        let p = self.prefs();
        let mut applied = None;
        let mut supported = true;
        let b = UiPrefVal::Bool;
        let i = UiPrefVal::Int;
        let value = match pref {
            UiPref::Name => text_of(&p.node_name),
            UiPref::BatteryAlert => i(match p.v_battery_alert_mv {
                BATTERY_ALERT_BOARD_DEFAULT => -1,
                mv => i32::from(mv),
            }),
            UiPref::Radio => {
                let saved = UiPrefVal::Radio {
                    freq_khz: milli(p.freq),
                    bw_hz: milli(p.bw),
                    sf: p.sf,
                    cr: p.cr,
                };
                if let Some((m, _)) = modem {
                    let run = UiPrefVal::Radio {
                        freq_khz: milli(m.freq_mhz),
                        bw_hz: milli(m.bw_khz),
                        sf: m.sf,
                        cr: m.cr,
                    };
                    applied = (run != saved).then_some(run);
                }
                saved
            }
            UiPref::TxPower => {
                if let Some((_, dbm)) = modem
                    && dbm != p.tx_power_dbm
                {
                    applied = Some(i(i32::from(dbm)));
                }
                i(i32::from(p.tx_power_dbm))
            }
            // Whole numbers on the screen; `af` is a float the app may set to a fraction.
            UiPref::AirtimeFactor => i((p.airtime_factor + 0.5) as i32),
            UiPref::PathHashMode => i(i32::from(p.path_hash_mode)),
            UiPref::MultiAcks => b(p.multi_acks != 0),
            UiPref::RxGainBoost => {
                supported = rx_boost_ok;
                b(p.rx_boost != 0)
            }
            UiPref::FemRxGain => {
                // The companion's CLI host has no FEM switch: `set radio.fem.rxgain` answers
                // "unsupported" on every companion board.
                supported = false;
                b(p.fem_rxgain != 0)
            }
            UiPref::RxDutyCycle => b(p.rx_duty_cycle != 0),
            UiPref::CadAuto => b(p.cad_auto != 0),
            UiPref::CadOffset => i(i32::from(p.cad_offset)),
            UiPref::CadProbeInterval => i(i32::from(p.probe_interval)),
            UiPref::CadBusyCap => i(i32::from(p.cad_busycap)),
            UiPref::ClientRepeat => b(crate::cli::offgrid::offgrid_active(p)),
            UiPref::Bluetooth => b(p.ble_disabled == 0),
            UiPref::BleName => {
                if c_str(&p.ble_name).is_empty() {
                    // What `get ble.name` shows: the prefix and the node name.
                    let mut v: heapless::Vec<u8, UI_PREF_TEXT_MAX> = heapless::Vec::new();
                    for &c in BLE_NAME_PREFIX.as_bytes().iter().chain(c_str(&p.node_name)) {
                        if v.push(c).is_err() {
                            break;
                        }
                    }
                    UiPrefVal::Text(v)
                } else {
                    text_of(&p.ble_name)
                }
            }
            UiPref::BlePin => UiPrefVal::Pin(p.ble_pin),
            UiPref::ManualAdd => b(p.manual_add_contacts & 1 != 0),
            UiPref::AutoAddTypes => UiPrefVal::Bits(p.autoadd_config & AUTO_ADD_TYPES),
            UiPref::OverwriteOldest => b(p.autoadd_config & AUTO_ADD_OVERWRITE_OLDEST != 0),
            UiPref::AutoAddMaxHops => i(i32::from(p.autoadd_max_hops)),
            UiPref::FindAllow => {
                let keys = self.handler().find.allowed().iter().copied().collect();
                UiPrefVal::Keys(keys)
            }
            UiPref::ContactNotices => b(p.v_contact_enabled != 0),
            UiPref::FloodRetries => i(i32::from(p.flood_retry)),
            UiPref::FloodRetryWait => i(i32::from(p.flood_retry_wait)),
            UiPref::DefaultFloodScope => text_of(&p.default_scope_name),
            UiPref::DataMessages => i(match (p.dmg & DMG_ON != 0, p.dmg & DMG_ALL != 0) {
                (false, _) => 0,
                (true, false) => 1,
                (true, true) => 2,
            }),
            UiPref::MeshTimeSync => b(p.meshtimesync != 0),
            UiPref::TimeZoneName => i(i32::from(p.tz_zone)),
            UiPref::TimeZone => {
                let m = p.tz_offset * 60.0;
                i((if m < 0.0 { m - 0.5 } else { m + 0.5 }) as i32)
            }
            UiPref::AdvertLocation => i(i32::from(p.advert_loc_policy)),
            UiPref::FixedLat | UiPref::FixedLon => {
                let v = if pref == UiPref::FixedLat {
                    p.node_lat
                } else {
                    p.node_lon
                };
                let mut s: heapless::String<UI_PREF_TEXT_MAX> = heapless::String::new();
                // The CLI's fixed-point writer: no float formatting code of its own.
                let _ = crate::cli::util::write_fixed(&mut s, v, 6);
                let mut t = heapless::Vec::new();
                let _ = t.extend_from_slice(s.as_bytes());
                UiPrefVal::Text(t)
            }
            UiPref::TelemetryBase => i(i32::from(p.telemetry_mode_base)),
            UiPref::TelemetryLocation => i(i32::from(p.telemetry_mode_loc)),
            UiPref::TelemetryEnvironment => i(i32::from(p.telemetry_mode_env)),
            UiPref::Gps => {
                supported = gps;
                b(p.gps_enabled != 0)
            }
            UiPref::GpsInterval => {
                supported = gps;
                i(i32::try_from(p.gps_period_secs()).unwrap_or(i32::MAX))
            }
            UiPref::GpsFirstFix => {
                supported = gps;
                i(if p.gps_first_fix < 0 {
                    GPS_FIRST_FIX_DEFAULT_S
                } else {
                    p.gps_first_fix
                })
            }
            UiPref::GpsStandby => {
                supported = gps;
                i(i32::try_from(p.gps_standby_max).unwrap_or(i32::MAX))
            }
            UiPref::ScreenTimeout => i(match p.screen_off_secs {
                0 => SCREEN_OFF_DEFAULT_S,
                s => i32::from(s),
            }),
            UiPref::Brightness => i(match p.display_brightness {
                0 => BRIGHTNESS_DEFAULT,
                v => i32::from(v),
            }),
            UiPref::WakeOnMessage => b(p.wake_on_msg != 0),
            UiPref::ContactOverflow => b(p.contact_overflow != 0),
            UiPref::SetLocationFromGps => {
                supported = gps;
                UiPrefVal::Action
            }
            UiPref::Restart | UiPref::PowerOff | UiPref::FactoryReset => UiPrefVal::Action,
        };
        Some(UiPrefRead {
            value,
            applied,
            supported,
        })
    }

    pub(super) fn pref_set(
        &mut self,
        pref: UiPref,
        v: &UiPrefVal,
        sys: &mut Sys<'_>,
    ) -> UiPrefReply {
        use UiPrefReply::{PoweringOff, RestartNeeded, Restarting, Saved};
        let gps = sys.board.gps().is_some_and(|g| g.available());
        // A setting the board lacks is refused before its CLI line: some of those lines save
        // the value anyway (`set radio.rxgain`, `set gps duty` say "unsupported" or nothing
        // after storing it), which a screen that greys the row must not do.
        let unsupported = match pref {
            UiPref::FemRxGain => Some("Error: unsupported"),
            UiPref::RxGainBoost if !sys.radio.rx_boosted_gain_supported() => {
                Some("Error: unsupported")
            }
            UiPref::Gps | UiPref::GpsInterval | UiPref::GpsFirstFix | UiPref::GpsStandby
                if !gps =>
            {
                Some("Error, gps provider not found")
            }
            _ => None,
        };
        if let Some(m) = unsupported {
            return UiPrefReply::refused(m);
        }
        // A CLI line from numbers and words, and the reply it means on success.
        let cli = |args: core::fmt::Arguments<'_>| fmt_line(args).ok_or_else(bad_value);
        let line: Result<(Line, UiPrefReply), UiPrefReply> = match (pref, v) {
            (UiPref::Name, UiPrefVal::Text(t)) => text_line(b"set name ", t).map(|l| (l, Saved)),
            (UiPref::BatteryAlert, UiPrefVal::Int(-1)) => {
                cli(format_args!("set v.batteryalert default")).map(|l| (l, Saved))
            }
            (UiPref::BatteryAlert, &UiPrefVal::Int(mv)) if mv >= 0 => {
                cli(format_args!("set v.batteryalert {mv}")).map(|l| (l, Saved))
            }
            (
                UiPref::Radio,
                &UiPrefVal::Radio {
                    freq_khz,
                    bw_hz,
                    sf,
                    cr,
                },
            ) => cli(format_args!(
                "set radio {}.{:03},{}.{:03},{sf},{cr}",
                freq_khz / 1000,
                freq_khz % 1000,
                bw_hz / 1000,
                bw_hz % 1000
            ))
            .map(|l| (l, RestartNeeded)),
            (UiPref::TxPower, &UiPrefVal::Int(d)) => {
                cli(format_args!("set tx {d}")).map(|l| (l, RestartNeeded))
            }
            (UiPref::AirtimeFactor, &UiPrefVal::Int(x)) => {
                cli(format_args!("set af {x}")).map(|l| (l, Saved))
            }
            (UiPref::PathHashMode, &UiPrefVal::Int(x)) => {
                cli(format_args!("set path.hash.mode {x}")).map(|l| (l, Saved))
            }
            (UiPref::MultiAcks, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set multi.acks {}", u8::from(on))).map(|l| (l, Saved))
            }
            (UiPref::RxGainBoost, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set radio.rxgain {}", on_off(on))).map(|l| (l, Saved))
            }
            (UiPref::FemRxGain, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set radio.fem.rxgain {}", on_off(on))).map(|l| (l, Saved))
            }
            (UiPref::RxDutyCycle, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set rxduty {}", on_off(on))).map(|l| (l, RestartNeeded))
            }
            (UiPref::CadAuto, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set cad.auto {}", on_off(on))).map(|l| (l, Saved))
            }
            (UiPref::CadOffset, &UiPrefVal::Int(x)) => {
                cli(format_args!("set cad.offset {x}")).map(|l| (l, Saved))
            }
            (UiPref::CadProbeInterval, &UiPrefVal::Int(x)) => {
                cli(format_args!("set probe.interval {x}")).map(|l| (l, Saved))
            }
            (UiPref::CadBusyCap, &UiPrefVal::Int(x)) => {
                cli(format_args!("set cad.busycap {x}")).map(|l| (l, Saved))
            }
            (UiPref::ClientRepeat, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set repeat {}", on_off(on))).map(|l| (l, Saved))
            }
            (UiPref::BleName, UiPrefVal::Text(t)) => {
                // `set ble.name` answers "> BLE name is now ..." on success.
                return match text_line(b"set ble.name ", t) {
                    Ok(l) => self.ui_cli_reply(&l, b"> BLE name is now", RestartNeeded, sys),
                    Err(e) => e,
                };
            }
            (UiPref::ContactNotices, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set v.contact {}", on_off(on))).map(|l| (l, Saved))
            }
            (UiPref::FloodRetries, &UiPrefVal::Int(x)) => {
                cli(format_args!("set flood.retry {x}")).map(|l| (l, Saved))
            }
            (UiPref::FloodRetryWait, UiPrefVal::Int(0)) => {
                cli(format_args!("set flood.retry.wait auto")).map(|l| (l, Saved))
            }
            (UiPref::FloodRetryWait, &UiPrefVal::Int(x)) => {
                cli(format_args!("set flood.retry.wait {x}")).map(|l| (l, Saved))
            }
            (UiPref::DataMessages, &UiPrefVal::Int(x)) => {
                return self.set_dmg(x, sys);
            }
            (UiPref::MeshTimeSync, &UiPrefVal::Bool(on)) => {
                cli(format_args!("set meshtimesync {}", on_off(on))).map(|l| (l, Saved))
            }
            (UiPref::TimeZone, &UiPrefVal::Int(m)) => {
                if !(TZ_MIN_MINUTES..=TZ_MAX_MINUTES).contains(&m) {
                    Err(UiPrefReply::refused("Error, must be from -12 to +14"))
                } else if m % 15 != 0 {
                    // The clock rounds to the quarter hour: an offset off it would read back
                    // as another value.
                    Err(UiPrefReply::refused("Time zone must be in 15-minute steps"))
                } else {
                    // Hours with two decimals (5:45 is 5.75); the clock rounds to the quarter.
                    let a = m.unsigned_abs();
                    let sign = if m < 0 { "-" } else { "" };
                    let frac = (a % 60) * 100 / 60;
                    cli(format_args!("set tz.offset {sign}{}.{frac:02}", a / 60))
                        .map(|l| (l, Saved))
                }
            }
            (UiPref::AdvertLocation, &UiPrefVal::Int(x)) => {
                let word = match x {
                    0 => Some("none"),
                    1 => Some("share"),
                    2 => Some("prefs"),
                    _ => None,
                };
                match word {
                    Some(w) => cli(format_args!("set advert.loc {w}")).map(|l| (l, Saved)),
                    None => Err(UiPrefReply::refused("Error, invalid policy")),
                }
            }
            (UiPref::FixedLat | UiPref::FixedLon, UiPrefVal::Text(t)) => {
                let (head, limit): (&[u8], f64) = if pref == UiPref::FixedLat {
                    (b"set lat ", 90.0)
                } else {
                    (b"set lon ", 180.0)
                };
                if decimal_in(t, limit) {
                    let mut l = Line::new();
                    let _ = l.extend_from_slice(head);
                    match l.extend_from_slice(t) {
                        Ok(()) => Ok((l, Saved)),
                        Err(_) => Err(bad_value()),
                    }
                } else if pref == UiPref::FixedLat {
                    Err(UiPrefReply::refused("Latitude must be -90 to 90"))
                } else {
                    Err(UiPrefReply::refused("Longitude must be -180 to 180"))
                }
            }
            (UiPref::SetLocationFromGps, UiPrefVal::Action) => {
                let fix = sys
                    .board
                    .gps()
                    .and_then(|g| g.info(0).position_ndeg)
                    .is_some();
                if !gps {
                    Err(UiPrefReply::refused("Error, gps provider not found"))
                } else if !fix {
                    Err(UiPrefReply::refused("No GPS fix yet. Try outdoors."))
                } else {
                    cli(format_args!("gps setloc")).map(|l| (l, Saved))
                }
            }
            (UiPref::Gps, &UiPrefVal::Bool(on)) => {
                cli(format_args!("gps {}", on_off(on))).map(|l| (l, Saved))
            }
            (UiPref::GpsInterval, &UiPrefVal::Int(x)) if x >= 0 => {
                cli(format_args!("set gps duty {x}")).map(|l| (l, Saved))
            }
            (UiPref::GpsFirstFix, &UiPrefVal::Int(x)) if x >= 0 => {
                cli(format_args!("gps firstfix {x}")).map(|l| (l, Saved))
            }
            (UiPref::GpsStandby, &UiPrefVal::Int(x)) if x >= 0 => {
                cli(format_args!("set gps standby {x}")).map(|l| (l, Saved))
            }
            (UiPref::Restart, UiPrefVal::Action) => {
                cli(format_args!("reboot")).map(|l| (l, Restarting))
            }
            (UiPref::PowerOff, UiPrefVal::Action) => {
                cli(format_args!("poweroff")).map(|l| (l, PoweringOff))
            }
            (UiPref::FactoryReset, UiPrefVal::Action) => {
                // `erase` answers "File system erase: OK - rebooting"; the effect is the proof.
                let (r, reset) = self.ui_cli(b"erase", sys);
                return if reset {
                    Restarting
                } else {
                    UiPrefReply::refused(core::str::from_utf8(r.as_bytes()).unwrap_or("Refused"))
                };
            }
            // The settings without a CLI command.
            _ => return self.set_direct(pref, v),
        };
        match line {
            Ok((l, ok)) => self.ui_cli_reply(&l, b"", ok, sys),
            Err(e) => e,
        }
    }

    /// `dmg on|off` and `set dmg.all on|off` for 0 (off), 1 (on) or 2 (on, all keys).
    fn set_dmg(&mut self, x: i32, sys: &mut Sys<'_>) -> UiPrefReply {
        let (all, on) = match x {
            0 => (None, false),
            1 => (Some(false), true),
            2 => (Some(true), true),
            _ => return UiPrefReply::refused("Must be off, on or all"),
        };
        if let Some(a) = all {
            let l: &[u8] = if a {
                b"set dmg.all on"
            } else {
                b"set dmg.all off"
            };
            let r = self.ui_cli_reply(l, b"", UiPrefReply::Saved, sys);
            if r != UiPrefReply::Saved {
                return r;
            }
        }
        let l: &[u8] = if on { b"dmg on" } else { b"dmg off" };
        self.ui_cli_reply(l, b"", UiPrefReply::Saved, sys)
    }

    /// The settings with no CLI command: checked as the app command and the prefs loader check
    /// them, written to the same prefs fields, saved at the next step.
    fn set_direct(&mut self, pref: UiPref, v: &UiPrefVal) -> UiPrefReply {
        use UiPrefReply::{RestartNeeded, Saved};
        let in_range = |x: i32, r: core::ops::RangeInclusive<i32>| r.contains(&x);
        let telem = |x: i32| u8::try_from(x).ok().filter(|&m| m <= TELEM_MODE_ALLOW_ALL);
        let p = &mut self.h().prefs;
        let reply = match (pref, v) {
            (UiPref::Bluetooth, &UiPrefVal::Bool(on)) => {
                // The platform follows the pref at once (it starts or stops advertising and
                // drops a live link), so nothing waits for a restart.
                p.ble_disabled = u8::from(!on);
                Saved
            }
            (UiPref::BlePin, &UiPrefVal::Pin(pin)) => {
                // `CMD_SET_DEVICE_PIN`'s rule: 0 (the default PIN) or six digits.
                if pin != 0 && !(100_000..=999_999).contains(&pin) {
                    return UiPrefReply::refused("PIN must be 6 digits, not starting with 0, or 0");
                }
                p.ble_pin = pin;
                RestartNeeded
            }
            (UiPref::ManualAdd, &UiPrefVal::Bool(on)) => {
                p.manual_add_contacts = u8::from(on);
                Saved
            }
            (UiPref::AutoAddTypes, &UiPrefVal::Bits(bits)) => {
                if bits & !AUTO_ADD_TYPES != 0 {
                    return bad_value();
                }
                p.autoadd_config = (p.autoadd_config & !AUTO_ADD_TYPES) | bits;
                Saved
            }
            (UiPref::OverwriteOldest, &UiPrefVal::Bool(on)) => {
                if on {
                    p.autoadd_config |= AUTO_ADD_OVERWRITE_OLDEST;
                } else {
                    p.autoadd_config &= !AUTO_ADD_OVERWRITE_OLDEST;
                }
                Saved
            }
            (UiPref::AutoAddMaxHops, &UiPrefVal::Int(x)) if in_range(x, 0..=64) => {
                p.autoadd_max_hops = x as u8; // 0..=64
                Saved
            }
            (UiPref::TelemetryBase, &UiPrefVal::Int(x)) if telem(x).is_some() => {
                p.telemetry_mode_base = x as u8; // 0..=2
                Saved
            }
            (UiPref::TelemetryLocation, &UiPrefVal::Int(x)) if telem(x).is_some() => {
                p.telemetry_mode_loc = x as u8; // 0..=2
                Saved
            }
            (UiPref::TelemetryEnvironment, &UiPrefVal::Int(x)) if telem(x).is_some() => {
                p.telemetry_mode_env = x as u8; // 0..=2
                Saved
            }
            (UiPref::ScreenTimeout, &UiPrefVal::Int(x)) if SCREEN_OFF_RANGE.contains(&x) => {
                p.screen_off_secs = x as u16; // 5..=300
                Saved
            }
            (UiPref::Brightness, &UiPrefVal::Int(x)) if BRIGHTNESS_RANGE.contains(&x) => {
                p.display_brightness = x as u8; // 10..=100
                Saved
            }
            (UiPref::WakeOnMessage, &UiPrefVal::Bool(on)) => {
                p.wake_on_msg = u8::from(on);
                Saved
            }
            (UiPref::TimeZoneName, &UiPrefVal::Int(z)) => {
                // The screen's own list of zones: it offers only the ids it has, and an id it
                // does not know reads back as the manual offset.
                match u8::try_from(z) {
                    Ok(z) => {
                        p.tz_zone = z;
                        Saved
                    }
                    Err(_) => return UiPrefReply::refused("Not a time zone"),
                }
            }
            (UiPref::ContactOverflow, &UiPrefVal::Bool(on)) => {
                // The Storage page's own path: takes effect at once and saves at the next step.
                crate::ui_tap::UiRole::ui_set_overflow(self, on);
                return Saved;
            }
            (UiPref::DefaultFloodScope, _) => {
                return UiPrefReply::refused("Set in the phone app");
            }
            (
                UiPref::AutoAddMaxHops
                | UiPref::TelemetryBase
                | UiPref::TelemetryLocation
                | UiPref::TelemetryEnvironment
                | UiPref::ScreenTimeout
                | UiPref::Brightness,
                UiPrefVal::Int(_),
            ) => return UiPrefReply::refused(range_text(pref)),
            _ => return bad_value(),
        };
        self.ui_save_prefs();
        reply
    }

    /// Adds or removes a find-me allow list entry by key, without the CLI: `set find.allow`
    /// picks a contact by NAME before it tries hex, so a peer named like another contact's key
    /// prefix would be picked instead of that contact (or block its removal). Here the key
    /// decides: add needs exactly one live contact whose key starts with `key`; remove drops the
    /// entry with that prefix whether or not its contact still exists. The list file is saved at
    /// the next step, as after the CLI command.
    pub(super) fn pref_list(
        &mut self,
        pref: UiPref,
        key: &[u8; 8],
        add: bool,
        _sys: &mut Sys<'_>,
    ) -> UiPrefReply {
        use meshcore::advert::ADV_TYPE_NONE;

        if pref != UiPref::FindAllow {
            return UiPrefReply::Unsupported;
        }
        let r = if add {
            let t = self.zc.inner_mut().tables();
            let mut it = t
                .contacts()
                .iter()
                .filter(|c| !c.is_empty_slot() && c.adv_type != ADV_TYPE_NONE)
                .filter(|c| c.id.pub_key.starts_with(key))
                .map(|c| c.id.pub_key);
            match (it.next(), it.next()) {
                (Some(full), None) => match self.h().find.allow(&full) {
                    Ok(()) => UiPrefReply::Saved,
                    Err(_) => UiPrefReply::refused("Error: list full"),
                },
                (None, _) => UiPrefReply::refused("Error: no such contact"),
                (Some(_), Some(_)) => UiPrefReply::refused("Error: more than one contact"),
            }
        } else {
            match self.h().find.deny(key) {
                Ok(()) => UiPrefReply::Saved,
                Err(_) => UiPrefReply::refused("Error: not in list"),
            }
        };
        if self.h().find.take_dirty() {
            self.h().ui_save |= SaveMask::FIND;
        }
        r
    }
}

// The setting carries the whole list.
const _: () = assert!(crate::ui_tap::UI_PREF_LIST_MAX >= super::find::FIND_ALLOW_MAX);

/// The rule of an app-only number setting, for its refusal.
fn range_text(pref: UiPref) -> &'static str {
    match pref {
        UiPref::AutoAddMaxHops => "Must be 0 (any) to 64 hops",
        UiPref::ScreenTimeout => "Must be 5 to 300 s",
        UiPref::Brightness => "Must be 10 to 100 %",
        _ => "Must be deny, per contact or allow",
    }
}
