//! The message history: a fixed-capacity ring on the heap, oldest evicted first.
//!
//! Every message gets the next [`MsgId`], so ids in the ring are contiguous and a lookup by id is
//! an index computation. The capacity is reserved once; a full ring overwrites its oldest slot
//! in place after wiping its text, so the ring itself leaves no text behind in freed memory.
//! Copies handed out before the eviction (`Message` values, previews, the UI's cached rows and
//! draw buffers) are not wiped.

use alloc::vec::Vec;

use em_ui::model::{ConvId, Delivery, Message, MsgId, Name, Route, TEXT_MAX};
use zeroize::Zeroize;

/// One stored message (its slot's text is wiped on eviction; copies handed out are not).
pub(crate) struct Entry {
    pub(crate) id: MsgId,
    pub(crate) conv: ConvId,
    pub(crate) outgoing: bool,
    pub(crate) sender: Name,
    /// Unix seconds: the sender's timestamp (received) or ours (sent, the send timestamp once
    /// known).
    pub(crate) time: u32,
    len: u8,
    text: [u8; TEXT_MAX],
    pub(crate) delivery: Option<Delivery>,
    pub(crate) route: Route,
    pub(crate) snr_x4: Option<i8>,
    pub(crate) sent_as_flood: bool,
    /// Outgoing: the phone app sent it through this node (it was not typed on the device).
    pub(crate) via_app: bool,
    /// Outgoing DM: the attempt last sent and whether `time` is the send timestamp (a retry
    /// reuses it).
    pub(crate) attempt: u8,
    pub(crate) ts_known: bool,
    /// Outgoing DM: the ACK of the last attempt and of the one before (0: none), so a late ACK
    /// for the attempt just before still counts. Only that one previous ACK is kept: an ACK for
    /// an attempt two or more retries back is not recognised.
    pub(crate) ack: u32,
    pub(crate) prev_ack: u32,
    /// Received: how the flood path looked (RAM only: the card's record has no field for it).
    pub(crate) rx: Option<RxPath>,
    /// Outgoing: the packet hash of the flooded packet last sent for it (all zero: none).
    pub(crate) sent_hash: [u8; 8],
    /// Outgoing, to a channel: the [`short_tag`](super::CChannel::short_tag) of that channel, because
    /// another one can take its slot (0: not known, for a message of an earlier boot).
    pub(crate) chan: u32,
    /// Outgoing: whether an app on the card proposed it, and to whom exactly.
    #[cfg(feature = "apps")]
    pub(crate) card_app: super::card_apps::CardApp,
    /// The journal uid of a message preloaded from the card (an earlier boot's); `None` for a
    /// message of this boot, whose uid is the boot nonce and its id.
    #[cfg(any(test, feature = "sd"))]
    pub(crate) old_uid: Option<u64>,
}

/// The path a received message came by, as the receive path saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RxPath {
    /// The encoded path length of the packet (hop count and hash size); `OUT_PATH_UNKNOWN`
    /// for a packet that came direct.
    pub(crate) path_len: u8,
    /// Hash bytes kept (at most [`embermesh::ui_tap::TAP_PATH`]).
    pub(crate) n: u8,
    pub(crate) bytes: [u8; embermesh::ui_tap::TAP_PATH],
    /// Receive RSSI in dBm.
    pub(crate) rssi_dbm: i16,
}

/// What a new entry is made of; the id is assigned by [`History::push`].
pub(crate) struct NewEntry<'a> {
    pub(crate) conv: ConvId,
    pub(crate) outgoing: bool,
    pub(crate) sender: Name,
    pub(crate) time: u32,
    /// Valid UTF-8, at most [`TEXT_MAX`] bytes (longer is cut at a character boundary).
    pub(crate) text: &'a str,
    pub(crate) delivery: Option<Delivery>,
    pub(crate) route: Route,
    pub(crate) snr_x4: Option<i8>,
}

