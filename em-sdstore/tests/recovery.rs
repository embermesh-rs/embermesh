//! Recovery and tamper detection: committed-region damage, rebuilds, rollbacks, swapped
//! manifests, damaged headers, snapshot truncation and splicing, orphans.

mod common;

use common::*;
use em_sdstore::{OpenError, SdError, SnapKind};

/// A card with `n` records in 16-slot segments, committed; returns the counter.
fn card_with(n: u64) -> (Card, u64) {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let recs: Vec<_> = (0..n).map(rec).collect();
    for b in recs.chunks(8) {
        s.append(b).unwrap();
    }
    let c = s.checkpoint().unwrap();
    drop(s);
    (card, c)
}

fn segments(img: &Image) -> Vec<EmbFile> {
    emb_files(img).into_iter().filter(|f| f.kind == 1).collect()
}

#[test]
fn damaged_slot_inside_committed_region_is_corrupt() {
    let (card, c) = card_with(40);
    let mut img = card.image();
    let segs = segments(&img);
    // Flip a ciphertext byte of slot 3 of the first segment.
    let slot = 3u64;
    let mut b = read_path(&img, &segs[0].path)
        [((slot + 1) * 512) as usize..((slot + 2) * 512) as usize]
        .to_vec();
    b[100] ^= 1;
    patch_file(&mut img, &segs[0].path, (slot + 1) * 512, &b);
    let card = Card::new(img.clone());
    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(!rep.corrupt, "open checks only the open segment's boundary");
    let mut seen = Vec::new();
    assert_eq!(
        s.read_newest(usize::MAX, &mut |r| seen.push(r.uid)),
        Err(SdError::Corrupt)
    );
    // Newer records were delivered first (all genuine, none at or below the damage).
    assert_eq!(seen[0], 39);
    assert!(seen.iter().all(|&u| u > slot));
    assert_eq!(seen, (seen[seen.len() - 1]..40).rev().collect::<Vec<_>>());
    drop(s);

    // An emptied (zeroed) committed slot is just as corrupt.
    let mut img2 = card_with(40).0.image();
    let segs = segments(&img2);
    patch_file(&mut img2, &segs[1].path, 512 * 5, &[0u8; 512]);
    let card = Card::new(img2);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert_eq!(all(&mut s), Err(SdError::Corrupt));
}

#[test]
fn committed_boundary_of_open_segment_is_checked_at_open() {
    let (card, c) = card_with(20);
    let mut img = card.image();
    let open_seg = segments(&img).pop().unwrap();
    // 20 records in 16-slot segments: the open segment has 4 committed slots; damage slot 3.
    patch_file(&mut img, &open_seg.path, 4 * 512 + 30, &[0xEE; 4]);
    let (_, rep) = open(&Card::new(img), 1, 2, false, c, 16).unwrap();
    assert!(rep.corrupt);
}

#[test]
fn tail_past_the_last_commit_ends_silently() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 32).unwrap();
    s.append(&(0..10).map(rec).collect::<Vec<_>>()).unwrap();
    let c = s.checkpoint().unwrap();
    s.append(&(10..15).map(rec).collect::<Vec<_>>()).unwrap();
    drop(s); // power lost: no commit for 10..15
    let mut img = card.image();
    let seg = segments(&img).pop().unwrap();
    // Damage slot 12 (uid 12): 13 and 14 after it are dropped.
    patch_file(&mut img, &seg.path, 13 * 512 + 40, &[0x11; 8]);
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, c, 32).unwrap();
    assert!(!rep.corrupt);
    assert_eq!(all(&mut s).unwrap(), (0..12).collect::<Vec<_>>());
    // Appending continues at the damaged slot.
    s.append(&[rec(100)]).unwrap();
    s.checkpoint().unwrap();
    let mut v = (0..12).collect::<Vec<_>>();
    v.push(100);
    assert_eq!(all(&mut s).unwrap(), v);
}

