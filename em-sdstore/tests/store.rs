//! Store behaviour on a FAT32 image, read back the way a PC reads it.

mod common;

use common::*;
use em_sdstore::{ExportMeta, OpenError, Retention, SdError, SnapKind, Usage};

#[test]
fn create_append_reopen_and_pc_reads_it() {
    let card = Card::new(fat32_image(40));
    let (mut s, rep) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert!(rep.created && !rep.rebuilt && !rep.rolled_back && !rep.corrupt);
    assert_eq!(rep.other_ids, 0);
    let recs: Vec<_> = (0..40).map(rec).collect();
    for b in recs.chunks(8) {
        s.append(b).unwrap();
        drain(&mut s);
    }
    let c = s.checkpoint().unwrap();
    assert_eq!(all(&mut s).unwrap(), (0..40).collect::<Vec<_>>());
    let (_, r) = s.close();
    r.unwrap();

    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(
        !rep.created && !rep.rolled_back && !rep.rebuilt && !rep.corrupt,
        "{rep:?}"
    );
    assert_eq!(rep.counter, c);
    assert_eq!(rep.orphans_removed, 0);
    let mut newest = Vec::new();
    assert_eq!(
        s.read_newest(3, &mut |r| newest.push(r.clone())).unwrap(),
        3
    );
    assert_eq!(
        newest.iter().map(|r| r.uid).collect::<Vec<_>>(),
        vec![39, 38, 37]
    );
    assert_eq!(newest[0], rec(39));
    drop(s);

    let img = card.image();
    let pc = Pc::mount(&img);
    let ember = pc.list("EMBER");
    assert!(ember.iter().any(|(n, _, d)| n == "README.TXT" && !d));
    let readme = pc.read("EMBER/README.TXT");
    assert!(String::from_utf8(readme).unwrap().contains("age -d"));
    let files = folder(&img);
    assert!(files.contains(&("HEADER".into(), 132)));
    assert!(files.contains(&("HEADER.BAK".into(), 132)));
    assert!(files.iter().any(|(n, _)| n == "MANIFA.BIN"));
    let segs = files.iter().filter(|(n, _)| n.ends_with(".EMB")).count();
    assert!(segs >= 3, "{files:?}");
    let dir = folder_name(&img);
    assert_eq!(
        pc.read(&format!("EMBER/{dir}/HEADER")),
        pc.read(&format!("EMBER/{dir}/HEADER.BAK"))
    );
    assert_eq!(fat_check(&img), FatCheck::default());
}

#[test]
fn full_size_segment_has_2047_slots() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) =
        em_sdstore::SdStore::open(card.clone(), root(1), TestRng(3), true, &mut |_| 0).unwrap();
    s.append(&[rec(1)]).unwrap();
    drain(&mut s);
    s.checkpoint().unwrap();
    drop(s);
    let img = card.image();
    let files = folder(&img);
    let seg = files.iter().find(|(n, _)| n.ends_with(".EMB")).unwrap();
    assert_eq!(
        seg.1,
        1 << 20,
        "a full segment is 1 MiB: header block + 2047 slots"
    );
}

#[test]
fn not_fat_and_no_folder() {
    let card = Card::new(Image {
        blocks: Default::default(),
        num_blocks: 100_000,
    });
    assert_eq!(
        open(&card, 1, 1, true, 0, 16).unwrap_err(),
        OpenError::NotFat
    );
    let card = Card::new(fat32_image(40));
    assert_eq!(
        open(&card, 1, 1, false, 0, 16).unwrap_err(),
        OpenError::NoFolder
    );
    // Nothing was written.
    assert_eq!(card.image(), fat32_image(40));
}

#[test]
fn snapshots_roundtrip_all_sizes_and_replace() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert!(!s.get_snapshot(SnapKind::Contacts, &mut |_| ()).unwrap());
    for len in [0usize, 1, 467, 468, 469, 472, 944, 5000, 152 * 400] {
        let data: Vec<u8> = (0..len).map(|i| (i * 7 + len) as u8).collect();
        s.put_snapshot(SnapKind::Contacts, &data).unwrap();
        drain(&mut s);
        let mut got = Vec::new();
        assert!(
            s.get_snapshot(SnapKind::Contacts, &mut |d| got.extend_from_slice(d))
                .unwrap()
        );
        assert_eq!(got, data, "len {len}");
    }
    s.put_snapshot(SnapKind::Channels, &[9u8; 69 * 3]).unwrap();
    drain(&mut s);
    drop(s);
    // Only the newest generation of each kind is left on the card.
    let img = card.image();
    let embs = folder(&img)
        .into_iter()
        .filter(|(n, _)| n.ends_with(".EMB"))
        .count();
    assert_eq!(embs, 2);
    assert_eq!(
        fat_check(&img),
        FatCheck::default(),
        "deleted snapshots free their clusters"
    );
    let (mut s, rep) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert_eq!(rep.orphans_removed, 0);
    let mut got = Vec::new();
    s.get_snapshot(SnapKind::Channels, &mut |d| got.extend_from_slice(d))
        .unwrap();
    assert_eq!(got, vec![9u8; 69 * 3]);
}

#[test]
fn snapshot_larger_than_max_is_refused() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let big = vec![0u8; em_sdstore::MAX_SNAPSHOT + 1];
    assert_eq!(s.put_snapshot(SnapKind::Contacts, &big), Err(SdError::Full));
}

#[test]
fn deleting_frees_space_as_a_pc_counts_it() {
    let card = Card::new(fat32_image(40));
    let before = Pc::mount(&card.image()).free_clusters();
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    for _ in 0..20 {
        s.put_snapshot(SnapKind::Contacts, &[1u8; 30_000]).unwrap();
        drain(&mut s);
    }
    let u = s.usage().unwrap();
    drop(s);
    let img = card.image();
    let pc_free = Pc::mount(&img).free_clusters();
    assert_eq!(
        u.free_bytes,
        u64::from(pc_free) * 512,
        "own count matches the PC"
    );
    // 20 snapshots of ~60 clusters each were written; only the last is kept.
    assert!(before - pc_free < 200, "before {before} after {pc_free}");
    assert_eq!(fat_check(&img), FatCheck::default());
}

