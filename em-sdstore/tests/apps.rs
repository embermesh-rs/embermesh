//! Reading apps from the card: what is listed and read, the limits at and past their edges, and
//! hostile cards, on which no step may read more than its share.

mod common;

use common::*;
use em_sdstore::SdError;
use em_sdstore::apps::*;
use fatfs::FatType;

fn id(s: &str) -> [u8; 8] {
    let mut b = [0; 8];
    b[..s.len()].copy_from_slice(s.as_bytes());
    b
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_be_bytes()[0] ^ seed)
        .collect()
}

fn store(img: &Image) -> (Card, Store) {
    let card = Card::new(img.clone());
    let (s, _) = open(&card, 1, 1, true, 0, 16).unwrap();
    (card, s)
}

fn list(card: &Card, s: &mut Store, m: &mut Meter) -> Result<(Vec<DirApp>, bool), SdError> {
    let mut c = s.apps_begin();
    let mut v = Vec::new();
    loop {
        let old = v.len();
        let go = m.step(card, || s.apps_step(&mut c, &mut |a| v.push(a)))?;
        assert!(v.len() <= old + 1, "one app a step");
        if !go {
            return Ok((v, c.more()));
        }
    }
}

type Files = Vec<(String, Vec<u8>)>;

fn load(card: &Card, s: &mut Store, app: &str, m: &mut Meter) -> Result<Files, AppReadErr> {
    let mut c = s.app_begin(id(app))?;
    while m.step(card, || s.app_step(&mut c))? {}
    Ok(SdStore::app_finish(c)
        .into_iter()
        .map(|(n, d)| {
            let len = n.iter().position(|&b| b == 0).unwrap_or(12);
            (String::from_utf8(n[..len].to_vec()).unwrap(), d)
        })
        .collect())
}

type SdStore = em_sdstore::SdStore<Card, TestRng>;

/// Reads `len` bytes of an asset from `offset`.
fn asset(
    card: &Card,
    s: &mut Store,
    c: &mut AssetCursor,
    offset: usize,
    len: usize,
    m: &mut Meter,
) -> Result<Vec<u8>, AppReadErr> {
    let mut out = vec![0; len];
    let mut n = 0;
    while n < len {
        match m.step(card, || s.asset_step(c, (offset + n) as u32, &mut out[n..]))? {
            Some(0) => break,
            Some(k) => {
                assert!(k <= READ_STEP);
                n += k;
            }
            None => {}
        }
    }
    out.truncate(n);
    Ok(out)
}

const CFG_TEXT: &[u8] = b"api=1\nid=SNAKE\nname=Snake\nversion=1.2\n";

