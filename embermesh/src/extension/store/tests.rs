use std::boxed::Box;
use std::format;
use std::string::String as StdString;
use std::vec;
use std::vec::Vec;

use super::*;
use crate::storage::ram::{RamStorage, block_on};

mod stream;

type Ram = RamStorage<48, 9000>;

fn ram() -> Box<Ram> {
    Box::new(Ram::new())
}

/// The group most tests use, its index, and slot A of its section 0.
const G: u8 = 3;
const INDEX: &str = "/x/i03";
const SLOT_0A: &str = "/x/s0300a";

const UNCHANGED_IO: Result<(), CommitError> = Err(CommitError::Unchanged(StoreError::Io));
const UNCHANGED_FULL: Result<(), CommitError> = Err(CommitError::Unchanged(StoreError::NoSpace));

fn commit(r: &mut Ram, dirty: &[(u8, &[u8])]) -> Result<(), CommitError> {
    commit_in(r, G, dirty)
}

fn commit_in(r: &mut Ram, group: u8, dirty: &[(u8, &[u8])]) -> Result<(), CommitError> {
    let v: Vec<Section<'_>> = dirty
        .iter()
        .map(|&(id, data)| Section { id, data })
        .collect();
    block_on(ExtStore::new(r).commit(group, &v))
}

fn section(r: &mut Ram, id: u8) -> Result<Vec<u8>, StoreError> {
    section_in(r, G, id)
}

fn section_in(r: &mut Ram, group: u8, id: u8) -> Result<Vec<u8>, StoreError> {
    let mut b = vec![0xEE; 9000];
    match block_on(ExtStore::new(r).read_section(group, id, &mut b)) {
        Ok(n) => {
            b.truncate(n);
            Ok(b)
        }
        Err(e) => Err(e),
    }
}

fn guard(r: &mut Ram) -> GuardRead<4> {
    block_on(ExtStore::new(r).read_guard())
}

/// A store holding sections 0, 1 and 15.
fn seeded() -> Box<Ram> {
    let mut r = ram();
    commit(&mut r, &[(0, b"old zero"), (1, b"old one"), (15, b"last")]).unwrap();
    r
}

const OLD: [&[u8]; 3] = [b"old zero", b"old one", b"last"];
const NEW: [&[u8]; 3] = [b"new zero, longer", b"", b"last"];
const CHANGE: [(u8, &[u8]); 2] = [(0, NEW[0]), (1, NEW[1])];

/// The three seeded sections; panics if one cannot be read.
fn state(r: &mut Ram) -> [Vec<u8>; 3] {
    [0, 1, 15].map(|id| section(r, id).unwrap())
}

/// How many mutating calls a commit of [`CHANGE`] on [`seeded`] makes.
fn change_ops() -> u32 {
    let mut r = seeded();
    let start = r.ops;
    commit(&mut r, &CHANGE).unwrap();
    r.ops - start
}

