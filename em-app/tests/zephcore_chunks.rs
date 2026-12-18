//! The contacts files this firmware writes, byte for byte against ZephCore 1.19.1's own chunk
//! code (`ZephyrFsChunks.c`, run on the host by `zephcore_chunks/oracle.cpp`; the expected
//! output is `zephcore_chunks/golden.txt`, rebuilt with `zephcore_chunks/build.sh`).
//!
//! Each scenario prints every contacts file as `name size fnv1a64`, and the two outputs must
//! be equal: the same files, in the same sizes, with the same bytes.

use std::fmt::Write as _;
use std::string::String;
use std::vec::Vec;

use em_app::storage::{LfsStore, NoExt, RamBlockDevice};
use embermesh::datastore::{CompanionStore, ContactRecord, paths};
use embermesh::prefs::BuildDefaults;
use embermesh::storage::ram::block_on;
use embermesh::storage::{SliceSource, Storage};

type Dev = RamBlockDevice<{ 64 * 4096 }>;
type Store = CompanionStore<LfsStore<Dev, NoExt>>;

/// The oracle's record: byte `k` is `k * 13 + rev * 31`, the key starts with the id, a kind that
/// is not "none", and the unused byte zero.
fn person(id: u32, rev: u8) -> ContactRecord {
    let mut b = [0u8; 152];
    for (k, x) in b.iter_mut().enumerate() {
        *x = (k as u8)
            .wrapping_mul(13)
            .wrapping_add(rev.wrapping_mul(31));
    }
    b[..4].copy_from_slice(&id.to_le_bytes());
    b[64] = 1 + (id % 3) as u8;
    b[66] = 0;
    ContactRecord::from_bytes(&b)
}

fn people(n: u32, rev: u8) -> Vec<ContactRecord> {
    (0..n).map(|i| person(i, rev)).collect()
}

fn store() -> Store {
    let (s, _) = LfsStore::<Dev, NoExt>::open(Dev::new(), None);
    CompanionStore::new(s, BuildDefaults::default())
}

fn save(s: &mut Store, l: &[ContactRecord]) {
    block_on(s.save_contacts(|i| l.get(i as usize).cloned())).expect("save");
}

fn write_single(s: &mut Store, l: &[ContactRecord]) {
    let bytes: Vec<u8> = l.iter().flat_map(ContactRecord::to_bytes).collect();
    block_on(
        s.storage()
            .write_atomic(paths::CONTACTS, &mut SliceSource::new(&bytes)),
    )
    .expect("write");
}

