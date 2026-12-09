//! QA: the split contacts layout on a T1-shaped littlefs volume (32 x 4096, `/repeater/` left
//! over), attacked with power cuts at every flash operation, ZephCore single-file upgrades of
//! every size, malformed files, and seeded random sequences with reboots, power cuts and
//! downgrade/re-upgrade rewrites of `/contacts3`.
//!
//! The power-cut sweeps try a sample of the cut points (every one in a short run) unless
//! `EM_FULL_SWEEP` is set: `EM_FULL_SWEEP=1 cargo test --release -p em-app --test
//! contacts_split_qa` runs them all.

use std::collections::{BTreeMap, BTreeSet};
use std::vec::Vec;

use em_app::storage::{LfsStore, NoExt, RamBlockDevice};
use embermesh::datastore::{
    CONTACT_RECORD_SIZE as REC, CONTACTS_HEAD_SLOTS as HEAD, CompanionStore, ContactRecord,
    ContactsLayout, paths,
};
use embermesh::prefs::BuildDefaults;
use embermesh::storage::ram::block_on;
use embermesh::storage::{SliceSource, Storage};

type Dev = RamBlockDevice<{ 32 * 4096 }>;
type Lfs = LfsStore<Dev, NoExt>;
type Key = [u8; 32];

fn big<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn person(id: u32, ver: u8) -> ContactRecord {
    let mut pub_key = [0u8; 32];
    for (k, b) in pub_key.iter_mut().enumerate() {
        *b = (k as u8).wrapping_mul(31) ^ (id as u8).wrapping_add(7);
    }
    pub_key[..4].copy_from_slice(&id.to_le_bytes());
    pub_key[31] = 0x5A;
    let mut name = [0u8; 32];
    name[..7].copy_from_slice(&std::format!("p{id:06}").as_bytes()[..7]);
    ContactRecord {
        pub_key,
        name,
        kind: 1,
        flags: 0,
        sync_since: 0,
        out_path_len: 0xFF,
        last_advert_timestamp: 1_700_000_000 + id,
        out_path: [0; 64],
        lastmod: 1_700_000_000 + u32::from(ver),
        gps_lat: 0,
        gps_lon: 0,
    }
}

fn bytes(list: &[ContactRecord]) -> Vec<u8> {
    list.iter().flat_map(ContactRecord::to_bytes).collect()
}

/// T1 files + `/repeater/` + a 2-block loss, `/contacts3` = `contacts3` bytes.
fn volume(contacts3: Option<&[u8]>) -> Dev {
    let (mut s, _) = Lfs::open(Dev::new(), None);
    for (p, d) in [
        ("/_zc_init", Vec::new()),
        ("/adv_blobs", std::vec![0u8; 3600]),
        ("/channels2", std::vec![0u8; 2720]),
        ("/new_prefs", std::vec![0x11u8; 174]),
        ("/_main.id", std::vec![0x22u8; 96]),
        ("/prefs.json", std::vec![b' '; 697]),
        ("/repeater/_main.id", std::vec![0x22; 96]),
        ("/repeater/prefs.json", std::vec![b' '; 700]),
        ("/lost", std::vec![0x33; 8000]),
    ] {
        block_on(s.write_atomic(p, &mut SliceSource::new(&d))).unwrap();
    }
    if let Some(c) = contacts3 {
        block_on(s.write_atomic(paths::CONTACTS, &mut SliceSource::new(c))).unwrap();
    }
    s.into_devices().0
}

struct Booted {
    s: Lfs,
    l: ContactsLayout,
    list: Vec<ContactRecord>,
}

/// Boot as the role does: migrate (an error is kept, as the role logs and goes on), load with
/// duplicate keys skipped.
fn boot(dev: Dev) -> (Booted, Result<(), embermesh::storage::StoreError>) {
    let (mut s, _) = Lfs::open(dev, None);
    let mut l = ContactsLayout::default();
    let mut st = CompanionStore::new(&mut s, BuildDefaults::default());
    let m = block_on(st.migrate_contacts(&mut l));
    let mut list: Vec<ContactRecord> = Vec::new();
    block_on(st.load_contacts(&mut l, |c| {
        if !list.iter().any(|g| g.pub_key == c.pub_key) {
            list.push(c);
        }
        true
    }))
    .unwrap();
    (Booted { s, l, list }, m)
}

fn save(b: &mut Booted, list: &[ContactRecord]) -> Result<u32, embermesh::storage::StoreError> {
    let mut st = CompanionStore::new(&mut b.s, BuildDefaults::default());
    block_on(st.save_contacts(&mut b.l, |i| list.get(i as usize).cloned()))
}

