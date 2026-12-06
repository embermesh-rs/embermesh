//! Damaged-packet recovery (`dmg`): text from frames whose payload CRC failed.
//!
//! The radio hands the companion frames that failed only their payload CRC. This module tries
//! to read plain text out of them with the keys the node already holds, and turns what it reads
//! into display-only messages for a channel the user names `Damaged`.
//!
//! # What can be recovered
//!
//! The ciphertext is AES-128-ECB, so a bit error in ciphertext block *i* scrambles only
//! plaintext block *i*. Each block is decrypted on its own and kept if it reads as text
//! ([`is_text_block`]). Copies of one message (from several repeaters) are merged block by
//! block over [`DMG_HOLD_MS`]. If exactly one block is still bad, a bounded search of every
//! 1-bit and 2-bit flip of that block runs, text check first, then the 2-byte MAC.
//!
//! The 2-byte MAC covers the whole ciphertext, so it cannot vouch for part of a message:
//! recovered text is never authenticated and is labelled `dmg`. `dmg+` means the same 2-byte
//! MAC as a normal message matched, and nothing else (no replay or duplicate check).
//!
//! # Untrusted input
//!
//! Frames come straight off the air with a failed CRC. Nothing here indexes past a length it
//! has not checked, and nothing panics on any frame. Decrypted text and keys never leave this
//! module except as the [`DmgDelivery`] text, and nothing here logs.
//!
//! # Memory
//!
//! Every structure is plain integers and arrays, all zero when blank (no niche `Option`s), so
//! a [`Dmg`] inside a `const`-built role lands in `.bss`.

use core::fmt::{self, Write as _};

use heapless::Vec;
use zeroize::{Zeroize, Zeroizing};

use meshcore::consts::{
    CIPHER_BLOCK_SIZE, CIPHER_MAC_SIZE, MAX_FRAME_SIZE, MAX_PACKET_PAYLOAD, PAYLOAD_TYPE_GRP_TXT,
    PAYLOAD_TYPE_TXT_MSG, PAYLOAD_VER_1,
};
use meshcore::crypto::{BlockDecryptor, mac_matches};
use meshcore::envelope::{Envelope, classify};
use meshcore::packet::Packet;
use meshcore::radio::RxMeta;
use meshcore::txt::{TXT_PADDING_HINT, TXT_TYPE_PLAIN};

/// Messages held at once while copies are merged.
pub const DMG_PENDING: usize = 3;
/// How long a message is held for more copies (or an intact copy) before it is delivered.
pub const DMG_HOLD_MS: u32 = 8_000;
/// The longest hold: a message whose repair search is still running is held up to this long,
/// so the search can finish. One search takes about 6.6 s of repair budget, so this covers it
/// even when two held messages share the budget; past it the message is delivered as it is and
/// counted as `unfinished`.
pub const DMG_HOLD_MAX_MS: u32 = 2 * DMG_HOLD_MS;
/// Longest ciphertext handled: 11 blocks.
pub const DMG_MAX_CT: usize = 176;
/// Message keys remembered as already seen (intact or shown).
pub const DMG_SEEN: usize = 16;
/// Entries in the delivery log (`get dmg.log`).
pub const DMG_LOG: usize = 8;
/// Sources counted for `get dmg.from`.
pub const DMG_FROM: usize = 8;
/// Repair candidates for one bad block: every 1-bit and 2-bit flip of 128 bits.
pub const DMG_REPAIR_MAX: u16 = 8_256;
/// Repair candidates tried per [`Dmg::step`].
pub const DMG_REPAIR_CHUNK: u16 = 256;
/// HMAC checks per message, over the whole repair.
pub const DMG_MAC_MAX: u8 = 32;
/// Most keys tried for one frame under `dmg.all`.
pub const DMG_ALL_MAX_KEYS: usize = 64;
/// Deliveries per minute; more are counted as `dropped`.
pub const DMG_SHOW_PER_MIN: u8 = 6;
/// Longest delivery text, in bytes: what fits in one app frame after the header of a v3
/// channel message (code, SNR, two reserved bytes, channel, path length, text type and a 4-byte
/// timestamp). The text is cut at a character boundary to fit, so the app frame never cuts it.
pub const DMG_TEXT_MAX: usize = MAX_FRAME_SIZE - CHANNEL_MSG_V3_HEADER;
/// Bytes in front of the text in a v3 channel message (the older layout has 3 fewer).
const CHANNEL_MSG_V3_HEADER: usize = 11;
/// Shown in place of each unreadable block.
pub const DMG_BAR: &str = "\u{2592}\u{2592}\u{2592}\u{2592}";

const BLK: usize = CIPHER_BLOCK_SIZE;
/// Offset of the text in plaintext block 0: `timestamp(4) | flags(1) | text`.
const TEXT_OFS: usize = 5;
const FLAG_ON: u8 = 1;
const FLAG_ALL: u8 = 2;
const RATE_WINDOW_MS: u32 = 60_000;
/// 2024-01-01T00:00:00Z: a clock at or after this is taken as set. Before the clock is set no
/// frame is read, since no timestamp could then be told from a replay.
const EPOCH_2024: u32 = 1_704_067_200;
/// Repair chunks allowed per [`REPAIR_WINDOW_MS`], over all held messages: caps the CPU an
/// attacker can make the node spend (the full search of one block is 33 chunks).
const REPAIR_CHUNKS_PER_WINDOW: u8 = 5;
const REPAIR_WINDOW_MS: u32 = 1_000;
/// Contacts whose last intact message timestamp is remembered (to refuse older damaged DMs).
const LAST_TS: usize = 8;
const TS_PAST_S: u32 = 24 * 3600;
const TS_FUTURE_S: u32 = 3600;
/// Widest spread of 2-byte lead bytes (0xC2 aside) in one text block.
const LEAD2_SPAN: u8 = 3;
/// Single-bit flips come first in the candidate order.
const SINGLE_FLIPS: u16 = (BLK * 8) as u16;

/// Whose key decrypted a message.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DmgTarget {
    /// A contact, by the first 8 bytes of its public key.
    Contact([u8; 8]) = 0,
    /// A channel, by its index in the channel table.
    Channel(u8) = 1,
}

impl DmgTarget {
    /// The all-zero value used in blank slots (the `repr(u8)` tag of `Contact` is 0).
    const BLANK: Self = Self::Contact([0; 8]);

    /// Whether this is a contact (a direct message) rather than a channel.
    pub fn is_contact(&self) -> bool {
        matches!(self, Self::Contact(_))
    }

    fn fnv(&self, h: u32) -> u32 {
        match self {
            Self::Contact(p) => fnv1a(fnv1a(h, &[0]), p),
            Self::Channel(i) => fnv1a(h, &[1, *i]),
        }
    }
}

/// The node's keys, as the recovery engine needs them.
pub trait DmgKeys {
    /// Whether `hash` is this node's 1-byte hash.
    fn is_self_hash(&self, hash: u8) -> bool;
    /// Lists keys to try: contacts if `dm`, else channels. `Some(h)`: only those whose 1-byte
    /// hash is `h`; `None` (`dmg.all`): every one with a key at hand, up to the capacity.
    fn candidates(
        &mut self,
        dm: bool,
        hash: Option<u8>,
        out: &mut Vec<DmgTarget, DMG_ALL_MAX_KEYS>,
    );
    /// Writes the 32-byte secret of `t` to `out`; `false` if it is gone. The caller zeroizes.
    fn secret(&mut self, t: DmgTarget, out: &mut [u8; 32]) -> bool;
    /// Writes `@Alice` or `#public`; `false` if the target is gone.
    fn label(&self, t: DmgTarget, out: &mut dyn fmt::Write) -> bool;
    /// Index of the channel named exactly `Damaged`, if the user created one with a private
    /// secret. Must be `None` for a hashtag channel (`#damaged`) or the public channel, whose
    /// keys others hold: recovered text would otherwise be readable on air if relayed. Without
    /// it, results are counted and logged only and no repair runs.
    fn damaged_channel(&self) -> Option<u8>;
}

/// A recovered message, to be queued as a channel message in the `Damaged` channel.
///
/// The text is zeroized on drop, so fields cannot be moved out: borrow `text` instead.
#[derive(Clone, PartialEq, Eq)]
pub struct DmgDelivery {
    /// The `Damaged` channel's index.
    pub channel_idx: u8,
    /// The sender's timestamp, from block 0.
    pub timestamp: u32,
    /// Best SNR over the merged copies, in quarter dB.
    pub snr_q4: i8,
    /// `dmg @Alice: text` or `dmg+ #public: Bob: text`, valid UTF-8.
    pub text: Vec<u8, DMG_TEXT_MAX>,
}

impl Drop for DmgDelivery {
    fn drop(&mut self) {
        self.text.zeroize();
    }
}

impl fmt::Debug for DmgDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Message text stays out of debug output.
        f.debug_struct("DmgDelivery")
            .field("channel_idx", &self.channel_idx)
            .field("timestamp", &self.timestamp)
            .field("snr_q4", &self.snr_q4)
            .field("text_len", &self.text.len())
            .finish()
    }
}

/// Counters shown by `get dmg`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DmgStats {
    /// Damaged frames handed in.
    pub crc: u32,
    /// Frames that decrypted to text under a known key.
    pub read: u32,
    /// Messages delivered to the `Damaged` channel.
    pub shown: u32,
    /// Blocks repaired by the bit-flip search.
    pub fixed: u32,
    /// Copies and messages hidden because an intact copy arrived or it was already shown.
    pub hidden: u32,
    /// Copies merged into a held message.
    pub merged: u32,
    /// Messages not delivered because of the rate limit (or because the app frame could not
    /// be built).
    pub dropped: u32,
    /// Messages delivered while the repair search for their one bad block was unfinished
    /// (the hold, extended up to [`DMG_HOLD_MAX_MS`] for the search, ran out first).
    pub unfinished: u32,
}

impl DmgStats {
    const ZERO: Self = Self {
        crc: 0,
        read: 0,
        shown: 0,
        fixed: 0,
        hidden: 0,
        merged: 0,
        dropped: 0,
        unfinished: 0,
    };
}

/// A message held for merging.
#[derive(Clone, Copy)]
struct Entry {
    used: bool,
    /// The MAC was checked with every block good.
    mac_tried: bool,
    verified: bool,
    /// `mac2` holds a second MAC, from a later copy with the same block 0 ciphertext.
    has_mac2: bool,
    nblocks: u8,
    mac_checks: u8,
    snr_q4: i8,
    target: DmgTarget,
    /// Bit `i`: ciphertext block `i` decrypts to text. Bit 0 is always set.
    good: u16,
    /// Next repair candidate.
    repair: u16,
    first_ms: u32,
    ts: u32,
    key: u64,
    mac: [u8; CIPHER_MAC_SIZE],
    /// The MAC of a later copy that differs from `mac` (one of the two was damaged).
    mac2: [u8; CIPHER_MAC_SIZE],
    ct: [u8; DMG_MAX_CT],
}

impl Entry {
    const BLANK: Self = Self {
        used: false,
        mac_tried: false,
        verified: false,
        has_mac2: false,
        nblocks: 0,
        mac_checks: 0,
        snr_q4: 0,
        target: DmgTarget::BLANK,
        good: 0,
        repair: 0,
        first_ms: 0,
        ts: 0,
        key: 0,
        mac: [0; CIPHER_MAC_SIZE],
        mac2: [0; CIPHER_MAC_SIZE],
        ct: [0; DMG_MAX_CT],
    };

    /// Zeroizes the ciphertext and blanks the entry.
    fn wipe(&mut self) {
        self.ct.zeroize();
        *self = Self::BLANK;
    }

    /// The MACs a candidate may match: the frame's, and a later copy's if it differed.
    fn macs(&self) -> ([[u8; CIPHER_MAC_SIZE]; 2], usize) {
        ([self.mac, self.mac2], 1 + usize::from(self.has_mac2))
    }

    /// Keeps the MAC of a later copy with the same block 0 ciphertext (the same transmission,
    /// so the same MAC) when it differs from the first one: one of the two was damaged, and
    /// the checks then try both. Only the first such MAC is kept.
    fn offer_mac(&mut self, ct: &[u8], mac: [u8; CIPHER_MAC_SIZE]) {
        if self.verified || self.has_mac2 || mac == self.mac || ct.get(..BLK) != self.ct.get(..BLK)
        {
            return;
        }
        self.mac2 = mac;
        self.has_mac2 = true;
        // Both checks run again with the new MAC.
        self.mac_tried = false;
        self.repair = 0;
    }

    fn n(&self) -> usize {
        usize::from(self.nblocks).min(DMG_MAX_CT / BLK)
    }

    fn ct(&self) -> &[u8] {
        &self.ct[..self.n() * BLK]
    }

    fn all_good(&self) -> bool {
        self.good == full_mask(self.n())
    }

    /// The one bad block, if exactly one is bad.
    fn single_bad(&self) -> Option<usize> {
        let bad = full_mask(self.n()) & !self.good;
        (bad.count_ones() == 1).then(|| bad.trailing_zeros() as usize)
    }

    fn needs_mac(&self) -> bool {
        self.used && self.all_good() && !self.mac_tried && self.mac_checks < DMG_MAC_MAX
    }

    fn needs_repair(&self) -> bool {
        self.used
            && self.single_bad().is_some()
            && self.repair < DMG_REPAIR_MAX
            && self.mac_checks < DMG_MAC_MAX
    }

    /// When the hold ends: [`DMG_HOLD_MS`] after the first copy, or up to
    /// [`DMG_HOLD_MAX_MS`] while a repair search is still running (`searching`: repairs may
    /// run, there is a `Damaged` channel).
    fn due_ms(&self, searching: bool) -> u32 {
        let hold = if searching && self.needs_repair() {
            DMG_HOLD_MAX_MS
        } else {
            DMG_HOLD_MS
        };
        self.first_ms.wrapping_add(hold)
    }