#[test]
fn both_manifests_broken_rebuilds_from_segments() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..40).map(rec).collect::<Vec<_>>()).unwrap();
    s.put_snapshot(SnapKind::Contacts, &[7u8; 152 * 5]).unwrap();
    while s.step().unwrap() {}
    let c = s.checkpoint().unwrap();
    drop(s);
    let mut img = card.image();
    let ma = in_folder(&img, "MANIFA.BIN");
    let mb = in_folder(&img, "MANIFB.BIN");
    replace_file(&mut img, &ma, &[0x5A; 512]);
    replace_file(&mut img, &mb, &[]);
    let rebuilt_img = img.clone();
    let card = Card::new(img);
    // The node has a counter for this card: the rebuild is held like a rollback.
    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(rep.rebuilt);
    assert!(rep.rolled_back, "held until accepted");
    assert!(s.is_rollback_pending());
    assert_eq!(all(&mut s).unwrap(), (0..40).collect::<Vec<_>>());
    let mut snap = Vec::new();
    assert!(
        s.get_snapshot(SnapKind::Contacts, &mut |d| snap.extend_from_slice(d))
            .unwrap()
    );
    assert_eq!(snap, vec![7u8; 152 * 5]);
    assert_eq!(s.append(&[rec(40)]), Err(SdError::RollbackPending));
    assert_eq!(s.checkpoint(), Err(SdError::RollbackPending));
    assert!(!s.step().unwrap());
    assert_eq!(
        card.image(),
        rebuilt_img,
        "nothing written or deleted while held"
    );
    assert_eq!(
        s.accept_rollback().unwrap(),
        c + 1,
        "max(min_counter, found) + 1"
    );
    s.append(&[rec(40)]).unwrap();
    assert_eq!(all(&mut s).unwrap().len(), 41);
    let c2 = s.checkpoint().unwrap();
    drop(s);
    let (mut s, rep) = open(&card, 1, 3, false, c2, 16).unwrap();
    assert!(!rep.rebuilt && !rep.rolled_back);
    assert_eq!(all(&mut s).unwrap().len(), 41);
    drop(s);

    // A card the node has no counter for: the rebuild is committed at once.
    let card = Card::new(rebuilt_img);
    let (mut s, rep) = open(&card, 1, 4, false, 0, 16).unwrap();
    assert!(rep.rebuilt && !rep.rolled_back);
    assert_eq!(rep.counter, 1, "no counter survived, none on record");
    s.append(&[rec(40)]).unwrap();
    assert_eq!(all(&mut s).unwrap().len(), 41);
}

#[test]
fn rebuild_counter_uses_a_surviving_manifest_counter() {
    // The first block of a two-block manifest authenticates; its counter still counts.
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 1).unwrap();
    // 1-slot segments: 60 segments make a manifest of two blocks.
    for i in 0..60 {
        s.append(&[rec(i)]).unwrap();
    }
    let c = s.checkpoint().unwrap();
    drop(s);
    let mut img = card.image();
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        assert!(read_path(&img, &p).len() >= 1024);
        patch_file(&mut img, &p, 512 + 50, &[0; 4]);
    }
    let (mut s, rep) = open(&Card::new(img), 1, 2, false, 0, 1).unwrap();
    assert!(rep.rebuilt);
    assert_eq!(rep.counter, c + 1, "min_counter 0, found {c}");
    assert_eq!(all(&mut s).unwrap(), (0..60).collect::<Vec<_>>());
}

