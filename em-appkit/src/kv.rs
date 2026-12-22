//! The table behind an app's `store`, held in memory and saved on the card as a whole.
//!
//! ```text
//! version u8 = 1 | count u16 LE | count x (key length u8 | value length u16 LE | key | value)
//! ```
//!
//! A table with a key twice, or with anything past its last entry, is invalid.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;
use core::ops::Range;

use zeroize::Zeroizing;

/// The longest encoded table, bytes.
pub const TABLE_MAX: usize = 65_536;
/// The longest key, bytes; the shortest has 1.
pub const KEY_MAX: usize = 32;
/// The longest value, bytes; it may be empty.
pub const VALUE_MAX: usize = 4096;
/// The most entries.
pub const ENTRIES_MAX: usize = 256;
/// A change is saved when nothing has changed for this long, milliseconds ...
pub const SAVE_QUIET_MS: u64 = 2000;
/// ... and after this long also when the table keeps changing.
pub const SAVE_LATEST_MS: u64 = 10_000;
/// The table's memory grows in such steps, bytes.
const ROOM_STEP: usize = 4096;

/// Why a value was not stored. Nothing has changed then.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KvErr {
    /// The key is empty or longer than [`KEY_MAX`].
    BadKey,
    /// The value is longer than [`VALUE_MAX`].
    TooBig,
    /// The table would have more than [`ENTRIES_MAX`] entries or [`TABLE_MAX`] bytes.
    Full,
}

/// An app's table. It is wiped when dropped.
pub struct Kv {
    /// Always valid.
    table: Zeroizing<Vec<u8>>,
    revision: u32,
    saved: u32,
    /// When the table changed last, and first since it was saved. Only for an unsaved table.
    changed_ms: u64,
    unsaved_ms: u64,
}

/// The bytes before the first entry, and before an entry's key.
const HEAD: usize = 3;
const VERSION: u8 = 1;

/// An entry and where it is in the table.
struct Entry<'a> {
    at: Range<usize>,
    key: &'a [u8],
    value: &'a [u8],
}

/// The entry at `at`; `None` when it breaks a rule or does not fit in `table`.
fn entry(table: &[u8], at: usize) -> Option<Entry<'_>> {
    let rest = table.get(at..)?;
    let (&[k, v0, v1], rest) = rest.split_first_chunk::<HEAD>()?;
    let (k, v) = (usize::from(k), usize::from(u16::from_le_bytes([v0, v1])));
    if !(1..=KEY_MAX).contains(&k) || v > VALUE_MAX {
        return None;
    }
    let (key, rest) = rest.split_at_checked(k)?;
    Some(Entry {
        at: at..at + HEAD + k + v,
        key,
        value: rest.get(..v)?,
    })
}

/// All entries up to the first one that is not valid.
fn entries(table: &[u8]) -> impl Iterator<Item = Entry<'_>> {
    let mut at = HEAD;
    core::iter::from_fn(move || {
        let e = entry(table, at)?;
        at = e.at.end;
        Some(e)
    })
}

impl fmt::Debug for Kv {
    /// Without the content, which may be private.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Kv")
            .field("bytes", &self.table.len())
            .field("saved", &self.is_saved())
            .finish_non_exhaustive()
    }
}

impl Default for Kv {
    fn default() -> Self {
        Self::new()
    }
}

impl Kv {
    /// An empty table, for an app that has saved nothing. It counts as saved.
    pub fn new() -> Self {
        Self {
            table: Zeroizing::new(vec![1, 0, 0]),
            revision: 0,
            saved: 0,
            changed_ms: 0,
            unsaved_ms: 0,
        }
    }

