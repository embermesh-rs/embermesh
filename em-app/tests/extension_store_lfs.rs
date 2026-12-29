//! The extension store on a real littlefs volume the size of the nRF54L15's (23 blocks of
//! 4 KiB): a power cut before and in the middle of every flash operation, a volume that is full to
//! the last block, and the reserve that keeps room for the owner's settings.

use em_app::storage::{LfsStore, NoExt, RamBlockDevice};
use embermesh::extension::store::{FILE_RESERVE_BLOCKS, GUARD_MAX, RESERVE_BLOCKS};
use embermesh::extension::{CommitError, ExtStore, GuardRead, Section, SectionSource};
use embermesh::storage::ram::block_on;
use embermesh::storage::{SliceSource, Storage, StoreError};

type Dev = RamBlockDevice<{ 23 * 4096 }>;
type Lfs = LfsStore<Dev, NoExt>;

fn open(dev: Dev) -> Lfs {
    LfsStore::open(dev, None).0
}

/// Runs a test body with room for the flash images, which unoptimised code moves by value.
fn on_big_stack(body: fn()) {
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(body)
        .unwrap()
        .join()
        .unwrap();
}

/// The group of the tests that need only one.
const G: u8 = 1;

fn commit(s: &mut Lfs, a: &[u8], b: &[u8]) -> Result<(), CommitError> {
    let dirty = [Section { id: 2, data: a }, Section { id: 11, data: b }];
    block_on(ExtStore::new(s).commit(G, &dirty))
}

fn read(s: &mut Lfs, id: u8) -> Result<Vec<u8>, StoreError> {
    read_in(s, G, id)
}

fn read_in(s: &mut Lfs, group: u8, id: u8) -> Result<Vec<u8>, StoreError> {
    let mut buf = vec![0u8; 9000];
    let n = block_on(ExtStore::new(s).read_section(group, id, &mut buf))?;
    buf.truncate(n);
    Ok(buf)
}

fn read_streamed(s: &mut Lfs, id: u8) -> Vec<u8> {
    let (mut buf, mut got) = ([0; 512], Vec::new());
    let mut st = ExtStore::new(s);
    let read = st.read_section_parts(G, id, &mut buf, |_, part| got.extend_from_slice(part));
    assert_eq!(block_on(read), Ok(got.len()));
    got
}

fn free(s: &mut Lfs) -> u32 {
    block_on(s.free_blocks("/x")).unwrap().unwrap().free
}

fn guard(s: &mut Lfs) -> GuardRead<4> {
    block_on(ExtStore::new(s).read_guard())
}

/// The names of the files in `/x`, sorted.
fn names(s: &mut Lfs) -> Vec<String> {
    let mut v = Vec::new();
    block_on(s.list_files("/x", &mut |n| v.push(n.to_owned()))).unwrap();
    v.sort();
    v
}

/// Runs `change` with the power cut after `k` flash operations, then boots again. With `tear` the
/// next operation still does half of its work. The second value is false once `change` needs
/// fewer operations than that.
fn cut_after(base: &Dev, k: u32, tear: bool, change: impl Fn(&mut Lfs)) -> (Lfs, bool) {
    let mut dev = base.clone();
    dev.fail_after = Some(k);
    dev.tear = tear;
    let mut s = open(dev);
    change(&mut s);
    let (mut dev, _) = s.into_devices();
    let cut = dev.fail_after == Some(0);
    dev.fail_after = None;
    dev.tear = false;
    (open(dev), cut)
}

/// Cuts `change` before and in the middle of every flash operation and hands each volume to
/// `check` after the next boot. Returns the number of operations.
fn sweep(base: &Dev, change: impl Fn(&mut Lfs), mut check: impl FnMut(&mut Lfs, &str)) -> u32 {
    let mut ops = 0;
    for tear in [false, true] {
        for k in 0.. {
            let (mut s, cut) = cut_after(base, k, tear, &change);
            check(&mut s, &format!("op {k}, torn {tear}"));
            if !cut {
                ops = k;
                break;
            }
        }
    }
    ops
}

