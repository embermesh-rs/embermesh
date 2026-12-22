//! What apps save: the format, read back by code of its own; a power cut at every write; files and
//! blocks put where they do not belong; damaged and hostile cards.

mod common;

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce};
use common::*;
use em_sdstore::app_data::*;
use em_sdstore::{SdError, SnapKind};
use hmac::Mac;
use sha2::Sha256;
use zeroize::Zeroizing;

const APP: [u8; 8] = *b"SNAKE\0\0\0";

fn table(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8 ^ seed).collect()
}

/// What a load found, without the slot.
#[derive(Debug, PartialEq, Eq, Clone)]
enum Got {
    None,
    Data(Vec<u8>),
    Older(Vec<u8>),
    Damaged,
}

fn load_app(card: &Card, s: &mut Store, id: [u8; 8]) -> Result<(Got, Option<DataSlot>), SdError> {
    let mut m = Meter::default();
    let mut c = s.app_data_load(id);
    loop {
        if let Some(l) = m.step(card, || s.app_data_load_step(&mut c))? {
            return Ok(match l {
                Loaded::None(slot) => (Got::None, Some(slot)),
                Loaded::Data { table, older, slot } => {
                    let t = table.to_vec();
                    let got = if older { Got::Older(t) } else { Got::Data(t) };
                    (got, Some(slot))
                }
                Loaded::Damaged => (Got::Damaged, None),
            });
        }
    }
}

fn load(card: &Card, s: &mut Store) -> Result<(Got, Option<DataSlot>), SdError> {
    load_app(card, s, APP)
}

fn save(card: &Card, s: &mut Store, slot: DataSlot, t: &[u8]) -> Result<DataSlot, SdError> {
    let mut m = Meter::default();
    let mut d = s.app_data_save(slot, Zeroizing::new(t.to_vec()))?;
    loop {
        if let Some(next) = m.step(card, || s.app_data_save_step(&mut d))? {
            return Ok(next);
        }
    }
}

fn delete(card: &Card, s: &mut Store, id: [u8; 8]) -> Result<(), SdError> {
    let mut m = Meter::default();
    let mut d = s.app_data_delete(id)?;
    while m.step(card, || s.app_data_delete_step(&mut d))? {}
    Ok(())
}

fn size(card: &Card, s: &mut Store) -> Result<u32, SdError> {
    let mut m = Meter::default();
    let mut c = s.app_data_size(APP);
    loop {
        if let Some(n) = m.step(card, || s.app_data_size_step(&mut c))? {
            return Ok(n);
        }
    }
}

fn reopen(img: &Image) -> (Card, Store) {
    let card = Card::new(img.clone());
    let (s, _) = open(&card, 1, 99, false, 0, 16).unwrap();
    (card, s)
}

/// A card on which these tables were saved one after the other.
fn saved(tables: &[Vec<u8>]) -> Image {
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 5, true, 0, 16).unwrap();
    let mut slot = load(&card, &mut s).unwrap().1.unwrap();
    for t in tables {
        slot = save(&card, &mut s, slot, t).unwrap();
    }
    s.close().1.unwrap();
    card.image()
}

fn ap(img: &Image, i: u8) -> String {
    in_folder(img, &format!("SNAKE.AP{i}"))
}

fn free_bytes(img: &Image) -> u64 {
    let spc = u64::from(img.get(PART_START)[13]);
    u64::from(Pc::mount(img).free_clusters()) * 512 * spc
}

/// HKDF-Expand for one block, from RFC 5869: T(1) = HMAC(prk, info | 0x01).
fn expand(prk: &[u8], info: &[&[u8]]) -> [u8; 32] {
    let mut mac = <hmac::Hmac<Sha256> as hmac::KeyInit>::new_from_slice(prk).unwrap();
    info.iter().for_each(|i| mac.update(i));
    mac.update(&[1]);
    mac.finalize().into_bytes().into()
}

fn unseal(key: &[u8; 32], nonce: &[u8], ad: &[u8], ct: &[u8], tag: &[u8]) -> Option<Vec<u8>> {
    let mut b = ct.to_vec();
    let nonce = XNonce::from(<[u8; 24]>::try_from(nonce).unwrap());
    let tag = Tag::from(<[u8; 16]>::try_from(tag).unwrap());
    XChaCha20Poly1305::new(key.into())
        .decrypt_inout_detached(&nonce, ad, b.as_mut_slice().into(), &tag)
        .ok()?;
    Some(b)
}

