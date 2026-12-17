//! The repeater's dead-pair filter (ZephCore 1.19.1 `helpers/FwdFilter.{h,cpp}`).
//!
//! Automated pollers and login loops whose target never answers flood the mesh with requests.
//! The filter tracks flood `REQ` by (source hash byte, destination hash byte) and flood
//! `ANON_REQ` by (first 4 bytes of the sender key, destination hash byte). A pair whose requests
//! go unanswered [`DEAD_AFTER`] times over at least [`SPAN_MIN`] minutes is dead: one request per
//! [`HOLD_MIN`] minutes is forwarded and the rest are refused, until a reply from the target to
//! the requester is heard. Nothing else is ever refused, and requests addressed to this node are
//! not tracked at all.
//!
//! The logic is pure: the caller supplies a 16-bit minute clock (minutes of uptime, which wraps
//! every 45 days; every comparison is a wrapping difference). The table is stored as ages, not
//! clock times, so time spent switched off does not count.
//!
//! Everything read from a packet is untrusted radio input and is read through a bounds check.

use core::fmt::Write as _;

use heapless::String;
use meshcore::consts::{
    PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE,
    PAYLOAD_TYPE_TXT_MSG, PUB_KEY_SIZE,
};
use meshcore::packet::Packet;

use crate::storage::WriteSource;

/// Pairs tracked.
pub const SLOTS: usize = 128;
/// Unanswered requests that, over [`SPAN_MIN`], make a pair dead.
pub const DEAD_AFTER: u8 = 8;
/// The unanswered requests must be spread over at least this many minutes.
pub const SPAN_MIN: u16 = 120;
/// A dead pair: one forward per this many minutes.
pub const HOLD_MIN: u16 = 60;
/// A pair unheard for this many minutes (7 days) is forgotten.
pub const TIMEOUT_MIN: u16 = 7 * 24 * 60;
/// A dead pair outranks live ones for this many minutes after it was last heard.
pub const KEEP_DEAD_MIN: u16 = 6 * 60;
/// Most forwarded requests counted since the last reply.
pub const STREAK_MAX: u8 = 31;

/// Size of the stored table's header.
pub const HDR_SIZE: usize = 4;
/// Size of one stored pair.
pub const REC_SIZE: usize = 15;
/// Size of the largest stored table.
pub const BLOB_MAX: usize = HDR_SIZE + SLOTS * REC_SIZE;
/// Capacity of a CLI reply of this filter, terminator included (`CLI_REMOTE_REPLY_SIZE`).
pub const REPLY_CAP: usize = 161;

const BLOB_MAGIC: u8 = b'F';
const BLOB_VERSION: u8 = 2;

/// The slot is in use.
pub const F_USED: u8 = 1;
/// The pair is an `ANON_REQ` pair.
pub const F_ANON: u8 = 2;
/// The pair is dead.
pub const F_DEAD: u8 = 4;
/// The unanswered requests have already spanned [`SPAN_MIN`] (latched before the clock wraps).
pub const F_SPAN: u8 = 8;

/// One tracked pair. 16 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slot {
    /// `REQ`: the source byte, then zeros. `ANON_REQ`: the sender key prefix.
    pub key: [u8; 4],
    /// The target's hash byte.
    pub dst: u8,
    /// `F_*` bits.
    pub flags: u8,
    /// Forwarded requests since the last reply, at most [`STREAK_MAX`].
    pub streak: u8,
    /// Requests, halved every hour.
    pub rate: u8,
    /// Requests refused.
    pub refused: u16,
    /// Minute clock: when the streak started.
    pub t_streak: u16,
    /// Minute clock: the last forward.
    pub t_fwd: u16,
    /// Minute clock: when the pair was last heard.
    pub t_use: u16,
}

const _: () = assert!(core::mem::size_of::<Slot>() == 16);