fn fnv(d: &[u8]) -> u64 {
    d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn dump(out: &mut String, s: &mut Store, name: &str) {
    writeln!(out, "== {name}").unwrap();
    let mut names: Vec<String> = (0..40).map(|i| std::format!("/contacts3.{i:03}")).collect();
    names.push(paths::CONTACTS.into());
    names.push(paths::CONTACTS_MIG.into());
    for n in names {
        let Ok(len) = block_on(s.storage().len(&n)) else {
            continue;
        };
        let mut d = std::vec![0u8; len as usize];
        if len > 0 {
            assert_eq!(block_on(s.storage().read(&n, 0, &mut d)), Ok(len as usize));
        }
        writeln!(out, "{} {len} {:016x}", &n[1..], fnv(&d)).unwrap();
    }
}

fn scenarios() -> String {
    let mut out = String::new();
    let mut s = store();
    save(&mut s, &people(350, 0));
    dump(&mut out, &mut s, "save350");
    let mut l = people(350, 0);
    l[200] = person(200, 3);
    save(&mut s, &l);
    dump(&mut out, &mut s, "save350_edit200");
    let mut l = people(350, 0);
    l.remove(3);
    save(&mut s, &l);
    dump(&mut out, &mut s, "save349_delete3");
    save(&mut s, &people(20, 0));
    dump(&mut out, &mut s, "save20");
    save(&mut s, &[]);
    dump(&mut out, &mut s, "save0");
    save(&mut s, &people(52, 0));
    dump(&mut out, &mut s, "save52");
    for n in [0u32, 1, 26, 27, 350, 500] {
        let mut s = store();
        write_single(&mut s, &people(n, 0));
        block_on(s.migrate_contacts()).expect("migrate");
        dump(&mut out, &mut s, &std::format!("migrate{n}"));
    }
    let mut s = store();
    save(&mut s, &people(60, 1));
    write_single(&mut s, &people(30, 2));
    block_on(s.migrate_contacts()).expect("migrate");
    dump(&mut out, &mut s, "stale");
    out
}

#[test]
fn files_equal_zephcores_byte_for_byte() {
    let got = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(scenarios)
        .unwrap()
        .join()
        .unwrap();
    let want = include_str!("zephcore_chunks/golden.txt");
    // `assert!`, not `assert_eq!`: the output is long.
    assert!(got == want, "the files differ from ZephCore's:\n{got}");
}

// ---- power-cut states of a migration, loaded and migrated by both firmwares -------------------

/// Contents of the contacts files as ids of `person(id, 0)` records, as the oracle reads them.
fn ranges(data: &[u8]) -> String {
    assert_eq!(
        data.len() % 152,
        0,
        "a partial record cannot be written as ids"
    );
    let ids: Vec<u32> = data
        .as_chunks::<152>()
        .0
        .iter()
        .map(|r| {
            let id = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
            assert_eq!(*r, person(id, 0).to_bytes(), "not a person(id, 0) record");
            id
        })
        .collect();
    if ids.is_empty() {
        return "-".into();
    }
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < ids.len() {
        let mut j = i;
        while j + 1 < ids.len() && ids[j + 1] == ids[j] + 1 {
            j += 1;
        }
        out.push(std::format!("{}-{}", ids[i], ids[j]));
        i = j + 1;
    }
    out.join(" ")
}

fn candidate_names() -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for i in 0..40 {
        v.push(std::format!("contacts3.{i:03}"));
        v.push(std::format!("contacts3.{i:03}.tmp"));
    }
    v.push("contacts3".into());
    v.push("contacts3.mig".into());
    v
}

fn file_bytes(s: &mut LfsStore<Dev, NoExt>, name: &str) -> Option<Vec<u8>> {
    let path = std::format!("/{name}");
    let len = block_on(s.len(&path)).ok()? as usize;
    let mut d = std::vec![0u8; len];
    if len > 0 {
        assert_eq!(block_on(s.read(&path, 0, &mut d)), Ok(len));
    }
    Some(d)
}

/// The states a power cut leaves in the migration of a 120-contact `contacts3`: every cut of
/// the device, as the files.
fn cut_states() -> Vec<Vec<(String, Vec<u8>)>> {
    let list = people(120, 0);
    let (s, _) = LfsStore::<Dev, NoExt>::open(Dev::new(), None);
    let mut c = CompanionStore::new(s, BuildDefaults::default());
    write_single(&mut c, &list);
    let base = c.into_storage().into_devices().0;
    let (w0, e0) = (base.writes, base.erases);
    let (mut s, _) = LfsStore::<Dev, NoExt>::open(base.clone(), None);
    block_on(CompanionStore::new(&mut s, BuildDefaults::default()).migrate_contacts()).unwrap();
    let total = {
        let (d, _) = s.into_devices();
        (d.writes - w0) + (d.erases - e0)
    };
    let mut out: Vec<Vec<(String, Vec<u8>)>> = Vec::new();
    for cut in 0..=total {
        let mut dev = base.clone();
        dev.fail_after = Some(cut);
        let (s, _) = LfsStore::<Dev, NoExt>::open(dev, None);
        let mut c = CompanionStore::new(s, BuildDefaults::default());
        let _ = block_on(c.migrate_contacts());
        let (mut dev, _) = c.into_storage().into_devices();
        dev.fail_after = None;
        let (s, _) = LfsStore::<Dev, NoExt>::open(dev, None);
        let mut c = CompanionStore::new(s, BuildDefaults::default());
        let files: Vec<(String, Vec<u8>)> = candidate_names()
            .into_iter()
            .filter_map(|n| file_bytes(c.storage(), &n).map(|d| (n, d)))
            .collect();
        if !out.contains(&files) {
            out.push(files);
        }
    }
    out
}