#[test]
fn crc32_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn index_round_trip_and_every_flipped_bit_is_refused() {
    let mut ix = Index::EMPTY;
    ix.0[3] = Some(Entry {
        slot: Slot::B,
        len: 70_000,
        crc: 0xDEAD_BEEF,
    });
    let raw = ix.encode();
    assert_eq!(raw.len(), 152);
    assert_eq!(Index::decode(&raw), Some(ix));
    for bit in 0..raw.len() * 8 {
        let mut bad = raw;
        bad[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(Index::decode(&bad), None, "bit {bit}");
    }
    // A valid CRC over another version, and over entries no version writes.
    assert_eq!(raw[3], VERSION);
    for (at, v) in [(3, VERSION + 1), (4, 3u8), (5, 1)] {
        let mut bad = Index::EMPTY.encode();
        bad[at] = v;
        let crc = crc32(&bad[..INDEX_LEN - 4]);
        bad[INDEX_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
        assert_eq!(Index::decode(&bad), None);
    }
    assert_eq!(Index::decode(&[0; INDEX_LEN]), None);
    assert_eq!(Index::decode(&[0xFF; INDEX_LEN]), None);
}

#[test]
fn commit_and_read_back() {
    let mut r = ram();
    assert_eq!(section(&mut r, 0), Err(StoreError::NotFound));
    commit(&mut r, &[(0, b"abc"), (7, b"")]).unwrap();
    assert_eq!(section(&mut r, 0).unwrap(), b"abc");
    assert_eq!(section(&mut r, 7).unwrap(), b"");
    assert_eq!(section(&mut r, 1), Err(StoreError::NotFound));
    assert_eq!(section(&mut r, SECTIONS_MAX), Err(StoreError::Io));
    assert_eq!(section(&mut r, 255), Err(StoreError::Io));
    // A buffer that is too small.
    let mut b = [0u8; 2];
    let got = block_on(ExtStore::new(&mut *r).read_section(G, 0, &mut b));
    assert_eq!(got, Err(StoreError::NoSpace));
}

#[test]
fn bad_arguments_write_nothing() {
    let mut r = ram();
    assert_eq!(commit(&mut r, &[(16, b"x")]), UNCHANGED_IO);
    assert_eq!(commit(&mut r, &[(1, b"x"), (1, b"y")]), UNCHANGED_IO);
    let many: Vec<(u8, &[u8])> = (0..=SECTIONS_MAX).map(|id| (id, &b"x"[..])).collect();
    assert_eq!(commit(&mut r, &many), UNCHANGED_IO);
    assert_eq!(commit(&mut r, &[]), Ok(()));
    for group in [GROUPS_MAX, 255] {
        assert_eq!(commit_in(&mut r, group, &[(0, b"x")]), UNCHANGED_IO);
        assert_eq!(section_in(&mut r, group, 0), Err(StoreError::Io));
        let mut st = ExtStore::new(&mut *r);
        assert_eq!(block_on(st.delete_group(group)), Err(StoreError::Io));
    }
    let long = [0; GUARD_MAX + 1];
    let w = block_on(ExtStore::new(&mut *r).write_guard(&long));
    assert_eq!(w, Err(StoreError::Io));
    assert_eq!((r.ops, r.file_count()), (0, 0));
}

#[test]
fn every_section_of_a_group_can_change_at_once() {
    let mut r = ram();
    let all: Vec<(u8, &[u8])> = (0..SECTIONS_MAX).map(|id| (id, &b"x"[..])).collect();
    commit(&mut r, &all).unwrap();
    commit(&mut r, &all).unwrap();
    assert!((0..SECTIONS_MAX).all(|id| section(&mut r, id).unwrap() == b"x"));
}

#[test]
fn a_cut_or_failure_at_every_write_gives_the_whole_old_or_new_state() {
    let ops = change_ops();
    assert_eq!(ops, 5, "two slots, the index, two removals");
    for k in 0..=ops {
        for mode in 0..3 {
            let mut r = seeded();
            let at = Some(r.ops + k);
            match mode {
                0 => r.cut_at_op = at,
                1 => r.fail_at_op = at,
                _ => r.late_error_at_op = at,
            }
            let res = commit(&mut r, &CHANGE);
            r.cut_at_op = None;
            r.fail_at_op = None;
            r.late_error_at_op = None;
            let now = state(&mut r);
            assert!(res.is_ok() || res == UNCHANGED_IO, "{res:?}");
            let want = if res.is_ok() { NEW } else { OLD };
            assert_eq!(now, want, "op {k}, mode {mode}, {res:?}");
            // The index write is the third one: everything after it is a success.
            assert_eq!(
                res.is_ok(),
                k > 2 || (mode == 2 && k == 2),
                "op {k}, mode {mode}"
            );

            // Nothing stays behind, and the store works on.
            block_on(ExtStore::new(&mut *r).clean_up()).unwrap();
            assert_eq!(r.file_count(), 4, "op {k}, mode {mode}");
            assert_eq!(state(&mut r), want);
            commit(&mut r, &CHANGE).unwrap();
            assert_eq!(state(&mut r), NEW);
            assert_eq!(r.file_count(), 4);
        }
    }
}

#[test]
fn a_cut_or_failure_in_the_first_commit_leaves_never_written_or_the_whole_state() {
    for k in 0..5 {
        for mode in 0..3 {
            let mut r = ram();
            match mode {
                0 => r.cut_at_op = Some(k),
                1 => r.fail_at_op = Some(k),
                _ => r.late_error_at_op = Some(k),
            }
            let res = commit(&mut r, &[(0, b"a"), (1, b"b")]);
            r.cut_at_op = None;
            let got = [section(&mut r, 0), section(&mut r, 1)];
            if res.is_ok() {
                assert_eq!(got, [Ok(b"a".to_vec()), Ok(b"b".to_vec())], "op {k}");
            } else {
                assert_eq!(res, UNCHANGED_IO);
                let none = [Err(StoreError::NotFound), Err(StoreError::NotFound)];
                assert_eq!(got, none, "op {k}, mode {mode}");
            }
            commit(&mut r, &[(0, b"c"), (1, b"d")]).unwrap();
            assert_eq!(section(&mut r, 1).unwrap(), b"d");
        }
    }
}

#[test]
fn an_index_that_cannot_be_read_back_keeps_both_copies() {
    let mut r = seeded();
    // The index write fails and so does every read after it.
    r.late_error_at_op = Some(r.ops + 2);
    let before = r.file_count();
    let res = {
        // Reads fail from the switch on: the index is read once before it.
        struct Failing<'a>(&'a mut Ram, u32);
        impl Storage for Failing<'_> {
            async fn read(&mut self, p: &str, o: u32, b: &mut [u8]) -> Result<usize, StoreError> {
                if self.0.ops >= self.1 {
                    return Err(StoreError::Io);
                }
                self.0.read(p, o, b).await
            }
            async fn len(&mut self, p: &str) -> Result<u32, StoreError> {
                self.0.len(p).await
            }
            async fn write_atomic<W: crate::storage::WriteSource>(
                &mut self,
                p: &str,
                s: &mut W,
            ) -> Result<(), StoreError> {
                self.0.write_atomic(p, s).await
            }
            async fn write_in_place<W: crate::storage::WriteSource>(
                &mut self,
                _: &str,
                _: &mut W,
            ) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
            async fn write_at(&mut self, _: &str, _: u32, _: &[u8]) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
            async fn remove(&mut self, p: &str) -> Result<(), StoreError> {
                self.0.remove(p).await
            }
            async fn format(&mut self) -> Result<(), StoreError> {
                Err(StoreError::Io)
            }
        }
        let limit = r.ops + 3;
        let mut f = Failing(&mut r, limit);
        let dirty = CHANGE.map(|(id, data)| Section { id, data });
        block_on(ExtStore::new(&mut f).commit(G, &dirty))
    };
    assert_eq!(res, Err(CommitError::Unknown(StoreError::Io)));
    assert_eq!(r.file_count(), before + 2, "no slot was removed");
    assert_eq!(state(&mut r), NEW, "the device had made the switch");
}

