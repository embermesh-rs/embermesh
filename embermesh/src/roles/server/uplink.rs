//! The uplink glue shared by the repeater and the room server: the console commands, the
//! status facts and the network time a hook reports.
//!
//! Everything here starts with `if !A::PRESENT`, so a role built with
//! [`NoUplink`](crate::uplink::addon::NoUplink) compiles it out.

use heapless::String;
use meshcore::mesh::Mesh;
use meshcore::radio::Radio;
use meshcore::time::TimeSource;
use meshcore::txt::is_blank;
use zeroize::Zeroize;

use super::ClockAnchor;
use crate::cli::util::{c_str, skip_space};
use crate::effects::{Effects, ModemConfig, SaveMask};
use crate::ext::timesync::MeshTimeSync;
use crate::link::Console;
use crate::prefs::NodePrefs;
use crate::role::Sys;
use crate::uplink::addon::{CLI_REPLY_MAX, CliOutcome, StatusFacts, UplinkHook};
use crate::uplink::broker_cli::Sender;
use crate::uplink::{NET_STEP_TRUST_SECS, SntpSample, net_time_signable};

/// Offers a console or remote command to the uplink before the role's CLI sees it, as
/// ZephCore's `RepeaterMesh::handleCommand` offers it to `handleUplinkCommand`: after the
/// leading spaces and the request tag are taken off (the tag is reflected in the reply), and
/// not while a `region load` takes every line. The line goes over as the bytes received, as
/// ZephCore stores them (a WiFi name need not be UTF-8). `sender_ts` 0 is the local console;
/// a remote admin cannot change where a login token goes (see
/// [`broker_cli`](crate::uplink::broker_cli)). `help brokers` is answered only from the local
/// console, its lines written straight to `console`. While a CA paste runs (`set mqtt.ca
/// begin`), every local console line is the uplink's, the empty one that ends it included.
///
/// `None` when the line is not an uplink command; otherwise the reply is in `reply` (cut to
/// its capacity) and the effects ask for [`SaveMask::UPLINK`] when a setting changed.
pub(crate) fn command<A: UplinkHook, const N: usize>(
    hook: &mut A,
    region_load_active: bool,
    cmd: &[u8],
    sender_ts: u32,
    reply: &mut String<N>,
    console: &mut dyn Console,
) -> Option<Effects> {
    if !A::PRESENT {
        return None;
    }
    let from = if sender_ts == 0 {
        Sender::Local
    } else {
        Sender::Remote
    };
    let mut text = String::<CLI_REPLY_MAX>::new();
    if from == Sender::Local && hook.ca_pasting() {
        let save = match hook.ca_paste_line(c_str(cmd), &mut text) {
            CliOutcome::NotMine => return None,
            CliOutcome::Done { save } => save,
        };
        reply.clear();
        push_cut(reply, text.as_str());
        return Some(save_effects(save));
    }
    if region_load_active {
        return None;
    }
    let (tag, line) = split_tag(cmd)?;
    let save = if from == Sender::Local && line == b"help brokers" && hook.help_line(0).is_some() {
        let mut i = 0;
        while let Some(l) = hook.help_line(i) {
            console.write(l.as_bytes());
            console.write(b"\r\n");
            i += 1;
        }
        false
    } else {
        match hook.cli(line, from, &mut text) {
            CliOutcome::NotMine => return None,
            CliOutcome::Done { save } => save,
        }
    };
    reply.clear();
    for part in [tag, text.as_str()] {
        push_cut(reply, part);
    }
    // The reply can hold a network or user name: wiped as the role wipes its own.
    text.into_bytes().as_mut_slice().zeroize();
    Some(save_effects(save))
}

/// The request tag (`xy|`, empty if there is none) and the command of a line, without the leading
/// spaces and what follows a NUL. `None` for a blank line, or a tag that is not text.
pub(crate) fn split_tag(cmd: &[u8]) -> Option<(&str, &[u8])> {
    let cmd = c_str(cmd);
    if is_blank(cmd) {
        return None;
    }
    let cmd = skip_space(cmd);
    let (tag, line) = if cmd.len() > 4 && cmd[2] == b'|' {
        cmd.split_at(3)
    } else {
        (&[][..], cmd)
    };
    Some((core::str::from_utf8(tag).ok()?, line))
}

/// Whether a CA paste takes the local console's lines: the console editor then lets ESC or
/// Ctrl-C abort it and counts a CRLF pair as one line end only once (see
/// [`CliConsole::poll_input`](crate::cli_console::CliConsole::poll_input)).
pub(crate) fn pasting<A: UplinkHook>(hook: &A) -> bool {
    A::PRESENT && hook.ca_pasting()
}

