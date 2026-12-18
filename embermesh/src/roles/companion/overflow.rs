//! The contact overflow (feature `ui-tap`): contacts that no longer fit the internal table,
//! kept in RAM while a microSD card holds the full contact list.
//!
//! The internal table (and so `contacts3` on flash and the phone app's view) keeps its cap. While
//! the overflow is active (the platform turned it on with the card's contacts snapshot, see
//! [`UiRole::ui_overflow_restore`](crate::ui_tap::UiRole::ui_overflow_restore)):
//!
//! - a full table always makes room for a new contact: the least recently heard non-favourite
//!   goes into the overflow instead of being lost (MeshCore's "overwrite oldest" eviction, with
//!   the evicted record kept);
//! - a verified advert from an overflow contact swaps it back into the table with its stored
//!   path and flags, evicting the next least recently heard one;
//! - the card's contacts snapshot is the table plus the overflow, without duplicates.
//!
//! The overflow is never persisted on flash: only the card snapshot carries it. Inactive, it is
//! empty and every hook behaves as before.
//!
//! Records are the 152-byte `contacts3` layout ([`ContactInfo::to_record`]). Lookups scan a
//! compact array of 4-byte key prefixes (40 KB at the cap) and compare the full key on a hit;
//! removal swaps the last entry in. Memory grows in steps with `try_reserve`, so a full heap
//! refuses an entry (counted in [`Overflow::lost`]) instead of aborting.
//!
//! [`ContactInfo::to_record`]: meshcore::chat::ContactInfo::to_record

use alloc::boxed::Box;
use alloc::vec::Vec;

use meshcore::chat::CONTACT_RECORD_SIZE;

/// Contacts the overflow holds at most. Past it, the least recently heard one is dropped.
pub const OVERFLOW_CAP: usize = 10_000;

/// Entries reserved per growth step.
const GROW: usize = 256;

/// One stored contact: the 152-byte `contacts3` record.
pub type ContactRec = [u8; CONTACT_RECORD_SIZE];

/// Byte offsets in a [`ContactRec`].
pub(crate) mod rec {
    /// `ADV_TYPE_*`.
    pub const KIND: usize = 64;
    /// Contact flags (bit 0: favourite).
    pub const FLAGS: usize = 65;
    /// `sync_since` u32 LE.
    pub const SYNC_SINCE: usize = 67;
    /// `out_path_len`.
    pub const OUT_PATH_LEN: usize = 71;
    /// `last_advert_timestamp` u32 LE.
    pub const LAST_ADVERT: usize = 72;
    /// `out_path[64]`.
    pub const OUT_PATH: usize = 76;
    /// `lastmod` u32 LE (our clock).
    pub const LASTMOD: usize = 140;
}

fn u32_at(r: &ContactRec, at: usize) -> u32 {
    u32::from_le_bytes([r[at], r[at + 1], r[at + 2], r[at + 3]])
}

fn key_of(r: &ContactRec) -> &[u8; 32] {
    r.first_chunk::<32>()
        .expect("a 152-byte record starts with the 32-byte key")
}

fn prefix(key: &[u8; 32]) -> u32 {
    u32::from_le_bytes([key[0], key[1], key[2], key[3]])
}

/// The records, allocated on first use.
struct Store {
    cap: usize,
    /// `prefix(key)` of each record, same order as `recs`.
    keys: Vec<u32>,
    recs: Vec<ContactRec>,
    lost: u32,
}

