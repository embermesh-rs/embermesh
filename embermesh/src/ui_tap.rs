//! The on-device UI tap: what a role records for an on-screen chat UI, the commands that UI can
//! give it, and the read-only views of its tables (feature `ui-tap`).
//!
//! The companion records each received direct message, channel message and matched ACK in a
//! small owned ring ([`TapRing`]), and a few facts of every received packet (type, sender key
//! or hash, hops, SNR, RSSI, time; no payload) for the on-screen packet log. The platform drains it once per mesh iteration through
//! [`UiRole::ui_drain`] into its own (larger) history. Commands ([`UiCommand`]) run on the mesh
//! task between role steps and reuse the role's own send paths, so a message sent from the
//! screen is the same packet the phone app would have produced.
//!
//! Message text passes through here and nowhere else in the role: it is wiped from the ring as
//! soon as it was handed over, and it is never logged.

use heapless::Deque;
use zeroize::Zeroize;

use meshcore::chat::{ChannelDetails, ContactInfo, MAX_TEXT_LEN};
use meshcore::identity::GroupChannel;
use meshcore::packet::Packet;

use crate::role::Sys;
use crate::ui::UiSnap;

/// Messages the ring holds between two drains.
pub const TAP_MSGS: usize = 8;
/// ACKs the ring holds between two drains.
pub const TAP_ACKS: usize = 8;
/// Received packets the ring holds between two drains; when full the oldest goes (uncounted:
/// the packet log is a view, not a record).
pub const TAP_PKTS: usize = 16;
/// Repeats heard (copies of a sent packet that came back through a repeater) the ring holds
/// between two drains; when full the oldest goes.
pub const TAP_HEARD: usize = 8;
/// Trace results the ring holds between two drains.
pub const TAP_TRACES: usize = 2;
/// Bytes of a received message's path the ring keeps (more are cut; the hop count stays exact).
pub const TAP_PATH: usize = 16;
/// Hops of a trace result the ring keeps (more are cut).
pub const TAP_TRACE_HOPS: usize = 16;
/// Recent sent chat packets the role remembers for repeat counting and resending.
pub const SENT_LOG: usize = 8;

/// The PSK of the first-boot "Public" channel (`izOH6cXN6mrJ5e26oRXNcg==`).
const PUBLIC_PSK: [u8; 16] = [
    0x8b, 0x33, 0x87, 0xe9, 0xc5, 0xcd, 0xea, 0x6a, 0xc9, 0xe5, 0xed, 0xba, 0xa1, 0x15, 0xcd, 0x72,
];

/// Where a tapped message came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapFrom {
    /// A contact, by the first six bytes of its public key.
    Contact([u8; 6]),
    /// A channel, by its slot index.
    Channel(u8),
}

/// A received message, as handed to a [`TapSink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapMsg<'a> {
    /// Sender.
    pub from: TapFrom,
    /// The `TXT_TYPE_*` of the message.
    pub txt_type: u8,
    /// The sender's timestamp, UNIX seconds by its clock.
    pub sender_ts: u32,
    /// The flood path length as received, or `OUT_PATH_UNKNOWN` for a direct message.
    pub path_len: u8,
    /// Receive SNR in quarter dB.
    pub snr_x4: i8,
    /// The repeater hashes of the flood path as received (the first [`TAP_PATH`] bytes; empty
    /// for a direct message). The hop count and the hash size are in `path_len`.
    pub path: &'a [u8],
    /// Receive RSSI in dBm.
    pub rssi_dbm: i16,
    /// The text as received: untrusted bytes, not necessarily UTF-8, cut to `MAX_TEXT_LEN`.
    /// A channel message carries the sender's `"name: "` prefix.
    pub text: &'a [u8],
}

/// Where a message that left this node was typed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapOrigin {
    /// The phone app, over the companion link. (A message typed on the screen is not tapped: the
    /// UI already has it.)
    App,
}

/// A message the phone app sent through this node, as handed to a [`TapSink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapSent<'a> {
    /// The conversation: the contact it went to, or the channel.
    pub to: TapFrom,
    /// Who typed it.
    pub origin: TapOrigin,
    /// The timestamp it was sent under (the app's; a retry keeps it).
    pub ts: u32,
    /// Retry number (0 for the first send).
    pub attempt: u8,
    /// A direct message: the ACK the recipient will send (0: none; always 0 for a channel).
    pub ack: u32,
    /// A direct message: how long to wait for the ACK, ms (0 for a channel).
    pub timeout_ms: u32,
    /// A direct message: it was flooded (no path known).
    pub flood: bool,
    /// The packet hash of a flooded packet (all zero: not flooded, so nothing to count repeats
    /// of or to resend).
    pub hash: [u8; 8],
    /// The text: bytes as the app gave them, cut to `MAX_TEXT_LEN`. A channel message has no
    /// `"name: "` prefix.
    pub text: &'a [u8],
}

/// A copy of one of our flooded chat packets heard coming back through a repeater.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TapHeard {
    /// The packet hash of the packet we sent.
    pub hash: [u8; 8],
    /// The last hop of the copy's path: the repeater we heard it from (first `size` bytes).
    pub hop: [u8; 3],
    /// Bytes per hop hash (1 to 3).
    pub size: u8,
    /// Receive SNR in quarter dB.
    pub snr_x4: i8,
}

/// The answer to a trace the screen sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TapTrace {
    /// The tag the trace was sent with.
    pub tag: u32,
    /// Bytes per hop hash (1 to 3).
    pub size: u8,
    /// Hops kept (at most [`TAP_TRACE_HOPS`]).
    pub hops: u8,
    /// The hop hashes, `hops * size` bytes.
    pub hashes: [u8; TAP_TRACE_HOPS * 3],
    /// SNR in quarter dB each hop heard the packet at.
    pub snrs: [i8; TAP_TRACE_HOPS],
    /// The SNR at which we heard the packet coming back.
    pub end_snr_x4: i8,
}

/// Who sent a received packet, as far as its unencrypted bytes tell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TapPktFrom {
    /// Not in the packet (an ACK, a channel message, a trace, ...).
    #[default]
    Unknown,
    /// The one-byte source hash of a request, response, direct text or returned path.
    Hash(u8),
    /// The first six bytes of the sender's public key (an advert, an anonymous request).
    Key([u8; 6]),
}

/// A received packet for the packet log: header facts only, never the payload.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TapPacket {
    /// The `PAYLOAD_TYPE_*` from the header.
    pub payload_type: u8,
    /// The sender, as far as the packet shows it.
    pub from: TapPktFrom,
    /// Hops in its path (the path hash count).
    pub hops: u8,
    /// Receive SNR in quarter dB.
    pub snr_x4: i8,
    /// Receive RSSI in dBm.
    pub rssi_dbm: i16,
    /// When it was received, UNIX seconds; `None` while the node's clock is not set.
    pub time: Option<u32>,
}

impl TapPacket {
    /// The sender facts of a packet of `payload_type` with `payload` (the payload bytes that
    /// are present). Plaintext fields only: the source hash of a request, response, direct
    /// text or path (the byte after the destination hash), the key of an advert (its first
    /// bytes) or of an anonymous request (after the destination hash).
    pub fn sender_of(payload_type: u8, payload: &[u8]) -> TapPktFrom {
        use meshcore::consts::{
            PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_REQ,
            PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG,
        };
        let key = |at: usize| {
            payload
                .get(at..at + 6)
                .and_then(|k| <[u8; 6]>::try_from(k).ok())
                .map_or(TapPktFrom::Unknown, TapPktFrom::Key)
        };
        match payload_type {
            PAYLOAD_TYPE_REQ | PAYLOAD_TYPE_RESPONSE | PAYLOAD_TYPE_TXT_MSG | PAYLOAD_TYPE_PATH => {
                payload
                    .get(1)
                    .map_or(TapPktFrom::Unknown, |&h| TapPktFrom::Hash(h))
            }
            PAYLOAD_TYPE_ADVERT => key(0),
            PAYLOAD_TYPE_ANON_REQ => key(1),
            _ => TapPktFrom::Unknown,
        }
    }
}