/// The DEK of the folder of node `root(key)`, from its header file.
fn dek(img: &Image, key: u8) -> [u8; 32] {
    let h = read_path(img, &in_folder(img, "HEADER"));
    let kek = expand(&root(key)[..], &[b"embermesh/sd/v1/kek", &h[8..40]]);
    let d = unseal(&kek, &h[60..84], &h[..60], &h[84..116], &h[116..132]).unwrap();
    d.try_into().unwrap()
}

#[test]
fn the_format_is_as_documented() {
    for (n, blocks) in [
        (0, 1u32),
        (1, 1),
        (472, 1),
        (473, 2),
        (944, 2),
        (65_536, 139),
    ] {
        let tables = [table(n, 1), table(n, 2)];
        let img = saved(&tables);
        let key = expand(&dek(&img, 1), &[b"embermesh/sd/v1/app-data", &APP]);
        let mut ids = vec![];
        let mut nonces = vec![];
        for (i, t) in tables.iter().enumerate() {
            let f = read_path(&img, &ap(&img, i as u8));
            assert_eq!(f.len(), (blocks as usize + 1) * 512);
            let (h, body) = f.split_at(512);
            assert_eq!(&h[..8], b"EMAPD1\0\0");
            assert_eq!(h[8..16], APP);
            assert_eq!(h[16..24], (i as u64 + 1).to_le_bytes());
            assert_eq!(h[24..28], (n as u32).to_le_bytes());
            assert!(h[44..].iter().all(|&b| b == 0));
            ids.push(h[28..44].to_vec());
            let mut got = vec![];
            for (b, index) in body.chunks(512).zip(1u32..) {
                let mut ad = b"EMSDv1\x04".to_vec();
                ad.extend(APP);
                ad.extend((i as u64 + 1).to_le_bytes());
                ad.extend((n as u32).to_le_bytes());
                ad.extend(&h[28..44]);
                ad.extend(index.to_le_bytes());
                ad.push(u8::from(index == blocks));
                assert_eq!(ad.len(), 48);
                nonces.push(b[..24].to_vec());
                got.extend(unseal(&key, &b[..24], &ad, &b[24..496], &b[496..]).unwrap());
            }
            assert!(got[n..].iter().all(|&b| b == 0), "zero padding");
            got.truncate(n);
            assert!(got == *t);
        }
        assert_ne!(ids[0], ids[1]);
        let all = nonces.len();
        nonces.sort();
        nonces.dedup();
        assert_eq!(nonces.len(), all);
    }
}

#[test]
fn tables_of_every_size_come_back_on_every_kind_of_card() {
    use fatfs::FatType::{Fat16, Fat32};
    for (kind, cluster, mib) in [(Fat32, 512, 40), (Fat16, 1024, 40), (Fat16, 8192, 40)] {
        let card = Card::new(fat_image(mib, kind, cluster));
        let (mut s, _) = open(&card, 1, 5, true, 0, 16).unwrap();
        s.usage().unwrap();
        let (got, slot) = load(&card, &mut s).unwrap();
        assert_eq!((got, size(&card, &mut s)), (Got::None, Ok(0)));
        let mut slot = slot.unwrap();
        for (i, n) in [3, 0, 471, 472, 473, 65_536, 10, 944, 65_535, 30_000]
            .into_iter()
            .enumerate()
        {
            let t = table(n, i as u8);
            slot = save(&card, &mut s, slot, &t).unwrap();
            let (got, again) = load(&card, &mut s).unwrap();
            assert!(got == Got::Data(t), "{n}");
            assert_eq!(again, Some(slot));
            assert_eq!(size(&card, &mut s), Ok((n as u32).max(1)));
        }
        let too_big = Zeroizing::new(vec![0; MAX + 1]);
        assert_eq!(s.app_data_save(slot, too_big).err(), Some(SdError::Full));
        assert_eq!(s.usage().unwrap().free_bytes, free_bytes(&card.image()));

        // Another app is on its own, and deleting one leaves the other.
        let (got, other) = load_app(&card, &mut s, *b"B\0\0\0\0\0\0\0").unwrap();
        assert_eq!(got, Got::None);
        save(&card, &mut s, other.unwrap(), b"other").unwrap();
        delete(&card, &mut s, APP).unwrap();
        assert_eq!(load(&card, &mut s).unwrap().0, Got::None);
        assert_eq!(size(&card, &mut s), Ok(0));
        let got = load_app(&card, &mut s, *b"B\0\0\0\0\0\0\0").unwrap().0;
        assert_eq!(got, Got::Data(b"other".to_vec()));
        assert_eq!(s.usage().unwrap().free_bytes, free_bytes(&card.image()));
        s.close().1.unwrap();
    }
}

