//! The companion's route memory, as ZephCore 1.19.0 `helpers/RouteHold.h` (ZephCore only; stock
//! MeshCore replaces a contact's route with every path return).
//!
//! - [`RouteHold`]: the contacts whose stored route carried a direct text that was acknowledged.
//!   A path return does not replace such a route until two direct texts over it in a row go
//!   unacknowledged, the app resets the path, or the contact shows it missed our ACK.
//! - [`TextRepeats`]: the texts received lately, to tell a repeat of one we already acknowledged
//!   (its ACK was lost, so the repeat's ACK is flooded).
//!
//! Both are RAM only, eight contacts or texts each, and start empty at every boot. Keys are the
//! first six bytes of the contact's public key, as ZephCore's.

use meshcore::consts::MAX_PATH_SIZE;

/// Bytes of the public key a slot is keyed by.
pub(crate) const KEY_LEN: usize = 6;

/// A route's identity: FNV-1a over the encoded path length and the path bytes it names (at most
/// [`MAX_PATH_SIZE`], and never past the end of `path`). `routeFingerprint` in ZephCore.
pub(crate) fn route_fingerprint(path: &[u8], path_len: u8) -> u32 {
    const PRIME: u32 = 16_777_619;
    let n = usize::from(path_len & 63) * (usize::from(path_len >> 6) + 1);
    let mut h = (2_166_136_261u32 ^ u32::from(path_len)).wrapping_mul(PRIME);
    for &b in path.iter().take(n.min(MAX_PATH_SIZE)) {
        h = (h ^ u32::from(b)).wrapping_mul(PRIME);
    }
    h
}

fn key_of(pub_key: &[u8]) -> [u8; KEY_LEN] {
    let mut k = [0u8; KEY_LEN];
    for (d, s) in k.iter_mut().zip(pub_key) {
        *d = *s;
    }
    k
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HoldSlot {
    key: [u8; KEY_LEN],
    fp: u32,
    proven_ms: u32,
    misses: u8,
    used: bool,
    held: bool,
}

impl HoldSlot {
    const EMPTY: Self = Self {
        key: [0; KEY_LEN],
        fp: 0,
        proven_ms: 0,
        misses: 0,
        used: false,
        held: false,
    };
}

/// The routes that delivered (`RouteHold`). Keyed by contact; the eight contacts whose route
/// was proven most recently are kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RouteHold {
    slots: [HoldSlot; Self::SLOTS],
}

impl Default for RouteHold {
    fn default() -> Self {
        Self::new()
    }
}

impl RouteHold {
    /// Contacts remembered.
    pub(crate) const SLOTS: usize = 8;
    /// Unacknowledged direct texts in a row that end a hold.
    pub(crate) const MAX_MISSES: u8 = 2;

    /// An empty table (all zero).
    pub(crate) const fn new() -> Self {
        Self {
            slots: [HoldSlot::EMPTY; Self::SLOTS],
        }
    }

    fn find(&self, pub_key: &[u8]) -> Option<usize> {
        let k = key_of(pub_key);
        self.slots.iter().position(|s| s.used && s.key == k)
    }

    /// A direct text sent to `pub_key` over route `fp` was acknowledged at `now_ms`: the route
    /// is held and its miss count cleared. A new contact takes a free slot, else the one whose
    /// route was proven longest ago.
    pub(crate) fn delivered(&mut self, pub_key: &[u8], fp: u32, now_ms: u32) {
        let i = self.find(pub_key).unwrap_or_else(|| {
            let mut i = 0;
            for k in 0..Self::SLOTS {
                if !self.slots[k].used {
                    return k;
                }
                if (self.slots[k]
                    .proven_ms
                    .wrapping_sub(self.slots[i].proven_ms) as i32)
                    < 0
                {
                    i = k;
                }
            }
            i
        });
        self.slots[i] = HoldSlot {
            key: key_of(pub_key),
            fp,
            proven_ms: now_ms,
            misses: 0,
            used: true,
            held: true,
        };
    }

    /// A direct text sent to `pub_key` over route `fp` got no ACK in time. A miss counts only
    /// against the held route; the second in a row ends the hold.
    pub(crate) fn missed(&mut self, pub_key: &[u8], fp: u32) {
        if let Some(i) = self.find(pub_key) {
            let s = &mut self.slots[i];
            if s.held && s.fp == fp {
                s.misses = s.misses.saturating_add(1);
                if s.misses >= Self::MAX_MISSES {
                    s.held = false;
                }
            }
        }
    }