fn keys(l: &[ContactRecord]) -> BTreeSet<Key> {
    l.iter().map(|c| c.pub_key).collect()
}

fn ops(d: &Dev) -> u32 {
    d.writes + d.erases
}

/// Cut at every flash operation of `run`; after each cut the node reboots (migrate, load) and
/// must hold every key of `must` and none outside `may`, then save `after` and reload it.
fn sweep(
    base: &Dev,
    must: &BTreeSet<Key>,
    may: &BTreeSet<Key>,
    run: impl Fn(&mut Booted),
    label: &str,
) {
    let (mut pb, _) = boot(base.clone());
    run(&mut pb);
    let total = ops(&pb.s.into_devices().0) - ops(base);
    assert!(total > 0, "{label}: no flash op");
    for cut in cut_points(total) {
        let mut dev = base.clone();
        dev.fail_after = Some(cut);
        let (mut b, _) = boot(dev);
        // boot's own ops count against the budget as well; the sweep covers them too
        run(&mut b);
        let (mut dev, _) = b.s.into_devices();
        dev.fail_after = None;
        let (mut b, m) = boot(dev);
        assert!(m.is_ok(), "{label} cut {cut}: migrate after cut: {m:?}");
        let got = keys(&b.list);
        assert_eq!(got.len(), b.list.len(), "{label} cut {cut}: dup after load");
        for k in must {
            assert!(
                got.contains(k),
                "{label} cut {cut}: lost contact {:02x?}",
                &k[..4]
            );
        }
        assert!(got.is_subset(may), "{label} cut {cut}: foreign contact");
        let l = b.list.clone();
        assert!(
            save(&mut b, &l).is_ok(),
            "{label} cut {cut}: save after cut"
        );
        let (b2, m) = boot(b.s.into_devices().0);
        assert!(m.is_ok());
        assert_eq!(b2.list, l, "{label} cut {cut}: reload after save");
    }
}

/// The cut points a sweep tries: every one with `EM_FULL_SWEEP` set, else about 40 spread over
/// the whole run (a stride that changes with the run's length, so different runs hit
/// different offsets) plus the first and last few, which keeps the debug-build CI run short.
fn cut_points(total: u32) -> Vec<u32> {
    if std::env::var_os("EM_FULL_SWEEP").is_some() || total <= 48 {
        return (0..=total).collect();
    }
    let stride = (total / 40).max(1);
    let mut v: Vec<u32> = (0..=total).step_by(stride as usize).collect();
    v.extend((0..4).chain(total.saturating_sub(4)..=total));
    v.extend(
        (1..=total)
            .step_by(stride as usize)
            .map(|c| (c + total % stride).min(total)),
    );
    v.sort_unstable();
    v.dedup();
    v
}

fn people(n: usize) -> Vec<ContactRecord> {
    (0..n as u32).map(|i| person(i, 0)).collect()
}

#[test]
fn zephcore_single_file_migration_power_cut_sweep() {
    big(|| {
        for n in [108, 135, 350] {
            let list = people(n);
            let base = volume(Some(&bytes(&list)));
            let all = keys(&list);
            sweep(&base, &all, &all, |_| {}, &std::format!("zc{n}"));
        }
    });
}

#[test]
fn steady_save_power_cut_sweeps() {
    big(|| {
        let list = people(350);
        let (mut b, m) = boot(volume(Some(&bytes(&list))));
        assert!(m.is_ok());
        assert_eq!(b.list, list);
        save(&mut b, &list).unwrap();
        let base = b.s.into_devices().0;
        let old = keys(&list);
        // remove slot 0, remove slot 200, append to 352, overwrite a high slot
        let mut l0 = list.clone();
        l0.remove(0);
        let mut l200 = list.clone();
        l200.remove(200);
        let mut l352 = list.clone();
        l352.push(person(1000, 0));
        l352.push(person(1001, 0));
        let mut lmod = list.clone();
        lmod[300] = person(300, 9);
        for (name, nl) in [
            ("rm0", l0),
            ("rm200", l200),
            ("add2", l352),
            ("mod300", lmod),
        ] {
            let mut may = old.clone();
            may.extend(keys(&nl));
            let must: BTreeSet<Key> = old.intersection(&keys(&nl)).copied().collect();
            let nl2 = nl.clone();
            sweep(
                &base,
                &must,
                &may,
                move |b| {
                    let _ = save(b, &nl2);
                },
                name,
            );
        }
    });
}

