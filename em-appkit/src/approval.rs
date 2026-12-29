//! Which apps the user has allowed: a fixed number of records, one small file each in the node's
//! internal flash.
//!
//! | offset | size | field |
//! |---|---|---|
//! | 0 | 4 | `"EMLA"` |
//! | 4 | 1 | format, 1 |
//! | 5 | 1 | 1: allowed, 0: empty |
//! | 6 | 2 | permissions, LE |
//! | 8 | 8 | id, NUL padded |
//! | 16 | 24 | name, NUL padded |
//! | 40 | 12 | version, NUL padded |
//! | 52 | 32 | hash |
//! | 84 | 4 | zero |
//! | 88 | 8 | the first 8 bytes of SHA-256 over bytes 0..88 |
//!
//! The last field finds damage. It does not authenticate: whoever can write the internal flash owns
//! the node anyway.
//!
//! # Writing
//!
//! Each slot has a revision, which [`Approvals::put`] and [`Approvals::remove`] raise, and a flag
//! that it has to be written. The task that writes takes the slot's state at that moment
//! ([`Approvals::take_write`]) and hands the result back with the same slot and revision
//! ([`Approvals::written`]). So a result that comes late never counts for another app, and of two
//! changes to one slot the newer one is written last.

use alloc::boxed::Box;
use alloc::vec::Vec;

use sha2::{Digest, Sha256};

use crate::cfg::{AppId, NAME_MAX, Perms, VERSION_MAX, app_name, app_version};
use crate::package::Package;

/// The most apps that can be allowed.
pub const SLOTS: usize = 16;
/// Bytes in a record.
pub const RECORD: usize = 96;

/// An app the user has allowed: these bytes, with these permissions.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Approval {
    /// The app.
    pub id: AppId,
    /// Its name, for the list of allowed apps.
    pub name: heapless::String<NAME_MAX>,
    /// Its version, to say what a changed app was before.
    pub version: heapless::String<VERSION_MAX>,
    /// What it may do. A running app's permissions come from here, not from its files.
    pub perms: Perms,
    /// [`Package::hash`] of what the user allowed.
    pub hash: [u8; 32],
}

/// All slots are in use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Full;

/// A slot's state on its way to the flash.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Write {
    /// The slot, below [`SLOTS`].
    pub slot: usize,
    /// The slot's revision that `record` holds.
    pub revision: u32,
    /// The file's content.
    pub record: [u8; RECORD],
}

/// What became of a [`Write`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Written {
    /// [`Write::slot`].
    pub slot: usize,
    /// [`Write::revision`].
    pub revision: u32,
    /// The record is in the flash.
    pub ok: bool,
}

/// What the approvals say about a package.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Check {
    /// It is allowed, with these permissions: id, permissions and all 32 bytes of the hash are those
    /// of its record.
    Allowed(Perms),
    /// No app with this id is allowed.
    New,
    /// An app with this id is allowed, but it is not this one.
    Changed {
        /// The allowed app's version.
        version: heapless::String<VERSION_MAX>,
        /// The allowed app's permissions.
        perms: Perms,
    },
}

/// How far the record of a slot is on its way to the flash.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Flash {
    /// Nothing to write, or the last write has ended.
    Rest,
    /// It has to be written.
    Waiting,
    /// [`Approvals::take_write`] gave it out; the result is to come.
    Taken,
}

/// What an allowed app may find of saved data. It is not kept over a restart of the node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MayFind {
    /// Whatever is there.
    Anything,
    /// Nothing: the user was told that there is none. It has not started since.
    Nothing,
    /// Nothing, and the start with this ticket has to show that there is none.
    NothingAt(u64),
}

#[derive(Debug)]
struct Slot {
    approval: Option<Approval>,
    may_find: MayFind,
    /// What was here before an approval that is not in the flash yet: a failed write brings it back.
    before: Option<(Option<Approval>, MayFind)>,
    /// An app that is not allowed here any more, but may still be in the slot's file.
    stale: Option<AppId>,
    revision: u32,
    flash: Flash,
}

impl Slot {
    const EMPTY: Self = Self {
        approval: None,
        may_find: MayFind::Anything,
        before: None,
        stale: None,
        revision: 0,
        flash: Flash::Rest,
    };