/// Takes what the ring recorded.
pub trait TapSink {
    /// A received message. The text is wiped from the ring after this returns.
    fn message(&mut self, m: &TapMsg<'_>);
    /// A message the phone app sent. The text is wiped from the ring after this returns. The
    /// default ignores it.
    fn sent(&mut self, m: &TapSent<'_>) {
        let _ = m;
    }
    /// An ACK that matched one of the role's pending sends, with the round trip in ms.
    fn acked(&mut self, ack: u32, rtt_ms: u32);
    /// `n` entries (messages or ACKs) were lost because the ring was full.
    fn dropped(&mut self, n: u16);
    /// A received packet, for the packet log. The default ignores it.
    fn packet(&mut self, p: &TapPacket) {
        let _ = p;
    }
    /// A copy of a flooded chat packet we sent, heard through a repeater. The default ignores
    /// it.
    fn heard(&mut self, h: &TapHeard) {
        let _ = h;
    }
    /// The answer to a trace the screen sent. The default ignores it.
    fn trace(&mut self, t: &TapTrace) {
        let _ = t;
    }
}

/// One recorded message, stored as plain bytes so an empty slot is all zero. The text is wiped
/// in place when the entry leaves the ring, so no plaintext stays behind in the slot.
#[derive(Clone, Copy)]
struct TapSlot {
    /// 0: contact (`id` is its key prefix), 1: channel (`id[0]` is the slot index).
    kind: u8,
    id: [u8; 6],
    txt_type: u8,
    sender_ts: u32,
    path_len: u8,
    snr_x4: i8,
    len: u8,
    text: [u8; MAX_TEXT_LEN],
    /// Received: the first bytes of the flood path and the RSSI. Sent: `path[..8]` is the packet
    /// hash of a flooded packet (zero: none).
    path: [u8; TAP_PATH],
    path_n: u8,
    rssi_dbm: i16,
    /// 0: received; 1: sent by the app (`sender_ts` is its timestamp, `path_len` the retry
    /// number).
    dir: u8,
    /// Sent: the expected ACK, the wait for it, and whether it was flooded.
    ack: u32,
    timeout_ms: u32,
    flood: bool,
}

impl TapSlot {
    const EMPTY: Self = Self {
        kind: 0,
        id: [0; 6],
        txt_type: 0,
        sender_ts: 0,
        path_len: 0,
        snr_x4: 0,
        len: 0,
        text: [0; MAX_TEXT_LEN],
        path: [0; TAP_PATH],
        path_n: 0,
        rssi_dbm: 0,
        dir: 0,
        ack: 0,
        timeout_ms: 0,
        flood: false,
    };

    fn from(&self) -> TapFrom {
        if self.kind == 1 {
            TapFrom::Channel(self.id[0])
        } else {
            TapFrom::Contact(self.id)
        }
    }

    fn wipe(&mut self) {
        self.text.zeroize();
        self.len = 0;
        self.path = [0; TAP_PATH];
        self.path_n = 0;
        self.rssi_dbm = 0;
        self.sender_ts = 0;
        self.dir = 0;
        self.ack = 0;
        self.timeout_ms = 0;
        self.flood = false;
    }
}

/// The role-side ring: the last [`TAP_MSGS`] messages and [`TAP_ACKS`] matched ACKs since the
/// platform last drained it. When full, the oldest entry goes and is counted. Every byte of a
/// new ring is zero, so a role holding one can still be blank in `.bss`.
pub struct TapRing {
    slots: [TapSlot; TAP_MSGS],
    /// Index of the oldest message, and how many are held.
    head: u8,
    len: u8,
    acks: Deque<(u32, u32), TAP_ACKS>,
    pkts: Deque<TapPacket, TAP_PKTS>,
    heard: Deque<TapHeard, TAP_HEARD>,
    traces: Deque<TapTrace, TAP_TRACES>,
    dropped: u16,
}

impl core::fmt::Debug for TapRing {
    // No text in debug output.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TapRing")
            .field("msgs", &self.len)
            .field("acks", &self.acks.len())
            .field("pkts", &self.pkts.len())
            .field("dropped", &self.dropped)
            .finish()
    }
}

impl Default for TapRing {
    fn default() -> Self {
        Self::new()
    }
}

impl TapRing {
    /// An empty ring.
    pub const fn new() -> Self {
        Self {
            slots: [TapSlot::EMPTY; TAP_MSGS],
            head: 0,
            len: 0,
            acks: Deque::new(),
            pkts: Deque::new(),
            heard: Deque::new(),
            traces: Deque::new(),
            dropped: 0,
        }
    }

    /// Wipes the oldest message in place and forgets it.
    fn pop_oldest(&mut self) {
        if self.len == 0 {
            return;
        }
        self.slots[usize::from(self.head)].wipe();
        self.head = (self.head + 1) % TAP_MSGS as u8;
        self.len -= 1;
    }

    /// Records a received message; the text is cut to `MAX_TEXT_LEN` bytes.
    pub fn push_msg(
        &mut self,
        from: TapFrom,
        txt_type: u8,
        sender_ts: u32,
        path_len: u8,
        snr_x4: i8,
        text: &[u8],
    ) {
        let s = self.next_slot(from, text);
        s.dir = 0;
        s.txt_type = txt_type;
        s.sender_ts = sender_ts;
        s.path_len = path_len;
        s.snr_x4 = snr_x4;
    }

    /// Adds how the message just recorded by [`TapRing::push_msg`] was received: the flood path
    /// hashes (the first [`TAP_PATH`] bytes are kept) and the RSSI.
    pub fn note_rx(&mut self, path: &[u8], rssi_dbm: i16) {
        if self.len == 0 {
            return;
        }
        let i = (usize::from(self.head) + usize::from(self.len) - 1) % TAP_MSGS;
        let s = &mut self.slots[i];
        let n = path.len().min(TAP_PATH);
        s.path[..n].copy_from_slice(&path[..n]);
        s.path_n = n as u8; // at most TAP_PATH (16)
        s.rssi_dbm = rssi_dbm;
    }

    /// Records a message the phone app sent (call it only for a send that went out). For a
    /// direct message `ack`, `timeout_ms` and `flood` are the expected ACK, its wait and whether
    /// it was flooded; a channel message has `ack` 0. The text is cut to `MAX_TEXT_LEN` bytes.
    pub fn push_sent(&mut self, m: &TapSent<'_>) {
        let TapOrigin::App = m.origin;
        let s = self.next_slot(m.to, m.text);
        s.dir = 1;
        s.txt_type = 0;
        s.sender_ts = m.ts;
        s.path_len = m.attempt;
        s.snr_x4 = 0;
        s.ack = m.ack;
        s.timeout_ms = m.timeout_ms;
        s.flood = m.flood;
        s.path[..8].copy_from_slice(&m.hash);
    }

    /// The next free slot (the oldest message goes, counted, when the ring is full), set to
    /// `from` and `text` with every other field cleared.
    fn next_slot(&mut self, from: TapFrom, text: &[u8]) -> &mut TapSlot {
        if usize::from(self.len) == TAP_MSGS {
            self.pop_oldest();
            self.dropped = self.dropped.saturating_add(1);
        }
        let i = (usize::from(self.head) + usize::from(self.len)) % TAP_MSGS;
        self.len += 1;
        let s = &mut self.slots[i];
        let n = text.len().min(MAX_TEXT_LEN);
        (s.kind, s.id) = match from {
            TapFrom::Contact(p) => (0, p),
            TapFrom::Channel(c) => (1, [c, 0, 0, 0, 0, 0]),
        };
        s.ack = 0;
        s.timeout_ms = 0;
        s.flood = false;
        s.path = [0; TAP_PATH];
        s.path_n = 0;
        s.rssi_dbm = 0;
        s.text[..n].copy_from_slice(&text[..n]);
        s.text[n..].fill(0);
        s.len = n as u8; // at most MAX_TEXT_LEN (160)
        s
    }