#[test]
fn apps_are_listed_and_read_on_every_kind_of_card() {
    for (kind, cluster, mib) in [
        (FatType::Fat32, 512, 40),
        (FatType::Fat32, 1024, 80),
        (FatType::Fat16, 1024, 40),
        (FatType::Fat16, 4096, 40),
        (FatType::Fat16, 8192, 40),
    ] {
        let mut img = fat_image(mib, kind, cluster);
        let sizes = [0usize, 1, 511, 512, 513, 4096, 4097, 40_000];
        let mut files = vec![
            ("APPS/SNAKE/APP.CFG".to_string(), CFG_TEXT.to_vec()),
            ("APPS/SNAKE/MAIN.LUA".to_string(), data(10_000, 1)),
            ("APPS/SNAKE/TILES.BIN".to_string(), data(100_000, 2)),
            ("APPS/SNAKE/README".to_string(), data(5, 3)),
            ("APPS/B/MAIN.LUA".to_string(), data(3, 4)),
            ("APPS/EMPTY/".to_string(), vec![]),
        ];
        for (i, n) in sizes.iter().enumerate() {
            files.push((format!("APPS/SNAKE/MOD_{i}.LUA"), data(*n, i as u8)));
        }
        put_files(&mut img, &files);
        let (card, mut s) = store(&img);
        let mut m = Meter::default();

        let (apps, more) = list(&card, &mut s, &mut m).unwrap();
        assert!(!more);
        let names: Vec<_> = apps.iter().map(|a| a.folder).collect();
        assert_eq!(names, [id("SNAKE"), id("B"), id("EMPTY")]);
        let code = CFG_TEXT.len() + 10_000 + sizes.iter().sum::<usize>();
        assert_eq!(
            apps[0],
            DirApp {
                folder: id("SNAKE"),
                cfg: Some(CFG_TEXT.to_vec()),
                has_main: true,
                code_bytes: code as u32,
                lua_files: 9,
                too_many: false,
            }
        );
        assert_eq!((apps[1].cfg.as_ref(), apps[1].has_main), (None, true));
        assert_eq!((apps[2].lua_files, apps[2].has_main), (0, false));

        let mut got = load(&card, &mut s, "SNAKE", &mut m).unwrap();
        got.sort();
        let mut want: Files = files
            .iter()
            .filter_map(|(p, d)| Some((p.strip_prefix("APPS/SNAKE/")?.to_string(), d.clone())))
            .filter(|(n, _)| n == "APP.CFG" || n.ends_with(".LUA"))
            .collect();
        want.sort();
        assert_eq!(got, want);
        assert_eq!(load(&card, &mut s, "EMPTY", &mut m).unwrap(), vec![]);

        // One cursor, reading on, back, and across the end.
        let tiles = data(100_000, 2);
        let mut c = s.asset_begin(id("SNAKE"), b"TILES.BIN").unwrap();
        for (at, len) in [
            (0, 16_384),
            (16_384, 16_384),
            (99_000, 5000),
            (7, 1),
            (511, 2),
            (50_001, 16_384),
            (100_000, 10),
            (1 << 30, 10),
        ] {
            let want = &tiles[at.min(100_000)..(at + len).min(100_000)];
            let got = asset(&card, &mut s, &mut c, at, len, &mut m).unwrap();
            assert!(got == want, "{kind:?} {cluster}: {at} {len}");
        }
        let mut c = s.asset_begin(id("SNAKE"), b"README").unwrap();
        assert_eq!(asset(&card, &mut s, &mut c, 0, 99, &mut m), Ok(data(5, 3)));

        // Nothing was written, and no handle was left open: the store can still open two folders.
        let mut b = s.backup_create().unwrap();
        s.backup_write(&mut b, &[1; 10]).unwrap();
        s.backup_close(b).unwrap();
        s.close().1.unwrap();
    }
}

#[test]
fn a_card_without_apps_has_none() {
    let (card, mut s) = store(&fat32_image(40));
    let mut m = Meter::default();
    assert_eq!(list(&card, &mut s, &mut m), Ok((vec![], false)));
    assert_eq!(
        load(&card, &mut s, "SNAKE", &mut m),
        Err(AppReadErr::NotFound)
    );
    // A file with that name is no folder.
    let mut img = fat32_image(40);
    put_files(&mut img, &[("APPS", b"x")]);
    let (card, mut s) = store(&img);
    assert_eq!(list(&card, &mut s, &mut m), Ok((vec![], false)));
}

#[test]
fn names_that_are_not_allowed_are_not_found() {
    let mut img = fat32_image(40);
    put_files(
        &mut img,
        &[("APPS/A/MAIN.LUA", b"x"), ("APPS/A/X.BIN", b"y")],
    );
    let (card, mut s) = store(&img);
    for bad in ["", "a", "..", ".", "A/B", "A B", "_A"] {
        assert_eq!(s.app_begin(id(bad)).unwrap_err(), AppReadErr::NotFound);
        assert!(s.asset_begin(id(bad), b"X.BIN").is_err());
    }
    for bad in [&b"MAIN.LUA"[..], b"APP.CFG", b"..", b"x.bin", b"A/X.BIN"] {
        assert_eq!(
            s.asset_begin(id("A"), bad).unwrap_err(),
            AppReadErr::NotFound
        );
    }
    let mut m = Meter::default();
    for (app, name) in [("A", &b"Y.BIN"[..]), ("B", b"X.BIN")] {
        let mut c = s.asset_begin(id(app), name).unwrap();
        for _ in 0..2 {
            // The same error again when it is asked again.
            assert_eq!(
                asset(&card, &mut s, &mut c, 0, 1, &mut m),
                Err(AppReadErr::NotFound)
            );
        }
    }
}