    fn is_for(&self, id: &AppId) -> bool {
        self.approval.as_ref().is_some_and(|a| a.id == *id)
    }

    /// No app is allowed here, but this one may still be in the file.
    fn is_stale_for(&self, id: &AppId) -> bool {
        self.approval.is_none() && self.stale == Some(*id)
    }

    /// The slot has changed and has to be written.
    fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.flash = Flash::Waiting;
    }
}

/// The approvals, at most one for each id.
#[derive(Debug)]
pub struct Approvals {
    /// Always [`SLOTS`] of them.
    slots: Box<[Slot]>,
    /// How often [`Approvals::forget`] was called.
    resets: u32,
}

impl Default for Approvals {
    fn default() -> Self {
        Self::new()
    }
}

impl Approvals {
    /// No app is allowed.
    pub fn new() -> Self {
        Self {
            // Not from an array, which would be on the stack first.
            slots: (0..SLOTS).map(|_| Slot::EMPTY).collect(),
            resets: 0,
        }
    }

    /// Reads every slot: `slots` fills the buffer with a slot's file and returns the file's length (0
    /// without one). The buffer has one byte more than a record, so that a longer file shows.
    ///
    /// Anything not exactly right leaves the slot empty. When two slots have one id, both are empty, and
    /// have to be written, so that the app can be allowed again.
    pub fn load(slots: &mut dyn FnMut(usize, &mut [u8; RECORD + 1]) -> usize) -> Self {
        let mut all = Self::new();
        for (i, slot) in all.slots.iter_mut().enumerate() {
            let mut file = [0; RECORD + 1];
            if slots(i, &mut file) == RECORD {
                slot.approval = file.first_chunk().and_then(decode);
            }
        }
        let ids: Vec<Option<AppId>> = all
            .slots
            .iter()
            .map(|s| s.approval.as_ref().map(|a| a.id))
            .collect();
        for (slot, id) in all.slots.iter_mut().zip(&ids) {
            if id.is_some() && ids.iter().filter(|other| *other == id).count() > 1 {
                slot.approval = None;
                slot.stale = *id;
                slot.changed();
            }
        }
        all
    }

    /// Whether `p` is allowed.
    pub fn check(&self, p: &Package) -> Check {
        let cfg = p.cfg();
        match self.iter().find(|a| a.id == cfg.id) {
            None => Check::New,
            Some(a) if a.hash == *p.hash() && a.perms == cfg.perms => Check::Allowed(a.perms),
            Some(a) => Check::Changed {
                version: a.version.clone(),
                perms: a.perms,
            },
        }
    }

    /// The slot for an approval of `id`: its own, else an empty one, best without an unfinished
    /// removal of another app.
    fn slot_for(&self, id: &AppId) -> Option<usize> {
        let own = self.slots.iter().position(|s| s.is_for(id));
        own.or_else(|| {
            let empty = self.slots.iter().enumerate();
            empty
                .filter(|(_, s)| s.approval.is_none())
                .min_by_key(|(_, s)| match s.stale {
                    Some(stale) if stale == *id => 0,
                    None => 1,
                    Some(_) => 2,
                })
                .map(|(i, _)| i)
        })
    }

    /// Whether [`Approvals::put`] has a slot for `id`.
    pub(crate) fn has_room(&self, id: &AppId) -> bool {
        self.slot_for(id).is_some()
    }

    /// Allows an app: in the slot its id has already, or in an empty one. The slot, which now has to
    /// be written.
    ///
    /// # Errors
    ///
    /// [`Full`] when neither is there. Nothing changes then.
    pub fn put(&mut self, a: Approval) -> Result<usize, Full> {
        let i = self.slot_for(&a.id).ok_or(Full)?;
        let slot = self.slots.get_mut(i).ok_or(Full)?;
        let may_find = core::mem::replace(&mut slot.may_find, MayFind::Anything);
        let old = (slot.approval.replace(a), may_find);
        // After a change that is not written either, what was before that one counts.
        slot.before.get_or_insert(old);
        slot.changed();
        Ok(i)
    }

