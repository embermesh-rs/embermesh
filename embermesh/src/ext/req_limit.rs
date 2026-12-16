//! The repeater's request rate limiter (EmberMesh; not in ZephCore or MeshCore).
//!
//! A client that polls a repeater through the mesh every few seconds, or retries a login in a
//! loop, puts every repeater on the way on the air again and again. The limiter gives each
//! request class a token bucket at this repeater: [`BURST`] requests at once, then one more
//! every [`REFILL_S`] seconds. A request over the limit is not forwarded.
//!
//! It looks only at flood `REQ` and `ANON_REQ` this node would forward; a request addressed to
//! this node, every other packet type and every direct-routed packet are out of its reach. The
//! class is read from raw bytes of the packet:
//!
//! - `REQ`: source byte, destination byte, payload length.
//! - `ANON_REQ` that has been forwarded: destination byte, the first hop of the path (up to
//!   three bytes of it, and the hash size), payload length.
//! - `ANON_REQ` heard directly from its sender: destination byte, a zero-hop mark, payload length.
//!
//! None of these bytes is authenticated, so this is no defence against an attacker: a nearby
//! sender can forge a key to use up someone else's tokens at this repeater, and a hostile client
//! can vary its first hop or its length to evade. It handles clients that misbehave by mistake.
//!
//! The clock is a 16-bit count of seconds of uptime with wrapping arithmetic. Nothing is saved:
//! a full table forgets itself in [`FULL_S`] seconds.
//!
//! Everything read from a packet is untrusted radio input and is read through a bounds check.

use core::fmt::Write as _;

use heapless::String;
use meshcore::consts::{PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_REQ, PUB_KEY_SIZE};
use meshcore::packet::Packet;

use super::dead_pair::{Cmd, skip_spaces, truncate};

/// Classes tracked.
pub const SLOTS: usize = 32;
/// Requests a class may send at once.
pub const BURST: u8 = 20;
/// Seconds to earn one more request.
pub const REFILL_S: u16 = 30;
/// Seconds an idle class takes to refill completely, after which it is forgotten.
pub const FULL_S: u16 = BURST as u16 * REFILL_S;

/// The slot is in use.
const F_USED: u8 = 1;
/// The class is an `ANON_REQ` class.
const F_ANON: u8 = 2;
/// The `ANON_REQ` came directly from its sender (no hops).
const F_ZERO_HOP: u8 = 4;
/// Where the hash size of the first hop, less one, sits in the flags (two bits).
const HS_SHIFT: u8 = 3;

/// One tracked class. 10 bytes (nine of data, one of padding for the 16-bit clock).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slot {
    /// `F_*` bits, and the first hop's hash size less one at [`HS_SHIFT`].
    flags: u8,
    /// The target's hash byte.
    dst: u8,
    /// `REQ`: the source byte, then zeros. `ANON_REQ`: the first hop's bytes (up to three).
    key: [u8; 3],
    /// The payload length.
    len: u8,
    /// Seconds clock of the last token accounting.
    t: u16,
    /// Requests left.
    tokens: u8,
}

const _: () = assert!(core::mem::size_of::<Slot>() == 10);

/// The request rate limiter: its table and counters.
#[derive(Clone, Debug)]
pub struct ReqLimit {
    slots: [Slot; SLOTS],
    /// Slot of the last request that took a token plus one, 0 for none.
    last: u8,
    /// Requests refused, `REQ` then `ANON_REQ`.
    refused: [u32; 2],
}

impl Default for ReqLimit {
    fn default() -> Self {
        Self::new()
    }
}

/// Seconds from `t` to `now` on the 16-bit clock.
const fn age(now: u16, t: u16) -> u16 {
    now.wrapping_sub(t)
}

/// The tokens a slot has at `now`, refill counted.
fn tokens_at(s: &Slot, now: u16) -> u8 {
    let n = age(now, s.t) / REFILL_S;
    // At most BURST, so it fits a byte.
    (u16::from(s.tokens) + n).min(u16::from(BURST)) as u8
}