#[test]
fn ids_that_are_none_are_refused() {
    let (card, mut s) = reopen(&saved(&[]));
    for id in [
        [0; 8],
        *b"a\0\0\0\0\0\0\0",
        *b"../X\0\0\0\0",
        *b"A\0B\0\0\0\0\0",
    ] {
        assert_eq!(load_app(&card, &mut s, id).err(), Some(SdError::Fs));
        assert_eq!(delete(&card, &mut s, id), Err(SdError::Fs));
    }
}

/// The scripted session: a first save, larger and smaller ones, and a deletion.
struct Script {
    tables: Vec<Vec<u8>>,
    delete: bool,
}

/// Runs it from what is on the card; `done` counts the parts that are complete.
fn run(card: &Card, sc: &Script, count: bool, done: &mut usize) -> Result<(), SdError> {
    let (mut s, _) = open(card, 1, 7, false, 0, 16).map_err(|_| SdError::Card)?;
    if count {
        s.usage()?;
    }
    let mut slot = load(card, &mut s)?.1.unwrap();
    for t in &sc.tables {
        slot = save(card, &mut s, slot, t)?;
        *done += 1;
    }
    if sc.delete {
        delete(card, &mut s, APP)?;
        *done += 1;
    }
    let left = s.usage()?.free_bytes;
    assert_eq!(left, free_bytes(&card.image()));
    Ok(())
}

/// Cuts the power at every write of the script, and checks what is there afterwards.
fn cut_everywhere(base: &Image, sc: &Script) {
    let card = Card::new(base.clone());
    let writes = {
        let (s, _) = open(&card, 1, 7, false, 0, 16).unwrap();
        drop(s);
        card.faults.writes.get()
    };
    let card = Card::new(base.clone());
    run(&card, sc, true, &mut 0).unwrap();
    let total = card.faults.writes.get();
    assert!(total > writes + 10);
    for n in writes..=total {
        for tear in [false, true] {
            let ctx = format!("write {n} of {total}, tear {tear}");
            let card = Card::new(base.clone());
            card.faults.cut_at.set(Some(n));
            card.faults.tear.set(tear);
            let mut done = 0;
            // The count is complete in one run and starts over in the other.
            let r = run(&card, sc, tear, &mut done);
            assert_eq!(r.is_ok(), n == total, "{ctx}");

            let img = card.image();
            let (card, mut s) = reopen(&img);
            let (got, slot) = load(&card, &mut s).unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
            let state = |i: usize| match i {
                0 => Got::None,
                i if i > sc.tables.len() => Got::None,
                i => Got::Data(sc.tables[i - 1].clone()),
            };
            // The state before the part that was cut, or the one after it.
            assert!(
                got == state(done) || got == state(done + 1),
                "{ctx}: after {done} parts"
            );
            // The store goes on: a save, and the free count with it.
            s.usage().unwrap();
            let t = table(5000, 0x77);
            let slot = save(&card, &mut s, slot.unwrap(), &t).unwrap();
            assert!(load(&card, &mut s).unwrap() == (Got::Data(t), Some(slot)));
            let left = s.usage().unwrap().free_bytes;
            assert_eq!(left, free_bytes(&card.image()), "{ctx}");
            // A cut may lose clusters, never use one twice or cut a file short.
            let fc = fat_check(&card.image());
            assert_eq!((fc.crosslinked, fc.short_chains), (0, 0), "{ctx}: {fc:?}");
        }
    }
}

#[test]
fn a_cut_at_any_write_leaves_the_old_or_the_new_table() {
    let sc = Script {
        tables: vec![table(1000, 1), table(3, 2), table(9000, 3), table(700, 4)],
        delete: true,
    };
    cut_everywhere(&saved(&[]), &sc);
}

#[test]
fn a_cut_while_the_folder_grows_leaves_the_old_or_the_new_table() {
    // One block a cluster: 16 entries. All that are free are taken, so the next file needs a new one.
    let mut img = saved(&[]);
    let mut raw = [b' '; 11];
    raw[..8].copy_from_slice(folder_name(&img).as_bytes());
    let folder = entry_cluster(&img, entries(&img, &raw)[0]);
    assert!(get_fat(&img, folder) >= 0x0FFF_FFF8, "one cluster so far");
    let blk = layout(&img).data_start + folder - 2;
    let mut b = img.get(blk);
    for (i, e) in b.as_chunks_mut::<32>().0.iter_mut().enumerate() {
        if matches!(e[0], 0 | 0xE5) {
            *e = raw_entry(&[b'A' + i as u8; 11], 0x20, 0, 0);
        }
    }
    img.put(blk, &b);
    let sc = Script {
        tables: vec![table(1000, 1), table(2000, 2)],
        delete: false,
    };
    let card = Card::new(img.clone());
    run(&card, &sc, true, &mut 0).unwrap();
    let grown = get_fat(&card.image(), folder);
    assert!(grown < 0x0FFF_FFF8, "the folder has grown");
    cut_everywhere(&img, &sc);
}