/// Fills the volume with files of the owner until no block is free.
fn fill(s: &mut Lfs) {
    let mut n = 0;
    while free(s) > 0 {
        let p = format!("/owner{n}");
        block_on(s.write_atomic(&p, &mut SliceSource::new(&[n; 3000]))).unwrap();
        n += 1;
    }
}

#[test]
fn a_cut_at_every_flash_operation_keeps_the_old_or_the_new_state() {
    on_big_stack(a_cut_at_every_flash_operation_keeps_the_old_or_the_new_state_body);
}

fn a_cut_at_every_flash_operation_keeps_the_old_or_the_new_state_body() {
    cut_everywhere(|s, a, b| {
        let _ = commit(s, a, b);
    });
}

#[test]
fn a_cut_in_a_streamed_commit_keeps_the_old_or_the_new_state() {
    on_big_stack(|| {
        cut_everywhere(|s, a, b| {
            let mut src = Parts([a, b]);
            let _ = block_on(ExtStore::new(s).commit_from(G, &[2, 11], &mut src));
        });
    });
}

/// Sections 2 and 11, in parts of up to 100 bytes.
struct Parts<'a>([&'a [u8]; 2]);

impl SectionSource for Parts<'_> {
    fn len(&self, id: u8) -> Option<usize> {
        Some(self.0[usize::from(id == 11)].len())
    }

    fn read(&mut self, id: u8, at: usize, out: &mut [u8]) -> usize {
        let rest = &self.0[usize::from(id == 11)][at..];
        let n = rest.len().min(out.len()).min(100);
        out[..n].copy_from_slice(&rest[..n]);
        n
    }
}

fn cut_everywhere(write: impl Fn(&mut Lfs, &[u8], &[u8])) {
    let (old_a, old_b) = ([1u8; 5000], [2u8; 50]);
    let (new_a, new_b) = ([3u8; 4500], [4u8; 700]);
    let mut s = open(Dev::new());
    commit(&mut s, &old_a, &old_b).unwrap();
    let steady = free(&mut s);
    let base = s.into_devices().0;

    let (mut olds, mut news) = (0, 0);
    let change = |s: &mut Lfs| write(s, &new_a, &new_b);
    sweep(&base, change, |s, at| {
        let got = (read_streamed(s, 2), read(s, 11).unwrap());
        if got.0 == old_a {
            assert_eq!(got.1, old_b, "{at}");
            olds += 1;
        } else {
            assert_eq!((&got.0[..], &got.1[..]), (&new_a[..], &new_b[..]), "{at}");
            news += 1;
        }
        block_on(ExtStore::new(s).clean_up()).unwrap();
        assert_eq!(names(s).len(), 3, "{at}");
        // The 700 bytes take a block of their own, the 50 do not.
        assert!(free(s) + 1 >= steady, "{at}: blocks leaked");
    });
    assert!(olds > 20 && news > 2, "{olds} old, {news} new");
}

#[test]
fn a_cut_in_the_first_commit_is_never_a_lost_state() {
    on_big_stack(a_cut_in_the_first_commit_is_never_a_lost_state_body);
}

fn a_cut_in_the_first_commit_is_never_a_lost_state_body() {
    let mut s = open(Dev::new());
    block_on(ExtStore::new(&mut s).write_guard(b"abcd")).unwrap();
    let base = s.into_devices().0;
    let change = |s: &mut Lfs| {
        let _ = commit(s, b"a", &[7; 600]);
    };
    let ops = sweep(&base, change, |s, at| {
        match read(s, 2) {
            Ok(a) => {
                assert_eq!(a, b"a");
                assert_eq!(read(s, 11).unwrap(), [7; 600]);
            }
            Err(e) => {
                assert_eq!(e, StoreError::NotFound, "{at}");
                assert_eq!(read(s, 11), Err(StoreError::NotFound));
            }
        }
        assert_eq!(guard(s), GuardRead::Bytes(*b"abcd"));
        commit(s, b"c", b"d").unwrap();
    });
    assert!(ops > 10);
}

