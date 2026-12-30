//! The companion side of damaged-packet recovery: the keys the engine ([`super::dmg`]) may use,
//! draining the radio's damaged-frame slot, delivery to the `Damaged` channel and the `dmg`
//! console commands.
//!
//! Damaged frames come only from [`RadioCtl::take_damaged`](crate::radio_ctl::RadioCtl), into a
//! buffer of their own, and go only to [`Dmg::ingest`]. They never reach the mesh, its
//! duplicate table (read here, never written), the contact table, the ACK table, the remote CLI
//! queue or the transmitter. What the engine recovers goes to the offline queue as a quiet
//! channel message in the `Damaged` channel, and nowhere else.

use core::fmt;

use heapless::Vec;
use zeroize::{Zeroize, Zeroizing};

use meshcore::chat::{ChatTables, OUT_PATH_UNKNOWN};
use meshcore::companion::ChannelMsg;
use meshcore::consts::{MAX_FRAME_SIZE, MAX_TRANS_UNIT};
use meshcore::identity::LocalIdentity;
use meshcore::packet::Packet;
use meshcore::radio::Radio;
use meshcore::txt::TXT_TYPE_PLAIN;

use super::dmg::{DMG_ALL_MAX_KEYS, Dmg, DmgDelivery, DmgKeys, DmgTarget};
use super::find::split_tag;
use super::handler::{DMG_INTACT_TEXT, cli_line};
use super::{CliReply, CompanionRole, PUBLIC_PSK};
use crate::cli::LOCAL_REPLY_MAX;
use crate::effects::{Effects, SaveMask};
use crate::prefs::{DMG_ALL, DMG_ON};
use crate::role::Sys;

/// Engine steps per role step: each is one MAC check or one repair chunk, so the executor runs
/// other tasks between chunks. The role's deadline brings it back at once when work is left.
const DMG_STEPS_PER_EVENT: usize = 2;
/// The only channel name results are delivered to, matched exactly.
const DAMAGED_NAME: &[u8] = b"Damaged";
/// The key of the `#damaged` hashtag channel: the first 16 bytes of `SHA-256("#damaged")`
/// (a unit test checks it against the hash).
const DAMAGED_HASHTAG_KEY: [u8; 16] = [
    0x57, 0x87, 0xE5, 0xB2, 0x86, 0x89, 0xB2, 0x38, 0x4A, 0x2E, 0xB9, 0x42, 0xDC, 0xC2, 0x1C, 0xF6,
];

/// The node's keys as the engine sees them: the chat tables and the identity.
pub(super) struct ChatKeys<'a> {
    tables: ChatTables<'a>,
    self_id: &'a LocalIdentity,
    /// The last candidate list matched a 1-byte hash, so a contact secret not yet cached may be
    /// computed (as the mesh would for an intact frame). Under `dmg.all` only cached secrets are
    /// listed or read: no X25519 runs.
    compute: bool,
    /// Peers on `v2only` (experimental `crypto-v2`): recovery repairs v1 frames, which they
    /// refuse, so their keys are never offered.
    #[cfg(feature = "crypto-v2")]
    skip: Vec<DmgTarget, { super::crypto_pol::CRYPTO_POL_MAX }>,
}

impl<'a> ChatKeys<'a> {
    pub(super) fn new(tables: ChatTables<'a>, self_id: &'a LocalIdentity) -> Self {
        Self {
            tables,
            self_id,
            compute: false,
            #[cfg(feature = "crypto-v2")]
            skip: Vec::new(),
        }
    }

    /// Whether `t` is a peer recovery must leave alone.
    fn skipped(&self, t: DmgTarget) -> bool {
        #[cfg(feature = "crypto-v2")]
        if self.skip.contains(&t) {
            return true;
        }
        let _ = t;
        false
    }
}