#[test]
fn repeated_commits_do_not_leak_files() {
    let mut r = seeded();
    for i in 0..50u8 {
        // Every fourth one is interrupted somewhere.
        if i % 4 == 0 {
            r.fail_at_op = Some(r.ops + u32::from(i / 4 % 5));
        }
        let _ = commit(&mut r, &[(0, &[i; 40]), (1, &[i; 30])]);
        r.fail_at_op = None;
        assert!(r.file_count() <= 6, "at most one leftover per section");
        let s = state(&mut r);
        assert_eq!(s[0][0], s[1][0], "sections of one commit never mix");
    }
    commit(&mut r, &[(0, b"x"), (1, b"y")]).unwrap();
    assert_eq!(r.file_count(), 4);
}

#[test]
fn a_damaged_index_is_never_taken_for_never_written() {
    let good = seeded().get(INDEX).unwrap().to_vec();
    let mut flipped = good.clone();
    flipped[20] ^= 1;
    let mut long = good.clone();
    long.push(0);
    // What a later format would write.
    let mut newer = good.clone();
    newer[3] = VERSION + 1;
    let crc = crc32(&newer[..INDEX_LEN - 4]);
    newer[INDEX_LEN - 4..].copy_from_slice(&crc.to_le_bytes());
    let mut newer_and_longer = newer.clone();
    newer_and_longer.extend([7; 40]);
    for (bad, is_newer) in [
        (&flipped[..], false),
        (&good[..100], false),
        (&good[..3], false),
        (&[], false),
        (&long, false),
        (&newer, true),
        (&newer_and_longer, true),
    ] {
        let mut r = seeded();
        r.put(INDEX, bad).unwrap();
        let (files, ops) = (r.file_count(), r.ops);
        assert_eq!(section(&mut r, 0), Err(StoreError::Corrupt));
        assert_eq!(section(&mut r, 9), Err(StoreError::Corrupt));
        assert_eq!(commit(&mut r, &CHANGE), Err(CommitError::IndexLost));
        assert_eq!(newer_index(&mut r, G), Ok(is_newer));
        assert_eq!(r.ops, ops, "nothing written over it");
        let cleaned = block_on(ExtStore::new(&mut *r).clean_up());
        assert_eq!(cleaned, Err(StoreError::Corrupt));
        assert_eq!(r.file_count(), files, "no slot removed");
        // The firmware that knows the format finds everything as it was.
        r.put(INDEX, &good).unwrap();
        assert_eq!(newer_index(&mut r, G), Ok(false));
        assert_eq!(state(&mut r), OLD);
    }
}

fn newer_index(r: &mut Ram, group: u8) -> Result<bool, StoreError> {
    block_on(ExtStore::new(r).is_newer(group))
}

