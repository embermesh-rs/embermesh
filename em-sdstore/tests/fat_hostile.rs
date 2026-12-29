//! Crafted cards: a hostile FAT ends in an error, never a panic or an endless loop (in the
//! store's own FAT code and in the vendored embedded-sdmmc), and the deletion of other
//! identities' folders copes with any 8.3 name.

mod common;

use std::ops::ControlFlow;

use common::*;
use em_sdstore::{FixedTime, OpenError, RoomSearch, SdError, SnapKind};
use embedded_sdmmc::{Mode, VolumeIdx, VolumeManager};

/// A card with this node's folder and a few records.
fn store_card() -> Card {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..4).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    card
}

/// Mounts `img` with the vendored embedded-sdmmc alone (without the store's own geometry
/// checks) and lists the root and `EMBER`; returns the first error.
fn mount_and_walk(img: Image) -> Result<(), String> {
    let vm: VolumeManager<Card, FixedTime, 4, 4, 1> = VolumeManager::new(Card::new(img), FixedTime);
    let vol = vm
        .open_raw_volume(VolumeIdx(0))
        .map_err(|e| format!("{e:?}"))?;
    let root = vm.open_root_dir(vol).map_err(|e| format!("{e:?}"))?;
    vm.iterate_dir(root, |_| ControlFlow::Continue(()))
        .map_err(|e| format!("{e:?}"))?;
    let ember = vm.open_dir(root, "EMBER").map_err(|e| format!("{e:?}"))?;
    vm.iterate_dir(ember, |_| ControlFlow::Continue(()))
        .map_err(|e| format!("{e:?}"))?;
    Ok(())
}

#[test]
fn root_cluster_outside_the_volume_is_refused() {
    let mut img = store_card().image();
    patch(&mut img, PART_START, 44, &0x4000_0000u32.to_le_bytes());
    assert_eq!(
        open(&Card::new(img.clone()), 1, 2, false, 0, 16).err(),
        Some(OpenError::NotFat)
    );
    let e = mount_and_walk(img).unwrap_err();
    assert!(e.contains("FormatError"), "{e}");
}