/// The start of the chains the tests make by hand: free on every test card.
const FAR: u32 = 30_000;

/// Replaces the content of the folder `name` by these entries, in clusters from `at` on.
fn raw_dir(img: &mut Image, name: &[u8; 11], at: u32, raw: &[[u8; 32]]) {
    let e = entries(img, name)[0];
    let n = (raw.len() as u32 * 32 + 1).div_ceil(512 * layout(img).spc);
    let chain: Vec<u32> = (at..at + n).collect();
    put_chain(img, &chain, raw.as_flattened());
    set_entry_cluster(img, e, at);
}

/// A card with `APPS/A/`, where `A` holds these entries.
fn app_with(raw: &[[u8; 32]]) -> Image {
    let mut img = fat32_image(40);
    put_files(&mut img, &[("APPS/A/", b"")]);
    raw_dir(&mut img, b"A          ", FAR, raw);
    img
}

#[test]
fn odd_entries_are_passed_over() {
    let mut raw = vec![
        raw_entry(b".          ", 0x10, FAR, 0),
        raw_entry(b"..         ", 0x10, 0, 0),
    ];
    let ok = 20_000;
    raw.extend([
        raw_entry(b"MAIN    LUA", 0x10, ok, 0), // a folder named MAIN.LUA
        raw_entry(b"HIDDEN  LUA", 0x22, ok, 3),
        raw_entry(b"SYSTEM  LUA", 0x24, ok, 3),
        raw_entry(b"LABEL   LUA", 0x08, ok, 3),
        raw_entry(b"UTILIT~1LUA", 0x20, ok, 3),
        raw_entry(b"\x80BC     LUA", 0x20, ok, 3),
        raw_entry(b"\x05BC     LUA", 0x20, ok, 3),
        raw_entry(b"low     LUA", 0x20, ok, 3),
        raw_entry(b"A B     LUA", 0x20, ok, 3),
        raw_entry(b"        LUA", 0x20, ok, 3),
        raw_entry(b"\xE5AIN    LUA", 0x20, ok, 3),
        raw_entry(b"AMAIN.L\0U\0A", 0x0F, ok, 3), // a part of a long name
        raw_entry(b"APP     CFG", 0x22, ok, 3),
        raw_entry(b"GOOD    LUA", 0x21, ok, 3),
    ]);
    let mut img = app_with(&raw);
    put_chain(&mut img, &[ok], b"abc");
    let (card, mut s) = store(&img);
    let mut m = Meter::default();
    let (apps, _) = list(&card, &mut s, &mut m).unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!((apps[0].lua_files, apps[0].code_bytes), (1, 3));
    assert!(!apps[0].has_main && apps[0].cfg.is_none() && !apps[0].too_many);
    assert_eq!(
        load(&card, &mut s, "A", &mut m).unwrap(),
        [("GOOD.LUA".to_string(), b"abc".to_vec())]
    );
}

#[test]
fn two_files_with_one_name_are_both_returned() {
    let raw = [
        raw_entry(b"MAIN    LUA", 0x20, 20_000, 1),
        raw_entry(b"MAIN    LUA", 0x20, 20_001, 1),
    ];
    let mut img = app_with(&raw);
    put_chain(&mut img, &[20_000], b"1");
    put_chain(&mut img, &[20_001], b"2");
    let (card, mut s) = store(&img);
    let got = load(&card, &mut s, "A", &mut Meter::default()).unwrap();
    let want = [("MAIN.LUA", b"1"), ("MAIN.LUA", b"2")];
    assert_eq!(got, want.map(|(n, d)| (n.to_string(), d.to_vec())));
}

fn numbered(i: usize, ext: &[u8; 3]) -> [u8; 11] {
    let mut n = [b' '; 11];
    n[..6].copy_from_slice(format!("F{i:05}").as_bytes());
    n[8..].copy_from_slice(ext);
    n
}