    /// Takes the good blocks of `ct` that this entry lacks; `false` if a block good in both
    /// differs (block 0 excepted: a retry differs there only in its attempt bits).
    fn merge(&mut self, ct: &[u8], good: u16) -> bool {
        let n = self.n();
        let conflict = blocks(ct)
            .zip(blocks(self.ct()))
            .enumerate()
            .skip(1)
            .any(|(i, (a, b))| good & self.good & bit(i) != 0 && a != b);
        if conflict || ct.len() != n * BLK {
            return false;
        }
        let new = good & !self.good & full_mask(n);
        if new != 0 {
            let bad_before = self.single_bad();
            for (i, (src, dst)) in blocks(ct).zip(self.ct.as_chunks_mut::<BLK>().0).enumerate() {
                if new & bit(i) != 0 {
                    dst.copy_from_slice(src);
                }
            }
            self.good |= new;
            // The search restarts only for another block; a search under way keeps its place.
            if self.single_bad() != bad_before {
                self.repair = 0;
            }
        }
        true
    }
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Frame bytes stay out of debug output.
        f.debug_struct("Entry")
            .field("used", &self.used)
            .field("nblocks", &self.nblocks)
            .field("good", &self.good)
            .field("verified", &self.verified)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug)]
struct LogEntry {
    used: bool,
    verified: bool,
    good: u8,
    nblocks: u8,
    target: DmgTarget,
    at_ms: u32,
}

impl LogEntry {
    const BLANK: Self = Self {
        used: false,
        verified: false,
        good: 0,
        nblocks: 0,
        target: DmgTarget::BLANK,
        at_ms: 0,
    };
}

#[derive(Clone, Copy, Debug)]
struct FromEntry {
    used: bool,
    count: u16,
    target: DmgTarget,
}

impl FromEntry {
    const BLANK: Self = Self {
        used: false,
        count: 0,
        target: DmgTarget::BLANK,
    };
}

/// The newest timestamp of an intact plain DM from a contact.
#[derive(Clone, Copy, Debug)]
struct LastTs {
    used: bool,
    prefix: [u8; 8],
    ts: u32,
}

impl LastTs {
    const BLANK: Self = Self {
        used: false,
        prefix: [0; 8],
        ts: 0,
    };
}

/// A delivery rendered early (a full table evicted its oldest message during `ingest`).
#[derive(Clone)]
struct Ready {
    used: bool,
    channel_idx: u8,
    snr_q4: i8,
    len: u8,
    timestamp: u32,
    text: [u8; DMG_TEXT_MAX],
}

impl Ready {
    const BLANK: Self = Self {
        used: false,
        channel_idx: 0,
        snr_q4: 0,
        len: 0,
        timestamp: 0,
        text: [0; DMG_TEXT_MAX],
    };

    fn clear(&mut self) {
        self.text.zeroize();
        *self = Self::BLANK;
    }
}

/// The damaged-packet recovery engine. Pure: no I/O, no clock, no logging.
pub struct Dmg {
    flags: u8,
    seen_next: u8,
    log_next: u8,
    rate_count: u8,
    rate_start_ms: u32,
    /// `damaged_channel()` was `None` at the last ingest or step: no repair runs.
    no_chan: bool,
    repair_used: u8,
    last_next: u8,
    repair_start_ms: u32,
    from_unknown: u32,
    stats: DmgStats,
    seen: [u64; DMG_SEEN],
    pending: [Entry; DMG_PENDING],
    log: [LogEntry; DMG_LOG],
    from: [FromEntry; DMG_FROM],
    last: [LastTs; LAST_TS],
    ready: Ready,
}

impl Default for Dmg {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Dmg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dmg")
            .field("on", &self.on())
            .field("all", &self.all())
            .field("stats", &self.stats)
            .field("pending", &self.pending.iter().filter(|e| e.used).count())
            .finish_non_exhaustive()
    }
}

/// A parsed frame: the fields recovery needs.
struct Frame {
    dm: bool,
    hash: u8,
    mac: [u8; CIPHER_MAC_SIZE],
    ct: [u8; DMG_MAX_CT],
    n: usize,
}

impl Frame {
    fn parse(pkt: &Packet, all: bool, keys: &dyn DmgKeys) -> Option<Self> {
        if pkt.payload_ver() != PAYLOAD_VER_1 {
            return None;
        }
        let pl = pkt
            .payload
            .get(..usize::from(pkt.payload_len).min(MAX_PACKET_PAYLOAD))?;
        let (dm, hash, rest) = match (pkt.payload_type(), pl) {
            (PAYLOAD_TYPE_TXT_MSG, [dest, src, rest @ ..]) => {
                if !all && !keys.is_self_hash(*dest) {
                    return None;
                }
                (true, *src, rest)
            }
            (PAYLOAD_TYPE_GRP_TXT, [ch, rest @ ..]) => (false, *ch, rest),
            _ => return None,
        };
        // Recovery repairs AES-ECB blocks under a 2-byte MAC: only a V1 envelope. Any other
        // scheme (by length, as the mesh classifies it) is left alone.
        if classify(rest.len()) != Some(Envelope::V1) {
            return None;
        }
        let [m0, m1, ct_in @ ..] = rest else {
            return None;
        };
        if ct_in.is_empty() || ct_in.len() % BLK != 0 || ct_in.len() > DMG_MAX_CT {
            return None;
        }
        let mut ct = [0u8; DMG_MAX_CT];
        ct[..ct_in.len()].copy_from_slice(ct_in);
        Some(Self {
            dm,
            hash,
            mac: [*m0, *m1],
            ct,
            n: ct_in.len() / BLK,
        })
    }

    fn ct(&self) -> &[u8] {
        &self.ct[..self.n * BLK]
    }
}

impl Dmg {
    /// Off, empty, all counters zero. All bytes are zero.
    pub const fn new() -> Self {
        Self {
            flags: 0,
            seen_next: 0,
            log_next: 0,
            rate_count: 0,
            rate_start_ms: 0,
            no_chan: false,
            repair_used: 0,
            last_next: 0,
            repair_start_ms: 0,
            from_unknown: 0,
            stats: DmgStats::ZERO,
            seen: [0; DMG_SEEN],
            pending: [Entry::BLANK; DMG_PENDING],
            log: [LogEntry::BLANK; DMG_LOG],
            from: [FromEntry::BLANK; DMG_FROM],
            last: [LastTs::BLANK; LAST_TS],
            ready: Ready::BLANK,
        }
    }

    /// Turns recovery on or off and sets `dmg.all`. Off drops held messages.
    pub fn set(&mut self, on: bool, all: bool) {
        self.flags = (u8::from(on) * FLAG_ON) | (u8::from(all) * FLAG_ALL);
        if !on {
            self.drop_pending();
        }
    }

    /// Whether recovery is on.
    pub fn on(&self) -> bool {
        self.flags & FLAG_ON != 0
    }

    /// Whether `dmg.all` is set: keys whose 1-byte hash does not match are tried too.
    pub fn all(&self) -> bool {
        self.flags & FLAG_ALL != 0
    }

    /// The counters.
    pub fn stats(&self) -> DmgStats {
        self.stats
    }

    /// Takes one damaged frame. Does nothing while off.
    ///
    /// `now_ms` is the monotonic clock, `rtc_now` the wall clock in Unix seconds. Block 0's
    /// timestamp must lie in `[rtc_now - 24 h, rtc_now + 1 h]`; while the clock is not set
    /// (before 2024) every frame is refused and counted as `?`, since a replay of anything
    /// ever recorded would otherwise pass. A DM at or before the newest intact message from
    /// that contact ([`note_intact`](Self::note_intact)) is hidden. If every slot is held, the
    /// oldest message is rendered now and returned by the next [`step`](Self::step).
    pub fn ingest(
        &mut self,
        frame: &[u8],
        meta: RxMeta,
        now_ms: u32,
        rtc_now: u32,
        keys: &mut dyn DmgKeys,
    ) {
        let mut pkt = Packet::new();
        let parsed = pkt.read_from(frame).is_ok();
        self.ingest_packet(parsed.then_some(&pkt), meta, now_ms, rtc_now, keys);
    }

    /// As [`ingest`](Self::ingest), for a frame the caller has already parsed; `None` for a
    /// frame that did not parse (counted as `?`).
    pub fn ingest_packet(
        &mut self,
        pkt: Option<&Packet>,
        meta: RxMeta,
        now_ms: u32,
        rtc_now: u32,
        keys: &mut dyn DmgKeys,
    ) {
        if !self.on() {
            return;
        }
        self.stats.crc = self.stats.crc.saturating_add(1);
        self.no_chan = keys.damaged_channel().is_none();
        if rtc_now < EPOCH_2024 {
            self.from_unknown = self.from_unknown.saturating_add(1);
            return;
        }
        let Some(f) = pkt.and_then(|p| Frame::parse(p, self.all(), keys)) else {
            self.from_unknown = self.from_unknown.saturating_add(1);
            return;
        };
        let hash = (!self.all()).then_some(f.hash);
        let mut cands = Vec::<DmgTarget, DMG_ALL_MAX_KEYS>::new();
        keys.candidates(f.dm, hash, &mut cands);
        let mut found = None;
        for &t in cands.iter().filter(|t| t.is_contact() == f.dm) {
            let mut secret = Zeroizing::new([0u8; 32]);
            if !keys.secret(t, &mut secret) {
                continue;
            }
            let dec = BlockDecryptor::new(&secret);
            let mut b0 = Zeroizing::new(block(f.ct(), 0));
            dec.decrypt(&mut b0);
            let Some(ts) = block0_ok(&b0, f.n == 1, f.dm, rtc_now) else {
                continue;
            };
            let key = seen_key(t, ts, &b0[TEXT_OFS..]);
            let good = good_mask(&dec, f.ct(), f.dm) | 1;
            found = Some((t, ts, key, good));
            break;
        }
        let Some((t, ts, key, good)) = found else {
            if self.join(&f, meta, keys) {
                self.stats.read = self.stats.read.saturating_add(1);
                self.stats.merged = self.stats.merged.saturating_add(1);
            } else {
                self.from_unknown = self.from_unknown.saturating_add(1);
            }
            return;
        };
        self.stats.read = self.stats.read.saturating_add(1);
        self.count_from(t);
        let older = match t {
            DmgTarget::Contact(p) => self.last_ts(&p).is_some_and(|last| ts <= last),
            DmgTarget::Channel(_) => false,
        };
        if older || self.seen.contains(&key) {
            self.stats.hidden = self.stats.hidden.saturating_add(1);
            return;
        }
        let n = f.n;
        if let Some(e) = self
            .pending
            .iter_mut()
            .find(|e| e.used && e.target == t && e.n() == n && e.key == key)
            && e.merge(f.ct(), good)
        {
            e.offer_mac(f.ct(), f.mac);
            e.snr_q4 = e.snr_q4.max(meta.snr_q4);
            self.stats.merged = self.stats.merged.saturating_add(1);
            return;
        }
        let slot = match self.pending.iter().position(|e| !e.used) {
            Some(i) => i,
            None => {
                let oldest = self.oldest().unwrap_or(0);
                self.evict(oldest, now_ms, keys);
                oldest
            }
        };
        let e = &mut self.pending[slot];
        e.wipe();
        e.used = true;
        e.nblocks = n as u8; // at most DMG_MAX_CT / 16 = 11
        e.snr_q4 = meta.snr_q4;
        e.target = t;
        e.good = good;
        e.first_ms = now_ms;
        e.ts = ts;
        e.key = key;
        e.mac = f.mac;
        e.ct[..n * BLK].copy_from_slice(f.ct());
    }

    /// Notes a plain-text message (a plain DM or group text) that arrived intact, so damaged
    /// copies of it are hidden. `text` is the text as delivered (for a channel, `Bob: hi`).
    /// For a DM the timestamp is also remembered: damaged DMs from that contact at or before
    /// it are refused (a recorded frame replayed).
    pub fn note_intact(&mut self, t: DmgTarget, ts: u32, text: &[u8]) {
        if !self.on() {
            return;
        }
        if let DmgTarget::Contact(p) = t {
            self.note_last_ts(p, ts);
        }
        let key = seen_key(t, ts, text);
        for e in self.pending.iter_mut().filter(|e| e.used && e.key == key) {
            e.wipe();
            self.stats.hidden = self.stats.hidden.saturating_add(1);
        }
        self.remember(key);
    }

    /// Does one bounded unit of work (a MAC check or a repair chunk), then delivers a message
    /// whose hold has ended. Call again while [`next_due_ms`](Self::next_due_ms) is due.
    pub fn step(&mut self, now_ms: u32, keys: &mut dyn DmgKeys) -> Option<DmgDelivery> {
        if !self.on() {
            return None;
        }
        if self.ready.used {
            let r = &self.ready;
            let mut text = Vec::new();
            let len = usize::from(r.len).min(DMG_TEXT_MAX);
            // Cannot fail: `len` is at most the capacity.
            let _ = text.extend_from_slice(&r.text[..len]);
            let d = DmgDelivery {
                channel_idx: r.channel_idx,
                timestamp: r.timestamp,
                snr_q4: r.snr_q4,
                text,
            };
            self.ready.clear();
            return Some(d);
        }
        self.no_chan = keys.damaged_channel().is_none();
        if let Some(i) = self.pending.iter().position(Entry::needs_mac) {
            self.check_mac(i, keys);
        } else if !self.no_chan
            && let Some(i) = self.pending.iter().position(Entry::needs_repair)
            && self.take_repair_budget(now_ms)
        {
            self.repair_chunk(i, keys);
        }
        while let Some(i) = self
            .next_finish()
            .filter(|&i| is_due(now_ms, self.due_ms(i)))
        {
            if let Some(d) = self.finish(i, now_ms, keys) {
                return Some(d);
            }
        }
        None
    }

