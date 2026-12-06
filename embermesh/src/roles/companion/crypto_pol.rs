//! The companion's crypto policy table (experimental `crypto-v2` feature): which envelope each
//! contact and channel is sent, and which ones are accepted from it, and its `/crypto_pol` file.
//! Pure: no clock, no I/O, no allocation.
//!
//! Peers are keyed by 8-byte prefixes, as the find-me allow list is:
//!
//! - a contact by the first 8 bytes of its public key;
//! - a channel by `SHA-256("emc-pol" ‖ secret)[..8]`, a hash of the secret under a label of
//!   its own, so the key on flash is neither the channel's secret nor its on-air hash.
//!
//! A peer without an entry is legacy (send V1, accept both). The table stores the other
//! policies, `v2` and `v2only`, and an explicit "legacy, pinned" for a contact the user set to
//! legacy: a pinned contact is never upgraded automatically.
//!
//! The `/crypto_pol` file is untrusted input: [`CryptoPolTable::load_file`] is bounds-checked,
//! never panics, and refuses the whole file (the table stays empty, every peer legacy) on any
//! defect.

use heapless::Vec;
use meshcore::envelope::CryptoPolicy;
use sha2::{Digest, Sha256};

/// Most entries in the table (contacts and channels together).
pub const CRYPTO_POL_MAX: usize = 32;
/// Most entries automatic upgrades may hold. The rest of the table is kept for the user's own
/// settings, so peers that speak v2 cannot crowd them out: an upgrade past this, or into a full
/// table, evicts the oldest automatic entry, and so does a user setting into a full table.
pub const CRYPTO_POL_AUTO_MAX: usize = 16;
/// Key bytes kept per entry.
pub const CRYPTO_POL_KEY: usize = 8;
/// First four bytes of `/crypto_pol`.
pub const CRYPTO_POL_MAGIC: [u8; 4] = *b"EMC1";
/// Bytes per entry in the file: kind, key, policy.
const ENTRY_LEN: usize = 1 + CRYPTO_POL_KEY + 1;
/// Largest `/crypto_pol`: magic, count, entries.
pub const CRYPTO_POL_FILE_MAX: usize = 4 + 1 + CRYPTO_POL_MAX * ENTRY_LEN;
/// The label hashed in front of a channel secret for its table key.
const CHANNEL_LABEL: &[u8] = b"emc-pol";

/// A message from a legacy contact upgrades it only when its timestamp is at most this far from
/// our clock (and the clock is valid). It keeps a recorded v2 packet, replayed or reflected
/// later, from upgrading a contact.
pub const UPGRADE_WINDOW_S: u32 = 300;

/// Contacts whose last message timestamp is remembered for the upgrade check (RAM only).
pub const LAST_TS_SLOTS: usize = 16;

/// What an entry is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerKind {
    /// A contact, keyed by its public key prefix.
    Contact = 0,
    /// A channel, keyed by [`channel_key`].
    Channel = 1,
}

impl PeerKind {
    const fn from_u8(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Contact),
            1 => Some(Self::Channel),
            _ => None,
        }
    }
}

/// A policy as stored in the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stored {
    /// Send v2, accept both.
    V2 = 1,
    /// Send v2, refuse v1.
    V2Only = 2,
    /// Legacy, set by the user: never upgraded automatically.
    LegacyPinned = 3,
    /// v2, set by an automatic upgrade (as [`V2`](Self::V2), but it may be evicted to make room:
    /// see [`CRYPTO_POL_AUTO_MAX`]).
    AutoV2 = 4,
}

impl Stored {
    const fn from_u8(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::V2),
            2 => Some(Self::V2Only),
            3 => Some(Self::LegacyPinned),
            4 => Some(Self::AutoV2),
            _ => None,
        }
    }

    /// The policy this entry applies.
    pub const fn policy(self) -> CryptoPolicy {
        match self {
            Self::V2 | Self::AutoV2 => CryptoPolicy::V2,
            Self::V2Only => CryptoPolicy::V2Only,
            Self::LegacyPinned => CryptoPolicy::Legacy,
        }
    }
}