    /// Records a matched ACK and its round trip.
    pub fn push_ack(&mut self, ack: u32, rtt_ms: u32) {
        if self.acks.is_full() {
            self.acks.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        // Cannot fail: a slot was freed above.
        let _ = self.acks.push_back((ack, rtt_ms));
    }

    /// Records a received packet; when full the oldest goes.
    pub fn push_packet(&mut self, p: TapPacket) {
        if self.pkts.is_full() {
            self.pkts.pop_front();
        }
        // Cannot fail: a slot was freed above.
        let _ = self.pkts.push_back(p);
    }

    /// Records a repeat heard; when full the oldest goes.
    pub fn push_heard(&mut self, h: TapHeard) {
        if self.heard.is_full() {
            self.heard.pop_front();
        }
        // Cannot fail: a slot was freed above.
        let _ = self.heard.push_back(h);
    }

    /// Records a trace answer; when full the oldest goes.
    pub fn push_trace(&mut self, t: TapTrace) {
        if self.traces.is_full() {
            self.traces.pop_front();
        }
        // Cannot fail: a slot was freed above.
        let _ = self.traces.push_back(t);
    }

    /// Hands everything recorded to `sink` (messages, then ACKs, then packets, oldest first,
    /// then the drop count) and empties the ring, wiping each text in its slot.
    pub fn drain(&mut self, sink: &mut dyn TapSink) {
        while self.len > 0 {
            let s = &self.slots[usize::from(self.head)];
            let text = &s.text[..usize::from(s.len)];
            if s.dir == 1 {
                sink.sent(&TapSent {
                    to: s.from(),
                    origin: TapOrigin::App,
                    ts: s.sender_ts,
                    attempt: s.path_len,
                    ack: s.ack,
                    timeout_ms: s.timeout_ms,
                    flood: s.flood,
                    hash: s.path[..8].try_into().unwrap_or([0; 8]),
                    text,
                });
            } else {
                sink.message(&TapMsg {
                    from: s.from(),
                    txt_type: s.txt_type,
                    sender_ts: s.sender_ts,
                    path_len: s.path_len,
                    snr_x4: s.snr_x4,
                    path: &s.path[..usize::from(s.path_n)],
                    rssi_dbm: s.rssi_dbm,
                    text,
                });
            }
            self.pop_oldest();
        }
        while let Some((ack, rtt)) = self.acks.pop_front() {
            sink.acked(ack, rtt);
        }
        while let Some(p) = self.pkts.pop_front() {
            sink.packet(&p);
        }
        while let Some(h) = self.heard.pop_front() {
            sink.heard(&h);
        }
        while let Some(t) = self.traces.pop_front() {
            sink.trace(&t);
        }
        if self.dropped != 0 {
            sink.dropped(core::mem::take(&mut self.dropped));
        }
    }

    /// Whether nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.len == 0
            && self.acks.is_empty()
            && self.pkts.is_empty()
            && self.heard.is_empty()
            && self.traces.is_empty()
            && self.dropped == 0
    }
}

impl Drop for TapRing {
    fn drop(&mut self) {
        for s in &mut self.slots {
            s.wipe();
        }
    }
}

/// One remembered flooded chat packet.
#[derive(Clone)]
struct SentSlot {
    hash: [u8; 8],
    pkt: Packet,
    codes: Option<[u16; 2]>,
    size: u8,
}

/// The last [`SENT_LOG`] flooded chat packets this node sent (channel messages and direct
/// messages that went out as a flood), kept so that copies coming back through a repeater can
/// be told from other traffic, and so a packet can be flooded again byte for byte. The oldest
/// goes when it is full. The payload is encrypted: no message text is kept here.
#[derive(Default)]
pub struct SentLog {
    slots: heapless::Vec<SentSlot, SENT_LOG>,
    /// The hash of the packet recorded last and not yet taken (all zero: none).
    last: [u8; 8],
}

impl core::fmt::Debug for SentLog {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SentLog")
            .field("len", &self.slots.len())
            .finish()
    }
}

impl SentLog {
    /// An empty log.
    pub const fn new() -> Self {
        Self {
            slots: heapless::Vec::new(),
            last: [0; 8],
        }
    }

    /// Whether `payload_type` is a chat packet (a direct or a channel text).
    pub fn is_chat(payload_type: u8) -> bool {
        use meshcore::consts::{PAYLOAD_TYPE_GRP_TXT, PAYLOAD_TYPE_TXT_MSG};
        payload_type == PAYLOAD_TYPE_TXT_MSG || payload_type == PAYLOAD_TYPE_GRP_TXT
    }

    /// Remembers a chat packet about to be flooded with `codes` and `size`-byte hop hashes, and
    /// returns its hash. Anything else is not kept (all zero comes back). The packet is taken
    /// as built, before its route and path are set.
    #[inline(never)]
    pub fn record(&mut self, pkt: &Packet, codes: Option<[u16; 2]>, size: u8) -> [u8; 8] {
        if !Self::is_chat(pkt.payload_type()) {
            return [0; 8];
        }
        let hash = pkt.packet_hash();
        if let Some(i) = self.slots.iter().position(|s| s.hash == hash) {
            self.slots.remove(i);
        }
        if self.slots.is_full() {
            self.slots.remove(0);
        }
        // Cannot fail: a slot was freed above.
        let _ = self.slots.push(SentSlot {
            hash,
            pkt: pkt.clone(),
            codes,
            size,
        });
        self.last = hash;
        hash
    }

    /// The hash recorded since the last call, or all zero.
    pub fn take_last(&mut self) -> [u8; 8] {
        core::mem::take(&mut self.last)
    }

    /// Whether any packet is remembered.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Whether `hash` is one of ours.
    pub fn knows(&self, hash: &[u8; 8]) -> bool {
        self.slots.iter().any(|s| s.hash == *hash)
    }

    /// The packet, transport codes and hop hash size recorded under `hash`.
    pub fn get(&self, hash: &[u8; 8]) -> Option<(&Packet, Option<[u16; 2]>, u8)> {
        self.slots
            .iter()
            .find(|s| s.hash == *hash)
            .map(|s| (&s.pkt, s.codes, s.size))
    }

    /// The repeat a received packet is, if it is a flooded copy of one of ours that came back
    /// through at least one repeater: the packet hash, and the last hop.
    #[inline(never)]
    pub fn heard(&self, p: &Packet) -> Option<TapHeard> {
        if self.slots.is_empty() || !p.is_route_flood() || !Self::is_chat(p.payload_type()) {
            return None;
        }
        let n = usize::from(p.path_hash_count());
        let size = usize::from(p.path_hash_size());
        if n == 0 || size > 3 || n * size > p.path.len() {
            return None;
        }
        let hash = p.packet_hash();
        if !self.knows(&hash) {
            return None;
        }
        let mut hop = [0u8; 3];
        hop[..size].copy_from_slice(&p.path[(n - 1) * size..n * size]);
        Some(TapHeard {
            hash,
            hop,
            size: size as u8, // at most 3
            snr_x4: p.snr_q4,
        })
    }
}

/// Exactly one recipient, for [`UiCommand::SendBound`]: enough to tell it from any other that
/// takes its place in the tables. `Debug` prints neither the key nor the tag.
#[cfg(any(test, feature = "ui-apps"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UiBound {
    /// The contact with this public key.
    Contact([u8; 32]),
    /// The channel in slot `idx`, with this [`channel_tag`].
    Channel {
        /// Channel slot.
        idx: u8,
        /// The tag of its name and secret.
        tag: [u8; 32],
    },
}

#[cfg(any(test, feature = "ui-apps"))]
impl core::fmt::Debug for UiBound {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Contact(_) => f.write_str("Contact(..)"),
            Self::Channel { idx, .. } => write!(f, "Channel({idx}, ..)"),
        }
    }
}

/// What tells a channel from any other that takes its slot (`UiBound::Channel`, and the open chat):
/// a SHA-256 over its secret and its name. It depends on the secret, so it never goes to an app,
/// into a log or onto the card. An app writes all 32 bytes of the name, so what it left after the
/// zero byte at the end of the name does not count.
pub fn channel_tag(d: &ChannelDetails) -> [u8; 32] {
    let mut tag = [0u8; 32];
    meshcore::crypto::sha256_into(
        &mut tag,
        &[b"embermesh/ui/channel", &d.channel.secret, d.name_bytes()],
    );
    tag
}