/// Changes reported to the optional hook (diagnostics): the slot is as it was before a reset or
/// removal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A pair died.
    Dead,
    /// A dead pair was answered.
    Alive,
    /// A pair was answered after `streak` unanswered requests.
    Answer,
    /// A request of a dead pair was forwarded as the hour's probe.
    Probe,
    /// A pair was evicted to make room.
    Evict,
    /// A pair timed out.
    Timeout,
}

impl Event {
    /// The short name used in logs.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Dead => "dead",
            Self::Alive => "alive",
            Self::Answer => "answer",
            Self::Probe => "probe",
            Self::Evict => "evict",
            Self::Timeout => "timeout",
        }
    }
}

/// What a `filter ...` command asks the caller to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// The line is not a filter command.
    NotOurs,
    /// Done; the reply is set.
    Done,
    /// Forgot everything: store the empty table.
    Cleared,
    /// Store the switch as on.
    On,
    /// Store the switch as off.
    Off,
}

/// The dead-pair table and its counters.
#[derive(Clone, Debug)]
pub struct DeadPairFilter {
    slots: [Slot; SLOTS],
    /// Slot of the last request plus one, 0 for none (kept zero-able for `.bss`).
    last: u8,
    /// The reply of the last `filter` command, kept here so the CLI can borrow it.
    reply: String<REPLY_CAP>,
    #[cfg(any(test, feature = "testkit"))]
    hook: Option<fn(Event, &Slot, u16)>,
    dirty: bool,
    urgent: bool,
    refused_req: u32,
    refused_anon: u32,
    probes: u32,
    timed_out: u32,
}

impl Default for DeadPairFilter {
    fn default() -> Self {
        Self::new()
    }
}

/// Minutes from `t` to `now` on the 16-bit clock.
const fn age(now: u16, t: u16) -> u16 {
    now.wrapping_sub(t)
}

/// True if the packet's first payload byte is `self_hash` on a type that starts with a
/// destination hash.
pub fn is_addressed_to(pkt: &Packet, self_hash: u8) -> bool {
    match pkt.payload_type() {
        PAYLOAD_TYPE_REQ
        | PAYLOAD_TYPE_RESPONSE
        | PAYLOAD_TYPE_TXT_MSG
        | PAYLOAD_TYPE_PATH
        | PAYLOAD_TYPE_ANON_REQ => payload(pkt).first() == Some(&self_hash),
        _ => false,
    }
}

/// The valid bytes of the payload.
fn payload(pkt: &Packet) -> &[u8] {
    let n = usize::from(pkt.payload_len).min(pkt.payload.len());
    &pkt.payload[..n]
}

impl DeadPairFilter {
    /// An empty table, every byte zero so a role holding it can live in `.bss`.
    pub const fn new() -> Self {
        Self {
            slots: [Slot {
                key: [0; 4],
                dst: 0,
                flags: 0,
                streak: 0,
                rate: 0,
                refused: 0,
                t_streak: 0,
                t_fwd: 0,
                t_use: 0,
            }; SLOTS],
            last: 0,
            reply: String::new(),
            #[cfg(any(test, feature = "testkit"))]
            hook: None,
            dirty: false,
            urgent: false,
            refused_req: 0,
            refused_anon: 0,
            probes: 0,
            timed_out: 0,
        }
    }

    /// Sets the diagnostic hook. Only tests and the conformance tools have one; no firmware
    /// image carries the hook, so the table costs it no space.
    #[cfg(any(test, feature = "testkit"))]
    pub fn set_event_hook(&mut self, hook: Option<fn(Event, &Slot, u16)>) {
        self.hook = hook;
    }

    /// The hook, or nothing in an image built without one.
    #[cfg(any(test, feature = "testkit"))]
    fn hook(&self) -> Option<fn(Event, &Slot, u16)> {
        self.hook
    }
    #[cfg(not(any(test, feature = "testkit")))]
    fn hook(&self) -> Option<fn(Event, &Slot, u16)> {
        None
    }