/// The class of a packet: flags (without `F_USED`), destination, key bytes, length.
fn class_of(pkt: &Packet) -> Option<(u8, u8, [u8; 3], u8)> {
    let pl = pkt.payload.get(..usize::from(pkt.payload_len))?;
    let len = pkt.payload_len;
    match (pkt.payload_type(), pl) {
        (PAYLOAD_TYPE_REQ, &[dst, src, ..]) => Some((0, dst, [src, 0, 0], len)),
        (PAYLOAD_TYPE_ANON_REQ, &[dst, ..]) if pl.len() > PUB_KEY_SIZE => {
            if pkt.path_byte_len() == 0 {
                return Some((F_ANON | F_ZERO_HOP, dst, [0; 3], len));
            }
            let hs = pkt.path_hash_size();
            let hop = pkt.path.get(..usize::from(hs.min(3)))?;
            let mut key = [0; 3];
            for (k, h) in key.iter_mut().zip(hop) {
                *k = *h;
            }
            // The hash size is 1 to 4 (`hs - 1` is two bits).
            let flags = F_ANON | (((hs - 1) & 3) << HS_SHIFT);
            Some((flags, dst, key, len))
        }
        _ => None,
    }
}

impl ReqLimit {
    /// An empty table, every byte zero so a role holding it can live in `.bss`.
    pub const fn new() -> Self {
        Self {
            slots: [Slot {
                flags: 0,
                dst: 0,
                key: [0; 3],
                len: 0,
                t: 0,
                tokens: 0,
            }; SLOTS],
            last: 0,
            refused: [0; 2],
        }
    }

    /// A flood `REQ` or `ANON_REQ` this node would forward: takes a token of its class and
    /// returns true if there is none and the packet is to be refused. Call once per distinct
    /// packet, after every rule that could refuse it for another reason.
    pub fn take(&mut self, pkt: &Packet, now: u16, self_hash: u8) -> bool {
        self.last = 0;
        if !pkt.is_route_flood() {
            return false;
        }
        let Some((kflags, dst, key, len)) = class_of(pkt) else {
            return false;
        };
        // For these two types that is what `dead_pair::is_addressed_to` tests.
        if dst == self_hash {
            return false;
        }
        let want = F_USED | kflags;
        // Forget classes idle for a full refill, then look for this one.
        self.expire(now);
        let found = self
            .slots
            .iter()
            .position(|s| s.flags == want && s.dst == dst && s.key == key && s.len == len);
        let i = found.unwrap_or_else(|| {
            let i = self.victim(now);
            if let Some(s) = self.slots.get_mut(i) {
                *s = Slot {
                    flags: want,
                    dst,
                    key,
                    len,
                    t: now,
                    tokens: BURST,
                };
            }
            i
        });
        let Some(s) = self.slots.get_mut(i) else {
            return false;
        };
        let n = age(now, s.t) / REFILL_S;
        if n > 0 {
            s.tokens = tokens_at(s, now);
            s.t = s.t.wrapping_add(n * REFILL_S);
            if s.tokens == BURST {
                s.t = now;
            }
        }
        if s.tokens == 0 {
            let c = &mut self.refused[usize::from(s.flags >> 1 & 1)];
            *c = c.wrapping_add(1);
            return true;
        }
        s.tokens -= 1;
        // `i < SLOTS`, which is 32: `i + 1` fits a byte.
        self.last = i as u8 + 1;
        false
    }

    /// The slot for a new class: a free one, else the one with the most tokens after its refill
    /// (so a throttled class goes last), the longest idle among equals.
    fn victim(&self, now: u16) -> usize {
        let mut best = (0, (0, 0));
        for (i, s) in self.slots.iter().enumerate() {
            if s.flags & F_USED == 0 {
                return i;
            }
            let rank = (tokens_at(s, now), age(now, s.t));
            if i == 0 || rank > best.1 {
                best = (i, rank);
            }
        }
        best.0
    }

    /// Gives back the token the last [`take`](Self::take) spent, because the packet was refused
    /// by a rule after this one.
    pub fn refund(&mut self) {
        if let Some(s) = usize::from(self.last)
            .checked_sub(1)
            .and_then(|i| self.slots.get_mut(i))
        {
            s.tokens = s.tokens.saturating_add(1).min(BURST);
        }
        self.last = 0;
    }

    /// Once an hour: forget classes idle for a full refill. A class idle for 18 hours would
    /// otherwise look young again when the 16-bit clock wraps.
    pub fn hourly(&mut self, now: u16) {
        self.expire(now);
        self.last = 0;
    }