/// Odd sizes of the single file: no panic, every whole record survives.
#[test]
fn malformed_zephcore_files_keep_every_whole_record() {
    big(|| {
        let list = people(330);
        let full = bytes(&list);
        let cases: [(&str, Vec<u8>, usize); 6] = [
            ("empty", Vec::new(), 0),
            ("151", full[..151].to_vec(), 0),
            ("153", full[..153].to_vec(), 1),
            ("107+half", full[..107 * REC + 70].to_vec(), 107),
            ("200+1", full[..200 * REC + 1].to_vec(), 200),
            ("329+151", full[..329 * REC + 151].to_vec(), 329),
        ];
        for (name, data, whole) in cases {
            let (mut b, m) = boot(volume(Some(&data)));
            assert!(m.is_ok(), "{name}: {m:?}");
            assert_eq!(b.list, list[..whole], "{name}: loaded");
            let l = b.list.clone();
            assert!(save(&mut b, &l).is_ok(), "{name}: save");
            let (b2, _) = boot(b.s.into_devices().0);
            assert_eq!(b2.list, l, "{name}: reload");
        }
    });
}

/// More records than the layout can hold: must not panic, must not lose what it keeps loading.
#[test]
fn oversize_zephcore_file_does_not_panic_or_corrupt() {
    big(|| {
        for n in [352usize, 380, 400, 420] {
            let list = people(n);
            let (b, m) = boot(volume(Some(&bytes(&list))));
            std::println!("oversize {n}: migrate {m:?}, loaded {}", b.list.len());
            // whatever loaded is a prefix-consistent subset and reloading is stable
            for c in &b.list {
                assert!(list.contains(c));
            }
            let l = b.list.clone();
            let (b2, _) = boot(b.s.into_devices().0);
            assert_eq!(keys(&b2.list), keys(&l), "{n}: stable across reboot");
        }
    });
}

/// ZephCore rewrites `/contacts3`: head records it saw (<= HEAD) plus `extra` new ones.
fn zephcore_rewrite(b: &mut Booted, extra: &[ContactRecord], rng: &mut Rng) -> BTreeSet<Key> {
    let len = block_on(b.s.len(paths::CONTACTS)).unwrap() as usize;
    let mut buf = std::vec![0u8; len];
    block_on(b.s.read(paths::CONTACTS, 0, &mut buf)).unwrap();
    let mut recs: Vec<ContactRecord> = buf
        .as_chunks::<REC>()
        .0
        .iter()
        .map(ContactRecord::from_bytes)
        .take(HEAD)
        .collect();
    // ZephCore may also drop some
    if rng.below(3) == 0 && !recs.is_empty() {
        let i = rng.below(recs.len());
        recs.remove(i);
    }
    recs.extend_from_slice(extra);
    let d = bytes(&recs);
    if block_on(b.s.write_atomic(paths::CONTACTS, &mut SliceSource::new(&d))).is_err() {
        // ZephCore itself could not write this much here: its old file stays.
        return keys(&[]);
    }
    keys(&recs)
}