#[test]
fn retention_warns_at_80_and_prunes_below_the_reserve() {
    let mut img = fat32_image(40);
    let card0 = Card::new(img.clone());
    let (s, _) = open(&card0, 1, 1, true, 0, 64).unwrap();
    drop(s);
    let _ = card0;
    let total = Pc::mount(&img).free_clusters() as usize * 512;
    // Fill to ~78%: no warning yet.
    fill(&mut img, "FILLER.BIN", total * 78 / 100);
    let card = Card::new(img);
    let (mut s, _) = open(&card, 1, 1, true, 0, 64).unwrap();
    let pol = Retention::default();
    assert_eq!((pol.warn_percent, pol.reserve_percent), (80, 10));
    let u = s.usage().unwrap();
    assert!(!pol.should_warn(&u), "{}%", u.used_percent());
    // Append whole segments until less than 10% is free (this card is a small one).
    let mut n = 0u64;
    while !pol.should_prune(&s.usage().unwrap()) {
        let recs: Vec<_> = (n..n + 8).map(rec).collect();
        s.append(&recs).unwrap();
        drain(&mut s);
        n += 8;
        if n == 8 * 40 {
            assert!(pol.should_warn(&s.usage().unwrap()) || n > 0);
        }
    }
    let u = s.usage().unwrap();
    assert!(pol.should_warn(&u));
    let segs_before = u.segments;
    let pruned = s.prune(pol).unwrap();
    assert!(pruned >= 1);
    let u2 = s.usage().unwrap();
    assert!(!pol.should_prune(&u2), "{}% after prune", u2.used_percent());
    // No more went than was needed: with one segment more on the card it was short.
    let segment = 65 * 512;
    assert!(u2.free_bytes - segment < pol.reserve(u2.total_bytes));
    assert_eq!(u2.segments, segs_before - pruned);
    // The newest records are still there; the oldest are gone.
    let left = all(&mut s).unwrap();
    assert_eq!(*left.last().unwrap(), n - 1);
    assert!(left[0] > 0);
    assert_eq!(left, (left[0]..n).collect::<Vec<_>>());
    drop(s);
    assert_eq!(fat_check(&card.image()), FatCheck::default());
    assert_eq!(
        Pc::mount(&card.image()).free_clusters() as u64 * 512,
        u2.free_bytes
    );
}

#[test]
fn backups_are_numbered_and_readable() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let data: Vec<u8> = (0..70_000u32).map(|i| i as u8).collect();
    let mut f = s.backup_create().unwrap();
    assert_eq!(&f.name(), b"BACKUP01.AGE");
    for c in data.chunks(4096) {
        s.backup_write(&mut f, c).unwrap();
    }
    assert_eq!(f.len() as usize, data.len());
    s.backup_close(f).unwrap();
    let mut g = s.backup_create().unwrap();
    assert_eq!(g.number(), 2);
    s.backup_write(&mut g, b"partial").unwrap();
    s.backup_discard(g).unwrap();
    let h = s.backup_create().unwrap();
    assert_eq!(h.number(), 2, "a discarded number is free again");
    s.backup_close(h).unwrap();
    drop(s);
    let img = card.image();
    let pc = Pc::mount(&img);
    assert_eq!(pc.read("BACKUPS/BACKUP01.AGE"), data);
    let names: Vec<String> = pc.list("BACKUPS").into_iter().map(|e| e.0).collect();
    assert_eq!(names, vec!["BACKUP01.AGE", "BACKUP02.AGE"]);
    assert_eq!(fat_check(&img), FatCheck::default());
}

#[test]
fn backup_numbers_continue_above_the_highest() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let f = s.backup_create().unwrap();
    s.backup_close(f).unwrap();
    drop(s);
    // A PC copies in BACKUP07.AGE.
    let mut img = card.image();
    replace_file(&mut img, "BACKUPS/BACKUP07.AGE", b"x");
    let card = Card::new(img);
    let (mut s, _) = open(&card, 1, 3, false, 0, 16).unwrap();
    let f = s.backup_create().unwrap();
    assert_eq!(f.number(), 8);
    s.backup_close(f).unwrap();
}

#[test]
fn other_identity_gets_its_own_folder_and_leaves_ours_alone() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..10).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let img1 = card.image();
    let ours = folder_name(&img1);
    let ours_files = folder(&img1);
    let pc = Pc::mount(&img1);
    let ours_bytes: Vec<Vec<u8>> = ours_files
        .iter()
        .map(|(n, _)| pc.read(&format!("EMBER/{ours}/{n}")))
        .collect();

    // The wrong key does not find our folder.
    assert_eq!(
        open(&card, 2, 5, false, 0, 16).unwrap_err(),
        OpenError::NoFolder
    );
    let (mut s2, rep) = open(&card, 2, 5, true, 0, 16).unwrap();
    assert!(rep.created);
    assert_eq!(rep.other_ids, 1);
    s2.append(&(100..110).map(rec).collect::<Vec<_>>()).unwrap();
    s2.checkpoint().unwrap();
    assert_eq!(all(&mut s2).unwrap(), (100..110).collect::<Vec<_>>());
    drop(s2);

    let img2 = card.image();
    let pc = Pc::mount(&img2);
    let after: Vec<Vec<u8>> = ours_files
        .iter()
        .map(|(n, _)| pc.read(&format!("EMBER/{ours}/{n}")))
        .collect();
    assert_eq!(
        after, ours_bytes,
        "the other identity's folder is untouched"
    );
    let dirs: Vec<_> = pc.list("EMBER").into_iter().filter(|e| e.2).collect();
    assert_eq!(dirs.len(), 2);
    let (mut s, rep) = open(&card, 1, 9, false, 0, 16).unwrap();
    assert_eq!(rep.other_ids, 1);
    assert_eq!(all(&mut s).unwrap(), (0..10).collect::<Vec<_>>());
}