/// Two groups, a guard record, and two plain files.
fn two_groups() -> Dev {
    let mut s = open(Dev::new());
    commit(&mut s, &[1; 3000], &[2; 300]).unwrap();
    let mut st = ExtStore::new(&mut s);
    block_on(async {
        let other = [Section {
            id: 2,
            data: b"other",
        }];
        st.commit(0, &other).await.unwrap();
        st.write_guard(b"abcd").await.unwrap();
        // The small one first: it takes no block, and the others use up what files may take.
        st.write_file("drop2", b"small").await.unwrap();
        st.write_file("keep", &[5; 500]).await.unwrap();
        st.write_file("drop", &[6; 500]).await.unwrap();
    });
    s.into_devices().0
}

/// What none of the changes to [`two_groups`] may touch.
fn check_others(s: &mut Lfs, at: &str) {
    assert_eq!(read_in(s, 0, 2).unwrap(), b"other", "{at}");
    let mut b = [0; 500];
    let n = block_on(ExtStore::new(s).read_file("keep", 0, &mut b));
    assert_eq!((n, b), (Ok(500), [5; 500]), "{at}");
}

#[test]
fn a_cut_in_a_deletion_leaves_the_whole_group_or_none_of_it() {
    on_big_stack(|| {
        let (mut whole, mut none) = (0, 0);
        let change = |s: &mut Lfs| {
            let _ = block_on(ExtStore::new(s).delete_group(G));
        };
        sweep(&two_groups(), change, |s, at| {
            match (read(s, 2), read(s, 11)) {
                (Ok(a), Ok(b)) => {
                    assert_eq!((a, b), (vec![1; 3000], vec![2; 300]), "{at}");
                    whole += 1;
                }
                got => {
                    let gone = (Err(StoreError::NotFound), Err(StoreError::NotFound));
                    assert_eq!(got, gone, "{at}");
                    none += 1;
                }
            }
            check_others(s, at);
            assert_eq!(guard(s), GuardRead::Bytes(*b"abcd"), "{at}");
            block_on(ExtStore::new(s).delete_group(G)).unwrap();
            block_on(ExtStore::new(s).clean_up()).unwrap();
            assert!(!names(s).iter().any(|n| n.contains("01")), "{at}");
        });
        assert!(whole > 2 && none > 6, "{whole} whole, {none} none");
    });
}

#[test]
fn a_cut_in_the_clean_up_loses_nothing_that_is_in_use() {
    on_big_stack(|| {
        let mut s = open(two_groups());
        let leftovers = [
            "/x/s0102b",
            "/x/s0111b.tmp",
            "/x/i01.tmp",
            "/x/guard.tmp",
            "/x/f-keep.tmp",
            "/x/f-never.tmp",
        ];
        for p in leftovers {
            block_on(s.write_atomic(p, &mut SliceSource::new(&[8; 100]))).unwrap();
        }
        let before = names(&mut s).len();
        let tidy = |s: &mut Lfs| {
            let mut st = ExtStore::new(s);
            block_on(async {
                st.clean_up().await?;
                st.remove_files(|n| n == "keep").await
            })
        };
        let change = |s: &mut Lfs| {
            let _ = tidy(s);
        };
        let ops = sweep(&s.into_devices().0, change, |s, at| {
            assert_eq!(read(s, 2).unwrap(), [1; 3000], "{at}");
            assert_eq!(read(s, 11).unwrap(), [2; 300], "{at}");
            assert_eq!(guard(s), GuardRead::Bytes(*b"abcd"), "{at}");
            check_others(s, at);
            tidy(s).unwrap();
            assert_eq!(names(s).len(), before - leftovers.len() - 2, "{at}");
        });
        assert!(ops >= 8);
    });
}