#[test]
fn a_group_that_is_not_there_or_not_readable_is_not_newer() {
    let mut r = seeded();
    assert_eq!(newer_index(&mut r, 0), Ok(false));
    assert_eq!(newer_index(&mut r, GROUPS_MAX), Err(StoreError::Io));
    r.fail_reads = true;
    assert_eq!(newer_index(&mut r, G), Err(StoreError::Io));
    r.fail_reads = false;
    r.discard_writes = true;
    assert_eq!(newer_index(&mut r, G), Err(StoreError::Io));
}

#[test]
fn a_missing_index_next_to_slots_is_lost_until_the_owner_deletes_the_group() {
    let mut r = seeded();
    block_on(r.remove(INDEX)).unwrap();
    assert_eq!(section(&mut r, 0), Err(StoreError::Corrupt));
    assert_eq!(commit(&mut r, &CHANGE), Err(CommitError::IndexLost));
    delete(&mut r, G).unwrap();
    assert_eq!(section(&mut r, 0), Err(StoreError::NotFound));
    assert_eq!(r.file_count(), 0);
    commit(&mut r, &CHANGE).unwrap();
    assert_eq!(section(&mut r, 0).unwrap(), NEW[0]);
}

fn delete(r: &mut Ram, group: u8) -> Result<(), StoreError> {
    block_on(ExtStore::new(r).delete_group(group))
}

fn clean(r: &mut Ram) -> Result<(), StoreError> {
    block_on(ExtStore::new(r).clean_up())
}

#[test]
fn a_cut_or_failure_in_a_deletion_leaves_the_whole_group_or_none_of_it() {
    // The empty index, 32 slots, the index.
    for k in 0..=34 {
        for mode in 0..3 {
            let mut r = seeded();
            commit_in(&mut r, 0, &[(0, b"other")]).unwrap();
            let at = Some(r.ops + k);
            match mode {
                0 => r.cut_at_op = at,
                1 => r.fail_at_op = at,
                _ => r.late_error_at_op = at,
            }
            let res = delete(&mut r, G);
            r.cut_at_op = None;
            r.fail_at_op = None;
            r.late_error_at_op = None;
            if k == 0 && mode < 2 {
                assert_eq!(res, Err(StoreError::Io));
                assert_eq!(state(&mut r), OLD);
            } else {
                for id in [0, 1, 15] {
                    let got = section(&mut r, id);
                    assert_eq!(got, Err(StoreError::NotFound), "op {k}, mode {mode}");
                }
            }
            // Again, until it is done; the other group stays.
            delete(&mut r, G).unwrap();
            assert_eq!(section_in(&mut r, 0, 0).unwrap(), b"other");
            assert_eq!(r.file_count(), 2, "op {k}, mode {mode}");
        }
    }
}

#[test]
fn a_cut_or_failure_in_a_deletion_on_a_full_volume_never_leaves_a_part_that_reads_as_good() {
    // The empty index that does not fit, the index, 32 slots, the index again.
    for k in 0..=35 {
        for mode in 0..3 {
            let mut r = seeded();
            r.volume_blocks = Some(1); // the index
            let at = Some(r.ops + k);
            match mode {
                0 => r.cut_at_op = at,
                1 => r.fail_at_op = at,
                _ => r.late_error_at_op = at,
            }
            let _ = delete(&mut r, G);
            r.cut_at_op = None;
            r.fail_at_op = None;
            r.late_error_at_op = None;
            let got = [0, 1, 15].map(|id| section(&mut r, id));
            if got[0].is_ok() {
                assert!(k < 2, "op {k}, mode {mode}");
                assert_eq!(state(&mut r), OLD);
            } else {
                let lost = got[0] == Err(StoreError::Corrupt);
                let all = Err(if lost {
                    StoreError::Corrupt
                } else {
                    StoreError::NotFound
                });
                assert_eq!(got, [all.clone(), all.clone(), all], "op {k}, mode {mode}");
                if lost {
                    assert_eq!(commit(&mut r, &CHANGE), Err(CommitError::IndexLost));
                }
            }
            delete(&mut r, G).unwrap();
            assert_eq!(r.file_count(), 0, "op {k}, mode {mode}");
        }
    }
}

#[test]
fn a_group_can_be_deleted_from_a_full_volume() {
    let mut r = seeded();
    let big = [5; 5000];
    commit(&mut r, &[(0, &big), (1, &big)]).unwrap();
    r.volume_blocks = Some(5); // two blocks each, one for the index
    assert_eq!(commit(&mut r, &CHANGE), UNCHANGED_FULL);
    delete(&mut r, G).unwrap();
    assert_eq!(r.file_count(), 0);
    delete(&mut r, G).unwrap();
}