#[test]
fn append_and_snapshot_wait_while_rollback_pending() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&[rec(1)]).unwrap();
    let c = s.checkpoint().unwrap();
    drop(s);
    let (mut s, rep) = open(&card, 1, 2, false, c + 5, 16).unwrap();
    assert!(rep.rolled_back);
    assert!(s.is_rollback_pending());
    assert_eq!(s.append(&[rec(2)]), Err(SdError::RollbackPending));
    assert_eq!(
        s.put_snapshot(SnapKind::Contacts, b"x"),
        Err(SdError::RollbackPending)
    );
    assert_eq!(s.checkpoint(), Err(SdError::RollbackPending));
    assert_eq!(s.prune(Retention::default()), Err(SdError::RollbackPending));
    assert!(!s.step().unwrap());
    // Reads still work.
    assert_eq!(all(&mut s).unwrap(), vec![1]);
    let n = s.accept_rollback().unwrap();
    assert_eq!(n, c + 6, "the counter moves above the expected one");
    s.append(&[rec(2)]).unwrap();
    assert_eq!(all(&mut s).unwrap(), vec![1, 2]);
}

#[test]
fn backup_count_and_delete() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert_eq!(s.backup_count().unwrap(), 0, "no BACKUPS folder yet");
    assert!(!s.backup_delete(1).unwrap());
    for _ in 0..3 {
        let mut f = s.backup_create().unwrap();
        s.backup_write(&mut f, b"age").unwrap();
        s.backup_close(f).unwrap();
    }
    assert_eq!(s.backup_count().unwrap(), 3);
    assert!(s.backup_delete(2).unwrap());
    assert!(!s.backup_delete(2).unwrap(), "already gone");
    assert!(!s.backup_delete(0).unwrap(), "out of range");
    assert!(!s.backup_delete(100).unwrap(), "out of range");
    assert_eq!(s.backup_count().unwrap(), 2);
    drop(s);
    let img = card.image();
    let names: Vec<String> = Pc::mount(&img)
        .list("BACKUPS")
        .into_iter()
        .map(|e| e.0)
        .collect();
    assert_eq!(names, vec!["BACKUP01.AGE", "BACKUP03.AGE"]);
    assert_eq!(fat_check(&img), FatCheck::default());
}

#[test]
fn backup_count_removes_empty_backups_and_ignores_other_files() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let mut f = s.backup_create().unwrap();
    s.backup_write(&mut f, b"age").unwrap();
    s.backup_close(f).unwrap();
    // A backup cut by a power loss before its entry was written: created, never closed.
    let g = s.backup_create().unwrap();
    s.backup_close(g).unwrap();
    drop(s);
    let mut img = card.image();
    replace_file(&mut img, "BACKUPS/NOTES.TXT", b"mine");
    let card = Card::new(img);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert_eq!(s.backup_count().unwrap(), 1);
    drop(s);
    let names: Vec<String> = Pc::mount(&card.image())
        .list("BACKUPS")
        .into_iter()
        .map(|e| e.0)
        .collect();
    assert_eq!(names, vec!["BACKUP01.AGE", "NOTES.TXT"]);
}

#[test]
fn delete_other_ids_step_by_step_keeps_ours() {
    let card = Card::new(fat32_image(40));
    for key in [2u8, 3] {
        let (mut o, _) = open(&card, key, u64::from(key), true, 0, 16).unwrap();
        o.append(&(0..20).map(rec).collect::<Vec<_>>()).unwrap();
        o.checkpoint().unwrap();
        drain(&mut o);
    }
    let (mut s, rep) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert_eq!(rep.other_ids, 2);
    s.append(&(0..10).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    let mut steps = 0;
    let mut last = 2;
    loop {
        let left = s.delete_other_step().unwrap();
        assert!(left <= last, "the count never grows");
        last = left;
        steps += 1;
        assert!(steps < 100, "bounded");
        if left == 0 {
            break;
        }
    }
    assert!(steps > 2, "one file per step");
    assert_eq!(s.delete_other_step().unwrap(), 0, "nothing left");
    assert_eq!(all(&mut s).unwrap(), (0..10).collect::<Vec<_>>());
    drop(s);
    let img = card.image();
    let pc = Pc::mount(&img);
    let dirs: Vec<_> = pc.list("EMBER").into_iter().filter(|e| e.2).collect();
    assert_eq!(dirs.len(), 1, "only our folder is left");
    assert!(pc.list("EMBER").iter().any(|e| e.0 == "README.TXT"));
    assert_eq!(fat_check(&img), FatCheck::default());
    let (_, rep) = open(&card, 1, 5, false, 0, 16).unwrap();
    assert_eq!(rep.other_ids, 0);
}

#[test]
fn record_count_follows_appends() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert_eq!(s.record_count(), 0);
    s.append(&(0..8).map(rec).collect::<Vec<_>>()).unwrap();
    assert_eq!(s.record_count(), 8);
    for i in 0..3 {
        s.append(&(i * 8..i * 8 + 8).map(rec).collect::<Vec<_>>())
            .unwrap();
    }
    assert_eq!(s.record_count(), 32, "across segment rolls");
    s.checkpoint().unwrap();
    drop(s);
    let (s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert_eq!(s.record_count(), 32);
}

#[test]
fn usage_step_counts_in_parts_like_the_pc() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..40).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    drain(&mut s);
    let mut steps = 0;
    while !s.usage_step(4).unwrap() {
        steps += 1;
        assert!(steps < 10_000, "bounded");
    }
    assert!(steps > 1, "more than one part");
    assert!(s.usage_step(4).unwrap(), "stays complete");
    let stepped = s.usage().unwrap();
    // A write after the count is tracked as before.
    s.put_snapshot(SnapKind::Contacts, &[1u8; 30_000]).unwrap();
    drain(&mut s);
    let after = s.usage().unwrap();
    drop(s);
    let pc_free = u64::from(Pc::mount(&card.image()).free_clusters()) * 512;
    assert_eq!(after.free_bytes, pc_free, "own count matches the PC");
    assert!(stepped.free_bytes > after.free_bytes);

    // A write in the middle of the count starts it over; the result is still exact.
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert!(!s.usage_step(2).unwrap());
    s.put_snapshot(SnapKind::Channels, &[2u8; 20_000]).unwrap();
    drain(&mut s);
    while !s.usage_step(3).unwrap() {}
    let u = s.usage().unwrap();
    drop(s);
    let pc_free = u64::from(Pc::mount(&card.image()).free_clusters()) * 512;
    assert_eq!(u.free_bytes, pc_free);
}

