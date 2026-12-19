//! The PA fan commands of a board with one (the LilyGo T-Beam 1W), as upstream MeshCore's
//! T-Beam 1W variant names them (`TBeam1WBoard::handleCommand`): `get fan`, `set fan on|off|auto`,
//! `set fan.lo <C>` and `set fan.hi <C>`, with its replies.
//!
//! Built only with feature `pa-fan` (and in the unit tests). Only a board that reports a fan
//! ([`CliHost::fan_status`](super::CliHost::fan_status)) answers them; on every other board
//! these lines fall through to the replies for an unknown setting, as
//! on a MeshCore board without the variant. The settings live in the prefs (`zc.fan`,
//! `zc.fan_lo`, `zc.fan_hi`) and the platform applies them after the step; MeshCore keeps them in
//! its own settings store.

use super::util::strtol;
use super::{Cx, reply, say};
use crate::board::FanStatus;
use crate::prefs::{FAN_HI_MAX_C, FAN_LO_MAX_C, FAN_MODE_AUTO, FAN_MODE_OFF, FAN_MODE_ON};

/// The name of a fan mode as the replies show it.
fn mode_name(mode: u8) -> &'static str {
    match mode {
        FAN_MODE_ON => "on",
        FAN_MODE_OFF => "off",
        _ => "auto",
    }
}

/// MeshCore's `parseIntArg`: the whole of `arg` is one decimal integer in the `int` range.
fn parse_int(arg: &[u8]) -> Option<i64> {
    let (v, used) = strtol(arg);
    (used > 0 && used == arg.len() && i32::try_from(v).is_ok()).then_some(v)
}

/// `get fan`: `> <mode> <temp>C fan=<on|off> cd=<s>s`, with `n/a` for the temperature while
/// there is no plausible reading. False on a board without a fan.
pub(crate) fn get(cx: &mut Cx<'_>) -> bool {
    let Some(FanStatus {
        temp_dc,
        on,
        cooldown_s,
    }) = cx.host.fan_status()
    else {
        return false;
    };
    let mode = mode_name(cx.host.prefs().fan_mode);
    let fan = if on { "on" } else { "off" };
    match temp_dc {
        Some(t) => {
            let sign = if t < 0 { "-" } else { "" };
            let a = t.unsigned_abs();
            reply!(
                cx,
                "> {mode} {sign}{}.{}C fan={fan} cd={cooldown_s}s",
                a / 10,
                a % 10
            );
        }
        None => reply!(cx, "> {mode} n/a fan={fan} cd={cooldown_s}s"),
    }
    true
}

/// `set fan ...`, `set fan.lo ...` and `set fan.hi ...` (`config` is the text after `set `).
/// False on a board without a fan, or for a line that is none of them.
pub(crate) fn set(cx: &mut Cx<'_>, config: &[u8]) -> bool {
    let kind = config
        .strip_prefix(b"fan.lo ")
        .map(|arg| (true, arg))
        .or_else(|| config.strip_prefix(b"fan.hi ").map(|arg| (false, arg)));
    let mode_arg = config.strip_prefix(b"fan ");
    if (kind.is_none() && mode_arg.is_none()) || cx.host.fan_status().is_none() {
        return false;
    }
    if let Some((lo, arg)) = kind {
        let p = cx.host.prefs();
        let (cur_lo, cur_hi) = (i64::from(p.fan_lo), i64::from(p.fan_hi));
        let v = parse_int(arg);
        if lo {
            match v {
                Some(v) if (0..=i64::from(FAN_LO_MAX_C)).contains(&v) && v < cur_hi => {
                    cx.host.prefs_mut().fan_lo = v as u8;
                    cx.save_prefs();
                    reply!(cx, "OK - fan.lo {v}");
                }
                _ => say!(cx, "Error: fan.lo must be 0..100 and < fan.hi"),
            }
        } else {
            match v {
                Some(v) if v > cur_lo && v <= i64::from(FAN_HI_MAX_C) => {
                    cx.host.prefs_mut().fan_hi = v as u8;
                    cx.save_prefs();
                    reply!(cx, "OK - fan.hi {v}");
                }
                _ => say!(cx, "Error: fan.hi must be > fan.lo and <= 120"),
            }
        }
        return true;
    }
    let mode = match mode_arg {
        Some(b"on") => FAN_MODE_ON,
        Some(b"off") => FAN_MODE_OFF,
        Some(b"auto") => FAN_MODE_AUTO,
        _ => {
            say!(cx, "Error: fan must be on, off, or auto");
            return true;
        }
    };
    cx.host.prefs_mut().fan_mode = mode;
    cx.save_prefs();
    reply!(cx, "OK - fan {}", mode_name(mode));
    true
}