#[test]
fn rebuild_never_trusts_block_zero_and_rejects_reordered_segments() {
    let (card, c) = card_with(48); // segments 1, 2, 3 full
    let mut img = card.image();
    let segs = segments(&img);
    assert_eq!(segs.len(), 3);
    // Swap the segment numbers in the plaintext headers of segments 1 and 2.
    let g0 = segs[0].generation.to_le_bytes();
    let g1 = segs[1].generation.to_le_bytes();
    patch_file(&mut img, &segs[0].path, 10, &g1);
    patch_file(&mut img, &segs[1].path, 10, &g0);
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        replace_file(&mut img, &p, &[1u8; 512]);
    }
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(rep.rebuilt);
    // Only the untouched segment is adopted.
    assert_eq!(all(&mut s).unwrap(), (32..48).collect::<Vec<_>>());
    assert_eq!(rep.orphans_kept, 2, "altered files are kept, never deleted");
    drop(s);
    let left = emb_files(&card.image());
    assert_eq!(left.iter().filter(|f| f.kind == 1).count(), 3);
}

#[test]
fn renamed_segment_is_not_adopted() {
    let (card, c) = card_with(16);
    let mut img = card.image();
    let seg = segments(&img).remove(0);
    let data = read_path(&img, &seg.path);
    remove_file(&mut img, &seg.path);
    let other = in_folder(&img, "0BADF00D.EMB");
    replace_file(&mut img, &other, &data);
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        replace_file(&mut img, &p, &[]);
    }
    let (mut s, rep) = open(&Card::new(img), 1, 2, false, c, 16).unwrap();
    assert!(rep.rebuilt);
    assert!(all(&mut s).unwrap().is_empty());
}

#[test]
fn rolled_back_manifest_deletes_nothing_until_accepted() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..4).map(rec).collect::<Vec<_>>()).unwrap();
    s.put_snapshot(SnapKind::Contacts, &[1u8; 300]).unwrap();
    while s.step().unwrap() {}
    s.checkpoint().unwrap();
    let old = card.image();
    // Newer state: more segments and a new snapshot generation (the old one is deleted).
    s.append(&(4..40).map(rec).collect::<Vec<_>>()).unwrap();
    s.put_snapshot(SnapKind::Contacts, &[2u8; 300]).unwrap();
    while s.step().unwrap() {}
    let c2 = s.checkpoint().unwrap();
    drop(s);
    // Put back the old manifests (an attacker with an older copy of the card).
    let mut img = card.image();
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        let data = read_path(&old, &p);
        replace_file(&mut img, &p, &data);
    }
    let before = folder(&img);
    let pc = Pc::mount(&img);
    let dir = folder_name(&img);
    let bytes_before: Vec<Vec<u8>> = before
        .iter()
        .map(|(n, _)| pc.read(&format!("EMBER/{dir}/{n}")))
        .collect();
    drop(pc);

    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, c2, 16).unwrap();
    assert!(rep.rolled_back);
    assert_eq!(rep.orphans_removed, 0);
    assert!(rep.orphans_kept >= 2, "{rep:?}");
    // Reading works on what the old manifest lists (the open segment's tail runs on).
    let got = all(&mut s).unwrap();
    assert_eq!(&got[..4], &[0, 1, 2, 3]);
    assert!(!s.step().unwrap());
    let after = card.image();
    let pc = Pc::mount(&after);
    let bytes_after: Vec<Vec<u8>> = before
        .iter()
        .map(|(n, _)| pc.read(&format!("EMBER/{dir}/{n}")))
        .collect();
    assert_eq!(folder(&after), before, "no file added or removed");
    assert_eq!(bytes_after, bytes_before, "no file changed");
    drop(pc);

    let c3 = s.accept_rollback().unwrap();
    assert_eq!(c3, c2 + 1);
    s.append(&[rec(99)]).unwrap();
    let c4 = s.checkpoint().unwrap();
    assert!(c4 > c3);
    drop(s);
    // Reopening with the new counter is not a rollback any more; nothing authentic was lost.
    let (mut s, rep) = open(&card, 1, 3, false, c4, 16).unwrap();
    assert!(!rep.rolled_back);
    assert_eq!(*all(&mut s).unwrap().last().unwrap(), 99);
    drop(s);
    assert_eq!(fat_check(&card.image()).crosslinked, 0);
}