    /// Ends an approval at once. The slot, which now has to be written; `None` when there was none.
    ///
    /// When the write fails, call this again to repeat it: it gives the slot also for an app that is
    /// not allowed any more but may still be in the flash.
    pub fn remove(&mut self, id: &AppId) -> Option<usize> {
        let own = self.slots.iter().position(|s| s.is_for(id));
        let i = own.or_else(|| self.slots.iter().position(|s| s.is_stale_for(id)))?;
        let slot = self.slots.get_mut(i)?;
        slot.approval = None;
        slot.before = None;
        slot.stale = Some(*id);
        slot.may_find = MayFind::Anything;
        slot.changed();
        Some(i)
    }

    /// Notes what an allowed app may find.
    pub(crate) fn set_may_find(&mut self, id: &AppId, may_find: MayFind) {
        if let Some(slot) = self.slots.iter_mut().find(|s| s.is_for(id)) {
            slot.may_find = may_find;
        }
    }

    /// What [`Approvals::set_may_find`] noted.
    pub(crate) fn may_find(&self, id: &AppId) -> MayFind {
        let slot = self.slots.iter().find(|s| s.is_for(id));
        slot.map_or(MayFind::Anything, |s| s.may_find)
    }

    /// Moves with every [`Approvals::forget`].
    pub(crate) fn resets(&self) -> u32 {
        self.resets
    }

    /// The apps that are allowed, by slot.
    pub fn iter(&self) -> impl Iterator<Item = &Approval> {
        self.slots.iter().filter_map(|s| s.approval.as_ref())
    }

    /// The record of a slot as it is now. An empty slot has a record too, which says so.
    pub fn encode(&self, slot: usize) -> [u8; RECORD] {
        encode(self.slots.get(slot).and_then(|s| s.approval.as_ref()))
    }

    /// The revision of a slot: it is higher after each change.
    pub fn revision(&self, slot: usize) -> u32 {
        self.slots.get(slot).map_or(0, |s| s.revision)
    }

    /// Whether the slot is in the flash as it was at `revision`, and has not changed since.
    pub(crate) fn is_written(&self, slot: usize, revision: u32) -> bool {
        self.slots
            .get(slot)
            .is_some_and(|s| s.revision == revision && s.flash == Flash::Rest)
    }

    /// The next slot that has to be written, as it is now. It has to be written again only after
    /// another change, or when the write fails and the caller repeats the change.
    pub fn take_write(&mut self) -> Option<Write> {
        let i = self.slots.iter().position(|s| s.flash == Flash::Waiting)?;
        let slot = self.slots.get_mut(i)?;
        slot.flash = Flash::Taken;
        Some(Write {
            slot: i,
            revision: slot.revision,
            record: encode(slot.approval.as_ref()),
        })
    }

    /// The result of a write. When the slot has changed since, nothing happens. A failure takes back
    /// an approval that [`Approvals::put`] gave, because the user is told that it was not saved; an
    /// approval that [`Approvals::remove`] ended stays ended until the node restarts.
    ///
    /// What an approval had replaced is allowed again when it is taken back. A second call with the
    /// same result does nothing.
    pub fn written(&mut self, w: Written) {
        let Some(slot) = self.slots.get_mut(w.slot) else {
            return;
        };
        if slot.revision != w.revision || slot.flash != Flash::Taken {
            return;
        }
        slot.flash = Flash::Rest;
        let before = slot.before.take();
        if w.ok {
            slot.stale = None;
        } else if let Some(before) = before {
            let refused = slot.approval.take();
            (slot.approval, slot.may_find) = before;
            if slot.approval.is_none() {
                // The file may hold it all the same.
                slot.stale = slot.stale.or(refused.map(|a| a.id));
            }
            slot.revision = slot.revision.wrapping_add(1);
        }
    }