/// The `v2only` peers as recovery targets: chat contacts by key prefix, channels by slot.
#[cfg(feature = "crypto-v2")]
fn v2only_targets(
    entries: &[super::crypto_pol::Entry],
    tables: &mut ChatTables<'_>,
) -> Vec<DmgTarget, { super::crypto_pol::CRYPTO_POL_MAX }> {
    use super::crypto_pol::{PeerKind, Stored, channel_key};
    use meshcore::advert::ADV_TYPE_CHAT;
    let mut out = Vec::new();
    let v2only = |k: PeerKind| {
        entries
            .iter()
            .filter(move |e| e.kind == k && e.stored == Stored::V2Only)
    };
    for e in v2only(PeerKind::Contact) {
        // Only a chat contact has a policy (a server is always legacy).
        let chat = tables
            .contacts()
            .iter()
            .any(|c| c.id.pub_key.starts_with(&e.key) && c.adv_type == ADV_TYPE_CHAT);
        if chat {
            let _ = out.push(DmgTarget::Contact(e.key));
        }
    }
    if v2only(PeerKind::Channel).next().is_some() {
        for (i, d) in tables.channels().iter().enumerate() {
            if d.is_empty_slot() {
                continue;
            }
            let k = channel_key(&d.channel.secret);
            if v2only(PeerKind::Channel).any(|e| e.key == k)
                && let Ok(i) = u8::try_from(i)
            {
                let _ = out.push(DmgTarget::Channel(i));
            }
        }
    }
    out
}

/// Whether channel slot `d` may receive recovered text: named exactly `Damaged`, with a key
/// that is neither the public channel's nor the `#damaged` hashtag channel's (anyone holds
/// those, so anyone could read or plant text there).
fn is_damaged_channel(d: &meshcore::chat::ChannelDetails) -> bool {
    if d.is_empty_slot() || d.name_bytes() != DAMAGED_NAME {
        return false;
    }
    let s = &d.channel.secret;
    let short = s[16..].iter().all(|&b| b == 0);
    !(short && (s[..16] == PUBLIC_PSK || s[..16] == DAMAGED_HASHTAG_KEY))
}

impl DmgKeys for ChatKeys<'_> {
    fn is_self_hash(&self, hash: u8) -> bool {
        self.self_id.identity().pub_key[0] == hash
    }

    fn candidates(
        &mut self,
        dm: bool,
        hash: Option<u8>,
        out: &mut Vec<DmgTarget, DMG_ALL_MAX_KEYS>,
    ) {
        self.compute = hash.is_some();
        if dm {
            for c in self.tables.contacts() {
                if c.is_empty_slot() {
                    continue;
                }
                let take = match hash {
                    Some(h) => c.id.pub_key[0] == h,
                    None => c.cached_shared_secret().is_some(),
                };
                if !take {
                    continue;
                }
                let mut p = [0u8; 8];
                p.copy_from_slice(&c.id.pub_key[..8]);
                if self.skipped(DmgTarget::Contact(p)) {
                    continue;
                }
                if out.push(DmgTarget::Contact(p)).is_err() {
                    break;
                }
            }
        } else {
            for (i, d) in self.tables.channels().iter().enumerate() {
                if d.is_empty_slot() || hash.is_some_and(|h| d.channel.hash[0] != h) {
                    continue;
                }
                let Ok(i) = u8::try_from(i) else { break };
                if self.skipped(DmgTarget::Channel(i)) {
                    continue;
                }
                if out.push(DmgTarget::Channel(i)).is_err() {
                    break;
                }
            }
        }
    }

    fn secret(&mut self, t: DmgTarget, out: &mut [u8; 32]) -> bool {
        if self.skipped(t) {
            return false;
        }
        match t {
            DmgTarget::Contact(p) => {
                let Some(i) = self.tables.contact_index(&p, p.len()) else {
                    return false;
                };
                let Some(c) = self.tables.contacts_mut().get_mut(i) else {
                    return false;
                };
                let s = if self.compute {
                    c.shared_secret(self.self_id)
                } else {
                    c.cached_shared_secret()
                };
                // Copied straight from the cached secret: no other copy is made.
                match s {
                    Some(s) => {
                        out.copy_from_slice(s.as_bytes());
                        true
                    }
                    None => false,
                }
            }
            DmgTarget::Channel(i) => match self.tables.channel(usize::from(i)) {
                Some(d) if !d.is_empty_slot() => {
                    out.copy_from_slice(&d.channel.secret);
                    true
                }
                _ => false,
            },
        }
    }

    fn label(&self, t: DmgTarget, out: &mut dyn fmt::Write) -> bool {
        match t {
            DmgTarget::Contact(p) => {
                let Some(c) = self
                    .tables
                    .contact_index(&p, p.len())
                    .and_then(|i| self.tables.contacts().get(i))
                else {
                    return false;
                };
                let name = meshcore::txt::c_str(&c.name);
                out.write_char('@').is_ok() && write_lossy(out, name).is_ok()
            }
            DmgTarget::Channel(i) => match self.tables.channel(usize::from(i)) {
                Some(d) if !d.is_empty_slot() => {
                    let name = d.name_bytes();
                    // A hashtag channel already carries its `#`.
                    (name.first() == Some(&b'#') || out.write_char('#').is_ok())
                        && write_lossy(out, name).is_ok()
                }
                _ => false,
            },
        }
    }

    fn damaged_channel(&self) -> Option<u8> {
        let i = self.tables.channels().iter().position(is_damaged_channel)?;
        u8::try_from(i).ok()
    }
}