/// Aborts a CA paste (ESC or Ctrl-C on the local console): the reply in `reply`, `None` when
/// no paste runs.
pub(crate) fn abort_paste<A: UplinkHook, const N: usize>(
    hook: &mut A,
    reply: &mut String<N>,
) -> Option<Effects> {
    if !A::PRESENT {
        return None;
    }
    let mut text = String::<CLI_REPLY_MAX>::new();
    let save = match hook.ca_paste_abort(&mut text) {
        CliOutcome::NotMine => return None,
        CliOutcome::Done { save } => save,
    };
    reply.clear();
    push_cut(reply, text.as_str());
    Some(save_effects(save))
}

/// Appends as much of `part` as fits in `reply`, cut at a character boundary.
pub(crate) fn push_cut<const N: usize>(reply: &mut String<N>, part: &str) {
    let mut n = part.len().min(N - reply.len());
    while !part.is_char_boundary(n) {
        n -= 1;
    }
    // `n` fits the room left.
    let _ = reply.push_str(&part[..n]);
}

/// The effects of an uplink command: [`SaveMask::UPLINK`] when a setting changed.
fn save_effects(save: bool) -> Effects {
    Effects {
        save: if save {
            SaveMask::UPLINK
        } else {
            SaveMask::NONE
        },
        ..Effects::NONE
    }
}

/// What a server role reports in the uplink status (`RepeaterMesh::publishUplinkStatus`).
#[allow(clippy::too_many_arguments)] // One call site per role; a struct would only rename them.
pub(crate) fn status_facts<R: Radio>(
    mesh: &mut Mesh<R>,
    sys: &mut Sys<'_>,
    prefs: &NodePrefs,
    model: &'static str,
    firmware_version: &'static str,
    repeat: bool,
    uptime_secs: u32,
    wall: u32,
) -> StatusFacts<'static> {
    let d = mesh.stats();
    let queue_len = mesh.dispatcher().pool().outbound_total();
    let radio = mesh.radio();
    StatusFacts {
        model,
        firmware_version,
        radio: ModemConfig {
            freq_mhz: prefs.freq,
            bw_khz: prefs.bw,
            sf: prefs.sf,
            cr: prefs.cr,
        },
        repeat,
        battery_mv: sys.board.battery_mv().unwrap_or(0),
        uptime_secs,
        debug_flags: u32::from(d.err_flags),
        queue_len: u32::try_from(queue_len).unwrap_or(u32::MAX),
        noise_floor: radio.noise_floor(),
        tx_air_secs: d.total_air_ms / 1000,
        rx_air_secs: d.rx_air_ms / 1000,
        recv_errors: radio.stats().recv_errors,
        packets_recv: radio.stats().recv,
        packets_sent: radio.stats().sent,
        epoch: wall,
    }
}

/// Applies a network time reading taken at `s.at_ms` (now `now_ms`): sets the wall clock and
/// holds off the mesh time sync as a manual set does (ZephCore `noteManualSync` on its SNTP
/// callback). The reading anchors what the uplink signs with (`sign`) only when
/// [`net_time_signable`] allows it: inside the token window, and within a day of the time
/// already trusted unless the mesh time sync's consensus agrees. The admin floor (`anchor`)
/// follows [`ClockAnchor::set_by_network`] instead. That has no token window, so a node with
/// firmware too old to sign still gets a floor. `hook` is told whether to ask the time server
/// again soon (this stands until the next answer, even if a command sets the time meanwhile).
/// Returns the step in seconds when the clock was set.
pub(crate) fn apply_network_time<A: UplinkHook>(
    s: SntpSample,
    now_ms: u32,
    sys: &mut Sys<'_>,
    hook: &mut A,
    anchor: &mut ClockAnchor,
    sign: &mut ClockAnchor,
    timesync: &mut MeshTimeSync,
) -> Option<i64> {
    let t = s
        .unix_secs
        .saturating_add(now_ms.wrapping_sub(s.at_ms) / 1000);
    let before = sys.env.rtc.now();
    let trusted = sign.projected(now_ms);
    // `Gps` is the wall clock's trusted external reference: an earlier time is slewed to.
    sys.env.rtc.set(t, TimeSource::Gps).ok()?;
    let agreed = timesync.corroborates(now_ms, t, NET_STEP_TRUST_SECS);
    hook.ask_time_again(anchor.set_by_network(t, now_ms, agreed));
    if net_time_signable(t, timesync.build_epoch(), trusted, || agreed) {
        // The time signed with never goes back, even when the clock slews back to `t`.
        sign.set_slewed(t, now_ms, t < before);
    }
    timesync.note_manual_sync(now_ms);
    Some(i64::from(t) - i64::from(before))
}