    /// The route was reset, or our ACK over it was lost: no longer held.
    pub(crate) fn release(&mut self, pub_key: &[u8]) {
        if let Some(i) = self.find(pub_key) {
            self.slots[i].held = false;
        }
    }

    /// Whether a path return must leave `pub_key`'s route `fp` in place.
    pub(crate) fn holds(&self, pub_key: &[u8], fp: u32) -> bool {
        self.find(pub_key)
            .is_some_and(|i| self.slots[i].held && self.slots[i].fp == fp)
    }
}

/// What a [`TextRepeats`] slot knows of its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TextState {
    #[default]
    Free,
    /// Received once.
    Seen,
    /// Its first repeat was reported.
    Repeated,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TextSlot {
    key: [u8; KEY_LEN],
    timestamp: u32,
    state: TextState,
}

impl TextSlot {
    const EMPTY: Self = Self {
        key: [0; KEY_LEN],
        timestamp: 0,
        state: TextState::Free,
    };
}

/// The last eight texts received, by sender and timestamp (`TextRepeats`), in a ring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextRepeats {
    slots: [TextSlot; Self::SLOTS],
    next: u8,
}

impl Default for TextRepeats {
    fn default() -> Self {
        Self::new()
    }
}

impl TextRepeats {
    /// Texts remembered.
    pub(crate) const SLOTS: usize = 8;

    /// An empty ring (all zero).
    pub(crate) const fn new() -> Self {
        Self {
            slots: [TextSlot::EMPTY; Self::SLOTS],
            next: 0,
        }
    }