#[test]
fn swapped_manifests_still_open() {
    let (card, c) = card_with(30);
    let mut img = card.image();
    let pa = in_folder(&img, "MANIFA.BIN");
    let pb = in_folder(&img, "MANIFB.BIN");
    let a = read_path(&img, &pa);
    let b = read_path(&img, &pb);
    replace_file(&mut img, &pa, &b);
    replace_file(&mut img, &pb, &a);
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(!rep.rolled_back && !rep.rebuilt);
    assert_eq!(rep.counter, c);
    assert_eq!(all(&mut s).unwrap(), (0..30).collect::<Vec<_>>());
    s.append(&[rec(30)]).unwrap();
    assert!(s.checkpoint().unwrap() > c);
}

#[test]
fn manifests_from_another_identity_are_rejected() {
    let (card, c) = card_with(10);
    let mut img = card.image();
    // A second identity on the same card.
    let card2 = Card::new(img.clone());
    let (mut s2, _) = open(&card2, 2, 7, true, 0, 16).unwrap();
    s2.append(&[rec(500)]).unwrap();
    s2.checkpoint().unwrap();
    drop(s2);
    let img2 = card2.image();
    let pc = Pc::mount(&img2);
    let dirs: Vec<String> = pc
        .list("EMBER")
        .into_iter()
        .filter(|e| e.2)
        .map(|e| e.0)
        .collect();
    let ours = folder_name(&img);
    let theirs = dirs.iter().find(|d| **d != ours).unwrap().clone();
    let theirs_a = pc.read(&format!("EMBER/{theirs}/MANIFA.BIN"));
    drop(pc);
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        replace_file(&mut img, &p, &theirs_a);
    }
    let (mut s, rep) = open(&Card::new(img), 1, 2, false, c, 16).unwrap();
    assert!(rep.rebuilt);
    assert_eq!(all(&mut s).unwrap(), (0..10).collect::<Vec<_>>());
}

#[test]
fn one_damaged_header_is_repaired_from_the_other() {
    let (card, c) = card_with(5);
    let mut img = card.image();
    let p = in_folder(&img, "HEADER");
    patch_file(&mut img, &p, 20, &[0xFF]);
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(!rep.corrupt);
    assert_eq!(all(&mut s).unwrap().len(), 5);
    drop(s);
    let img = card.image();
    assert_eq!(
        read_path(&img, &in_folder(&img, "HEADER")),
        read_path(&img, &in_folder(&img, "HEADER.BAK"))
    );
    // The backup copy alone is enough too.
    let mut img = card.image();
    let p = in_folder(&img, "HEADER.BAK");
    replace_file(&mut img, &p, &[0u8; 132]);
    let (_, rep) = open(&Card::new(img), 1, 2, false, c, 16).unwrap();
    assert!(!rep.corrupt);
}

#[test]
fn both_headers_damaged_is_refused_and_nothing_is_written() {
    let (card, c) = card_with(5);
    let mut img = card.image();
    let p0 = in_folder(&img, "HEADER");
    let p1 = in_folder(&img, "HEADER.BAK");
    patch_file(&mut img, &p0, 59, &[0x01]); // the reserved "created" field (inside the AD)
    remove_file(&mut img, &p1);
    // Settle the FSInfo hint the store writes on every open.
    let warm = Card::new(img.clone());
    let _ = open(&warm, 1, 2, true, c, 16);
    let img = warm.image();
    let card = Card::new(img.clone());
    assert_eq!(
        open(&card, 1, 2, true, c, 16).unwrap_err(),
        OpenError::HeaderDamaged
    );
    assert_eq!(card.image(), img, "the folder is never written");
}