    /// When [`step`](Self::step) next has work: `now_ms` if it has some now, else the earlier
    /// of the next repair budget and the end of the earliest hold; `None` when nothing is held.
    pub fn next_due_ms(&self, now_ms: u32) -> Option<u32> {
        if !self.on() {
            return None;
        }
        if self.ready.used || self.pending.iter().any(Entry::needs_mac) {
            return Some(now_ms);
        }
        let hold = self.next_finish().map(|i| self.due_ms(i));
        if self.no_chan || !self.pending.iter().any(Entry::needs_repair) {
            return hold;
        }
        let budget = if self.repair_budget_spent(now_ms) {
            self.repair_start_ms.wrapping_add(REPAIR_WINDOW_MS)
        } else {
            now_ms
        };
        Some(match hold {
            Some(h) if (h.wrapping_sub(budget) as i32) < 0 => h,
            _ => budget,
        })
    }

    /// Clears the counters, the log, the source counts, held messages and the seen ring. The
    /// on and all flags stay.
    pub fn reset(&mut self) {
        // Held text and ciphertext are wiped, not only overwritten by the blank state.
        self.drop_pending();
        *self = Self {
            flags: self.flags,
            ..Self::new()
        };
    }

    /// Writes the `get dmg` reply, `> off` or `> on all=.. chan=.. crc=.. ...`.
    pub fn write_status(&self, out: &mut dyn fmt::Write, keys: &dyn DmgKeys) -> fmt::Result {
        if !self.on() {
            return out.write_str("> off");
        }
        let s = &self.stats;
        out.write_str("> on all=")?;
        out.write_str(if self.all() { "on" } else { "off" })?;
        match keys.damaged_channel() {
            Some(c) => write!(out, " chan={c}")?,
            None => out.write_str(" chan=none")?,
        }
        write!(
            out,
            " crc={} read={} shown={} fixed={} hidden={} merged={} dropped={} unfinished={}",
            s.crc, s.read, s.shown, s.fixed, s.hidden, s.merged, s.dropped, s.unfinished
        )
    }

    /// Writes the `get dmg.from` reply, `> none` or `> @Alice=3 #public=5 ?=2`, at most `cap`
    /// bytes (cut with `...`).
    pub fn write_from(
        &self,
        out: &mut dyn fmt::Write,
        keys: &dyn DmgKeys,
        cap: usize,
    ) -> fmt::Result {
        let mut w = Capped::new(out, cap);
        w.raw("> ")?;
        let mut any = false;
        for f in self.from.iter().filter(|f| f.used) {
            let mut item = heapless::String::<64>::new();
            let sep = if any { " " } else { "" };
            let _ = item.push_str(sep);
            push_label(&mut item, keys, f.target);
            let _ = write!(item, "={}", f.count);
            any = true;
            if !w.item(&item)? {
                return Ok(());
            }
        }
        if self.from_unknown > 0 {
            let mut item = heapless::String::<24>::new();
            let sep = if any { " " } else { "" };
            let _ = write!(item, "{sep}?={}", self.from_unknown);
            any = true;
            if !w.item(&item)? {
                return Ok(());
            }
        }
        if !any {
            w.raw("none")?;
        }
        Ok(())
    }

    /// Writes the `get dmg.log` reply, newest first: `> none` or
    /// `> 12s #public 4/5 dmg, 40s @Alice 3/3 dmg+`, at most `cap` bytes. Metadata only.
    pub fn write_log(
        &self,
        out: &mut dyn fmt::Write,
        keys: &dyn DmgKeys,
        now_ms: u32,
        cap: usize,
    ) -> fmt::Result {
        let mut w = Capped::new(out, cap);
        w.raw("> ")?;
        let mut any = false;
        for k in 1..=DMG_LOG {
            let i = (usize::from(self.log_next) + DMG_LOG - k) % DMG_LOG;
            let l = &self.log[i];
            if !l.used {
                continue;
            }
            let mut item = heapless::String::<72>::new();
            let sep = if any { ", " } else { "" };
            let age_s = now_ms.wrapping_sub(l.at_ms) / 1000;
            let _ = write!(item, "{sep}{age_s}s ");
            push_label(&mut item, keys, l.target);
            let tag = if l.verified { "dmg+" } else { "dmg" };
            let _ = write!(item, " {}/{} {tag}", l.good, l.nblocks);
            any = true;
            if !w.item(&item)? {
                return Ok(());
            }
        }
        if !any {
            w.raw("none")?;
        }
        Ok(())
    }

    /// Counts a delivery from [`step`](Self::step) that the caller could not queue (its app
    /// frame could not be built) as dropped instead of shown.
    pub fn note_not_shown(&mut self) {
        self.stats.shown = self.stats.shown.saturating_sub(1);
        self.stats.dropped = self.stats.dropped.saturating_add(1);
    }

    // ---- internals ----------------------------------------------------------------------------

    fn drop_pending(&mut self) {
        self.pending.iter_mut().for_each(Entry::wipe);
        self.ready.clear();
    }

    /// When the hold of entry `i` ends.
    fn due_ms(&self, i: usize) -> u32 {
        self.pending[i].due_ms(!self.no_chan)
    }

    /// The held message whose hold ends first (wrap-aware; ties keep the lower slot).
    fn next_finish(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for i in (0..DMG_PENDING).filter(|&i| self.pending[i].used) {
            if best.is_none_or(|b| (self.due_ms(b).wrapping_sub(self.due_ms(i)) as i32) > 0) {
                best = Some(i);
            }
        }
        best
    }

    /// The held message that started first.
    fn oldest(&self) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (i, e) in self.pending.iter().enumerate().filter(|(_, e)| e.used) {
            // Strictly earlier (wrap-aware), so ties keep the lower slot.
            if best.is_none_or(|b| (self.pending[b].first_ms.wrapping_sub(e.first_ms) as i32) > 0) {
                best = Some(i);
            }
        }
        best
    }

    fn repair_budget_spent(&self, now_ms: u32) -> bool {
        self.repair_used >= REPAIR_CHUNKS_PER_WINDOW
            && now_ms.wrapping_sub(self.repair_start_ms) < REPAIR_WINDOW_MS
    }

    /// Takes one repair chunk from the budget; `false` if it is spent for this window.
    fn take_repair_budget(&mut self, now_ms: u32) -> bool {
        if self.repair_used == 0 || now_ms.wrapping_sub(self.repair_start_ms) >= REPAIR_WINDOW_MS {
            self.repair_start_ms = now_ms;
            self.repair_used = 0;
        }
        if self.repair_used >= REPAIR_CHUNKS_PER_WINDOW {
            return false;
        }
        self.repair_used += 1;
        true
    }

    fn last_ts(&self, prefix: &[u8; 8]) -> Option<u32> {
        self.last
            .iter()
            .find(|l| l.used && l.prefix == *prefix)
            .map(|l| l.ts)
    }

    /// Remembers the newest intact DM timestamp per contact; the oldest-written slot goes
    /// when the table is full.
    fn note_last_ts(&mut self, prefix: [u8; 8], ts: u32) {
        if let Some(l) = self.last.iter_mut().find(|l| l.used && l.prefix == prefix) {
            l.ts = l.ts.max(ts);
            return;
        }
        let i = usize::from(self.last_next) % LAST_TS;
        self.last[i] = LastTs {
            used: true,
            prefix,
            ts,
        };
        self.last_next = ((i + 1) % LAST_TS) as u8;
    }

    fn remember(&mut self, key: u64) {
        if self.seen.contains(&key) {
            return;
        }
        let i = usize::from(self.seen_next) % DMG_SEEN;
        self.seen[i] = key;
        self.seen_next = ((i + 1) % DMG_SEEN) as u8;
    }

    fn count_from(&mut self, t: DmgTarget) {
        if let Some(f) = self.from.iter_mut().find(|f| f.used && f.target == t) {
            f.count = f.count.saturating_add(1);
        } else if let Some(f) = self.from.iter_mut().find(|f| !f.used) {
            *f = FromEntry {
                used: true,
                count: 1,
                target: t,
            };
        } else {
            self.from_unknown = self.from_unknown.saturating_add(1);
        }
    }

    /// A copy whose block 0 did not read: merged into a held message that shares a good,
    /// identical ciphertext block and has no conflicting one. Never opens an entry.
    fn join(&mut self, f: &Frame, meta: RxMeta, keys: &mut dyn DmgKeys) -> bool {
        for i in 0..DMG_PENDING {
            let e = &self.pending[i];
            if !e.used || e.target.is_contact() != f.dm || e.n() != f.n {
                continue;
            }
            let shares = blocks(f.ct())
                .zip(blocks(e.ct()))
                .enumerate()
                .skip(1)
                .any(|(b, (x, y))| e.good & bit(b) != 0 && x == y);
            if !shares {
                continue;
            }
            let mut secret = Zeroizing::new([0u8; 32]);
            if !keys.secret(e.target, &mut secret) {
                continue;
            }
            let dec = BlockDecryptor::new(&secret);
            let good = good_mask(&dec, f.ct(), f.dm);
            let t = e.target;
            let e = &mut self.pending[i];
            if e.merge(f.ct(), good) {
                e.snr_q4 = e.snr_q4.max(meta.snr_q4);
                self.count_from(t);
                return true;
            }
        }
        false
    }

    fn check_mac(&mut self, i: usize, keys: &mut dyn DmgKeys) {
        let e = &mut self.pending[i];
        e.mac_tried = true;
        let mut secret = Zeroizing::new([0u8; 32]);
        if !keys.secret(e.target, &mut secret) {
            return;
        }
        let (macs, n) = e.macs();
        let ct = &e.ct[..e.n() * BLK];
        if macs_match(&mut e.mac_checks, &macs[..n], &secret, ct) {
            e.verified = true;
        }
    }

    /// Tries up to [`DMG_REPAIR_CHUNK`] flips of the one bad block. Each candidate is
    /// decrypted and text-checked first; only text goes to the MAC, at most [`DMG_MAC_MAX`]
    /// times per message.
    fn repair_chunk(&mut self, i: usize, keys: &mut dyn DmgKeys) {
        let e = &mut self.pending[i];
        let Some(bad) = e.single_bad().filter(|&b| b > 0) else {
            e.repair = DMG_REPAIR_MAX;
            return;
        };
        let mut secret = Zeroizing::new([0u8; 32]);
        if !keys.secret(e.target, &mut secret) {
            e.repair = DMG_REPAIR_MAX;
            return;
        }
        let dec = BlockDecryptor::new(&secret);
        let n = e.n();
        let last = bad + 1 == n;
        let dm = e.target.is_contact();
        let orig = block(e.ct(), bad);
        let (macs, nmacs) = e.macs();
        let mut ct = Zeroizing::new(e.ct);
        let end = e
            .repair
            .saturating_add(DMG_REPAIR_CHUNK)
            .min(DMG_REPAIR_MAX);
        for c in e.repair..end {
            let mut cand = orig;
            let (a, b) = flips(c);
            flip(&mut cand, a);
            if let Some(b) = b {
                flip(&mut cand, b);
            }
            let mut pt = Zeroizing::new(cand);
            dec.decrypt(&mut pt);
            if !text_ok(&pt[..], true, last, dm) {
                continue;
            }
            if e.mac_checks >= DMG_MAC_MAX {
                e.repair = DMG_REPAIR_MAX;
                return;
            }
            ct[bad * BLK..(bad + 1) * BLK].copy_from_slice(&cand);
            if macs_match(&mut e.mac_checks, &macs[..nmacs], &secret, &ct[..n * BLK]) {
                e.ct = *ct;
                e.good |= bit(bad);
                e.verified = true;
                e.mac_tried = true;
                e.repair = DMG_REPAIR_MAX;
                self.stats.fixed = self.stats.fixed.saturating_add(1);
                return;
            }
        }
        e.repair = end;
    }

    /// Ends the hold of entry `i`: hides it if already seen, logs it, and renders it if there
    /// is a `Damaged` channel, the label still resolves and the rate limit allows.
    fn finish(&mut self, i: usize, now_ms: u32, keys: &mut dyn DmgKeys) -> Option<DmgDelivery> {
        if self.pending[i].needs_mac() {
            self.check_mac(i, keys);
        }
        let e = core::mem::replace(&mut self.pending[i], Entry::BLANK);
        if self.seen.contains(&e.key) {
            self.stats.hidden = self.stats.hidden.saturating_add(1);
            return None;
        }
        self.remember(e.key);
        let li = usize::from(self.log_next) % DMG_LOG;
        self.log[li] = LogEntry {
            used: true,
            verified: e.verified,
            good: e.good.count_ones() as u8,
            nblocks: e.nblocks,
            target: e.target,
            at_ms: now_ms,
        };
        self.log_next = ((li + 1) % DMG_LOG) as u8;
        let chan = keys.damaged_channel()?;
        let d = render(&e, chan, keys)?;
        if !self.rate_ok(now_ms) {
            self.stats.dropped = self.stats.dropped.saturating_add(1);
            return None;
        }
        self.stats.shown = self.stats.shown.saturating_add(1);
        if e.needs_repair() {
            // The hold ran out before the search did (see `DMG_HOLD_MAX_MS`).
            self.stats.unfinished = self.stats.unfinished.saturating_add(1);
        }
        Some(d)
    }

    /// Ends the hold of entry `i` during `ingest`; a rendered delivery waits in `ready`.
    fn evict(&mut self, i: usize, now_ms: u32, keys: &mut dyn DmgKeys) {
        let Some(d) = self.finish(i, now_ms, keys) else {
            return;
        };
        if self.ready.used {
            // Two evictions without a `step` in between: the later one is not shown.
            self.stats.shown = self.stats.shown.saturating_sub(1);
            self.stats.dropped = self.stats.dropped.saturating_add(1);
            return;
        }
        let r = &mut self.ready;
        r.used = true;
        r.channel_idx = d.channel_idx;
        r.snr_q4 = d.snr_q4;
        r.timestamp = d.timestamp;
        r.len = d.text.len() as u8; // at most DMG_TEXT_MAX, under 256
        r.text[..d.text.len()].copy_from_slice(&d.text);
        // `d` is dropped here, which zeroizes its text.
    }

    fn rate_ok(&mut self, now_ms: u32) -> bool {
        if self.rate_count == 0 || now_ms.wrapping_sub(self.rate_start_ms) >= RATE_WINDOW_MS {
            self.rate_start_ms = now_ms;
            self.rate_count = 0;
        }
        if self.rate_count >= DMG_SHOW_PER_MIN {
            return false;
        }
        self.rate_count += 1;
        true
    }
}