    fn emit(&self, ev: Event, s: &Slot, now: u16) {
        if let Some(h) = self.hook() {
            h(ev, s, now);
        }
    }

    fn find(&mut self, anon: bool, key: &[u8; 4], dst: u8) -> Option<usize> {
        let i = self.slots.iter().position(|s| {
            s.flags & F_USED != 0
                && (s.flags & F_ANON != 0) == anon
                && s.dst == dst
                && s.key == *key
        })?;
        // `i < SLOTS`, which is 128: `i + 1` fits a byte.
        self.last = i as u8 + 1;
        Some(i)
    }

    /// A free slot, else the least worth keeping: live pairs and dead pairs idle for
    /// [`KEEP_DEAD_MIN`] before recently heard dead ones, then the lowest streak plus rate, then
    /// the longest unheard.
    fn allocate(&mut self, now: u16) -> usize {
        let mut victim = 0;
        let mut v_keep = false;
        let mut v_score = 0u32;
        let mut v_age = 0u16;
        let mut have = false;
        for (i, s) in self.slots.iter().enumerate() {
            if s.flags & F_USED == 0 {
                victim = i;
                break;
            }
            let keep = s.flags & F_DEAD != 0 && age(now, s.t_use) < KEEP_DEAD_MIN;
            let score = u32::from(s.streak) + u32::from(s.rate);
            let a = age(now, s.t_use);
            if !have
                || (!keep && v_keep)
                || (keep == v_keep && (score < v_score || (score == v_score && a > v_age)))
            {
                victim = i;
                v_keep = keep;
                v_score = score;
                v_age = a;
                have = true;
            }
        }
        self.last = victim as u8 + 1;
        let old = self.slots[victim];
        if old.flags & F_USED != 0 {
            self.emit(Event::Evict, &old, now);
        }
        self.slots[victim] = Slot::default();
        victim
    }

    /// A flood `REQ` or `ANON_REQ` this node would forward: tracks its pair and returns true if
    /// it is refused (only when `enforce`). Requests addressed to this node are not tracked.
    /// Call once per distinct packet.
    pub fn on_request(&mut self, pkt: &Packet, now: u16, enforce: bool, self_hash: u8) -> bool {
        self.last = 0;
        if !pkt.is_route_flood() {
            return false;
        }
        let pl = payload(pkt);
        let (anon, key) = match pkt.payload_type() {
            PAYLOAD_TYPE_REQ if pl.len() >= 2 => (false, [pl[1], 0, 0, 0]),
            PAYLOAD_TYPE_ANON_REQ if pl.len() > PUB_KEY_SIZE => {
                (true, [pl[1], pl[2], pl[3], pl[4]])
            }
            _ => return false,
        };
        if is_addressed_to(pkt, self_hash) {
            return false;
        }
        let dst = pl[0];
        let i = match self.find(anon, &key, dst) {
            Some(i) => i,
            None => {
                let i = self.allocate(now);
                self.slots[i] = Slot {
                    key,
                    dst,
                    flags: F_USED | if anon { F_ANON } else { 0 },
                    ..Slot::default()
                };
                i
            }
        };
        self.dirty = true;
        let s = &mut self.slots[i];
        s.t_use = now;
        s.rate = s.rate.saturating_add(1);

        let span = s.flags & F_SPAN != 0 || (s.streak > 0 && age(now, s.t_streak) >= SPAN_MIN);
        if span {
            // Latched before the minute clock can wrap past it.
            s.flags |= F_SPAN;
        }
        if s.streak >= DEAD_AFTER && span {
            if s.flags & F_DEAD == 0 {
                s.flags |= F_DEAD;
                self.urgent = true;
                let copy = *s;
                self.emit(Event::Dead, &copy, now);
            }
            let s = &mut self.slots[i];
            if enforce && age(now, s.t_fwd) < HOLD_MIN {
                s.refused = s.refused.saturating_add(1);
                if anon {
                    self.refused_anon = self.refused_anon.wrapping_add(1);
                } else {
                    self.refused_req = self.refused_req.wrapping_add(1);
                }
                return true;
            }
            if enforce {
                self.probes = self.probes.wrapping_add(1);
                let copy = *s;
                self.emit(Event::Probe, &copy, now);
            }
        }
        let s = &mut self.slots[i];
        s.t_fwd = now;
        if s.streak == 0 {
            s.t_streak = now;
            s.flags &= !F_SPAN;
        }
        if s.streak < STREAK_MAX {
            s.streak += 1;
        }
        false
    }