impl Entry {
    /// The text.
    pub(crate) fn text(&self) -> &str {
        // Only `push` writes the text, from a `&str` cut at a character boundary.
        core::str::from_utf8(&self.text[..usize::from(self.len)]).unwrap_or("")
    }

    /// Text length in bytes.
    pub(crate) fn text_len(&self) -> usize {
        usize::from(self.len)
    }

    fn wipe(&mut self) {
        self.text.zeroize();
        self.len = 0;
    }

    /// A copy of this entry; this slot's text is wiped (moving it to another ring leaves no
    /// text behind in the old one).
    #[cfg(any(test, feature = "sd"))]
    fn take(&mut self) -> Entry {
        let e = Entry {
            id: self.id,
            conv: self.conv,
            outgoing: self.outgoing,
            sender: self.sender.clone(),
            time: self.time,
            len: self.len,
            text: self.text,
            delivery: self.delivery,
            route: self.route,
            snr_x4: self.snr_x4,
            sent_as_flood: self.sent_as_flood,
            via_app: self.via_app,
            attempt: self.attempt,
            ts_known: self.ts_known,
            ack: self.ack,
            prev_ack: self.prev_ack,
            rx: self.rx,
            sent_hash: self.sent_hash,
            chan: self.chan,
            #[cfg(feature = "apps")]
            card_app: self.card_app,
            old_uid: self.old_uid,
        };
        self.wipe();
        e
    }

    /// The UI's copy. `chan`: the tag, as in [`chan`](Self::chan), of the channel that its
    /// conversation is now.
    pub(crate) fn to_message(&self, chan: Option<u32>) -> Message {
        Message {
            id: self.id,
            conv: self.conv,
            outgoing: self.outgoing,
            sender: self.sender.clone(),
            time: self.time,
            text: super::convert::prefix(self.text()),
            delivery: self.delivery,
            route: self.route,
            snr_x4: self.snr_x4,
            sent_as_flood: self.sent_as_flood,
            via_app: self.via_app,
            other_channel: self.outgoing && chan.is_some_and(|c| c != self.chan),
            #[cfg(feature = "apps")]
            by_card_app: self.card_app != super::card_apps::CardApp::No,
        }
    }
}

/// The id of the first message of a boot. With card storage, messages preloaded from the card
/// take the ids just below it, so every id of this boot is above every preloaded one.
#[cfg(any(test, feature = "sd"))]
pub(crate) const LIVE_BASE: u32 = 1 << 20;
/// The id of the first message of a boot.
#[cfg(not(any(test, feature = "sd")))]
pub(crate) const LIVE_BASE: u32 = 1;

/// The ring.
pub(crate) struct History {
    entries: Vec<Entry>,
    cap: usize,
    /// Physical index of the oldest entry once the ring is full (0 before).
    head: usize,
    /// The id the next message gets.
    next_id: u32,
}

impl History {
    /// An empty ring of `cap` messages whose first message gets id 1.
    #[cfg(test)]
    pub(crate) fn try_new(cap: usize) -> Option<Self> {
        Self::try_new_at(cap, 1)
    }

    /// An empty ring of `cap` messages whose first message gets id `first_id`, its memory
    /// reserved now; `None` if the heap cannot give it (or `cap` is 0).
    pub(crate) fn try_new_at(cap: usize, first_id: u32) -> Option<Self> {
        if cap == 0 {
            return None;
        }
        let mut entries = Vec::new();
        entries.try_reserve_exact(cap).ok()?;
        Some(Self {
            entries,
            cap,
            head: 0,
            next_id: first_id,
        })
    }

    /// Messages held.
    #[cfg(any(test, feature = "sd"))]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Messages the ring holds at most.
    #[cfg(any(test, feature = "sd"))]
    pub(crate) fn cap(&self) -> usize {
        self.cap
    }