#[test]
fn other_writes_between_the_steps_do_no_harm() {
    // Few entries to a cluster, so that both sides make files in the same folder.
    let card = Card::new(fat32_image(40));
    let (mut s, _) = open(&card, 1, 5, true, 0, 8).unwrap();
    s.usage().unwrap();
    let mut n = 0u64;
    let ids = (0..12).map(|i| {
        let mut id = *b"APP\0\0\0\0\0";
        id[3] = b'A' + i;
        id
    });
    for (k, id) in ids.enumerate() {
        let mut slot = load_app(&card, &mut s, id).unwrap().1.unwrap();
        for round in 0..3u8 {
            let t = table(4000 + 300 * k, round);
            let mut d = s.app_data_save(slot, Zeroizing::new(t.clone())).unwrap();
            slot = loop {
                s.append(&[rec(n), rec(n + 1)]).unwrap();
                n += 2;
                if n.is_multiple_of(6) {
                    s.put_snapshot(SnapKind::Contacts, &table(1500, round))
                        .unwrap();
                }
                let _ = s.step().unwrap();
                if let Some(next) = s.app_data_save_step(&mut d).unwrap() {
                    break next;
                }
            };
            assert!(load_app(&card, &mut s, id).unwrap().0 == Got::Data(t));
        }
        if k % 3 == 0 {
            let mut d = s.app_data_delete(id).unwrap();
            while s.app_data_delete_step(&mut d).unwrap() {
                s.append(&[rec(n)]).unwrap();
                n += 1;
                let _ = s.step().unwrap();
            }
        }
    }
    drain(&mut s);
    s.checkpoint().unwrap();
    assert_eq!(all(&mut s).unwrap(), (0..n).collect::<Vec<_>>());
    let left = s.usage().unwrap().free_bytes;
    s.close().1.unwrap();
    let img = card.image();
    assert_eq!(left, free_bytes(&img));
    assert_eq!(fat_check(&img), FatCheck::default());
}

#[test]
fn files_of_another_app_or_node_do_not_load() {
    let img = saved(&[table(100, 1)]);
    let f = read_path(&img, &ap(&img, 0));
    let dir = folder_name(&img);
    // Under the name of another app, as it is and with that app's id in the plain header.
    let b_id = *b"B\0\0\0\0\0\0\0";
    let mut renamed = f.clone();
    renamed[8..16].copy_from_slice(&b_id);
    for f in [&f, &renamed] {
        let mut img = img.clone();
        put_files(&mut img, &[(format!("EMBER/{dir}/B.AP0"), f)]);
        let (card, mut s) = reopen(&img);
        assert_eq!(load_app(&card, &mut s, b_id).unwrap().0, Got::Damaged);
        assert_eq!(load(&card, &mut s).unwrap().0, Got::Data(table(100, 1)));
    }
    // In the folder of another node on the same card.
    let card = Card::new(img.clone());
    let (s, _) = open(&card, 2, 8, true, 0, 16).unwrap();
    drop(s);
    let mut img = card.image();
    let other = Pc::mount(&img)
        .list("EMBER")
        .into_iter()
        .find(|e| e.2 && e.0 != dir)
        .unwrap()
        .0;
    put_files(&mut img, &[(format!("EMBER/{other}/SNAKE.AP0"), &f)]);
    let card = Card::new(img);
    let (mut s, _) = open(&card, 2, 9, false, 0, 16).unwrap();
    assert_eq!(load(&card, &mut s).unwrap().0, Got::Damaged);
    // And the same node's folder on another card, which has another DEK.
    let card = Card::new(fat32_image(40));
    let (s, _) = open(&card, 1, 4321, true, 0, 16).unwrap();
    drop(s);
    let mut img = card.image();
    let path = in_folder(&img, "SNAKE.AP0");
    put_files(&mut img, &[(path, &f)]);
    let (card, mut s) = reopen(&img);
    assert_eq!(load(&card, &mut s).unwrap().0, Got::Damaged);
}