impl Store {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            keys: Vec::new(),
            recs: Vec::new(),
            lost: 0,
        }
    }

    fn pos(&self, key: &[u8; 32]) -> Option<usize> {
        let p = prefix(key);
        self.keys
            .iter()
            .enumerate()
            .filter(|&(_, &k)| k == p)
            .map(|(i, _)| i)
            .find(|&i| key_of(&self.recs[i]) == key)
    }

    /// The record of `key`, if held.
    fn get(&self, key: &[u8; 32]) -> Option<&ContactRec> {
        self.pos(key).map(|i| &self.recs[i])
    }

    /// Removes and returns the record of `key`.
    fn take(&mut self, key: &[u8; 32]) -> Option<ContactRec> {
        let i = self.pos(key)?;
        self.keys.swap_remove(i);
        Some(self.recs.swap_remove(i))
    }

    /// Room for one more entry in both arrays; false when the heap refused it. Grows by
    /// [`GROW`] entries (never by one at a time, which would copy the arrays on every entry
    /// while a restore runs past the cap).
    fn reserve_one(&mut self) -> bool {
        if self.recs.len() < self.recs.capacity() && self.keys.len() < self.keys.capacity() {
            return true;
        }
        let step = if self.recs.len() < self.cap {
            GROW.min(self.cap - self.recs.len())
        } else {
            GROW
        };
        self.recs.try_reserve_exact(step).is_ok() && self.keys.try_reserve_exact(step).is_ok()
    }

    /// Index of the least recently heard record.
    fn oldest(&self) -> Option<usize> {
        self.recs
            .iter()
            .enumerate()
            .min_by_key(|(_, r)| u32_at(r, rec::LASTMOD))
            .map(|(i, _)| i)
    }

    /// Stores `r` (replacing the record of the same key). When full, the least recently heard
    /// record goes, unless `r` is older still (then `r` is dropped). False when `r` was not
    /// stored.
    fn insert(&mut self, r: ContactRec) -> bool {
        let key = *key_of(&r);
        if let Some(i) = self.pos(&key) {
            self.recs[i] = r;
            return true;
        }
        if self.recs.len() >= self.cap {
            let Some(o) = self.oldest() else { return false };
            if u32_at(&self.recs[o], rec::LASTMOD) > u32_at(&r, rec::LASTMOD) {
                return false;
            }
            self.keys[o] = prefix(&key);
            self.recs[o] = r;
            return true;
        }
        if !self.reserve_one() {
            self.lost = self.lost.saturating_add(1);
            return false;
        }
        self.keys.push(prefix(&key));
        self.recs.push(r);
        true
    }

    /// Drops every record whose key `drop` says to (keeps the order of the rest).
    fn remove_where(&mut self, mut drop: impl FnMut(&[u8; 32]) -> bool) -> usize {
        let before = self.recs.len();
        self.recs.retain(|r| !drop(key_of(r)));
        if self.recs.len() != before {
            self.keys.clear();
            // Shrinking never allocates: the key array already has room for every record.
            self.keys
                .extend(self.recs.iter().map(|r| prefix(key_of(r))));
        }
        before - self.recs.len()
    }

    /// See [`Overflow::restore`].
    fn restore(&mut self, bytes: &[u8], in_table: impl Fn(&[u8; 32]) -> bool) -> usize {
        let (records, _partial) = bytes.as_chunks::<CONTACT_RECORD_SIZE>();
        // Room for the whole snapshot (up to twice the cap) at once; without that much memory,
        // the arrays grow in steps below.
        let want = records
            .len()
            .min(self.cap.saturating_mul(2))
            .saturating_sub(self.recs.len());
        if self.recs.try_reserve_exact(want).is_ok() {
            let _ = self.keys.try_reserve_exact(want);
        }
        for r in records {
            let key = key_of(r);
            if r[rec::KIND] == 0 || key.iter().all(|&b| b == 0) || in_table(key) {
                continue;
            }
            if self.recs.len() >= self.cap.saturating_mul(2) || !self.reserve_one() {
                // Far past the cap (or no memory): the rest is not looked at.
                self.lost = self.lost.saturating_add(1);
                break;
            }
            self.keys.push(prefix(key));
            self.recs.push(*r);
        }
        self.dedup_and_trim();
        self.recs.len()
    }

    /// [`dedup_and_trim`](Self::dedup_and_trim) without extra memory: one pass per record
    /// (quadratic, still correct), for when the heap cannot hold the index arrays.
    fn dedup_and_trim_slow(&mut self) {
        let mut i = 0;
        while i < self.recs.len() {
            let key = *key_of(&self.recs[i]);
            match (i + 1..self.recs.len()).find(|&j| key_of(&self.recs[j]) == &key) {
                Some(j) => {
                    let keep_j =
                        u32_at(&self.recs[j], rec::LASTMOD) >= u32_at(&self.recs[i], rec::LASTMOD);
                    let gone = if keep_j { i } else { j };
                    self.keys.swap_remove(gone);
                    self.recs.swap_remove(gone);
                }
                None => i += 1,
            }
        }
        while self.recs.len() > self.cap {
            let Some(o) = self.oldest() else { break };
            self.keys.swap_remove(o);
            self.recs.swap_remove(o);
        }
    }

    /// Removes duplicate keys (keeping the most recently heard) and trims to the cap (dropping
    /// the least recently heard). Sorts an index array, not the records; without memory for
    /// the index arrays it falls back to [`dedup_and_trim_slow`](Self::dedup_and_trim_slow).
    fn dedup_and_trim(&mut self) {
        self.dedup_and_trim_with(true);
    }

    /// `fast`: try the index arrays first (tests turn it off to check the fallback).
    fn dedup_and_trim_with(&mut self, fast: bool) {
        let n = self.recs.len();
        let mut idx: Vec<u32> = Vec::new();
        let mut keep: Vec<bool> = Vec::new();
        if !fast || idx.try_reserve_exact(n).is_err() || keep.try_reserve_exact(n).is_err() {
            drop((idx, keep));
            self.dedup_and_trim_slow();
            return;
        }
        idx.extend(0..n as u32);
        let recs = &self.recs;
        let lastmod = |i: u32| u32_at(&recs[i as usize], rec::LASTMOD);
        // By key, the newest first within a key.
        idx.sort_unstable_by(|&a, &b| {
            key_of(&recs[a as usize])
                .cmp(key_of(&recs[b as usize]))
                .then(lastmod(b).cmp(&lastmod(a)))
        });
        keep.resize(n, false);
        let mut prev: Option<&[u8; 32]> = None;
        for &i in &idx {
            let k = key_of(&recs[i as usize]);
            if prev != Some(k) {
                keep[i as usize] = true;
            }
            prev = Some(k);
        }
        let kept = keep.iter().filter(|&&k| k).count();
        if kept > self.cap {
            // Drop the least recently heard of the kept ones.
            idx.retain(|&i| keep[i as usize]);
            idx.sort_unstable_by_key(|&i| lastmod(i));
            for &i in &idx[..kept - self.cap] {
                keep[i as usize] = false;
            }
        }
        let mut i = 0;
        self.recs.retain(|_| {
            let k = keep[i];
            i += 1;
            k
        });
        self.keys.clear();
        self.keys
            .extend(self.recs.iter().map(|r| prefix(key_of(r))));
    }
}