    /// Forgets all approvals and all writes that wait, so that none lands after a factory reset. The
    /// result of a write from before counts for nothing any more.
    ///
    /// A [`Shelf`](crate::shelf::Shelf) notices it by itself at its next step, whatever that is, and
    /// drops what it was opening: nothing the user allowed before is saved or started afterwards.
    ///
    /// The caller has to see to the rest:
    ///
    /// - A write that [`Approvals::take_write`] gave out before can still reach the flash. The task that
    ///   writes must finish or drop it before it erases the files.
    /// - A [`ShelfOut::Start`](crate::shelf::ShelfOut::Start) that was returned before must be dropped,
    ///   or its app closed.
    /// - Keep this object, and do not put a new one in its place: revisions would start over, so an old
    ///   result could count, and the shelf could miss the reset.
    pub fn forget(&mut self) {
        self.resets = self.resets.wrapping_add(1);
        for slot in &mut self.slots {
            *slot = Slot {
                revision: slot.revision.wrapping_add(1),
                ..Slot::EMPTY
            };
        }
    }
}

const MAGIC: &[u8; 4] = b"EMLA";
const FORMAT: u8 = 1;
/// The bytes the check covers.
const CHECKED: usize = 88;

fn check_bytes(record: &[u8; RECORD]) -> [u8; RECORD - CHECKED] {
    let hash = Sha256::digest(&record[..CHECKED]);
    core::array::from_fn(|i| hash[i])
}

fn encode(a: Option<&Approval>) -> [u8; RECORD] {
    let mut r = [0; RECORD];
    r[..4].copy_from_slice(MAGIC);
    r[4] = FORMAT;
    if let Some(a) = a {
        r[5] = 1;
        r[6..8].copy_from_slice(&a.perms.bits().to_le_bytes());
        r[8..16].copy_from_slice(a.id.padded());
        // Neither can be longer than its field, and the rest stays zero.
        r[16..16 + a.name.len()].copy_from_slice(a.name.as_bytes());
        r[40..40 + a.version.len()].copy_from_slice(a.version.as_bytes());
        r[52..84].copy_from_slice(&a.hash);
    }
    let check = check_bytes(&r);
    r[CHECKED..].copy_from_slice(&check);
    r
}

/// The approval in a record; `None` for an empty one and for one that [`encode`] would not write.
fn decode(r: &[u8; RECORD]) -> Option<Approval> {
    let a = Approval {
        id: AppId::new(unpadded(&r[8..16]))?,
        name: app_name(unpadded(&r[16..40]))?,
        version: app_version(unpadded(&r[40..52]))?,
        perms: Perms::from_bits(u16::from_le_bytes([r[6], r[7]]))?,
        hash: *r[52..84].first_chunk()?,
    };
    // This covers the mark, the format, the padding, the zeros and the check bytes.
    (encode(Some(&a)) == *r).then_some(a)
}