#[test]
fn the_guard_can_be_replaced_on_a_full_volume_and_through_every_cut() {
    on_big_stack(|| {
        // A small directory, and one that fills more than one pair of blocks.
        for files in [0, 150] {
            let mut s = open(Dev::new());
            block_on(ExtStore::new(&mut s).write_guard(&[0; GUARD_MAX])).unwrap();
            for i in 0..files {
                // Not through the store, whose reserve stops before the directory is that large.
                let p = format!("/x/f-a-long-name-of-a-blob{i}");
                block_on(s.write_atomic(&p, &mut SliceSource::new(b"inline"))).unwrap();
            }
            fill(&mut s);
            assert_eq!(free(&mut s), 0);

            // littlefs wants to move a directory to other blocks once it has erased it 512 times.
            // It must go on without a free block, so write often enough to get there.
            let dev = s.into_devices().0;
            let erased = dev.erases;
            s = open(dev);
            let n = 12_500u32;
            for i in 1..=n {
                let mut rec = [0xA5; GUARD_MAX];
                rec[..4].copy_from_slice(&i.to_le_bytes());
                let r = block_on(ExtStore::new(&mut s).write_guard(&rec));
                assert_eq!(r, Ok(()), "{files} files, write {i}");
                if i % 97 == 0 || i == n {
                    let got = block_on(ExtStore::new(&mut s).read_guard());
                    assert_eq!(got, GuardRead::Bytes(rec));
                }
            }
            assert_eq!(free(&mut s), 0, "it took no block");
            let dev = s.into_devices().0;
            assert!(dev.erases - erased > 520, "{}", dev.erases - erased);
            s = open(dev);

            block_on(ExtStore::new(&mut s).write_guard(b"old!")).unwrap();
            let (mut olds, mut news) = (0, 0);
            let change = |s: &mut Lfs| {
                let _ = block_on(ExtStore::new(s).write_guard(b"new!"));
            };
            sweep(&s.into_devices().0, change, |s, at| {
                match guard(s) {
                    GuardRead::Bytes(b) if b == *b"old!" => olds += 1,
                    g => {
                        assert_eq!(g, GuardRead::Bytes(*b"new!"), "{files} files, {at}");
                        news += 1;
                    }
                }
                // The volume is still full, and a cut may have left a temporary file.
                assert_eq!(free(s), 0);
                block_on(ExtStore::new(s).write_guard(b"next")).unwrap();
                assert_eq!(guard(s), GuardRead::Bytes(*b"next"), "{at}");
            });
            assert!(olds > 0 && news > 0, "{olds} old, {news} new");
        }
    });
}

#[test]
fn a_group_can_be_deleted_from_a_volume_without_a_free_block() {
    on_big_stack(|| {
        let mut s = open(two_groups());
        fill(&mut s);
        let e = commit(&mut s, b"a", b"b");
        assert_eq!(e, Err(CommitError::Unchanged(StoreError::NoSpace)));
        block_on(ExtStore::new(&mut s).delete_group(G)).unwrap();
        assert_eq!(read(&mut s, 2), Err(StoreError::NotFound));
        assert_eq!(free(&mut s), 3, "two sections and the index");
        check_others(&mut s, "full");
    });
}