#[test]
fn a_boot_sector_without_fsinfo_mounts() {
    // FSInfo sector field 0xFFFF: "no FSInfo". Both the vendored crate and the store accept it.
    let mut img = store_card().image();
    patch(&mut img, PART_START, 48, &0xFFFFu16.to_le_bytes());
    mount_and_walk(img.clone()).unwrap();
    let card = Card::new(img);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    s.append(&(4..6).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
}

#[test]
fn blocks_per_cluster_zero_and_a_volume_past_the_card_are_refused() {
    let base = store_card().image();
    let mut img = base.clone();
    patch(&mut img, PART_START, 13, &[0]);
    assert_eq!(
        open(&Card::new(img.clone()), 1, 2, false, 0, 16).err(),
        Some(OpenError::NotFat)
    );
    assert!(mount_and_walk(img).is_err());

    // The boot sector claims more blocks than the card has.
    let mut img = base;
    let total = le32(&img.get(PART_START), 32);
    patch(&mut img, PART_START, 32, &(total + 4096).to_le_bytes());
    assert_eq!(
        open(&Card::new(img), 1, 2, false, 0, 16).err(),
        Some(OpenError::NotFat)
    );
}

#[test]
fn a_partition_that_starts_past_the_card_is_no_fat_and_no_card_error() {
    let base = store_card().image();
    for start in [base.num_blocks, base.num_blocks + 1, u32::MAX] {
        let mut img = base.clone();
        patch(&mut img, 0, 446 + 8, &start.to_le_bytes());
        let card = Card::new(img);
        assert_eq!(
            open(&card, 1, 2, false, 0, 16).err(),
            Some(OpenError::NotFat),
            "{start}"
        );
        assert_eq!(card.faults.reads.get(), 1, "only the partition table");
        assert_eq!(card.faults.writes.get(), 0);
    }
}

#[test]
fn more_clusters_than_fat32_can_number_are_refused() {
    // A sparse "card" of almost 2 TB with a boot sector for 297 M one-block clusters.
    let mut img = fat32_image(40);
    img.num_blocks = 0xFFFF_FFF0;
    let total: u32 = 0x1200_0000;
    patch(&mut img, PART_START, 13, &[1]);
    patch(&mut img, PART_START, 32, &total.to_le_bytes());
    patch(&mut img, PART_START, 36, &0x0025_0000u32.to_le_bytes());
    patch(&mut img, 0, 446 + 12, &total.to_le_bytes());
    assert_eq!(
        open(&Card::new(img.clone()), 1, 2, false, 0, 16).err(),
        Some(OpenError::NotFat)
    );
    let e = mount_and_walk(img).unwrap_err();
    assert!(e.contains("Too many clusters"), "{e}");
}

#[test]
fn fat32_layouts_that_the_library_reads_in_another_way_are_refused() {
    let base = store_card().image();
    let opened = |at: usize, v: u16| {
        let mut img = base.clone();
        patch(&mut img, PART_START, at, &v.to_le_bytes());
        let card = Card::new(img);
        let r = open(&card, 1, 2, false, 0, 16).map(drop);
        (r.err(), card.faults.writes.get())
    };
    // Entries for a fixed root directory.
    for n in [1, 16, 512, 0xFFFF] {
        assert_eq!(opened(17, n), (Some(OpenError::NotFat), 0), "{n}");
    }
    // One FAT in use, and not the first one.
    for flags in [0x81, 0x82, 0x8F, 0xFF81] {
        assert_eq!(
            opened(40, flags),
            (Some(OpenError::NotFat), 0),
            "{flags:#x}"
        );
    }
    // The first one, or all of them: the number says nothing then.
    for flags in [0, 0x80, 0x01] {
        assert_eq!(opened(40, flags).0, None, "{flags:#x}");
    }
}

#[test]
fn deleting_a_file_stops_at_a_bad_cluster_mark() {
    const BAD: u32 = 0x0FFF_FFF7;
    let card = Card::new(fat32_image(40));
    {
        let (mut o, _) = open(&card, 2, 2, true, 0, 16).unwrap();
        o.append(&(0..4).map(rec).collect::<Vec<_>>()).unwrap();
        o.checkpoint().unwrap();
    }
    let good = card.image();
    let mut raw = [b' '; 11];
    raw[..8].copy_from_slice(&emb_files(&good)[0].path.as_bytes()[15..23]);
    raw[8..].copy_from_slice(b"EMB");
    let chain = chain_of(&good, entry_cluster(&good, entries(&good, &raw)[0]));
    assert!(chain.len() > 4);
    for i in [0, 1, 4] {
        let mut img = good.clone();
        set_fat(&mut img, chain[i], BAD);
        let card = Card::new(img);
        let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
        s.usage().unwrap();
        while s.delete_other_step().unwrap() > 0 {}
        let img = card.image();
        for (k, &c) in chain.iter().enumerate() {
            match k.cmp(&i) {
                std::cmp::Ordering::Less => assert_eq!(get_fat(&img, c), 0),
                std::cmp::Ordering::Equal => assert_eq!(get_fat(&img, c), BAD),
                std::cmp::Ordering::Greater => assert_ne!(get_fat(&img, c), 0),
            }
        }
        let free = u64::from(Pc::mount(&img).free_clusters()) * 512;
        assert_eq!(s.usage().unwrap().free_bytes, free);
    }
}

#[test]
fn a_full_volume_gives_its_last_cluster_and_none_past_the_end() {
    for (kind, cluster, mib) in [
        (fatfs::FatType::Fat32, 512, 40),
        (fatfs::FatType::Fat16, 1024, 10),
    ] {
        let mut img = fat_image(mib, kind, cluster);
        // The very last cluster of the volume and two before it.
        let left = leave_free(&mut img, 3);
        assert_eq!(left[2], layout(&img).clusters + 1);
        let tail = fat_tail(&img);
        assert!(!tail[0].is_empty(), "the last FAT block goes on");
        assert!(tail[0].iter().all(|&b| b == 0), "and looks free");
        let card = Card::new(img);
        let vm: VolumeManager<Card, FixedTime, 4, 4, 1> =
            VolumeManager::new(card.clone(), FixedTime);
        let vol = vm.open_raw_volume(VolumeIdx(0)).unwrap();
        let root = vm.open_root_dir(vol).unwrap();
        let f = vm
            .open_file_in_dir(root, "LAST.TXT", Mode::ReadWriteCreate)
            .unwrap();
        for i in 0..3u8 {
            vm.write(f, &vec![i + 1; cluster as usize]).unwrap();
        }
        // Twice: with and without a hint where to look.
        for _ in 0..2 {
            assert!(vm.write(f, &[9]).is_err(), "no cluster is left");
        }
        vm.close_file(f).unwrap();
        let img = card.image();
        assert_eq!(fat_tail(&img), tail, "{kind:?}");
        assert_eq!(Pc::mount(&img).free_clusters(), 0);
        let want: Vec<u8> = (1..=3u8).flat_map(|i| vec![i; cluster as usize]).collect();
        assert!(read_path(&img, "LAST.TXT") == want);
    }
}

#[test]
fn entries_with_cluster_hi_ffff_are_errors() {
    let card = store_card();
    let mut img = card.image();
    // The EMBER folder and a manifest point far outside the volume.
    let ember = entries(&img, b"EMBER      ")[0];
    patch(&mut img, ember.0, ember.1 + 20, &[0xFF, 0xFF]);
    assert_eq!(
        open(&Card::new(img.clone()), 1, 2, false, 0, 16).err(),
        Some(OpenError::Fs)
    );
    assert!(mount_and_walk(img).unwrap_err().contains("BadCluster"));

    let mut img = card.image();
    for e in entries(&img, b"MANIFA  BIN") {
        patch(&mut img, e.0, e.1 + 20, &[0xFF, 0xFF]);
    }
    for e in entries(&img, b"MANIFB  BIN") {
        patch(&mut img, e.0, e.1 + 20, &[0xFF, 0xFF]);
    }
    // Reading a manifest fails: an error, no panic.
    assert!(open(&Card::new(img), 1, 2, false, 0, 16).is_err());
}

/// Makes the directory starting at `first` walk on past its first cluster: its free entries are
/// marked deleted (no end mark), and the FAT links the cluster to `link`.
fn unterminated_dir(img: &mut Image, first: u32, link: u32) {
    let l = layout(img);
    let blk0 = l.data_start + (first - 2) * l.spc;
    for blk in blk0..blk0 + l.spc {
        let mut b = img.get(blk);
        for at in (0..512).step_by(32) {
            if b[at] == 0 {
                b[at] = 0xE5;
                b[at + 11] = 0;
            }
        }
        img.put(blk, &b);
    }
    set_fat(img, first, link);
}

#[test]
fn a_looped_directory_chain_ends_in_an_error() {
    let mut img = store_card().image();
    let ember = entry_cluster(&img, entries(&img, b"EMBER      ")[0]);
    unterminated_dir(&mut img, ember, ember);
    assert_eq!(
        open(&Card::new(img.clone()), 1, 2, false, 0, 16).err(),
        Some(OpenError::Fs)
    );
    assert!(mount_and_walk(img).unwrap_err().contains("BadCluster"));
}

#[test]
fn a_fat_link_outside_the_volume_ends_in_an_error() {
    let mut img = store_card().image();
    let ember = entry_cluster(&img, entries(&img, b"EMBER      ")[0]);
    unterminated_dir(&mut img, ember, 0x0FFF_FFF0);
    assert!(open(&Card::new(img.clone()), 1, 2, false, 0, 16).is_err());
    assert!(mount_and_walk(img).unwrap_err().contains("BadCluster"));
}

#[test]
fn a_segment_chain_shorter_than_its_size_keeps_the_free_count_right() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..4).map(rec).collect::<Vec<_>>()).unwrap();
    drain(&mut s);
    let c = s.checkpoint().unwrap();
    drop(s);
    let good = card.image();
    let path = emb_files(&good)[0].path.clone();
    let name = &path[path.len() - 12..];
    // The chain (one block a cluster) is cut after `keep` clusters; the size stays.
    for keep in 5..=17u32 {
        let mut img = good.clone();
        let mut raw = [b' '; 11];
        raw[..8].copy_from_slice(&name.as_bytes()[..8]);
        raw[8..].copy_from_slice(b"EMB");
        let mut last = entry_cluster(&img, entries(&img, &raw)[0]);
        for _ in 1..keep {
            last = get_fat(&img, last);
        }
        set_fat(&mut img, last, 0x0FFF_FFFF);
        let card = Card::new(img);
        let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
        assert!(!rep.corrupt, "{keep}: every record is still there");
        let mut next = 4;
        // Before the first step, and one more in the middle of the count.
        for _ in 0..2 {
            for _ in 0..3 {
                assert_eq!(
                    s.append_in_place(),
                    next + 2 <= u64::from(keep),
                    "{keep} {next}"
                );
                s.append(&[rec(next)]).unwrap();
                next += 1;
                assert!(!s.usage_step(1).unwrap());
            }
            assert!(!s.usage_step(50).unwrap());
        }
        while !s.usage_step(50).unwrap() {}
        let free = |c: &Card| u64::from(Pc::mount(&c.image()).free_clusters()) * 512;
        assert_eq!(s.usage().unwrap().free_bytes, free(&card), "{keep}");
        // And once the count is known.
        s.append(&[rec(next), rec(next + 1)]).unwrap();
        drain(&mut s);
        assert_eq!(s.usage().unwrap().free_bytes, free(&card), "{keep}");
        assert_eq!(all(&mut s).unwrap(), (0..next + 2).collect::<Vec<_>>());
    }
}