#[test]
fn blocks_of_two_saves_with_one_generation_do_not_mix() {
    // The same card saved twice from the same state: same key, generation and length.
    let base = saved(&[table(1400, 1)]);
    let second = |seed: u64, t: u8| {
        let card = Card::new(base.clone());
        let (mut s, _) = open(&card, 1, seed, false, 0, 16).unwrap();
        let slot = load(&card, &mut s).unwrap().1.unwrap();
        save(&card, &mut s, slot, &table(1400, t)).unwrap();
        card.image()
    };
    let (x, y) = (second(100, 2), second(200, 3));
    let (fx, fy) = (read_path(&x, &ap(&x, 1)), read_path(&y, &ap(&y, 1)));
    assert_eq!(fx[..28], fy[..28], "only the save id differs");
    for mask in 0..16u8 {
        let mut f = vec![];
        for i in 0..4 {
            let from = if mask >> i & 1 == 0 { &fx } else { &fy };
            f.extend(&from[i * 512..(i + 1) * 512]);
        }
        let mut img = x.clone();
        patch_file(&mut img, &ap(&x, 1), 0, &f);
        let (card, mut s) = reopen(&img);
        let want = match mask {
            0 => Got::Data(table(1400, 2)),
            15 => Got::Data(table(1400, 3)),
            _ => Got::Older(table(1400, 1)),
        };
        assert_eq!(load(&card, &mut s).unwrap().0, want, "{mask:04b}");
    }
}

#[test]
fn a_damaged_newest_file_is_reported_and_the_older_one_loads() {
    let (old, new) = (table(1000, 1), table(1400, 2));
    let img = saved(&[old.clone(), new.clone()]);
    let path = ap(&img, 1);
    let f = read_path(&img, &path);
    let mut spots: Vec<usize> = (0..44).collect();
    spots.extend([512, 535, 536, 1007, 1008, 1023, 1024, 1700, 2047]);
    for at in spots {
        let mut img = img.clone();
        patch_file(&mut img, &path, at as u64, &[f[at] ^ 0x10]);
        let (card, mut s) = reopen(&img);
        let (got, slot) = load(&card, &mut s).unwrap();
        assert_eq!(got, Got::Older(old.clone()), "{at}");
        // The next save replaces the damaged file, and all is well again.
        let t = table(20, 9);
        save(&card, &mut s, slot.unwrap(), &t).unwrap();
        assert_eq!(load(&card, &mut s).unwrap().0, Got::Data(t));
    }
    // Swapped blocks, a missing end.
    let mut swapped = f.clone();
    swapped[512..1536].rotate_left(512);
    for (n, b) in [(f.len(), &swapped), (f.len() - 1, &f), (100, &f)] {
        let mut img = img.clone();
        replace_file(&mut img, &path, &b[..n]);
        let (card, mut s) = reopen(&img);
        assert_eq!(load(&card, &mut s).unwrap().0, Got::Older(old.clone()));
    }
    // Damage to the older file does not matter while the newer one is fine and says it is newer.
    let mut img2 = img.clone();
    patch_file(&mut img2, &ap(&img, 0), 600, &[1, 2, 3]);
    let (card, mut s) = reopen(&img2);
    assert_eq!(load(&card, &mut s).unwrap().0, Got::Data(new));
    // Both damaged: nothing to load, and nothing to save with, until it is deleted.
    patch_file(&mut img2, &path, 600, &[1, 2, 3]);
    let (card, mut s) = reopen(&img2);
    assert_eq!(load(&card, &mut s).unwrap(), (Got::Damaged, None));
    assert_eq!(size(&card, &mut s), Ok(1400));
    delete(&card, &mut s, APP).unwrap();
    assert_eq!(load(&card, &mut s).unwrap().0, Got::None);
}

#[test]
fn what_counts_as_nothing_saved() {
    let base = saved(&[]);
    let zero = vec![0; 1024];
    let junk = vec![7; 1024];
    for (a, b, want) in [
        (Some(vec![]), None, Got::None),
        (Some(zero.clone()), None, Got::None),
        (Some(junk.clone()), None, Got::Damaged),
        (Some(vec![0; 100]), None, Got::Damaged),
        (None, Some(zero.clone()), Got::Damaged),
        (Some(zero.clone()), Some(zero.clone()), Got::Damaged),
        (Some(zero), Some(junk), Got::Damaged),
    ] {
        let mut img = base.clone();
        for (i, f) in [(0, &a), (1, &b)] {
            if let Some(f) = f {
                let path = ap(&img, i);
                put_files(&mut img, &[(path, f)]);
            }
        }
        let (card, mut s) = reopen(&img);
        let (got, slot) = load(&card, &mut s).unwrap();
        assert_eq!(got, want);
        assert_eq!(size(&card, &mut s).unwrap() == 0, want == Got::None);
        if let Some(slot) = slot {
            save(&card, &mut s, slot, b"first").unwrap();
            assert_eq!(
                folder(&card.image())
                    .iter()
                    .filter(|f| f.0 == "SNAKE.AP1")
                    .count(),
                0
            );
        }
        let (card, mut s) = reopen(&img);
        delete(&card, &mut s, APP).unwrap();
        assert_eq!(load(&card, &mut s).unwrap().0, Got::None);
    }
}