#[test]
fn a_cut_in_a_deletion_on_a_full_volume_never_leaves_a_part_that_reads_as_good() {
    on_big_stack(|| {
        let mut s = open(two_groups());
        fill(&mut s);
        let base = s.into_devices().0;
        let (mut whole, mut lost, mut none) = (0, 0, 0);
        let change = |s: &mut Lfs| {
            let _ = block_on(ExtStore::new(s).delete_group(G));
        };
        sweep(&base, change, |s, at| {
            match (read(s, 2), read(s, 11)) {
                (Ok(a), Ok(b)) => {
                    assert_eq!((a, b), (vec![1; 3000], vec![2; 300]), "{at}");
                    whole += 1;
                }
                (Err(StoreError::Corrupt), Err(StoreError::Corrupt)) => {
                    assert_eq!(commit(s, b"a", b"b"), Err(CommitError::IndexLost), "{at}");
                    lost += 1;
                }
                got => {
                    let gone = (Err(StoreError::NotFound), Err(StoreError::NotFound));
                    assert_eq!(got, gone, "{at}");
                    none += 1;
                }
            }
            check_others(s, at);
            assert_eq!(guard(s), GuardRead::Bytes(*b"abcd"), "{at}");
            block_on(ExtStore::new(s).delete_group(G)).unwrap();
            assert_eq!(read(s, 2), Err(StoreError::NotFound), "{at}");
            assert!(!names(s).iter().any(|n| n.contains("01")), "{at}");
            assert_eq!(free(s), 3, "{at}: two sections and the index");
        });
        assert!(
            whole > 0 && lost > 0 && none > 0,
            "{whole} whole, {lost} lost, {none} none"
        );
    });
}

#[test]
fn a_full_store_still_leaves_room_for_the_owner() {
    on_big_stack(a_full_store_still_leaves_room_for_the_owner_body);
}

fn a_full_store_still_leaves_room_for_the_owner_body() {
    let mut s = open(Dev::new());
    let mut refused = false;
    for id in 0..16 {
        let dirty = [Section {
            id,
            data: &[id; 8192],
        }];
        match block_on(ExtStore::new(&mut s).commit(G, &dirty)) {
            Ok(()) => assert!(!refused && free(&mut s) >= RESERVE_BLOCKS),
            Err(e) => {
                assert_eq!(e, CommitError::Unchanged(StoreError::NoSpace));
                refused = true;
            }
        }
    }
    assert!(refused);
    let r = block_on(ExtStore::new(&mut s).write_file("f", b"x"));
    assert_eq!(r, Err(StoreError::NoSpace), "plain files stop earlier");
    // The owner's save: a first one, and a second next to it.
    for fill in [1u8, 2] {
        let data = [fill; 3000];
        block_on(s.write_atomic("/repeater/prefs.json", &mut SliceSource::new(&data))).unwrap();
    }
    assert_eq!(read(&mut s, 0).unwrap(), [0; 8192]);
}

#[test]
fn plain_files_do_not_block_commits() {
    on_big_stack(|| {
        let mut s = open(Dev::new());
        let three = [0, 1, 2].map(|id| Section {
            id,
            data: &[7; 4000],
        });
        block_on(ExtStore::new(&mut s).commit(G, &three)).unwrap();
        let mut n = 0;
        while block_on(ExtStore::new(&mut s).write_file(&format!("f{n}"), &[1; 4000])).is_ok() {
            assert!(free(&mut s) >= FILE_RESERVE_BLOCKS);
            n += 1;
        }
        assert!(n > 0);
        for _ in 0..20 {
            block_on(ExtStore::new(&mut s).commit(G, &three)).unwrap();
            assert!(free(&mut s) >= RESERVE_BLOCKS);
        }
    });
}

#[test]
fn the_file_reserve_is_just_enough_for_the_first_commit_of_a_group() {
    on_big_stack(|| {
        let largest = [7; 4088]; // that takes one block
        let three = [0, 1, 2].map(|id| Section { id, data: &largest });
        for (left, fits) in [
            (FILE_RESERVE_BLOCKS, true),
            (FILE_RESERVE_BLOCKS - 1, false),
        ] {
            let mut s = open(Dev::new());
            let mut n = 0;
            while free(&mut s) > left {
                let p = format!("/owner{n}");
                block_on(s.write_atomic(&p, &mut SliceSource::new(&[1; 3000]))).unwrap();
                n += 1;
            }
            assert_eq!(free(&mut s), left);
            let r = block_on(ExtStore::new(&mut s).commit(G, &three));
            if fits {
                assert_eq!(r, Ok(()));
                assert!(free(&mut s) >= RESERVE_BLOCKS);
            } else {
                assert_eq!(r, Err(CommitError::Unchanged(StoreError::NoSpace)));
            }
        }
        // Plain files alone never take that room.
        let mut s = open(Dev::new());
        let mut n = 0;
        while block_on(ExtStore::new(&mut s).write_file(&format!("f{n}"), &largest)).is_ok() {
            n += 1;
        }
        assert!(n > 0);
        block_on(ExtStore::new(&mut s).commit(G, &three)).unwrap();
    });
}