#[test]
fn other_folders_with_odd_short_names_are_deleted() {
    let card = Card::new(fat32_image(40));
    {
        let (mut o, _) = open(&card, 2, 2, true, 0, 16).unwrap();
        o.append(&(0..20).map(rec).collect::<Vec<_>>()).unwrap();
        o.checkpoint().unwrap();
        drain(&mut o);
    }
    // Names a PC tool could leave: lowercase, a space, bytes from 0x80 on.
    let mut img = card.image();
    for (from, to) in [
        (b"HEADER     ", b"header  bak"),
        (b"HEADER  BAK", b"HE DER\x80\xE9 \xFFX"),
        (b"MANIFA  BIN", b"m\xC4nifa  b n"),
    ] {
        let e = entries(&img, from);
        assert_eq!(e.len(), 1, "{from:?}");
        patch(&mut img, e[0].0, e[0].1, to);
    }
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert_eq!(rep.other_ids, 1);
    let mut steps = 0;
    while s.delete_other_step().unwrap() > 0 {
        steps += 1;
        assert!(steps < 100, "every step deletes an entry");
    }
    drop(s);
    let img = card.image();
    let pc = Pc::mount(&img);
    assert_eq!(pc.list("EMBER").into_iter().filter(|e| e.2).count(), 1);
    assert_eq!(fat_check(&img), FatCheck::default());
}

/// 6000 free clusters of an image (40 MiB, one block each), no two that follow each other in one
/// block of the FAT.
fn scattered() -> Vec<u32> {
    (0..6000)
        .map(|i| 10_000 + (i % 300) * 128 + i / 300)
        .collect()
}

/// The chain of the first journal segment of an image.
fn segment_chain(img: &Image) -> Vec<u32> {
    let path = emb_files(img)[0].path.clone();
    let mut raw = [b' '; 11];
    raw[..8].copy_from_slice(&path.as_bytes()[path.len() - 12..path.len() - 4]);
    raw[8..].copy_from_slice(b"EMB");
    chain_of(img, entry_cluster(img, entries(img, &raw)[0]))
}

/// The first cluster of the identity folder.
fn identity_folder(img: &Image) -> u32 {
    let mut raw = [b' '; 11];
    raw[..8].copy_from_slice(folder_name(img).as_bytes());
    entry_cluster(img, entries(img, &raw)[0])
}

fn free_on(card: &Card) -> u64 {
    u64::from(Pc::mount(&card.image()).free_clusters()) * 512
}

#[test]
fn a_segment_whose_chain_does_not_end_is_read_but_not_written() {
    let (good, c) = {
        let card = Card::new(fat32_image(40));
        let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
        s.append(&(0..4).map(rec).collect::<Vec<_>>()).unwrap();
        drain(&mut s);
        let c = s.checkpoint().unwrap();
        // Two more after the last commit.
        s.append(&[rec(4), rec(5)]).unwrap();
        (card.image(), c)
    };
    let usual = {
        let card = Card::new(good.clone());
        let (_, rep) = open(&card, 1, 2, false, c, 16).unwrap();
        assert!(!rep.corrupt);
        card.faults.reads.get()
    };
    let chain = segment_chain(&good);
    assert_eq!(chain.len(), 17);
    // A loop at the end of the file and one right behind the last record, and a chain that goes on
    // for longer than the largest segment (2048 blocks).
    for (at, long) in [(16, false), (7, false), (16, true)] {
        let mut img = good.clone();
        if long {
            let more = scattered();
            put_chain(&mut img, &more, &[]);
            set_fat(&mut img, chain[at], more[0]);
        } else {
            set_fat(&mut img, chain[at], chain[2]);
        }
        let card = Card::new(img);
        let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
        let reads = card.faults.reads.get();
        assert!(
            reads <= usual + 2048,
            "{reads} reads, {usual} without damage"
        );
        assert!(rep.corrupt, "the user is told");
        assert_eq!(all(&mut s).unwrap(), (0..6).collect::<Vec<_>>());
        s.usage().unwrap();
        // New records go elsewhere, and none of the old ones is lost.
        assert!(!s.append_in_place());
        s.append(&(6..30).map(rec).collect::<Vec<_>>()).unwrap();
        drain(&mut s);
        assert_eq!(all(&mut s).unwrap(), (0..30).collect::<Vec<_>>());
        assert_eq!(s.message_count(), Some(30));
        assert_eq!(s.usage().unwrap().free_bytes, free_on(&card));
        let c = s.checkpoint().unwrap();
        drop(s);
        let (mut s, rep) = open(&Card::new(card.image()), 1, 3, false, c, 16).unwrap();
        assert!(!rep.corrupt, "the damaged segment is not the last one now");
        assert_eq!(all(&mut s).unwrap(), (0..30).collect::<Vec<_>>());
    }
}

#[test]
fn an_identity_folder_that_does_not_end_is_refused_soon_and_left_alone() {
    // The FSInfo hint is settled by an open.
    let card = store_card();
    drop(open(&card, 1, 2, false, 0, 16).unwrap());
    let good = card.image();
    let first = identity_folder(&good);
    for full in [false, true] {
        for long in [false, true] {
            let mut img = good.clone();
            if full {
                // No end mark, so that a search goes on behind the first cluster.
                unterminated_dir(&mut img, first, 0x0FFF_FFFF);
            }
            if long {
                let more = scattered();
                let entry = raw_entry(b"\xE5          ", 0x20, 0, 0);
                put_chain(&mut img, &more[..600], &entry.repeat(16 * 600));
                set_fat(&mut img, first, more[0]);
            } else {
                set_fat(&mut img, first, first);
            }
            let card = Card::new(img.clone());
            for create in [false, true] {
                let start = card.faults.reads.get();
                let r = open(&card, 1, 2, create, 0, 16).map(drop);
                assert_eq!(r, Err(OpenError::Fs), "{full} {long}");
                let reads = card.faults.reads.get() - start;
                assert!(reads < 560, "{reads} reads");
            }
            assert_eq!(card.image(), img, "nothing is written");
            // Repaired on a PC, everything is there.
            set_fat(&mut img, first, 0x0FFF_FFFF);
            let (mut s, _) = open(&Card::new(img), 1, 2, false, 0, 16).unwrap();
            assert_eq!(all(&mut s).unwrap(), (0..4).collect::<Vec<_>>());
        }
    }
}