/// A command from the on-screen UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiCommand<'a> {
    /// A direct message.
    SendDm {
        /// The contact, by the first six bytes of its key.
        to: [u8; 6],
        /// Retry number (0 for the first send).
        attempt: u8,
        /// The timestamp to send under (a retry keeps the first one); `None`: the role picks a
        /// unique one.
        ts: Option<u32>,
        /// The text (UTF-8, no NUL).
        text: &'a [u8],
    },
    /// A channel message; the role adds the `"name: "` prefix.
    SendChannel {
        /// Channel slot.
        idx: u8,
        /// The text (UTF-8, no NUL).
        text: &'a [u8],
    },
    /// A self advert.
    Advert {
        /// Flooded (else zero hop).
        flood: bool,
    },
    /// Floods a sent chat packet again, byte for byte (a channel message, or a direct message
    /// that went out as a flood). Repeaters that saw it drop it as a duplicate; ones that
    /// missed it carry it on.
    Resend {
        /// The packet hash [`UiReply::ChannelSent`] or [`UiReply::DmSent`] reported.
        hash: [u8; 8],
    },
    /// Sends a trace along the known path to a contact and back; the answer arrives through
    /// [`TapSink::trace`].
    Trace {
        /// The contact, by the first six bytes of its key.
        to: [u8; 6],
    },
    /// A message that an app on the card proposed and the owner confirmed. In the same call as
    /// the send, the role looks at its live tables, and answers [`UiRefusal::NotFound`] without
    /// sending unless they hold exactly this recipient:
    ///
    /// - a contact: one slot alone has the first six bytes of the key (slots that are not real
    ///   contacts count too), it has the whole key, and it is a person's node. Its name may have
    ///   changed.
    /// - a channel: the slot has this tag, so neither its name nor its secret changed.
    ///
    /// A channel message that no longer fits behind the node's name as it is now is refused with
    /// [`UiRefusal::TooLong`] instead of being cut.
    #[cfg(any(test, feature = "ui-apps"))]
    SendBound {
        /// The recipient the owner confirmed.
        to: UiBound,
        /// A direct message: as in [`UiCommand::SendDm`] (0 for a channel).
        attempt: u8,
        /// A direct message: as in [`UiCommand::SendDm`] (`None` for a channel).
        ts: Option<u32>,
        /// The text (UTF-8, no NUL).
        text: &'a [u8],
    },
}

/// Why the role did not run a [`UiCommand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiRefusal {
    /// No such contact or channel.
    NotFound,
    /// A table is full.
    TableFull,
    /// The transmit gate is closed.
    TxOff,
    /// The text does not fit.
    TooLong,
    /// No packet could be built (the pool is empty).
    NoPacket,
    /// There is no known path to trace.
    NoPath,
}

/// What a [`UiCommand`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiReply {
    /// The direct message was queued for the radio.
    DmSent {
        /// Its timestamp.
        ts: u32,
        /// The ACK the recipient will send.
        ack: u32,
        /// It was flooded (no path known).
        flood: bool,
        /// How long to wait for the ACK, ms.
        timeout_ms: u32,
        /// The packet hash when it was flooded (all zero: it went along a path).
        hash: [u8; 8],
    },
    /// The channel message was queued for the radio.
    ChannelSent {
        /// Its timestamp.
        ts: u32,
        /// Its packet hash.
        hash: [u8; 8],
    },
    /// The advert was queued for the radio.
    AdvertSent,
    /// The packet was flooded again.
    Resent,
    /// The trace was queued for the radio.
    TraceSent {
        /// Its tag; the answer carries it.
        tag: u32,
        /// How long to wait for the answer, ms.
        timeout_ms: u32,
    },
    /// Not done.
    Refused(UiRefusal),
}

/// A settings change from the on-screen UI, which the user confirmed there. The role applies it
/// exactly as its CLI applies the same command, through the same code: `set name`, `set radio`,
/// `set tx` and `reboot` (the same checks, the same saving, the same restart rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiSetting<'a> {
    /// `set name <name>` (printable text; a control byte is refused before the CLI).
    Name(&'a [u8]),
    /// `set radio <MHz>,<kHz>,<sf>,<cr>`.
    Radio {
        /// Frequency, kHz.
        freq_khz: u32,
        /// Bandwidth, Hz.
        bw_hz: u32,
        /// Spreading factor.
        sf: u8,
        /// Coding rate (5..=8).
        cr: u8,
    },
    /// `set tx <dBm>`.
    TxPower(i8),
    /// `reboot`.
    Restart,
}

/// What a [`UiSetting`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiSettingReply {
    /// Saved and in effect.
    Saved,
    /// Saved; in effect after a restart (the companion applies `set radio` and `set tx` at the
    /// next boot).
    RestartNeeded,
    /// The node restarts.
    Restarting,
    /// The CLI refused it (the value is not valid); nothing changed.
    Refused,
    /// This role has no settings for the screen.
    Unsupported,
}

/// A setting the on-screen Settings pages read and change through [`UiRole::ui_pref_get`] and
/// [`UiRole::ui_pref_set`]. Each names the CLI command (or the app command, for the few with no
/// CLI) that changes it; the role runs exactly that, so the checks and the saving are the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiPref {
    /// `set name`.
    Name,
    /// `set v.batteryalert`: 0 off, -1 the board default, else mV.
    BatteryAlert,
    /// `set radio` ([`UiPrefVal::Radio`]).
    Radio,
    /// `set tx`.
    TxPower,
    /// `set af` (whole numbers on the screen).
    AirtimeFactor,
    /// `set path.hash.mode`.
    PathHashMode,
    /// `set multi.acks`.
    MultiAcks,
    /// `set radio.rxgain`.
    RxGainBoost,
    /// `set radio.fem.rxgain`.
    FemRxGain,
    /// `set rxduty` (after a restart).
    RxDutyCycle,
    /// `set cad.auto`.
    CadAuto,
    /// `set cad.offset`.
    CadOffset,
    /// `set probe.interval`.
    CadProbeInterval,
    /// `set cad.busycap`.
    CadBusyCap,
    /// `set repeat` (off-grid client repeat).
    ClientRepeat,
    /// Bluetooth on or off (`ble_off` in the prefs; no CLI). The platform applies it at once.
    Bluetooth,
    /// `set ble.name`, after a restart.
    BleName,
    /// The app's `SET_DEVICE_PIN`, after a restart.
    BlePin,
    /// The app's manual-add switch (`SET_OTHER_PARAMS`).
    ManualAdd,
    /// The app's auto-add type bits (`SET_AUTOADD_CONFIG`, without the overwrite bit).
    AutoAddTypes,
    /// The app's overwrite-oldest bit (`SET_AUTOADD_CONFIG`).
    OverwriteOldest,
    /// The app's auto-add hop limit (`SET_AUTOADD_CONFIG`), 0 = any.
    AutoAddMaxHops,
    /// The find-me allow list ([`UiRole::ui_pref_list`]: `set find.allow` / `set find.deny`).
    FindAllow,
    /// `set v.contact`.
    ContactNotices,
    /// `set flood.retry`.
    FloodRetries,
    /// `set flood.retry.wait` (0 = auto).
    FloodRetryWait,
    /// The default flood scope's name, read-only (the app's `SET_DEFAULT_FLOOD_SCOPE`).
    DefaultFloodScope,
    /// `dmg on|off` and `set dmg.all`: 0 off, 1 on, 2 all.
    DataMessages,
    /// `set meshtimesync`.
    MeshTimeSync,
    /// The named time zone the screen shows times in: an id of the screen's zone list, 0 for
    /// the manual offset ([`UiPref::TimeZone`]). Not a CLI setting: the prefs key `zc.tzn`.
    TimeZoneName,
    /// `set tz.offset`, in minutes on this side. Also switches the zone to the manual offset.
    TimeZone,
    /// `set advert.loc`: 0 none, 1 share, 2 prefs.
    AdvertLocation,
    /// `set lat` (decimal text).
    FixedLat,
    /// `set lon` (decimal text).
    FixedLon,
    /// `gps setloc` (action; refused without a fix).
    SetLocationFromGps,
    /// The app's telemetry base mode (`SET_OTHER_PARAMS`).
    TelemetryBase,
    /// The app's telemetry location mode.
    TelemetryLocation,
    /// The app's telemetry environment mode.
    TelemetryEnvironment,
    /// `gps on` / `gps off`.
    Gps,
    /// `set gps duty`.
    GpsInterval,
    /// `gps firstfix`.
    GpsFirstFix,
    /// `set gps standby`.
    GpsStandby,
    /// Screen timeout, s (`scr_off` in the prefs; no CLI).
    ScreenTimeout,
    /// Backlight, % (`bright` in the prefs; no CLI).
    Brightness,
    /// Wake the screen on a message (`wake` in the prefs; no CLI).
    WakeOnMessage,
    /// `set contacts.overflow`.
    ContactOverflow,
    /// `reboot` (action).
    Restart,
    /// `poweroff` (action).
    PowerOff,
    /// `erase` (action): the factory reset of the CLI and the app.
    FactoryReset,
}

/// Longest text a [`UiPrefVal::Text`] holds, in bytes.
pub const UI_PREF_TEXT_MAX: usize = 32;
/// Most entries of a list setting (the find-me allow list).
pub const UI_PREF_LIST_MAX: usize = 8;

