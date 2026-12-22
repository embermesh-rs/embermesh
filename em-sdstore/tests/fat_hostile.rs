//! Crafted cards: a hostile FAT ends in an error, never a panic or an endless loop (in the
//! store's own FAT code and in the vendored embedded-sdmmc), and the deletion of other
//! identities' folders copes with any 8.3 name.

mod common;

use std::ops::ControlFlow;

use common::*;
use em_sdstore::{FixedTime, OpenError};
use embedded_sdmmc::{VolumeIdx, VolumeManager};

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// The FAT32 layout of an image made by [`fat32_image`].
struct Layout {
    fat_start: u32,
    fat_size: u32,
    num_fats: u32,
    data_start: u32,
    spc: u32,
}

fn layout(img: &Image) -> Layout {
    let bpb = img.get(PART_START);
    let reserved = u32::from(u16::from_le_bytes([bpb[14], bpb[15]]));
    let num_fats = u32::from(bpb[16]);
    let fat_size = le32(&bpb, 36);
    let fat_start = PART_START + reserved;
    Layout {
        fat_start,
        fat_size,
        num_fats,
        data_start: fat_start + num_fats * fat_size,
        spc: u32::from(bpb[13]),
    }
}

/// Every directory entry (block, byte offset) whose 11-byte name is `name`.
fn entries(img: &Image, name: &[u8; 11]) -> Vec<(u32, usize)> {
    let data = layout(img).data_start;
    let mut v = Vec::new();
    for (&i, b) in img.blocks.range(data..) {
        for at in (0..512).step_by(32) {
            if &b[at..at + 11] == name && b[at + 11] != 0x0F {
                v.push((i, at));
            }
        }
    }
    v
}

fn entry_cluster(img: &Image, (blk, at): (u32, usize)) -> u32 {
    let b = img.get(blk);
    (u32::from(u16::from_le_bytes([b[at + 20], b[at + 21]])) << 16)
        | u32::from(u16::from_le_bytes([b[at + 26], b[at + 27]]))
}

fn set_fat(img: &mut Image, cluster: u32, value: u32) {
    let l = layout(img);
    for copy in 0..l.num_fats {
        let blk = l.fat_start + copy * l.fat_size + cluster * 4 / 512;
        let mut b = img.get(blk);
        let at = (cluster * 4 % 512) as usize;
        b[at..at + 4].copy_from_slice(&value.to_le_bytes());
        img.put(blk, &b);
    }
}

fn get_fat(img: &Image, cluster: u32) -> u32 {
    let b = img.get(layout(img).fat_start + cluster * 4 / 512);
    le32(&b, (cluster * 4 % 512) as usize) & 0x0FFF_FFFF
}

fn patch(img: &mut Image, blk: u32, at: usize, bytes: &[u8]) {
    let mut b = img.get(blk);
    b[at..at + bytes.len()].copy_from_slice(bytes);
    img.put(blk, &b);
}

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