#[cfg(test)]
mod tests {
    use std::string::String as StdString;

    use super::*;
    use crate::testkit::BufConsole;
    use crate::uplink::addon::{NoUplink, Profile, UplinkAddon};
    use crate::uplink::broker_cli::BROKER_HELP;
    use crate::uplink::node_cli::NODE_HELP;
    use crate::uplink::test_port::Port;

    type Con = BufConsole<4096>;

    fn node() -> UplinkAddon<Port> {
        UplinkAddon::blank(Port::default(), Profile::Node)
    }

    /// Runs `cmd` with a reply of `N` bytes: the effects' save mask and the reply.
    fn run<A: UplinkHook, const N: usize>(
        hook: &mut A,
        cmd: &str,
        ts: u32,
        console: &mut BufConsole<4096>,
    ) -> Option<(SaveMask, StdString)> {
        let mut reply = String::<N>::new();
        command(hook, false, cmd.as_bytes(), ts, &mut reply, console)
            .map(|fx| (fx.save, reply.as_str().into()))
    }

    #[test]
    fn no_uplink_takes_nothing() {
        let mut c = Con::new();
        for line in ["get uplink.enable", "set uplink.enable on", "help brokers"] {
            assert_eq!(run::<_, 255>(&mut NoUplink, line, 0, &mut c), None);
        }
        assert!(c.output.is_empty());
    }

    #[test]
    fn uplink_commands_are_answered_with_the_tag_and_spaces_taken_off() {
        let mut a = node();
        let mut c = Con::new();
        let get = |a: &mut UplinkAddon<Port>, c: &mut BufConsole<4096>, line| {
            run::<_, 255>(a, line, 0, c)
        };
        assert_eq!(
            get(&mut a, &mut c, "get uplink.enable"),
            Some((SaveMask::NONE, "> off".into()))
        );
        assert_eq!(
            get(&mut a, &mut c, "   get uplink.enable"),
            Some((SaveMask::NONE, "> off".into()))
        );
        assert_eq!(
            get(&mut a, &mut c, "ab|get uplink.enable"),
            Some((SaveMask::NONE, "ab|> off".into()))
        );
        assert_eq!(
            get(&mut a, &mut c, "set uplink.enable on"),
            Some((SaveMask::UPLINK, "OK - reboot to apply".into()))
        );
        assert!(a.enabled());
        // The extra brokers' keys pass through.
        assert_eq!(
            get(&mut a, &mut c, "set mqtt1.host b.example"),
            Some((
                SaveMask::UPLINK,
                "mqtt1.host=b.example (reboot to apply)".into()
            ))
        );
    }

    #[test]
    fn other_lines_go_to_the_role() {
        let mut a = node();
        let mut c = Con::new();
        for line in ["ver", "", "   ", "get name", "set repeat off", "ab|ver x"] {
            assert_eq!(run::<_, 255>(&mut a, line, 0, &mut c), None, "{line:?}");
        }
    }

    #[test]
    fn a_region_load_takes_every_line() {
        let mut a = node();
        let mut c = Con::new();
        let mut reply = String::<255>::new();
        let got = command(&mut a, true, b"get uplink.enable", 0, &mut reply, &mut c);
        assert!(got.is_none());
    }

    #[test]
    fn a_remote_reply_is_cut_to_the_message() {
        let mut a = node();
        let mut c = Con::new();
        let line = std::format!("ab|get uplink.{}", "k".repeat(300));
        let (save, r) = run::<_, 160>(&mut a, &line, 5, &mut c).expect("taken");
        assert_eq!(save, SaveMask::NONE);
        assert_eq!(r.len(), 160);
        assert!(r.starts_with("ab|unknown config: uplink.kkk"));
    }

    #[test]
    fn help_brokers_is_local_and_lists_the_uplink_then_the_brokers() {
        let mut a = node();
        let mut c = Con::new();
        assert_eq!(
            run::<_, 255>(&mut a, "help brokers", 0, &mut c),
            Some((SaveMask::NONE, StdString::new()))
        );
        let out = c.output_str();
        assert!(out.starts_with("\r\n--- Uplink"), "{out}");
        assert!(out.contains(NODE_HELP[2]));
        assert!(out.contains(BROKER_HELP[2]));
        // From the mesh it is the role's command, as before.
        let mut c = Con::new();
        assert_eq!(run::<_, 160>(&mut a, "help brokers", 7, &mut c), None);
        assert!(c.output.is_empty());
    }

    #[test]
    fn help_lines_fit_the_console_line() {
        for l in NODE_HELP {
            assert!(l.len() < 190, "{l}");
        }
    }
}