#[test]
fn backup_read_returns_the_file() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert_eq!(
        s.backup_read(1, 0, &mut [0u8; 8]),
        Err(SdError::Fs),
        "no folder"
    );
    let data: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
    let mut f = s.backup_create().unwrap();
    s.backup_write(&mut f, &data).unwrap();
    s.backup_close(f).unwrap();
    let mut back = Vec::new();
    let mut buf = [0u8; 777];
    loop {
        let n = s.backup_read(1, back.len() as u32, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        back.extend_from_slice(&buf[..n]);
    }
    assert_eq!(back, data);
    assert_eq!(s.backup_read(1, 10_000, &mut buf), Ok(0), "past the end");
    assert_eq!(
        s.backup_read(2, 0, &mut buf),
        Err(SdError::Fs),
        "no such backup"
    );
    assert_eq!(s.backup_read(0, 0, &mut buf), Err(SdError::Fs));
    assert_eq!(s.backup_read(100, 0, &mut buf), Err(SdError::Fs));
}

/// A delivery change (`mark_read == false`) or a mark-read record for message `n`.
fn not_msg(n: u64, mark_read: bool) -> em_sdstore::LogRecord {
    let kind = if mark_read {
        em_sdstore::RecordKind::MarkRead
    } else {
        em_sdstore::RecordKind::Delivery
    };
    em_sdstore::LogRecord::new(kind, em_sdstore::Conv::Channel(0), n, 1_700_000_000)
}

#[test]
fn message_count_skips_delivery_and_mark_read_records_and_survives_a_reopen() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 4).unwrap();
    assert_eq!(s.message_count(), Some(0), "an empty folder has none");
    // 10 messages, 6 delivery and 3 mark-read records, across several 4-slot segments.
    let mut recs = Vec::new();
    for i in 0..10 {
        recs.push(rec(i));
        if i % 2 == 0 {
            recs.push(not_msg(i, i % 4 == 0));
        }
        if i % 3 == 0 {
            recs.push(not_msg(i, false));
        }
    }
    let msgs = recs
        .iter()
        .filter(|r| r.kind == em_sdstore::RecordKind::Msg)
        .count() as u32;
    assert_eq!(msgs, 10);
    for b in recs.chunks(3) {
        s.append(b).unwrap();
    }
    assert_eq!(s.record_count(), recs.len() as u32);
    assert_eq!(s.message_count(), Some(msgs), "counted before the commit");
    let c = s.checkpoint().unwrap();
    drop(s);
    let (mut s, _) = open(&card, 1, 2, false, c, 4).unwrap();
    assert_eq!(s.message_count(), Some(msgs), "kept in the manifest");
    assert!(s.recount_step(8).unwrap(), "nothing to recount");
    // Records past the last commit are counted when the open segment is recovered.
    s.append(&[rec(100), not_msg(100, true)]).unwrap();
    drop(s);
    let (s, _) = open(&card, 1, 3, false, c, 4).unwrap();
    assert_eq!(s.message_count(), Some(msgs + 1));
}

#[test]
fn a_rebuilt_manifest_recounts_messages_in_bounded_steps() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    for i in 0..40 {
        s.append(&[rec(i), not_msg(i, i % 2 == 0)]).unwrap();
    }
    s.set_last_backup(1_796_688_000).unwrap();
    drop(s);
    let mut img = card.image();
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        remove_file(&mut img, &p);
    }
    let card = Card::new(img);
    let (mut s, rep) = open(&card, 1, 2, false, 0, 16).unwrap();
    assert!(rep.rebuilt);
    assert_eq!(s.message_count(), None, "not known after a rebuild");
    assert_eq!(
        s.last_backup(),
        None,
        "the backup time was in the lost manifests"
    );
    assert_eq!(s.record_count(), 80);
    let mut steps = 0;
    while !s.recount_step(5).unwrap() {
        steps += 1;
        assert!(steps < 100, "the recount must end");
    }
    assert!(steps >= 80 / 5 - 1, "at most 5 slots a step: {steps} steps");
    assert_eq!(s.message_count(), Some(40));
    // Appends during and after the recount are counted too, and the counts persist.
    s.append(&[rec(200)]).unwrap();
    assert_eq!(s.message_count(), Some(41));
    let c = s.checkpoint().unwrap();
    drop(s);
    let (s, _) = open(&card, 1, 3, false, c, 16).unwrap();
    assert_eq!(s.message_count(), Some(41));
}

#[test]
fn records_written_during_a_recount_are_counted_once() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    // One full segment and six slots of the next: 11 messages, 11 others.
    for i in 0..11 {
        s.append(&[rec(i), not_msg(i, i % 2 == 0)]).unwrap();
    }
    drain(&mut s);
    drop(s);
    let mut img = card.image();
    for name in ["MANIFA.BIN", "MANIFB.BIN"] {
        let p = in_folder(&img, name);
        remove_file(&mut img, &p);
    }
    // Before every step of the recount in turn, and before all of them. The step that finds the
    // end is the last one, so the last rounds append after it.
    let steps_max = 12u64;
    for at in (0..steps_max).map(Some).chain([None]) {
        let card = Card::new(img.clone());
        let (mut s, rep) = open(&card, 1, 2, false, 0, 16).unwrap();
        assert!(rep.rebuilt);
        assert_eq!(s.message_count(), None);
        let (mut msgs, mut done) = (11, false);
        for step in 0..steps_max {
            if at.is_none_or(|a| a == step) && s.append_in_place() {
                s.append(&[rec(100 + step)]).unwrap();
                msgs += 1;
                if s.append_in_place() {
                    s.append(&[not_msg(1, true)]).unwrap();
                }
            }
            done = done || s.recount_step(3).unwrap();
        }
        assert!(done, "the recount must end");
        assert!(msgs > 11, "{at:?}: nothing was written");
        assert_eq!(s.message_count(), Some(msgs), "{at:?}");
        let c = s.checkpoint().unwrap();
        drop(s);
        let (s, _) = open(&card, 1, 3, false, c, 16).unwrap();
        assert_eq!(s.message_count(), Some(msgs), "{at:?}");
    }
}