/// `space` says what the next commit may take: that much fits, and not one block more. The numbers for
/// the nRF54L15 are in `docs/extensions.md`.
#[test]
fn space_tells_how_much_a_commit_may_take() {
    on_big_stack(|| {
        let store = |s: &mut Lfs, id, blocks: usize, more: usize| {
            let data = &vec![id; blocks * 4088 + more];
            block_on(ExtStore::new(s).commit(G, &[Section { id, data }]))
        };
        let mut s = open(Dev::new());
        block_on(ExtStore::new(&mut s).write_guard(b"abcd")).unwrap();
        let sp = block_on(ExtStore::new(&mut s).space()).unwrap().unwrap();
        assert_eq!((sp.total, sp.block_size), (23, 4096));
        assert_eq!((sp.free, sp.reserve), (free(&mut s), RESERVE_BLOCKS));
        let room = sp.for_sections();
        assert_eq!(room, sp.free - 8);
        assert_eq!(sp.blocks_for(room as usize * 4088), room);
        assert_eq!(
            store(&mut s, 0, room as usize, 1),
            Err(CommitError::Unchanged(StoreError::NoSpace))
        );
        store(&mut s, 0, room as usize, 0).unwrap();

        // The owner's files take most of the volume: 9 free blocks are the least for a first commit.
        for (left, fits) in [(9, true), (8, false)] {
            let mut s = open(Dev::new());
            block_on(ExtStore::new(&mut s).write_guard(b"abcd")).unwrap();
            let mut i = 0;
            while free(&mut s) > left {
                let mut src = SliceSource::new(&[1; 3000]);
                block_on(s.write_atomic(&format!("/o{i}"), &mut src)).unwrap();
                i += 1;
            }
            assert_eq!(free(&mut s), left);
            let sp = block_on(ExtStore::new(&mut s).space()).unwrap().unwrap();
            assert_eq!(sp.for_sections(), u32::from(fits));
            assert_eq!(store(&mut s, 0, 0, 100).is_ok(), fits, "{left} free");
        }
    });
}

/// An extension counts what its next commit needs and has a file leave that much. On a volume with
/// just enough room the file is written and the commit fits; with one block less it is refused.
#[test]
fn a_file_that_keeps_room_for_a_commit_leaves_it() {
    on_big_stack(|| {
        const SECTIONS: u32 = 2;
        const KEEP: u32 = SECTIONS + 4;
        let write =
            |s: &mut Lfs| block_on(ExtStore::new(s).write_file_keeping("f", &[3; 4088], KEEP));
        // One block for the file, two that a write may take for the directory.
        let least = RESERVE_BLOCKS + KEEP + 3;
        for (left, fits) in [(least, true), (least - 1, false)] {
            let mut s = open(Dev::new());
            let mut i = 0;
            while free(&mut s) > left {
                let mut src = SliceSource::new(&[1; 3000]);
                block_on(s.write_atomic(&format!("/o{i}"), &mut src)).unwrap();
                i += 1;
            }
            assert_eq!(free(&mut s), left);
            if !fits {
                assert_eq!(write(&mut s), Err(StoreError::NoSpace));
                assert_eq!(free(&mut s), left);
                continue;
            }
            write(&mut s).unwrap();
            let sp = block_on(ExtStore::new(&mut s).space()).unwrap().unwrap();
            assert!(sp.free >= RESERVE_BLOCKS + KEEP);
            assert!(sp.for_sections() >= SECTIONS);
            let data = &[4; SECTIONS as usize * 4088];
            block_on(ExtStore::new(&mut s).commit(G, &[Section { id: 0, data }])).unwrap();
            assert!(free(&mut s) >= RESERVE_BLOCKS);
        }
    });
}