#[test]
fn an_identity_folder_of_the_largest_size_works() {
    // 511 blocks, so that one is left to grow by; every entry in them is taken but the last few.
    let card = store_card();
    let mut img = card.image();
    let first = identity_folder(&img);
    unterminated_dir(&mut img, first, 0x0FFF_FFFF);
    let mut rest = raw_entry(b"FILLER  TXT", 0x20, 0, 0).repeat(510 * 16);
    let end = rest.len();
    rest[end - 64..].fill(0);
    let more = &scattered()[..510];
    put_chain(&mut img, more, &rest);
    set_fat(&mut img, first, more[0]);
    // The entries at the front are taken too.
    let blk = block_of(&img, first);
    let mut b = img.get(blk);
    for e in b.as_chunks_mut::<32>().0 {
        if e[0] == 0xE5 {
            *e = raw_entry(b"FILLER  TXT", 0x20, 0, 0);
        }
    }
    img.put(blk, &b);
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert!(!rep.corrupt);
    s.usage().unwrap();
    s.append(&(4..70).map(rec).collect::<Vec<_>>()).unwrap();
    assert_eq!(chain_of(&card.image(), first).len(), 512, "it has grown");
    assert_eq!(all(&mut s).unwrap(), (0..70).collect::<Vec<_>>());
    assert_eq!(s.usage().unwrap().free_bytes, free_on(&card));
    drop(s);
    let (mut s, _) = open(&Card::new(card.image()), 1, 3, false, 0, 16).unwrap();
    assert_eq!(all(&mut s).unwrap(), (0..70).collect::<Vec<_>>());
}

#[test]
fn a_folder_that_loses_its_end_while_the_store_is_open_stops_new_files_soon() {
    for long in [false, true] {
        let card = store_card();
        let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
        s.usage().unwrap();
        drain(&mut s);
        let first = identity_folder(&card.image());
        let more = scattered();
        {
            let mut img = card.img.borrow_mut();
            put_chain(&mut img, &more[..600], &[]);
            let to = if long { more[0] } else { first };
            set_fat(&mut img, first, to);
        }
        let start = card.faults.reads.get();
        // Up to the end of the segment, whose successor needs a new file.
        let mut n = 4;
        let e = loop {
            match s.append(&[rec(n)]) {
                Ok(()) => n += 1,
                Err(e) => break e,
            }
        };
        assert_eq!((e, n), (SdError::Fs, 16));
        let reads = card.faults.reads.get() - start;
        assert!(reads < 600, "{reads} reads");
        assert_eq!(all(&mut s).unwrap(), (0..16).collect::<Vec<_>>());
        drop(s);
        set_fat(&mut card.img.borrow_mut(), first, 0x0FFF_FFFF);
        let (mut s, _) = open(&card, 1, 3, false, 0, 16).unwrap();
        assert_eq!(all(&mut s).unwrap(), (0..16).collect::<Vec<_>>());
    }
}

#[test]
fn a_backup_folder_that_does_not_end_only_stops_backups() {
    let good = {
        let card = store_card();
        let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
        let mut f = s.backup_create().unwrap();
        s.backup_write(&mut f, b"age").unwrap();
        s.backup_close(f).unwrap();
        s.close().1.unwrap();
        card.image()
    };
    let first = entry_cluster(&good, entries(&good, b"BACKUPS    ")[0]);
    for full in [false, true] {
        for long in [false, true] {
            let mut img = good.clone();
            if full {
                unterminated_dir(&mut img, first, 0x0FFF_FFFF);
            }
            let more = scattered();
            put_chain(&mut img, &more[..600], &[]);
            set_fat(&mut img, first, if long { more[0] } else { first });
            let card = Card::new(img);
            let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
            for count in [false, true] {
                if count {
                    s.usage().unwrap();
                }
                let (reads, writes) = (card.faults.reads.get(), card.faults.writes.get());
                assert_eq!(s.backup_create().err(), Some(SdError::Fs));
                let reads = card.faults.reads.get() - reads;
                assert!(reads < 560, "{reads} reads");
                assert_eq!(card.faults.writes.get(), writes);
            }
            s.append(&(4..30).map(rec).collect::<Vec<_>>()).unwrap();
            assert_eq!(all(&mut s).unwrap(), (0..30).collect::<Vec<_>>());
        }
    }
}

/// Gives the identity folder its largest size, and puts `entry` into all of its unused places.
/// Returns how many those are.
fn fill_folder(img: &mut Image, entry: &dyn Fn(u32) -> [u8; 32]) -> u32 {
    let mut n = 0;
    let mut next = || {
        n += 1;
        entry(n)
    };
    let spc = layout(img).spc;
    let mut chain = chain_of(img, identity_folder(img));
    let want = 512 / spc as usize - chain.len();
    let more = &scattered()[..want];
    let last = *chain.last().unwrap();
    put_chain(img, more, &[]);
    set_fat(img, last, more[0]);
    chain.extend(more);
    for c in chain {
        for i in 0..spc {
            let blk = block_of(img, c) + i;
            let mut block = img.get(blk);
            for e in block.as_chunks_mut::<32>().0 {
                if e[0] == 0 || e[0] == 0xE5 {
                    *e = next();
                }
            }
            img.put(blk, &block);
        }
    }
    n
}

/// The entry of an `.EMB` file.
fn emb_entry(id: u32, cluster: u32, size: u32) -> [u8; 32] {
    let name: [u8; 11] = format!("{id:08X}EMB").into_bytes().try_into().unwrap();
    raw_entry(&name, 0x20, cluster, size)
}