    /// Moves every message of `live` (in order) behind the messages of this ring. This ring
    /// must end right before `live` starts, hold both within its reserved capacity, and neither
    /// ring may have wrapped. `live` is left empty, each of its slots wiped in place. Never
    /// allocates or frees. False (nothing moved) when a condition does not hold.
    #[cfg(any(test, feature = "sd"))]
    pub(crate) fn adopt(&mut self, live: &mut History) -> bool {
        let fits = self.entries.len() + live.entries.len() <= self.cap
            && live.entries.len() < live.cap
            && self.next_id == live.first_id();
        if !fits {
            return false;
        }
        // Neither ring has wrapped: physical order is logical order.
        for e in &mut live.entries {
            self.entries.push(e.take());
        }
        self.next_id = live.next_id;
        // The moved-out slots were wiped in place; forget them (no deallocation here).
        live.entries.clear();
        true
    }

    /// Physical index of logical position `i` (0 = oldest).
    fn phys(&self, i: usize) -> usize {
        if self.entries.len() < self.cap {
            i
        } else {
            (self.head + i) % self.cap
        }
    }

    /// The id of the next message.
    #[cfg(any(test, feature = "sd"))]
    pub(crate) fn next_id(&self) -> u32 {
        self.next_id
    }

    /// The id of the oldest message held.
    pub(crate) fn first_id(&self) -> u32 {
        self.next_id.wrapping_sub(self.entries.len() as u32)
    }

    /// The ids of the oldest and the newest message held.
    #[cfg(feature = "apps")]
    pub(crate) fn range(&self) -> Option<(MsgId, MsgId)> {
        (!self.entries.is_empty())
            .then(|| (MsgId(self.first_id()), MsgId(self.next_id.wrapping_sub(1))))
    }

    /// Logical position of `id`, if held.
    fn pos(&self, id: MsgId) -> Option<usize> {
        let off = id.0.wrapping_sub(self.first_id()) as usize;
        (off < self.entries.len()).then_some(off)
    }

