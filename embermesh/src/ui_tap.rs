//! The on-device UI tap: what a role records for an on-screen chat UI, the commands that UI can
//! give it, and the read-only views of its tables (feature `ui-tap`).
//!
//! The companion records each received direct message, channel message and matched ACK in a
//! small owned ring ([`TapRing`]). The platform drains it once per mesh iteration through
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

use crate::role::Sys;
use crate::ui::UiSnap;

/// Messages the ring holds between two drains.
pub const TAP_MSGS: usize = 8;
/// ACKs the ring holds between two drains.
pub const TAP_ACKS: usize = 8;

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
    /// The text as received: untrusted bytes, not necessarily UTF-8, cut to `MAX_TEXT_LEN`.
    /// A channel message carries the sender's `"name: "` prefix.
    pub text: &'a [u8],
}

/// Takes what the ring recorded.
pub trait TapSink {
    /// A received message. The text is wiped from the ring after this returns.
    fn message(&mut self, m: &TapMsg<'_>);
    /// An ACK that matched one of the role's pending sends, with the round trip in ms.
    fn acked(&mut self, ack: u32, rtt_ms: u32);
    /// `n` entries (messages or ACKs) were lost because the ring was full.
    fn dropped(&mut self, n: u16);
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
        self.sender_ts = 0;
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
    dropped: u16,
}

impl core::fmt::Debug for TapRing {
    // No text in debug output.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TapRing")
            .field("msgs", &self.len)
            .field("acks", &self.acks.len())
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
        if usize::from(self.len) == TAP_MSGS {
            self.pop_oldest();
            self.dropped = self.dropped.saturating_add(1);
        }
        let i = (usize::from(self.head) + usize::from(self.len)) % TAP_MSGS;
        let s = &mut self.slots[i];
        let n = text.len().min(MAX_TEXT_LEN);
        (s.kind, s.id) = match from {
            TapFrom::Contact(p) => (0, p),
            TapFrom::Channel(c) => (1, [c, 0, 0, 0, 0, 0]),
        };
        s.txt_type = txt_type;
        s.sender_ts = sender_ts;
        s.path_len = path_len;
        s.snr_x4 = snr_x4;
        s.text[..n].copy_from_slice(&text[..n]);
        s.text[n..].fill(0);
        s.len = n as u8; // at most MAX_TEXT_LEN (160)
        self.len += 1;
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

    /// Hands everything recorded to `sink` (messages, then ACKs, then the drop count) and
    /// empties the ring, wiping each text in its slot.
    pub fn drain(&mut self, sink: &mut dyn TapSink) {
        while self.len > 0 {
            let s = &self.slots[usize::from(self.head)];
            sink.message(&TapMsg {
                from: s.from(),
                txt_type: s.txt_type,
                sender_ts: s.sender_ts,
                path_len: s.path_len,
                snr_x4: s.snr_x4,
                text: &s.text[..usize::from(s.len)],
            });
            self.pop_oldest();
        }
        while let Some((ack, rtt)) = self.acks.pop_front() {
            sink.acked(ack, rtt);
        }
        if self.dropped != 0 {
            sink.dropped(core::mem::take(&mut self.dropped));
        }
    }

    /// Whether nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.len == 0 && self.acks.is_empty() && self.dropped == 0
    }
}

impl Drop for TapRing {
    fn drop(&mut self) {
        for s in &mut self.slots {
            s.wipe();
        }
    }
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
    },
    /// The channel message was queued for the radio.
    ChannelSent {
        /// Its timestamp.
        ts: u32,
    },
    /// The advert was queued for the radio.
    AdvertSent,
    /// Not done.
    Refused(UiRefusal),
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

    /// A counter that moves whenever the contact or channel table may have changed.
    fn ui_tables_gen(&self) -> u32;

    /// Every contact in table order (empty and transient slots skipped).
    fn ui_for_each_contact(&mut self, f: &mut dyn FnMut(&ContactInfo));

    /// Every configured channel with its slot index.
    fn ui_for_each_channel(&mut self, f: &mut dyn FnMut(u8, &ChannelDetails));

    /// Fills `out` (`rtc_now`: the wall clock, UNIX seconds).
    fn ui_facts(&mut self, out: &mut NodeFacts, rtc_now: u32);
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    #[derive(Default)]
    struct Rec {
        msgs: Vec<(TapFrom, u32, Vec<u8>)>,
        acks: Vec<(u32, u32)>,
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
}