    /// The table `b`, as it was saved; `None` when it is invalid.
    pub fn parse(b: Zeroizing<Vec<u8>>) -> Option<Self> {
        let (&[version, c0, c1], _) = b.split_first_chunk::<HEAD>()?;
        let count = usize::from(u16::from_le_bytes([c0, c1]));
        if version != VERSION || count > ENTRIES_MAX || b.len() > TABLE_MAX {
            return None;
        }
        let (mut seen, mut end) = (0, HEAD);
        for e in entries(&b) {
            // Among the entries before this one.
            if seen == count || entries(&b).take(seen).any(|other| other.key == e.key) {
                return None;
            }
            seen += 1;
            end = e.at.end;
        }
        (seen == count && end == b.len()).then(|| Self {
            table: b,
            ..Self::new()
        })
    }

    fn find(&self, key: &[u8]) -> Option<Entry<'_>> {
        entries(&self.table).find(|e| e.key == key)
    }

    fn count(&self) -> usize {
        entries(&self.table).count()
    }

    /// The value of `key`.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.find(key).map(|e| e.value)
    }

    /// Stores a value, or removes the key (`None`; no error when it is not there). Storing what is
    /// there already is no change.
    ///
    /// # Errors
    ///
    /// See [`KvErr`]. [`KvErr::Full`] also when there is no memory for a larger table.
    pub fn set(&mut self, key: &[u8], value: Option<&[u8]>, now_ms: u64) -> Result<(), KvErr> {
        if !(1..=KEY_MAX).contains(&key.len()) {
            return Err(KvErr::BadKey);
        }
        if value.is_some_and(|v| v.len() > VALUE_MAX) {
            return Err(KvErr::TooBig);
        }
        let old = self.find(key);
        if old.as_ref().map(|e| e.value) == value {
            return Ok(());
        }
        let len = self.table.len();
        let (at, had) = old.map_or((len..len, 0), |e| (e.at, 1));
        let count = self.count() - had + usize::from(value.is_some());
        let size = value.map_or(0, |v| HEAD + key.len() + v.len());
        if count > ENTRIES_MAX || len - at.len() + size > TABLE_MAX {
            return Err(KvErr::Full);
        }
        self.resize(&at, size)?;
        if let Some(value) = value {
            // The lengths fit, as checked above.
            let [v0, v1] = (value.len() as u16).to_le_bytes();
            let head = [key.len() as u8, v0, v1];
            let new = head.iter().chain(key).chain(value);
            for (to, from) in self.table.iter_mut().skip(at.start).zip(new) {
                *to = *from;
            }
        }
        let [c0, c1] = (count as u16).to_le_bytes();
        for (to, from) in self.table.iter_mut().zip([VERSION, c0, c1]) {
            *to = from;
        }
        self.changed(now_ms);
        Ok(())
    }

    /// Makes the part `at` of the table `size` bytes long; what comes after it moves. The new part has
    /// any content.
    fn resize(&mut self, at: &Range<usize>, size: usize) -> Result<(), KvErr> {
        let len = self.table.len();
        let new_len = len - at.len() + size;
        if new_len > self.table.capacity() {
            // Not by growing the vector, which would leave a copy of the table in freed memory.
            let mut larger = Zeroizing::new(Vec::new());
            let room = new_len.next_multiple_of(ROOM_STEP).min(TABLE_MAX);
            larger.try_reserve_exact(room).map_err(|_| KvErr::Full)?;
            larger.extend_from_slice(&self.table);
            self.table = larger;
        }
        if new_len > len {
            self.table.resize(new_len, 0);
        }
        self.table.copy_within(at.end..len, at.start + size);
        self.table.truncate(new_len);
        Ok(())
    }

    fn changed(&mut self, now_ms: u64) {
        if self.is_saved() {
            self.unsaved_ms = now_ms;
        }
        self.changed_ms = now_ms;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Hands every key to `f`.
    pub fn keys(&self, f: &mut dyn FnMut(&[u8])) {
        for e in entries(&self.table) {
            f(e.key);
        }
    }

    /// Whether to save now: something is unsaved, and it has rested for [`SAVE_QUIET_MS`] or has
    /// waited for [`SAVE_LATEST_MS`].
    pub fn save_due(&self, now_ms: u64) -> bool {
        !self.is_saved()
            && (now_ms.saturating_sub(self.changed_ms) >= SAVE_QUIET_MS
                || now_ms.saturating_sub(self.unsaved_ms) >= SAVE_LATEST_MS)
    }

    /// The table as it is to be saved, with its [`Kv::revision`].
    pub fn encoded(&self) -> &[u8] {
        &self.table
    }

    /// Moves with every change.
    pub fn revision(&self) -> u32 {
        self.revision
    }

    /// The table as it was at `revision` is on the card. A change made while it was being saved stays
    /// unsaved.
    pub fn saved(&mut self, revision: u32) {
        self.saved = revision;
        // When the first change since then was made is not known; the last one was not before it.
        self.unsaved_ms = self.changed_ms;
    }

    /// Whether everything is on the card.
    pub fn is_saved(&self) -> bool {
        self.saved == self.revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;
    use alloc::collections::BTreeMap;
    use alloc::format;

    #[test]
    fn a_new_table_is_empty_and_saved() {
        let t = Kv::new();
        assert_eq!(t.encoded(), [1, 0, 0]);
        assert!(t.is_saved());
    }

    #[test]
    fn debug_shows_no_content() {
        let t = Kv {
            table: Zeroizing::new(b"secret".to_vec()),
            ..Kv::new()
        };
        let text = format!("{t:?}");
        assert!(text.contains("bytes: 6") && !text.contains("115"), "{text}");
    }
    fn table(count: u16, entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut b = vec![1];
        b.extend(count.to_le_bytes());
        for (k, v) in entries {
            b.push(k.len() as u8);
            b.extend((v.len() as u16).to_le_bytes());
            b.extend(*k);
            b.extend(*v);
        }
        b
    }

    fn parse(b: Vec<u8>) -> Option<Kv> {
        Kv::parse(Zeroizing::new(b))
    }

    fn keys(t: &Kv) -> Vec<Vec<u8>> {
        let mut all = vec![];
        t.keys(&mut |k| all.push(k.to_vec()));
        all
    }

    #[test]
    fn a_saved_table_comes_back() {
        let b = table(3, &[(b"a", b"1"), (b"bc", b""), (b"\0", &[7; VALUE_MAX])]);
        let t = parse(b.clone()).expect("valid");
        assert_eq!(t.encoded(), b);
        assert!(t.is_saved() && !t.save_due(u64::MAX));
        assert_eq!(t.get(b"a"), Some(&b"1"[..]));
        assert_eq!(t.get(b"bc"), Some(&b""[..]));
        assert_eq!(t.get(b"\0"), Some(&[7; VALUE_MAX][..]));
        assert_eq!(t.get(b"b"), None);
        assert_eq!(t.get(b""), None);
        assert_eq!(keys(&t), [&b"a"[..], b"bc", b"\0"]);
    }

    #[test]
    fn a_table_that_breaks_a_rule_is_refused() {
        let good = table(2, &[(b"a", b"1"), (b"b", b"22")]);
        assert!(parse(good.clone()).is_some());
        for len in 0..good.len() {
            assert!(parse(good[..len].to_vec()).is_none(), "cut to {len}");
        }
        let mut long = good.clone();
        long.push(0);
        assert!(parse(long).is_none(), "something after the last entry");
        for version in [0, 2, 255] {
            let mut other = good.clone();
            other[0] = version;
            assert!(parse(other).is_none());
        }
        let (k32, k33) = ([b'k'; KEY_MAX], [b'k'; KEY_MAX + 1]);
        let big = [0; VALUE_MAX + 1];
        for (what, good, b) in [
            ("longest key", true, table(1, &[(&k32, b"")])),
            ("key too long", false, table(1, &[(&k33, b"")])),
            ("empty key", false, table(1, &[(b"", b"1")])),
            ("value too long", false, table(1, &[(b"k", &big)])),
            ("same key", false, table(2, &[(b"k", b"1"), (b"k", b"1")])),
            ("count too low", false, table(0, &[(b"k", b"1")])),
            ("count too high", false, table(2, &[(b"k", b"1")])),
        ] {
            assert_eq!(parse(b).is_some(), good, "{what}");
        }
    }

    #[test]
    fn a_table_has_at_most_256_entries() {
        let names: Vec<[u8; 2]> = (0..=ENTRIES_MAX as u16).map(u16::to_be_bytes).collect();
        let all: Vec<(&[u8], &[u8])> = names.iter().map(|k| (&k[..], &b""[..])).collect();
        assert!(parse(table(256, &all[..256])).is_some());
        assert!(parse(table(257, &all)).is_none());

        let mut t = Kv::new();
        for (k, v) in &all[..256] {
            assert_eq!(t.set(k, Some(v), 0), Ok(()));
        }
        assert_eq!(t.set(all[256].0, Some(b""), 0), Err(KvErr::Full));
        assert_eq!(t.encoded(), table(256, &all[..256]));
        assert_eq!(t.set(all[3].0, Some(b"new"), 0), Ok(()), "not one more");
        assert_eq!(t.set(all[4].0, None, 0), Ok(()));
        assert_eq!(t.set(all[256].0, Some(b""), 0), Ok(()));
    }

    #[test]
    fn a_table_has_at_most_65536_bytes() {
        let mut t = Kv::new();
        for k in 0..15 {
            assert_eq!(t.set(&[k], Some(&[k; VALUE_MAX]), 0), Ok(()));
        }
        let left = TABLE_MAX - t.encoded().len() - HEAD - 1;
        assert!(left < VALUE_MAX);
        let before = t.encoded().to_vec();
        assert_eq!(t.set(b"x", Some(&vec![0; left + 1]), 0), Err(KvErr::Full));
        assert_eq!(t.encoded(), before, "nothing has changed");
        assert_eq!(t.set(b"x", Some(&vec![0; left]), 0), Ok(()));
        assert_eq!(t.encoded().len(), TABLE_MAX);
        assert_eq!(t.set(b"y", Some(b""), 0), Err(KvErr::Full));
        assert_eq!(t.set(&[3], Some(&[9; VALUE_MAX]), 0), Ok(()), "same size");
        assert!(parse(t.encoded().to_vec()).is_some());

        // One byte more, in a table that is right but for that.
        let mut long = t.encoded().to_vec();
        let at = entries(&long).last().expect("the entry x").at.start;
        long[at + 1..at + 3].copy_from_slice(&(left as u16 + 1).to_le_bytes());
        long.push(0);
        assert!(parse(long).is_none());
    }

    #[test]
    fn keys_and_values_keep_their_limits() {
        let mut t = Kv::new();
        assert_eq!(t.set(b"", Some(b"1"), 0), Err(KvErr::BadKey));
        assert_eq!(t.set(b"", None, 0), Err(KvErr::BadKey));
        assert_eq!(t.set(&[1; KEY_MAX + 1], Some(b"1"), 0), Err(KvErr::BadKey));
        assert_eq!(
            t.set(b"k", Some(&[0; VALUE_MAX + 1]), 0),
            Err(KvErr::TooBig)
        );
        assert!(t.is_saved(), "nothing has changed");
        assert_eq!(t.set(&[1; KEY_MAX], Some(&[2; VALUE_MAX]), 0), Ok(()));
        assert_eq!(t.get(&[1; KEY_MAX]), Some(&[2; VALUE_MAX][..]));
    }

    #[test]
    fn only_a_change_is_a_change() {
        let mut t = Kv::new();
        assert_eq!(t.set(b"k", None, 0), Ok(()));
        assert!(t.is_saved());
        assert_eq!(t.set(b"k", Some(b""), 0), Ok(()));
        assert!(!t.is_saved());
        t.saved(t.revision());
        assert_eq!(t.set(b"k", Some(b""), 0), Ok(()));
        assert!(t.is_saved());
        assert_eq!(t.set(b"k", None, 0), Ok(()));
        assert!(!t.is_saved());
        assert_eq!(t.encoded(), [1, 0, 0]);
    }

    #[test]
    fn random_changes_agree_with_a_map() {
        let mut rng = Rng::new(3);
        let (mut t, mut map) = (Kv::new(), BTreeMap::new());
        for _ in 0..4000 {
            let len = 1 + rng.below(2);
            let key = rng.pick(b"abcdefgh", len);
            let len = [0, 1, 40, 900][rng.below(4)];
            let value = (rng.below(3) > 0).then(|| rng.bytes(len));
            let before = t.encoded().to_vec();
            match t.set(&key, value.as_deref(), 0) {
                Ok(()) => {
                    match value {
                        Some(v) => map.insert(key, v),
                        None => map.remove(&key),
                    };
                }
                Err(e) => {
                    assert_eq!(e, KvErr::Full);
                    assert_eq!(t.encoded(), before);
                }
            }
            let mut names = keys(&t);
            names.sort();
            assert!(names.iter().eq(map.keys()));
            assert!(map.iter().all(|(k, v)| t.get(k) == Some(v)));
            let again = parse(t.encoded().to_vec()).expect("always valid");
            assert_eq!(keys(&again).len(), map.len());
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut rng = Rng::new(4);
        let good = table(3, &[(b"a", b"1"), (b"b", b"22"), (b"c", b"")]);
        let mut valid = 0;
        for round in 0..60_000 {
            let mut b = if round % 2 == 0 {
                let len = rng.below(40);
                rng.pick(&[0, 1, 2, 3, 255], len)
            } else {
                good.clone()
            };
            if !b.is_empty() {
                let at = rng.below(b.len());
                b[at] = rng.next() as u8;
            }
            if let Some(mut t) = parse(b.clone()) {
                valid += 1;
                assert_eq!(t.encoded(), b);
                assert_eq!(t.set(b"new", Some(b"v"), 0), Ok(()));
                assert_eq!(t.get(b"new"), Some(&b"v"[..]));
                assert!(parse(t.encoded().to_vec()).is_some());
            }
        }
        assert!(valid > 1000, "{valid}");
    }

    #[test]
    fn a_change_is_saved_when_it_rests() {
        let mut t = Kv::new();
        assert!(!t.save_due(u64::MAX));
        t.set(b"k", Some(b"1"), 5000).expect("room");
        assert!(!t.save_due(4000), "a clock that goes back");
        assert!(!t.save_due(5000 + SAVE_QUIET_MS - 1));
        assert!(t.save_due(5000 + SAVE_QUIET_MS));
        t.set(b"k", Some(b"2"), 6900).expect("room");
        assert!(!t.save_due(7000));
        assert!(t.save_due(8900));
        t.saved(t.revision());
        assert!(!t.save_due(u64::MAX));
    }

    #[test]
    fn a_table_that_keeps_changing_is_saved_after_ten_seconds() {
        let mut t = Kv::new();
        for i in 0..10u8 {
            let now = 1000 + u64::from(i) * 1000;
            assert!(!t.save_due(now));
            t.set(b"k", Some(&[i]), now).expect("room");
        }
        assert!(!t.save_due(10_999));
        assert!(t.save_due(11_000));
        // A change during the save waits for its own turn.
        let saving = t.revision();
        t.set(b"k", Some(b"later"), 11_000).expect("room");
        t.saved(saving);
        assert!(!t.is_saved());
        assert!(!t.save_due(11_001));
        assert!(t.save_due(13_000));
    }
}