/// One table entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Contact or channel.
    pub kind: PeerKind,
    /// The 8-byte key (see the module docs).
    pub key: [u8; CRYPTO_POL_KEY],
    /// The stored policy.
    pub stored: Stored,
}

/// The table has no room for another entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolFull;

/// The table key of a channel: `SHA-256("emc-pol" ‖ secret)[..8]`.
pub fn channel_key(secret: &[u8; 32]) -> [u8; CRYPTO_POL_KEY] {
    let mut h = Sha256::new();
    h.update(CHANNEL_LABEL);
    h.update(secret);
    let d = h.finalize();
    let mut k = [0u8; CRYPTO_POL_KEY];
    k.copy_from_slice(&d[..CRYPTO_POL_KEY]);
    k
}

/// The table key of a contact: its public key prefix.
pub fn contact_key(pub_key: &[u8; 32]) -> [u8; CRYPTO_POL_KEY] {
    let mut k = [0u8; CRYPTO_POL_KEY];
    k.copy_from_slice(&pub_key[..CRYPTO_POL_KEY]);
    k
}

/// The policy table. All bytes are zero when empty.
#[derive(Debug, Default)]
pub struct CryptoPolTable {
    entries: Vec<Entry, CRYPTO_POL_MAX>,
    dirty: bool,
}