#[test]
fn groups_are_independent() {
    let mut r = ram();
    for g in 0..GROUPS_MAX {
        commit_in(&mut r, g, &[(0, &[g; 9]), (15, &[g])]).unwrap();
    }
    assert_eq!(r.file_count(), 24);
    // Group 3 loses its index, group 5 has a leftover, group 6 goes.
    r.put(INDEX, b"junk").unwrap();
    r.put("/x/s0500b", b"left").unwrap();
    r.put("/x/s0300b", b"perhaps the last copy").unwrap();
    delete(&mut r, 6).unwrap();
    assert_eq!(clean(&mut r), Err(StoreError::Corrupt));
    assert_eq!(r.get("/x/s0500b"), None, "the other groups are cleaned");
    assert!(r.get("/x/s0300b").is_some());
    for g in 0..GROUPS_MAX {
        let want = match g {
            3 => Err(StoreError::Corrupt),
            6 => Err(StoreError::NotFound),
            _ => Ok(vec![g; 9]),
        };
        assert_eq!(section_in(&mut r, g, 0), want);
        let res = commit_in(&mut r, g, &[(1, b"more")]);
        assert_eq!(res.is_ok(), g != 3);
    }
    // One store that saw a group empty still finds the others.
    delete(&mut r, 0).unwrap();
    let mut st = ExtStore::new(&mut *r);
    let mut b = [0; 9];
    block_on(async {
        for _ in 0..2 {
            let none = st.read_section(0, 0, &mut b).await;
            assert_eq!(none, Err(StoreError::NotFound));
            assert_eq!(st.read_section(1, 0, &mut b).await, Ok(9));
        }
        let new = [Section { id: 0, data: b"n" }];
        st.commit(0, &new).await.unwrap();
        assert_eq!(st.read_section(0, 0, &mut b).await, Ok(1));
    });
}

#[test]
fn slot_names_round_trip() {
    for group in 0..GROUPS_MAX {
        for id in 0..SECTIONS_MAX {
            for slot in Slot::BOTH {
                let p = slot_path(group, id, slot, "").unwrap();
                assert_eq!(parse_slot(&p[3..]), Some((group, id, slot)));
            }
        }
    }
    for other in [
        "",
        "s0000",
        "s0000c",
        "s0800a",
        "s0016a",
        "s00:0a",
        "S0000a",
        "s0000a.tmp",
        "i00",
        "guard",
    ] {
        assert_eq!(parse_slot(other), None, "{other}");
    }
}

#[test]
fn clean_up_removes_every_temporary_file_and_no_other() {
    let mut r = seeded();
    block_on(ExtStore::new(&mut *r).write_file("keep", b"k")).unwrap();
    let kept = r.file_count();
    for p in [
        "/x/guard.tmp",
        "/x/i03.tmp",
        "/x/i07.tmp",
        "/x/s0300b.tmp",
        "/x/s0715a.tmp",
        "/x/f-gone.tmp",
        "/x/f-abcdefghijklmnopqrstuvwx.tmp",
    ] {
        r.put(p, b"t").unwrap();
    }
    // Not the store's: outside its directory, or a name it never makes.
    r.put("/prefs.json.tmp", b"o").unwrap();
    r.put("/x/s0900a", b"a later firmware").unwrap();
    for p in ["/x/F-A.tmp", "/x/\u{e9}.tmp", "/x/a b.tmp", "/x/..\\a.tmp"] {
        r.put(p, b"not ours").unwrap();
    }
    clean(&mut r).unwrap();
    assert_eq!(r.file_count(), kept + 6);
    assert_eq!(state(&mut r), OLD);
}

#[test]
fn remove_files_keeps_what_the_caller_names() {
    let mut r = seeded();
    block_on(ExtStore::new(&mut *r).write_guard(b"abcd")).unwrap();
    let own = r.file_count();
    for i in 0..13 {
        let name = format!("blob{i}");
        block_on(ExtStore::new(&mut *r).write_file(&name, name.as_bytes())).unwrap();
        r.put(&format!("/x/f-{name}.tmp"), b"half").unwrap();
    }
    r.put("/x/f-UPPER", b"no name of ours").unwrap();
    // A failure stops it; the next call finishes.
    let keep = |n: &str| n == "blob3" || n == "blob12";
    r.fail_at_op = Some(r.ops + 6);
    let mut st = ExtStore::new(&mut *r);
    assert_eq!(block_on(st.remove_files(keep)), Err(StoreError::Io));
    block_on(ExtStore::new(&mut *r).remove_files(keep)).unwrap();
    assert_eq!(r.file_count(), own + 3);
    assert_eq!(r.get("/x/f-blob12"), Some(&b"blob12"[..]));
    assert_eq!(state(&mut r), OLD);
    assert_eq!(guard(&mut r), GuardRead::Bytes(*b"abcd"));
    r.fail_reads = true;
    let res = block_on(ExtStore::new(&mut *r).remove_files(|_| false));
    assert_eq!(res, Err(StoreError::Io));
}

