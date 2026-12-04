//! The `bridge.*` commands (upstream `CommonCLI.cpp`, `handleSetCmd` and `handleGetCmd` under
//! `WITH_BRIDGE`, `WITH_RS232_BRIDGE` and `WITH_ESPNOW_BRIDGE`).
//!
//! Keys match by prefix, as upstream's `memcmp` does: `get bridge.delayed` answers as
//! `get bridge.delay`, and `set bridge.enabled onward` turns the bridge on. `bridge.baud` exists
//! only in RS232 builds, `bridge.channel` and `bridge.secret` only in ESP-NOW builds; elsewhere
//! the line falls through to the common CLI and gets its unknown-key reply.

use core::fmt::Write as _;

use heapless::String;
use meshcore::txt::is_blank;
use zeroize::Zeroize;

use super::{Bridge, BridgeHook, BridgeKind, BridgePort};
use crate::cli::util::{atoi, atoi_u32, c_str, skip_space, utf8_prefix};
use crate::effects::{Effects, SaveMask};
use crate::prefs::{NodePrefs, cstr_bytes};

/// Longest reply a bridge command writes (`> ` and a 15-byte secret is the longest).
const REPLY_MAX: usize = 48;

/// Upstream's `BRIDGE_MAX_BAUD`.
const MAX_BAUD: u32 = 115_200;

/// `MIN_LOCAL_ADVERT_INTERVAL` of `CommonCLI::savePrefs`.
const MIN_LOCAL_ADVERT_INTERVAL: u32 = 60;

/// Offers a console or remote CLI line to the role's bridge before the common CLI, with the
/// front end's handling of a request tag (`ab|cmd`, reflected at the start of the reply). `None`
/// if the bridge does not answer it, or a `region load` takes the line.
pub(crate) fn command<H: BridgeHook, const N: usize>(
    hook: &mut H,
    region_loading: bool,
    cmd: &[u8],
    prefs: &mut NodePrefs,
    reply: &mut String<N>,
) -> Option<Effects> {
    if H::KIND.is_none() || region_loading {
        return None;
    }
    let cmd = utf8_prefix(c_str(cmd)).as_bytes();
    if is_blank(cmd) {
        return None;
    }
    let cmd = skip_space(cmd);
    let (tag, line) = if cmd.len() > 4 && cmd[2] == b'|' {
        cmd.split_at(3)
    } else {
        (&[][..], cmd)
    };
    let mut text = String::<REPLY_MAX>::new();
    let fx = hook.cli(line, prefs, &mut text);
    if fx.is_some() {
        reply.clear();
        push_cut(reply, utf8_prefix(tag));
        push_cut(reply, &text);
    }
    // The reply can hold the bridge secret.
    text.into_bytes().as_mut_slice().zeroize();
    fx
}

/// [`Bridge::cli`].
pub(super) fn run<P: BridgePort, const N: usize>(
    b: &mut Bridge<P>,
    line: &[u8],
    prefs: &mut NodePrefs,
    reply: &mut String<N>,
) -> Option<Effects> {
    let kind = P::KIND?;
    let mut out = String::<REPLY_MAX>::new();
    let fx = if let Some(config) = line.strip_prefix(b"set ") {
        set(b, kind, config, prefs, &mut out)?
    } else {
        get(kind, line.strip_prefix(b"get ")?, prefs, &mut out)?;
        Effects::NONE
    };
    reply.clear();
    push_cut(reply, &out);
    out.into_bytes().as_mut_slice().zeroize();
    Some(fx)
}