impl CryptoPolTable {
    /// An empty table: every peer is legacy.
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
            dirty: false,
        }
    }

    fn position(&self, kind: PeerKind, key: &[u8; CRYPTO_POL_KEY]) -> Option<usize> {
        self.entries
            .iter()
            .position(|e| e.kind == kind && e.key == *key)
    }

    /// The stored entry for a peer, if any.
    pub fn stored(&self, kind: PeerKind, key: &[u8; CRYPTO_POL_KEY]) -> Option<Stored> {
        self.position(kind, key).map(|i| self.entries[i].stored)
    }

    /// The policy for a peer: legacy when it has no entry.
    pub fn get(&self, kind: PeerKind, key: &[u8; CRYPTO_POL_KEY]) -> CryptoPolicy {
        self.stored(kind, key)
            .map_or(CryptoPolicy::Legacy, Stored::policy)
    }

    /// Sets a peer's policy at the user's request. A contact set to legacy is stored as
    /// [`Stored::LegacyPinned`]; a channel set to legacy loses its entry (channels are never
    /// upgraded automatically, so there is nothing to pin).
    ///
    /// # Errors
    ///
    /// [`PolFull`] when the peer has no entry and the table is full; nothing changes.
    pub fn set(
        &mut self,
        kind: PeerKind,
        key: &[u8; CRYPTO_POL_KEY],
        policy: CryptoPolicy,
    ) -> Result<(), PolFull> {
        let stored = match (kind, policy) {
            (PeerKind::Channel, CryptoPolicy::Legacy) => None,
            (PeerKind::Contact, CryptoPolicy::Legacy) => Some(Stored::LegacyPinned),
            (_, CryptoPolicy::V2) => Some(Stored::V2),
            (_, CryptoPolicy::V2Only) => Some(Stored::V2Only),
        };
        match (self.position(kind, key), stored) {
            (Some(i), None) => {
                self.entries.remove(i);
                self.dirty = true;
            }
            (Some(i), Some(s)) => {
                if self.entries[i].stored != s {
                    self.entries[i].stored = s;
                    self.dirty = true;
                }
            }
            (None, None) => {}
            (None, Some(s)) => {
                if self.entries.is_full() && !self.evict_oldest_auto() {
                    return Err(PolFull);
                }
                self.entries
                    .push(Entry {
                        kind,
                        key: *key,
                        stored: s,
                    })
                    .map_err(|_| PolFull)?;
                self.dirty = true;
            }
        }
        Ok(())
    }

    /// Removes a peer's entry, if any (it is then legacy, not pinned). Returns whether there was
    /// one.
    pub fn remove(&mut self, kind: PeerKind, key: &[u8; CRYPTO_POL_KEY]) -> bool {
        let Some(i) = self.position(kind, key) else {
            return false;
        };
        self.entries.remove(i);
        self.dirty = true;
        true
    }

    /// Removes every entry of `kind` whose key starts with `prefix` (at least 4 bytes; bytes
    /// past 8 are ignored). Returns whether any was removed.
    pub fn remove_prefix(&mut self, kind: PeerKind, prefix: &[u8]) -> bool {
        if prefix.len() < 4 {
            return false;
        }
        let p = &prefix[..prefix.len().min(CRYPTO_POL_KEY)];
        let before = self.entries.len();
        self.entries
            .retain(|e| e.kind != kind || !e.key.starts_with(p));
        let removed = self.entries.len() != before;
        self.dirty |= removed;
        removed
    }

    /// Empties the table (every peer legacy) and marks it for saving.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.dirty = true;
    }

    fn autos(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.stored == Stored::AutoV2)
            .count()
    }

    /// Drops the oldest automatic entry; false when there is none.
    fn evict_oldest_auto(&mut self) -> bool {
        match self.entries.iter().position(|e| e.stored == Stored::AutoV2) {
            Some(i) => {
                self.entries.remove(i);
                true
            }
            None => false,
        }
    }

    /// Upgrades a legacy contact to v2 after a verified, fresh v2 message from it, as a
    /// [`Stored::AutoV2`] entry. Only a contact without an entry moves: a pinned or already-v2
    /// contact does not. With [`CRYPTO_POL_AUTO_MAX`] automatic entries, or a full table, the
    /// oldest automatic entry is evicted first; a table full of the user's own entries takes no
    /// upgrade. Returns whether it moved.
    pub fn auto_upgrade(&mut self, key: &[u8; CRYPTO_POL_KEY]) -> bool {
        if self.position(PeerKind::Contact, key).is_some() {
            return false;
        }
        if (self.autos() >= CRYPTO_POL_AUTO_MAX || self.entries.is_full())
            && !self.evict_oldest_auto()
        {
            return false;
        }
        let e = Entry {
            kind: PeerKind::Contact,
            key: *key,
            stored: Stored::AutoV2,
        };
        if self.entries.push(e).is_err() {
            return false;
        }
        self.dirty = true;
        true
    }

    /// The entries, in the order they were added.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// True once after the table changed (the caller then saves `/crypto_pol`).
    pub fn take_dirty(&mut self) -> bool {
        core::mem::take(&mut self.dirty)
    }

    /// Writes the `/crypto_pol` image; returns its length.
    pub fn encode_file(&self, out: &mut [u8; CRYPTO_POL_FILE_MAX]) -> usize {
        out[..4].copy_from_slice(&CRYPTO_POL_MAGIC);
        // At most CRYPTO_POL_MAX (32), so the cast is exact.
        out[4] = self.entries.len() as u8;
        let mut n = 5;
        for e in &self.entries {
            out[n] = e.kind as u8;
            out[n + 1..n + 1 + CRYPTO_POL_KEY].copy_from_slice(&e.key);
            out[n + 1 + CRYPTO_POL_KEY] = e.stored as u8;
            n += ENTRY_LEN;
        }
        n
    }

    /// Loads a `/crypto_pol` image. A bad magic, count, length, kind or policy, or a peer listed
    /// twice, leaves the table empty (every peer legacy) and returns false.
    pub fn load_file(&mut self, data: &[u8]) -> bool {
        self.entries.clear();
        self.dirty = false;
        if !self.parse(data) {
            self.entries.clear();
            return false;
        }
        true
    }

    fn parse(&mut self, data: &[u8]) -> bool {
        let Some((head, rest)) = data.split_first_chunk::<4>() else {
            return false;
        };
        let Some((&count, body)) = rest.split_first() else {
            return false;
        };
        let count = usize::from(count);
        if *head != CRYPTO_POL_MAGIC || count > CRYPTO_POL_MAX || body.len() != count * ENTRY_LEN {
            return false;
        }
        for rec in body.as_chunks::<ENTRY_LEN>().0 {
            let (Some(kind), Some(stored)) = (
                PeerKind::from_u8(rec[0]),
                Stored::from_u8(rec[ENTRY_LEN - 1]),
            ) else {
                return false;
            };
            // Legacy-pinned means nothing for a channel; such a file was not written by us.
            // Pins and automatic upgrades are for contacts only; such a file was not written by us.
            if kind == PeerKind::Channel && matches!(stored, Stored::LegacyPinned | Stored::AutoV2)
            {
                return false;
            }
            let mut key = [0u8; CRYPTO_POL_KEY];
            key.copy_from_slice(&rec[1..1 + CRYPTO_POL_KEY]);
            if self.position(kind, &key).is_some() {
                return false;
            }
            // Cannot fail: at most `count` <= capacity entries are pushed.
            let _ = self.entries.push(Entry { kind, key, stored });
        }
        true
    }
}