#[test]
fn damaged_headers_are_refused_while_an_app_has_data() {
    // The saved table alone is a reason: with new headers it could never be read again.
    for name in ["SNAKE.AP0", "SNAKE.AP1"] {
        let card = Card::new(fat32_image(40));
        let (s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
        drop(s);
        let mut img = card.image();
        for (n, _) in folder(&img) {
            if n.ends_with(".EMB") || n.starts_with("MANIF") {
                let p = in_folder(&img, &n);
                remove_file(&mut img, &p);
            }
        }
        for n in ["HEADER", "HEADER.BAK"] {
            let p = in_folder(&img, n);
            patch_file(&mut img, &p, 59, &[0x01]);
        }
        let p = in_folder(&img, name);
        put_files(&mut img, &[(p, [7; 1024])]);
        let names: Vec<String> = folder(&img).into_iter().map(|f| f.0).collect();
        assert_eq!(names, ["HEADER", "HEADER.BAK", name]);
        // Settle the FSInfo hint the store writes on every open.
        let warm = Card::new(img);
        let _ = open(&warm, 1, 2, false, 0, 16);
        let img = warm.image();
        for create in [false, true] {
            let card = Card::new(img.clone());
            let r = open(&card, 1, 2, create, 0, 16).map(drop);
            assert_eq!(r, Err(OpenError::HeaderDamaged));
            assert_eq!(card.image(), img, "nothing is written");
        }
    }
}

#[test]
fn headers_of_a_folder_without_data_are_recreated() {
    let card = Card::new(fat32_image(40));
    let (s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    drop(s);
    let mut img = card.image();
    for name in ["HEADER", "HEADER.BAK"] {
        let p = in_folder(&img, name);
        replace_file(&mut img, &p, &[0u8; 10]);
    }
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        if Pc::mount(&img)
            .list(&format!("EMBER/{}", folder_name(&img)))
            .iter()
            .any(|e| e.0 == name)
        {
            remove_file(&mut img, &p);
        }
    }
    let card = Card::new(img);
    assert_eq!(
        open(&card, 1, 2, false, 0, 16).unwrap_err(),
        OpenError::NoFolder
    );
    let (_, rep) = open(&card, 1, 2, true, 0, 16).unwrap();
    assert!(rep.created);
}

fn snap_card(len: usize) -> (Card, Vec<u8>) {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    s.put_snapshot(SnapKind::Contacts, &data).unwrap();
    s.put_snapshot(SnapKind::Channels, &data).unwrap();
    while s.step().unwrap() {}
    drop(s);
    (card, data)
}

fn get_contacts(img: Image) -> Result<Vec<u8>, SdError> {
    let (mut s, _) = open(&Card::new(img), 1, 2, false, 0, 16).unwrap();
    let mut v = Vec::new();
    s.get_snapshot(SnapKind::Contacts, &mut |d| v.extend_from_slice(d))
        .map(|_| v)
}

#[test]
fn snapshot_truncation_reorder_and_splicing_are_detected() {
    let (card, data) = snap_card(1500); // 4 chunks
    let img = card.image();
    assert_eq!(get_contacts(img.clone()).unwrap(), data);
    let files = emb_files(&img);
    let contacts = files.iter().find(|f| f.kind == 2).unwrap().clone();
    let channels = files.iter().find(|f| f.kind == 3).unwrap().clone();
    let cbytes = read_path(&img, &contacts.path);
    let hbytes = read_path(&img, &channels.path);
    assert_eq!(cbytes.len(), 5 * 512);
    let blk = |b: &Vec<u8>, i: usize| b[i * 512..(i + 1) * 512].to_vec();

    // Final chunk emptied.
    let mut t = img.clone();
    patch_file(&mut t, &contacts.path, 4 * 512, &[0u8; 512]);
    assert_eq!(get_contacts(t), Err(SdError::Corrupt));
    // File cut short (a PC truncated it).
    let mut t = img.clone();
    replace_file(&mut t, &contacts.path, &cbytes[..4 * 512]);
    assert_eq!(get_contacts(t), Err(SdError::Corrupt));
    // Chunks 2 and 3 swapped.
    let mut t = img.clone();
    patch_file(&mut t, &contacts.path, 2 * 512, &blk(&cbytes, 3));
    patch_file(&mut t, &contacts.path, 3 * 512, &blk(&cbytes, 2));
    assert_eq!(get_contacts(t), Err(SdError::Corrupt));
    // Chunk 2 spliced in from the channels snapshot (same position, other file).
    let mut t = img.clone();
    patch_file(&mut t, &contacts.path, 2 * 512, &blk(&hbytes, 2));
    assert_eq!(get_contacts(t), Err(SdError::Corrupt));
    // The final chunk copied over the third (an early "final" chunk).
    let mut t = img.clone();
    patch_file(&mut t, &contacts.path, 3 * 512, &blk(&cbytes, 4));
    assert_eq!(get_contacts(t), Err(SdError::Corrupt));
    // A whole other snapshot file under this name.
    let mut t = img.clone();
    replace_file(&mut t, &contacts.path, &hbytes);
    assert_eq!(get_contacts(t), Err(SdError::Corrupt));
    // Extra blocks after the final chunk are ignored.
    let mut t = img.clone();
    let mut longer = cbytes.clone();
    longer.extend_from_slice(&blk(&cbytes, 2));
    replace_file(&mut t, &contacts.path, &longer);
    assert_eq!(get_contacts(t).unwrap(), data);
}

#[test]
fn unused_preallocation_is_removed_at_open() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..13).map(rec).collect::<Vec<_>>()).unwrap(); // 13/16 > 75%
    while s.step().unwrap() {}
    let c = s.checkpoint().unwrap();
    drop(s); // power lost with the next segment preallocated but unlisted
    assert_eq!(segments(&card.image()).len(), 2);
    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert_eq!(rep.orphans_removed, 1);
    assert_eq!(rep.orphans_kept, 0);
    assert_eq!(all(&mut s).unwrap(), (0..13).collect::<Vec<_>>());
    drop(s);
    assert_eq!(segments(&card.image()).len(), 1);
    assert_eq!(fat_check(&card.image()), FatCheck::default());
}

