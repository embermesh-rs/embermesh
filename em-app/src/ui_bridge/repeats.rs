//! Repeats heard: which repeaters were heard re-transmitting a packet we sent.
//!
//! A flooded chat packet (a channel message, or a direct message sent as a flood) that a
//! repeater carries on comes back to us with that repeater's hash added to its path. The role
//! matches those copies by packet hash and taps each one; this table counts the distinct
//! repeaters per message, as MeshCore's "heard repeats" does. It is small and fixed: the last
//! [`SENDS`] flooded sends, up to [`em_ui::model::REPEATS_MAX`] repeaters each, so it never
//! allocates.

use em_ui::model::{MsgId, REPEATS_MAX};
use embermesh::ui_tap::TapHeard;

/// Sent messages tracked at once; the oldest goes when a new one is tracked.
pub(crate) const SENDS: usize = 8;

/// One repeater heard: the last hop of the copy's path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rep {
    pub(crate) hop: [u8; 3],
    pub(crate) size: u8,
}

/// The repeats of one sent message.
#[derive(Debug)]
pub(crate) struct Slot {
    pub(crate) id: MsgId,
    pub(crate) hash: [u8; 8],
    pub(crate) heard: heapless::Vec<Rep, REPEATS_MAX>,
    /// More distinct repeaters than [`REPEATS_MAX`] were heard.
    pub(crate) more: bool,
}

/// The table.
#[derive(Debug, Default)]
pub(crate) struct Repeats {
    slots: heapless::Vec<Slot, SENDS>,
}

impl Repeats {
    pub(crate) const fn new() -> Self {
        Self {
            slots: heapless::Vec::new(),
        }
    }

    /// Starts counting the repeats of message `id`, sent as the packet `hash`. A message
    /// tracked before starts again (a retry is a new packet); when the table is full the oldest
    /// goes.
    pub(crate) fn track(&mut self, id: MsgId, hash: [u8; 8]) {
        if hash == [0; 8] {
            return;
        }
        self.slots.retain(|s| s.id != id);
        if self.slots.is_full() {
            self.slots.remove(0);
        }
        // Cannot fail: a slot was freed above.
        let _ = self.slots.push(Slot {
            id,
            hash,
            heard: heapless::Vec::new(),
            more: false,
        });
    }

    /// Counts a copy heard. Returns the message when its count changed (a repeater not heard
    /// before for it); a repeater heard again, or a packet nobody tracks, changes nothing.
    pub(crate) fn heard(&mut self, h: &TapHeard) -> Option<MsgId> {
        let s = self.slots.iter_mut().find(|s| s.hash == h.hash)?;
        let rep = Rep {
            hop: h.hop,
            size: h.size,
        };
        if s.heard.contains(&rep) {
            return None;
        }
        if s.heard.push(rep).is_err() {
            let changed = !s.more;
            s.more = true;
            return changed.then_some(s.id);
        }
        Some(s.id)
    }

    /// The repeats of message `id`.
    pub(crate) fn get(&self, id: MsgId) -> Option<&Slot> {
        self.slots.iter().find(|s| s.id == id)
    }

    /// Forgets message `id` (it left the history).
    pub(crate) fn forget(&mut self, id: MsgId) {
        self.slots.retain(|s| s.id != id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heard(hash: u8, hop: u8) -> TapHeard {
        TapHeard {
            hash: [hash; 8],
            hop: [hop, 0, 0],
            size: 1,
            snr_x4: 0,
        }
    }

    #[test]
    fn a_repeater_counts_once_however_often_it_is_heard() {
        let mut r = Repeats::new();
        r.track(MsgId(1), [7; 8]);
        assert_eq!(r.heard(&heard(7, 0xA1)), Some(MsgId(1)));
        assert_eq!(r.heard(&heard(7, 0xA1)), None);
        assert_eq!(r.heard(&heard(7, 0xB2)), Some(MsgId(1)));
        assert_eq!(r.get(MsgId(1)).map(|s| s.heard.len()), Some(2));
    }

    #[test]
    fn the_same_hash_of_another_size_is_another_repeater() {
        let mut r = Repeats::new();
        r.track(MsgId(1), [7; 8]);
        let mut a = heard(7, 0xA1);
        r.heard(&a);
        a.size = 2;
        assert_eq!(r.heard(&a), Some(MsgId(1)));
    }

    #[test]
    fn a_packet_nobody_tracks_counts_for_nobody() {
        let mut r = Repeats::new();
        r.track(MsgId(1), [7; 8]);
        assert_eq!(r.heard(&heard(8, 0xA1)), None);
        assert_eq!(r.get(MsgId(1)).map(|s| s.heard.len()), Some(0));
        r.track(MsgId(2), [0; 8]);
        assert!(
            r.get(MsgId(2)).is_none(),
            "an unflooded send is not tracked"
        );
    }

    #[test]
    fn at_most_twelve_repeaters_are_kept_and_the_overflow_is_flagged_once() {
        let mut r = Repeats::new();
        r.track(MsgId(1), [7; 8]);
        for hop in 0..12u8 {
            assert_eq!(r.heard(&heard(7, hop)), Some(MsgId(1)));
        }
        assert_eq!(
            r.get(MsgId(1)).map(|s| (s.heard.len(), s.more)),
            Some((12, false))
        );
        assert_eq!(
            r.heard(&heard(7, 99)),
            Some(MsgId(1)),
            "the first one past the cap flags it"
        );
        assert_eq!(r.heard(&heard(7, 98)), None);
        let s = r.get(MsgId(1)).expect("tracked");
        assert_eq!((s.heard.len(), s.more), (12, true));
        assert!(
            !s.heard.iter().any(|x| x.hop[0] == 99),
            "the extra one is not kept"
        );
        // One that is already counted stays quiet even when full.
        assert_eq!(r.heard(&heard(7, 3)), None);
    }

    #[test]
    fn the_oldest_send_is_evicted_by_the_ninth() {
        let mut r = Repeats::new();
        for i in 0..9u32 {
            r.track(MsgId(i), [i as u8 + 1; 8]);
        }
        assert!(r.get(MsgId(0)).is_none(), "the first is gone");
        assert!(r.get(MsgId(1)).is_some() && r.get(MsgId(8)).is_some());
        assert_eq!(
            r.heard(&heard(1, 5)),
            None,
            "its packet is no longer counted"
        );
        assert_eq!(r.heard(&heard(9, 5)), Some(MsgId(8)));
    }

    #[test]
    fn tracking_a_message_again_starts_its_count_over() {
        let mut r = Repeats::new();
        r.track(MsgId(1), [7; 8]);
        r.heard(&heard(7, 1));
        r.track(MsgId(1), [8; 8]);
        assert_eq!(r.get(MsgId(1)).map(|s| s.heard.len()), Some(0));
        assert_eq!(
            r.heard(&heard(7, 1)),
            None,
            "the old packet no longer counts"
        );
        r.forget(MsgId(1));
        assert!(r.get(MsgId(1)).is_none());
    }
}