#[test]
fn limits_hold_at_and_past_their_edges() {
    let mut m = Meter::default();
    let lua = |n: usize, size: u32| -> Vec<[u8; 32]> {
        (0..n)
            .map(|i| {
                raw_entry(
                    &numbered(i, b"LUA"),
                    0x20,
                    if size > 0 { 5000 } else { 0 },
                    size,
                )
            })
            .collect()
    };
    let bin = |n: usize| -> Vec<[u8; 32]> {
        (0..n)
            .map(|i| raw_entry(&numbered(i, b"BIN"), 0x20, 0, 0))
            .collect()
    };
    let mut check = |raw: Vec<[u8; 32]>, too_many: bool, want: Option<AppReadErr>| {
        let (card, mut s) = store(&app_with(&raw));
        let (apps, _) = list(&card, &mut s, &mut m).unwrap();
        assert_eq!(apps[0].too_many, too_many);
        assert_eq!(load(&card, &mut s, "A", &mut m).err(), want);
    };
    check(lua(32, 0), false, None);
    check(lua(33, 0), true, Some(AppReadErr::TooMany));
    check(bin(128), false, None);
    check(bin(129), true, Some(AppReadErr::TooMany));
    // The bytes: the check is on the directory's sizes, before anything is read.
    check(lua(1, CODE_MAX + 1), false, Some(AppReadErr::TooBig));
    check(lua(2, CODE_MAX / 2 + 1), false, Some(AppReadErr::TooBig));
    check(lua(2, u32::MAX), false, Some(AppReadErr::TooBig));
    // 128 blocks of deleted entries and an end; then one block more.
    let gone = raw_entry(b"\xE5          ", 0x20, 0, 0);
    check(vec![gone; 128 * 16 - 1], false, None);
    check(vec![gone; 128 * 16], true, Some(AppReadErr::TooMany));
    check(vec![gone; 10_000], true, Some(AppReadErr::TooMany));

    // As much as is allowed is read.
    let mut img = fat32_image(40);
    let half = CODE_MAX as usize / 2;
    let files = [
        ("APPS/A/MAIN.LUA", data(half, 1)),
        ("APPS/A/B.LUA", data(half, 2)),
        ("APPS/A/BIG.BIN", data(ASSET_MAX as usize, 3)),
        ("APPS/A/BIGGER.BIN", data(ASSET_MAX as usize + 1, 4)),
        ("APPS/C1/APP.CFG", data(1024, 5)),
        ("APPS/C2/APP.CFG", data(1025, 6)),
        ("APPS/C3/APP.CFG", vec![]),
    ];
    put_files(&mut img, &files);
    let (card, mut s) = store(&img);
    let got = load(&card, &mut s, "A", &mut m).unwrap();
    assert!(got[0].1 == files[0].1 && got[1].1 == files[1].1);
    let mut c = s.asset_begin(id("A"), b"BIG.BIN").unwrap();
    let last = ASSET_MAX as usize - 1;
    assert_eq!(
        asset(&card, &mut s, &mut c, last, 10, &mut m).unwrap(),
        files[2].1[last..]
    );
    let mut c = s.asset_begin(id("A"), b"BIGGER.BIN").unwrap();
    assert_eq!(
        asset(&card, &mut s, &mut c, 0, 10, &mut m),
        Err(AppReadErr::TooBig)
    );
    let (apps, _) = list(&card, &mut s, &mut m).unwrap();
    let cfgs: Vec<_> = apps.iter().map(|a| a.cfg.as_ref().map(Vec::len)).collect();
    assert_eq!(cfgs, [None, Some(1024), None, None]);
}