/// Opens a card whose identity folder has the largest size, full of `.EMB` files that the store did
/// not make: `clusters` and `size` are those of each. Returns the report, and the blocks read and
/// written.
fn open_among_junk(
    img: &Image,
    junk: &dyn Fn(u32) -> (u32, u32),
    min: u64,
) -> (em_sdstore::OpenReport, u64, u64, Card) {
    let mut img = img.clone();
    fill_folder(&mut img, &|n| {
        let (cluster, size) = junk(n);
        emb_entry(0x4000_0000 + n, cluster, size)
    });
    let card = Card::new(img);
    let r = open(&card, 1, 2, false, min, 16)
        .map(|(_, rep)| rep)
        .unwrap();
    let (reads, writes) = (card.faults.reads.get(), card.faults.writes.get());
    (r, reads, writes, card)
}

/// The same card with two manifests that do not authenticate.
fn without_manifests(img: &Image) -> Image {
    let mut img = img.clone();
    for m in ["MANIFA.BIN", "MANIFB.BIN"] {
        let path = in_folder(&img, m);
        replace_file(&mut img, &path, &[0x5A; 512]);
    }
    img
}

/// What one open may cost at most: `OPEN_BLOCKS` in the store.
const OPEN_BLOCKS: u64 = 40_000;

#[test]
fn entries_with_the_same_name_are_looked_at_once() {
    let card = store_card();
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    s.put_snapshot(SnapKind::Contacts, &vec![7; 152 * 2000])
        .unwrap();
    drain(&mut s);
    s.checkpoint().unwrap();
    drop(s);
    let img = card.image();
    let snap = emb_files(&img).into_iter().find(|f| f.kind == 2).unwrap();
    let name: [u8; 11] = snap.path[snap.path.len() - 12..]
        .replace('.', "")
        .into_bytes()
        .try_into()
        .unwrap();
    let cluster = entry_cluster(&img, entries(&img, &name)[0]);
    for (listed, img) in [(true, img.clone()), (false, without_manifests(&img))] {
        let mut img = img;
        let n = fill_folder(&mut img, &|_| {
            raw_entry(&name, 0x20, cluster, snap.size as u32)
        });
        assert!(n > 8000);
        let card = Card::new(img);
        let (mut s, rep) = open(&card, 1, 3, false, 0, 16).unwrap();
        let reads = card.faults.reads.get();
        assert!(reads < 7_000, "{listed}: {reads}");
        assert_eq!((rep.rebuilt, rep.orphans_removed), (!listed, 0));
        assert_eq!(all(&mut s).unwrap(), (0..4).collect::<Vec<_>>());
        let mut len = 0;
        assert_eq!(
            s.get_snapshot(SnapKind::Contacts, &mut |b| len += b.len()),
            Ok(true)
        );
        assert_eq!(len, 152 * 2000);
    }
}

#[test]
fn files_with_a_valid_header_and_nothing_authentic_are_read_once() {
    // Block 0 is not secret: anyone can write one. Behind it are zeros, or anything.
    for behind in [0u8, 0xA5] {
        for rebuilt in [false, true] {
            let mut img = store_card().image();
            if rebuilt {
                img = without_manifests(&img);
            }
            // One file for each cluster of data, with its own id in the header.
            let clusters: Vec<u32> = scattered().into_iter().skip(520).take(3000).collect();
            let mut data = Vec::new();
            for (i, c) in clusters.as_chunks::<2>().0.iter().enumerate() {
                let mut h = [0u8; 512];
                h[..4].copy_from_slice(b"EMSF");
                h[4] = 1;
                h[5] = 1 + (i % 3) as u8;
                h[6..10].copy_from_slice(&(0x4000_0001 + i as u32).to_le_bytes());
                h[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
                data.clear();
                data.extend_from_slice(&h);
                data.extend_from_slice(&[behind; 512]);
                put_chain(&mut img, c, &data);
            }
            let n = fill_folder(&mut img, &|n| {
                let c = clusters.get(2 * (n as usize - 1)).copied().unwrap_or(0);
                emb_entry(0x4000_0000 + n, c, if c == 0 { 0 } else { 1 << 20 })
            });
            assert!(n > 8000);
            let card = Card::new(img);
            let (mut s, rep) = open(&card, 1, 3, false, 0, 16).unwrap();
            let reads = card.faults.reads.get();
            assert!(reads < OPEN_BLOCKS / 2, "{behind} {rebuilt}: {reads}");
            assert_eq!((rep.rebuilt, rep.orphans_removed), (rebuilt, 8));
            assert_eq!(all(&mut s).unwrap(), (0..4).collect::<Vec<_>>());
        }
    }
}

#[test]
fn a_card_that_takes_no_writes_is_asked_once_to_delete_a_file() {
    let mut img = store_card().image();
    fill_folder(&mut img, &|n| emb_entry(0x4000_0000 + n, 0, 0));
    let card = Card::new(img);
    let cost = |read_only: bool| {
        card.faults.read_only.set(read_only);
        let before = card.faults.reads.get();
        let (mut s, rep) = open(&card, 1, 3, false, 0, 16).unwrap();
        let reads = card.faults.reads.get() - before;
        assert_eq!(rep.orphans_removed, if read_only { 0 } else { 8 });
        assert_eq!(all(&mut s).unwrap(), (0..4).collect::<Vec<_>>());
        reads
    };
    let protected = cost(true);
    let writable = cost(false);
    // Each one costs three searches of the folder of 512 blocks at most.
    assert!(protected < 5_000, "{protected}");
    assert!(writable > protected, "{writable} {protected}");
}

/// `img` with the longest folder, whose last `chains.len()` entries are files that an open deletes
/// (they have no data): each has the clusters of one of the `chains`. The files before them stay.
fn deletable_at_the_end(img: &Image, chains: &[Vec<u32>]) -> Image {
    let n = fill_folder(&mut img.clone(), &|_| [0x41; 32]);
    let mut img = img.clone();
    let first = n - chains.len() as u32;
    // Their ids are the lowest: they are looked at first.
    fill_folder(&mut img, &|i| match i.checked_sub(first + 1) {
        Some(k) => emb_entry(k + 1, chains[k as usize][0], 0),
        None => emb_entry(0x4000_0000 + i, 0, 1 << 20),
    });
    for c in chains {
        put_chain(&mut img, c, &[]);
    }
    img
}

/// `len` chains of `n` free clusters: each cluster of a chain is in another block of the FAT.
fn spread_chains(img: &Image, len: usize, n: usize) -> Vec<Vec<u32>> {
    (0..len as u32)
        .map(|k| {
            let c: Vec<u32> = (0..n as u32).map(|i| 128 * (160 + i) + 64 + k).collect();
            assert!(c.iter().all(|&c| get_fat(img, c) == 0));
            c
        })
        .collect()
}

/// A card of 64 MiB with a few records.
fn store_with_clusters_of(bytes: u32) -> Image {
    let card = Card::new(fat_image(64, fatfs::FatType::Fat32, bytes));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..4).map(rec).collect::<Vec<_>>()).unwrap();
    s.close().1.unwrap();
    card.image()
}