/// Whether a message stamped `ts` is fresh enough to upgrade its sender: the clock is valid,
/// `ts` is within [`UPGRADE_WINDOW_S`] of it, and `ts` is newer than the last message accepted
/// from that contact (`newer_than_last`).
pub fn fresh_for_upgrade(clock_valid: bool, rtc_now: u32, ts: u32, newer_than_last: bool) -> bool {
    clock_valid && newer_than_last && rtc_now.abs_diff(ts) <= UPGRADE_WINDOW_S
}

/// The timestamp of the last message accepted from each of the most recently heard contacts.
/// RAM only; the least recently used contact is forgotten when it is full. All bytes are zero
/// when empty.
#[derive(Debug)]
pub struct LastTs {
    /// `(key, timestamp, use stamp)`; a use stamp of 0 is a free slot.
    slots: [([u8; CRYPTO_POL_KEY], u32, u32); LAST_TS_SLOTS],
    clock: u32,
}

impl Default for LastTs {
    fn default() -> Self {
        Self::new()
    }
}

impl LastTs {
    /// Nothing remembered.
    pub const fn new() -> Self {
        Self {
            slots: [([0; CRYPTO_POL_KEY], 0, 0); LAST_TS_SLOTS],
            clock: 0,
        }
    }

    /// Whether `ts` is later than the last timestamp noted for `key` (true for a contact not
    /// remembered).
    pub fn is_newer(&self, key: &[u8; CRYPTO_POL_KEY], ts: u32) -> bool {
        self.slots
            .iter()
            .find(|s| s.2 != 0 && s.0 == *key)
            .is_none_or(|s| ts > s.1)
    }

