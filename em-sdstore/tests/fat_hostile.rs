//! Crafted cards: a hostile FAT ends in an error, never a panic or an endless loop (in the
//! store's own FAT code and in the vendored embedded-sdmmc), and the deletion of other
//! identities' folders copes with any 8.3 name.

mod common;

use std::ops::ControlFlow;

use common::*;
use em_sdstore::{FixedTime, OpenError, SdError};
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