/// Writes the valid UTF-8 prefix of a stored name.
fn write_lossy(out: &mut dyn fmt::Write, b: &[u8]) -> fmt::Result {
    let s = match core::str::from_utf8(b) {
        Ok(s) => s,
        Err(e) => core::str::from_utf8(&b[..e.valid_up_to()]).unwrap_or(""),
    };
    out.write_str(s)
}

/// A message that arrived intact (it passed its MAC and was queued for the app), kept by the
/// mesh hooks until the role hands it to the engine after the poll. No `Debug`: it holds
/// message text.
#[derive(Clone, Copy)]
pub(crate) struct IntactNote {
    pub(crate) target: DmgTarget,
    pub(crate) ts: u32,
    pub(crate) len: u8,
    pub(crate) text: [u8; DMG_INTACT_TEXT],
}

/// The `dmg` console lines, after the tag is split off and the line is trimmed.
enum DmgCmd {
    On,
    Off,
    Reset,
    Get,
    GetFrom,
    GetLog,
    SetAll(Option<bool>),
    /// Bench `dmg.test` (the radio's `dmg-test` feature): `Some(None)` is a bad argument.
    TestSet(Option<u8>),
    TestGet,
}

fn parse_cmd(line: &str) -> Option<DmgCmd> {
    let line = line.trim_ascii().as_bytes();
    Some(match line {
        b"dmg on" => DmgCmd::On,
        b"dmg off" => DmgCmd::Off,
        b"dmg reset" => DmgCmd::Reset,
        // The longer keys first: `get dmg` is a prefix of both.
        b"get dmg.from" => DmgCmd::GetFrom,
        b"get dmg.log" => DmgCmd::GetLog,
        b"get dmg" => DmgCmd::Get,
        b"get dmg.test" => DmgCmd::TestGet,
        _ if line.starts_with(b"set dmg.test ") => {
            let arg = line[b"set dmg.test ".len()..].trim_ascii();
            DmgCmd::TestSet(
                core::str::from_utf8(arg)
                    .ok()
                    .and_then(|a| a.parse::<u8>().ok())
                    .filter(|p| *p <= 100),
            )
        }
        _ => {
            let arg = line.strip_prefix(b"set dmg.all ")?.trim_ascii();
            DmgCmd::SetAll(match arg {
                b"on" | b"1" => Some(true),
                b"off" | b"0" => Some(false),
                _ => None,
            })
        }
    })
}

impl<R: Radio, const C: usize, const CH: usize> CompanionRole<R, C, CH> {
    /// Applies the stored setting at boot. Capture is asked for only when on, so a node with
    /// the feature off runs the radio exactly as before.
    pub(super) fn dmg_boot(&mut self, sys: &mut Sys<'_>) {
        let p = self.zc.inner().handler().prefs.dmg;
        let on = p & DMG_ON != 0;
        self.dmg.set(on, p & DMG_ALL != 0);
        if on {
            sys.radio.set_damaged_capture(true);
        }
    }