/// The overflow set. See the module documentation.
///
/// A new overflow is all zero bytes (no allocation, the default cap encoded as 0), so the role
/// holding it can still sit in `.bss`.
pub struct Overflow {
    active: bool,
    /// The most contacts held; 0 stands for [`OVERFLOW_CAP`].
    cap: usize,
    /// Boxed so that `None` is a null pointer (all zero); the record arrays inside grow
    /// fallibly, only this small header is allocated with `Box::new`.
    store: Option<Box<Store>>,
}

impl core::fmt::Debug for Overflow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Overflow")
            .field("active", &self.active)
            .field("len", &self.len())
            .field("lost", &self.lost())
            .finish()
    }
}

impl Overflow {
    /// An inactive, empty overflow of at most `cap` contacts (0: [`OVERFLOW_CAP`]). No memory
    /// is taken until the first contact is stored.
    pub const fn new(cap: usize) -> Self {
        Self {
            active: false,
            cap,
            store: None,
        }
    }

    fn cap(&self) -> usize {
        if self.cap == 0 {
            OVERFLOW_CAP
        } else {
            self.cap
        }
    }

    fn store_mut(&mut self) -> &mut Store {
        let cap = self.cap();
        self.store.get_or_insert_with(|| Box::new(Store::new(cap)))
    }

    /// Whether the overflow is in use (a card holds the full contact list).
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Contacts held.
    pub fn len(&self) -> usize {
        self.store.as_ref().map_or(0, |s| s.recs.len())
    }

    /// Whether none are held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Contacts dropped because the heap had no room for them.
    pub fn lost(&self) -> u32 {
        self.store.as_ref().map_or(0, |s| s.lost)
    }