/// Whether a decrypted 16-byte block reads as text.
///
/// Valid UTF-8, with sequences allowed to be cut at the block edges; no C0 or C1 controls
/// except `\t` and `\n`; no 0x7F. A 0 byte is allowed only in the last block (`last`), where
/// it ends the text and every byte after it must be 0.
///
/// One more rule keeps random blocks out: the lead bytes of 2-byte sequences in a block, other
/// than 0xC2 (Latin-1 punctuation such as `«` and `°`, used beside any script), lie within
/// [`LEAD2_SPAN`] of each other. Text in one script stays within such a range (Cyrillic
/// D0-D1, Polish C3-C5, Persian D8-DB); random bytes rarely do. Over 10^8 random blocks this
/// halves the pass rate, to about 6e-6.
pub fn is_text_block(b: &[u8; 16], last: bool) -> bool {
    text_ok(b, true, last, false)
}

/// The text check behind [`is_text_block`], over any run of bytes.
///
/// `lead_cut`: the run starts at a block edge, so up to 3 continuation bytes of a sequence
/// begun in the previous block may lead. `plain_tail`: a direct message, whose last block may
/// carry, after the NUL, the extended attempt number and the padding hint (as
/// `meshcore::txt::is_text_then_padding`).
fn text_ok(b: &[u8], lead_cut: bool, last: bool, plain_tail: bool) -> bool {
    let len = b.len();
    let mut i = 0;
    let (mut lo2, mut hi2) = (u8::MAX, 0u8);
    if lead_cut {
        while i < 3 && b.get(i).is_some_and(|&c| is_cont(c)) {
            i += 1;
        }
    }
    while let Some(&c) = b.get(i) {
        let seq = match c {
            0x00 => return last && tail_ok(&b[i..], plain_tail),
            b'\t' | b'\n' | 0x20..=0x7E => 1,
            0xC2 => 2,
            0xC3..=0xDF => {
                lo2 = lo2.min(c);
                hi2 = hi2.max(c);
                if hi2 - lo2 > LEAD2_SPAN {
                    return false; // 2-byte characters from scripts far apart
                }
                2
            }
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => return false, // C0 control, 0x7F, a stray continuation or an invalid lead
        };
        let avail = seq.min(len - i);
        if avail < seq && last {
            return false; // the text ends here, so a sequence cannot continue
        }
        if !b[i + 1..i + avail].iter().all(|&x| is_cont(x)) {
            return false;
        }
        if let Some(&second) = b.get(i + 1).filter(|_| avail >= 2) {
            let bad = match c {
                0xC2 => second < 0xA0, // C1 control
                0xE0 => second < 0xA0, // overlong
                0xED => second > 0x9F, // surrogate
                0xF0 => second < 0x90, // overlong
                0xF4 => second > 0x8F, // past U+10FFFF
                _ => false,
            };
            if bad {
                return false;
            }
        }
        i += seq;
    }
    true
}

/// `rest` starts at the NUL that ends the text.
fn tail_ok(rest: &[u8], plain_tail: bool) -> bool {
    let mut j = 1;
    if plain_tail && let [_, a, more @ ..] = rest {
        let attempt = *a >= 4 && *a != 0xFF;
        let hint = more.first() == Some(&TXT_PADDING_HINT) && (attempt || *a == 0);
        if hint {
            j = 3;
        } else if attempt {
            j = 2;
        }
    }
    rest.get(j..).is_none_or(|r| r.iter().all(|&x| x == 0))
}

/// Block 0 as `timestamp(4) | flags(1) | text(11)`: the timestamp if it is in the window, the
/// text type is plain, and the text is non-empty text.
fn block0_ok(b: &[u8; 16], last: bool, dm: bool, rtc_now: u32) -> Option<u32> {
    let ts = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let ok = b[4] >> 2 == TXT_TYPE_PLAIN
        && (dm || b[4] == 0)
        && b[TEXT_OFS] != 0
        && ts_ok(ts, rtc_now)
        && text_ok(&b[TEXT_OFS..], false, last, dm);
    ok.then_some(ts)
}

/// The window around a set clock; never true while the clock is not set.
fn ts_ok(ts: u32, rtc_now: u32) -> bool {
    rtc_now >= EPOCH_2024
        && ts >= rtc_now.saturating_sub(TS_PAST_S)
        && ts <= rtc_now.saturating_add(TS_FUTURE_S)
}

/// Bit `i` set when ciphertext block `i` (1 and up) decrypts to text.
fn good_mask(dec: &BlockDecryptor, ct: &[u8], dm: bool) -> u16 {
    let n = ct.len() / BLK;
    let mut good = 0;
    for (i, c) in blocks(ct).enumerate().skip(1) {
        let mut pt = Zeroizing::new([0u8; BLK]);
        pt.copy_from_slice(c);
        dec.decrypt(&mut pt);
        if text_ok(&pt[..], true, i + 1 == n, dm) {
            good |= bit(i);
        }
    }
    good
}

/// The seen and intact key: FNV-1a 32 over the target and block 0 rebuilt as
/// `ts(4) | TXT_TYPE_PLAIN << 2 | text[..11]` (zero-padded, cut at the first NUL), with the
/// timestamp in the low half. The attempt bits are left out, so retries share a key. Only
/// plain text is recovered or noted, so the type is always plain.
fn seen_key(t: DmgTarget, ts: u32, text: &[u8]) -> u64 {
    let mut b0 = Zeroizing::new([0u8; BLK]);
    b0[..4].copy_from_slice(&ts.to_le_bytes());
    b0[4] = TXT_TYPE_PLAIN << 2;
    let text = meshcore::txt::c_str(text);
    let n = text.len().min(BLK - TEXT_OFS);
    b0[TEXT_OFS..TEXT_OFS + n].copy_from_slice(&text[..n]);
    let h = fnv1a(t.fnv(0x811C_9DC5), &b0[..]);
    (u64::from(h) << 32) | u64::from(ts)
}

/// Checks `ct` against each of `macs` while the per-message cap allows, counting each check.
fn macs_match(
    checks: &mut u8,
    macs: &[[u8; CIPHER_MAC_SIZE]],
    secret: &[u8; 32],
    ct: &[u8],
) -> bool {
    for m in macs {
        if *checks >= DMG_MAC_MAX {
            return false;
        }
        *checks += 1;
        if mac_matches(secret, m, ct) {
            return true;
        }
    }
    false
}

fn fnv1a(mut h: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Renders the delivery text: `dmg[+] <label>: <text>`, a bar for each bad block, and code
/// points cut at a bar trimmed (any byte that is not valid UTF-8 is dropped).
fn render(e: &Entry, chan: u8, keys: &mut dyn DmgKeys) -> Option<DmgDelivery> {
    let mut secret = Zeroizing::new([0u8; 32]);
    if !keys.secret(e.target, &mut secret) {
        return None;
    }
    let dec = BlockDecryptor::new(&secret);
    let mut raw = Zeroizing::new([0u8; DMG_MAX_CT]);
    let mut rn = 0;
    for (i, c) in blocks(e.ct()).enumerate() {
        let part: &[u8] = if e.good & bit(i) != 0 {
            let mut pt = Zeroizing::new([0u8; BLK]);
            pt.copy_from_slice(c);
            dec.decrypt(&mut pt);
            let start = if i == 0 { TEXT_OFS } else { 0 };
            let text = meshcore::txt::c_str(&pt[start..]);
            let end = rn + text.len();
            raw.get_mut(rn..end)?.copy_from_slice(text);
            rn = end;
            if text.len() < BLK - start {
                break; // the NUL: the text ends here
            }
            continue;
        } else {
            DMG_BAR.as_bytes()
        };
        let end = rn + part.len();
        raw.get_mut(rn..end)?.copy_from_slice(part);
        rn = end;
    }
    // Built in place, so an early return drops (and zeroizes) the partial text.
    let mut d = DmgDelivery {
        channel_idx: chan,
        timestamp: e.ts,
        snr_q4: e.snr_q4,
        text: Vec::new(),
    };
    let prefix: &[u8] = if e.verified { b"dmg+ " } else { b"dmg " };
    d.text.extend_from_slice(prefix).ok()?;
    if !keys.label(e.target, &mut VecWriter(&mut d.text)) {
        return None;
    }
    let _ = d.text.extend_from_slice(b": ");
    let mut buf = Zeroizing::new([0u8; 4]);
    'chunks: for chunk in raw[..rn].utf8_chunks() {
        for ch in chunk.valid().chars() {
            if d.text
                .extend_from_slice(ch.encode_utf8(&mut buf[..]).as_bytes())
                .is_err()
            {
                break 'chunks;
            }
        }
    }
    Some(d)
}

/// Repair candidate `c` as bit flips: 0..128 flip one bit, the rest every pair `a < b`.
fn flips(c: u16) -> (u16, Option<u16>) {
    if c < SINGLE_FLIPS {
        return (c, None);
    }
    let mut k = c - SINGLE_FLIPS;
    for a in 0..SINGLE_FLIPS - 1 {
        let row = SINGLE_FLIPS - 1 - a;
        if k < row {
            return (a, Some(a + 1 + k));
        }
        k -= row;
    }
    (0, None) // past DMG_REPAIR_MAX: never asked for
}

fn flip(b: &mut [u8; BLK], bit_idx: u16) {
    let i = usize::from(bit_idx / 8) % BLK;
    b[i] ^= 1 << (bit_idx % 8);
}

fn block(ct: &[u8], i: usize) -> [u8; BLK] {
    let mut b = [0u8; BLK];
    if let Some(src) = ct.get(i * BLK..(i + 1) * BLK) {
        b.copy_from_slice(src);
    }
    b
}

fn blocks(ct: &[u8]) -> core::slice::Iter<'_, [u8; BLK]> {
    ct.as_chunks::<BLK>().0.iter()
}

const fn bit(i: usize) -> u16 {
    1 << i
}

fn full_mask(n: usize) -> u16 {
    ((1u32 << n) - 1) as u16
}

fn is_cont(c: u8) -> bool {
    c & 0xC0 == 0x80
}

/// Wrap-aware `now >= t`.
fn is_due(now: u32, t: u32) -> bool {
    (now.wrapping_sub(t) as i32) >= 0
}

/// Appends a label, or `?` if it is gone or does not fit.
fn push_label<const N: usize>(s: &mut heapless::String<N>, keys: &dyn DmgKeys, t: DmgTarget) {
    let mark = s.len();
    let mut tmp = heapless::String::<40>::new();
    if !keys.label(t, &mut tmp) || s.push_str(&tmp).is_err() {
        s.truncate(mark);
        let _ = s.push('?');
    }
}

struct VecWriter<'a, const N: usize>(&'a mut Vec<u8, N>);

impl<const N: usize> fmt::Write for VecWriter<'_, N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0
            .extend_from_slice(s.as_bytes())
            .map_err(|_| fmt::Error)
    }
}

/// Writes items while they fit in `cap` bytes with room left for `...`.
struct Capped<'a> {
    out: &'a mut dyn fmt::Write,
    used: usize,
    cap: usize,
}

impl<'a> Capped<'a> {
    fn new(out: &'a mut dyn fmt::Write, cap: usize) -> Self {
        Self { out, used: 0, cap }
    }

    fn raw(&mut self, s: &str) -> fmt::Result {
        self.used += s.len();
        self.out.write_str(s)
    }

