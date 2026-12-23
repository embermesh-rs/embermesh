//! Listing a folder of the card: what is shown and in which order, the limits, and hostile cards,
//! on which no step may read more than its share and nothing is ever written.

mod common;

use common::*;
use em_sdstore::SdError;
use em_sdstore::browse::*;
use fatfs::FatType;

/// What a step may read: 8 directory and 8 FAT blocks.
const BROWSE_READS: u64 = 16;
/// The start of the chains the tests make by hand: free on every test card.
const FAR: u32 = 30_000;

fn store(img: &Image) -> (Card, Store) {
    let card = Card::new(img.clone());
    let (s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    (card, s)
}

/// Lists `f`; every step is measured, and none may write.
fn list(card: &Card, s: &mut Store, f: Folder) -> Result<DirList, SdError> {
    let mut m = Meter::default();
    let mut c = s.browse_begin(f);
    let r = loop {
        match m.step(card, || s.browse_step(&mut c)) {
            Ok(None) => {}
            Ok(Some(l)) => break Ok(l),
            Err(e) => break Err(e),
        }
    };
    assert!(m.reads <= BROWSE_READS, "{} reads in a step", m.reads);
    assert_eq!(m.writes, 0);
    // 128 directory blocks, and a link for each at the most.
    assert!(m.steps <= 33, "{} steps", m.steps);
    r
}

fn text(r: &DirRow) -> String {
    let n = r.name.iter().position(|&b| b == 0).unwrap_or(12);
    assert!(r.name[n..].iter().all(|&b| b == 0));
    String::from_utf8(r.name[..n].to_vec()).unwrap()
}

fn names(l: &DirList) -> Vec<String> {
    l.rows.iter().map(text).collect()
}

fn cluster(l: &DirList, name: &str) -> Folder {
    match l.rows.iter().find(|r| text(r) == name).unwrap().kind {
        DirKind::Folder(c) => Folder::At(c),
        k => panic!("{name}: {k:?}"),
    }
}

/// A card with a folder `D` that holds these entries, and its start.
fn dir_with(raw: &[[u8; 32]]) -> (Image, Folder) {
    let mut img = fat32_image(40);
    let n = (raw.len() as u32 * 32 + 1).div_ceil(512);
    let chain: Vec<u32> = (FAR..FAR + n).collect();
    put_chain(&mut img, &chain, raw.as_flattened());
    (img, Folder::At(FAR))
}

fn numbered(i: usize) -> [u8; 11] {
    let mut n = [b' '; 11];
    n[..6].copy_from_slice(format!("F{i:05}").as_bytes());
    n
}

#[test]
fn folders_are_listed_on_every_kind_of_card() {
    for (kind, size, mib) in [
        (FatType::Fat32, 512, 40),
        (FatType::Fat32, 1024, 80),
        (FatType::Fat16, 1024, 40),
        (FatType::Fat16, 8192, 40),
    ] {
        let mut img = fat_image(mib, kind, size);
        let files = [
            ("ZED.TXT", vec![1; 700]),
            ("README", vec![]),
            ("APPS/SNAKE/MAIN.LUA", vec![2; 5000]),
            ("APPS/SNAKE/ART/", vec![]),
            ("APPS/NOTE.TXT", vec![3; 10]),
            ("EMPTY/", vec![]),
        ];
        put_files(&mut img, &files);
        let (card, mut s) = store(&img);
        let before = card.image();

        let root = list(&card, &mut s, Folder::Root).unwrap();
        assert_eq!(
            names(&root),
            ["APPS", "EMBER", "EMPTY", "README", "ZED.TXT"]
        );
        assert!(!root.more);
        assert_eq!(root.rows[3].kind, DirKind::File { bytes: 0 });
        assert_eq!(root.rows[4].kind, DirKind::File { bytes: 700 });
        assert!(root.rows.iter().all(|r| !r.hidden));

        let apps = list(&card, &mut s, cluster(&root, "APPS")).unwrap();
        assert_eq!(names(&apps), ["SNAKE", "NOTE.TXT"]);
        let snake = list(&card, &mut s, cluster(&apps, "SNAKE")).unwrap();
        assert_eq!(names(&snake), ["ART", "MAIN.LUA"]);
        assert_eq!(snake.rows[1].kind, DirKind::File { bytes: 5000 });
        let empty = list(&card, &mut s, cluster(&root, "EMPTY"));
        assert_eq!(empty, Ok(DirList::default()));
        assert_eq!(card.image(), before);
    }
}

#[test]
fn odd_entries_are_shown_safely_or_passed_over() {
    let raw = [
        raw_entry(b".          ", 0x10, FAR, 0),
        raw_entry(b"..         ", 0x10, 0, 0),
        raw_entry(b"LABEL      ", 0x08, 0, 0),
        raw_entry(b"AMAIN.L\0U\0A", 0x0F, 5, 3), // a part of a long name
        raw_entry(b"\xE5ONE    TXT", 0x20, 5, 3),
        raw_entry(b"UTILIT~1LUA", 0x20, 5, 3),
        raw_entry(b"HIDDEN  TXT", 0x22, 5, 4),
        raw_entry(b"SYSTEM     ", 0x14, 5, 0),
        raw_entry(b"\x05\x1b[2J\n\x80\xFFA\0B", 0x20, 5, 6),
        raw_entry(b"A B     C D", 0x20, 5, u32::MAX),
        raw_entry(b"        TXT", 0x20, 5, 8),
        raw_entry(b"           ", 0x20, 5, 9),
        raw_entry(b"\0FTER   END", 0x20, 5, 9),
        raw_entry(b"UNSEEN     ", 0x20, 5, 9),
    ];
    let (img, f) = dir_with(&raw);
    let (card, mut s) = store(&img);
    let l = list(&card, &mut s, f).unwrap();
    let want = [
        ("SYSTEM", true),
        (".TXT", false),
        ("?", false),
        ("??[2J???.A?B", false),
        ("A B.C D", false),
        ("HIDDEN.TXT", true),
        ("UTILIT~1.LUA", false),
    ];
    let got: Vec<_> = l.rows.iter().map(|r| (text(r), r.hidden)).collect();
    assert_eq!(got, want.map(|(n, h)| (n.to_string(), h)));
    assert_eq!(l.rows[4].kind, DirKind::File { bytes: u32::MAX });
    assert!(!l.more);
}

#[test]
fn the_rows_and_blocks_are_limited() {
    for n in [199, 200, 201, 5000] {
        let raw: Vec<_> = (0..n)
            .rev()
            .map(|i| raw_entry(&numbered(i), 0x20, 0, 0))
            .collect();
        let (img, f) = dir_with(&raw);
        let (card, mut s) = store(&img);
        let l = list(&card, &mut s, f).unwrap();
        assert_eq!((l.rows.len(), l.more), (n.min(BROWSE_ROWS_MAX), n > 200));
        assert!(l.rows.is_sorted_by_key(|r| r.name));
    }
    // 128 blocks are looked at, whatever is in them.
    let gone = raw_entry(b"\xE5          ", 0x20, 0, 0);
    for (n, more) in [(128 * 16 - 1, false), (128 * 16, true)] {
        let (img, f) = dir_with(&vec![gone; n]);
        let (card, mut s) = store(&img);
        let l = list(&card, &mut s, f).unwrap();
        assert_eq!((l.rows.len(), l.more), (0, more), "{n}");
    }
}

#[test]
fn damaged_folders_end_in_an_error_and_the_store_goes_on() {
    let (img, f) = dir_with(&[raw_entry(b"A          ", 0x20, 0, 0); 16]);
    // Linked to itself: it is read until the rows are full.
    let mut looped = img.clone();
    set_fat(&mut looped, FAR, FAR);
    let (card, mut s) = store(&looped);
    let l = list(&card, &mut s, f).unwrap();
    assert_eq!((l.rows.len(), l.more), (BROWSE_ROWS_MAX, true));

    // A link to nothing, or out of the volume.
    for link in [0, 0x0FFF_FFF0, 0x0FFF_FFF7] {
        let mut bad = img.clone();
        set_fat(&mut bad, FAR, link);
        let (card, mut s) = store(&bad);
        assert_eq!(list(&card, &mut s, f), Err(SdError::Fs), "{link:#x}");
    }

    // A folder that starts nowhere; nothing is read for it.
    let end = layout(&img).clusters + 2;
    let (card, mut s) = store(&img);
    for c in [0, 1, end, 0x0FFF_FFFF, u32::MAX] {
        let reads = card.faults.reads.get();
        assert_eq!(list(&card, &mut s, Folder::At(c)), Err(SdError::Fs));
        assert_eq!(card.faults.reads.get(), reads);
    }
    // The last cluster is in the volume.
    assert!(list(&card, &mut s, Folder::At(end - 1)).is_ok());
    // The store still works.
    s.append(&[rec(1)]).unwrap();
    s.checkpoint().unwrap();
    assert_eq!(all(&mut s).unwrap(), [1]);
}

#[test]
fn a_folder_of_scattered_clusters_is_listed_in_bounded_steps() {
    let mut img = fat32_image(40);
    // The FAT entries are in two far blocks in turns, so every link is a card read.
    let chain: Vec<u32> = (0..128).map(|i| FAR + i + (i % 2) * 8192).collect();
    let gone = [raw_entry(b"\xE5          ", 0x20, 0, 0); 16];
    put_chain(&mut img, &chain, &gone.as_flattened().repeat(128));
    let (card, mut s) = store(&img);
    let l = list(&card, &mut s, Folder::At(FAR)).unwrap();
    assert_eq!(l, DirList::default());
}

#[test]
fn a_card_error_at_any_read_is_a_card_error() {
    let raw: Vec<_> = (0..199)
        .map(|i| raw_entry(&numbered(i), 0x20, 0, 0))
        .collect();
    let (img, f) = dir_with(&raw);
    let (card, mut s) = store(&img);
    let start = card.faults.reads.get();
    list(&card, &mut s, f).unwrap();
    let total = card.faults.reads.get();
    assert!(total > start + 12);
    for n in start..total {
        let (card, mut s) = store(&img);
        card.faults.fail_read.set(Some(n));
        assert_eq!(list(&card, &mut s, f), Err(SdError::Card), "{n}");
    }
}

#[test]
fn records_written_between_the_steps_do_not_disturb_the_list() {
    let raw: Vec<_> = (0..190)
        .map(|i| raw_entry(&numbered(i), 0x20, 0, 0))
        .collect();
    let (img, f) = dir_with(&raw);
    let (_, mut s) = store(&img);
    let mut c = s.browse_begin(f);
    let mut n = 0;
    let l = loop {
        if let Some(l) = s.browse_step(&mut c).unwrap() {
            break l;
        }
        n += 1;
        s.append(&[rec(n)]).unwrap();
    };
    assert_eq!(l.rows.len(), 190);
    // The list is handed out once.
    assert_eq!(s.browse_step(&mut c), Ok(Some(DirList::default())));
    assert_eq!(all(&mut s).unwrap(), (1..=n).collect::<Vec<_>>());
}

#[test]
fn random_damage_never_panics_or_stretches_a_step() {
    use rand_core::Rng;
    let mut img = fat32_image(40);
    put_files(&mut img, &[("D/E/A.TXT", b"x"), ("D/B.TXT", b"y")]);
    let (card, s) = store(&img);
    drop(s);
    let base = card.image();
    let l = layout(&base);
    let first = |n: &[u8; 11]| entry_cluster(&base, entries(&base, n)[0]);
    let (d, e) = (first(b"D          "), first(b"E          "));
    let targets = [l.fat_start, block_of(&base, d), block_of(&base, e)];
    let mut rng = TestRng(78);
    for _ in 0..2000 {
        let (card, mut s) = store(&base);
        for _ in 0..=rng.next_u32() % 6 {
            let blk = targets[rng.next_u32() as usize % targets.len()];
            let at = (rng.next_u32() % 256) as usize;
            let v = [0, 1, 0x10, 0xE5, 0xFF, rng.next_u32() as u8][rng.next_u32() as usize % 6];
            patch(&mut card.img.borrow_mut(), blk, at, &[v]);
        }
        for f in [Folder::Root, Folder::At(d), Folder::At(e)] {
            let Ok(l) = list(&card, &mut s, f) else {
                continue;
            };
            for r in &l.rows {
                assert!(text(r).bytes().all(|b| b == b' ' || b.is_ascii_graphic()));
                if let DirKind::Folder(c) = r.kind {
                    let _ = list(&card, &mut s, Folder::At(c));
                }
            }
        }
    }
}