    /// Any received `RESPONSE`, `PATH` or `TXT_MSG` (flood or direct, for anyone): a reply from
    /// the target to the requester revives their pairs.
    pub fn note_reply(&mut self, pkt: &Packet, now: u16) {
        let ty = pkt.payload_type();
        if !matches!(
            ty,
            PAYLOAD_TYPE_RESPONSE | PAYLOAD_TYPE_PATH | PAYLOAD_TYPE_TXT_MSG
        ) {
            return;
        }
        let &[requester, target, ..] = payload(pkt) else {
            return;
        };
        let hook = self.hook();
        for s in &mut self.slots {
            if s.flags & F_USED == 0 || s.key[0] != requester || s.dst != target {
                continue;
            }
            if s.flags & F_DEAD != 0 {
                self.urgent = true;
                if let Some(h) = hook {
                    h(Event::Alive, s, now);
                }
            } else if s.streak > 0
                && let Some(h) = hook
            {
                h(Event::Answer, s, now);
            }
            s.flags &= !(F_DEAD | F_SPAN);
            s.streak = 0;
            s.t_use = now;
            self.dirty = true;
        }
    }

    /// Once an hour: forget pairs unheard for [`TIMEOUT_MIN`], halve the rates, latch spans.
    pub fn hourly(&mut self, now: u16) {
        let hook = self.hook();
        for s in &mut self.slots {
            if s.flags & F_USED == 0 {
                continue;
            }
            if age(now, s.t_use) >= TIMEOUT_MIN {
                if s.flags & F_DEAD != 0 {
                    self.urgent = true;
                }
                if let Some(h) = hook {
                    h(Event::Timeout, s, now);
                }
                *s = Slot::default();
                self.timed_out = self.timed_out.wrapping_add(1);
                self.dirty = true;
                continue;
            }
            if s.rate != 0 {
                s.rate >>= 1;
                self.dirty = true;
            }
            // Latch the span before the minute clock can wrap past it.
            if s.streak > 0 && s.flags & F_SPAN == 0 && age(now, s.t_streak) >= SPAN_MIN {
                s.flags |= F_SPAN;
                self.dirty = true;
            }
        }
        self.last = 0;
    }

    /// Forgets every pair and zeroes the counters.
    pub fn clear(&mut self) {
        self.slots = [Slot::default(); SLOTS];
        self.last = 0;
        self.clear_counters();
        self.dirty = false;
        self.urgent = false;
    }

    /// Zeroes the counters.
    pub fn clear_counters(&mut self) {
        self.refused_req = 0;
        self.refused_anon = 0;
        self.probes = 0;
        self.timed_out = 0;
    }

    /// Unsaved changes.
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// Changes worth saving soon (a pair died or revived).
    pub fn urgent(&self) -> bool {
        self.urgent
    }

    /// The table has been written.
    pub fn mark_saved(&mut self) {
        self.dirty = false;
        self.urgent = false;
    }

    /// Pairs tracked.
    pub fn num_used(&self) -> usize {
        self.slots.iter().filter(|s| s.flags & F_USED != 0).count()
    }