    /// Runs `f` with the engine and the keys.
    pub(super) fn with_dmg<T>(&mut self, f: impl FnOnce(&mut Dmg, &mut ChatKeys<'_>) -> T) -> T {
        let self_id = self.mesh.self_id();
        #[cfg(feature = "crypto-v2")]
        let skip = {
            let entries: Vec<_, { super::crypto_pol::CRYPTO_POL_MAX }> = self
                .zc
                .inner()
                .handler()
                .crypto
                .entries()
                .iter()
                .copied()
                .collect();
            v2only_targets(&entries, &mut self.zc.inner_mut().tables())
        };
        let mut keys = ChatKeys::new(self.zc.inner_mut().tables(), self_id);
        #[cfg(feature = "crypto-v2")]
        {
            keys.skip = skip;
        }
        f(&mut self.dmg, &mut keys)
    }

    /// After the mesh poll, while recovery is on: hands the intact notes and the damaged frames
    /// to the engine, then does a bounded amount of its work and queues what it delivers.
    pub(super) fn dmg_poll(&mut self, sys: &mut Sys<'_>) {
        if !self.dmg.on() {
            return;
        }
        let now = sys.env.ms.millis();
        let rtc_now = sys.env.rtc.now();
        while let Some(mut n) = self.h().dmg_intact.pop_front() {
            let len = usize::from(n.len).min(DMG_INTACT_TEXT);
            self.dmg.note_intact(n.target, n.ts, &n.text[..len]);
            n.text.zeroize();
        }
        // The radio's slot holds one frame. A buffer of its own: damaged bytes never share the
        // mesh's receive buffers.
        let mut buf = Zeroizing::new([0u8; MAX_TRANS_UNIT]);
        if let Some(meta) = sys.radio.take_damaged(&mut buf) {
            let len = usize::from(meta.len).min(MAX_TRANS_UNIT);
            let mut pkt = Packet::new();
            let parsed = len > 0 && pkt.read_from(&buf[..len]).is_ok();
            // A frame whose packet hash the mesh already holds arrived with its payload intact
            // (only the header or path was damaged): it was handled, or is a replay. A
            // read-only lookup; the duplicate table is never written for a damaged frame.
            if len > 0 && !(parsed && self.mesh.tables().contains(&pkt)) {
                let p = parsed.then_some(&pkt);
                self.with_dmg(|d, k| d.ingest_packet(p, meta, now, rtc_now, k));
            }
            pkt.payload.zeroize();
        }
        for _ in 0..DMG_STEPS_PER_EVENT {
            if let Some(d) = self.with_dmg(|e, k| e.step(now, k)) {
                self.dmg_deliver(&d, now);
            }
        }
    }

    /// Queues a recovered message as a channel message in the `Damaged` channel, quietly (the
    /// UI does not announce it as new mail), and tells the app.
    fn dmg_deliver(&mut self, d: &DmgDelivery, now: u32) {
        let h = self.h();
        let msg = ChannelMsg {
            v3: h.app_target_ver >= 3,
            snr_x4: d.snr_q4,
            channel_idx: d.channel_idx,
            path_len: OUT_PATH_UNKNOWN,
            txt_type: TXT_TYPE_PLAIN,
            timestamp: d.timestamp,
            text: &d.text,
        };
        let mut frame = Zeroizing::new([0u8; MAX_FRAME_SIZE]);
        match msg.encode(&mut frame[..]) {
            Some(n) => {
                h.offline.push_quiet(&frame[..n], &mut h.sync_pending);
                h.push_msg_waiting(now);
            }
            // Not expected (the text always fits the frame), but if it happens the message was
            // not shown.
            None => self.dmg.note_not_shown(),
        }
    }

    /// When the engine next has work.
    pub(super) fn dmg_deadline(&self, now_ms: u32) -> Option<u32> {
        self.dmg.next_due_ms(now_ms)
    }

    /// Sets recovery on or off and `dmg.all`; saves the prefs on a change. Capture follows a
    /// change of the on flag only. Either change drops a frame left in the radio's slot and the
    /// intact notes, so recovery starts and ends empty: on drains before capture starts, off
    /// after it stops.
    fn dmg_apply(&mut self, on: bool, all: bool, sys: &mut Sys<'_>, fx: &mut Effects) {
        let was_on = self.dmg.on();
        let v = (u8::from(on) * DMG_ON) | (u8::from(all) * DMG_ALL);
        let h = self.h();
        if h.prefs.dmg != v {
            h.prefs.dmg = v;
            fx.save |= SaveMask::PREFS;
        }
        self.dmg.set(on, all);
        if on == was_on {
            return;
        }
        if !on {
            sys.radio.set_damaged_capture(false);
        }
        // The slot holds one frame.
        let mut buf = Zeroizing::new([0u8; MAX_TRANS_UNIT]);
        let _ = sys.radio.take_damaged(&mut buf);
        let h = self.h();
        while let Some(mut n) = h.dmg_intact.pop_front() {
            n.text.zeroize();
        }
        if on {
            sys.radio.set_damaged_capture(true);
        }
    }

    /// The `dmg` console commands (companion only, never from a remote contact). `None` when
    /// the line is not one of them.
    pub(super) fn dmg_cli(
        &mut self,
        line: &[u8],
        sys: &mut Sys<'_>,
        fx: &mut Effects,
    ) -> Option<CliReply> {
        // An `xx|` tag is echoed in front of the reply, as the CLI and the find-me lines do.
        let (tag, cmd) = split_tag(cli_line(line));
        let cmd = parse_cmd(cmd)?;
        // The bench `dmg.test` commands exist only on a radio built with its feature; on any
        // other image the line falls through to the normal CLI and is unknown there.
        let test = match cmd {
            DmgCmd::TestSet(p) => Some(sys.radio.dmg_test(p).map(|s| (s, p.is_none()))),
            DmgCmd::TestGet => Some(sys.radio.dmg_test(None).map(|s| (s, false))),
            _ => None,
        };
        if let Some(t) = test {
            let ((pct, injected), bad) = t?;
            let mut reply = CliReply::new();
            let _ = reply.0.push_str(tag);
            let _ = if bad {
                reply.0.push_str("ERROR: use 0-100").map_err(|_| fmt::Error)
            } else if matches!(cmd, DmgCmd::TestGet) {
                fmt::Write::write_fmt(&mut reply.0, format_args!("> {pct}% corrupted {injected}"))
            } else {
                reply.0.push_str("OK").map_err(|_| fmt::Error)
            };
            return Some(reply);
        }
        let mut reply = CliReply::new();
        let _ = reply.0.push_str(tag);
        let all = self.dmg.all();
        let on = self.dmg.on();
        let now = sys.env.ms.millis();
        let out = &mut reply.0;
        // The reply buffer holds more than any writer's cap, so these never fail; a failure
        // would only cut the reply.
        let _ = match cmd {
            DmgCmd::On => {
                self.dmg_apply(true, all, sys, fx);
                out.push_str("OK").map_err(|_| fmt::Error)
            }
            DmgCmd::Off => {
                self.dmg_apply(false, all, sys, fx);
                out.push_str("OK").map_err(|_| fmt::Error)
            }
            DmgCmd::SetAll(Some(a)) => {
                self.dmg_apply(on, a, sys, fx);
                out.push_str("OK").map_err(|_| fmt::Error)
            }
            DmgCmd::SetAll(None) => out
                .push_str("ERROR: use on|off|1|0")
                .map_err(|_| fmt::Error),
            DmgCmd::Reset => {
                self.dmg.reset();
                out.push_str("OK").map_err(|_| fmt::Error)
            }
            DmgCmd::Get => self.with_dmg(|d, k| d.write_status(out, k)),
            DmgCmd::GetFrom => self.with_dmg(|d, k| d.write_from(out, k, LOCAL_REPLY_MAX)),
            DmgCmd::GetLog => self.with_dmg(|d, k| d.write_log(out, k, now, LOCAL_REPLY_MAX)),
            DmgCmd::TestSet(_) | DmgCmd::TestGet => Ok(()),
        };
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[test]
    fn hashtag_key_is_the_hash_of_the_name() {
        assert_eq!(DAMAGED_HASHTAG_KEY[..], Sha256::digest(b"#damaged")[..16]);
    }
}