    /// Appends a message. When full, the oldest is wiped and replaced; its id and conversation
    /// come back so the caller can forget what referred to it.
    pub(crate) fn push(&mut self, n: NewEntry<'_>) -> (MsgId, Option<(MsgId, ConvId)>) {
        let id = MsgId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1);
        let mut e = Entry {
            id,
            conv: n.conv,
            outgoing: n.outgoing,
            sender: n.sender,
            time: n.time,
            len: 0,
            text: [0; TEXT_MAX],
            delivery: n.delivery,
            route: n.route,
            snr_x4: n.snr_x4,
            sent_as_flood: false,
            via_app: false,
            attempt: 0,
            ts_known: false,
            ack: 0,
            prev_ack: 0,
            rx: None,
            sent_hash: [0; 8],
            chan: 0,
            #[cfg(feature = "apps")]
            card_app: super::card_apps::CardApp::No,
            #[cfg(any(test, feature = "sd"))]
            old_uid: None,
        };
        // Straight from the caller's text (no temporary copy), cut at a character boundary.
        let mut len = n.text.len().min(TEXT_MAX);
        while !n.text.is_char_boundary(len) {
            len -= 1;
        }
        e.text[..len].copy_from_slice(&n.text.as_bytes()[..len]);
        e.len = len as u8; // at most TEXT_MAX (160)
        if self.entries.len() < self.cap {
            // Within the reserved capacity: no reallocation.
            self.entries.push(e);
            return (id, None);
        }
        let evicted = self.evict_oldest();
        let slot = self.head;
        self.entries[slot] = e;
        self.head = (self.head + 1) % self.cap;
        (id, Some(evicted))
    }

    /// Wipes the oldest slot of a full ring before it is reused.
    fn evict_oldest(&mut self) -> (MsgId, ConvId) {
        let e = &mut self.entries[self.head];
        e.wipe();
        (e.id, e.conv)
    }

    /// The message with this id.
    pub(crate) fn get(&self, id: MsgId) -> Option<&Entry> {
        let p = self.phys(self.pos(id)?);
        self.entries.get(p)
    }

    /// The message with this id, mutably.
    pub(crate) fn get_mut(&mut self, id: MsgId) -> Option<&mut Entry> {
        let p = self.phys(self.pos(id)?);
        self.entries.get_mut(p)
    }

    /// The outgoing message waiting for `ack` (newest first).
    pub(crate) fn find_ack(&mut self, ack: u32) -> Option<&mut Entry> {
        if ack == 0 {
            return None;
        }
        let n = self.entries.len();
        let i = (0..n).rev().map(|i| self.phys(i)).find(|&p| {
            let e = &self.entries[p];
            e.outgoing && (e.ack == ack || e.prev_ack == ack)
        })?;
        self.entries.get_mut(i)
    }

    /// Whether one of the newest `scan` messages is an incoming one in `conv` with this
    /// timestamp and text (a peer's retry of a message already shown).
    pub(crate) fn has_recent(&self, conv: ConvId, time: u32, text: &str, scan: usize) -> bool {
        let n = self.entries.len();
        (n.saturating_sub(scan)..n).rev().any(|i| {
            let e = &self.entries[self.phys(i)];
            !e.outgoing && e.conv == conv && e.time == time && e.text() == text
        })
    }

    /// The newest of the last `scan` messages that the phone app sent in `conv` with this
    /// timestamp and text (the app's retry of a message already shown).
    pub(crate) fn find_app_send(
        &self,
        conv: ConvId,
        time: u32,
        text: &str,
        scan: usize,
    ) -> Option<MsgId> {
        let n = self.entries.len();
        (n.saturating_sub(scan)..n)
            .rev()
            .map(|i| &self.entries[self.phys(i)])
            .find(|e| e.via_app && e.conv == conv && e.time == time && e.text() == text)
            .map(|e| e.id)
    }

    /// Whether `id` is held or is the next id (the end of the ring).
    fn held_or_end(&self, id: u32) -> bool {
        id.wrapping_sub(self.first_id()) as usize <= self.entries.len()
    }

    /// The exclusive end id of a page that ends before `before` (or at the newest).
    pub(crate) fn end_before(&self, before: Option<MsgId>) -> u32 {
        match before {
            None => self.next_id,
            Some(b) if self.held_or_end(b.0) => b.0,
            // Newer than anything held: everything is before it; older: nothing is.
            Some(b) if b.0.wrapping_sub(self.next_id) < u32::MAX / 2 => self.next_id,
            Some(_) => self.first_id(),
        }
    }

    /// One bounded step of the backward walk of a page: moves `cur` back over at most `chunk`
    /// ids, counting the messages of `conv` in `found`. Done (true) once `found` reached `max`
    /// (`cur` is then the oldest message of the page) or the oldest message was passed.
    pub(crate) fn scan_back(
        &self,
        conv: ConvId,
        cur: &mut u32,
        found: &mut usize,
        max: usize,
        chunk: usize,
    ) -> bool {
        let first = self.first_id();
        if !self.held_or_end(*cur) {
            // Evicted meanwhile: the page starts at the oldest message held.
            *cur = first;
            return true;
        }
        for _ in 0..chunk {
            if *found >= max || *cur == first {
                return true;
            }
            *cur = cur.wrapping_sub(1);
            if self.get(MsgId(*cur)).is_some_and(|e| e.conv == conv) {
                *found += 1;
            }
        }
        *found >= max || *cur == first
    }

    /// One bounded step of the forward copy of a page: copies the messages of `conv` from
    /// `cur` up to (not including) `end` into `out`, until `out` is full or `chunk` ids were
    /// looked at. `chan`: see [`Entry::to_message`]. Never grows `out` past its capacity. Done (true) once `cur` reached `end`.
    pub(crate) fn copy_forward(
        &self,
        conv: ConvId,
        chan: Option<u32>,
        cur: &mut u32,
        end: u32,
        out: &mut Vec<Message>,
        chunk: usize,
    ) -> bool {
        if !self.held_or_end(*cur) {
            *cur = self.first_id();
        }
        for _ in 0..chunk {
            // Signed distance on the wrapping id counter.
            if (end.wrapping_sub(*cur) as i32) <= 0 {
                return true;
            }
            if out.len() == out.capacity() {
                return false;
            }
            if let Some(e) = self.get(MsgId(*cur))
                && e.conv == conv
            {
                out.push(e.to_message(chan));
            }
            *cur = cur.wrapping_add(1);
        }
        (end.wrapping_sub(*cur) as i32) <= 0
    }

    /// Up to `max` messages of `conv` before `before` (or the newest), handed to `f` oldest
    /// first, in one pass. Returns how many. The bridge pages in bounded steps instead
    /// ([`scan_back`](Self::scan_back), [`copy_forward`](Self::copy_forward)); this is the
    /// reference its tests compare against.
    #[cfg(test)]
    pub(crate) fn messages(
        &self,
        conv: ConvId,
        before: Option<MsgId>,
        max: usize,
        f: &mut dyn FnMut(&Entry),
    ) -> usize {
        let n = self.entries.len();
        let end = match before {
            None => n,
            Some(b) => match self.pos(b) {
                Some(p) => p,
                // Newer than anything held: everything is before it; older: nothing is.
                None if b.0.wrapping_sub(self.next_id) < u32::MAX / 2 => n,
                None => 0,
            },
        };
        if max == 0 {
            return 0;
        }
        // Walk back to the start of the window, then hand it over forwards.
        let mut start = end;
        let mut found = 0;
        while start > 0 && found < max {
            start -= 1;
            if self.entries[self.phys(start)].conv == conv {
                found += 1;
            }
        }
        for i in start..end {
            let e = &self.entries[self.phys(i)];
            if e.conv == conv {
                f(e);
            }
        }
        found
    }

    /// The raw text bytes of the slot holding logical position `i` (tests check the wipe).
    #[cfg(test)]
    fn raw_text(&self, i: usize) -> &[u8; TEXT_MAX] {
        &self.entries[self.phys(i)].text
    }
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    fn rx<'a>(conv: ConvId, text: &'a str) -> NewEntry<'a> {
        NewEntry {
            conv,
            outgoing: false,
            sender: Name::new(),
            time: 1,
            text,
            delivery: None,
            route: Route::Unknown,
            snr_x4: None,
        }
    }

    const A: ConvId = ConvId::Channel(0);
    const B: ConvId = ConvId::Dm([1; 6]);

    fn texts(h: &History, conv: ConvId, before: Option<MsgId>, max: usize) -> Vec<String> {
        let mut v = Vec::new();
        let n = h.messages(conv, before, max, &mut |e| v.push(e.text().into()));
        assert_eq!(n, v.len());
        v
    }
    use std::string::String;

    #[test]
    fn zero_capacity_is_refused() {
        assert!(History::try_new(0).is_none());
    }

    #[test]
    fn ids_are_contiguous_and_lookups_work() {
        let mut h = History::try_new(4).expect("alloc");
        let (a, _) = h.push(rx(A, "a"));
        let (b, _) = h.push(rx(B, "b"));
        assert_eq!(b.0, a.0 + 1);
        assert_eq!(h.get(a).map(Entry::text), Some("a"));
        assert!(h.get(MsgId(b.0 + 1)).is_none());
        assert!(h.get(MsgId(0)).is_none());
        let e = h.get_mut(b).expect("held");
        e.ack = 77;
        assert!(
            h.find_ack(77).is_none(),
            "only own messages wait for an ACK"
        );
        h.get_mut(b).expect("held").outgoing = true;
        assert_eq!(h.find_ack(77).map(|e| e.id), Some(b));
        assert!(h.find_ack(0).is_none(), "0 is no ACK");
    }

    #[test]
    fn eviction_is_oldest_first_and_wipes_the_text() {
        let mut h = History::try_new(3).expect("alloc");
        let (first, _) = h.push(rx(A, "secret one"));
        h.push(rx(B, "two"));
        h.push(rx(A, "three"));
        assert_eq!(h.len(), 3);
        // The wipe on its own: the oldest slot is all zero before it is reused.
        let (id, conv) = h.evict_oldest();
        assert_eq!((id, conv), (first, A));
        assert!(h.raw_text(0).iter().all(|&b| b == 0));
        let (four, ev) = h.push(rx(B, "four"));
        assert_eq!(ev, Some((first, A)));
        assert!(h.get(first).is_none(), "evicted");
        assert_eq!(h.get(four).map(Entry::text), Some("four"));
        assert_eq!(h.len(), 3);
        assert_eq!(texts(&h, A, None, 10), ["three"]);
        assert_eq!(texts(&h, B, None, 10), ["two", "four"]);
        // Many more wraps keep order and capacity.
        for i in 0..10 {
            h.push(rx(A, if i % 2 == 0 { "x" } else { "y" }));
        }
        assert_eq!(texts(&h, A, None, 10), ["y", "x", "y"]);
        assert!(texts(&h, B, None, 10).is_empty());
    }

    #[test]
    fn paging_before_an_id_hands_out_oldest_first() {
        let mut h = History::try_new(10).expect("alloc");
        let mut ids = Vec::new();
        for t in ["1", "2", "3", "4", "5"] {
            ids.push(h.push(rx(A, t)).0);
            h.push(rx(B, "other"));
        }
        assert_eq!(texts(&h, A, None, 2), ["4", "5"]);
        assert_eq!(texts(&h, A, Some(ids[3]), 2), ["2", "3"]);
        assert_eq!(texts(&h, A, Some(ids[0]), 5), Vec::<String>::new());
        assert_eq!(texts(&h, A, None, 0), Vec::<String>::new());
        assert_eq!(texts(&h, A, Some(MsgId(10_000)), 1), ["5"], "a future id");
    }

    #[test]
    fn adopt_moves_live_messages_behind_older_ones_and_wipes_their_slots() {
        let mut live = History::try_new_at(4, 10).expect("alloc");
        live.push(rx(A, "live one"));
        live.push(rx(B, "live two"));
        let mut gap = History::try_new_at(4, 5).expect("alloc");
        assert!(!gap.adopt(&mut live), "must end where the live ids start");
        let mut older = History::try_new_at(4, 8).expect("alloc");
        older.push(rx(A, "o1"));
        older.push(rx(B, "o2"));
        assert!(older.adopt(&mut live));
        assert_eq!((older.len(), live.len()), (4, 0));
        assert_eq!(older.first_id(), 8);
        assert_eq!(older.get(MsgId(10)).map(Entry::text), Some("live one"));
        assert_eq!(texts(&older, B, None, 10), ["o2", "live two"]);
        // The next message follows the live ones, and the ring evicts as before.
        let (id, ev) = older.push(rx(A, "next"));
        assert_eq!((id, ev), (MsgId(12), Some((MsgId(8), A))));
        // Too many to fit together.
        let mut small = History::try_new_at(2, 1).expect("alloc");
        small.push(rx(A, "x"));
        let mut more = History::try_new_at(2, 2).expect("alloc");
        more.push(rx(A, "y"));
        more.push(rx(A, "z"));
        assert!(!small.adopt(&mut more));
        assert_eq!(more.len(), 2, "nothing moved");
    }

    #[test]
    fn take_copies_an_entry_and_wipes_its_slot() {
        let mut h = History::try_new(2).expect("alloc");
        let (id, _) = h.push(rx(A, "private words"));
        let e = h.entries[0].take();
        assert_eq!((e.id, e.text()), (id, "private words"));
        assert!(h.raw_text(0).iter().all(|&b| b == 0));
        assert_eq!(h.get(id).map(Entry::text_len), Some(0));
    }

    #[test]
    fn long_text_is_cut_at_a_character_boundary() {
        let mut h = History::try_new(2).expect("alloc");
        let s: String = core::iter::repeat_n('\u{e9}', 100).collect(); // 200 bytes
        let (id, _) = h.push(rx(A, &s));
        let e = h.get(id).expect("held");
        assert_eq!(e.text_len(), 160);
        assert!(e.text().chars().all(|c| c == '\u{e9}'));
        assert_eq!(e.to_message(None).text.as_str(), e.text());
    }
}