    /// Dead pairs.
    pub fn num_dead(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.flags & (F_USED | F_DEAD) == (F_USED | F_DEAD))
            .count()
    }

    /// Slot `i` (less than [`SLOTS`]).
    pub fn slot(&self, i: usize) -> &Slot {
        &self.slots[i]
    }

    /// `REQ` refused since the counters were cleared.
    pub fn refused_req(&self) -> u32 {
        self.refused_req
    }

    /// `ANON_REQ` refused since the counters were cleared.
    pub fn refused_anon(&self) -> u32 {
        self.refused_anon
    }

    /// Requests of dead pairs forwarded as probes.
    pub fn probes(&self) -> u32 {
        self.probes
    }

    /// Pairs forgotten after [`TIMEOUT_MIN`].
    pub fn timed_out(&self) -> u32 {
        self.timed_out
    }

    /// The pair of the last [`on_request`](Self::on_request) call, `None` if it was not tracked.
    #[cfg(any(test, feature = "testkit"))]
    pub fn last_slot(&self) -> Option<&Slot> {
        usize::from(self.last)
            .checked_sub(1)
            .map(|i| &self.slots[i])
    }

    // ---- storage ----

    /// A source of the stored table (see the module notes: version 2, ages, little-endian), for
    /// `Storage::write_atomic`. Streams the table record by record.
    pub fn save_source(&self, now: u16) -> SaveSource<'_> {
        SaveSource {
            f: self,
            now,
            next: 0,
            stage: [0; REC_SIZE],
            stage_len: 0,
            stage_pos: 0,
            header_done: false,
        }
    }

    /// The stored table as one buffer (tests and tools).
    #[cfg(any(test, feature = "testkit"))]
    pub fn save_to_vec<const N: usize>(&self, now: u16) -> heapless::Vec<u8, N> {
        let mut out = heapless::Vec::new();
        let mut src = self.save_source(now);
        let mut buf = [0u8; 16];
        loop {
            let n = src.next_chunk(&mut buf);
            if n == 0 {
                break;
            }
            let _ = out.extend_from_slice(&buf[..n]);
        }
        out
    }

    /// Checks a stored table's header and returns the number of records that follow, or `None`
    /// if it is not a valid version 2 table of `total_len` bytes. Empties the table first, as a
    /// load does.
    pub fn load_begin(&mut self, hdr: &[u8; HDR_SIZE], total_len: usize) -> Option<usize> {
        self.clear();
        let n = usize::from(hdr[2]);
        if hdr[0] != BLOB_MAGIC
            || hdr[1] != BLOB_VERSION
            || n > SLOTS
            || hdr[3] != 0
            || total_len != HDR_SIZE + n * REC_SIZE
        {
            return None;
        }
        Some(n)
    }

    /// Adds one stored pair after [`load_begin`](Self::load_begin) returned a count of at least
    /// the records added so far. A pair unheard for [`TIMEOUT_MIN`] is dropped and the file is
    /// due a rewrite.
    pub fn load_record(&mut self, r: &[u8; REC_SIZE], now: u16) {
        let use_age = u16::from_le_bytes([r[13], r[14]]);
        if use_age >= TIMEOUT_MIN {
            self.dirty = true;
            return;
        }
        let Some(s) = self.slots.iter_mut().find(|s| s.flags & F_USED == 0) else {
            return;
        };
        *s = Slot {
            key: [r[0], r[1], r[2], r[3]],
            dst: r[4],
            flags: F_USED | ((r[5] & 0x07) << 1),
            streak: r[5] >> 3,
            rate: r[6],
            refused: u16::from_le_bytes([r[7], r[8]]),
            t_streak: now.wrapping_sub(u16::from_le_bytes([r[9], r[10]])),
            t_fwd: now.wrapping_sub(u16::from_le_bytes([r[11], r[12]])),
            t_use: now.wrapping_sub(use_age),
        };
    }

    /// Replaces the table with a stored one held in `bytes`. False if it is not a valid table;
    /// the table is then empty.
    pub fn load_from_slice(&mut self, bytes: &[u8], now: u16) -> bool {
        let Some((hdr, mut rest)) = bytes.split_first_chunk::<HDR_SIZE>() else {
            self.clear();
            return false;
        };
        let Some(n) = self.load_begin(hdr, bytes.len()) else {
            return false;
        };
        for _ in 0..n {
            let Some((rec, tail)) = rest.split_first_chunk::<REC_SIZE>() else {
                self.clear();
                return false;
            };
            self.load_record(rec, now);
            rest = tail;
        }
        true
    }

    // ---- text commands ----

    /// The reply buffer, emptied, for another command that answers through
    /// [`run_cli`](Self::run_cli)'s path.
    pub(crate) fn reply_buf(&mut self) -> &mut String<REPLY_CAP> {
        self.reply.clear();
        &mut self.reply
    }

    /// Runs `filter ...` for a CLI host: a changed switch is stored in `prefs` and the mask
    /// says what to save; the reply text is borrowed from the filter's own buffer. `None` if
    /// the line is not a filter command. `cap` is the room for the reply, `now` the filter's
    /// minute clock. `filter rate ...` is the request rate limiter's (`limit`) and shares the reply buffer.
    pub fn run_cli(
        &mut self,
        line: &[u8],
        cap: usize,
        now: u16,
        prefs: &mut crate::prefs::NodePrefs,
        limit: &mut super::req_limit::ReqLimit,
    ) -> Option<(crate::effects::SaveMask, &str)> {
        let mut out = core::mem::take(&mut self.reply);
        let arg = filter_arg(line)?;
        let mut res = limit.command_arg(arg, &mut out, prefs.req_limit != 0);
        let mut switch = &mut prefs.req_limit;
        if res == Cmd::NotOurs {
            res = self.command_arg(arg, &mut out, cap, now, prefs.fwd_filter != 0);
            switch = &mut prefs.fwd_filter;
        }
        self.reply = out;
        let mut save = crate::effects::SaveMask::NONE;
        match res {
            Cmd::NotOurs => return None,
            Cmd::On | Cmd::Off => {
                let on = u8::from(res == Cmd::On);
                if *switch != on {
                    *switch = on;
                    save |= crate::effects::SaveMask::PREFS;
                }
            }
            Cmd::Cleared => save |= crate::effects::SaveMask::FILTER,
            Cmd::Done => {}
        }
        Some((save, self.reply.as_str()))
    }

    /// Runs `filter ...`. [`Cmd::NotOurs`] if the line is not a filter command; the reply goes
    /// to `out` (at most `cap - 1` characters). [`Cmd::On`] and [`Cmd::Off`] ask the caller to
    /// store the switch, [`Cmd::Cleared`] to store the empty table.
    pub fn command<const N: usize>(
        &mut self,
        line: &[u8],
        out: &mut String<N>,
        cap: usize,
        now: u16,
        enabled: bool,
    ) -> Cmd {
        match filter_arg(line) {
            Some(arg) => self.command_arg(arg, out, cap, now, enabled),
            None => Cmd::NotOurs,
        }
    }

    /// As [`command`](Self::command) for the argument of a line that [`filter_arg`] accepted.
    fn command_arg<const N: usize>(
        &mut self,
        arg: &[u8],
        out: &mut String<N>,
        cap: usize,
        now: u16,
        enabled: bool,
    ) -> Cmd {
        out.clear();
        match arg {
            b"" | b"status" => {
                let _ = write!(
                    out,
                    "> {}, pairs {}/{}, dead {}, refused req:{} anon:{}, probes {}, timed out {}",
                    if enabled { "on" } else { "off" },
                    self.num_used(),
                    SLOTS,
                    self.num_dead(),
                    self.refused_req,
                    self.refused_anon,
                    self.probes,
                    self.timed_out
                );
                truncate(out, cap);
                Cmd::Done
            }
            b"on" => {
                let _ = out.push_str("OK - filter on");
                Cmd::On
            }
            b"off" => {
                let _ = out.push_str("OK - filter off");
                Cmd::Off
            }
            b"dead" => {
                self.list_dead(out, cap, now);
                Cmd::Done
            }
            b"top" => {
                self.list_top(out, cap);
                Cmd::Done
            }
            b"clear" => {
                self.clear();
                let _ = out.push_str("OK");
                Cmd::Cleared
            }
            _ => {
                let _ = out.push_str("Err - filter [on|off|status|dead|top|clear]");
                Cmd::Done
            }
        }
    }

    /// Dead pairs, most refused first: `b1>80 r47 5m` (refused, last heard).
    fn list_dead<const N: usize>(&self, out: &mut String<N>, cap: usize, now: u16) {
        self.list(
            out,
            cap,
            now,
            |s| (s.flags & (F_USED | F_DEAD) == (F_USED | F_DEAD)).then_some(s.refused),
            |item, s, now| {
                let _ = write!(item, "{} r{} ", PairFmt(s), s.refused);
                fmt_age(item, age(now, s.t_use));
            },
        );
    }

    /// Busiest pairs first: `22>67 40/h dead`, `ec>bc 12/h`, `5f>80 2/h u5`. The rate is the
    /// hourly-halved count over two.
    fn list_top<const N: usize>(&self, out: &mut String<N>, cap: usize) {
        self.list(
            out,
            cap,
            0,
            |s| (s.flags & F_USED != 0).then_some(u16::from(s.rate)),
            |item, s, _| {
                let _ = write!(
                    item,
                    "{} {}{}/h",
                    PairFmt(s),
                    u32::from(s.rate).div_ceil(2),
                    if s.rate == 255 { "+" } else { "" }
                );
                if s.flags & F_DEAD != 0 {
                    let _ = item.push_str(" dead");
                } else if s.streak > 0 {
                    let _ = write!(item, " u{}", s.streak);
                }
            },
        );
    }

    /// The pairs `key` picks, the largest key first (the first of equals), each as the text
    /// `item` writes, in the reply `out` of room `cap`; `> (none)` if there are none.
    fn list<const N: usize>(
        &self,
        out: &mut String<N>,
        cap: usize,
        now: u16,
        key: fn(&Slot) -> Option<u16>,
        item: fn(&mut String<32>, &Slot, u16),
    ) {
        let mut shown = [false; SLOTS];
        let _ = out.push('>');
        let mut listed = 0;
        loop {
            let mut best: Option<(usize, u16)> = None;
            for (i, s) in self.slots.iter().enumerate() {
                if let Some(k) = key(s)
                    && !shown[i]
                    && best.is_none_or(|(_, b)| k > b)
                {
                    best = Some((i, k));
                }
            }
            let Some((b, _)) = best else { break };
            shown[b] = true;
            let mut text = String::<32>::new();
            item(&mut text, &self.slots[b], now);
            if !append_item(out, cap, &text) {
                return;
            }
            listed += 1;
        }
        if listed == 0 {
            out.clear();
            let _ = out.push_str("> (none)");
        }
    }
}

