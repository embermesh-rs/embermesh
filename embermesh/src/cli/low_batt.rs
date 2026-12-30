//! The low-battery commands of the server roles (ZephCore 1.19.2 `CommonCLI.cpp`): `get lowbatt`,
//! `set lowbatt on|off`, `set lowbatt.mv <eco> <sleep> <resume>`, `get eco` and `set eco on|off`.
//!
//! The settings act from the next step of the role on (`roles::server::low_batt`). A companion
//! answers these lines as any unknown setting, and so does a build without the feature `eco`. A build
//! for a board without a battery reading (no feature `low-battery`) takes none. All voltages are per cell, so the
//! limits mean the same on a board with two cells in series.

use super::host::Role;
use super::util::{cli_on_off, is_default, skip_space, strtol};
use super::{Cx, reply, say};
use crate::ext::low_batt::{ECO, LIMIT_MAX_MV, LIMIT_MIN_MV, LOW_BATTERY, Limits, per_cell};

/// The battery in mV per cell, 0 on a board without a reading.
fn cell_mv(cx: &mut Cx<'_>) -> u16 {
    if !LOW_BATTERY {
        return 0;
    }
    let cells = cx.host.caps().battery_cells();
    per_cell(cx.host.battery_mv(), cells)
}

/// `get lowbatt` and `get eco` (`config` is the text after `get `). False for any other line.
#[inline(never)]
pub(crate) fn get(cx: &mut Cx<'_>, config: &[u8]) -> bool {
    if !ECO || cx.host.caps().role == Role::Companion {
        return false;
    }
    match config {
        b"lowbatt" => {
            let now = cell_mv(cx);
            let p = cx.host.prefs();
            let on = if p.lowbatt_on != 0 { "on" } else { "off" };
            let Limits { eco, sleep, resume } = p.lowbatt_limits();
            let tail = if cx.host.low_battery_auto_eco() {
                ", eco"
            } else {
                ""
            };
            reply!(
                cx,
                "> {on}, eco {eco} sleep {sleep} resume {resume} mV, now {now} mV{tail}"
            );
        }
        b"eco" => {
            let text = if cx.host.prefs().eco_on != 0 {
                "> on"
            } else if cx.host.low_battery_auto_eco() {
                "> on (low battery)"
            } else {
                "> off"
            };
            say!(cx, text);
        }
        _ => return false,
    }
    true
}

/// The limits in `arg`: `default`, or three numbers and nothing after them. A number that is
/// missing parses as 0, which the range refuses, as in C.
#[inline(never)]
fn parse_limits(arg: &[u8]) -> Option<Limits> {
    if is_default(arg) {
        return Some(Limits::DEFAULT);
    }
    let mut rest = arg;
    let mut v = [0u16; 3];
    for v in &mut v {
        let (n, used) = strtol(rest);
        *v = u16::try_from(n).ok()?;
        rest = &rest[used..];
    }
    let [eco, sleep, resume] = v;
    let l = Limits { eco, sleep, resume };
    (skip_space(rest).is_empty() && l.valid()).then_some(l)
}

/// `set lowbatt ...`, `set lowbatt.mv ...` and `set eco ...` (`config` is the text after `set `).
/// False for any other line.
#[inline(never)]
pub(crate) fn set(cx: &mut Cx<'_>, config: &[u8]) -> bool {
    if !ECO || cx.host.caps().role == Role::Companion {
        return false;
    }
    if let Some(arg) = config.strip_prefix(b"lowbatt ") {
        match cli_on_off(arg, 0) {
            on if on < 0 => say!(cx, "Error: must be on or off"),
            on if on != 0 && cell_mv(cx) == 0 => {
                say!(cx, "Error: this board has no battery reading");
            }
            on => {
                cx.host.prefs_mut().lowbatt_on = u8::from(on != 0);
                cx.save_prefs();
                let state = if on != 0 { "ON" } else { "OFF" };
                reply!(cx, "OK - lowbatt is now {state}");
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"lowbatt.mv ") {
        match parse_limits(arg) {
            None => reply!(
                cx,
                "Error: <eco> <sleep> <resume> mV, {LIMIT_MIN_MV}-{LIMIT_MAX_MV}, sleep < eco < resume"
            ),
            Some(l) => {
                cx.host.prefs_mut().set_lowbatt_limits(l);
                cx.save_prefs();
                reply!(
                    cx,
                    "OK - eco {} sleep {} resume {} mV",
                    l.eco,
                    l.sleep,
                    l.resume
                );
            }
        }
    } else if let Some(arg) = config.strip_prefix(b"eco ") {
        let on = cli_on_off(arg, 0);
        if on < 0 {
            say!(cx, "Error: must be on or off");
            return true;
        }
        cx.host.prefs_mut().eco_on = u8::from(on != 0);
        cx.save_prefs();
        let text = if on != 0 {
            "OK - eco is now ON"
        } else if cx.host.low_battery_auto_eco() {
            "OK - eco stays on: low battery"
        } else {
            "OK - eco is now OFF"
        };
        say!(cx, text);
    } else {
        return false;
    }
    true
}