#[test]
fn a_card_error_never_leads_to_older_data() {
    let img = saved(&[table(5000, 1), table(6000, 2)]);
    let (card, mut s) = reopen(&img);
    let start = card.faults.reads.get();
    load(&card, &mut s).unwrap();
    let total = card.faults.reads.get();
    for n in start..total {
        let (card, mut s) = reopen(&img);
        card.faults.fail_read.set(Some(n));
        let mut c = s.app_data_load(APP);
        let e = loop {
            match s.app_data_load_step(&mut c) {
                Ok(None) => {}
                Ok(Some(l)) => panic!("read {n}: {l:?}"),
                Err(e) => break e,
            }
        };
        assert_eq!(e, SdError::Card);
        // Also when the card is back: this load is over.
        card.faults.dead.set(false);
        card.faults.fail_read.set(None);
        assert_eq!(s.app_data_load_step(&mut c).err(), Some(SdError::Card));
    }
}

#[test]
fn a_store_held_for_a_rollback_loads_but_does_not_write() {
    let img = saved(&[table(10, 1)]);
    let card = Card::new(img.clone());
    let (mut s, rep) = open(&card, 1, 3, false, 1000, 16).unwrap();
    assert!(rep.rolled_back);
    let (got, slot) = load(&card, &mut s).unwrap();
    assert_eq!(got, Got::Data(table(10, 1)));
    let held = Err(SdError::RollbackPending);
    assert_eq!(save(&card, &mut s, slot.unwrap(), b"x").map(drop), held);
    assert_eq!(delete(&card, &mut s, APP), held);
    s.accept_rollback().unwrap();
    save(&card, &mut s, slot.unwrap(), b"x").unwrap();
}

#[test]
fn a_cut_deletion_never_brings_older_data_back() {
    let (old, new) = (table(3000, 1), table(3000, 2));
    // The newest in .AP1 and in .AP0; and a damaged newest one, whose header may still be fine.
    let two = saved(&[old.clone(), new.clone()]);
    let three = saved(&[table(9, 9), old, new.clone()]);
    let mut damaged = two.clone();
    patch_file(&mut damaged, &ap(&two, 1), 700, &[1, 2, 3]);
    let mut no_header = two.clone();
    patch_file(&mut no_header, &ap(&two, 1), 0, &[1, 2, 3]);
    for (img, ok) in [
        (&two, Got::Data(new.clone())),
        (&three, Got::Data(new)),
        (&damaged, Got::Damaged),
        (&no_header, Got::Damaged),
    ] {
        let (card, mut s) = reopen(img);
        let start = card.faults.writes.get();
        s.usage().unwrap();
        delete(&card, &mut s, APP).unwrap();
        let end = card.faults.writes.get();
        assert_eq!(s.usage().unwrap().free_bytes, free_bytes(&card.image()));
        assert_eq!(fat_check(&card.image()), FatCheck::default());
        // From the second write on: the first one takes the older file away.
        for n in start + 1..end {
            let (card, mut s) = reopen(img);
            card.faults.cut_at.set(Some(n));
            assert!(delete(&card, &mut s, APP).is_err());
            let (card, mut s) = reopen(&card.image());
            let got = load(&card, &mut s).unwrap().0;
            assert!(got == ok || got == Got::None, "write {n}");
            delete(&card, &mut s, APP).unwrap();
            assert_eq!(load(&card, &mut s).unwrap().0, Got::None);
        }
    }
}