    /// Records a text from `pub_key` stamped `timestamp`. True only for the first repeat of a
    /// text already in the ring; a new text takes the oldest slot.
    pub(crate) fn repeat(&mut self, pub_key: &[u8], timestamp: u32) -> bool {
        let k = key_of(pub_key);
        if let Some(s) = self
            .slots
            .iter_mut()
            .find(|s| s.state != TextState::Free && s.timestamp == timestamp && s.key == k)
        {
            if s.state == TextState::Seen {
                s.state = TextState::Repeated;
                return true;
            }
            return false;
        }
        let i = usize::from(self.next) % Self::SLOTS;
        self.next = ((i + 1) % Self::SLOTS) as u8;
        self.slots[i] = TextSlot {
            key: k,
            timestamp,
            state: TextState::Seen,
        };
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOB: [u8; 32] = {
        let mut k = [0x5Au8; 32];
        k[0] = 0xB0;
        k
    };
    const ANN: [u8; 32] = {
        let mut k = [0x5Au8; 32];
        k[0] = 0xA0;
        k
    };

    /// The fingerprint of a route of `len` (encoded) whose bytes start `a, b`.
    fn fp(len: u8, a: u8, b: u8) -> u32 {
        route_fingerprint(&[a, b, 0x11, 0x22], len)
    }

    /// FNV-1a computed the long way, for the reference values below.
    fn fnv(bytes: &[u8]) -> u32 {
        let mut h: u32 = 2_166_136_261;
        for &b in bytes {
            h ^= u32::from(b);
            h = h.wrapping_mul(16_777_619);
        }
        h
    }

    // UNIT-RHOLD-001
    #[test]
    fn fingerprint_covers_the_length_byte_and_the_named_bytes_only() {
        assert_eq!(fp(1, 0x42, 0), fp(1, 0x42, 0x99)); // the byte past a 1-hop route
        assert_ne!(fp(1, 0x42, 0), fp(1, 0x43, 0));
        assert_ne!(fp(2, 0x42, 0x10), fp(2, 0x42, 0x11));
        assert_ne!(fp(0x41, 0x42, 0x10), fp(2, 0x42, 0x10)); // one 2-byte hop, two 1-byte hops
        assert_ne!(fp(0, 0, 0), fp(1, 0, 0)); // zero hops is a route of its own
        // The value is FNV-1a over the length byte, then the path bytes.
        assert_eq!(route_fingerprint(&[], 0), fnv(&[0]));
        assert_eq!(route_fingerprint(&[0x42, 0x99], 1), fnv(&[1, 0x42]));
        assert_eq!(
            route_fingerprint(&[1, 2, 3, 4], 0x42),
            fnv(&[0x42, 1, 2, 3, 4])
        );
    }

    #[test]
    fn fingerprint_reads_are_bounded() {
        // 63 hops named, 2 bytes given: only those are read
        let short = [1u8, 2];
        assert_eq!(route_fingerprint(&short, 63), fnv(&[63, 1, 2]));
        // 63 hops of 4 bytes would be 252 bytes: at most MAX_PATH_SIZE are read
        let long = [7u8; 300];
        let mut want = std::vec![0xFFu8];
        want.extend_from_slice(&[7; MAX_PATH_SIZE]);
        assert_eq!(route_fingerprint(&long, 0xFF), fnv(&want));
    }

    // UNIT-RHOLD-002
    #[test]
    fn a_route_is_held_once_it_delivered() {
        let mut h = RouteHold::new();
        assert!(!h.holds(&BOB, fp(1, 0x42, 0)));
        h.delivered(&BOB, fp(1, 0x42, 0), 1000);
        assert!(h.holds(&BOB, fp(1, 0x42, 0)));
        assert!(!h.holds(&BOB, fp(1, 0x43, 0))); // only the route that delivered
        assert!(!h.holds(&ANN, fp(1, 0x42, 0))); // only for that contact
    }

    #[test]
    fn two_misses_in_a_row_end_a_hold() {
        let mut h = RouteHold::new();
        let r = fp(1, 0x42, 0);
        h.delivered(&BOB, r, 1000);
        h.missed(&BOB, fp(1, 0x43, 0)); // sent over another route: not counted
        h.missed(&BOB, r);
        assert!(h.holds(&BOB, r)); // one miss keeps it
        h.delivered(&BOB, r, 2000); // a delivery clears the count
        h.missed(&BOB, r);
        assert!(h.holds(&BOB, r));
        h.missed(&BOB, r);
        assert!(!h.holds(&BOB, r)); // two in a row end it
        h.missed(&BOB, r); // further misses change nothing
        assert!(!h.holds(&BOB, r));
        h.delivered(&BOB, r, 3000); // a later delivery holds it again
        assert!(h.holds(&BOB, r));
    }

    #[test]
    fn a_miss_for_an_unknown_contact_or_a_released_route_is_ignored() {
        let mut h = RouteHold::new();
        h.missed(&BOB, fp(1, 1, 0));
        assert_eq!(h, RouteHold::new());
        h.delivered(&BOB, fp(1, 1, 0), 10);
        h.release(&BOB);
        h.missed(&BOB, fp(1, 1, 0));
        h.missed(&BOB, fp(1, 1, 0));
        // released, then misses do not count: a new delivery starts from zero misses
        h.delivered(&BOB, fp(1, 1, 0), 20);
        h.missed(&BOB, fp(1, 1, 0));
        assert!(h.holds(&BOB, fp(1, 1, 0)));
    }

    #[test]
    fn release_ends_a_hold_and_only_for_that_contact() {
        let mut h = RouteHold::new();
        h.delivered(&BOB, fp(1, 0x42, 0), 1000);
        h.delivered(&ANN, fp(1, 0x42, 0), 1000);
        h.release(&BOB);
        assert!(!h.holds(&BOB, fp(1, 0x42, 0)));
        assert!(h.holds(&ANN, fp(1, 0x42, 0)));
        h.release(&[9; 32]); // unknown: nothing
        assert!(h.holds(&ANN, fp(1, 0x42, 0)));
    }

    #[test]
    fn a_new_route_that_delivers_replaces_the_held_one() {
        let mut h = RouteHold::new();
        h.delivered(&BOB, fp(1, 0x42, 0), 1000);
        h.delivered(&BOB, fp(2, 0x50, 0x51), 2000);
        assert!(!h.holds(&BOB, fp(1, 0x42, 0)));
        assert!(h.holds(&BOB, fp(2, 0x50, 0x51)));
    }

    #[test]
    fn keys_are_the_first_six_bytes() {
        let mut h = RouteHold::new();
        let mut other = BOB;
        other[6] ^= 0xFF; // differs past the key: the same contact for the table
        h.delivered(&BOB, 7, 1);
        assert!(h.holds(&other, 7));
        other[5] ^= 0xFF;
        assert!(!h.holds(&other, 7));
    }

    // UNIT-RHOLD-003
    #[test]
    fn a_full_table_replaces_the_route_proven_longest_ago() {
        let mut h = RouteHold::new();
        let mut key = [0u8, 1, 2, 3, 4, 5];
        for i in 0..RouteHold::SLOTS as u8 {
            key[0] = 0x10 + i;
            h.delivered(&key, fp(1, i, 0), 1000 + u32::from(i));
        }
        key[0] = 0x10;
        h.delivered(&key, fp(1, 0, 0), 5000); // the oldest proves again: now the newest
        h.delivered(&BOB, fp(1, 0x42, 0), 6000); // replaces 0x11, now the oldest
        assert!(h.holds(&BOB, fp(1, 0x42, 0)));
        assert!(h.holds(&key, fp(1, 0, 0)));
        key[0] = 0x11;
        assert!(!h.holds(&key, fp(1, 1, 0)));
        for i in 2..RouteHold::SLOTS as u8 {
            key[0] = 0x10 + i;
            assert!(h.holds(&key, fp(1, i, 0)));
        }
    }

    #[test]
    fn a_released_slot_is_still_used_and_ages_out_by_proof_time() {
        // ZephCore frees no slot on release: the released contact is replaced only once it is
        // the one proven longest ago.
        let mut h = RouteHold::new();
        let mut key = [0u8; 6];
        for i in 0..RouteHold::SLOTS as u8 {
            key[0] = i;
            h.delivered(&key, 1, 100 + u32::from(i));
        }
        key[0] = 7;
        h.release(&key);
        h.delivered(&BOB, 2, 200);
        assert!(h.holds(&BOB, 2));
        key[0] = 0; // the oldest went, not the released one
        assert!(!h.holds(&key, 1));
        h.release(&BOB);
        key[0] = 1;
        assert!(h.holds(&key, 1));
    }

    #[test]
    fn proof_age_compares_across_a_wrap_of_the_ms_clock() {
        let mut h = RouteHold::new();
        let mut key = [0u8; 6];
        // slot 0 proven just before the wrap, the rest after it
        for i in 0..RouteHold::SLOTS as u8 {
            key[0] = i;
            let t = if i == 0 {
                u32::MAX - 5
            } else {
                u32::from(i) * 10
            };
            h.delivered(&key, 1, t);
        }
        h.delivered(&BOB, 2, 1000);
        key[0] = 0;
        assert!(!h.holds(&key, 1)); // the pre-wrap one is the oldest
        key[0] = 1;
        assert!(h.holds(&key, 1));
    }

    #[test]
    fn a_new_table_holds_nothing() {
        // RAM only: a boot starts with this
        let h = RouteHold::new();
        assert_eq!(h, RouteHold::default());
        assert!(!h.holds(&[0; 32], route_fingerprint(&[], 0)));
        let mut r = TextRepeats::new();
        assert_eq!(r, TextRepeats::default());
        assert!(!r.repeat(&[0; 32], 0)); // an all-zero key and timestamp is a new text too
        assert!(r.repeat(&[0; 32], 0));
    }

    // UNIT-RHOLD-004
    #[test]
    fn the_first_repeat_of_a_text_is_reported_once() {
        let mut r = TextRepeats::new();
        assert!(!r.repeat(&BOB, 100));
        assert!(!r.repeat(&ANN, 100));
        assert!(!r.repeat(&BOB, 101));
        assert!(r.repeat(&BOB, 100));
        assert!(!r.repeat(&BOB, 100)); // once per text
        assert!(!r.repeat(&BOB, 100));
        assert!(r.repeat(&ANN, 100));
        for t in 200..200 + TextRepeats::SLOTS as u32 {
            assert!(!r.repeat(&BOB, t));
        }
        assert!(!r.repeat(&BOB, 101)); // pushed out of the ring: a new text again
        assert!(r.repeat(&BOB, 101));
    }

    #[test]
    fn the_ring_keeps_the_last_eight_texts() {
        let mut r = TextRepeats::new();
        for t in 0..TextRepeats::SLOTS as u32 {
            assert!(!r.repeat(&BOB, t));
        }
        // all eight still known
        for t in 0..TextRepeats::SLOTS as u32 {
            assert!(r.repeat(&BOB, t));
        }
        // a ninth text takes the oldest slot (timestamp 0) and no other
        assert!(!r.repeat(&BOB, 99));
        assert!(!r.repeat(&BOB, 1)); // already reported once
        assert!(!r.repeat(&BOB, 0)); // forgotten: new again, takes the slot of 1
        assert!(r.repeat(&BOB, 0));
    }
}