/// What one delete may cost at most, by the count of blocks of the FAT that its clusters lie in: three
/// searches of the folder of 512 blocks, with a block of the FAT for each of its clusters.
fn delete_cost(fat_blocks: u64) -> u64 {
    3 * 1024 + 16 + 3 * fat_blocks
}

#[test]
fn a_delete_costs_no_more_than_is_set_aside_for_it() {
    let base = store_with_clusters_of(512);
    let cost = |n: usize| {
        let card = Card::new(deletable_at_the_end(&base, &spread_chains(&base, 1, n)));
        let (_, rep) = open(&card, 1, 3, false, 0, 16).unwrap();
        let blocks = card.faults.reads.get() + card.faults.writes.get();
        (blocks, rep.orphans_removed)
    };
    // A file in more than 800 blocks of the FAT stays, after 800 of them were read.
    let (blocks, removed) = cost(801);
    assert_eq!(removed, 0);
    let without = blocks - 800;
    for n in [1, 50, 256, 800] {
        let (blocks, removed) = cost(n);
        assert_eq!(removed, 1);
        // The walk that counts the blocks of the FAT comes before the delete.
        let one = blocks - without - n as u64;
        let most = delete_cost(n as u64);
        assert!(one <= most && one + 64 > most, "{n}: {one} of {most}");
    }
}

#[test]
fn an_open_deletes_a_file_whole_or_not_at_all() {
    // Eight of them cost more than an open may, in blocks or in time. Whichever is the last one, no
    // cluster of it is left in use without a file.
    let base = store_with_clusters_of(512);
    let (mut some, mut late) = (0, 0);
    for n in (500..=800).step_by(20) {
        let img = deletable_at_the_end(&base, &spread_chains(&base, 8, n));
        assert_eq!(fat_check(&img).leaked, 0);
        for us in [0, 600, 900, 1_300, 2_000, 4_000, 8_000] {
            let card = Card::new(img.clone());
            card.faults.block_us.set(us);
            let (_, rep) = open(&card, 1, 3, false, 0, 16).unwrap();
            assert_eq!(fat_check(&card.image()).leaked, 0, "{n} blocks, {us} us");
            let part = u32::from((1..8).contains(&rep.orphans_removed));
            *(if us == 0 { &mut some } else { &mut late }) += part;
        }
    }
    assert!(some > 10 && late > 10, "{some} {late}");
}

/// A store of `segs` segments, the last one full but for a few slots and the next one ready, with the
/// snapshots of the most contacts (10,000 on the card alone and the node's 350) and channels. The
/// older segments have one slot: an open does not look at how many they have. With clusters of one
/// block, the FAT is read as often as can be.
fn large_store(segs: u64, last: u64) -> (Card, u64) {
    let card = Card::new(fat32_image(64));
    let (mut s, _) = open(&card, 1, 1, true, 0, 1).unwrap();
    s.append(&(0..segs).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let (mut s, _) = open(&card, 1, 2, false, 0, 2047).unwrap();
    // The one that was open last goes on to its full size.
    s.append(&(segs..segs + last).map(rec).collect::<Vec<_>>())
        .unwrap();
    s.put_snapshot(SnapKind::Contacts, &vec![1; 152 * 10_350])
        .unwrap();
    drain(&mut s);
    s.put_snapshot(SnapKind::Channels, &vec![2; 69 * 40])
        .unwrap();
    drain(&mut s);
    let c = s.checkpoint().unwrap();
    let img = card.image();
    let made = emb_files(&img).iter().filter(|f| f.kind == 1).count() as u64;
    assert_eq!(made, segs + u64::from(last > 1600));
    (card, c)
}

/// The blocks that an open of `img` reads and writes.
fn cost_of_open(img: Image, min: u64, rebuilt: bool) -> u64 {
    let card = Card::new(img);
    let (_, rep) = open(&card, 1, 3, false, min, 2047).unwrap();
    assert_eq!((rep.rebuilt, rep.corrupt), (rebuilt, false));
    card.faults.reads.get() + card.faults.writes.get()
}

/// `(with its manifests, without them)`: the most blocks that an open costs.
fn costs(segs: u64) -> (u64, u64) {
    let (card, c) = large_store(segs, 2045);
    let img = card.image();
    let bare = without_manifests(&img);
    let worst = |img: &Image, rebuilt| {
        let cost = |min| cost_of_open(img.clone(), min, rebuilt);
        cost(0).max(cost(c))
    };
    (worst(&img, false), worst(&bare, true))
}

/// The most segments a manifest lists.
const MAX_SEGMENTS: u64 = 4096;

#[test]
fn the_largest_store_opens_with_a_wide_margin() {
    // To make 4096 segments takes a minute, and each costs the same (the ignored test does it).
    let (small, large) = (costs(256), costs(512));
    let most = |a: u64, b: u64| b + (b - a) * (MAX_SEGMENTS - 512) / 256;
    let (listed, rebuilt) = (most(small.0, large.0), most(small.1, large.1));
    assert!(listed < OPEN_BLOCKS / 8, "{listed}");
    assert!(rebuilt < OPEN_BLOCKS * 6 / 10, "{rebuilt}");
}

#[test]
#[ignore = "takes a minute"]
fn the_largest_store_itself_opens_with_a_wide_margin() {
    let (listed, rebuilt) = costs(MAX_SEGMENTS);
    std::println!("{listed} blocks with its manifests, {rebuilt} without");
    assert!(listed < OPEN_BLOCKS / 8 && rebuilt < OPEN_BLOCKS * 6 / 10);
    // The slowest cards that it opens on in time.
    let img = large_store(MAX_SEGMENTS, 2045).0.image();
    assert_eq!(open_at(&img, 11_000).0, Ok(false));
    assert_eq!(open_at(&without_manifests(&img), 1_000).0, Ok(true));
}

#[test]
fn damaged_last_slots_in_many_segments_cost_nothing_more() {
    let (card, _) = large_store(300, 3);
    let mut img = card.image();
    let good = cost_of_open(without_manifests(&img), 0, true);
    // Each older segment gets a second slot, with something in it that is no record.
    let more = scattered();
    for (f, &c) in emb_files(&img)
        .iter()
        .filter(|f| f.kind == 1)
        .take(299)
        .zip(&more)
    {
        let name: [u8; 11] = f.path[f.path.len() - 12..]
            .replace('.', "")
            .into_bytes()
            .try_into()
            .unwrap();
        let (blk, at) = entries(&img, &name)[0];
        let chain = chain_of(&img, entry_cluster(&img, (blk, at)));
        assert_eq!((chain.len(), get_fat(&img, c)), (2, 0));
        put_chain(&mut img, &[c], &[0x77; 512]);
        set_fat(&mut img, chain[1], c);
        patch(&mut img, blk, at + 28, &(3 * 512u32).to_le_bytes());
    }
    for img in [img.clone(), without_manifests(&img)] {
        let card = Card::new(img);
        let (mut s, rep) = open(&card, 1, 3, false, 0, 2047).unwrap();
        assert!(!rep.corrupt);
        let blocks = card.faults.reads.get() + card.faults.writes.get();
        assert!(blocks < good + 50, "{blocks} {good}");
        // What lacks is reported where it is read, and the newest records are there.
        let mut seen = Vec::new();
        let r = s.read_newest(5, &mut |r| seen.push(r.uid));
        assert_eq!(seen[..3], [302, 301, 300]);
        assert!(!rep.rebuilt || r == Err(SdError::Corrupt), "{r:?}");
    }
}

#[test]
fn an_open_that_costs_too_much_ends_without_a_change() {
    // Many newer snapshots that are not complete, as copies of a file with other names cannot be: each
    // is authentic, and read to where it ends. No manifest says which one counts.
    let card = store_card();
    let mut img = Image::default();
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for round in 0..14u64 {
        let (mut s, _) = open(&card, 1, 100 + round, false, 0, 16).unwrap();
        s.put_snapshot(SnapKind::Contacts, &vec![round as u8; 152 * 10_350])
            .unwrap();
        drain(&mut s);
        s.checkpoint().unwrap();
        drop(s);
        img = card.image();
        let f = emb_files(&img).into_iter().rfind(|f| f.kind == 2).unwrap();
        let mut data = read_path(&img, &f.path);
        let last = data.len() - 512;
        data[last..].fill(0x77);
        files.push((f.path, data));
    }
    // The old ones are back, all of them damaged at the end.
    let (path, data) = files.pop().unwrap();
    replace_file(&mut img, &path, &data);
    put_files(&mut img, &files);
    // One header is damaged too, which an open repairs.
    let bak = in_folder(&img, "HEADER.BAK");
    replace_file(&mut img, &bak, &[1; 96]);
    let card = Card::new(without_manifests(&img));
    let before = card.image();
    for _ in 0..2 {
        card.faults.reads.set(0);
        assert_eq!(
            open(&card, 1, 3, false, 0, 16).map(|_| ()),
            Err(OpenError::Fs),
            "not a card error: that would be tried for ever"
        );
        assert_eq!(card.faults.reads.get(), OPEN_BLOCKS);
        assert!(card.image() == before);
    }
    // With a manifest nobody has to read them.
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 3, false, 0, 16).unwrap();
    assert!(!rep.rebuilt && card.faults.reads.get() < 9_000);
    assert_eq!(all(&mut s).unwrap(), (0..4).collect::<Vec<_>>());
}