fn states_text(states: &[Vec<(String, Vec<u8>)>]) -> String {
    let mut out = String::new();
    for (n, files) in states.iter().enumerate() {
        writeln!(out, "state {n}").unwrap();
        for (name, d) in files {
            writeln!(out, "file {name} {}", ranges(d)).unwrap();
        }
        writeln!(out, "end").unwrap();
    }
    out
}

/// ids of the records, as the oracle prints them.
fn id_ranges(list: &[ContactRecord]) -> String {
    let ids: Vec<u32> = list
        .iter()
        .map(|c| u32::from_le_bytes([c.pub_key[0], c.pub_key[1], c.pub_key[2], c.pub_key[3]]))
        .collect();
    let mut out = String::new();
    let mut i = 0;
    while i < ids.len() {
        let mut j = i;
        while j + 1 < ids.len() && ids[j + 1] == ids[j] + 1 {
            j += 1;
        }
        write!(out, " {}-{}", ids[i], ids[j]).unwrap();
        i = j + 1;
    }
    out
}

fn load_ids(c: &mut CompanionStore<LfsStore<Dev, NoExt>>) -> String {
    let mut got = Vec::new();
    block_on(c.load_contacts(|r| {
        got.push(r);
        true
    }))
    .unwrap();
    id_ranges(&got)
}

/// What this firmware prints for a state, in the oracle's format: its load, the files its
/// migration leaves, and the load after it.
fn ours(files: &[(String, Vec<u8>)], n: usize) -> String {
    let mut dev = Dev::new();
    {
        let (s, _) = LfsStore::<Dev, NoExt>::open(dev, None);
        let mut c = CompanionStore::new(s, BuildDefaults::default());
        for (name, d) in files {
            let path = std::format!("/{name}");
            block_on(c.storage().write_in_place(&path, &mut SliceSource::new(d))).unwrap();
        }
        dev = c.into_storage().into_devices().0;
    }
    let (s, _) = LfsStore::<Dev, NoExt>::open(dev, None);
    let mut c = CompanionStore::new(s, BuildDefaults::default());
    let mut out = std::format!("== state {n}\nload{}\n", load_ids(&mut c));
    block_on(c.migrate_contacts()).unwrap();
    for name in candidate_names() {
        if let Some(d) = file_bytes(c.storage(), &name) {
            writeln!(out, "file {name} {} {:016x}", d.len(), fnv(&d)).unwrap();
        }
    }
    writeln!(out, "after{}", load_ids(&mut c)).unwrap();
    out
}

/// Writes `cut_states.txt` (for `zephcore_chunks/build.sh`) when `EM_ZC_EMIT` names the path.
#[test]
#[ignore = "regenerates cut_states.txt; see zephcore_chunks/build.sh"]
fn emit_cut_states() {
    let path = std::env::var("EM_ZC_EMIT").expect("EM_ZC_EMIT=<path of cut_states.txt>");
    let text = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(|| states_text(&cut_states()))
        .unwrap()
        .join()
        .unwrap();
    std::fs::write(path, text).unwrap();
}

/// Each state a power cut leaves in a migration, loaded and migrated by ZephCore's C code and
/// by this firmware, gives the same list before and after and the same files.
#[test]
fn migration_cut_states_load_and_migrate_as_zephcore_does() {
    let (text, mine) = std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(|| {
            let states = cut_states();
            let mine: String = states.iter().enumerate().map(|(n, f)| ours(f, n)).collect();
            (states_text(&states), mine)
        })
        .unwrap()
        .join()
        .unwrap();
    assert!(
        text == include_str!("zephcore_chunks/cut_states.txt"),
        "the cut states changed: regenerate cut_states.txt and cut_golden.txt"
    );
    let want = include_str!("zephcore_chunks/cut_golden.txt");
    assert!(
        mine == want,
        "differs from ZephCore's:\n{mine}\n---\n{want}"
    );
}