/// A setting's value for the screen. `Debug` never prints a PIN.
#[derive(Clone, PartialEq, Eq)]
pub enum UiPrefVal {
    /// Runs an action.
    Action,
    /// On or off.
    Bool(bool),
    /// A number, or an enum's value.
    Int(i32),
    /// Bits (the auto-add types).
    Bits(u8),
    /// Text: untrusted bytes, not necessarily UTF-8 when read.
    Text(heapless::Vec<u8, UI_PREF_TEXT_MAX>),
    /// A pairing PIN.
    Pin(u32),
    /// A radio preset.
    Radio {
        /// Frequency, kHz.
        freq_khz: u32,
        /// Bandwidth, Hz.
        bw_hz: u32,
        /// Spreading factor.
        sf: u8,
        /// Coding rate (5..=8).
        cr: u8,
    },
    /// 8-byte key prefixes.
    Keys(heapless::Vec<[u8; 8], UI_PREF_LIST_MAX>),
}

impl core::fmt::Debug for UiPrefVal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            UiPrefVal::Action => f.write_str("Action"),
            UiPrefVal::Bool(b) => f.debug_tuple("Bool").field(b).finish(),
            UiPrefVal::Int(v) => f.debug_tuple("Int").field(v).finish(),
            UiPrefVal::Bits(v) => f.debug_tuple("Bits").field(v).finish(),
            UiPrefVal::Text(t) => f
                .debug_tuple("Text")
                .field(&crate::cli::util::utf8_prefix(t))
                .finish(),
            UiPrefVal::Pin(_) => f.write_str("Pin(<redacted>)"),
            UiPrefVal::Radio {
                freq_khz,
                bw_hz,
                sf,
                cr,
            } => write!(f, "Radio({freq_khz} kHz, {bw_hz} Hz, SF{sf}, CR{cr})"),
            UiPrefVal::Keys(k) => f.debug_tuple("Keys").field(&k.len()).finish(),
        }
    }
}

/// A setting as read by [`UiRole::ui_pref_get`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiPrefRead {
    /// The saved value.
    pub value: UiPrefVal,
    /// The value in effect, when the role knows it differs from `value` (the radio and the TX
    /// power run what they ran at boot until a restart).
    pub applied: Option<UiPrefVal>,
    /// Whether it can be changed on this node now (false: the board lacks it, e.g. a FEM or a
    /// GPS).
    pub supported: bool,
}

/// Longest refusal message of a [`UiPrefReply::Refused`], in bytes.
pub const UI_PREF_MSG_MAX: usize = 64;

/// What [`UiRole::ui_pref_set`] (or [`UiRole::ui_pref_list`]) did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiPrefReply {
    /// Saved and in effect.
    Saved,
    /// Saved; in effect after a restart.
    RestartNeeded,
    /// The node restarts at its next step (a restart, a factory reset).
    Restarting,
    /// The node powers off at its next step.
    PoweringOff,
    /// Not done: the node's own words (the CLI's reply, or the rule the value broke).
    Refused(heapless::String<UI_PREF_MSG_MAX>),
    /// This role has no such setting.
    Unsupported,
}

impl UiPrefReply {
    /// A refusal with `msg`, cut to [`UI_PREF_MSG_MAX`] bytes at a character boundary.
    /// Control characters (a CLI reply's line breaks) become spaces.
    pub fn refused(msg: &str) -> Self {
        let mut s = heapless::String::new();
        for c in msg.chars() {
            let c = if c.is_control() { ' ' } else { c };
            // Stops at the first character that does not fit: never half a character.
            if s.push(c).is_err() {
                break;
            }
        }
        UiPrefReply::Refused(s)
    }
}

/// Node facts for the UI's status page, filled by [`UiRole::ui_facts`]. `Debug` hides the PIN.
#[derive(Clone, Default, PartialEq)]
pub struct NodeFacts {
    /// Node name, NUL padded (untrusted UTF-8: set by the app or the CLI).
    pub name: [u8; 32],
    /// Public key.
    pub pub_key: [u8; 32],
    /// Configured frequency, kHz.
    pub freq_khz: u32,
    /// Configured bandwidth, Hz.
    pub bw_hz: u32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate (5..=8).
    pub cr: u8,
    /// Transmit power, dBm.
    pub tx_dbm: i8,
    /// The stored BLE PIN (0: none set).
    pub ble_pin: u32,
    /// BLE is switched off in the prefs.
    pub ble_disabled: bool,
    /// Contacts in the table (transient slots not counted).
    pub contacts: u16,
    /// The wall clock was set (it is past the firmware build time).
    pub clock_valid: bool,
    /// The role takes [`UiRole::ui_setting`] (false: the screen's settings stay read-only).
    pub settings: bool,
    /// The lowest TX power `set tx` takes, dBm.
    pub tx_min_dbm: i8,
    /// The highest TX power `set tx` takes on this board, dBm.
    pub tx_max_dbm: i8,
    /// The role's UI snapshot (recent contacts, counters). `tx_off` is left to the platform.
    pub snap: UiSnap,
}

impl core::fmt::Debug for NodeFacts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let pin = if self.ble_pin == 0 { "<none>" } else { "<set>" };
        f.debug_struct("NodeFacts")
            .field(
                "name",
                &crate::cli::util::utf8_prefix(meshcore::txt::c_str(&self.name)),
            )
            .field("freq_khz", &self.freq_khz)
            .field("bw_hz", &self.bw_hz)
            .field("sf", &self.sf)
            .field("cr", &self.cr)
            .field("tx_dbm", &self.tx_dbm)
            .field("ble_pin", &format_args!("{pin}"))
            .field("ble_disabled", &self.ble_disabled)
            .field("contacts", &self.contacts)
            .field("clock_valid", &self.clock_valid)
            .field("settings", &self.settings)
            .field("tx_min_dbm", &self.tx_min_dbm)
            .field("tx_max_dbm", &self.tx_max_dbm)
            .finish_non_exhaustive()
    }
}

/// Whether `ch` is the well-known "Public" channel (its 16-byte PSK).
pub fn channel_kind_is_public(ch: &GroupChannel) -> bool {
    ch.secret[..16] == PUBLIC_PSK && ch.secret[16..].iter().all(|&b| b == 0)
}

/// What a role offers the on-screen UI. Runs on the mesh task, between role steps.
pub trait UiRole {
    /// Hands what the tap recorded to `sink` and empties it.
    fn ui_drain(&mut self, sink: &mut dyn TapSink);

    /// Runs one UI command through the role's own send paths. Refused with
    /// [`UiRefusal::TxOff`] while the transmit gate is closed. Queued packets go out on the
    /// role's next step.
    fn ui_command(&mut self, cmd: &UiCommand<'_>, sys: &mut Sys<'_>) -> UiReply;

    /// Applies a settings change the user confirmed on the screen, as the role's CLI would.
    /// What it saves is written at the role's next step (the platform wakes it); a restart goes
    /// through the role's next step too, like the CLI's. The default (a role without settings
    /// for the screen) refuses with [`UiSettingReply::Unsupported`].
    fn ui_setting(&mut self, setting: &UiSetting<'_>, sys: &mut Sys<'_>) -> UiSettingReply {
        let _ = (setting, sys);
        UiSettingReply::Unsupported
    }

    /// Reads one setting for the screen. `None` (the default): the role has no such setting.
    fn ui_pref_get(&mut self, pref: UiPref, sys: &mut Sys<'_>) -> Option<UiPrefRead> {
        let _ = (pref, sys);
        None
    }

    /// Changes one setting (or runs an action) as its CLI command (or app command) would, after
    /// checking the value the way that command and the prefs loader do. Saves, a restart or a
    /// power-off happen at the role's next step. The default refuses with
    /// [`UiPrefReply::Unsupported`].
    fn ui_pref_set(&mut self, pref: UiPref, value: &UiPrefVal, sys: &mut Sys<'_>) -> UiPrefReply {
        let _ = (pref, value, sys);
        UiPrefReply::Unsupported
    }

    /// Stores the WiFi name and, when `pwd` is `Some`, the password (`Some(b"")`: an open
    /// network; `None`: keep the stored one) in the prefs (`wifi.ssid`, `wifi.pwd`), written at
    /// the role's next step; `true` if it did. Only the platform calls it, with settings the
    /// user saved on the device's own screen: no CLI command, app command or web request
    /// reaches it. The name must be 1 to 32 bytes and the password at most 63 (the fields'
    /// sizes less the terminator the prefs file keeps), neither with a NUL. The old password is
    /// wiped from the prefs before the new one is copied in, and nothing here logs. The default
    /// (a role without WiFi prefs) stores nothing.
    fn ui_set_wifi(&mut self, ssid: &[u8], pwd: Option<&[u8]>) -> bool {
        let _ = (ssid, pwd);
        false
    }