#[test]
fn an_unreadable_index_is_an_error_and_a_passing_fault_is_not() {
    let mut r = seeded();
    r.fail_next_reads = 2;
    assert_eq!(section(&mut r, 0).unwrap(), OLD[0]);
    r.fail_reads = true;
    assert_eq!(section(&mut r, 0), Err(StoreError::Io));
    assert_eq!(commit(&mut r, &CHANGE), UNCHANGED_IO);
    r.fail_reads = false;
    r.fail_len = Some(INDEX);
    assert_eq!(section(&mut r, 0), Err(StoreError::Io));
    r.fail_len = None;
    assert_eq!(state(&mut r), OLD);
}

#[test]
fn a_damaged_section_is_corrupt_and_the_others_stay() {
    let mut damaged = OLD[0].to_vec();
    damaged[3] ^= 0x10;
    for bad in [Some(&damaged[..]), Some(&OLD[0][..4]), Some(b""), None] {
        let mut r = seeded();
        match bad {
            Some(b) => r.put(SLOT_0A, b).unwrap(),
            None => block_on(r.remove(SLOT_0A)).unwrap(),
        }
        let mut b = [0xEE; 16];
        let got = block_on(ExtStore::new(&mut *r).read_section(G, 0, &mut b));
        assert_eq!(got, Err(StoreError::Corrupt));
        assert!(b[..OLD[0].len()].iter().all(|&x| x == 0 || x == 0xEE));
        assert_eq!(section(&mut r, 1).unwrap(), OLD[1]);
        // A new content repairs it.
        commit(&mut r, &[(0, b"fresh")]).unwrap();
        assert_eq!(section(&mut r, 0).unwrap(), b"fresh");
    }
}

#[test]
fn guard_never_written_bytes_and_unreadable() {
    let mut r = ram();
    assert_eq!(guard(&mut r), GuardRead::NeverWritten);
    block_on(ExtStore::new(&mut *r).write_guard(b"abcd")).unwrap();
    assert_eq!(guard(&mut r), GuardRead::Bytes(*b"abcd"));
    for bad in [&b""[..], b"abc", b"abcde"] {
        r.put(GUARD, bad).unwrap();
        assert_eq!(guard(&mut r), GuardRead::Unreadable);
    }
    r.put(GUARD, b"abcd").unwrap();
    // Two failed reads are tried again, three are not.
    r.fail_next_reads = 2;
    assert_eq!(guard(&mut r), GuardRead::Bytes(*b"abcd"));
    r.fail_next_reads = 3;
    assert_eq!(guard(&mut r), GuardRead::Unreadable);
    assert_eq!(r.fail_next_reads, 0);
    r.fail_len = Some(GUARD);
    assert_eq!(guard(&mut r), GuardRead::Unreadable);
    r.fail_len = None;
    // A failed write keeps the old record.
    r.fail_writes = 1;
    let w = block_on(ExtStore::new(&mut *r).write_guard(b"wxyz"));
    assert_eq!(w, Err(StoreError::Io));
    assert_eq!(guard(&mut r), GuardRead::Bytes(*b"abcd"));
    block_on(ExtStore::new(&mut *r).delete_guard()).unwrap();
    block_on(ExtStore::new(&mut *r).delete_guard()).unwrap();
    assert_eq!(guard(&mut r), GuardRead::NeverWritten);
}

#[test]
fn a_volume_that_is_not_in_use_is_never_taken_for_an_empty_one() {
    // Not mountable, and set aside for another reason: `unmountable` is false then.
    for unmountable in [true, false] {
        let mut r = ram(); // empty: every read would say "not found"
        r.unmountable = unmountable;
        r.discard_writes = true;
        assert_eq!(guard(&mut r), GuardRead::Unreadable);
        assert_eq!(section(&mut r, 0), Err(StoreError::Io));
        assert_eq!(commit(&mut r, &CHANGE), UNCHANGED_IO);
        let mut st = ExtStore::new(&mut *r);
        let mut b = [0u8; 4];
        let io = Err(StoreError::Io);
        block_on(async {
            assert_eq!(st.write_guard(b"abcd").await, io);
            assert_eq!(st.delete_guard().await, io);
            assert_eq!(st.delete_group(0).await, io);
            assert_eq!(st.clean_up().await, io);
            assert_eq!(st.remove_files(|_| false).await, io);
            assert_eq!(st.write_file("a", b"x").await, io);
            assert_eq!(st.write_file_keeping("a", b"x", 0).await, io);
            assert_eq!(st.read_file("a", 0, &mut b).await, Err(StoreError::Io));
            assert_eq!(st.remove_file("a").await, io);
            assert_eq!(st.space().await, Err(StoreError::Io));
        });
        assert_eq!((r.ops, r.formats), (0, 0));
    }
}