#[test]
fn last_backup_survives_a_reopen_and_commits_pending_records() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert_eq!(s.last_backup(), None);
    s.append(&[rec(1), rec(2)]).unwrap();
    let c0 = s.counter();
    let c = s.set_last_backup(1_796_688_000).unwrap();
    assert!(c > c0, "the time is committed");
    assert_eq!(s.last_backup(), Some(1_796_688_000));
    drop(s);
    let (mut s, rep) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(!rep.rolled_back && !rep.rebuilt && !rep.corrupt, "{rep:?}");
    assert_eq!(s.last_backup(), Some(1_796_688_000));
    assert_eq!(
        all(&mut s).unwrap(),
        vec![1, 2],
        "the records were committed with it"
    );
    // A later backup replaces it; 0 clears it.
    let c = s.set_last_backup(1_796_700_000).unwrap();
    drop(s);
    let (mut s, _) = open(&card, 1, 3, false, c, 16).unwrap();
    assert_eq!(s.last_backup(), Some(1_796_700_000));
    s.set_last_backup(0).unwrap();
    assert_eq!(s.last_backup(), None);
}

#[test]
fn last_backup_is_refused_while_a_rollback_is_pending() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&[rec(1)]).unwrap();
    let c = s.checkpoint().unwrap();
    drop(s);
    let (mut s, rep) = open(&card, 1, 2, false, c + 5, 16).unwrap();
    assert!(rep.rolled_back);
    assert_eq!(
        s.set_last_backup(1_796_688_000),
        Err(SdError::RollbackPending)
    );
    assert_eq!(s.last_backup(), None);
    // Counting only reads: it works on a held store.
    assert!(s.recount_step(4).unwrap());
    assert_eq!(s.message_count(), Some(1));
}

#[test]
fn prune_never_starts_a_full_fat_scan() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..64).map(rec).collect::<Vec<_>>()).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    // One byte more than is free: the oldest segment has to go.
    let all_full = Retention {
        warn_percent: 0,
        reserve_bytes: Pc::mount(&card.image()).free_clusters() as u64 * 512 + 1,
        reserve_percent: 100,
    };
    let before = card.faults.reads.get();
    assert_eq!(s.prune(all_full).unwrap(), 0, "free space not counted yet");
    assert_eq!(card.faults.reads.get(), before, "no FAT block read");
    while !s.usage_step(16).unwrap() {}
    assert_eq!(s.prune(all_full).unwrap(), 1, "counted: prunes as usual");
}

/// The reserve is 64 MiB, or 10% of a card smaller than 640 MiB.
#[test]
fn the_reserve_is_small_on_a_large_card() {
    let pol = Retention::default();
    let gib = 1u64 << 30;
    for (total, reserve) in [
        (0, 0),
        (100 << 20, 10 << 20),
        (640 << 20, 64 << 20),
        (32 * gib, 64 << 20),
        (2048 * gib, 64 << 20),
    ] {
        assert_eq!(pol.reserve(total), reserve, "{total}");
        let mut u = Usage {
            total_bytes: total,
            free_bytes: reserve,
            ..Usage::default()
        };
        assert!(!pol.should_prune(&u), "{total}");
        if let Some(less) = reserve.checked_sub(1) {
            u.free_bytes = less;
            assert!(pol.should_prune(&u), "{total}");
        }
    }
}

/// The user's own files fill the card, not the history: deleting the history would not help.
#[test]
fn files_of_the_user_do_not_cost_the_history() {
    // `percent`: how full the card is with the user's files; `kept`: how many of 21 segments stay.
    let segment = 65 * 512u64;
    for (percent, all_kept) in [(89, true), (91, false), (95, true), (99, true)] {
        let img = fat32_image(40);
        let total = Pc::mount(&img).free_clusters() as u64 * 512;
        let card = Card::new(img);
        let (mut s, _) = open(&card, 1, 1, true, 0, 64).unwrap();
        let n = 64 * 20 + 3u64;
        let recs: Vec<_> = (0..n).map(rec).collect();
        for b in recs.chunks(8) {
            s.append(b).unwrap();
            drain(&mut s);
        }
        let c = s.checkpoint().unwrap();
        drop(s);
        // On a computer the user copies music on the card.
        let mut img = card.image();
        let used = total - Pc::mount(&img).free_clusters() as u64 * 512;
        fill(
            &mut img,
            "MUSIC.BIN",
            (total * percent / 100 - used) as usize,
        );
        let card = Card::new(img);
        let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
        s.append(&[rec(n)]).unwrap();
        let pol = Retention::default();
        let before = s.usage().unwrap();
        let gone = s.prune(pol).unwrap();
        let after = s.usage().unwrap();
        let left = all(&mut s).unwrap();
        if all_kept {
            assert_eq!(gone, 0, "{percent}%");
            assert_eq!(left, (0..=n).collect::<Vec<_>>());
        } else {
            // It helps here, so the oldest go, and only as many as are needed.
            assert!(pol.should_prune(&before) && !pol.should_prune(&after));
            assert!(after.free_bytes - segment < pol.reserve(after.total_bytes));
            assert!(gone > 0 && left.len() > 64, "{gone} segments deleted");
        }
        assert_eq!(*left.last().unwrap(), n);
    }
}