#[test]
fn thousands_of_files_in_the_folder_do_not_make_an_open_long() {
    // An open is one call of the storage task, and the watchdog waits 30 s. At 0.4 ms
    // for a block this is 9 s.
    const MOST: u64 = 22_000;
    let base = store_card().image();
    let no_manifests = without_manifests(&base);
    // Clusters with data in them, for all files that have some.
    let used = &scattered()[600..604];
    for (name, img) in [("listed", &base), ("rebuilt", &no_manifests)] {
        for (what, size) in [
            ("empty", 0),
            ("small", 600),
            ("large", 2048),
            ("cut off", 1 << 20),
        ] {
            let mut img = img.clone();
            let used = if size > 2048 { &used[..1] } else { used };
            put_chain(&mut img, used, &vec![0xA5; 512 * used.len()]);
            let cluster = if size > 1024 { used[0] } else { 0 };
            let (rep, reads, writes, card) = open_among_junk(&img, &|_| (cluster, size), 0);
            assert!(
                reads < MOST && writes < 100,
                "{name}, {what}: {reads}, {writes}"
            );
            assert_eq!(rep.rebuilt, name == "rebuilt");
            // The store's own files are all there, whatever is around them.
            let (mut s, _) = open(&card, 1, 3, false, 0, 16).unwrap();
            assert_eq!(all(&mut s).unwrap(), (0..4).collect::<Vec<_>>());
        }
    }
}

/// An open of the largest store that a card can have here, at `us` for a block.
fn open_at(img: &Image, us: u64) -> (Result<bool, OpenError>, u64, Card) {
    let card = Card::new(img.clone());
    card.faults.block_us.set(us);
    let r = open(&card, 1, 3, false, 0, 2047).map(|(_, rep)| rep.rebuilt);
    let took = em_sdstore::Clock::now_us(&card);
    (r, took, card)
}

#[test]
fn an_open_of_a_slow_card_ends_in_time_and_without_a_change() {
    let (card, _) = large_store(300, 2045);
    let mut img = card.image();
    // Something to write: a lost header copy.
    let bak = in_folder(&img, "HEADER.BAK");
    replace_file(&mut img, &bak, &[1; 96]);
    let bare = without_manifests(&img);
    for (img, rebuilt) in [(&img, false), (&bare, true)] {
        let (r, _, card) = open_at(img, 1);
        assert_eq!(r, Ok(rebuilt));
        assert!(card.image() != *img);
        let blocks = card.faults.reads.get() + card.faults.writes.get();
        // Whatever the speed, it ends in time, and all of it is done or nothing.
        let (mut whole, mut ended) = (0, 0);
        for percent in [50, 80, 90, 95, 99, 101, 110, 400, 1000] {
            let us = 20_000_000 * percent / 100 / blocks;
            let (r, took, card) = open_at(img, us);
            assert!(took < 23_000_000 + us, "{percent}: {took}");
            if r == Err(OpenError::Fs) {
                ended += 1;
                assert!(percent >= 99 && card.image() == *img, "{percent}");
            } else {
                whole += 1;
                assert_eq!(r, Ok(rebuilt), "{percent}");
                assert!(percent < 400 && card.image() != *img, "{percent}");
            }
        }
        assert!(whole >= 4 && ended >= 2);
    }
}