/// The text of a pair: `b1>80`, or `3e2fc4ff>af` for a login.
#[derive(Clone, Copy, Debug)]
pub struct PairFmt<'a>(pub &'a Slot);

impl core::fmt::Display for PairFmt<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let s = self.0;
        if s.flags & F_ANON != 0 {
            write!(
                f,
                "{:02x}{:02x}{:02x}{:02x}>{:02x}",
                s.key[0], s.key[1], s.key[2], s.key[3], s.dst
            )
        } else {
            write!(f, "{:02x}>{:02x}", s.key[0], s.dst)
        }
    }
}

/// The argument of a `filter ...` line (white space around it removed), `None` if the line is
/// not a filter command.
pub(crate) fn filter_arg(line: &[u8]) -> Option<&[u8]> {
    let rest = skip_spaces(line).strip_prefix(b"filter")?;
    if !rest.is_empty() && rest[0] != b' ' {
        return None;
    }
    let mut arg = skip_spaces(rest);
    while let Some((b' ', head)) = arg.split_last() {
        arg = head;
    }
    Some(arg)
}

pub(crate) fn skip_spaces(mut s: &[u8]) -> &[u8] {
    while let Some((b' ', tail)) = s.split_first() {
        s = tail;
    }
    s
}

/// Cuts `out` to at most `cap - 1` characters (`snprintf`).
pub(crate) fn truncate<const N: usize>(out: &mut String<N>, cap: usize) {
    out.truncate(cap.saturating_sub(1));
}