#[test]
fn only_the_first_entries_of_apps_are_seen() {
    let mut m = Meter::default();
    for (n, more) in [(256, false), (257, true), (10_000, true)] {
        let mut img = fat32_image(40);
        put_files(&mut img, &[("APPS/A/", b"")]);
        let raw: Vec<_> = (0..n)
            .map(|i| raw_entry(&numbered(i, b"   "), 0x10, FAR, 0))
            .collect();
        put_chain(&mut img, &[FAR], &[]);
        raw_dir(&mut img, b"APPS       ", FAR + 1, &raw);
        let (card, mut s) = store(&img);
        let (apps, got) = list(&card, &mut s, &mut m).unwrap();
        assert_eq!((apps.len(), got), (256, more), "{n}");
        assert!(load(&card, &mut s, "F00255", &mut m).is_ok());
        assert_eq!(
            load(&card, &mut s, "F00256", &mut m),
            Err(AppReadErr::NotFound)
        );
    }
}

/// `n` clusters whose FAT entries are in two far blocks in turns: every link is a card read.
fn scattered(n: u32) -> Vec<u32> {
    (0..n).map(|i| FAR + i + (i % 2) * 8192).collect()
}

#[test]
fn a_scattered_asset_is_read_in_bounded_steps() {
    let mut img = fat32_image(40);
    put_files(&mut img, &[("APPS/A/X.BIN", b"x")]);
    let e = entries(&img, b"X       BIN")[0];
    let want = data(ASSET_MAX as usize, 9);
    let chain = scattered(2048);
    put_chain(&mut img, &chain, &want);
    set_entry_cluster(&mut img, e, chain[0]);
    patch(&mut img, e.0, e.1 + 28, &ASSET_MAX.to_le_bytes());
    let (card, mut s) = store(&img);
    let mut c = s.asset_begin(id("A"), b"X.BIN").unwrap();
    let mut m = Meter::default();
    let far = ASSET_MAX as usize - 5000;
    // The far end, then on from there, then back to the start: the walk begins again.
    for at in [far, far + 1000, 300, far] {
        assert!(asset(&card, &mut s, &mut c, at, 3000, &mut m).unwrap() == want[at..at + 3000]);
    }
    // The most a step ever reads: 8 blocks of the file, a FAT block for each, and the entry.
    assert!(asset(&card, &mut s, &mut c, 0, 16_384, &mut m).unwrap() == want[..16_384]);
    assert_eq!(m.reads, STEP_READS);
    asset(&card, &mut s, &mut c, far, 3000, &mut m).unwrap();
    // Reading on follows only the links to the next blocks.
    let mut m = Meter::default();
    asset(&card, &mut s, &mut c, far + 3000, 512, &mut m).unwrap();
    assert!(m.steps <= 2, "{m:?}");
}