#[test]
fn an_open_removes_a_few_unlisted_files_and_the_next_ones_the_rest() {
    let (card, c) = card_with(40);
    let mut img = card.image();
    let left = |img: &Image| {
        let junk = |f: &&(String, u64)| f.0.starts_with("4000");
        folder(img).iter().filter(junk).count()
    };
    let files: Vec<(String, Vec<u8>)> = (0..20)
        .map(|i| (in_folder(&img, &format!("4000{i:04X}.EMB")), Vec::new()))
        .collect();
    put_files(&mut img, &files);
    let card = Card::new(img);
    for (removed, kept) in [(8, 12), (8, 4), (4, 0), (0, 0)] {
        let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
        assert_eq!((rep.orphans_removed, rep.orphans_kept), (removed, kept));
        assert_eq!(all(&mut s).unwrap(), (0..40).collect::<Vec<_>>());
        drop(s);
        assert_eq!(left(&card.image()), usize::from(kept));
    }
}

#[test]
fn a_rebuild_does_not_read_every_slot_of_a_full_segment() {
    let (card, _) = card_with(16 * 30 + 5);
    let mut img = card.image();
    for m in ["MANIFA.BIN", "MANIFB.BIN"] {
        let path = in_folder(&img, m);
        replace_file(&mut img, &path, &[0x5A; 512]);
    }
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert!(rep.rebuilt);
    let reads = card.faults.reads.get();
    assert!(reads < 16 * 30, "{reads}");
    assert_eq!(all(&mut s).unwrap(), (0..16 * 30 + 5).collect::<Vec<_>>());
}