    /// Adds (`add`) or removes the contact with the 8-byte key prefix `key` to or from the list
    /// setting `pref`. The default refuses with [`UiPrefReply::Unsupported`].
    fn ui_pref_list(
        &mut self,
        pref: UiPref,
        key: &[u8; 8],
        add: bool,
        sys: &mut Sys<'_>,
    ) -> UiPrefReply {
        let _ = (pref, key, add, sys);
        UiPrefReply::Unsupported
    }

    /// A counter that moves whenever the contact or channel table may have changed.
    fn ui_tables_gen(&self) -> u32;

    /// Every contact in table order (empty and transient slots skipped).
    fn ui_for_each_contact(&mut self, f: &mut dyn FnMut(&ContactInfo));

    /// Every configured channel with its slot index.
    fn ui_for_each_channel(&mut self, f: &mut dyn FnMut(u8, &ChannelDetails));

    /// Fills `out` (`rtc_now`: the wall clock, UNIX seconds).
    fn ui_facts(&mut self, out: &mut NodeFacts, rtc_now: u32);

    /// The SD storage root key: `HKDF-Extract(salt = b"embermesh/sd/v1", ikm = the 64-byte
    /// stored private key)`. The private key itself never leaves the role.
    ///
    /// All 64 bytes of the expanded private key go in, not only the seed half: an import with
    /// the same public key but a different second half yields a different root.
    ///
    /// Takes `&self`: it only reads the identity.
    fn sd_root_key(&self) -> zeroize::Zeroizing<[u8; 32]>;

    /// Moves when the node gets another identity while it runs (a key import, `set prv.key`):
    /// [`sd_root_key`](Self::sd_root_key) is another one then.
    fn sd_identity_gen(&self) -> u32 {
        0
    }

    /// The 64-byte stored private key, for a card backup the user asked to include the node
    /// key in (and only then). Wiped on drop; never log it. The default (a role without an
    /// identity to export) is `None`.
    fn sd_identity_key(&self) -> Option<zeroize::Zeroizing<[u8; 64]>> {
        None
    }

    // ---- contact overflow (a card holds the full contact list) ------------------------------
    //
    // Without a card none of these is called and the role behaves as it always did. With one,
    // the platform calls `ui_overflow_restore` once with the card's contacts snapshot (it loads
    // the contacts that only the card holds; they stay in later snapshots whatever the setting).
    // While the setting is on, from then on a full internal table moves its least recently heard non-favourite contact into an
    // in-RAM overflow instead of losing it, an advert from an overflow contact swaps it back
    // in, and `ui_for_each_contact_record` lists the table plus the overflow for the next
    // snapshot. The internal table, its cap, `contacts3` and the phone app's view are unchanged.

    /// Turns the contact overflow on and loads the contacts of `records` (a card contacts
    /// snapshot: concatenated [`CONTACT_RECORD_SIZE`]-byte `contacts3` records; empty for a card
    /// without one) that are not in the internal table. Moves [`ui_tables_gen`](Self::ui_tables_gen).
    /// Returns the contacts the overflow holds, or `None` when there was no memory for all of
    /// `records`: a snapshot of the tables would then lack contacts that the card has, and must not
    /// replace the card's. The default (a role without an overflow) ignores it and returns `Some(0)`.
    fn ui_overflow_restore(&mut self, records: &[u8]) -> Option<usize> {
        let _ = records;
        Some(0)
    }

    /// Turns the overflow off until the next [`ui_overflow_restore`](Self::ui_overflow_restore) and
    /// keeps what it has: the card's contacts could not be read, so there is no snapshot to save a
    /// contact that would go into it.
    fn ui_overflow_hold(&mut self) {}

    /// Forgets the contacts in the overflow and turns it off, as after a start: they belong to the
    /// store of an identity that the node no longer has. Moves
    /// [`ui_tables_gen`](Self::ui_tables_gen).
    fn ui_overflow_forget(&mut self) {}

    /// Whether the overflow works now: the setting is on and the card's contacts were loaded.
    fn ui_overflow_active(&self) -> bool {
        false
    }

    /// The contact overflow setting (`contacts.overflow`, off by default). Off, contacts that
    /// only the card holds stay in the snapshot untouched (frozen) and the role behaves as
    /// MeshCore does.
    fn ui_overflow_enabled(&self) -> bool {
        false
    }

    /// Sets the contact overflow setting; takes effect at once (no restart) and is saved with
    /// the prefs at the next step. The default (a role without an overflow) ignores it.
    fn ui_set_overflow(&mut self, on: bool) {
        let _ = on;
    }

    /// Contacts held in the overflow (not in the internal table).
    fn ui_overflow_len(&self) -> usize {
        0
    }

    /// Every contact for the card snapshot, as a `contacts3` record: the internal table (empty
    /// and transient slots skipped), then the overflow, each key once (the table's copy wins).
    /// The default lists the internal table only.
    fn ui_for_each_contact_record(&mut self, f: &mut dyn FnMut(&[u8; CONTACT_RECORD_SIZE])) {
        self.ui_for_each_contact(&mut |c| f(&c.to_record()));
    }
}

/// Bytes of one contact record in a card snapshot (the `contacts3` layout).
pub use meshcore::chat::CONTACT_RECORD_SIZE;

#[cfg(test)]
mod tests {
    use std::vec;
    use std::vec::Vec;

    use super::*;

    #[derive(Default)]
    struct Rec {
        msgs: Vec<(TapFrom, u32, Vec<u8>)>,
        acks: Vec<(u32, u32)>,
        pkts: Vec<TapPacket>,
        dropped: u32,
    }

    impl TapSink for Rec {
        fn message(&mut self, m: &TapMsg<'_>) {
            self.msgs.push((m.from, m.sender_ts, m.text.to_vec()));
        }
        fn acked(&mut self, ack: u32, rtt_ms: u32) {
            self.acks.push((ack, rtt_ms));
        }
        fn dropped(&mut self, n: u16) {
            self.dropped += u32::from(n);
        }
        fn packet(&mut self, p: &TapPacket) {
            self.pkts.push(*p);
        }
    }

    fn pkt(n: u8) -> TapPacket {
        TapPacket {
            payload_type: n % 16,
            from: TapPktFrom::Hash(n),
            hops: n % 4,
            snr_x4: -(n as i8),
            rssi_dbm: -100 - i16::from(n),
            time: n.is_multiple_of(2).then_some(1_796_688_000 + u32::from(n)),
        }
    }

    /// An app writes all 32 bytes of a name, and may leave anything after its end.
    #[test]
    fn a_channel_tag_is_of_the_name_and_not_of_what_follows_it() {
        let tag = |name: &[u8], secret: u8| {
            let mut d = ChannelDetails::default();
            d.name[..name.len()].copy_from_slice(name);
            d.channel.secret[0] = secret;
            channel_tag(&d)
        };
        let team = tag(b"Team", 1);
        assert_eq!(tag(b"Team\0old name", 1), team);
        assert_ne!(tag(b"Team 2", 1), team);
        assert_ne!(tag(b"Tea", 1), team);
        assert_ne!(tag(b"Team", 2), team);
        // A name without an end is all of it.
        assert_ne!(tag(&[b'a'; 32], 1), tag(&[b'a'; 31], 1));
    }