fn set<P: BridgePort>(
    b: &mut Bridge<P>,
    kind: BridgeKind,
    config: &[u8],
    prefs: &mut NodePrefs,
    out: &mut String<REPLY_MAX>,
) -> Option<Effects> {
    let ok = if let Some(arg) = config.strip_prefix(b"bridge.enabled ") {
        let on = arg.starts_with(b"on");
        prefs.bridge_enabled = u8::from(on);
        b.set_state(on, prefs);
        true
    } else if let Some(arg) = config.strip_prefix(b"bridge.delay ") {
        // `int delay = _atoi(...)`: the digits, wrapping at 32 bits, read as signed.
        let delay = atoi_u32(arg) as i32;
        if (0..=10_000).contains(&delay) {
            prefs.bridge_delay = delay as u16;
            true
        } else {
            out.push_str("Error: delay must be between 0-10000 ms").ok();
            false
        }
    } else if let Some(arg) = config.strip_prefix(b"bridge.source ") {
        prefs.bridge_pkt_src = u8::from(arg.starts_with(b"rx"));
        true
    } else if let Some(arg) = config
        .strip_prefix(b"bridge.baud ")
        .filter(|_| kind == BridgeKind::Rs232)
    {
        // `uint32_t baud = atoi(...)`: a negative number wraps to a large one.
        let baud = atoi(arg) as u32;
        if (9600..=MAX_BAUD).contains(&baud) {
            prefs.bridge_baud = baud;
            b.restart(prefs);
            true
        } else {
            write!(out, "Error: baud rate must be between 9600-{MAX_BAUD}").ok();
            false
        }
    } else if let Some(arg) = config
        .strip_prefix(b"bridge.channel ")
        .filter(|_| kind == BridgeKind::EspNow)
    {
        let ch = atoi(arg);
        if ch > 0 && ch < 15 {
            prefs.bridge_channel = ch as u8;
            b.restart(prefs);
            true
        } else {
            out.push_str("Error: channel must be between 1-14").ok();
            false
        }
    } else {
        let arg = config
            .strip_prefix(b"bridge.secret ")
            .filter(|_| kind == BridgeKind::EspNow)?;
        // `StrHelper::strncpy` into 16 bytes: at most 15 characters and the terminator.
        let s = &mut prefs.bridge_secret;
        s.fill(0);
        let n = arg.len().min(s.len() - 1);
        s[..n].copy_from_slice(&arg[..n]);
        b.restart(prefs);
        true
    };
    if !ok {
        return Some(Effects::NONE);
    }
    // `CommonCLI::savePrefs`: a node configured by hand stops sending local adverts it never
    // asked for.
    if u32::from(prefs.advert_interval) * 2 < MIN_LOCAL_ADVERT_INTERVAL {
        prefs.advert_interval = 0;
    }
    out.push_str("OK").ok();
    Some(Effects {
        save: SaveMask::PREFS,
        ..Effects::NONE
    })
}

fn get(
    kind: BridgeKind,
    config: &[u8],
    prefs: &NodePrefs,
    out: &mut String<REPLY_MAX>,
) -> Option<()> {
    // Every reply fits `REPLY_MAX`: the longest is `> ` and a 15-byte secret.
    if config.starts_with(b"bridge.type") {
        write!(out, "> {}", kind.type_name()).ok();
    } else if config.starts_with(b"bridge.enabled") {
        let on = if prefs.bridge_enabled != 0 {
            "on"
        } else {
            "off"
        };
        write!(out, "> {on}").ok();
    } else if config.starts_with(b"bridge.delay") {
        write!(out, "> {}", prefs.bridge_delay).ok();
    } else if config.starts_with(b"bridge.source") {
        let src = if prefs.bridge_pkt_src != 0 {
            "logRx"
        } else {
            "logTx"
        };
        write!(out, "> {src}").ok();
    } else if kind == BridgeKind::Rs232 && config.starts_with(b"bridge.baud") {
        write!(out, "> {}", prefs.bridge_baud).ok();
    } else if kind == BridgeKind::EspNow && config.starts_with(b"bridge.channel") {
        write!(out, "> {}", prefs.bridge_channel).ok();
    } else if kind == BridgeKind::EspNow && config.starts_with(b"bridge.secret") {
        // Readable by a remote admin, as upstream.
        write!(out, "> {}", utf8_prefix(cstr_bytes(&prefs.bridge_secret))).ok();
    } else {
        return None;
    }
    Some(())
}

/// Appends as much of `part` as fits in `reply`, cut at a character boundary.
fn push_cut<const N: usize>(reply: &mut String<N>, part: &str) {
    let mut n = part.len().min(N - reply.len());
    while !part.is_char_boundary(n) {
        n -= 1;
    }
    // `n` fits the room left.
    let _ = reply.push_str(&part[..n]);
}