#[test]
fn a_slow_card_without_time_to_delete_files_opens() {
    let mut img = store_card().image();
    let n = fill_folder(&mut img, &|n| emb_entry(0x4000_0000 + n, 0, 0));
    let card = Card::new(img.clone());
    let (_, rep) = open(&card, 1, 3, false, 0, 16).unwrap();
    assert_eq!(
        (rep.orphans_removed, u32::from(rep.orphans_kept)),
        (8, n - 8)
    );
    // The slowest card that opens has no time left after the reads, and nothing that must be written.
    let slow = |us| {
        let card = Card::new(img.clone());
        card.faults.block_us.set(us);
        open(&card, 1, 3, false, 0, 16)
            .ok()
            .map(|(s, r)| (s, r, card))
    };
    let (mut s, rep, _) = std::iter::successors(Some(40_000u64), |us| Some(us * 95 / 100))
        .find_map(slow)
        .unwrap();
    assert_eq!((rep.orphans_removed, u32::from(rep.orphans_kept)), (0, n));
    // The limits are over with the open.
    assert_eq!(all(&mut s).unwrap(), (0..4).collect::<Vec<_>>());
    s.append(&[rec(4)]).unwrap();
    s.checkpoint().unwrap();
}

/// An empty card of 200 GB with clusters of 32 KiB, whose FSInfo sector names the first cluster as the
/// next free one. The first `used` blocks of its FAT are full.
fn huge_card(used: u32) -> Image {
    let small = fat32_image(40);
    let (spc, clusters) = (64u32, 6_500_000u32);
    let fat_size = (clusters + 2).div_ceil(128);
    let l = layout(&small);
    let total = l.fat_start - PART_START + 2 * fat_size + clusters * spc;
    let mut img = Image {
        num_blocks: PART_START + total,
        ..Image::default()
    };
    img.put(0, &small.get(0));
    patch(&mut img, 0, 446 + 12, &total.to_le_bytes());
    for blk in PART_START..l.fat_start {
        img.put(blk, &small.get(blk));
    }
    patch(&mut img, PART_START, 13, &[spc as u8]);
    patch(&mut img, PART_START, 19, &[0; 2]);
    patch(&mut img, PART_START, 32, &total.to_le_bytes());
    patch(&mut img, PART_START, 36, &fat_size.to_le_bytes());
    let fsinfo = PART_START + le16(&img.get(PART_START), 48);
    patch(&mut img, fsinfo, 492, &2u32.to_le_bytes());
    let mut full = [0u8; 512];
    for e in full.as_chunks_mut::<4>().0 {
        *e = 0x0FFF_FFFFu32.to_le_bytes();
    }
    for copy in 0..2 {
        for blk in 0..used {
            img.put(l.fat_start + copy * fat_size + blk, &full);
        }
        for c in 0..3 {
            patch(
                &mut img,
                l.fat_start + copy * fat_size,
                c * 4,
                &0x0FFF_FFFFu32.to_le_bytes(),
            );
        }
    }
    img
}

/// Runs the search with `n` FAT blocks a step; returns the steps.
fn find_room(card: &Card, n: u32) -> Result<u32, OpenError> {
    let mut search = RoomSearch::new(card.clone());
    let mut steps = 1;
    loop {
        let before = card.faults.reads.get();
        let done = search.step(n)?;
        // The layout, the FSInfo sector twice, and the blocks of the step.
        assert!(card.faults.reads.get() - before <= 4 + u64::from(n));
        if done {
            return Ok(steps);
        }
        steps += 1;
    }
}

#[test]
fn a_store_is_created_on_a_large_card_that_is_almost_full() {
    let img = huge_card(45_000);
    // One open cannot find the place, and ends in time.
    let card = Card::new(img.clone());
    assert_eq!(
        open(&card, 1, 1, true, 0, 16).map(|_| ()),
        Err(OpenError::Fs)
    );
    assert_eq!(
        card.faults.reads.get() + card.faults.writes.get(),
        OPEN_BLOCKS
    );
    let card = Card::new(img);
    assert_eq!(find_room(&card, 4), Ok(45_001u32.div_ceil(4)));
    assert_eq!(card.faults.writes.get(), 1, "the FSInfo sector only");
    card.faults.reads.set(0);
    let (mut s, rep) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert!(rep.created && card.faults.reads.get() < 200);
    s.append(&[rec(0)]).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert_eq!(all(&mut s).unwrap(), [0]);
    drop(s);
    // The place is right at once the next time.
    assert_eq!(find_room(&card, 4), Ok(1));
}

#[test]
fn the_search_for_room_copes_with_any_card() {
    // Full, with a few clusters far apart, and with one behind the place that FSInfo names.
    let base = fat32_image(40);
    let free = |keep: &[u32]| {
        let mut img = base.clone();
        leave_free(&mut img, 0);
        keep.iter().for_each(|&c| set_fat(&mut img, c, 0));
        img
    };
    let card = Card::new(free(&[]));
    assert_eq!(find_room(&card, 3), Err(OpenError::Full));
    assert_eq!(card.faults.writes.get(), 0);
    let far: Vec<u32> = (1..=20).map(|i| i * 1000).collect();
    for keep in [&far[..], &[50_000]] {
        let card = Card::new(free(keep));
        assert!(find_room(&card, 7).is_ok());
        let r = open(&card, 1, 1, true, 0, 16).map(|_| ());
        let full = keep.len() == 1;
        assert_eq!(r, if full { Err(OpenError::Full) } else { Ok(()) });
        assert_eq!(fat_check(&card.image()).crosslinked, 0);
    }
    // Without the sector there is nothing to do, and a card that takes no writes is no error here.
    let mut img = base.clone();
    patch(&mut img, PART_START, 48, &0xFFFFu16.to_le_bytes());
    assert_eq!(find_room(&Card::new(img), 4), Ok(1));
    assert_eq!(
        find_room(&Card::new(fat_image(20, fatfs::FatType::Fat16, 2048)), 4),
        Ok(1)
    );
    let card = Card::new(base.clone());
    card.faults.read_only.set(true);
    assert_eq!(find_room(&card, 4), Ok(1));
    // Errors.
    card.faults.dead.set(true);
    assert_eq!(find_room(&card, 4), Err(OpenError::Card));
    let mut img = base;
    img.put(0, &[0; 512]);
    assert_eq!(find_room(&Card::new(img), 4), Err(OpenError::NotFat));
}