    /// `Ok(false)` once the list was cut.
    fn item(&mut self, s: &str) -> Result<bool, fmt::Error> {
        if self.used + s.len() + 3 > self.cap {
            self.raw("...")?;
            return Ok(false);
        }
        self.raw(s)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::consts::{PAYLOAD_TYPE_GRP_DATA, ROUTE_TYPE_FLOOD};
    use meshcore::crypto::encrypt_then_mac;
    use std::string::String as StdString;
    use std::vec;
    use std::vec::Vec as StdVec;

    const NOW: u32 = 1_750_000_000;
    const T0: u32 = 10_000;
    const PUB: DmgTarget = DmgTarget::Channel(0);
    const SECRET_CH: DmgTarget = DmgTarget::Channel(2);
    const ALICE: DmgTarget = DmgTarget::Contact([0xA1; 8]);
    const BOB: DmgTarget = DmgTarget::Contact([0xB0; 8]);
    const SELF_HASH: u8 = 0x5E;
    const DAMAGED: u8 = 7;

    struct Key {
        t: DmgTarget,
        hash: u8,
        secret: [u8; 32],
        name: &'static str,
    }

    struct Keys {
        keys: StdVec<Key>,
        damaged: Option<u8>,
    }

    impl Keys {
        fn new() -> Self {
            let k = |t, hash, s: u8, name| Key {
                t,
                hash,
                secret: [s; 32],
                name,
            };
            Self {
                keys: vec![
                    k(PUB, 0x11, 1, "public"),
                    k(SECRET_CH, 0x22, 2, "secret"),
                    k(ALICE, 0xA1, 3, "Alice"),
                    k(BOB, 0xB0, 4, "Bob"),
                ],
                damaged: Some(DAMAGED),
            }
        }
        fn get(&self, t: DmgTarget) -> &Key {
            self.keys
                .iter()
                .find(|k| k.t == t)
                .expect("test key exists")
        }
    }

    impl DmgKeys for Keys {
        fn is_self_hash(&self, hash: u8) -> bool {
            hash == SELF_HASH
        }
        fn candidates(
            &mut self,
            dm: bool,
            hash: Option<u8>,
            out: &mut Vec<DmgTarget, DMG_ALL_MAX_KEYS>,
        ) {
            for k in &self.keys {
                if k.t.is_contact() == dm && hash.is_none_or(|h| h == k.hash) {
                    let _ = out.push(k.t);
                }
            }
        }
        fn secret(&mut self, t: DmgTarget, out: &mut [u8; 32]) -> bool {
            match self.keys.iter().find(|k| k.t == t) {
                Some(k) => {
                    *out = k.secret;
                    true
                }
                None => false,
            }
        }
        fn label(&self, t: DmgTarget, out: &mut dyn fmt::Write) -> bool {
            match self.keys.iter().find(|k| k.t == t) {
                Some(k) => {
                    let mark = if t.is_contact() { "@" } else { "#" };
                    out.write_str(mark).is_ok() && out.write_str(k.name).is_ok()
                }
                None => false,
            }
        }
        fn damaged_channel(&self) -> Option<u8> {
            self.damaged
        }
    }

    fn meta(snr: i8) -> RxMeta {
        RxMeta {
            len: 0,
            snr_q4: snr,
            rssi_dbm: -100,
        }
    }

    /// Offset of the ciphertext in frames built below.
    const GRP_CT: usize = 7;
    const DM_CT: usize = 8;

    fn plaintext(ts: u32, flags: u8, text: &[u8]) -> StdVec<u8> {
        let mut pt = ts.to_le_bytes().to_vec();
        pt.push(flags);
        pt.extend_from_slice(text);
        pt
    }

    /// `header | path_len=2 | path(2) | chan | MAC | ct`.
    fn grp_raw(keys: &Keys, t: DmgTarget, pt: &[u8]) -> StdVec<u8> {
        let k = keys.get(t);
        let mut out = [0u8; 200];
        let n = encrypt_then_mac(&k.secret, &mut out, pt);
        let mut f = vec![
            (PAYLOAD_TYPE_GRP_TXT << 2) | ROUTE_TYPE_FLOOD,
            2,
            0xAA,
            0xBB,
            k.hash,
        ];
        f.extend_from_slice(&out[..n]);
        f
    }

    fn grp(keys: &Keys, t: DmgTarget, ts: u32, text: &str) -> StdVec<u8> {
        grp_raw(keys, t, &plaintext(ts, 0, text.as_bytes()))
    }

    /// `header | path_len=2 | path(2) | dest | src | MAC | ct`.
    fn dm_raw(keys: &Keys, t: DmgTarget, dest: u8, pt: &[u8]) -> StdVec<u8> {
        let k = keys.get(t);
        let mut out = [0u8; 200];
        let n = encrypt_then_mac(&k.secret, &mut out, pt);
        let mut f = vec![
            (PAYLOAD_TYPE_TXT_MSG << 2) | ROUTE_TYPE_FLOOD,
            2,
            0xAA,
            0xBB,
            dest,
            k.hash,
        ];
        f.extend_from_slice(&out[..n]);
        f
    }

    fn dm(keys: &Keys, t: DmgTarget, ts: u32, text: &str) -> StdVec<u8> {
        dm_raw(keys, t, SELF_HASH, &plaintext(ts, 0, text.as_bytes()))
    }

    fn on() -> Dmg {
        let mut d = Dmg::new();
        d.set(true, false);
        d
    }

    /// Ingests at `T0`, then steps until the hold ends; returns what was delivered.
    fn run(d: &mut Dmg, keys: &mut Keys, frames: &[StdVec<u8>]) -> StdVec<StdString> {
        for f in frames {
            d.ingest(f, meta(8), T0, NOW, keys);
        }
        drain(d, keys, T0 + DMG_HOLD_MS)
    }

    fn drain(d: &mut Dmg, keys: &mut Keys, until: u32) -> StdVec<StdString> {
        let mut out = StdVec::new();
        let mut now = T0;
        for _ in 0..200 {
            if let Some(x) = d.step(now, keys) {
                out.push(StdString::from_utf8(x.text.to_vec()).expect("delivery is UTF-8"));
            }
            match d.next_due_ms(now) {
                Some(t) if is_due(until, t) => now = if is_due(now, t) { now } else { t },
                _ => break,
            }
        }
        out
    }

    fn flip_bit(f: &mut [u8], byte: usize, bit_no: u8) {
        f[byte] ^= 1 << bit_no;
    }

    /// Deterministic xorshift64* for the random tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn fill(&mut self, b: &mut [u8]) {
            for x in b {
                *x = self.next() as u8;
            }
        }
    }

    // ---- blank state ---------------------------------------------------------------------

    #[test]
    fn blank_is_zero_and_small() {
        let d = Dmg::new();
        assert!(!d.on() && !d.all());
        assert_eq!(d.stats(), DmgStats::default());
        assert!(
            d.pending
                .iter()
                .all(|e| !e.used && e.key == 0 && e.ct == [0; DMG_MAX_CT])
        );
        assert_eq!(d.seen, [0; DMG_SEEN]);
        assert_eq!(d.next_due_ms(0), None);
        let size = core::mem::size_of::<Dmg>();
        std::println!("size_of::<Dmg>() = {size}");
        assert!(size <= 1400, "Dmg is {size} bytes");
    }

    // ---- the text check ------------------------------------------------------------------

    fn blk(s: &[u8]) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[..s.len()].copy_from_slice(s);
        b
    }

    #[test]
    fn text_block_accepts_text() {
        assert!(is_text_block(b"hello, world! ok", false));
        assert!(is_text_block(b"tab\there\nnew ok!", true));
        assert!(is_text_block(&blk(b"end of text"), true));
        // "é" = C3 A9: cut at the end of a middle block, and its tail leading the next block.
        assert!(is_text_block(b"abcdefghijklmno\xC3", false));
        assert!(is_text_block(b"\xA9bcdefghijklmnop", false));
        // A 4-byte sequence cut after its third byte, its last byte leading the next block.
        assert!(is_text_block(b"abcdefghijklm\xF0\x9F\x98", false));
        assert!(is_text_block(b"\x80\x80\x80abcdefghijklm", true));
        // One script's lead bytes (Polish ó ł ą: C3, C5, C4), with Latin-1 punctuation.
        assert!(is_text_block(
            "żółw ą «x»".as_bytes().try_into().unwrap(),
            false
        ));
        // Cyrillic with guillemets: D0, D1 and C2.
        assert!(is_text_block(
            "«При» okay!".as_bytes().try_into().unwrap(),
            false
        ));
    }

    #[test]
    fn text_block_rejects_non_text() {
        assert!(
            !is_text_block(&blk(b"short"), false),
            "NUL in a middle block"
        );
        assert!(!is_text_block(b"bell\x07ringingxxxx", false));
        assert!(!is_text_block(b"carriage\rreturns", false));
        assert!(!is_text_block(b"delete\x7fcharxxxxx", false));
        assert!(
            !is_text_block(b"\x80\x80\x80\x80bcdefghijklm", false),
            "4 leading conts"
        );
        assert!(
            !is_text_block(b"abc\xC0\x80defghijklmn", false),
            "overlong lead"
        );
        assert!(
            !is_text_block(b"abc\xE0\x80\x80efghijklmn", false),
            "overlong 3-byte"
        );
        assert!(
            !is_text_block(b"abc\xED\xA0\x80efghijklmn", false),
            "surrogate"
        );
        assert!(
            !is_text_block(b"abc\xF4\x90\x80\x80fghijklmn", false),
            "past U+10FFFF"
        );
        assert!(
            !is_text_block(b"abc\xF5\x80\x80\x80fghijklmn", false),
            "bad lead"
        );
        assert!(
            !is_text_block(b"abc\xC3xdefghijklmn", false),
            "missing continuation"
        );
        assert!(
            !is_text_block(b"abcdefghijklmno\xC3", true),
            "cut at the end of the text"
        );
        let mut b = blk(b"text");
        b[10] = 1;
        assert!(!is_text_block(&b, true), "bytes after the NUL");
        assert!(!is_text_block(&[0xFF; 16], false));
        assert!(
            !is_text_block(b"abc\xC2\x85defghijklmn", false),
            "C1 control"
        );
        // Latin (C3) beside Cyrillic (D0): lead bytes too far apart.
        assert!(!is_text_block(
            "aé и bcdefghij".as_bytes().try_into().unwrap(),
            false
        ));
    }

    #[test]
    fn dm_tail_allows_attempt_and_hint() {
        let mut b = blk(b"hi");
        b[3] = 5; // NUL at 2, attempt 5
        assert!(text_ok(&b, true, true, true));
        assert!(!text_ok(&b, true, true, false));
        b[4] = TXT_PADDING_HINT;
        assert!(text_ok(&b, true, true, true));
        b[5] = 1;
        assert!(!text_ok(&b, true, true, true));
    }

    /// The repair search leans on this rate (see the module docs): measure it.
    #[test]
    fn text_check_false_positive_rate() {
        const N: u32 = 1_000_000;
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut b = [0u8; 16];
        // (last, dm): a middle block, a group text's last block, and a DM's last block (which
        // may carry the attempt number and padding hint after its NUL).
        for (last, dm) in [(false, false), (true, false), (true, true)] {
            let mut hits = 0u32;
            for _ in 0..N {
                rng.fill(&mut b);
                if text_ok(&b, true, last, dm) {
                    hits += 1;
                }
            }
            std::println!("text check (last={last}, dm={dm}): {hits} of {N} random blocks pass");
            // < 1e-5
            assert!(
                hits * 100_000 < N,
                "{hits} of {N} random blocks read as text"
            );
        }
    }

    // ---- recovery ------------------------------------------------------------------------

    #[test]
    fn intact_frame_is_delivered_verified() {
        let mut k = Keys::new();
        let mut d = on();
        let f = grp(&k, PUB, NOW - 5, "Bob: hi");
        let out = run(&mut d, &mut k, &[f]);
        assert_eq!(out, ["dmg+ #public: Bob: hi"]);
        let s = d.stats();
        assert_eq!((s.crc, s.read, s.shown, s.fixed), (1, 1, 1, 0));
    }

    #[test]
    fn delivery_fields() {
        let mut k = Keys::new();
        let mut d = on();
        d.ingest(
            &grp(&k, PUB, NOW - 5, "Bob: hi"),
            meta(-12),
            T0,
            NOW,
            &mut k,
        );
        assert_eq!(d.step(T0, &mut k), None, "held");
        assert_eq!(d.next_due_ms(T0 + 1), Some(T0 + DMG_HOLD_MS));
        assert_eq!(d.step(T0 + DMG_HOLD_MS - 1, &mut k), None);
        let x = d.step(T0 + DMG_HOLD_MS, &mut k).expect("delivered");
        assert_eq!(
            (x.channel_idx, x.timestamp, x.snr_q4),
            (DAMAGED, NOW - 5, -12)
        );
        assert_eq!(d.next_due_ms(T0 + DMG_HOLD_MS), None);
        // Debug output carries no text.
        assert!(!std::format!("{x:?}").contains("Bob"));
    }

    const LONG: &str =
        "The quick brown fox jumps over the lazy dog; pack my box with five dozen jugs";

    #[test]
    fn each_damaged_block_becomes_a_bar() {
        let k0 = Keys::new();
        let f = grp(&k0, PUB, NOW, LONG);
        let n = (f.len() - GRP_CT) / 16;
        assert!(n >= 5);
        for blk_i in 0..n {
            let mut k = Keys::new();
            let mut d = on();
            let mut g = f.clone();
            // Three bits in one block: beyond the 2-bit repair.
            for b in [0u8, 3, 6] {
                flip_bit(&mut g, GRP_CT + blk_i * 16 + 4, b);
            }
            let out = run(&mut d, &mut k, &[g]);
            if blk_i == 0 {
                assert!(out.is_empty(), "no block 0, nothing shown");
                assert_eq!(d.stats().read, 0);
                continue;
            }
            assert_eq!(out.len(), 1, "block {blk_i}");
            let s = &out[0];
            assert!(s.starts_with("dmg #public: The quick"), "{s}");
            assert_eq!(s.matches(DMG_BAR).count(), 1, "{s}");
            // The text around the bar is the original.
            let body = s.strip_prefix("dmg #public: ").expect("prefix");
            let (a, b) = body.split_once(DMG_BAR).expect("bar");
            assert!(LONG.starts_with(a) && LONG.ends_with(b), "{s}");
            // Block i holds text bytes 16i-5 .. 16i+11.
            let covered = LONG.len().min(16 * blk_i + 11) - (16 * blk_i - 5);
            assert_eq!(a.len() + b.len(), LONG.len() - covered, "{s}");
        }
    }

    #[test]
    fn damaged_mac_is_unverified() {
        let mut k = Keys::new();
        let mut d = on();
        let mut f = grp(&k, PUB, NOW, "Bob: hi");
        flip_bit(&mut f, GRP_CT - 2, 0);
        assert_eq!(run(&mut d, &mut k, &[f]), ["dmg #public: Bob: hi"]);
    }

    #[test]
    fn damaged_path_byte_is_harmless_and_header_damage_fails_safe() {
        let mut k = Keys::new();
        let mut d = on();
        let mut f = grp(&k, PUB, NOW, "Bob: hi");
        f[2] ^= 0x10; // a path byte
        assert_eq!(run(&mut d, &mut k, &[f]), ["dmg+ #public: Bob: hi"]);

        let base = grp(&k, PUB, NOW + 1, "Bob: hi");
        // Payload type, path length, channel hash: nothing shown.
        for (byte, b) in [(0usize, 2u8), (1, 0), (1, 2), (4, 0)] {
            let mut d = on();
            let mut f = base.clone();
            flip_bit(&mut f, byte, b);
            assert!(run(&mut d, &mut k, &[f]).is_empty(), "byte {byte} bit {b}");
        }
    }

    #[test]
    fn one_and_two_bit_repair() {
        for bits in [&[13u16][..], &[13, 100], &[0, 127]] {
            let mut k = Keys::new();
            let mut d = on();
            let mut f = grp(&k, PUB, NOW, LONG);
            for &b in bits {
                flip_bit(&mut f, GRP_CT + 32 + usize::from(b / 8), (b % 8) as u8);
            }
            let out = run(&mut d, &mut k, &[f]);
            assert_eq!(out, [std::format!("dmg+ #public: {LONG}")], "{bits:?}");
            assert_eq!(d.stats().fixed, 1);
        }
    }

    #[test]
    fn repair_in_the_last_block_and_for_a_dm() {
        let mut k = Keys::new();
        let mut d = on();
        let mut f = dm(&k, ALICE, NOW, "see you at the north gate at nine");
        let last = f.len() - 3;
        flip_bit(&mut f, last, 1);
        let out = run(&mut d, &mut k, &[f]);
        assert_eq!(out, ["dmg+ @Alice: see you at the north gate at nine"]);
    }

    #[test]
    fn repair_stops_after_the_full_search() {
        let mut k = Keys::new();
        let mut d = on();
        let mut f = grp(&k, PUB, NOW, LONG);
        for b in [1u8, 4, 7] {
            flip_bit(&mut f, GRP_CT + 40, b);
        }
        d.ingest(&f, meta(0), T0, NOW, &mut k);
        let chunks = DMG_REPAIR_MAX.div_ceil(DMG_REPAIR_CHUNK);
        let per = u16::from(REPAIR_CHUNKS_PER_WINDOW);
        let mut now = T0;
        for i in 0..chunks {
            // The budget allows `per` chunks a window; then the next window is due.
            if i > 0 && i % per == 0 {
                assert_eq!(
                    d.next_due_ms(now),
                    Some(now + REPAIR_WINDOW_MS),
                    "chunk {i}"
                );
                assert_eq!(d.step(now, &mut k), None);
                assert_eq!(d.pending[0].repair, i * DMG_REPAIR_CHUNK, "budget spent");
                now += REPAIR_WINDOW_MS;
            }
            assert_eq!(d.next_due_ms(now), Some(now), "chunk {i} still due");
            assert_eq!(d.pending[0].repair, i * DMG_REPAIR_CHUNK);
            assert_eq!(d.step(now, &mut k), None);
        }
        assert!(now < T0 + DMG_HOLD_MS, "the search ends within the hold");
        assert_eq!(d.pending[0].repair, DMG_REPAIR_MAX);
        assert!(d.pending[0].mac_checks <= DMG_MAC_MAX);
        assert_eq!(d.next_due_ms(now), Some(T0 + DMG_HOLD_MS), "no more work");
        assert_eq!(d.stats().fixed, 0);
        let out = drain(&mut d, &mut k, T0 + DMG_HOLD_MS);
        assert_eq!(out.len(), 1);
        assert!(out[0].starts_with("dmg #public: ") && out[0].contains(DMG_BAR));
    }

    #[test]
    fn repair_respects_the_mac_cap() {
        let mut k = Keys::new();
        let mut d = on();
        let mut f = grp(&k, PUB, NOW, LONG);
        flip_bit(&mut f, GRP_CT + 40, 2);
        d.ingest(&f, meta(0), T0, NOW, &mut k);
        d.pending[0].mac_checks = DMG_MAC_MAX;
        assert!(!d.pending[0].needs_repair());
        let out = drain(&mut d, &mut k, T0 + DMG_HOLD_MS);
        assert_eq!(d.stats().fixed, 0, "the cap blocks the MAC check");
        assert!(out[0].contains(DMG_BAR));

        // One below the cap: the true candidate gets the last check.
        let mut d = on();
        d.ingest(&f, meta(0), T0, NOW, &mut k);
        d.pending[0].mac_checks = DMG_MAC_MAX - 1;
        let out = drain(&mut d, &mut k, T0 + DMG_HOLD_MS);
        assert_eq!(d.stats().fixed, 1);
        assert!(out[0].starts_with("dmg+ "));
    }

    #[test]
    fn flip_order_covers_every_pair_once() {
        let mut seen = std::collections::HashSet::new();
        for c in 0..DMG_REPAIR_MAX {
            let (a, b) = flips(c);
            assert!(a < 128 && b.is_none_or(|b| b > a && b < 128), "{c}");
            assert!(seen.insert((a, b)), "{c} repeats");
        }
        assert_eq!(seen.len(), 128 + 128 * 127 / 2);
        assert_eq!(flips(DMG_REPAIR_MAX), (0, None));
        assert_eq!(flips(u16::MAX), (0, None));
    }

    #[test]
    fn copies_with_complementary_damage_merge() {
        let mut k = Keys::new();
        let mut d = on();
        let f = grp(&k, PUB, NOW, LONG);
        let mut a = f.clone();
        let mut b = f.clone();
        for x in [0u8, 3, 6] {
            flip_bit(&mut a, GRP_CT + 16 + 2, x); // block 1
            flip_bit(&mut b, GRP_CT + 48 + 2, x); // block 3
        }
        d.ingest(&a, meta(-4), T0, NOW, &mut k);
        d.ingest(&b, meta(12), T0 + 100, NOW, &mut k);
        assert_eq!(d.stats().merged, 1);
        let x = drain_one(&mut d, &mut k);
        assert_eq!(x.snr_q4, 12, "best SNR");
        assert_eq!(
            x.text.as_slice(),
            std::format!("dmg+ #public: {LONG}").as_bytes()
        );
    }

    fn drain_one(d: &mut Dmg, k: &mut Keys) -> DmgDelivery {
        let mut now = T0;
        for _ in 0..100 {
            if let Some(x) = d.step(now, k) {
                return x;
            }
            now = d.next_due_ms(now).expect("work left");
        }
        panic!("nothing delivered");
    }

    #[test]
    fn copy_without_block0_joins_but_never_opens() {
        let mut k = Keys::new();
        let f = grp(&k, PUB, NOW, LONG);
        let mut no0 = f.clone();
        for x in [0u8, 3, 6] {
            flip_bit(&mut no0, GRP_CT + 2, x);
        }
        // Alone: nothing.
        let mut d = on();
        assert!(run(&mut d, &mut k, std::slice::from_ref(&no0)).is_empty());
        assert_eq!(d.stats().read, 0);
        assert_eq!(d.from_unknown, 1);

        // After a copy with block 0 but a bad block 2: fills it.
        let mut d = on();
        let mut with0 = f.clone();
        for x in [0u8, 3, 6] {
            flip_bit(&mut with0, GRP_CT + 32 + 2, x);
        }
        d.ingest(&with0, meta(0), T0, NOW, &mut k);
        d.ingest(&no0, meta(0), T0, NOW, &mut k);
        assert_eq!(d.stats().merged, 1);
        assert_eq!(d.stats().read, 2);
        let out = drain(&mut d, &mut k, T0 + DMG_HOLD_MS);
        assert_eq!(out, [std::format!("dmg+ #public: {LONG}")]);
    }

    #[test]
    fn retries_with_other_attempt_bits_merge() {
        let mut k = Keys::new();
        let mut d = on();
        let text = b"retry this message please, it is long";
        let mut a = dm_raw(&k, ALICE, SELF_HASH, &plaintext(NOW, 0, text));
        let mut b = dm_raw(&k, ALICE, SELF_HASH, &plaintext(NOW, 1, text));
        for x in [0u8, 3, 6] {
            flip_bit(&mut a, DM_CT + 16 + 1, x);
            flip_bit(&mut b, DM_CT + 32 + 1, x);
        }
        let out = run(&mut d, &mut k, &[a, b]);
        assert_eq!(d.stats().merged, 1);
        assert_eq!(out.len(), 1);
        assert!(
            out[0].ends_with("retry this message please, it is long"),
            "{}",
            out[0]
        );
    }

    #[test]
    fn intact_copy_hides_before_and_after() {
        let mut k = Keys::new();
        let f = grp(&k, PUB, NOW, "Bob: hello there");
        // Before.
        let mut d = on();
        d.note_intact(PUB, NOW, b"Bob: hello there");
        assert!(run(&mut d, &mut k, std::slice::from_ref(&f)).is_empty());
        assert_eq!(d.stats().hidden, 1);
        // After.
        let mut d = on();
        d.ingest(&f, meta(0), T0, NOW, &mut k);
        d.note_intact(PUB, NOW, b"Bob: hello there");
        assert_eq!(d.next_due_ms(T0), None);
        assert!(drain(&mut d, &mut k, T0 + DMG_HOLD_MS).is_empty());
        assert_eq!(d.stats().hidden, 1);
        // A DM with the attempt bits set still matches its intact copy.
        let mut d = on();
        let g = dm_raw(&k, BOB, SELF_HASH, &plaintext(NOW, 2, b"yo"));
        d.note_intact(BOB, NOW, b"yo");
        assert!(run(&mut d, &mut k, &[g]).is_empty());
        assert_eq!(d.stats().hidden, 1);
        // Another text, another channel, or off: not hidden.
        let mut d = on();
        // The key covers the first 11 text bytes.
        d.note_intact(PUB, NOW, b"Bob: hellO there");
        d.note_intact(SECRET_CH, NOW, b"Bob: hello there");
        assert_eq!(run(&mut d, &mut k, std::slice::from_ref(&f)).len(), 1);
    }

    #[test]
    fn a_shown_message_is_not_shown_again() {
        let mut k = Keys::new();
        let mut d = on();
        let f = grp(&k, PUB, NOW, "Bob: once");
        assert_eq!(run(&mut d, &mut k, std::slice::from_ref(&f)).len(), 1);
        assert!(run(&mut d, &mut k, &[f]).is_empty());
        assert_eq!(d.stats().hidden, 1);
    }

    #[test]
    fn timestamp_window() {
        let mut k = Keys::new();
        let cases = [
            (NOW, NOW - 24 * 3600, true),
            (NOW, NOW - 24 * 3600 - 1, false),
            (NOW, NOW + 3600, true),
            (NOW, NOW + 3601, false),
            // Clock not set: nothing is read, whatever the timestamp.
            (5_000, 5_000, false),
            (5_000, EPOCH_2024, false),
            (5_000, NOW, false),
            (EPOCH_2024 - 1, EPOCH_2024 - 1, false),
            (EPOCH_2024, EPOCH_2024, true),
        ];
        for (rtc, ts, ok) in cases {
            let mut d = on();
            d.ingest(&grp(&k, PUB, ts, "Bob: hi"), meta(0), T0, rtc, &mut k);
            assert_eq!(d.stats().read == 1, ok, "rtc {rtc} ts {ts}");
            assert_eq!(d.stats().crc, 1);
            assert_eq!(d.from_unknown, u32::from(!ok), "counted as ?");
        }
    }

    #[test]
    fn dm_at_or_before_the_last_intact_one_is_refused() {
        let mut k = Keys::new();
        let mut d = on();
        d.note_intact(ALICE, NOW - 10, b"newest intact");
        for (ts, shown) in [(NOW - 20, false), (NOW - 10, false), (NOW - 9, true)] {
            let f = dm(&k, ALICE, ts, "an older message");
            let out = run(&mut d, &mut k, &[f]);
            assert_eq!(out.len() == 1, shown, "ts {ts}");
        }
        assert_eq!(d.stats().hidden, 2);
        // Another contact and channels are unaffected.
        let f = dm(&k, BOB, NOW - 5, "hi bob");
        assert_eq!(run(&mut d, &mut k, &[f]).len(), 1);
        d.note_intact(PUB, NOW, b"Bob: later");
        let f = grp(&k, PUB, NOW - 5, "Bob: x");
        assert_eq!(run(&mut d, &mut k, &[f]).len(), 1);
        // The newest timestamp is kept, and the table is bounded.
        d.note_intact(ALICE, NOW - 100, b"late arrival");
        assert_eq!(d.last_ts(&[0xA1; 8]), Some(NOW - 10));
        for i in 0..2 * LAST_TS as u8 {
            d.note_intact(DmgTarget::Contact([i; 8]), NOW, b"x");
        }
        assert!(d.last.iter().all(|l| l.used));
        assert_eq!(d.last_ts(&[0xA1; 8]), None, "oldest slot reused");
    }

    #[test]
    fn repair_budget_is_shared_by_all_held_messages() {
        let mut k = Keys::new();
        let mut d = on();
        for (i, text) in [
            "Bob: first message here, long",
            "Bob: second one is here too",
        ]
        .iter()
        .enumerate()
        {
            let mut f = grp(&k, PUB, NOW + i as u32, text);
            for b in [1u8, 4, 7] {
                flip_bit(&mut f, GRP_CT + 16 + 3, b);
            }
            d.ingest(&f, meta(0), T0, NOW, &mut k);
        }
        let mut chunks = 0;
        for _ in 0..20 {
            let before: u16 = d.pending.iter().map(|e| e.repair / DMG_REPAIR_CHUNK).sum();
            let _ = d.step(T0 + 500, &mut k);
            let after: u16 = d.pending.iter().map(|e| e.repair / DMG_REPAIR_CHUNK).sum();
            chunks += after - before;
        }
        assert_eq!(chunks, u16::from(REPAIR_CHUNKS_PER_WINDOW));
        assert_eq!(d.next_due_ms(T0 + 500), Some(T0 + 500 + REPAIR_WINDOW_MS));
    }

    #[test]
    fn no_damaged_channel_means_no_repair() {
        let mut k = Keys::new();
        k.damaged = None;
        let mut d = on();
        let mut f = grp(&k, PUB, NOW, LONG);
        flip_bit(&mut f, GRP_CT + 40, 2);
        d.ingest(&f, meta(0), T0, NOW, &mut k);
        assert_eq!(d.next_due_ms(T0), Some(T0 + DMG_HOLD_MS), "no repair work");
        assert_eq!(d.step(T0, &mut k), None);
        assert_eq!(d.pending[0].repair, 0);
        assert!(drain(&mut d, &mut k, T0 + DMG_HOLD_MS).is_empty());
        assert_eq!((d.stats().fixed, d.stats().shown), (0, 0));
    }

    #[test]
    fn merge_keeps_the_search_unless_the_bad_block_changes() {
        let mut k = Keys::new();
        let mut d = on();
        let f = grp(&k, PUB, NOW, LONG);
        let damage = |blocks: &[usize]| {
            let mut g = f.clone();
            for &b in blocks {
                for x in [1u8, 4, 7] {
                    flip_bit(&mut g, GRP_CT + 16 * b + 3, x);
                }
            }
            g
        };
        d.ingest(&damage(&[2]), meta(0), T0, NOW, &mut k);
        let _ = d.step(T0, &mut k);
        assert_eq!(d.pending[0].repair, DMG_REPAIR_CHUNK);
        // Same bad block, nothing new: the search keeps its place.
        d.ingest(&damage(&[2]), meta(0), T0, NOW, &mut k);
        assert_eq!(d.pending[0].repair, DMG_REPAIR_CHUNK);
        // A copy bad in blocks 2 and 3 adds nothing either.
        d.ingest(&damage(&[2, 3]), meta(0), T0, NOW, &mut k);
        assert_eq!(d.pending[0].repair, DMG_REPAIR_CHUNK);
        // A copy that fills block 2: no bad block left, so nothing to search.
        d.ingest(&damage(&[4]), meta(0), T0, NOW, &mut k);
        assert!(d.pending[0].all_good());
        assert_eq!(d.stats().merged, 3);

        // A new entry bad in 2 and 3; a copy bad only in 3 leaves block 3 as the one bad
        // block: the search starts.
        let mut d = on();
        d.ingest(&damage(&[2, 3]), meta(0), T0, NOW, &mut k);
        assert!(!d.pending[0].needs_repair());
        d.ingest(&damage(&[3]), meta(0), T0, NOW, &mut k);
        assert_eq!(d.pending[0].single_bad(), Some(3));
        assert_eq!(d.pending[0].repair, 0);
    }

    #[test]
    fn only_plain_text_is_recovered() {
        let mut k = Keys::new();
        // DM text types other than plain, and group flags other than 0.
        for flags in [1u8 << 2, 2 << 2, 3 << 2, 0xFC] {
            let mut d = on();
            let f = dm_raw(&k, ALICE, SELF_HASH, &plaintext(NOW, flags, b"reboot now"));
            assert!(run(&mut d, &mut k, &[f]).is_empty(), "dm flags {flags}");
        }
        for flags in [1u8, 3, 4] {
            let mut d = on();
            let f = grp_raw(&k, PUB, &plaintext(NOW, flags, b"Bob: hi"));
            assert!(run(&mut d, &mut k, &[f]).is_empty(), "grp flags {flags}");
        }
        // Empty text.
        let mut d = on();
        let f = grp(&k, PUB, NOW, "");
        assert!(run(&mut d, &mut k, &[f]).is_empty());
        // GRP_DATA and a payload version other than 1.
        let mut f = grp(&k, PUB, NOW, "Bob: hi");
        f[0] = (PAYLOAD_TYPE_GRP_DATA << 2) | ROUTE_TYPE_FLOOD;
        let mut d = on();
        assert!(run(&mut d, &mut k, &[f]).is_empty());
        let mut f = grp(&k, PUB, NOW, "Bob: hi");
        f[0] |= 1 << 6;
        let mut d = on();
        assert!(run(&mut d, &mut k, &[f]).is_empty());
        // A DM for someone else.
        let mut d = on();
        let f = dm_raw(&k, ALICE, 0x01, &plaintext(NOW, 0, b"not yours"));
        assert!(run(&mut d, &mut k, std::slice::from_ref(&f)).is_empty());
        assert_eq!(d.from_unknown, 1);
        // ...unless dmg.all.
        let mut d = Dmg::new();
        d.set(true, true);
        assert_eq!(run(&mut d, &mut k, &[f]), ["dmg+ @Alice: not yours"]);
    }

    #[test]
    fn dmg_all_tries_keys_whose_hash_does_not_match() {
        let mut k = Keys::new();
        let mut f = grp(&k, SECRET_CH, NOW, "Carol: meet");
        f[4] ^= 0x40; // damaged channel hash
        let mut d = on();
        assert!(run(&mut d, &mut k, std::slice::from_ref(&f)).is_empty());
        let mut d = Dmg::new();
        d.set(true, true);
        assert!(d.all());
        // The hash byte is not under the MAC, so the MAC still matches.
        assert_eq!(run(&mut d, &mut k, &[f]), ["dmg+ #secret: Carol: meet"]);
    }

    #[test]
    fn bad_ciphertext_lengths_count_as_unknown() {
        let mut k = Keys::new();
        let f = grp(&k, PUB, NOW, "Bob: hi");
        for cut in [1usize, 15, 16] {
            let mut d = on();
            d.ingest(&f[..f.len() - cut], meta(0), T0, NOW, &mut k);
            assert_eq!(d.from_unknown, 1, "cut {cut}");
        }
        // 12 blocks: over the limit.
        let mut d = on();
        let mut g = f[..GRP_CT].to_vec();
        g.extend_from_slice(&[0x41; 192]);
        d.ingest(&g, meta(0), T0, NOW, &mut k);
        assert_eq!((d.stats().crc, d.from_unknown), (1, 1));
    }

    /// Only a payload whose length is a V1 envelope is taken apart; every other length (a v2
    /// envelope with the `crypto-v2` feature, or no envelope at all) is refused before any
    /// block is decrypted.
    #[test]
    fn only_v1_envelopes_are_parsed() {
        let k = Keys::new();
        for n in 0..=MAX_PACKET_PAYLOAD - 1 {
            for dm in [false, true] {
                let mut f = if dm {
                    vec![
                        (PAYLOAD_TYPE_TXT_MSG << 2) | ROUTE_TYPE_FLOOD,
                        0,
                        SELF_HASH,
                        0xA1,
                    ]
                } else {
                    vec![(PAYLOAD_TYPE_GRP_TXT << 2) | ROUTE_TYPE_FLOOD, 0, 0x11]
                };
                f.extend(core::iter::repeat_n(0x41, n));
                let mut pkt = Packet::new();
                if pkt.read_from(&f).is_err() {
                    continue;
                }
                let parsed = Frame::parse(&pkt, false, &k).is_some();
                let v1 = classify(n) == Some(Envelope::V1) && n - CIPHER_MAC_SIZE <= DMG_MAX_CT;
                assert_eq!(parsed, v1, "dm {dm}, envelope of {n} bytes");
            }
        }
    }

    /// A real v2 envelope, damaged or not, is never repaired.
    #[cfg(feature = "crypto-v2")]
    #[test]
    fn v2_envelopes_are_skipped() {
        use meshcore::envelope::{KeyCtx, KeyRole, seal};
        let mut k = Keys::new();
        let secret = k.get(PUB).secret;
        for len in [1usize, 5, 14, 15, 16, 17, 31, 32, 40, 100] {
            let pt = plaintext(NOW, 0, &vec![b'a'; len]);
            let mut out = [0u8; 200];
            let mut key = KeyCtx::new(&secret, KeyRole::Channel);
            let ad: [&[u8]; 2] = [&[PAYLOAD_TYPE_GRP_TXT], &[0x11]];
            let n = seal(Envelope::V2Siv, &mut key, &ad, &mut out, &pt).expect("seal");
            assert_eq!(classify(n), Some(Envelope::V2Siv));
            let mut f = vec![
                (PAYLOAD_TYPE_GRP_TXT << 2) | ROUTE_TYPE_FLOOD,
                2,
                0xAA,
                0xBB,
                0x11,
            ];
            f.extend_from_slice(&out[..n]);
            let mut pkt = Packet::new();
            pkt.read_from(&f).expect("parses");
            assert!(Frame::parse(&pkt, false, &k).is_none(), "{len}");
            let mut d = on();
            d.ingest(&f, meta(0), T0, NOW, &mut k);
            assert_eq!(d.from_unknown, 1, "{len}");
        }
    }

    #[test]
    fn rate_limit() {
        let mut k = Keys::new();
        let mut d = on();
        let mut shown = 0;
        for i in 0..7u32 {
            let f = grp(&k, PUB, NOW + i, "Bob: spam");
            d.ingest(&f, meta(0), T0, NOW, &mut k);
            shown += drain(&mut d, &mut k, T0 + DMG_HOLD_MS).len();
        }
        assert_eq!(shown, usize::from(DMG_SHOW_PER_MIN));
        assert_eq!(d.stats().dropped, 1);
        // A minute later the window opens again.
        let later = T0 + DMG_HOLD_MS + RATE_WINDOW_MS;
        d.ingest(
            &grp(&k, PUB, NOW + 100, "Bob: ok"),
            meta(0),
            later,
            NOW,
            &mut k,
        );
        assert!(d.step(later + DMG_HOLD_MS, &mut k).is_some());
    }

    #[test]
    fn utf8_cut_at_a_bar_is_trimmed() {
        let mut k = Keys::new();
        let mut d = on();
        // Block 0 holds text bytes 0..11 and block 1 bytes 11..27, so é (C3 A9) at 10..12
        // crosses blocks 0 and 1, and € (E2 82 AC) at 26..29 crosses blocks 1 and 2.
        let text = "Bob: abcdeé0123456789abcd€xyz and more";
        assert_eq!(&text.as_bytes()[10..12], "é".as_bytes());
        assert_eq!(&text.as_bytes()[26..29], "€".as_bytes());
        let mut f = grp(&k, PUB, NOW, text);
        for x in [0u8, 3, 6] {
            flip_bit(&mut f, GRP_CT + 16 + 8, x); // block 1
        }
        let out = run(&mut d, &mut k, &[f]);
        assert_eq!(out.len(), 1);
        // Both cut code points are gone; the rest is intact.
        assert_eq!(
            out[0],
            std::format!("dmg #public: Bob: abcde{DMG_BAR}xyz and more")
        );
    }

    #[test]
    fn no_damaged_channel_or_lost_label_logs_only() {
        let mut k = Keys::new();
        k.damaged = None;
        let mut d = on();
        let f = grp(&k, PUB, NOW, "Bob: hi");
        assert!(run(&mut d, &mut k, &[f]).is_empty());
        assert_eq!(d.stats().shown, 0);
        let mut s = StdString::new();
        d.write_log(&mut s, &k, T0 + DMG_HOLD_MS + 12_000, 200)
            .unwrap();
        assert_eq!(s, "> 12s #public 1/1 dmg+");

        // The channel is removed during the hold.
        let mut k = Keys::new();
        let mut d = on();
        d.ingest(&grp(&k, PUB, NOW, "Bob: hi"), meta(0), T0, NOW, &mut k);
        k.keys.retain(|x| x.t != PUB);
        assert!(drain(&mut d, &mut k, T0 + DMG_HOLD_MS).is_empty());
        assert_eq!(d.stats().shown, 0);
    }

    #[test]
    fn full_table_delivers_the_oldest_early() {
        let mut k = Keys::new();
        let mut d = on();
        for i in 0..=DMG_PENDING as u32 {
            let f = grp(&k, PUB, NOW + i, "Bob: one of many");
            d.ingest(&f, meta(0), T0 + i, NOW, &mut k);
        }
        assert_eq!(
            d.next_due_ms(T0 + 10),
            Some(T0 + 10),
            "the early one is ready"
        );
        let x = d.step(T0 + 10, &mut k).expect("early delivery");
        assert_eq!(x.timestamp, NOW, "the oldest");
        let rest = drain(&mut d, &mut k, T0 + 10 + DMG_HOLD_MS);
        assert_eq!(rest.len(), DMG_PENDING);
        assert_eq!(d.stats().shown, DMG_PENDING as u32 + 1);
    }

    #[test]
    fn off_drops_and_ignores_reset_clears() {
        let mut k = Keys::new();
        let mut d = on();
        let f = grp(&k, PUB, NOW, "Bob: hi");
        d.ingest(&f, meta(0), T0, NOW, &mut k);
        d.set(false, true);
        assert!(!d.on() && d.all());
        assert_eq!(d.next_due_ms(T0), None);
        assert_eq!(d.step(T0 + DMG_HOLD_MS, &mut k), None);
        d.ingest(&f, meta(0), T0, NOW, &mut k);
        assert_eq!(d.stats().crc, 1, "off ignores frames");
        d.set(true, false);
        assert!(d.pending.iter().all(|e| !e.used));
        assert_eq!(run(&mut d, &mut k, std::slice::from_ref(&f)).len(), 1);
        // Reset wipes what is held.
        d.ingest(&grp(&k, PUB, NOW, "Bob: held"), meta(0), T0, NOW, &mut k);
        assert!(d.pending.iter().any(|e| e.used));
        d.reset();
        assert!(d.pending.iter().all(|e| !e.used && e.ct == [0; DMG_MAX_CT]));
        assert!(!d.ready.used && d.ready.text == [0; DMG_TEXT_MAX]);
        assert!(d.on());
        assert_eq!(d.stats(), DmgStats::default());
        assert_eq!(d.seen, [0; DMG_SEEN]);
        assert!(d.log.iter().all(|l| !l.used) && d.from.iter().all(|x| !x.used));
        assert_eq!(run(&mut d, &mut k, &[f]).len(), 1, "seen ring cleared");
    }

    #[test]
    fn replies() {
        let mut k = Keys::new();
        let mut d = Dmg::new();
        let mut s = StdString::new();
        d.write_status(&mut s, &k).unwrap();
        assert_eq!(s, "> off");
        d.set(true, false);
        for (w, want) in [(0, "> none"), (1, "> none")] {
            let mut s = StdString::new();
            if w == 0 {
                d.write_from(&mut s, &k, 100).unwrap();
            } else {
                d.write_log(&mut s, &k, 0, 100).unwrap();
            }
            assert_eq!(s, want);
        }
        let mut damaged = dm(&k, ALICE, NOW, "this is a fairly long message, ok");
        for x in [0u8, 3, 6] {
            flip_bit(&mut damaged, DM_CT + 16 + 1, x);
        }
        d.ingest(&grp(&k, PUB, NOW, "Bob: hi"), meta(0), T0, NOW, &mut k);
        d.ingest(&grp(&k, PUB, NOW, "Bob: hi"), meta(0), T0, NOW, &mut k);
        d.ingest(&damaged, meta(0), T0, NOW, &mut k);
        d.ingest(&[1, 2, 3], meta(0), T0, NOW, &mut k);
        drain(&mut d, &mut k, T0 + DMG_HOLD_MS);

        let mut s = StdString::new();
        d.write_status(&mut s, &k).unwrap();
        assert_eq!(
            s,
            "> on all=off chan=7 crc=4 read=3 shown=2 fixed=0 hidden=0 merged=1 dropped=0 \
             unfinished=0"
        );
        let mut s = StdString::new();
        d.write_from(&mut s, &k, 100).unwrap();
        assert_eq!(s, "> #public=2 @Alice=1 ?=1");
        let mut s = StdString::new();
        d.write_from(&mut s, &k, 16).unwrap();
        assert_eq!(s, "> #public=2...");
        assert!(s.len() <= 16);

        let mut s = StdString::new();
        d.write_log(&mut s, &k, T0 + DMG_HOLD_MS + 40_000, 100)
            .unwrap();
        assert_eq!(s, "> 40s @Alice 2/3 dmg, 40s #public 1/1 dmg+");
        let mut s = StdString::new();
        d.write_log(&mut s, &k, T0 + DMG_HOLD_MS, 24).unwrap();
        assert_eq!(s, "> 0s @Alice 2/3 dmg...");

        // A target that is gone prints as `?`; no text ever appears.
        k.keys.retain(|x| x.t != ALICE);
        let mut s = StdString::new();
        d.write_log(&mut s, &k, T0 + DMG_HOLD_MS, 200).unwrap();
        assert!(s.starts_with("> 0s ? 2/3 dmg"), "{s}");
        assert!(!s.contains("hi") && !s.contains("long"));

        let mut s = StdString::new();
        d.set(true, true);
        k.damaged = None;
        d.write_status(&mut s, &k).unwrap();
        assert!(s.starts_with("> on all=on chan=none crc=4"), "{s}");
    }

    #[test]
    fn long_text_and_label_fit_the_delivery() {
        let mut k = Keys::new();
        k.keys[0].name = "a-channel-name-that-is-rather-long-indeed";
        let text: StdString = core::iter::repeat_n('é', 80).collect();
        let mut d = on();
        let f = grp(&k, PUB, NOW, &text);
        let out = run(&mut d, &mut k, &[f]);
        assert_eq!(out.len(), 1);
        assert!(out[0].len() <= DMG_TEXT_MAX);
        assert!(out[0].ends_with('é'));
    }

    /// An 11-block message of 2- and 3-byte characters: the delivery is cut at a character
    /// boundary to fit the app frame, so encoding it (either layout) never cuts it again.
    #[test]
    fn eleven_block_non_ascii_text_fits_the_app_frame() {
        use meshcore::companion::ChannelMsg;
        let text: StdString = "ж€".repeat(34); // 170 bytes: 5 + 170 fills 11 blocks
        for damage in [None, Some(5usize)] {
            let mut k = Keys::new();
            let mut d = on();
            let mut f = grp(&k, PUB, NOW, &text);
            assert_eq!((f.len() - GRP_CT) / 16, 11);
            if let Some(b) = damage {
                for bit_no in [1u8, 4, 7] {
                    flip_bit(&mut f, GRP_CT + b * 16 + 3, bit_no);
                }
            }
            d.ingest(&f, meta(0), T0, NOW, &mut k);
            let x = drain_one(&mut d, &mut k);
            assert!(x.text.len() <= DMG_TEXT_MAX);
            let shown = core::str::from_utf8(&x.text).expect("delivery is UTF-8");
            assert!(shown.starts_with("dmg"));
            assert_eq!(shown.contains(DMG_BAR), damage.is_some());
            assert!(
                shown.len() > DMG_TEXT_MAX - 3,
                "filled to the last whole character"
            );
            for v3 in [true, false] {
                let msg = ChannelMsg {
                    v3,
                    snr_x4: x.snr_q4,
                    channel_idx: x.channel_idx,
                    path_len: 0xFF,
                    txt_type: TXT_TYPE_PLAIN,
                    timestamp: x.timestamp,
                    text: &x.text,
                };
                let mut frame = [0u8; MAX_FRAME_SIZE];
                let n = msg.encode(&mut frame).expect("fits");
                let back = ChannelMsg::decode(&frame[..n]).expect("decodes");
                assert_eq!(back.text, &x.text[..], "v3={v3}: not cut by the frame");
            }
        }
    }

    #[test]
    fn a_delivery_not_queued_counts_as_dropped() {
        let mut k = Keys::new();
        let mut d = on();
        let f = grp(&k, PUB, NOW, "Bob: hi");
        assert_eq!(run(&mut d, &mut k, &[f]).len(), 1);
        assert_eq!((d.stats().shown, d.stats().dropped), (1, 0));
        d.note_not_shown();
        assert_eq!((d.stats().shown, d.stats().dropped), (0, 1));
    }

    /// Steps from `T0` as the role would (at each `next_due_ms`) until `until`; returns each
    /// delivery with its time.
    fn timed(d: &mut Dmg, k: &mut Keys, until: u32) -> StdVec<(u32, StdString)> {
        let mut out = StdVec::new();
        let mut now = T0;
        for _ in 0..1000 {
            if let Some(x) = d.step(now, k) {
                let t = StdString::from_utf8(x.text.to_vec()).expect("UTF-8");
                out.push((now, t));
                continue;
            }
            match d.next_due_ms(now) {
                Some(t) if is_due(until, t) => now = if is_due(now, t) { now } else { t },
                _ => break,
            }
        }
        out
    }

    /// A message whose search starts late (another one used the budget first) is held past
    /// `DMG_HOLD_MS` until its search finds the fix; one whose search cannot finish by
    /// `DMG_HOLD_MAX_MS` is delivered then and counted as unfinished.
    #[test]
    fn a_running_search_extends_the_hold_up_to_the_cap() {
        let mut k = Keys::new();
        let mut d = on();
        let texts = [
            "Bob: first message here, long",
            "Bob: second one is here too!",
            "Bob: and a third one as well",
        ];
        for (i, text) in texts.iter().enumerate() {
            let mut f = grp(&k, PUB, NOW + i as u32, text);
            if i == 1 {
                // Two bits near the end of the candidate order: found late in its search.
                flip_bit(&mut f, GRP_CT + 16 + 14, 7);
                flip_bit(&mut f, GRP_CT + 16 + 15, 7);
            } else {
                // Three bits: no repair, the whole search runs.
                for b in [1u8, 4, 7] {
                    flip_bit(&mut f, GRP_CT + 16 + 3, b);
                }
            }
            d.ingest(&f, meta(0), T0, NOW, &mut k);
        }
        let out = timed(&mut d, &mut k, T0 + 2 * DMG_HOLD_MAX_MS);
        assert_eq!(out.len(), 3, "{out:?}");
        // The first search ends within the hold: delivered at its end, unrepaired.
        assert_eq!(out[0].0, T0 + DMG_HOLD_MS);
        assert!(
            out[0].1.starts_with("dmg #public: Bob: first"),
            "{}",
            out[0].1
        );
        // The second is fixed after the 8 s hold, inside the extended one.
        assert!(out[1].0 > T0 + DMG_HOLD_MS && out[1].0 < T0 + DMG_HOLD_MAX_MS);
        assert_eq!(out[1].1, std::format!("dmg+ #public: {}", texts[1]));
        // The third runs out of time at the cap.
        assert_eq!(out[2].0, T0 + DMG_HOLD_MAX_MS);
        assert!(
            out[2].1.starts_with("dmg #public: Bob: and"),
            "{}",
            out[2].1
        );
        let st = d.stats();
        assert_eq!((st.shown, st.fixed, st.unfinished), (3, 1, 1));
    }

    /// A copy whose MAC was damaged takes the MAC of a later copy of the same transmission,
    /// in either order.
    #[test]
    fn a_later_copy_supplies_a_damaged_mac() {
        for mac_first in [true, false] {
            let mut k = Keys::new();
            let mut d = on();
            let intact = grp(&k, PUB, NOW, LONG);
            let mut bad_mac = intact.clone();
            bad_mac[GRP_CT - 2] ^= 0x40;
            let mut bad_block = intact.clone();
            for b in [1u8, 4, 7] {
                flip_bit(&mut bad_block, GRP_CT + 32 + 3, b);
            }
            let frames = if mac_first {
                [bad_mac, bad_block]
            } else {
                [bad_block, bad_mac]
            };
            let out = run(&mut d, &mut k, &frames);
            assert_eq!(out, [std::format!("dmg+ #public: {LONG}")], "{mac_first}");
            assert_eq!(d.stats().merged, 1);
        }
        // Alone, the copy with the damaged MAC stays unverified.
        let mut k = Keys::new();
        let mut d = on();
        let mut f = grp(&k, PUB, NOW, LONG);
        f[GRP_CT - 2] ^= 0x40;
        assert_eq!(
            run(&mut d, &mut k, &[f]),
            [std::format!("dmg #public: {LONG}")]
        );
    }

    /// Random frames and random damage to real frames: never a panic, every delivery valid.
    #[test]
    fn fuzz_never_panics() {
        let mut k = Keys::new();
        let mut d = Dmg::new();
        d.set(true, true);
        let mut rng = Rng(0x0123_4567_89AB_CDEF);
        let valid = [
            grp(&k, PUB, NOW, LONG),
            grp(&k, SECRET_CH, NOW, "x"),
            dm(&k, ALICE, NOW, "hello there my friend, how are you"),
            dm(&k, BOB, NOW, "é€😀"),
        ];
        let mut now = 0u32.wrapping_sub(50_000); // cross the u32 wrap
        let mut buf = [0u8; 300];
        for i in 0..40_000u32 {
            let len = (rng.next() % 300) as usize;
            let frame: &[u8] = match rng.next() % 4 {
                0 => {
                    rng.fill(&mut buf[..len]);
                    &buf[..len]
                }
                1 => {
                    rng.fill(&mut buf[..len]);
                    if len > 0 {
                        let t = [PAYLOAD_TYPE_GRP_TXT, PAYLOAD_TYPE_TXT_MSG][i as usize % 2];
                        buf[0] = (t << 2) | (buf[0] & 3);
                    }
                    &buf[..len]
                }
                _ => {
                    let v = &valid[(rng.next() % 4) as usize];
                    let n = v.len().min(buf.len());
                    buf[..n].copy_from_slice(&v[..n]);
                    for _ in 0..rng.next() % 8 {
                        let at = (rng.next() as usize) % n;
                        buf[at] ^= 1 << (rng.next() % 8);
                    }
                    let n = if rng.next().is_multiple_of(8) {
                        (rng.next() as usize) % (n + 1)
                    } else {
                        n
                    };
                    &buf[..n]
                }
            };
            let rtc = if i % 3 == 0 { 7 } else { NOW };
            d.ingest(frame, meta(rng.next() as i8), now, rtc, &mut k);
            if i % 5 == 0 {
                d.note_intact(PUB, NOW, &buf[..len.min(20)]);
            }
            if let Some(x) = d.step(now, &mut k) {
                assert!(core::str::from_utf8(&x.text).is_ok());
                assert!(x.text.starts_with(b"dmg"));
            }
            if i % 1000 == 0 {
                let mut s = StdString::new();
                d.write_status(&mut s, &k).unwrap();
                d.write_from(&mut s, &k, 120).unwrap();
                d.write_log(&mut s, &k, now, 120).unwrap();
                d.set(true, i % 2000 == 0);
            }
            assert!(d.pending.iter().all(|e| e.mac_checks <= DMG_MAC_MAX));
            let _ = d.next_due_ms(now);
            now = now.wrapping_add((rng.next() % 3000) as u32);
        }
        assert!(d.stats().crc > 0);
    }
}