#[test]
fn space_is_what_is_left_of_the_volume() {
    let mut r = ram();
    assert_eq!(block_on(ExtStore::new(&mut *r).space()), Ok(None));
    for (total, room) in [(23, 15), (9, 1), (8, 0), (3, 0)] {
        r.volume_blocks = Some(total);
        let s = block_on(ExtStore::new(&mut *r).space()).unwrap().unwrap();
        assert_eq!(
            (s.block_size, s.total, s.free, s.reserve),
            (4096, total, total, RESERVE_BLOCKS)
        );
        assert_eq!(s.for_sections(), room);
        for (len, blocks) in [(0, 0), (1, 1), (4088, 1), (4089, 2), (2 * 4088, 2)] {
            assert_eq!(s.blocks_for(len), blocks, "{len}");
        }
    }
}

#[test]
fn every_write_leaves_the_reserve() {
    // An 8 KiB section counts as 3 blocks (pointers) and takes 2 here; the index takes 1.
    let big = [7u8; 8192];
    let mut r = ram();
    // Two index copies, 3 of data, 2 of metadata, 4 of reserve.
    r.volume_blocks = Some(10);
    assert_eq!(commit(&mut r, &[(0, &big)]), UNCHANGED_FULL);
    assert_eq!(r.file_count(), 0);
    r.volume_blocks = Some(11);
    commit(&mut r, &[(0, &big)]).unwrap();

    // Both copies of the section are held at once: 3 blocks used, 10 more needed.
    r.volume_blocks = Some(12);
    assert_eq!(commit(&mut r, &[(0, &big)]), UNCHANGED_FULL);
    assert_eq!(section(&mut r, 0).unwrap(), big);
    r.volume_blocks = Some(13);
    // Leftovers in the way are removed first, also those of plain files.
    r.put("/x/s0305b", &big).unwrap();
    r.put("/x/f-a.tmp", &big).unwrap();
    commit(&mut r, &[(0, &big)]).unwrap();
    assert_eq!(r.get("/x/s0305b"), None);

    // A first guard record keeps it too: 3 used, 1 of data, 2 of metadata, 4 of reserve.
    r.volume_blocks = Some(9);
    let mut st = ExtStore::new(&mut *r);
    assert_eq!(block_on(st.write_guard(b"abcd")), Err(StoreError::NoSpace));
    r.volume_blocks = Some(10);
    block_on(ExtStore::new(&mut *r).write_guard(b"abcd")).unwrap();
    // Replacing it needs no block, whatever its length.
    r.volume_blocks = Some(3);
    let mut st = ExtStore::new(&mut *r);
    block_on(st.write_guard(&[9; GUARD_MAX])).unwrap();
    block_on(st.write_guard(b"efgh")).unwrap();
    assert_eq!(guard(&mut r), GuardRead::Bytes(*b"efgh"));
}

#[test]
fn plain_files_leave_room_for_a_commit() {
    let mut r = ram();
    let block = [1u8; 4000];
    let three = [0, 1, 2].map(|id| (id, &block[..]));
    commit(&mut r, &three).unwrap();
    r.volume_blocks = Some(19);
    let mut n = 0;
    while block_on(ExtStore::new(&mut *r).write_file(&format!("f{n}"), &block)).is_ok() {
        n += 1;
    }
    let free = block_on(r.free_blocks("/")).unwrap().unwrap().free;
    // The check counts the metadata blocks a write may take, which this store never uses.
    assert_eq!((n, free), (2, FILE_RESERVE_BLOCKS + METADATA_BLOCKS));
    commit(&mut r, &three).unwrap();
}

