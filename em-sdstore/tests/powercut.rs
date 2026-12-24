//! Power cuts: a scripted session is cut off (or its write torn in half) at every write
//! number N. Recovery must never panic, never report a rollback for a counter the card
//! acknowledged, and always yield a prefix of the appended records that holds every
//! acknowledged one; the FAT must never be cross-linked or lose file data.

mod common;

use common::*;
use em_sdstore::{SdError, SnapKind};

const SLOTS: u16 = 8;

#[derive(Default, Debug)]
struct Acked {
    records: u64,
    counter: u64,
    snapshots: Vec<Vec<u8>>,
}

fn snap(v: u8) -> Vec<u8> {
    vec![v; 600 + usize::from(v) * 10]
}

/// The scripted session. Stops at the first error (the card is gone).
fn session(card: &Card, acked: &mut Acked) -> Result<(), SdError> {
    let (mut s, _) = open(card, 1, 11, true, 0, SLOTS).map_err(|_| SdError::Card)?;
    let mut next = 0u64;
    for round in 0..12u8 {
        let recs: Vec<_> = (next..next + 3).map(rec).collect();
        s.append(&recs)?;
        next += 3;
        acked.records = next;
        if round % 3 == 1 {
            s.put_snapshot(SnapKind::Contacts, &snap(round))?;
        }
        while s.step()? {}
        if round % 3 == 1 {
            acked.snapshots.push(snap(round));
        }
        if round % 2 == 1 {
            acked.counter = s.checkpoint()?;
        }
        if round == 7 {
            let mut f = s.backup_create()?;
            s.backup_write(&mut f, &[0x33; 1500])?;
            s.backup_close(f)?;
        }
    }
    acked.counter = s.checkpoint()?;
    Ok(())
}

fn writes_of_full_session(base: &Image) -> u64 {
    let card = Card::new(base.clone());
    let mut acked = Acked::default();
    session(&card, &mut acked).unwrap();
    assert_eq!(acked.records, 36);
    card.faults.writes.get()
}

/// A card with a store of three records and room for more in the open segment, and its counter.
fn count_base() -> (Image, u64) {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 11, true, 0, SLOTS).unwrap();
    s.append(&[rec(0), rec(1), rec(2)]).unwrap();
    while s.step().unwrap() {}
    let c = s.checkpoint().unwrap();
    drop(s);
    (card.image(), c)
}

/// Opens the card of [`count_base`] and appends a record before every step of the free-space
/// count: in place until the segment is full, then one that rolls to a new segment, then more
/// into that one's preallocated slots. Returns how many were in place and how many not.
fn count_session(card: &Card, counter: u64, acked: &mut Acked) -> Result<(u32, u32), SdError> {
    (acked.records, acked.counter) = (3, counter);
    let (mut s, _) = open(card, 1, 12, false, counter, SLOTS).map_err(|_| SdError::Card)?;
    let (mut in_place, mut others) = (0, 0);
    while !s.usage_step(16)? {
        if acked.records == 13 {
            continue;
        }
        if s.append_in_place() {
            in_place += 1;
        } else {
            others += 1;
        }
        s.append(&[rec(acked.records)])?;
        acked.records += 1;
        if others == 1 {
            while s.step()? {}
        }
    }
    let free = u64::from(Pc::mount(&card.image()).free_clusters()) * 512;
    assert_eq!(s.usage()?.free_bytes, free);
    acked.counter = s.checkpoint()?;
    Ok((in_place, others))
}