#[test]
fn a_card_that_takes_no_writes_opens_for_reading() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..13).map(rec).collect::<Vec<_>>()).unwrap();
    drain(&mut s);
    let c = s.checkpoint().unwrap();
    // A backup and a segment that power cuts left, and a free count from a PC.
    let _cut = s.backup_create().unwrap();
    drop(s);
    let mut img = card.image();
    patch(&mut img, PART_START + 1, 488, &1000u32.to_le_bytes());
    let card = Card::new(img);
    let before = card.image();
    card.faults.read_only.set(true);
    for seed in 2..5 {
        let (mut s, rep) = open(&card, 1, seed, false, c, 16).unwrap();
        assert_eq!((rep.orphans_removed, rep.orphans_kept), (0, 1));
        assert!(!rep.corrupt && !rep.rebuilt);
        assert_eq!(s.backup_count(), Ok(0));
        assert_eq!(all(&mut s).unwrap(), (0..13).collect::<Vec<_>>());
        while !s.usage_step(4).unwrap() {}
        assert_eq!(s.append(&[rec(13)]), Err(SdError::Card));
    }
    assert!(card.image() == before);
    // The card works again, with the store open: nothing that failed is taken for done.
    card.faults.read_only.set(true);
    let (mut s, _) = open(&card, 1, 5, false, c, 16).unwrap();
    card.faults.read_only.set(false);
    s.append(&[rec(13)]).unwrap();
    let c = s.checkpoint().unwrap();
    drop(s);
    assert_eq!(fat_check(&card.image()), FatCheck::default());
    let (mut s, rep) = open(&card, 1, 6, false, c, 16).unwrap();
    assert_eq!(rep.orphans_removed, 1);
    assert_eq!(s.backup_count(), Ok(0));
    assert_eq!(all(&mut s).unwrap(), (0..14).collect::<Vec<_>>());
    drop(s);
    assert_eq!(fat_check(&card.image()), FatCheck::default());
}

#[test]
fn missing_listed_segment_is_corrupt() {
    let (card, c) = card_with(40);
    let mut img = card.image();
    let seg = segments(&img).remove(0);
    remove_file(&mut img, &seg.path);
    let (mut s, _) = open(&Card::new(img), 1, 2, false, c, 16).unwrap();
    assert_eq!(all(&mut s), Err(SdError::Corrupt));
}

#[test]
fn a_record_that_arrived_with_an_error_is_known_after_the_next_open() {
    for arrives in [true, false] {
        // The slots are there, or are not; the last case starts a segment.
        for (n, prealloc) in [(5, true), (5, false), (16, true)] {
            let card = Card::new(fat32_image(40));
            let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
            s.append(&(0..n).map(rec).collect::<Vec<_>>()).unwrap();
            if prealloc {
                drain(&mut s);
            }
            s.checkpoint().unwrap();
            // With the free space known, a failed allocation is not taken for a full card.
            s.usage().unwrap();
            assert_eq!(s.is_newest(&rec(n - 1)), Ok(true));
            assert_eq!(s.is_newest(&rec(n - 2)), Ok(false));
            let fault = if arrives {
                &card.faults.lies
            } else {
                &card.faults.read_only
            };
            fault.set(true);
            assert_eq!(s.append(&[rec(n)]), Err(SdError::Card));
            fault.set(false);
            drop(s);
            let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
            let there = s.is_newest(&rec(n)).unwrap();
            assert_eq!(there, arrives && n == 5 && prealloc, "{n} {prealloc}");
            if !there {
                s.append(&[rec(n)]).unwrap();
            }
            s.checkpoint().unwrap();
            assert_eq!(all(&mut s).unwrap(), (0..=n).collect::<Vec<_>>());
        }
    }
    let (mut s, _) = open(&Card::new(fat32_image(40)), 1, 1, true, 0, 16).unwrap();
    assert_eq!(s.is_newest(&rec(0)), Ok(false), "an empty journal");
}

#[test]
fn a_probe_asks_the_card_every_time() {
    let (card, c) = card_with(3);
    let (s, _) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(s.probe().is_ok());
    card.faults.read_only.set(true);
    assert!(s.probe().is_ok(), "it can be read");
    card.faults.dead.set(true);
    assert!(s.probe().is_err());
}