#[test]
fn a_full_card_keeps_what_was_saved() {
    for count in [false, true] {
        let mut img = saved(&[table(2000, 1), table(2000, 2)]);
        let l = layout(&img);
        // Everything is taken but three clusters at the very end.
        let end = l.data_start; // block of cluster 2
        let clusters = (img.num_blocks - end) / l.spc;
        for c in 2..clusters + 2 - 3 {
            if get_fat(&img, c) == 0 {
                set_fat(&mut img, c, 0x0FFF_FFFF);
            }
        }
        let (card, mut s) = reopen(&img);
        if count {
            s.usage().unwrap();
        }
        let slot = load(&card, &mut s).unwrap().1.unwrap();
        for _ in 0..2 {
            assert_eq!(
                save(&card, &mut s, slot, &table(60_000, 3)),
                Err(SdError::Full)
            );
            assert_eq!(load(&card, &mut s).unwrap().0, Got::Data(table(2000, 2)));
        }
        // What fits is saved, with the last free clusters.
        let t = table(3000, 4);
        save(&card, &mut s, slot, &t).unwrap();
        assert!(load(&card, &mut s).unwrap().0 == Got::Data(t));
        assert_eq!(s.usage().unwrap().free_bytes, free_bytes(&card.image()));
    }
}

#[test]
fn hostile_chains_and_entries_are_bounded_errors() {
    let img = saved(&[table(5000, 1), table(6000, 2)]);
    let e = entries(&img, b"SNAKE   AP1")[0];
    let first = entry_cluster(&img, e);
    let all = |img: &Image| {
        let (card, mut s) = reopen(img);
        let got = load(&card, &mut s).unwrap();
        size(&card, &mut s).unwrap();
        // Whatever the other file is like, a save that says it worked did.
        let slot = got.1.unwrap();
        let t = table(9000, 3);
        if save(&card, &mut s, slot, &t).is_ok() {
            assert!(load(&card, &mut s).unwrap().0 == Got::Data(t));
        }
        let (card, mut s) = reopen(img);
        delete(&card, &mut s, APP).unwrap();
        assert_eq!(load(&card, &mut s).unwrap().0, Got::None);
        got.0
    };
    let older = Got::Older(table(5000, 1));
    for link in [first, 0, 1, 0x0FFF_FFF0, 0x0FFF_FFF7, 0x0FFF_FFFF] {
        let mut bad = img.clone();
        set_fat(&mut bad, first, link);
        assert_eq!(all(&bad), older, "{link:#x}");
    }
    for c in [0, 1, 0x0FFF_FFF0, u32::MAX] {
        let mut bad = img.clone();
        set_entry_cluster(&mut bad, e, c);
        assert_eq!(all(&bad), older, "{c:#x}");
    }
    // A size past the end of the chain, and a length past the most.
    let mut huge = img.clone();
    patch(&mut huge, e.0, e.1 + 28, &u32::MAX.to_le_bytes());
    assert_eq!(all(&huge), Got::Data(table(6000, 2)));
    let hdr = layout(&img).data_start + first - 2;
    for len in [MAX as u32 + 1, u32::MAX] {
        patch(&mut huge, hdr, 24, &len.to_le_bytes());
        assert_eq!(all(&huge), older);
    }
    // The highest generation there is.
    let mut last = img.clone();
    patch(&mut last, hdr, 16, &u64::MAX.to_le_bytes());
    assert_eq!(all(&last), older);
    // A folder with the name of the file: nothing of ours, and not deleted.
    let mut dir = img.clone();
    patch(&mut dir, e.0, e.1 + 11, &[0x10]);
    let (card, mut s) = reopen(&dir);
    let (got, slot) = load(&card, &mut s).unwrap();
    assert_eq!(got, older);
    let slot = slot.unwrap();
    assert_eq!(save(&card, &mut s, slot, b"x"), Err(SdError::Fs));
    assert_eq!(delete(&card, &mut s, APP), Err(SdError::Fs));
}

#[test]
fn a_file_chain_scattered_over_the_fat_stays_bounded() {
    let mut img = saved(&[table(60_000, 1)]);
    let f = read_path(&img, &ap(&img, 0));
    let e = entries(&img, b"SNAKE   AP0")[0];
    let chain: Vec<u32> = (0..f.len() as u32 / 512)
        .map(|i| 30_000 + i + (i % 2) * 8192)
        .collect();
    let mut c = entry_cluster(&img, e);
    while c < 0x0FFF_FFF8 {
        let next = get_fat(&img, c);
        set_fat(&mut img, c, 0);
        c = next;
    }
    put_chain(&mut img, &chain, &f);
    set_entry_cluster(&mut img, e, chain[0]);
    let (card, mut s) = reopen(&img);
    s.usage().unwrap();
    let (got, slot) = load(&card, &mut s).unwrap();
    assert!(got == Got::Data(table(60_000, 1)));
    let slot = save(&card, &mut s, slot.unwrap(), &table(9, 2)).unwrap();
    save(&card, &mut s, slot, &table(65_000, 3)).unwrap();
    delete(&card, &mut s, APP).unwrap();
    assert_eq!(s.usage().unwrap().free_bytes, free_bytes(&card.image()));
    assert_eq!(fat_check(&card.image()), FatCheck::default());
}