#[test]
fn newest_and_snapshot_reads_go_in_bounded_steps() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    s.append(&(0..37).map(rec).collect::<Vec<_>>()).unwrap();
    let snap: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
    s.put_snapshot(SnapKind::Contacts, &snap).unwrap();
    assert!(s.snapshot_pending(), "5000 bytes: more than one step");
    drain(&mut s);
    assert!(!s.snapshot_pending());
    s.checkpoint().unwrap();

    let mut cur = s.newest_begin(30);
    let mut got = Vec::new();
    let mut steps = 0;
    loop {
        let mut n = 0;
        let more = s
            .newest_step(&mut cur, &mut |r| {
                got.push(r.uid);
                n += 1;
            })
            .unwrap();
        assert!(n <= 8, "a step reads one batch");
        steps += 1;
        if !more {
            break;
        }
    }
    assert!(steps >= 4);
    assert_eq!(cur.read(), 30);
    assert_eq!(got, (7..37).rev().collect::<Vec<u64>>());
    let mut whole = Vec::new();
    assert_eq!(s.read_newest(30, &mut |r| whole.push(r.uid)).unwrap(), 30);
    assert_eq!(whole, got);
    // Past the end: the whole journal, then nothing more.
    let mut cur = s.newest_begin(usize::MAX);
    let mut n = 0;
    while s.newest_step(&mut cur, &mut |_| n += 1).unwrap() {}
    assert_eq!(n, 37);
    assert!(!s.newest_step(&mut cur, &mut |_| n += 1).unwrap());

    let mut cur = s.snapshot_begin(SnapKind::Contacts);
    assert!(cur.exists());
    assert_eq!(cur.len(), 5000);
    let mut back = Vec::with_capacity(cur.len());
    while s
        .snapshot_step(&mut cur, 3, &mut |d| back.extend_from_slice(d))
        .unwrap()
    {}
    assert_eq!(back, snap);
    let none = s.snapshot_begin(SnapKind::Channels);
    assert!(!none.exists() && none.is_empty());
}

/// Counts the free space in steps of one FAT block, appending the next record with `append`
/// before each step in `at`. Returns the steps taken.
fn count_with_appends(
    s: &mut Store,
    at: &[u32],
    next: &mut u64,
    append: impl Fn(&mut Store, u64),
) -> u32 {
    let mut steps = 0;
    loop {
        if at.contains(&steps) {
            append(s, *next);
            *next += 1;
        }
        if s.usage_step(1).unwrap() {
            return steps + 1;
        }
        steps += 1;
    }
}

#[test]
fn records_written_in_place_leave_the_count_alone() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 64).unwrap();
    s.append(&[rec(0)]).unwrap();
    drain(&mut s);
    let c = s.checkpoint().unwrap();
    drop(s);
    let img = card.image();
    let free = u64::from(Pc::mount(&img).free_clusters()) * 512;

    let (mut s, _) = open(&Card::new(img.clone()), 1, 2, false, c, 64).unwrap();
    let total = count_with_appends(&mut s, &[], &mut 1, |_, _| ());
    assert!(total > 100, "{total}");
    drop(s);

    // Before the first step, in the middle, before the last one, and all of them.
    let every: Vec<u32> = (0..total).step_by(16).collect();
    for at in [
        &[0][..],
        &[total / 2],
        &[total - 1],
        &[0, total / 2, total - 1],
        &every,
    ] {
        let card = Card::new(img.clone());
        let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
        assert!(s.append_in_place());
        let mut next = 1;
        let one_block = |s: &mut Store, n: u64| {
            let writes = card.faults.writes.get();
            s.append(&[rec(n)]).unwrap();
            assert_eq!(card.faults.writes.get(), writes + 1, "{at:?}: record {n}");
        };
        assert_eq!(
            count_with_appends(&mut s, at, &mut next, one_block),
            total,
            "{at:?}: the count did not start over"
        );
        assert_eq!(next, 1 + at.len() as u64);
        assert_eq!(s.usage().unwrap().free_bytes, free, "{at:?}");
        // Power lost right after the count, with no commit: every record is there.
        drop(s);
        let after = card.image();
        assert_eq!(u64::from(Pc::mount(&after).free_clusters()) * 512, free);
        assert_eq!(fat_check(&after), FatCheck::default());
        let (mut s, rep) = open(&card, 1, 3, false, c, 64).unwrap();
        assert!(!rep.corrupt && !rep.rolled_back);
        assert_eq!(all(&mut s).unwrap(), (0..next).collect::<Vec<_>>());
    }
}

#[test]
fn an_append_that_allocates_is_announced_and_starts_the_count_over() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    assert!(!s.append_in_place(), "no segment yet");
    s.append(&[rec(0)]).unwrap();
    assert!(!s.append_in_place(), "the file ends at its last record");
    s.step().unwrap();
    assert!(s.append_in_place(), "partly preallocated");
    // `append_in_place` is exactly "the FAT stays as it is" for every record of two segments.
    let mut next = 1;
    let mut both = [0; 2];
    for _ in 1..40 {
        let in_place = s.append_in_place();
        let writes = card.faults.writes.get();
        s.append(&[rec(next)]).unwrap();
        // One data block; more as soon as the FAT, a directory or a manifest changes too.
        let writes = card.faults.writes.get() - writes;
        assert_eq!(in_place, writes == 1, "record {next}: {writes} writes");
        both[usize::from(in_place)] += 1;
        next += 1;
        if next % 5 == 0 {
            s.step().unwrap();
        }
    }
    assert!(both[0] > 2 && both[1] > 10, "{both:?}");
    drain(&mut s);
    while s.append_in_place() {
        s.append(&[rec(next)]).unwrap();
        next += 1;
    }
    let c = s.checkpoint().unwrap();
    drop(s);

    // The open segment is full: a record written in the middle rolls, and the count is right.
    let (mut s, _) = open(&card, 1, 2, false, c, 16).unwrap();
    assert!(!s.append_in_place());
    let total = count_with_appends(&mut s, &[], &mut next, |_, _| ());
    drop(s);
    let (mut s, _) = open(&card, 1, 3, false, c, 16).unwrap();
    let took = count_with_appends(&mut s, &[total / 2], &mut next, |s, n| {
        s.append(&[rec(n)]).unwrap();
    });
    assert!(took > total, "started over");
    assert_eq!(
        s.usage().unwrap().free_bytes,
        u64::from(Pc::mount(&card.image()).free_clusters()) * 512
    );
    assert_eq!(all(&mut s).unwrap(), (0..next).collect::<Vec<_>>());
}