    #[test]
    fn packets_drain_oldest_first_and_the_oldest_go_uncounted() {
        let mut r = TapRing::new();
        r.push_packet(pkt(1));
        assert!(!r.is_empty());
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.pkts, [pkt(1)]);
        assert!(r.is_empty());
        for n in 0..(TAP_PKTS as u8 + 4) {
            r.push_packet(pkt(n));
        }
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.pkts.len(), TAP_PKTS);
        assert_eq!(s.pkts[0], pkt(4), "the four oldest went");
        assert_eq!(s.pkts[TAP_PKTS - 1], pkt(TAP_PKTS as u8 + 3));
        assert_eq!(s.dropped, 0, "packet log overflow is not a lost message");
        // A sink without a packet hook ignores them.
        struct Old;
        impl TapSink for Old {
            fn message(&mut self, _m: &TapMsg<'_>) {}
            fn acked(&mut self, _ack: u32, _rtt_ms: u32) {}
            fn dropped(&mut self, _n: u16) {}
        }
        r.push_packet(pkt(9));
        r.drain(&mut Old);
        assert!(r.is_empty());
    }

    #[test]
    fn sender_comes_from_the_plaintext_fields_only() {
        use meshcore::consts::*;
        let mut p = [0u8; 40];
        for (i, b) in p.iter_mut().enumerate() {
            *b = i as u8 + 0x10;
        }
        for t in [
            PAYLOAD_TYPE_REQ,
            PAYLOAD_TYPE_RESPONSE,
            PAYLOAD_TYPE_TXT_MSG,
            PAYLOAD_TYPE_PATH,
        ] {
            assert_eq!(
                TapPacket::sender_of(t, &p),
                TapPktFrom::Hash(0x11),
                "type {t}"
            );
            assert_eq!(
                TapPacket::sender_of(t, &p[..1]),
                TapPktFrom::Unknown,
                "cut short"
            );
        }
        assert_eq!(
            TapPacket::sender_of(PAYLOAD_TYPE_ADVERT, &p),
            TapPktFrom::Key([0x10, 0x11, 0x12, 0x13, 0x14, 0x15])
        );
        assert_eq!(
            TapPacket::sender_of(PAYLOAD_TYPE_ANON_REQ, &p),
            TapPktFrom::Key([0x11, 0x12, 0x13, 0x14, 0x15, 0x16])
        );
        assert_eq!(
            TapPacket::sender_of(PAYLOAD_TYPE_ADVERT, &p[..5]),
            TapPktFrom::Unknown
        );
        assert_eq!(
            TapPacket::sender_of(PAYLOAD_TYPE_ANON_REQ, &p[..6]),
            TapPktFrom::Unknown
        );
        for t in [
            PAYLOAD_TYPE_ACK,
            PAYLOAD_TYPE_GRP_TXT,
            PAYLOAD_TYPE_GRP_DATA,
            PAYLOAD_TYPE_TRACE,
            PAYLOAD_TYPE_MULTIPART,
            PAYLOAD_TYPE_CONTROL,
            PAYLOAD_TYPE_RAW_CUSTOM,
            0x0E,
        ] {
            assert_eq!(TapPacket::sender_of(t, &p), TapPktFrom::Unknown, "type {t}");
        }
        assert_eq!(
            TapPacket::sender_of(PAYLOAD_TYPE_TXT_MSG, &[]),
            TapPktFrom::Unknown
        );
    }

    #[test]
    fn ring_hands_over_in_order_and_empties() {
        let mut r = TapRing::new();
        assert!(r.is_empty());
        r.push_msg(TapFrom::Contact([1; 6]), 0, 10, 0xFF, 4, b"hi");
        r.push_msg(TapFrom::Channel(2), 0, 11, 1, -8, b"bob: yo");
        r.push_ack(0xAABB, 900);
        assert!(!r.is_empty());
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.msgs.len(), 2);
        assert_eq!(s.msgs[0], (TapFrom::Contact([1; 6]), 10, b"hi".to_vec()));
        assert_eq!(s.msgs[1].0, TapFrom::Channel(2));
        assert_eq!(s.acks, [(0xAABB, 900)]);
        assert_eq!(s.dropped, 0);
        assert!(r.is_empty());
        let mut s2 = Rec::default();
        r.drain(&mut s2);
        assert!(s2.msgs.is_empty() && s2.acks.is_empty() && s2.dropped == 0);
    }

    #[test]
    fn ring_overflow_drops_oldest_and_counts() {
        let mut r = TapRing::new();
        for i in 0..(TAP_MSGS as u32 + 3) {
            r.push_msg(TapFrom::Channel(0), 0, i, 0, 0, b"x");
        }
        for i in 0..(TAP_ACKS as u32 + 2) {
            r.push_ack(i, 0);
        }
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.msgs.len(), TAP_MSGS);
        assert_eq!(s.msgs[0].1, 3, "the three oldest went");
        assert_eq!(s.acks.len(), TAP_ACKS);
        assert_eq!(s.acks[0].0, 2);
        assert_eq!(s.dropped, 5);
        // The count resets once reported.
        r.push_ack(1, 1);
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.dropped, 0);
    }

    #[test]
    fn ring_cuts_long_text_and_saturates_the_count() {
        let mut r = TapRing::new();
        let long = [b'a'; MAX_TEXT_LEN + 40];
        r.push_msg(TapFrom::Contact([0; 6]), 0, 0, 0, 0, &long);
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.msgs[0].2.len(), MAX_TEXT_LEN);
        r.dropped = u16::MAX - 1;
        for _ in 0..(TAP_ACKS + 5) {
            r.push_ack(0, 0);
        }
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.dropped, u32::from(u16::MAX));
    }

    #[test]
    fn drained_and_dropped_text_is_wiped_in_its_slot() {
        let mut r = TapRing::new();
        for i in 0..(TAP_MSGS as u32 + 2) {
            r.push_msg(TapFrom::Contact([3; 6]), 0, i, 0, 0, b"private words");
        }
        // The two overwritten messages were wiped before reuse; the rest are held.
        r.drain(&mut Rec::default());
        for s in &r.slots {
            assert!(s.text.iter().all(|&b| b == 0), "plaintext left in a slot");
            assert_eq!(s.len, 0);
        }
        // A channel entry round-trips through the plain slot encoding.
        r.push_msg(TapFrom::Channel(1), 0, 0, 0, 0, b"x: y");
        assert_eq!(r.slots[usize::from(r.head)].from(), TapFrom::Channel(1));
    }

    /// What a sink got for each kind of entry, in order.
    #[derive(Default)]
    struct Both {
        log: Vec<std::string::String>,
        acks: u32,
    }

    impl TapSink for Both {
        fn message(&mut self, m: &TapMsg<'_>) {
            self.log
                .push(std::format!("rx {:?} {}", m.from, m.sender_ts));
        }
        fn sent(&mut self, m: &TapSent<'_>) {
            self.log.push(std::format!(
                "tx {:?} {} a{} ack{} t{} f{} {:?} {}",
                m.to,
                m.ts,
                m.attempt,
                m.ack,
                m.timeout_ms,
                m.flood,
                m.origin,
                m.text.len()
            ));
        }
        fn acked(&mut self, _ack: u32, _rtt_ms: u32) {
            self.acks += 1;
        }
        fn dropped(&mut self, _n: u16) {}
    }

    fn sent_msg(to: TapFrom, ts: u32, ack: u32, text: &[u8]) -> TapSent<'_> {
        TapSent {
            to,
            origin: TapOrigin::App,
            ts,
            attempt: 1,
            ack,
            timeout_ms: 7000,
            flood: true,
            hash: [0; 8],
            text,
        }
    }

    #[test]
    fn sent_and_received_messages_drain_in_order_with_their_facts() {
        let mut r = TapRing::new();
        r.push_msg(TapFrom::Contact([1; 6]), 0, 10, 0xFF, 4, b"hi");
        r.push_sent(&sent_msg(TapFrom::Contact([2; 6]), 11, 99, b"yo"));
        r.push_sent(&sent_msg(TapFrom::Channel(3), 12, 0, b"all"));
        r.push_msg(TapFrom::Channel(0), 0, 13, 1, 0, b"b: x");
        assert!(!r.is_empty());
        let mut s = Both::default();
        r.drain(&mut s);
        assert_eq!(
            s.log,
            [
                "rx Contact([1, 1, 1, 1, 1, 1]) 10",
                "tx Contact([2, 2, 2, 2, 2, 2]) 11 a1 ack99 t7000 ftrue App 2",
                "tx Channel(3) 12 a1 ack0 t7000 ftrue App 3",
                "rx Channel(0) 13",
            ]
        );
        assert!(r.is_empty());
        // A reused slot carries nothing of the sent entry it held.
        r.push_msg(TapFrom::Contact([5; 6]), 0, 1, 0, 0, b"z");
        let s = &r.slots[usize::from(r.head)];
        assert_eq!((s.dir, s.ack, s.timeout_ms, s.flood), (0, 0, 0, false));
    }

    #[test]
    fn a_sink_without_a_sent_hook_ignores_it_and_the_text_is_wiped() {
        struct Old;
        impl TapSink for Old {
            fn message(&mut self, _m: &TapMsg<'_>) {}
            fn acked(&mut self, _ack: u32, _rtt_ms: u32) {}
            fn dropped(&mut self, _n: u16) {}
        }
        let mut r = TapRing::new();
        for i in 0..(TAP_MSGS as u32 + 3) {
            r.push_sent(&sent_msg(TapFrom::Contact([3; 6]), i, 5, b"private words"));
        }
        r.drain(&mut Old);
        for s in &r.slots {
            assert!(s.text.iter().all(|&b| b == 0), "plaintext left in a slot");
            assert_eq!(
                (s.len, s.sender_ts, s.dir, s.ack, s.timeout_ms),
                (0, 0, 0, 0, 0)
            );
        }
        // The ring counted the three that were overwritten.
        let mut r = TapRing::new();
        for i in 0..(TAP_MSGS as u32 + 3) {
            r.push_sent(&sent_msg(TapFrom::Channel(0), i, 0, b"x"));
        }
        let mut s = Rec::default();
        r.drain(&mut s);
        assert_eq!(s.dropped, 3);
    }

    #[test]
    fn a_long_sent_text_is_cut_to_the_limit() {
        let mut r = TapRing::new();
        let long = [b'a'; MAX_TEXT_LEN + 40];
        r.push_sent(&sent_msg(TapFrom::Channel(0), 1, 0, &long));
        let mut s = Both::default();
        r.drain(&mut s);
        assert!(
            s.log[0].ends_with(&std::format!(" {MAX_TEXT_LEN}")),
            "{:?}",
            s.log
        );
    }

    #[test]
    fn debug_of_the_ring_shows_no_sent_text() {
        let mut r = TapRing::new();
        r.push_sent(&sent_msg(TapFrom::Channel(0), 1, 0, b"secret words"));
        assert!(!std::format!("{r:?}").contains("secret"));
    }

    #[test]
    fn node_facts_debug_hides_the_pin() {
        let f = NodeFacts {
            ble_pin: 654_321,
            ..NodeFacts::default()
        };
        let s = std::format!("{f:?}");
        assert!(s.contains("<set>") && !s.contains("654321"), "{s}");
        assert!(std::format!("{:?}", NodeFacts::default()).contains("<none>"));
    }

    #[test]
    fn public_channel_is_recognised_by_its_psk() {
        let mut ch = GroupChannel::default();
        ch.secret[..16].copy_from_slice(&PUBLIC_PSK);
        assert!(channel_kind_is_public(&ch));
        ch.secret[20] = 1;
        assert!(!channel_kind_is_public(&ch));
        assert!(!channel_kind_is_public(&GroupChannel::default()));
    }

    // ---- SentLog and the detail records ------------------------------------------------------

    use meshcore::consts::{
        PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_GRP_TXT, PAYLOAD_TYPE_TXT_MSG, PH_TYPE_SHIFT,
        ROUTE_TYPE_DIRECT, ROUTE_TYPE_FLOOD,
    };

    fn chat_packet(ty: u8, seed: u8) -> Packet {
        let mut p = Packet::new();
        p.header = (ty << PH_TYPE_SHIFT) | ROUTE_TYPE_FLOOD;
        p.payload[..4].copy_from_slice(&[seed, 2, 3, 4]);
        p.payload_len = 4;
        p
    }

    #[test]
    fn only_chat_packets_are_remembered() {
        let mut l = SentLog::new();
        assert_eq!(
            l.record(&chat_packet(PAYLOAD_TYPE_ADVERT, 1), None, 1),
            [0; 8]
        );
        assert!(l.is_empty() && l.take_last() == [0; 8]);
        let h = l.record(&chat_packet(PAYLOAD_TYPE_GRP_TXT, 1), Some([7, 0]), 2);
        assert_ne!(h, [0; 8]);
        assert_eq!(l.take_last(), h);
        assert_eq!(l.take_last(), [0; 8], "taken once");
        let (p, codes, size) = l.get(&h).expect("kept");
        assert_eq!((p.payload[0], codes, size), (1, Some([7, 0]), 2));
        assert!(l.knows(&h) && !l.knows(&[9; 8]));
    }

    #[test]
    fn the_log_keeps_the_last_eight_and_a_repeated_packet_once() {
        let mut l = SentLog::new();
        let hs: Vec<[u8; 8]> = (0..9)
            .map(|i| l.record(&chat_packet(PAYLOAD_TYPE_TXT_MSG, i), None, 1))
            .collect();
        assert!(!l.knows(&hs[0]), "the oldest went");
        assert!(hs[1..].iter().all(|h| l.knows(h)));
        // Recording the same packet again does not use a second slot.
        l.record(&chat_packet(PAYLOAD_TYPE_TXT_MSG, 5), None, 1);
        assert!(l.knows(&hs[1]), "nothing else was evicted");
    }

    #[test]
    fn a_copy_is_heard_only_when_flooded_back_through_a_repeater() {
        let mut l = SentLog::new();
        let sent = chat_packet(PAYLOAD_TYPE_GRP_TXT, 1);
        let hash = l.record(&sent, None, 1);
        let mut echo = sent.clone();
        // No hop yet: our own transmission, not a repeat.
        assert_eq!(l.heard(&echo), None);
        echo.path[..2].copy_from_slice(&[0xAA, 0xBB]);
        echo.path_len = 2;
        let h = l.heard(&echo).expect("a repeat");
        assert_eq!((h.hash, h.hop[0], h.size), (hash, 0xBB, 1));
        // Two-byte hashes: the last hop is the last two bytes.
        echo.path[..4].copy_from_slice(&[1, 2, 3, 4]);
        echo.path_len = 0x40 | 2;
        let h = l.heard(&echo).expect("a repeat");
        assert_eq!((&h.hop[..2], h.size), (&[3u8, 4][..], 2));
        // Another packet, a direct route, or another payload type: not ours.
        let mut other = echo.clone();
        other.payload[0] = 99;
        assert_eq!(l.heard(&other), None);
        let mut direct = echo.clone();
        direct.header = (PAYLOAD_TYPE_GRP_TXT << PH_TYPE_SHIFT) | ROUTE_TYPE_DIRECT;
        assert_eq!(l.heard(&direct), None);
        let mut advert = echo.clone();
        advert.header = (PAYLOAD_TYPE_ADVERT << PH_TYPE_SHIFT) | ROUTE_TYPE_FLOOD;
        assert_eq!(l.heard(&advert), None);
        // Four-byte hashes do not exist for chat; refused rather than cut.
        echo.path_len = 0xC0 | 1;
        assert_eq!(l.heard(&echo), None);
    }

    #[test]
    fn the_ring_hands_over_the_path_the_hash_and_the_heard_copies() {
        #[derive(Default)]
        struct S {
            paths: Vec<(Vec<u8>, i16)>,
            hashes: Vec<[u8; 8]>,
            heard: Vec<TapHeard>,
            traces: Vec<TapTrace>,
        }
        impl TapSink for S {
            fn message(&mut self, m: &TapMsg<'_>) {
                self.paths.push((m.path.to_vec(), m.rssi_dbm));
            }
            fn sent(&mut self, m: &TapSent<'_>) {
                self.hashes.push(m.hash);
            }
            fn acked(&mut self, _: u32, _: u32) {}
            fn dropped(&mut self, _: u16) {}
            fn heard(&mut self, h: &TapHeard) {
                self.heard.push(*h);
            }
            fn trace(&mut self, t: &TapTrace) {
                self.traces.push(*t);
            }
        }
        let mut r = TapRing::new();
        r.push_msg(TapFrom::Channel(0), 0, 1, 2, 3, b"a");
        r.note_rx(&[1, 2, 3], -90);
        // A path longer than the ring keeps is cut; the next message starts clean.
        r.push_msg(TapFrom::Channel(0), 0, 2, 2, 3, b"b");
        r.note_rx(&[7; 40], -91);
        r.push_msg(TapFrom::Channel(0), 0, 3, 0xFF, 3, b"c");
        r.push_sent(&sent_msg(TapFrom::Channel(1), 5, 0, b"d"));
        for i in 0..(TAP_HEARD as u8 + 2) {
            r.push_heard(TapHeard {
                hash: [i; 8],
                ..TapHeard::default()
            });
        }
        let t = TapTrace {
            tag: 9,
            size: 1,
            hops: 0,
            hashes: [0; TAP_TRACE_HOPS * 3],
            snrs: [0; TAP_TRACE_HOPS],
            end_snr_x4: 4,
        };
        r.push_trace(t);
        assert!(!r.is_empty());
        let mut s = S::default();
        r.drain(&mut s);
        assert_eq!(
            s.paths,
            [(vec![1, 2, 3], -90), (vec![7; TAP_PATH], -91), (vec![], 0)]
        );
        assert_eq!(s.hashes, [[0; 8]]);
        assert_eq!(s.heard.len(), TAP_HEARD, "the oldest went when full");
        assert_eq!(s.heard[0].hash, [2; 8]);
        assert_eq!(s.traces, [t]);
        assert!(r.is_empty());
    }
}