fn run_random(seed: u64, steps: usize) {
    let mut rng = Rng(seed);
    let mut next_id = 0u32;
    let (mut b, _) = boot(volume(None));
    let mut list: Vec<ContactRecord> = Vec::new();
    // `durable`: keys that a previous successful save made durable and nothing deleted since.
    let mut durable: BTreeSet<Key> = BTreeSet::new();
    let mut ver = 1u8;
    for step in 0..steps {
        let tag = std::format!("seed {seed} step {step}");
        match rng.below(10) {
            0..=3 => {
                // adds, up to 352
                for _ in 0..1 + rng.below(40) {
                    if list.len() < 352 {
                        list.push(person(next_id, 0));
                        next_id += 1;
                    }
                }
            }
            4 | 5 if !list.is_empty() => {
                // delete low / high / random
                let i = match rng.below(3) {
                    0 => 0,
                    1 => list.len() - 1,
                    _ => rng.below(list.len()),
                };
                list.remove(i);
                if rng.below(2) == 0 && !list.is_empty() {
                    let i = rng.below(list.len());
                    list.remove(i);
                }
            }
            6 if !list.is_empty() => {
                // path reset / edit in place
                ver = ver.wrapping_add(1);
                let i = rng.below(list.len());
                let id = u32::from_le_bytes(list[i].pub_key[..4].try_into().unwrap());
                list[i] = person(id, ver);
            }
            7 if rng.below(8) == 0 => {
                // overwrite-oldest when full: replace slot in place by a new contact
                if !list.is_empty() {
                    let i = rng.below(list.len());
                    list[i] = person(next_id, 0);
                    next_id += 1;
                }
            }
            _ => {}
        }
        // save, sometimes with a power cut inside
        let r = rng.below(6);
        if r == 0 {
            let (mut dev, _) = b.s.into_devices();
            let mut snapshot = dev.clone();
            snapshot.fail_after = Some(rng.below(400) as u32);
            dev.fail_after = None;
            b = boot_noerr(dev).0;
            let (mut cb, _) = boot_noerr(snapshot);
            let _ = save(&mut cb, &list);
            let (mut dev, _) = cb.s.into_devices();
            dev.fail_after = None;
            let (cb, m) = boot(dev);
            assert!(m.is_ok(), "{tag}: migrate after cut {m:?}");
            let got = keys(&cb.list);
            assert_eq!(got.len(), cb.list.len(), "{tag}: dup");
            let newk = keys(&list);
            for k in durable.intersection(&newk) {
                assert!(got.contains(k), "{tag}: lost saved contact after power cut");
            }
            let mut may = durable.clone();
            may.extend(newk);
            assert!(got.is_subset(&may), "{tag}: foreign contact");
            // the cut branch is discarded; the main branch keeps going
        } else if r == 1 {
            // reboot: reload must equal what was last saved (here: save first)
            save(&mut b, &list).unwrap_or_else(|e| panic!("{tag}: save {e:?} at {}", list.len()));
            let dev = b.s.into_devices().0;
            let (nb, m) = boot(dev);
            assert!(m.is_ok(), "{tag}: {m:?}");
            assert_eq!(nb.list, list, "{tag}: reboot changed the set");
            b = nb;
            durable = keys(&list);
        } else if r == 2 {
            // downgrade: ZephCore rewrites /contacts3 only, then re-upgrade
            save(&mut b, &list).unwrap_or_else(|e| panic!("{tag}: save {e:?}"));
            let chunk_keys: BTreeSet<Key> = keys(&list[list.len().min(HEAD)..]);
            let mut extra = Vec::new();
            if rng.below(2) == 0 {
                for _ in 0..rng.below(60) {
                    extra.push(person(next_id, 0));
                    next_id += 1;
                }
            }
            let zc = zephcore_rewrite(&mut b, &extra, &mut rng);
            let (nb, m) = boot(b.s.into_devices().0);
            assert!(m.is_ok(), "{tag}: re-upgrade migrate {m:?}");
            let got = keys(&nb.list);
            assert_eq!(got.len(), nb.list.len(), "{tag}: dup keys");
            for k in chunk_keys.iter().chain(zc.iter()) {
                assert!(got.contains(k), "{tag}: lost contact on re-upgrade");
            }
            b = nb;
            list = b.list.clone();
            // may be >352 with stale duplicates is impossible (dedup) but may exceed cap
            while list.len() > 352 {
                list.pop();
            }
            durable = keys(&list);
            let _ = save(&mut b, &list);
        } else if r == 3 {
            // factory reset: format contacts
            if rng.below(6) == 0 {
                for p in std::iter::once(paths::CONTACTS.to_string()).chain(
                    (1..=embermesh::datastore::MAX_CONTACT_CHUNKS as u8).map(|j| {
                        embermesh::datastore::contacts_chunk_path(j)
                            .as_str()
                            .to_string()
                    }),
                ) {
                    let _ = block_on(b.s.remove(&p));
                }
                let (nb, _) = boot(b.s.into_devices().0);
                assert!(nb.list.is_empty(), "{tag}: contacts after wipe");
                b = nb;
                list.clear();
                durable.clear();
            }
        } else if let Err(e) = save(&mut b, &list) {
            panic!("{tag}: save of {} contacts failed: {e:?}", list.len());
        } else {
            durable = keys(&list);
        }
    }
    let _ = BTreeMap::<u8, u8>::new();
}

fn boot_noerr(dev: Dev) -> (Booted, ()) {
    // boot without migration so the injected fault budget goes into the save under test
    let (mut s, _) = Lfs::open(dev, None);
    let mut l = ContactsLayout::default();
    let mut list = Vec::new();
    let mut st = CompanionStore::new(&mut s, BuildDefaults::default());
    block_on(st.load_contacts(&mut l, |c| {
        list.push(c);
        true
    }))
    .unwrap();
    (Booted { s, l, list }, ())
}

#[test]
fn random_sequences_with_reboots_cuts_and_downgrades() {
    big(|| {
        for seed in 1..=12u64 {
            run_random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1, 120);
        }
    });
}