    /// Notes a message stamped `ts` from `key`; the remembered value only moves forward.
    pub fn note(&mut self, key: &[u8; CRYPTO_POL_KEY], ts: u32) {
        self.clock = self.clock.wrapping_add(1).max(1);
        let clock = self.clock;
        let slots = &self.slots;
        let i = slots
            .iter()
            .position(|s| s.2 != 0 && s.0 == *key)
            .or_else(|| slots.iter().position(|s| s.2 == 0))
            .or_else(|| (0..LAST_TS_SLOTS).max_by_key(|&i| clock.wrapping_sub(slots[i].2)))
            .unwrap_or(0);
        let s = &mut self.slots[i];
        let keep = s.2 != 0 && s.0 == *key && s.1 > ts;
        *s = (*key, if keep { s.1 } else { ts }, clock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: [u8; 8] = [0xA1; 8];
    const B: [u8; 8] = [0xB2; 8];

    #[test]
    fn empty_table_is_legacy_everywhere() {
        let t = CryptoPolTable::new();
        assert_eq!(t.get(PeerKind::Contact, &A), CryptoPolicy::Legacy);
        assert_eq!(t.get(PeerKind::Channel, &A), CryptoPolicy::Legacy);
        assert_eq!(t.stored(PeerKind::Contact, &A), None);
    }

    #[test]
    fn set_get_and_kinds_are_separate() {
        let mut t = CryptoPolTable::new();
        t.set(PeerKind::Contact, &A, CryptoPolicy::V2).unwrap();
        assert!(t.take_dirty());
        assert_eq!(t.get(PeerKind::Contact, &A), CryptoPolicy::V2);
        assert_eq!(t.get(PeerKind::Channel, &A), CryptoPolicy::Legacy);
        // The same value again changes nothing.
        t.set(PeerKind::Contact, &A, CryptoPolicy::V2).unwrap();
        assert!(!t.take_dirty());
        t.set(PeerKind::Contact, &A, CryptoPolicy::V2Only).unwrap();
        assert!(t.take_dirty());
        assert_eq!(t.get(PeerKind::Contact, &A), CryptoPolicy::V2Only);
        // A contact set to legacy is pinned.
        t.set(PeerKind::Contact, &A, CryptoPolicy::Legacy).unwrap();
        assert_eq!(t.stored(PeerKind::Contact, &A), Some(Stored::LegacyPinned));
        assert_eq!(t.get(PeerKind::Contact, &A), CryptoPolicy::Legacy);
        // A channel set to legacy loses its entry.
        t.set(PeerKind::Channel, &B, CryptoPolicy::V2).unwrap();
        assert_eq!(t.entries().len(), 2);
        t.take_dirty();
        t.set(PeerKind::Channel, &B, CryptoPolicy::Legacy).unwrap();
        assert!(t.take_dirty());
        assert_eq!(t.stored(PeerKind::Channel, &B), None);
        t.set(PeerKind::Channel, &B, CryptoPolicy::Legacy).unwrap();
        assert!(!t.take_dirty(), "removing nothing changes nothing");
        t.remove(PeerKind::Contact, &A);
        assert!(t.take_dirty());
        assert_eq!(t.stored(PeerKind::Contact, &A), None);
        t.remove(PeerKind::Contact, &A);
        assert!(!t.take_dirty());
    }

    #[test]
    fn auto_upgrade_only_moves_an_unlisted_contact() {
        let mut t = CryptoPolTable::new();
        assert!(t.auto_upgrade(&A));
        assert!(t.take_dirty());
        assert_eq!(t.stored(PeerKind::Contact, &A), Some(Stored::AutoV2));
        assert_eq!(t.get(PeerKind::Contact, &A), CryptoPolicy::V2);
        assert!(!t.auto_upgrade(&A), "already v2");
        // The user's own v2 makes it a user entry.
        t.set(PeerKind::Contact, &A, CryptoPolicy::V2).unwrap();
        assert_eq!(t.stored(PeerKind::Contact, &A), Some(Stored::V2));
        t.set(PeerKind::Contact, &B, CryptoPolicy::Legacy).unwrap();
        t.take_dirty();
        assert!(!t.auto_upgrade(&B), "pinned");
        assert!(!t.take_dirty());
        assert_eq!(t.get(PeerKind::Contact, &B), CryptoPolicy::Legacy);
        t.set(PeerKind::Contact, &B, CryptoPolicy::V2Only).unwrap();
        assert!(!t.auto_upgrade(&B), "never down or sideways");
        assert_eq!(t.get(PeerKind::Contact, &B), CryptoPolicy::V2Only);
    }

    #[test]
    fn full_table_refuses_new_entries_and_upgrades() {
        let mut t = CryptoPolTable::new();
        for i in 0..CRYPTO_POL_MAX as u8 {
            t.set(PeerKind::Contact, &[i; 8], CryptoPolicy::V2).unwrap();
        }
        t.take_dirty();
        assert_eq!(
            t.set(PeerKind::Contact, &[0xEE; 8], CryptoPolicy::V2),
            Err(PolFull)
        );
        assert_eq!(
            t.set(PeerKind::Channel, &[0xEE; 8], CryptoPolicy::V2Only),
            Err(PolFull)
        );
        assert!(!t.auto_upgrade(&[0xEE; 8]));
        assert!(!t.take_dirty());
        assert_eq!(t.get(PeerKind::Contact, &[0xEE; 8]), CryptoPolicy::Legacy);
        // An existing entry still changes, and removing a channel frees a slot.
        t.set(PeerKind::Contact, &[3; 8], CryptoPolicy::V2Only)
            .unwrap();
        assert_eq!(t.get(PeerKind::Contact, &[3; 8]), CryptoPolicy::V2Only);
    }

    #[test]
    fn automatic_upgrades_use_at_most_their_share() {
        let mut t = CryptoPolTable::new();
        // Outsiders speaking v2: only CRYPTO_POL_AUTO_MAX entries, the oldest evicted.
        for i in 0..40u8 {
            assert!(t.auto_upgrade(&[i; 8]));
        }
        let autos: std::vec::Vec<u8> = t.entries().iter().map(|e| e.key[0]).collect();
        assert_eq!(autos.len(), CRYPTO_POL_AUTO_MAX);
        assert_eq!(
            autos[0],
            40 - CRYPTO_POL_AUTO_MAX as u8,
            "oldest evicted first"
        );
        // The user's entries still fit: the other half is theirs, and past it they evict
        // automatic entries.
        for i in 0..CRYPTO_POL_MAX as u8 {
            t.set(PeerKind::Channel, &[i; 8], CryptoPolicy::V2Only)
                .unwrap();
        }
        assert_eq!(t.entries().len(), CRYPTO_POL_MAX);
        assert!(t.entries().iter().all(|e| e.stored == Stored::V2Only));
        // A table full of user entries takes no upgrade and no further user entry.
        assert!(!t.auto_upgrade(&[0xEE; 8]));
        assert_eq!(
            t.set(PeerKind::Contact, &[0xEE; 8], CryptoPolicy::V2),
            Err(PolFull)
        );
        // An upgrade into a full table with automatic entries evicts the oldest of them.
        let mut t = CryptoPolTable::new();
        for i in 0..(CRYPTO_POL_MAX - 2) as u8 {
            t.set(PeerKind::Channel, &[i; 8], CryptoPolicy::V2).unwrap();
        }
        assert!(t.auto_upgrade(&[0xA0; 8]) && t.auto_upgrade(&[0xA1; 8]));
        assert!(t.auto_upgrade(&[0xA2; 8]));
        assert_eq!(t.stored(PeerKind::Contact, &[0xA0; 8]), None);
        assert_eq!(
            t.stored(PeerKind::Contact, &[0xA2; 8]),
            Some(Stored::AutoV2)
        );
    }

    #[test]
    fn remove_by_prefix_and_clear() {
        let mut t = CryptoPolTable::new();
        t.set(
            PeerKind::Contact,
            &[1, 2, 3, 4, 5, 6, 7, 8],
            CryptoPolicy::V2,
        )
        .unwrap();
        t.set(
            PeerKind::Channel,
            &[1, 2, 3, 4, 5, 6, 7, 8],
            CryptoPolicy::V2,
        )
        .unwrap();
        t.take_dirty();
        assert!(!t.remove_prefix(PeerKind::Contact, &[1, 2, 3]), "too short");
        assert!(!t.remove_prefix(PeerKind::Contact, &[1, 2, 3, 5]));
        assert!(!t.take_dirty());
        assert!(t.remove_prefix(PeerKind::Contact, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 9]));
        assert!(t.take_dirty());
        assert_eq!(t.entries().len(), 1, "the channel stays");
        t.clear();
        assert!(t.take_dirty() && t.entries().is_empty());
    }

    #[test]
    fn channel_key_is_domain_separated() {
        let s = [7u8; 32];
        let k = channel_key(&s);
        let plain = Sha256::digest(s);
        assert_ne!(k[..], plain[..8], "not the plain hash of the secret");
        assert_ne!(k[..], s[..8], "not the secret");
        let mut h = Sha256::new();
        h.update(b"emc-pol");
        h.update(s);
        assert_eq!(k[..], h.finalize()[..8]);
        assert_ne!(channel_key(&[8u8; 32]), k);
        assert_eq!(contact_key(&[9u8; 32]), [9u8; 8]);
    }

    #[test]
    fn file_round_trip() {
        let mut t = CryptoPolTable::new();
        let mut buf = [0u8; CRYPTO_POL_FILE_MAX];
        assert_eq!(t.encode_file(&mut buf), 5);
        assert_eq!(&buf[..5], b"EMC1\0");
        t.set(PeerKind::Contact, &A, CryptoPolicy::V2).unwrap();
        t.set(PeerKind::Channel, &B, CryptoPolicy::V2Only).unwrap();
        t.set(PeerKind::Contact, &B, CryptoPolicy::Legacy).unwrap();
        let n = t.encode_file(&mut buf);
        assert_eq!(n, 5 + 3 * ENTRY_LEN);
        assert_eq!(
            &buf[5..15],
            &[0, 0xA1, 0xA1, 0xA1, 0xA1, 0xA1, 0xA1, 0xA1, 0xA1, 1]
        );
        assert_eq!(buf[24], 2);
        assert_eq!(buf[34], 3);
        let mut g = CryptoPolTable::new();
        assert!(g.load_file(&buf[..n]));
        assert_eq!(g.entries(), t.entries());
        assert!(!g.take_dirty());
        for i in 0..CRYPTO_POL_MAX as u8 - 3 {
            t.set(PeerKind::Channel, &[i; 8], CryptoPolicy::V2).unwrap();
        }
        assert_eq!(t.encode_file(&mut buf), CRYPTO_POL_FILE_MAX);
        assert_eq!(CRYPTO_POL_FILE_MAX, 325);
        assert!(g.load_file(&buf));
        assert_eq!(g.entries().len(), CRYPTO_POL_MAX);
    }

    #[test]
    fn corrupt_file_fails_closed() {
        let mut t = CryptoPolTable::new();
        t.set(PeerKind::Contact, &A, CryptoPolicy::V2Only).unwrap();
        t.set(PeerKind::Channel, &B, CryptoPolicy::V2).unwrap();
        let mut buf = [0u8; CRYPTO_POL_FILE_MAX];
        let n = t.encode_file(&mut buf);
        let good = &buf[..n];
        let edit = |i: usize, v: u8| {
            let mut b = good.to_vec();
            b[i] = v;
            b
        };
        let mut dup = good.to_vec();
        dup[4] = 3;
        dup.extend_from_slice(&good[5..15]);
        let mut too_long = good.to_vec();
        too_long.push(0);
        let cases: [&[u8]; 16] = [
            &edit(0, b'X'),
            &edit(3, b'2'),
            &edit(4, 33),
            &edit(4, 3),
            &edit(4, 0),
            &edit(5, 2),  // unknown kind
            &edit(14, 0), // policy 0 (legacy is implied, never stored)
            &edit(14, 5), // unknown policy
            &edit(24, 3), // a pinned channel
            &edit(24, 4), // an automatically upgraded channel
            &dup,         // the same peer twice
            &too_long,
            &good[..n - 1],
            &good[..4],
            &[][..],
            &[0xFF; 400][..],
        ];
        for bad in cases {
            let mut g = CryptoPolTable::new();
            g.set(PeerKind::Contact, &B, CryptoPolicy::V2).unwrap();
            assert!(!g.load_file(bad), "{bad:02x?}");
            assert!(g.entries().is_empty(), "left empty");
            assert!(!g.take_dirty());
            assert_eq!(g.get(PeerKind::Contact, &A), CryptoPolicy::Legacy);
        }
    }

    #[test]
    fn freshness_rule() {
        let now = 1_750_000_000;
        assert!(fresh_for_upgrade(true, now, now, true));
        assert!(fresh_for_upgrade(true, now, now - UPGRADE_WINDOW_S, true));
        assert!(fresh_for_upgrade(true, now, now + UPGRADE_WINDOW_S, true));
        assert!(!fresh_for_upgrade(
            true,
            now,
            now - UPGRADE_WINDOW_S - 1,
            true
        ));
        assert!(!fresh_for_upgrade(
            true,
            now,
            now + UPGRADE_WINDOW_S + 1,
            true
        ));
        assert!(!fresh_for_upgrade(false, now, now, true), "no valid clock");
        assert!(!fresh_for_upgrade(true, now, now, false), "not newer");
        assert!(!fresh_for_upgrade(true, 0, u32::MAX, true));
    }

    #[test]
    fn last_ts_moves_forward_and_forgets_the_oldest() {
        let mut l = LastTs::new();
        assert!(l.is_newer(&A, 0) && l.is_newer(&A, 5));
        l.note(&A, 100);
        assert!(!l.is_newer(&A, 100));
        assert!(!l.is_newer(&A, 99));
        assert!(l.is_newer(&A, 101));
        assert!(l.is_newer(&B, 1));
        l.note(&A, 50);
        assert!(!l.is_newer(&A, 99), "never moves back");
        for i in 0..LAST_TS_SLOTS as u8 {
            l.note(&[i; 8], 7);
        }
        assert!(l.is_newer(&A, 1), "the least recently used is forgotten");
        assert!(!l.is_newer(&[LAST_TS_SLOTS as u8 - 1; 8], 7));
    }

    // Fuzz-style: random and mutated files never panic and never load more than the cap.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn untrusted_file_never_panics() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut valid = CryptoPolTable::new();
        for i in 0..20u8 {
            let kind = if i % 3 == 0 {
                PeerKind::Channel
            } else {
                PeerKind::Contact
            };
            let p = if i % 2 == 0 {
                CryptoPolicy::V2
            } else {
                CryptoPolicy::V2Only
            };
            valid.set(kind, &[i; 8], p).unwrap();
        }
        let mut good = [0u8; CRYPTO_POL_FILE_MAX];
        let gn = valid.encode_file(&mut good);
        let mut loaded = 0;
        for _ in 0..20_000 {
            let n = (rng.next() % 400) as usize;
            let mut raw: std::vec::Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            if rng.next().is_multiple_of(2) && raw.len() >= 5 {
                raw[..4].copy_from_slice(&CRYPTO_POL_MAGIC);
                raw[4] %= 40;
                let want = 5 + usize::from(raw[4]) * ENTRY_LEN;
                if rng.next().is_multiple_of(2) {
                    raw.resize(want, 1);
                }
            }
            // A valid file with one byte changed and maybe cut short.
            let mut m = good[..gn].to_vec();
            let i = (rng.next() % gn as u64) as usize;
            m[i] = rng.next() as u8;
            m.truncate((rng.next() % (gn as u64 + 1)) as usize);
            for data in [&raw[..], &m[..]] {
                let mut t = CryptoPolTable::new();
                if t.load_file(data) {
                    loaded += 1;
                    assert!(t.entries().len() <= CRYPTO_POL_MAX);
                    // What loads encodes back to the same bytes.
                    let mut out = [0u8; CRYPTO_POL_FILE_MAX];
                    let k = t.encode_file(&mut out);
                    assert_eq!(&out[..k], data);
                } else {
                    assert!(t.entries().is_empty());
                }
                assert!(!t.take_dirty());
            }
        }
        assert!(loaded > 0, "some mutated files are still valid");
    }

    #[test]
    fn size_is_small() {
        assert!(core::mem::size_of::<CryptoPolTable>() <= 360);
        assert!(core::mem::size_of::<LastTs>() <= 260);
    }
}