    /// The stored records, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = &ContactRec> {
        self.store.iter().flat_map(|s| s.recs.iter())
    }

    /// The record of `key`, if held.
    pub fn get(&self, key: &[u8; 32]) -> Option<&ContactRec> {
        self.store.as_ref()?.get(key)
    }

    /// Removes and returns the record of `key`.
    pub fn take(&mut self, key: &[u8; 32]) -> Option<ContactRec> {
        self.store.as_mut()?.take(key)
    }

    /// Stores `r` (replacing the record of the same key). When full, the least recently heard
    /// record goes, unless `r` is older still (then `r` is dropped). False when `r` was not
    /// stored.
    pub fn insert(&mut self, r: ContactRec) -> bool {
        self.store_mut().insert(r)
    }

    /// Drops every record whose key `drop` says to (keeps the order of the rest); returns how
    /// many went.
    pub fn remove_where(&mut self, drop: impl FnMut(&[u8; 32]) -> bool) -> usize {
        self.store.as_mut().map_or(0, |s| s.remove_where(drop))
    }

    /// Loads the records of a contacts snapshot (concatenated 152-byte records; a trailing
    /// partial record is ignored) and turns the overflow on. Records of `ADV_TYPE_NONE`, with an
    /// all-zero key, or for which `in_table` holds are skipped; of duplicates the most recently
    /// heard one is kept; past the cap the least recently heard ones go. Returns the contacts
    /// held afterwards.
    ///
    /// The snapshot comes from the card: it authenticated, but it is parsed as untrusted bytes
    /// (every bit pattern is a valid record, nothing here can panic on it).
    pub fn restore(&mut self, bytes: &[u8], in_table: impl Fn(&[u8; 32]) -> bool) -> usize {
        self.active = true;
        self.store_mut().restore(bytes, in_table)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(seed: u8, lastmod: u32) -> ContactRec {
        let mut r = [0u8; CONTACT_RECORD_SIZE];
        r[0] = seed;
        r[1] = seed.wrapping_mul(7);
        r[31] = 1;
        r[rec::KIND] = 1;
        r[rec::LASTMOD..rec::LASTMOD + 4].copy_from_slice(&lastmod.to_le_bytes());
        r
    }

    #[test]
    fn insert_get_take_and_replace() {
        let mut o = Overflow::new(4);
        assert!(!o.is_active() && o.is_empty());
        assert!(o.insert(r(1, 10)));
        assert!(o.insert(r(2, 20)));
        assert_eq!(o.len(), 2);
        let k1 = *key_of(&r(1, 0));
        assert_eq!(o.get(&k1).map(|x| u32_at(x, rec::LASTMOD)), Some(10));
        assert!(o.insert(r(1, 30)), "same key replaces");
        assert_eq!(o.len(), 2);
        assert_eq!(o.get(&k1).map(|x| u32_at(x, rec::LASTMOD)), Some(30));
        assert_eq!(o.take(&k1).map(|x| u32_at(&x, rec::LASTMOD)), Some(30));
        assert!(o.get(&k1).is_none());
        assert!(o.take(&k1).is_none());
        assert_eq!(o.len(), 1);
    }

    #[test]
    fn full_drops_the_least_recently_heard() {
        let mut o = Overflow::new(3);
        for (s, t) in [(1, 50), (2, 10), (3, 30)] {
            assert!(o.insert(r(s, t)));
        }
        assert!(o.insert(r(4, 40)));
        assert_eq!(o.len(), 3);
        assert!(o.get(key_of(&r(2, 0))).is_none(), "lastmod 10 went");
        assert!(!o.insert(r(5, 5)), "older than everything held");
        assert!(o.get(key_of(&r(5, 0))).is_none());
        // Cap 0 is the default cap.
        let mut d = Overflow::new(0);
        assert!(d.insert(r(1, 1)) && d.len() == 1);
    }

    #[test]
    fn prefix_collisions_compare_the_full_key() {
        let mut o = Overflow::new(8);
        let mut a = r(9, 1);
        let mut b = r(9, 2);
        a[20] = 1;
        b[20] = 2;
        assert!(o.insert(a));
        assert!(o.insert(b));
        assert_eq!(o.len(), 2);
        assert_eq!(o.get(key_of(&b)).map(|x| x[20]), Some(2));
        assert_eq!(o.take(key_of(&a)).map(|x| x[20]), Some(1));
        assert_eq!(o.get(key_of(&b)).map(|x| x[20]), Some(2));
    }

    #[test]
    fn restore_skips_invalid_and_table_entries_dedups_and_trims() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&r(1, 10));
        bytes.extend_from_slice(&r(2, 20));
        bytes.extend_from_slice(&r(1, 15)); // duplicate, newer
        let mut none = r(3, 99);
        none[rec::KIND] = 0;
        bytes.extend_from_slice(&none);
        bytes.extend_from_slice(&[0u8; CONTACT_RECORD_SIZE]); // zero key
        bytes.extend_from_slice(&r(4, 40)); // in the table
        bytes.extend_from_slice(&r(5, 5));
        bytes.extend_from_slice(&r(6, 60));
        bytes.extend_from_slice(&[7; 100]); // trailing partial record
        let table = *key_of(&r(4, 0));
        let mut o = Overflow::new(3);
        assert_eq!(o.restore(&bytes, |k| *k == table), 3);
        assert!(o.is_active());
        assert_eq!(
            o.get(key_of(&r(1, 0))).map(|x| u32_at(x, rec::LASTMOD)),
            Some(15)
        );
        assert!(o.get(key_of(&r(5, 0))).is_none(), "oldest trimmed");
        assert!(o.get(key_of(&r(4, 0))).is_none());
        assert!(o.get(key_of(&r(6, 0))).is_some() && o.get(key_of(&r(2, 0))).is_some());
        // Lookups still work after the compaction.
        assert!(o.take(key_of(&r(2, 0))).is_some());
        assert_eq!(o.len(), 2);
        // Empty input activates and holds nothing.
        let mut e = Overflow::new(3);
        assert_eq!(e.restore(&[], |_| false), 0);
        assert!(e.is_active());
    }

    #[test]
    fn the_slow_dedup_gives_the_same_result() {
        let mut fast = Store::new(4);
        let mut slow = Store::new(4);
        for st in [&mut fast, &mut slow] {
            for (seed, t) in [(1, 10), (2, 20), (1, 15), (3, 30), (2, 5), (4, 40), (5, 50)] {
                st.keys.push(prefix(key_of(&r(seed, t))));
                st.recs.push(r(seed, t));
            }
        }
        fast.dedup_and_trim_with(true);
        slow.dedup_and_trim_with(false);
        let mut a: Vec<_> = fast
            .recs
            .iter()
            .map(|x| (x[0], u32_at(x, rec::LASTMOD)))
            .collect();
        let mut b: Vec<_> = slow
            .recs
            .iter()
            .map(|x| (x[0], u32_at(x, rec::LASTMOD)))
            .collect();
        a.sort_unstable();
        b.sort_unstable();
        assert_eq!(a, [(2, 20), (3, 30), (4, 40), (5, 50)]);
        assert_eq!(a, b);
        for st in [&fast, &slow] {
            assert_eq!(st.keys.len(), st.recs.len());
            for (k, x) in st.keys.iter().zip(&st.recs) {
                assert_eq!(*k, prefix(key_of(x)));
            }
        }
    }

    #[test]
    fn restore_past_the_cap_reserves_once_not_per_record() {
        // 3x the cap in the snapshot: reserved for 2x at once, no growth after it.
        let cap = 300;
        let bytes: Vec<u8> = (0..3 * cap as u32)
            .flat_map(|i| {
                let mut x = r(0, i);
                x[..4].copy_from_slice(&i.to_le_bytes());
                x
            })
            .collect();
        let mut st = Store::new(cap);
        let n = st.restore(&bytes, |_| false);
        assert_eq!(n, cap);
        assert_eq!(
            st.lost, 1,
            "the records past twice the cap are not looked at"
        );
        // Growth past the cap is by GROW, not one entry.
        let mut g = Store::new(2);
        for i in 0..5u32 {
            let mut x = r(0, i);
            x[..4].copy_from_slice(&i.to_le_bytes());
            g.keys.push(prefix(key_of(&x)));
            g.recs.push(x);
        }
        g.recs.shrink_to_fit();
        g.keys.shrink_to_fit();
        assert!(g.reserve_one());
        assert!(g.recs.capacity() >= g.recs.len() + GROW);
    }

    #[test]
    fn remove_where_keeps_lookups_consistent() {
        let mut o = Overflow::new(8);
        for s in 1..=5 {
            o.insert(r(s, u32::from(s)));
        }
        let gone = *key_of(&r(3, 0));
        assert_eq!(o.remove_where(|k| *k == gone), 1);
        assert_eq!(o.len(), 4);
        assert!(o.get(&gone).is_none());
        for s in [1, 2, 4, 5] {
            assert!(o.get(key_of(&r(s, 0))).is_some());
        }
    }
}