/// `field` up to its first NUL.
fn unpadded(field: &[u8]) -> &[u8] {
    field.split(|&b| b == 0).next().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;

    use super::*;
    use crate::package::FileBuf;
    use crate::test_rng::Rng;

    fn id(s: &str) -> AppId {
        AppId::new(s.as_bytes()).expect("an id")
    }

    fn approval(name: &str, hash: u8) -> Approval {
        Approval {
            id: id(name),
            name: "Snake 2".try_into().expect("short"),
            version: "1.2".try_into().expect("short"),
            perms: Perms::FULLSCREEN.with(Perms::MSG_READ),
            hash: [hash; 32],
        }
    }

    fn package(version: &str, perms: &str) -> Package {
        let cfg = format!("api=1\nid=SNAKE\nname=Snake\nversion={version}\n{perms}");
        let file = |name: &str, data: &[u8]| FileBuf {
            name: name.try_into().expect("short"),
            data: data.to_vec(),
        };
        let files = vec![file("APP.CFG", cfg.as_bytes()), file("MAIN.LUA", b"")];
        let served = Perms::FULLSCREEN.with(Perms::CONTACTS);
        Package::build(id("SNAKE"), files, served).expect("a good app")
    }

    fn approval_of(p: &Package) -> Approval {
        Approval {
            id: p.cfg().id,
            name: p.cfg().name.clone(),
            version: p.cfg().version.clone(),
            perms: p.cfg().perms,
            hash: *p.hash(),
        }
    }

    /// The approvals with these files in the first slots.
    fn load(files: &[&[u8]]) -> Approvals {
        Approvals::load(&mut |i, buf| {
            let file = files.get(i).copied().unwrap_or_default();
            let n = file.len().min(buf.len());
            buf[..n].copy_from_slice(&file[..n]);
            file.len()
        })
    }

    /// Does the next write.
    fn write(a: &mut Approvals, ok: bool) -> Write {
        let w = a.take_write().expect("something to write");
        a.written(Written {
            slot: w.slot,
            revision: w.revision,
            ok,
        });
        w
    }

    fn ids(a: &Approvals) -> Vec<&str> {
        a.iter().map(|a| a.id.as_str()).collect()
    }

    #[test]
    fn a_record_is_the_documented_one() {
        // Computed with Python from the table above.
        let want = "454d4c4101010900534e414b45000000536e616b6520320000000000000000000000000000000000312e32000000000000000000a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5000000002b13ba5f576d0e1b";
        let mut a = Approvals::new();
        assert_eq!(a.put(approval("SNAKE", 0xa5)), Ok(0));
        let hex: String = a.encode(0).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, want);
        let empty = "454d4c4101000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000080fa2da9edfd2fb9";
        let hex: String = a.encode(1).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, empty);
        assert_eq!(a.encode(1), a.encode(SLOTS), "no such slot");
    }

    #[test]
    fn records_come_back() {
        let mut a = Approvals::new();
        let mut longest = approval("ABCDEFGH", 2);
        longest.name = "n".repeat(NAME_MAX).as_str().try_into().expect("fits");
        longest.version = "123456789012".try_into().expect("fits");
        for x in [approval("SNAKE", 1), longest] {
            a.put(x).expect("room");
        }
        let (one, two, none) = (a.encode(0), a.encode(1), a.encode(2));
        let mut b = load(&[&one, &none, &two]);
        assert!(a.iter().eq(b.iter()));
        assert_eq!(b.take_write(), None);
    }

    #[test]
    fn a_record_keeps_every_permission_there_is() {
        let mut all = approval("SNAKE", 1);
        all.perms = Perms::ALL;
        let file = encode(Some(&all));
        let got = load(&[&file]);
        assert_eq!(got.iter().next().map(|a| a.perms), Some(Perms::ALL));
        // Only the bits above the last permission make a record unreadable.
        for bit in 0..16 {
            let mut bad = file;
            bad[6..8].copy_from_slice(&(1u16 << bit).to_le_bytes());
            let check = check_bytes(&bad);
            bad[CHECKED..].copy_from_slice(&check);
            assert_eq!(load(&[&bad]).iter().count(), usize::from(bit < 8), "{bit}");
        }
    }

    #[test]
    fn any_change_of_a_record_empties_its_slot() {
        let good = encode(Some(&approval("SNAKE", 1)));
        assert_eq!(load(&[&good]).iter().count(), 1);
        for at in 0..RECORD {
            for x in 1..=u8::MAX {
                let mut bad = good;
                bad[at] ^= x;
                assert_eq!(load(&[&bad]).iter().count(), 0, "byte {at}, {x:#04x}");
            }
        }
    }

    #[test]
    fn a_wrong_field_empties_the_slot_also_with_right_check_bytes() {
        let good = encode(Some(&approval("SNAKE", 1)));
        for (at, byte) in [
            (0, b'X'),
            (4, 0),
            (4, 2),
            (5, 0),
            (5, 2),
            (7, 1 << 7),
            (7, 1),
            (8, b's'),
            (8, 0),
            (15, b'X'),
            (16, b' '),
            (16, 0),
            (39, b'x'),
            (40, b'_'),
            (40, 0),
            (51, b'1'),
            (84, 1),
            (87, 1),
        ] {
            let mut bad = good;
            bad[at] = byte;
            let check = check_bytes(&bad);
            bad[CHECKED..].copy_from_slice(&check);
            assert_eq!(load(&[&bad]).iter().count(), 0, "byte {at}, {byte:#04x}");
        }
    }

    #[test]
    fn a_file_of_another_length_empties_its_slot() {
        let good = encode(Some(&approval("SNAKE", 1)));
        for len in 0..RECORD {
            assert_eq!(load(&[&good[..len]]).iter().count(), 0, "{len}");
        }
        let mut long = good.to_vec();
        for len in RECORD + 1..RECORD + 200 {
            long.resize(len, 0);
            assert_eq!(load(&[&long]).iter().count(), 0, "{len}");
        }
        let lies = Approvals::load(&mut |_, _| usize::MAX);
        assert_eq!(lies.iter().count(), 0);
    }

    #[test]
    fn random_files_allow_nothing() {
        let mut rng = Rng::new(2);
        for _ in 0..2000 {
            let file = rng.bytes(RECORD);
            assert_eq!(load(&[&file]).iter().count(), 0);
        }
    }

    #[test]
    fn two_records_for_one_app_allow_nothing_and_are_cleared() {
        let (a, b) = (approval("SNAKE", 1), approval("SNAKE", 2));
        let (a, b) = (encode(Some(&a)), encode(Some(&b)));
        let other = encode(Some(&approval("OTHER", 3)));
        for files in [
            vec![&a, &b, &other],
            vec![&a, &a, &other],
            vec![&a, &b, &a, &other],
        ] {
            let files: Vec<&[u8]> = files.into_iter().map(|f| &f[..]).collect();
            let mut all = load(&files);
            assert_eq!(ids(&all), ["OTHER"]);
            for slot in 0..files.len() - 1 {
                let w = write(&mut all, true);
                assert_eq!((w.slot, w.record), (slot, encode(None)));
            }
            assert_eq!(all.take_write(), None);
        }
    }

    #[test]
    fn only_the_same_id_hash_and_permissions_are_allowed() {
        let p = package("1", "permissions=fullscreen\n");
        let mut a = Approvals::new();
        assert_eq!(a.check(&p), Check::New);
        a.put(approval_of(&p)).expect("room");
        assert_eq!(a.check(&p), Check::Allowed(Perms::FULLSCREEN));
        let changed = Check::Changed {
            version: "1".try_into().expect("short"),
            perms: Perms::FULLSCREEN,
        };
        assert_eq!(
            a.check(&package("2", "permissions=fullscreen\n")),
            changed.clone()
        );
        for at in 0..32 {
            let mut other = approval_of(&p);
            other.hash[at] ^= 1;
            a.put(other).expect("room");
            assert_eq!(a.check(&p), changed, "all 32 bytes count");
        }
        let mut more = approval_of(&p);
        more.perms = more.perms.with(Perms::CONTACTS);
        a.put(more).expect("room");
        assert!(matches!(a.check(&p), Check::Changed { .. }));
        let mut other = approval_of(&p);
        other.id = id("OTHER");
        a.remove(&p.cfg().id).expect("was there");
        a.put(other).expect("room");
        assert_eq!(a.check(&p), Check::New);
    }

    #[test]
    fn there_are_16_slots_and_an_app_keeps_its_own() {
        let mut a = Approvals::new();
        for i in 0..SLOTS {
            assert_eq!(a.put(approval(&format!("A{i}"), 0)), Ok(i));
        }
        assert_eq!(a.put(approval("MORE", 0)), Err(Full));
        assert!(!a.has_room(&id("MORE")) && a.has_room(&id("A7")));
        assert_eq!(a.iter().count(), SLOTS);
        assert_eq!(a.put(approval("A7", 9)), Ok(7), "its own slot");
        assert_eq!(a.iter().count(), SLOTS);
        assert_eq!(a.remove(&id("A3")), Some(3));
        assert_eq!(a.remove(&id("MORE")), None);
        assert_eq!(a.put(approval("MORE", 0)), Ok(3));
    }

    #[test]
    fn each_change_is_written_once_and_the_newest_state_counts() {
        let mut a = Approvals::new();
        assert_eq!(a.take_write(), None);
        a.put(approval("SNAKE", 1)).expect("room");
        a.remove(&id("SNAKE")).expect("was there");
        a.put(approval("OTHER", 2)).expect("room");
        a.put(approval("OTHER", 3)).expect("room");
        let mut seen = vec![];
        while let Some(w) = a.take_write() {
            assert_eq!(w.revision, a.revision(w.slot));
            assert_eq!(w.record, a.encode(w.slot));
            seen.push(w.slot);
        }
        seen.dedup();
        assert_eq!(seen.len(), 2, "one write for each slot");
    }

    #[test]
    fn a_late_result_does_not_count_for_another_app() {
        let mut a = Approvals::new();
        a.put(approval("SNAKE", 1)).expect("room");
        let old = a.take_write().expect("a write");
        a.put(approval("SNAKE", 2)).expect("room");
        for ok in [true, false] {
            a.written(Written {
                slot: old.slot,
                revision: old.revision,
                ok,
            });
            assert_eq!(ids(&a), ["SNAKE"]);
            assert!(!a.is_written(old.slot, a.revision(old.slot)));
        }
        let new = write(&mut a, true);
        assert!(new.revision > old.revision);
        assert!(a.is_written(new.slot, new.revision));
        a.written(Written {
            slot: SLOTS,
            revision: 0,
            ok: false,
        });
    }

    #[test]
    fn a_result_without_a_write_does_nothing() {
        let mut a = Approvals::new();
        let slot = a.put(approval("SNAKE", 1)).expect("room");
        for ok in [true, false] {
            a.written(Written {
                slot,
                revision: a.revision(slot),
                ok,
            });
        }
        assert_eq!(ids(&a), ["SNAKE"]);
        assert!(!a.is_written(slot, a.revision(slot)));
        assert!(a.take_write().is_some(), "still to be written");
    }

    #[test]
    fn a_failed_write_takes_a_new_approval_back() {
        let mut a = Approvals::new();
        a.put(approval("SNAKE", 1)).expect("room");
        let w = write(&mut a, false);
        assert_eq!(a.iter().count(), 0);
        assert!(a.revision(w.slot) > w.revision, "that was a change");
        assert_eq!(a.take_write(), None);
        // It may be in the flash all the same, so it can still be removed there.
        assert_eq!(a.remove(&id("SNAKE")), Some(w.slot));
        assert_eq!(write(&mut a, true).record, encode(None));
        assert_eq!(a.remove(&id("SNAKE")), None);
    }

    #[test]
    fn a_failed_write_brings_back_what_was_allowed_before() {
        let mut a = Approvals::new();
        let first = approval("SNAKE", 1);
        a.put(first.clone()).expect("room");
        write(&mut a, true);
        a.put(approval("SNAKE", 2)).expect("room");
        a.put(approval("SNAKE", 3)).expect("room");
        write(&mut a, false);
        assert!(a.iter().eq([&first]), "not the one never written");
        a.put(approval("SNAKE", 4)).expect("room");
        a.remove(&id("SNAKE")).expect("was there");
        write(&mut a, false);
        assert_eq!(a.iter().count(), 0, "the user ended them all");
    }

    #[test]
    fn a_failed_removal_stays_removed_and_can_be_repeated() {
        let mut a = load(&[&encode(None), &encode(Some(&approval("SNAKE", 1)))]);
        assert_eq!(a.remove(&id("SNAKE")), Some(1));
        write(&mut a, false);
        assert_eq!(a.iter().count(), 0);
        assert_eq!(a.take_write(), None);
        // Another app does not take the slot while there are others, and the app itself gets it
        // again, so that it is never in two files.
        assert_eq!(a.put(approval("OTHER", 1)), Ok(0));
        assert_eq!(a.remove(&id("SNAKE")), Some(1));
        write(&mut a, true);
        write(&mut a, false);
        assert_eq!(a.put(approval("SNAKE", 2)), Ok(1));
        write(&mut a, true);
        assert_eq!(a.remove(&id("SNAKE")), Some(1));
        write(&mut a, true);
        assert_eq!(a.remove(&id("SNAKE")), None, "it is gone from the flash");
    }

    #[test]
    fn after_a_reset_nothing_is_left_and_no_old_result_counts() {
        let mut a = Approvals::new();
        a.put(approval("SNAKE", 1)).expect("room");
        let old = a.take_write().expect("a write");
        a.put(approval("OTHER", 1)).expect("room");
        a.forget();
        assert_eq!(a.iter().count(), 0);
        assert_eq!(a.take_write(), None);
        a.put(approval("SNAKE", 2)).expect("room");
        a.take_write().expect("a write");
        a.written(Written {
            slot: old.slot,
            revision: old.revision,
            ok: true,
        });
        assert!(!a.is_written(old.slot, a.revision(old.slot)));
    }
}