#[test]
fn a_file_leaves_the_reserve_and_what_the_caller_keeps() {
    let write =
        |r: &mut Ram, keep| block_on(ExtStore::new(r).write_file_keeping("f", &[1; 4088], keep));
    for keep in [0, 1, 7, 12] {
        let mut r = ram();
        // One block of data, and the metadata.
        let least = RESERVE_BLOCKS + keep + METADATA_BLOCKS + 1;
        r.volume_blocks = Some(least - 1);
        assert_eq!(write(&mut r, keep), Err(StoreError::NoSpace), "{keep}");
        assert_eq!(r.file_count(), 0);
        r.volume_blocks = Some(least);
        write(&mut r, keep).unwrap();
        // The old and the new content are held at once.
        assert_eq!(write(&mut r, keep), Err(StoreError::NoSpace), "{keep}");
        r.volume_blocks = Some(least + 1);
        write(&mut r, keep).unwrap();
    }

    // `write_file` is the case that keeps 7.
    for total in [13, 14] {
        let [mut a, mut b] = [ram(), ram()];
        a.volume_blocks = Some(total);
        b.volume_blocks = Some(total);
        let plain = block_on(ExtStore::new(&mut *a).write_file("f", &[1; 4088]));
        assert_eq!(plain, write(&mut b, 7));
        assert_eq!(plain.is_ok(), total == 14);
    }

    // The sum does not wrap to a small number.
    let mut r = ram();
    r.volume_blocks = Some(1000);
    for keep in [u32::MAX, u32::MAX - RESERVE_BLOCKS, u32::MAX - 6] {
        assert_eq!(write(&mut r, keep), Err(StoreError::NoSpace), "{keep}");
    }
    assert_eq!(r.file_count(), 0);
}

#[test]
fn blocks_for_counts_the_pointers() {
    assert_eq!(blocks_for(0, 4096), 0);
    assert_eq!(blocks_for(1, 4096), 1);
    assert_eq!(blocks_for(4088, 4096), 1);
    assert_eq!(blocks_for(8192, 4096), 3);
    assert_eq!(blocks_for(100, 0), 100);
    assert_eq!(blocks_for(usize::MAX, 4096), u32::MAX);
}

#[test]
fn plain_files_and_their_names() {
    let mut r = ram();
    let longest = "a".repeat(FILE_NAME_MAX);
    let mut st = ExtStore::new(&mut *r);
    let mut b = [0u8; 4];
    block_on(async {
        // Names of the store's own files are free: plain files have a prefix.
        for name in [
            "a",
            "index",
            "guard",
            "s00a",
            ".",
            "..",
            "-",
            "z9_.-",
            longest.as_str(),
        ] {
            st.write_file(name, name.as_bytes()).await.unwrap();
            let n = st.read_file(name, 0, &mut b).await.unwrap();
            assert_eq!(&b[..n], &name.as_bytes()[..name.len().min(4)]);
        }
        let too_long = "a".repeat(FILE_NAME_MAX + 1);
        for name in [
            "", "A", "a/b", "../a", "a b", "\u{e9}", "a\0", ".tmp", "a.tmp", &too_long,
        ] {
            assert_eq!(
                st.write_file(name, b"x").await,
                Err(StoreError::Io),
                "{name:?}"
            );
            assert_eq!(st.read_file(name, 0, &mut b).await, Err(StoreError::Io));
            assert_eq!(st.remove_file(name).await, Err(StoreError::Io));
        }
        assert_eq!(st.read_file("index", 3, &mut b).await, Ok(2));
        assert_eq!(&b[..2], b"ex");
        assert_eq!(st.read_file("index", 5, &mut b).await, Ok(0));
        assert_eq!(
            st.read_file("none", 0, &mut b).await,
            Err(StoreError::NotFound)
        );
        st.remove_file("index").await.unwrap();
        assert_eq!(st.remove_file("index").await, Err(StoreError::NotFound));
    });
    // They are no trace of a lost index.
    assert_eq!(section(&mut r, 0), Err(StoreError::NotFound));
    assert!(r.get(&format!("/x/f-{longest}")).is_some());
}

/// The bound the documentation of `commit` gives, on this host. The storage backend's own
/// buffers come on top.
#[test]
fn the_commit_future_is_small() {
    let mut r = ram();
    let mut st = ExtStore::new(&mut *r);
    let n = size_of_val(&st.commit(0, &[]));
    assert!(n < 1800, "{n}");
    let from = size_of_val(&st.commit_from(0, &[], &mut Slices(&[])));
    assert!(from < 1700, "{from}");
    let mut b = [0; 1];
    let read = size_of_val(&st.read_section_parts(0, 0, &mut b, |_, _| {}));
    assert!(read < 1000, "{read}");
}

#[test]
fn a_commit_error_says_what_is_stored() {
    for (e, want) in [
        (
            CommitError::Unchanged(StoreError::NoSpace),
            "not stored, the old state is in place: no space left",
        ),
        (
            CommitError::Unknown(StoreError::Io),
            "the old or the new state is stored: storage I/O error",
        ),
        (
            CommitError::IndexLost,
            "the index of the group cannot be read",
        ),
    ] {
        assert_eq!(format!("{e}"), want);
    }
}