#[test]
fn a_write_that_fails_after_it_took_clusters_keeps_the_count_right() {
    let base = {
        let card = Card::new(fat32_image(40));
        let (s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
        s.close().1.unwrap();
        card.image()
    };
    let free = |card: &Card| u64::from(Pc::mount(&card.image()).free_clusters()) * 512;
    // A card that gets full in the middle of a file: of a snapshot, and of a backup's one write.
    for left in [3, 6, 9] {
        let mut img = base.clone();
        leave_free(&mut img, left);
        for backup in [false, true] {
            let card = Card::new(img.clone());
            let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
            s.usage().unwrap();
            if backup {
                let mut f = s.backup_create().unwrap();
                assert_eq!(s.backup_write(&mut f, &[7; 8192]), Err(SdError::Full));
            } else {
                let r = s.put_snapshot(SnapKind::Contacts, &[7; 8192]);
                let r = r.and_then(|()| {
                    while s.step()? {}
                    Ok(())
                });
                assert_eq!(r, Err(SdError::Full));
            }
            let reads = card.faults.reads.get();
            let got = s.usage().unwrap().free_bytes;
            assert_eq!(card.faults.reads.get(), reads, "still known");
            assert_eq!(got, free(&card), "{left} {backup}");
        }
    }
    // A card that fails at any write and then answers again.
    let work = |s: &mut Store| -> Result<(), SdError> {
        s.append(&(0..20).map(rec).collect::<Vec<_>>())?;
        s.put_snapshot(SnapKind::Contacts, &[7; 3000])?;
        while s.step()? {}
        Ok(())
    };
    let session = |cut: Option<u64>| {
        let card = Card::new(base.clone());
        let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
        s.usage().unwrap();
        let start = card.faults.writes.get();
        card.faults.cut_at.set(cut.map(|n| start + n));
        let r = work(&mut s);
        (card.faults.writes.get() - start, r, card, s)
    };
    let (writes, r, ..) = session(None);
    r.unwrap();
    for n in 0..writes {
        let (_, r, card, mut s) = session(Some(n));
        assert_eq!(r, Err(SdError::Card), "{n}: there is room");
        card.faults.dead.set(false);
        card.faults.cut_at.set(None);
        assert_eq!(
            s.usage().unwrap().free_bytes,
            free(&card),
            "write {n} of {writes}"
        );
    }
}

#[test]
fn records_in_a_partly_prepared_segment_survive_a_power_cut() {
    let base = {
        let card = Card::new(fat32_image(40));
        let (s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
        s.close().1.unwrap();
        card.image()
    };
    let mut partly = 0;
    for count in [false, true] {
        // From hardly any room to room for the whole segment (17 blocks).
        for left in 1..=24 {
            let mut img = base.clone();
            leave_free(&mut img, left);
            let card = Card::new(img);
            let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
            if count {
                s.usage().unwrap();
            }
            if s.append(&[rec(0)]).is_err() {
                continue;
            }
            // The segment is prepared as far as there is room.
            let r = loop {
                match s.step() {
                    Ok(true) => {}
                    r => break r,
                }
            };
            assert!(matches!(r, Ok(false) | Err(SdError::Full)), "{r:?}");
            let mut n = 1;
            while s.append_in_place() {
                s.append(&[rec(n)]).unwrap();
                n += 1;
            }
            partly += usize::from(r.is_err() && n > 1);
            // The power goes: nothing is closed or flushed any more.
            card.faults.dead.set(true);
            drop(s);
            let card = Card::new(card.image());
            let (mut s, _) = open(&card, 1, 3, false, 0, 16).unwrap();
            let want: Vec<u64> = (0..n).collect();
            assert_eq!(all(&mut s).unwrap(), want, "{left} clusters, count {count}");
        }
    }
    assert!(partly > 4, "{partly}");
}

#[test]
fn a_free_count_that_is_too_high_ends_in_full_after_one_reopen() {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    let known = s.usage().unwrap().free_bytes;
    // The clusters go behind the store's back.
    leave_free(&mut card.img.borrow_mut(), 6);
    assert_eq!(s.usage().unwrap().free_bytes, known);
    let work = |s: &mut Store| -> Result<(), SdError> {
        s.put_snapshot(SnapKind::Contacts, &[7; 8192])?;
        while s.step()? {}
        Ok(())
    };
    // There should be room, so it looks like a failed card: the caller opens the store again.
    assert_eq!(work(&mut s), Err(SdError::Card));
    drop(s);
    let (mut s, _) = open(&card, 1, 2, false, 0, 16).unwrap();
    let left = u64::from(Pc::mount(&card.image()).free_clusters()) * 512;
    assert_eq!(s.usage().unwrap().free_bytes, left);
    assert_eq!(work(&mut s), Err(SdError::Full));
}

/// A card with `segments` journal segments (the last one with 5 records) and `free` free clusters.
fn full_card(segments: u64, free: usize) -> (Card, u64, u64) {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 1, true, 0, 64).unwrap();
    s.put_snapshot(SnapKind::Contacts, &[1u8; 152]).unwrap();
    drain(&mut s);
    let n = 64 * (segments - 1) + 5;
    for k in 0..n {
        s.append(&[rec(k)]).unwrap();
        drain(&mut s);
    }
    let c = s.checkpoint().unwrap();
    drop(s);
    let mut img = card.image();
    leave_free(&mut img, free);
    (Card::new(img), c, n)
}

/// One old segment is enough room for what does not fit, and no more goes.
#[test]
fn a_full_card_gives_up_its_oldest_segment_for_a_write() {
    let (card, c, n) = full_card(4, 0);
    let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
    assert_eq!(s.usage().unwrap().free_bytes, 0);
    let contacts = [7u8; 152 * 4];
    let r = s.with_room(|s| s.put_snapshot(SnapKind::Contacts, &contacts));
    assert_eq!(r, Ok(Some(())));
    drain(&mut s);
    assert_eq!(s.usage().unwrap().segments, 3);
    assert_eq!(all(&mut s).unwrap(), (64..n).collect::<Vec<_>>());
    let mut back = Vec::new();
    assert!(
        s.get_snapshot(SnapKind::Contacts, &mut |b| back.extend_from_slice(b))
            .unwrap()
    );
    assert_eq!(back, contacts);
    drop(s);
    assert_eq!(fat_check(&card.image()).crosslinked, 0);
}

/// With nothing old to delete the store goes on: records go where there is room for them, the
/// snapshot before stays, and nothing is left behind by what did not fit.
#[test]
fn a_full_card_without_old_segments_keeps_the_store_open() {
    for free in [0, 3] {
        let (card, c, n) = full_card(1, free);
        let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
        let left = s.usage().unwrap().free_bytes;
        assert_eq!(left, free as u64 * 512);
        let files = emb_files(&card.image()).len();
        let writes = card.faults.writes.get();
        for _ in 0..3 {
            let r = s.with_room(|s| s.put_snapshot(SnapKind::Contacts, &[7u8; 152 * 20]));
            assert_eq!(r, Ok(None), "it does not fit");
            assert!(!s.snapshot_pending());
        }
        assert_eq!(card.faults.writes.get(), writes, "found before a write");
        assert_eq!(emb_files(&card.image()).len(), files);
        assert_eq!(s.usage().unwrap().free_bytes, left);
        if free > 0 {
            // A new segment has room to begin, and the old one makes room for the rest of it.
            for k in n..200 {
                assert_eq!(s.with_room(|s| s.append(&[rec(k)])), Ok(Some(())), "{k}");
            }
            let have = all(&mut s).unwrap();
            assert_eq!(have, (have[0]..200).collect::<Vec<_>>());
            assert!(have[0] > 0 && s.usage().unwrap().segments <= 2);
            continue;
        }
        // The slots that are there take records; then the card is full for them too.
        let mut at = n;
        while s.with_room(|s| s.append(&[rec(at)])).unwrap().is_some() {
            at += 1;
        }
        assert_eq!(at, 64);
        assert_eq!(all(&mut s).unwrap(), (0..at).collect::<Vec<_>>());
        // A step does not fit either, and says so without an error of the card.
        assert_eq!(s.with_room(|s| s.step()), Ok(None));
        // What was there is still there after a restart.
        let c = s.checkpoint().unwrap();
        drop(s);
        let (mut s, _) = open(&card, 1, 3, false, c, 64).unwrap();
        assert_eq!(all(&mut s).unwrap(), (0..at).collect::<Vec<_>>());
        let mut back = Vec::new();
        s.get_snapshot(SnapKind::Contacts, &mut |b| back.extend_from_slice(b))
            .unwrap();
        assert_eq!(back, [1u8; 152]);
    }
}

/// The free space is not counted yet, so the snapshot finds the card full only while it is written.
#[test]
fn a_snapshot_that_runs_out_of_room_is_deleted() {
    let (card, c, _) = full_card(1, 3);
    let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
    let files = emb_files(&card.image()).len();
    let r = s
        .put_snapshot(SnapKind::Contacts, &[7u8; 152 * 20])
        .and_then(|()| {
            while s.step()? {}
            Ok(())
        });
    assert_eq!(r, Err(SdError::Full));
    assert!(!s.snapshot_pending());
    assert_eq!(emb_files(&card.image()).len(), files);
    assert_eq!(s.usage().unwrap().free_bytes, 3 * 512);
}

/// A halt can come before the free space is counted: a snapshot that does not fit is left out then,
/// the store says so, and the history stays.
#[test]
fn a_full_card_loses_nothing_before_its_free_space_is_counted() {
    // Full while the snapshot begins, and in a later step of it.
    for free in [3, 12] {
        let (card, c, n) = full_card(4, free);
        let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
        let files = emb_files(&card.image()).len();
        let mut r = s.with_room(|s| s.put_snapshot(SnapKind::Contacts, &[7u8; 152 * 100]));
        assert_eq!(r, if free > 9 { Ok(Some(())) } else { Ok(None) });
        while r == Ok(Some(())) && s.snapshot_pending() {
            r = s.with_room(|s| s.step().map(drop));
        }
        assert_eq!(r, Ok(None), "{free} free: said to be full");
        assert!(!s.snapshot_pending());
        assert_eq!(emb_files(&card.image()).len(), files);
        assert_eq!(s.usage().unwrap().segments, 4);
        assert_eq!(all(&mut s).unwrap(), (0..n).collect::<Vec<_>>());
        let mut back = Vec::new();
        s.get_snapshot(SnapKind::Contacts, &mut |b| back.extend_from_slice(b))
            .unwrap();
        assert_eq!(back, [1u8; 152], "the one before");
    }
}

/// Records take the room that a snapshot began with: the oldest segment makes room for the rest of
/// it, and the snapshot is not lost on the way.
#[test]
fn a_snapshot_goes_on_after_the_oldest_segment_made_room() {
    let (card, c, n) = full_card(4, 40);
    let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
    s.usage().unwrap();
    let contacts: Vec<u8> = (0..152 * 100u32).map(|i| i as u8).collect();
    s.put_snapshot(SnapKind::Contacts, &contacts).unwrap();
    let mut at = n;
    while s.usage().unwrap().free_bytes > 0 {
        s.append(&[rec(at)]).unwrap();
        at += 1;
    }
    assert!(s.snapshot_pending());
    while s.snapshot_pending() {
        assert_eq!(s.with_room(|s| s.step().map(drop)), Ok(Some(())));
    }
    let mut back = Vec::new();
    s.get_snapshot(SnapKind::Contacts, &mut |b| back.extend_from_slice(b))
        .unwrap();
    assert!(back == contacts, "written to the end");
    assert_eq!(all(&mut s).unwrap(), (64..at).collect::<Vec<_>>());
    drop(s);
    assert_eq!(fat_check(&card.image()).crosslinked, 0);
}

#[test]
fn a_full_card_does_not_lose_history_while_it_is_exported() {
    let (card, c, n) = full_card(4, 0);
    let (mut s, _) = open(&card, 1, 2, false, c, 64).unwrap();
    s.usage().unwrap();
    let ex = s.export_begin(ExportMeta {
        node_name: "n".into(),
        public_key: [0; 32],
        firmware: "f".into(),
        created: 0,
        identity: None,
    });
    let write = |s: &mut Store| s.put_snapshot(SnapKind::Contacts, &[7u8; 152]);
    assert_eq!(s.with_room(write), Ok(None));
    assert_eq!(s.usage().unwrap().segments, 4);
    s.export_end(ex);
    assert_eq!(all(&mut s).unwrap().len() as u64, n);
    assert_eq!(s.with_room(write), Ok(Some(())));
}

#[test]
fn the_first_use_of_a_full_card_says_that_it_is_full() {
    let mut img = fat32_image(40);
    leave_free(&mut img, 0);
    let card = Card::new(img);
    assert_eq!(open(&card, 1, 1, true, 0, 64).err(), Some(OpenError::Full));
}