fn check_recovery(
    base: &Image,
    cut_at: u64,
    tear: bool,
    session: impl Fn(&Card, &mut Acked) -> Result<(), SdError>,
) {
    let card = Card::new(base.clone());
    card.faults.cut_at.set(Some(cut_at));
    card.faults.tear.set(tear);
    let mut acked = Acked::default();
    let _ = session(&card, &mut acked);

    // Power back.
    let card = Card::new(card.image());
    let ctx = format!("cut at write {cut_at} tear {tear} acked {acked:?}");
    let (mut s, rep) = open(&card, 1, 12, true, acked.counter, SLOTS)
        .unwrap_or_else(|e| panic!("{ctx}: open {e:?}"));
    assert!(!rep.rolled_back, "{ctx}: {rep:?}");
    assert!(!rep.corrupt, "{ctx}: {rep:?}");
    let got = all(&mut s).unwrap_or_else(|e| panic!("{ctx}: read {e:?}"));
    let n = got.len() as u64;
    assert_eq!(got, (0..n).collect::<Vec<_>>(), "{ctx}: not a prefix");
    assert!(n >= acked.records, "{ctx}: lost acknowledged records ({n})");
    let mut snapv = Vec::new();
    let has = s
        .get_snapshot(SnapKind::Contacts, &mut |d| snapv.extend_from_slice(d))
        .unwrap_or_else(|e| panic!("{ctx}: snapshot {e:?}"));
    if has {
        assert!(
            (0..12).map(snap).any(|v| v == snapv),
            "{ctx}: unknown snapshot"
        );
        if let Some(last) = acked.snapshots.last() {
            let newest_acked = (0..12).map(snap).position(|v| v == *last).unwrap();
            let got_v = (0..12).map(snap).position(|v| v == snapv).unwrap();
            assert!(
                got_v >= newest_acked,
                "{ctx}: older snapshot than acknowledged"
            );
        }
    } else {
        assert!(
            acked.snapshots.is_empty(),
            "{ctx}: acknowledged snapshot lost"
        );
    }
    // The store keeps working, and so does a count with records written in between.
    let mut n = n;
    while !s.usage_step(64).unwrap() {
        if s.append_in_place() {
            s.append(&[rec(n)]).unwrap();
            n += 1;
        }
    }
    s.append(&(n..n + 4).map(rec).collect::<Vec<_>>()).unwrap();
    while s.step().unwrap() {}
    s.checkpoint().unwrap();
    assert_eq!(
        all(&mut s).unwrap(),
        (0..n + 4).collect::<Vec<_>>(),
        "{ctx}"
    );
    let free = s.usage().unwrap().free_bytes;
    drop(s);
    let img = card.image();
    // Never more than there is. It may be a few clusters less: a cut between a cluster's
    // allocation and the new size leaves the chain longer than the size, and the store charges
    // that cluster again when the file grows into it (at most one write unit; the next open
    // counts afresh).
    let real = u64::from(Pc::mount(&img).free_clusters()) * 512;
    assert!(
        free <= real && real - free <= 8 * 512,
        "{ctx}: {free} of {real} bytes free"
    );
    let fc = fat_check(&img);
    assert_eq!((fc.crosslinked, fc.short_chains), (0, 0), "{ctx}: {fc:?}");
    if cut_at.is_multiple_of(97) {
        let pc = Pc::mount(&img);
        assert!(pc.list("EMBER").iter().any(|e| e.0 == "README.TXT") || cut_at < 10);
    }
}

#[test]
fn every_cut_point_recovers_a_prefix() {
    let base = fat32_image(40);
    let total = writes_of_full_session(&base);
    assert!(total > 200, "{total}");
    for n in 0..=total {
        check_recovery(&base, n, false, session);
    }
}

#[test]
fn every_torn_write_recovers_a_prefix() {
    let base = fat32_image(40);
    let total = writes_of_full_session(&base);
    for n in 0..=total {
        check_recovery(&base, n, true, session);
    }
}

#[test]
fn cuts_between_and_in_appends_during_a_free_space_count_recover() {
    let (base, counter) = count_base();
    let card = Card::new(base.clone());
    let mut acked = Acked::default();
    let (in_place, others) = count_session(&card, counter, &mut acked).unwrap();
    assert!(in_place >= 8 && others >= 1, "{in_place} {others}");
    assert_eq!(acked.records, 13);
    let total = card.faults.writes.get();
    assert!(total > u64::from(in_place + others), "{total}");
    for tear in [false, true] {
        for n in 0..=total {
            check_recovery(&base, n, tear, |c, a| {
                count_session(c, counter, a).map(drop)
            });
        }
    }
}