#[test]
fn a_cut_in_a_file_write_leaves_the_old_or_the_new_file() {
    on_big_stack(|| {
        let (old, new) = ([5u8; 500], [9u8; 5000]);
        let base = two_groups(); // with `old` in the file `keep`
        let (mut before, mut after) = (0, 0);
        let change = |s: &mut Lfs| {
            let _ = block_on(ExtStore::new(s).write_file_keeping("keep", &new, 0));
        };
        sweep(&base, change, |s, at| {
            let mut buf = [0; 5001];
            let n = block_on(ExtStore::new(s).read_file("keep", 0, &mut buf)).unwrap();
            if buf[..n] == old {
                before += 1;
            } else {
                assert!(buf[..n] == new, "{at}: a mix, {n} bytes");
                after += 1;
            }
            assert_eq!(read(s, 2).unwrap(), [1; 3000], "{at}");
            // The next write works, and nothing else has changed.
            block_on(ExtStore::new(s).write_file_keeping("keep", &old, 0)).unwrap();
            check_others(s, at);
        });
        assert!(before > 0 && after > 0, "{before} old, {after} new");
    });
}

#[test]
fn a_degraded_volume_reads_as_unreadable_and_refuses_every_change() {
    on_big_stack(|| {
        let mut junk = Dev::new();
        junk.as_mut_slice()[5000] = 0x42;
        let mut sim = open(two_groups());
        block_on(sim.write_atomic("/SIM_ONLY", &mut SliceSource::new(b""))).unwrap();
        for (dev, unmountable) in [(junk, true), (sim.into_devices().0, false)] {
            let image = dev.clone();
            let mut s = open(dev);
            assert_eq!(s.unmountable(), unmountable);
            assert!(s.discards_writes());
            assert_eq!(guard(&mut s), GuardRead::Unreadable);
            assert_eq!(read(&mut s, 0), Err(StoreError::Io));
            let e = commit(&mut s, b"a", b"b");
            assert_eq!(e, Err(CommitError::Unchanged(StoreError::Io)));
            let mut st = ExtStore::new(&mut s);
            block_on(async {
                assert_eq!(st.write_guard(b"abcd").await, Err(StoreError::Io));
                assert_eq!(st.delete_guard().await, Err(StoreError::Io));
                assert_eq!(st.delete_group(G).await, Err(StoreError::Io));
                assert_eq!(st.clean_up().await, Err(StoreError::Io));
                assert_eq!(st.remove_files(|_| false).await, Err(StoreError::Io));
                assert_eq!(st.remove_file("keep").await, Err(StoreError::Io));
            });
            let listed = block_on(s.list_files("/x", &mut |_| ()));
            assert_eq!(listed, Err(StoreError::Io));
            assert!(s.into_devices().0 == image, "nothing was written");
        }
    });
}

#[test]
fn listing_skips_directories_and_a_missing_one_is_empty() {
    on_big_stack(|| {
        let mut s = open(Dev::new());
        assert_eq!(names(&mut s), [""; 0]);
        for p in ["/x/b", "/x/a.tmp", "/x/sub/c", "/xy"] {
            block_on(s.write_atomic(p, &mut SliceSource::new(b"1"))).unwrap();
        }
        assert_eq!(names(&mut s), ["a.tmp", "b"]);
        // A role holds a reference to its store: that must reach the same methods.
        fn count(mut s: impl Storage) -> (usize, bool) {
            let mut n = 0;
            block_on(s.list_files("/x", &mut |_| n += 1)).unwrap();
            (n, s.discards_writes())
        }
        assert_eq!(count(&mut s), (2, false));
    });
}