/// Appends ` item` if it fits with room for a trailing `+`; otherwise appends `+` (if there is
/// room) and returns false.
fn append_item<const N: usize>(out: &mut String<N>, cap: usize, item: &str) -> bool {
    let need = item.len() + 1;
    if out.len() + need + 2 > cap {
        if out.len() + 2 <= cap {
            let _ = out.push('+');
        }
        return false;
    }
    let _ = out.push(' ');
    let _ = out.push_str(item);
    true
}

fn fmt_age(out: &mut String<32>, minutes: u16) {
    let _ = if minutes < 60 {
        write!(out, "{minutes}m")
    } else if minutes < 48 * 60 {
        write!(out, "{}h", minutes / 60)
    } else {
        write!(out, "{}d", minutes / (24 * 60))
    };
}

/// Streams the stored table: the header, then one record per pair in slot order.
#[derive(Debug)]
pub struct SaveSource<'a> {
    f: &'a DeadPairFilter,
    now: u16,
    next: usize,
    stage: [u8; REC_SIZE],
    stage_len: usize,
    stage_pos: usize,
    header_done: bool,
}

impl SaveSource<'_> {
    /// Record: key[4], dst, flags (bits of ANON, DEAD, SPAN) | streak << 3, rate, refused, then
    /// the ages of the three times, all little-endian.
    fn record(&self, s: &Slot) -> [u8; REC_SIZE] {
        let mut r = [0u8; REC_SIZE];
        r[0..4].copy_from_slice(&s.key);
        r[4] = s.dst;
        r[5] = ((s.flags >> 1) & 0x07) | ((s.streak & 0x1F) << 3);
        r[6] = s.rate;
        r[7..9].copy_from_slice(&s.refused.to_le_bytes());
        r[9..11].copy_from_slice(&age(self.now, s.t_streak).to_le_bytes());
        r[11..13].copy_from_slice(&age(self.now, s.t_fwd).to_le_bytes());
        r[13..15].copy_from_slice(&age(self.now, s.t_use).to_le_bytes());
        r
    }
}

impl WriteSource for SaveSource<'_> {
    fn next_chunk(&mut self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        while n < buf.len() {
            if self.stage_pos == self.stage_len {
                if !self.header_done {
                    self.header_done = true;
                    // At most 128 pairs, so the count fits a byte.
                    let used = self.f.num_used() as u8;
                    self.stage[..HDR_SIZE].copy_from_slice(&[BLOB_MAGIC, BLOB_VERSION, used, 0]);
                    self.stage_len = HDR_SIZE;
                } else {
                    let Some(i) = (self.next..SLOTS).find(|&i| self.f.slots[i].flags & F_USED != 0)
                    else {
                        break;
                    };
                    self.next = i + 1;
                    self.stage = self.record(&self.f.slots[i]);
                    self.stage_len = REC_SIZE;
                }
                self.stage_pos = 0;
            }
            let take = (self.stage_len - self.stage_pos).min(buf.len() - n);
            buf[n..n + take].copy_from_slice(&self.stage[self.stage_pos..self.stage_pos + take]);
            self.stage_pos += take;
            n += take;
        }
        n
    }
}

#[cfg(test)]
mod tests;