#[test]
fn a_large_folder_is_searched_in_steps_and_a_larger_one_is_an_error() {
    // More entries than the most journal segments; the app's file is behind them all.
    for (blocks, ok) in [(300u32, true), (600, false)] {
        let mut img = saved(&[table(50, 1)]);
        let dir = folder_name(&img);
        let mut raw = [b' '; 11];
        raw[..8].copy_from_slice(dir.as_bytes());
        let first = entry_cluster(&img, entries(&img, &raw)[0]);
        let e = entries(&img, b"SNAKE   AP0")[0];
        let mine: [u8; 32] = img.get(e.0)[e.1..e.1 + 32].try_into().unwrap();
        patch(&mut img, e.0, e.1, &[0xE5]);
        let blk = layout(&img).data_start + first - 2;
        let mut b = img.get(blk);
        for e in b.as_chunks_mut::<32>().0 {
            if e[0] == 0 {
                *e = raw_entry(b"\xE5          ", 0x20, 0, 0);
            }
        }
        img.put(blk, &b);
        let mut rest = raw_entry(b"FILLER  TXT", 0x20, 0, 0).repeat(blocks as usize * 16);
        let at = rest.len() - 32;
        rest[at..].copy_from_slice(&mine);
        let chain: Vec<u32> = (30_000..30_000 + blocks).collect();
        put_chain(&mut img, &chain, &rest);
        set_fat(&mut img, first, chain[0]);
        let (card, mut s) = reopen(&img);
        let got = load(&card, &mut s);
        if ok {
            let (got, slot) = got.unwrap();
            assert_eq!(got, Got::Data(table(50, 1)));
            save(&card, &mut s, slot.unwrap(), b"x").unwrap();
            delete(&card, &mut s, APP).unwrap();
        } else {
            // It must not look as if there was nothing.
            assert_eq!(got.err(), Some(SdError::Fs));
            assert_eq!(size(&card, &mut s), Err(SdError::Fs));
        }
    }
}

#[test]
fn every_copy_of_a_file_name_is_deleted() {
    let mut img = saved(&[table(50, 1), table(50, 2)]);
    let e = entries(&img, b"SNAKE   AP1")[0];
    patch(&mut img, e.0, e.1 + 10, b"0");
    let (card, mut s) = reopen(&img);
    delete(&card, &mut s, APP).unwrap();
    assert!(entries(&card.image(), b"SNAKE   AP0").is_empty());
    assert_eq!(fat_check(&card.image()), FatCheck::default());
}

#[test]
fn random_damage_never_panics_or_stretches_a_step() {
    use rand_core::Rng;
    let base = saved(&[table(3000, 1), table(3000, 2)]);
    let l = layout(&base);
    let mut raw = [b' '; 11];
    raw[..8].copy_from_slice(folder_name(&base).as_bytes());
    let dir = l.data_start + entry_cluster(&base, entries(&base, &raw)[0]) - 2;
    let mut targets = vec![l.fat_start, dir];
    for n in [b"SNAKE   AP0", b"SNAKE   AP1"] {
        targets.push(l.data_start + entry_cluster(&base, entries(&base, n)[0]) - 2);
    }
    let mut rng = TestRng(4711);
    let mut loaded = 0;
    for _ in 0..2000 {
        let (card, mut s) = reopen(&base);
        for _ in 0..=rng.next_u32() % 4 {
            let blk = targets[rng.next_u32() as usize % targets.len()];
            let at = rng.next_u32() as usize % 512;
            let v = [0, 1, 0x10, 0xE5, 0xFF, rng.next_u32() as u8][rng.next_u32() as usize % 6];
            patch(&mut card.img.borrow_mut(), blk, at, &[v]);
        }
        let _ = size(&card, &mut s);
        match load(&card, &mut s) {
            // Only tables that were saved, and the older one never without saying so, as long as
            // the newer file can be found.
            Ok((Got::Data(t), slot)) => {
                assert!(t == table(3000, 1) || t == table(3000, 2));
                loaded += 1;
                let _ = save(&card, &mut s, slot.unwrap(), &table(5000, 3));
            }
            Ok((Got::Older(t), slot)) => {
                assert!(t == table(3000, 1) || t == table(3000, 2));
                let _ = save(&card, &mut s, slot.unwrap(), &table(5000, 3));
            }
            _ => {}
        }
        let _ = delete(&card, &mut s, APP);
    }
    assert!(loaded > 100);
}