    /// Frees the classes idle for [`FULL_S`] or more.
    fn expire(&mut self, now: u16) {
        for s in &mut self.slots {
            if s.flags & F_USED != 0 && age(now, s.t) >= FULL_S {
                *s = Slot::default();
            }
        }
    }

    /// Forgets every class (the limiter was switched off). The counters stay.
    pub fn clear(&mut self) {
        self.slots = [Slot::default(); SLOTS];
        self.last = 0;
    }

    /// Zeroes the counters.
    pub fn clear_counters(&mut self) {
        self.refused = [0; 2];
    }

    /// Classes tracked, and of those the ones with no request left at `now`.
    pub fn counts(&self, now: u16) -> (usize, usize) {
        let used = self.slots.iter().filter(|s| s.flags & F_USED != 0);
        (
            used.clone().count(),
            used.filter(|s| tokens_at(s, now) == 0).count(),
        )
    }

    /// Classes tracked.
    #[cfg(any(test, feature = "testkit"))]
    pub fn num_used(&self) -> usize {
        self.counts(0).0
    }

    /// Classes with no request left at `now`.
    #[cfg(any(test, feature = "testkit"))]
    pub fn num_limited(&self, now: u16) -> usize {
        self.counts(now).1
    }

    /// `REQ` refused since the counters were cleared.
    pub fn refused_req(&self) -> u32 {
        self.refused[0]
    }

    /// `ANON_REQ` refused since the counters were cleared.
    pub fn refused_anon(&self) -> u32 {
        self.refused[1]
    }

    /// Runs `filter rate ...`. [`Cmd::NotOurs`] if the line is not one (every other `filter`
    /// line belongs to the dead-pair filter); the reply goes to `out` (at most `cap - 1`
    /// characters). [`Cmd::On`] and [`Cmd::Off`] ask the caller to store the switch; off also
    /// empties the table here.
    pub fn command<const N: usize>(
        &mut self,
        line: &[u8],
        out: &mut String<N>,
        cap: usize,
        now: u16,
        enabled: bool,
    ) -> Cmd {
        let Some(rest) = skip_spaces(line).strip_prefix(b"filter") else {
            return Cmd::NotOurs;
        };
        if rest.first() != Some(&b' ') {
            return Cmd::NotOurs;
        }
        let Some(rest) = skip_spaces(rest).strip_prefix(b"rate") else {
            return Cmd::NotOurs;
        };
        if !rest.is_empty() && rest[0] != b' ' {
            return Cmd::NotOurs;
        }
        let mut arg = skip_spaces(rest);
        while let Some((b' ', head)) = arg.split_last() {
            arg = head;
        }
        out.clear();
        match arg {
            b"" | b"status" => {
                if enabled {
                    let (used, limited) = self.counts(now);
                    let _ = write!(
                        out,
                        "> on, keys {used}/{SLOTS}, limited {limited}, refused req:{} anon:{}",
                        self.refused[0], self.refused[1]
                    );
                } else {
                    let _ = out.push_str("> off");
                }
                truncate(out, cap);
                Cmd::Done
            }
            b"on" => {
                let _ = out.push_str("OK - rate limit on");
                Cmd::On
            }
            b"off" => {
                self.clear();
                let _ = out.push_str("OK - rate limit off");
                Cmd::Off
            }
            _ => {
                let _ = out.push_str("Err - filter rate [on|off|status]");
                Cmd::Done
            }
        }
    }

    /// Slot `i` (less than [`SLOTS`]).
    #[cfg(any(test, feature = "testkit"))]
    pub fn slot(&self, i: usize) -> &Slot {
        &self.slots[i]
    }

    /// The tokens of the class of the last [`take`](Self::take) that took one.
    #[cfg(any(test, feature = "testkit"))]
    pub fn last_tokens(&self) -> Option<u8> {
        usize::from(self.last)
            .checked_sub(1)
            .map(|i| self.slots[i].tokens)
    }
}

#[cfg(any(test, feature = "testkit"))]
impl Slot {
    /// The requests left, as stored.
    pub fn tokens(&self) -> u8 {
        self.tokens
    }

    /// The slot is in use.
    pub fn used(&self) -> bool {
        self.flags & F_USED != 0
    }
}

#[cfg(test)]
mod tests;