#[test]
fn chains_that_loop_break_or_leave_the_card_end_in_an_error() {
    let mut base = fat32_image(40);
    put_files(
        &mut base,
        &[
            ("APPS/A/APP.CFG", data(1000, 1)),
            ("APPS/A/MAIN.LUA", data(20_000, 1)),
            ("APPS/A/X.BIN", data(20_000, 2)),
        ],
    );
    let gone = [raw_entry(b"\xE5          ", 0x20, 0, 0); 16];
    let first = |img: &Image, n: &[u8; 11]| entry_cluster(img, entries(img, n)[0]);
    let mut m = Meter::default();
    // The root directory, APPS and the app's folder: full of deleted entries, linked to itself, to
    // nothing, or out of the volume.
    for name in [b"APPS       ", b"A          "] {
        for link in [FAR, 0, 1, 0x0FFF_FFF0, 0x0FFF_FFF7, 0x0FFF_FFFF] {
            let mut img = base.clone();
            let e = entries(&img, name)[0];
            put_chain(&mut img, &[FAR], gone.as_flattened());
            set_fat(&mut img, FAR, link);
            set_entry_cluster(&mut img, e, FAR);
            let (card, mut s) = store(&img);
            let l = list(&card, &mut s, &mut m);
            let a = load(&card, &mut s, "A", &mut m);
            if name == b"A          " {
                // The list goes on past a damaged app.
                let app = &l.unwrap().0[0];
                assert!(app.cfg.is_none() && !app.has_main);
            } else if link == FAR {
                assert_eq!(l, Ok((vec![], true)));
                assert_eq!(a, Err(AppReadErr::NotFound));
            } else {
                let ends = link == 1 || link == 0x0FFF_FFFF;
                assert_eq!(l.is_ok(), ends, "{link:#x}");
                assert!(a.is_err());
            }
        }
        // A folder that starts nowhere.
        for c in [0, 1, 0x0FFF_FFF0, u32::MAX] {
            let mut img = base.clone();
            let e = entries(&img, name)[0];
            set_entry_cluster(&mut img, e, c);
            let (card, mut s) = store(&img);
            let _ = list(&card, &mut s, &mut m);
            let fs = Err(AppReadErr::Card(SdError::Fs));
            assert_eq!(load(&card, &mut s, "A", &mut m), fs);
        }
    }
    // Files: a chain that is shorter than the size, or starts nowhere.
    for (name, n) in [
        (b"MAIN    LUA", 3),
        (b"X       BIN", 5),
        (b"APP     CFG", 1),
    ] {
        let mut chain = vec![first(&base, name)];
        while get_fat(&base, chain[chain.len() - 1]) < 0x0FFF_FFF8 {
            chain.push(get_fat(&base, chain[chain.len() - 1]));
        }
        for link in [0u32, 0x0FFF_FFFF, 0x0FFF_FFF0] {
            let mut img = base.clone();
            set_fat(&mut img, chain[n - 1], link);
            let (card, mut s) = store(&img);
            let mut c = s.asset_begin(id("A"), b"X.BIN").unwrap();
            let x = asset(&card, &mut s, &mut c, 0, 20_000, &mut m);
            let code = load(&card, &mut s, "A", &mut m);
            let bad = AppReadErr::Card(SdError::Fs);
            if name == b"X       BIN" {
                assert_eq!((x, code.is_ok()), (Err(bad), true));
            } else {
                assert_eq!((x.is_ok(), code), (true, Err(bad)));
            }
            let (apps, _) = list(&card, &mut s, &mut m).unwrap();
            assert_eq!(apps[0].cfg.is_some(), name != b"APP     CFG");
        }
        // A loop gives bytes, but no more than the size.
        let mut img = base.clone();
        set_fat(&mut img, chain[n - 1], chain[0]);
        let (card, mut s) = store(&img);
        assert!(load(&card, &mut s, "A", &mut m).is_ok());
    }
}

#[test]
fn a_huge_root_directory_is_not_searched_to_its_end() {
    let mut img = fat32_image(40);
    let root = 2;
    put_files(&mut img, &[("APPS/A/MAIN.LUA", b"x")]);
    // The store makes its folder in front, in the first cluster; then come deleted entries.
    let (card, s) = store(&img);
    drop(s);
    let mut img = card.image();
    let gone = [raw_entry(b"\xE5          ", 0x20, 0, 0); 16];
    let blk = layout(&img).data_start;
    let mut b = img.get(blk);
    let apps = entries(&img, b"APPS       ")[0];
    let moved: [u8; 32] = b[apps.1..apps.1 + 32].try_into().unwrap();
    for e in b.as_chunks_mut::<32>().0 {
        if e[0] == 0 || e[..4] == *b"APPS" {
            *e = gone[0];
        }
    }
    img.put(blk, &b);
    let chain: Vec<u32> = (FAR..FAR + 200).collect();
    let mut rest = gone.as_flattened().repeat(200);
    rest[199 * 512..199 * 512 + 32].copy_from_slice(&moved);
    put_chain(&mut img, &chain, &rest);
    set_fat(&mut img, root, FAR);
    let (card, mut s) = store(&img);
    let mut m = Meter::default();
    assert_eq!(list(&card, &mut s, &mut m), Ok((vec![], false)));
    assert_eq!(m.steps, 16, "128 blocks, 8 a step");
}

#[test]
fn a_file_that_changes_between_steps_is_noticed() {
    let mut img = fat32_image(40);
    put_files(
        &mut img,
        &[
            ("APPS/A/MAIN.LUA", data(20_000, 1)),
            ("APPS/A/X.BIN", data(20_000, 2)),
        ],
    );
    let (card, mut s) = store(&img);
    let mut m = Meter::default();
    let mut c = s.app_begin(id("A")).unwrap();
    for _ in 0..4 {
        assert_eq!(s.app_step(&mut c), Ok(true));
    }
    let mut a = s.asset_begin(id("A"), b"X.BIN").unwrap();
    asset(&card, &mut s, &mut a, 0, 100, &mut m).unwrap();
    for name in [b"MAIN    LUA", b"X       BIN"] {
        let e = entries(&card.image(), name)[0];
        patch(&mut card.img.borrow_mut(), e.0, e.1 + 28, &[1, 0]);
    }
    assert_eq!(s.app_step(&mut c), Err(AppReadErr::Changed));
    assert_eq!(s.app_step(&mut c), Err(AppReadErr::Changed));
    assert!(SdStore::app_finish(c).is_empty());
    let r = asset(&card, &mut s, &mut a, 0, 100, &mut m);
    assert_eq!(r, Err(AppReadErr::Changed));
}

#[test]
fn a_card_error_at_any_read_is_an_error() {
    let mut img = fat32_image(40);
    put_files(
        &mut img,
        &[
            ("APPS/A/APP.CFG", data(600, 1)),
            ("APPS/A/MAIN.LUA", data(5000, 1)),
            ("APPS/A/X.BIN", data(5000, 2)),
        ],
    );
    let (card, s) = store(&img);
    drop(s);
    let img = card.image();
    let run = |card: &Card, s: &mut Store| -> Result<(), AppReadErr> {
        let mut m = Meter::default();
        list(card, s, &mut m)?;
        load(card, s, "A", &mut m)?;
        let mut c = s.asset_begin(id("A"), b"X.BIN")?;
        asset(card, s, &mut c, 0, 5000, &mut m)?;
        Ok(())
    };
    let (card, mut s) = store(&img);
    let start = card.faults.reads.get();
    run(&card, &mut s).unwrap();
    let total = card.faults.reads.get();
    assert!(total - start > 40);
    for n in start..total {
        let (card, mut s) = store(&img);
        assert_eq!(card.faults.reads.get(), start);
        card.faults.fail_read.set(Some(n));
        assert_eq!(
            run(&card, &mut s),
            Err(AppReadErr::Card(SdError::Card)),
            "{n}"
        );
    }
}

#[test]
fn random_damage_never_panics_or_stretches_a_step() {
    use rand_core::Rng;
    let mut img = fat32_image(40);
    put_files(
        &mut img,
        &[
            ("APPS/A/APP.CFG", data(600, 1)),
            ("APPS/A/MAIN.LUA", data(5000, 1)),
            ("APPS/A/X.BIN", data(5000, 2)),
            ("APPS/B/MAIN.LUA", data(700, 2)),
        ],
    );
    let (card, s) = store(&img);
    drop(s);
    let base = card.image();
    let l = layout(&base);
    // The FAT blocks in use, and the folders of the apps.
    let mut targets: Vec<u32> = (l.fat_start..l.fat_start + 1).collect();
    for n in [b"APPS       ", b"A          ", b"B          "] {
        let c = entry_cluster(&base, entries(&base, n)[0]);
        targets.push(l.data_start + (c - 2) * l.spc);
    }
    let mut rng = TestRng(77);
    let mut m = Meter::default();
    for _ in 0..3000 {
        let (card, mut s) = store(&base);
        for _ in 0..=rng.next_u32() % 6 {
            let blk = targets[rng.next_u32() as usize % targets.len()];
            // Mostly the bytes in use.
            let at = (rng.next_u32() % 256) as usize;
            let v = [0, 1, 0x10, 0xE5, 0xFF, rng.next_u32() as u8][rng.next_u32() as usize % 6];
            patch(&mut card.img.borrow_mut(), blk, at, &[v]);
        }
        m.steps = 0;
        let _ = list(&card, &mut s, &mut m);
        let _ = load(&card, &mut s, "A", &mut m);
        let mut c = s.asset_begin(id("A"), b"X.BIN").unwrap();
        let _ = asset(&card, &mut s, &mut c, 1000, 9000, &mut m);
    }
}
