//! The companion role saving 350 contacts on a Heltec T1-shaped littlefs volume (32 blocks of
//! 4 KiB, the real fixed files), through the app protocol and the real save path: a burst of
//! adds, a reboot that reloads them all, an upgrade from ZephCore's single-file `contacts3`,
//! and an update that rewrites only the one file holding the contact. Also on the fullest real
//! volume: a `/repeater/` directory left from a repeater image and 2 blocks littlefs lost to a
//! superblock expansion.

use std::boxed::Box;
use std::string::{String, ToString};
use std::vec::Vec;

use em_app::storage::{LfsStore, NoExt, RamBlockDevice};
use embermesh::cli::CliCaps;
use embermesh::datastore::{
    CONTACT_RECORD_SIZE, CONTACTS_CHUNK_SLOTS, CONTACTS_HEAD_SLOTS, CompanionStore, ContactRecord,
    contacts_chunk_path, paths,
};
use embermesh::link::{CompanionLink, Frame, LinkBusy, LinkEvent};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use embermesh::role::{BootCfg, BootInPlace, MeshEvent, Persist, Role, Step, perform};
use embermesh::roles::companion::CompanionRole;
use embermesh::storage::ram::block_on;
use embermesh::storage::{
    FreeBlocks, Patch, SliceSource, Storage, StorageUsage, StoreError, WriteSource,
};
use embermesh::testkit::{ManualRtc, QueueRadio, Rig, XorShiftRng};
use meshcore::companion::*;
use meshcore::identity::LocalIdentity;
use meshcore::rng::{CryptoRng, Rng};

type Dev = RamBlockDevice<{ 32 * 4096 }>;
type Lfs = LfsStore<Dev, NoExt>;
/// The shipped nRF52840 companion: 350 contacts plus the anonymous slots.
type Comp = CompanionRole<QueueRadio<32>>;

const CONTACTS: usize = 350;

struct TestCrypto(XorShiftRng);
impl Rng for TestCrypto {
    fn fill_bytes(&mut self, d: &mut [u8]) {
        self.0.fill_bytes(d);
    }
}
impl CryptoRng for TestCrypto {}

/// The littlefs store, logging the path of every call that changes the volume.
struct Spy {
    inner: Lfs,
    log: Vec<String>,
}

impl Storage for Spy {
    async fn read(&mut self, path: &str, offset: u32, buf: &mut [u8]) -> Result<usize, StoreError> {
        self.inner.read(path, offset, buf).await
    }
    async fn len(&mut self, path: &str) -> Result<u32, StoreError> {
        self.inner.len(path).await
    }
    async fn write_atomic<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.log.push(path.to_string());
        self.inner.write_atomic(path, src).await
    }
    async fn write_in_place<S: WriteSource>(
        &mut self,
        path: &str,
        src: &mut S,
    ) -> Result<(), StoreError> {
        self.log.push(path.to_string());
        self.inner.write_in_place(path, src).await
    }
    async fn write_at(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), StoreError> {
        self.log.push(path.to_string());
        self.inner.write_at(path, offset, data).await
    }
    async fn patch_file(&mut self, path: &str, patches: &[Patch<'_>]) -> Result<(), StoreError> {
        self.log.push(path.to_string());
        self.inner.patch_file(path, patches).await
    }
    async fn truncate(&mut self, path: &str, len: u32) -> Result<(), StoreError> {
        self.log.push(path.to_string());
        self.inner.truncate(path, len).await
    }
    fn atomic_replace_preferred(&self, path: &str) -> bool {
        self.inner.atomic_replace_preferred(path)
    }
    async fn usage(&mut self) -> Result<StorageUsage, StoreError> {
        self.inner.usage().await
    }
    async fn free_blocks(&mut self, path: &str) -> Result<Option<FreeBlocks>, StoreError> {
        self.inner.free_blocks(path).await
    }
    async fn remove(&mut self, path: &str) -> Result<(), StoreError> {
        self.log.push(path.to_string());
        self.inner.remove(path).await
    }
    async fn format(&mut self) -> Result<(), StoreError> {
        self.log.push("format".to_string());
        self.inner.format().await
    }
}

/// The phone: always connected, never busy.
#[derive(Default)]
struct App {
    rx: Vec<Frame>,
    got: Vec<Vec<u8>>,
    events: Vec<LinkEvent>,
}

impl CompanionLink for App {
    fn is_connected(&self) -> bool {
        true
    }
    fn is_write_busy(&self) -> bool {
        false
    }
    fn try_send(&mut self, frame: &[u8]) -> Result<(), LinkBusy> {
        self.got.push(frame.to_vec());
        Ok(())
    }
    fn try_recv(&mut self) -> Option<Frame> {
        (!self.rx.is_empty()).then(|| self.rx.remove(0))
    }
    fn take_event(&mut self) -> Option<LinkEvent> {
        self.events.pop()
    }
}

struct Node {
    role: Box<Comp>,
    rig: Rig,
    app: App,
    store: Spy,
    t: u32,
    /// Saves that failed; a test that expects none checks it is empty (`step` asserts it
    /// unless `failures_expected`).
    failed: Vec<StoreError>,
    failures_expected: bool,
}

impl Node {
    /// Boots the companion on `dev` as the firmware does (boot, then the first room check).
    fn boot(dev: Dev) -> Self {
        let (inner, _) = Lfs::open(dev, None);
        let mut store = Spy {
            inner,
            log: Vec::new(),
        };
        let cfg = BootCfg {
            firmware_version: "v1.19.0-zephcore",
            build_date: "9 Dec 2026",
            manufacturer: "test",
            build: BuildDefaults::default(),
            cli_caps: CliCaps::repeater(),
            build_epoch: 0,
            adv_blob_slots: 20,
        };
        let mut rig = Rig::new();
        rig.rtc = ManualRtc(1_700_000_000);
        rig.rng = XorShiftRng(5);
        let mut app = App::default();
        app.events.push(LinkEvent::Connected);
        let mut role = Box::new(Comp::blank(QueueRadio::new()));
        {
            let mut sys = rig.sys();
            sys.link = &mut app;
            block_on(role.boot_in_place(
                &mut store,
                &cfg,
                &mut sys,
                &mut TestCrypto(XorShiftRng(77)),
            ))
            .expect("boot");
        }
        block_on(role.prime_storage(&mut store));
        let mut n = Self {
            role,
            rig,
            app,
            store,
            t: 0,
            failed: Vec::new(),
            failures_expected: false,
        };
        n.step();
        n.app.got.clear();
        n
    }

    /// One step, with the saves it asks for performed as the firmware does.
    fn step(&mut self) {
        self.rig.clock.set(self.t);
        for ev in [MeshEvent::LINK_RX, MeshEvent::TIMER] {
            let fx = {
                let mut sys = self.rig.sys();
                sys.link = &mut self.app;
                self.role.on_event(ev, &mut sys)
            };
            if !fx.save.is_empty() || fx.blob_read.is_some() || fx.factory_reset {
                let step = Step {
                    save: fx.save,
                    factory_reset: fx.factory_reset,
                    halt: None,
                    blob_read: fx.blob_read,
                    dump_log: false,
                };
                let r = block_on(perform(&mut *self.role, &step, &mut self.store));
                if let Err(e) = r.save {
                    assert!(self.failures_expected, "save failed: {e:?}");
                    self.failed.push(e.error);
                }
            }
        }
    }

    fn send(&mut self, frame: &[u8]) {
        self.app
            .rx
            .push(Frame::from_slice(frame).expect("frame fits"));
        self.t += 20;
        self.step();
    }

    /// Lets the lazy contacts write fall due and run.
    fn settle(&mut self) {
        self.t += 6000;
        self.step();
    }

    /// The contacts as the app reads them (`CMD_GET_CONTACTS`).
    fn dump(&mut self) -> Vec<Vec<u8>> {
        self.app.got.clear();
        self.send(&[CMD_GET_CONTACTS]);
        for _ in 0..2000 {
            if self
                .app
                .got
                .iter()
                .any(|f| f[0] == RESP_CODE_END_OF_CONTACTS)
            {
                break;
            }
            self.t += 5;
            self.step();
        }
        let got = core::mem::take(&mut self.app.got);
        assert!(got.iter().any(|f| f[0] == RESP_CODE_END_OF_CONTACTS));
        got.into_iter()
            .filter(|f| f[0] == RESP_CODE_CONTACT)
            .collect()
    }

    fn free(&mut self) -> u32 {
        block_on(self.store.free_blocks(paths::CONTACTS))
            .unwrap()
            .unwrap()
            .free
    }

    fn file(&mut self, path: &str) -> Option<Vec<u8>> {
        let len = block_on(self.store.len(path)).ok()? as usize;
        let mut v = vec![0u8; len];
        assert_eq!(block_on(self.store.read(path, 0, &mut v)), Ok(len));
        Some(v)
    }

    fn shut_down(self) -> Dev {
        self.store.inner.into_devices().0
    }
}

fn key(i: usize) -> [u8; 32] {
    LocalIdentity::generate(&mut TestCrypto(XorShiftRng(1000 + i as u64)))
        .identity()
        .pub_key
}

/// `CMD_ADD_UPDATE_CONTACT` for contact `i` with a path of `hops` bytes.
fn add_contact(i: usize, hops: u8) -> Vec<u8> {
    let mut f = vec![CMD_ADD_UPDATE_CONTACT];
    f.extend_from_slice(&key(i));
    f.extend_from_slice(&[1, 0, hops]);
    let mut path = [0u8; 64];
    if hops != 0xFF {
        path[..usize::from(hops)].fill(0x42);
    }
    f.extend_from_slice(&path);
    let mut name = [0u8; 32];
    name[..8].copy_from_slice(format!("c{i:07}").as_bytes());
    f.extend_from_slice(&name);
    f.extend_from_slice(&(1_700_000_000u32 + i as u32).to_le_bytes());
    f
}

/// A ZephCore `contacts3` of `n` contacts.
fn zephcore_contacts(n: usize) -> Vec<u8> {
    (0..n)
        .flat_map(|i| {
            let mut name = [0u8; 32];
            name[..8].copy_from_slice(format!("z{i:07}").as_bytes());
            ContactRecord {
                pub_key: key(i),
                name,
                kind: 1,
                flags: 0,
                sync_since: 0,
                out_path_len: 0xFF,
                last_advert_timestamp: 1_699_000_000 + i as u32,
                out_path: [0; 64],
                lastmod: 1_699_000_100 + i as u32,
                gps_lat: 0,
                gps_lon: 0,
            }
            .to_bytes()
        })
        .collect()
}

/// A T1 volume: the files the companion does not write at boot, at their real sizes (it writes
/// the identity and `prefs.json` itself). With `worst`, also the `/repeater/` directory of a
/// former repeater and 2 lost blocks. `contacts3` holds `zephcore` if given.
fn t1_volume(worst: bool, zephcore: Option<&[u8]>) -> Dev {
    let (mut s, _) = Lfs::open(Dev::new(), None);
    let mut files: Vec<(&str, Vec<u8>)> = vec![
        ("/_zc_init", Vec::new()),
        ("/adv_blobs", vec![0; 3600]),
        ("/channels2", vec![0; 2720]),
        ("/new_prefs", vec![0x11; 174]),
    ];
    if worst {
        files.push(("/repeater/_main.id", vec![0x22; 96]));
        files.push(("/repeater/prefs.json", vec![b' '; 700]));
        // 8,000 bytes take exactly 2 blocks with the CTZ pointers.
        files.push(("/lost", vec![0x33; 8000]));
    }
    if let Some(c) = zephcore {
        files.push((paths::CONTACTS, c.to_vec()));
    }
    for (path, data) in &files {
        block_on(s.write_atomic(path, &mut SliceSource::new(data))).unwrap();
    }
    let b = BuildDefaults::default();
    let mut prefs = NodePrefs::companion(&b);
    prefs.v_contact_enabled = 0;
    block_on(CompanionStore::new(&mut s, b).save_prefs(&prefs)).unwrap();
    s.into_devices().0
}

fn chunk_paths() -> Vec<String> {
    (0..=embermesh::datastore::MAX_CONTACT_CHUNKS as u8)
        .map(|j| contacts_chunk_path(j).as_str().to_string())
        .collect()
}

fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// 350 adds in a burst, saved by the lazy writes along the way, all kept across a reboot; then
/// an update of one contact rewrites only the file that holds it.
fn burst_reboot_update(worst: bool) {
    let mut n = Node::boot(t1_volume(worst, None));
    let used = 32 - n.free();
    // The real T1 dump: 7 blocks before contacts; a former repeater adds 4, and 2 can be lost.
    assert_eq!(used, if worst { 7 + 4 + 2 } else { 7 }, "fixed overhead");
    for i in 0..CONTACTS {
        n.send(&add_contact(i, 0xFF));
        let reply = n.app.got.pop().expect("a reply");
        assert_eq!(reply[0], RESP_CODE_OK, "add {i} refused");
        n.app.got.clear();
        if i % 50 == 49 {
            n.settle();
        }
    }
    n.settle();
    assert_eq!(n.role.num_contacts(), CONTACTS);
    // The head is a ZephCore contacts3 of the first slots; the rest is in overflow files.
    assert_eq!(
        n.file(paths::CONTACTS).map(|f| f.len()),
        Some(CONTACTS_HEAD_SLOTS * CONTACT_RECORD_SIZE)
    );
    let files = (CONTACTS - CONTACTS_HEAD_SLOTS).div_ceil(CONTACTS_CHUNK_SLOTS);
    let names = chunk_paths();
    assert!(n.file(&names[files]).is_some() && n.file(&names[files + 1]).is_none());
    let free = n.free();
    let before = n.dump();
    assert_eq!(before.len(), CONTACTS);

    let dev = n.shut_down();
    let mut n = Node::boot(dev);
    assert_eq!(n.dump(), before, "every contact back, identical");
    assert_eq!(n.free(), free);

    // One contact's path changes: only its file is written.
    let slot = 200;
    let holder = 1 + (slot - CONTACTS_HEAD_SLOTS) / CONTACTS_CHUNK_SLOTS;
    for (round, hops) in [(0, 2u8), (1, 3)] {
        n.store.log.clear();
        n.send(&add_contact(slot, hops));
        n.settle();
        assert_eq!(n.store.log, [names[holder].clone()], "round {round}");
    }
    // And one in the head.
    n.store.log.clear();
    n.send(&add_contact(5, 1));
    n.settle();
    assert_eq!(n.store.log, [names[0].clone()]);
    let after = n.dump();
    let dev = n.shut_down();
    let mut n = Node::boot(dev);
    assert_eq!(n.dump(), after);
}

#[test]
fn t1_volume_takes_350_contacts_and_reloads_them() {
    on_big_stack(|| burst_reboot_update(false));
}

#[test]
fn worst_t1_volume_takes_350_contacts_and_reloads_them() {
    on_big_stack(|| burst_reboot_update(true));
}

/// A ZephCore node with 300 contacts in one `contacts3` boots, the file is split, and every
/// contact stays, also across the next reboot.
#[test]
fn zephcore_single_file_contacts_upgrade_in_place() {
    on_big_stack(|| {
        let zc = zephcore_contacts(300);
        let mut n = Node::boot(t1_volume(false, Some(&zc)));
        assert_eq!(n.role.num_contacts(), 300);
        assert_eq!(
            n.file(paths::CONTACTS).as_deref(),
            Some(&zc[..CONTACTS_HEAD_SLOTS * CONTACT_RECORD_SIZE])
        );
        assert!(n.file(paths::CONTACTS_MIG).is_none());
        let names = chunk_paths();
        let files = (300 - CONTACTS_HEAD_SLOTS).div_ceil(CONTACTS_CHUNK_SLOTS);
        let mut rest = Vec::new();
        for name in &names[1..=files] {
            rest.extend(n.file(name).expect("overflow file"));
        }
        assert_eq!(rest, &zc[CONTACTS_HEAD_SLOTS * CONTACT_RECORD_SIZE..]);
        let before = n.dump();
        assert_eq!(before.len(), 300);
        // Nothing changed, so the first save after the migration writes no contacts file.
        n.store.log.clear();
        n.send(&add_contact(1000, 0xFF));
        n.settle();
        assert_eq!(
            n.store.log,
            [names[files].clone()],
            "only the new contact's file"
        );
        let dev = n.shut_down();
        let mut n = Node::boot(dev);
        let after = n.dump();
        assert_eq!(after.len(), 301);
        assert_eq!(&after[..300], &before[..]);
    });
}

/// A ZephCore node with more contacts than the table holds (360 > 350): the boot loads 350
/// and keeps the rest on flash. Saves leave the files holding them alone, and the app is not
/// told the storage is full (the boot console says why). An edit elsewhere is still saved.
#[test]
fn contacts_beyond_the_table_stay_on_flash_without_a_full_report() {
    on_big_stack(|| {
        let zc = zephcore_contacts(360);
        let mut n = Node::boot(t1_volume(false, Some(&zc)));
        assert_eq!(n.role.num_contacts(), CONTACTS);
        // The boot split the file; after it, no compaction save is attempted for kept files.
        n.store.log.clear();
        n.settle();
        assert!(
            !n.store.log.iter().any(|p| p.starts_with("/contacts3")),
            "{:?}",
            n.store.log
        );
        // An edit of a head contact: the head is written, the kept files are not.
        n.store.log.clear();
        n.send(&add_contact(5, 1));
        n.settle();
        n.settle();
        assert_eq!(n.store.log, [paths::CONTACTS.to_string()]);
        assert!(
            !n.app.got.iter().any(|f| f[0] == PUSH_CODE_CONTACTS_FULL),
            "no storage-full report"
        );
        // Every stored contact is still on flash.
        let names = chunk_paths();
        let total: usize = names
            .iter()
            .filter_map(|p| n.file(p))
            .map(|f| f.len() / CONTACT_RECORD_SIZE)
            .sum();
        assert_eq!(total, 360);
        let edited = n.dump();
        let mut n = Node::boot(n.shut_down());
        assert_eq!(n.dump(), edited, "the edit survived a reboot");
    });
}

/// A key's dump entry, if the dump holds it.
fn has_key(dump: &[Vec<u8>], key: &[u8; 32]) -> bool {
    dump.iter().any(|f| f.get(1..33) == Some(&key[..]))
}

/// While contacts are kept beyond the table, a real full volume while writing the head is
/// still a failure: the app gets "contacts full", the save is retried, and the edit lands once
/// there is room.
#[test]
fn a_full_volume_while_contacts_are_kept_is_reported_and_retried() {
    on_big_stack(|| {
        let mut n = Node::boot(t1_volume(false, Some(&zephcore_contacts(360))));
        n.settle();
        // Leave one free block: replacing the 4-block head cannot fit.
        let free = n.free();
        let fill = vec![0x44u8; (free as usize - 1) * 4000];
        block_on(n.store.write_atomic("/fill", &mut SliceSource::new(&fill))).unwrap();
        assert_eq!(n.free(), 1);
        n.failures_expected = true;
        n.app.got.clear();
        n.send(&add_contact(5, 1));
        n.settle();
        n.step();
        assert_eq!(n.failed, [StoreError::NoSpace]);
        assert!(
            n.app.got.iter().any(|f| f[0] == PUSH_CODE_CONTACTS_FULL),
            "the app is told"
        );
        // Room again: the retry (after its backoff) saves the edit.
        block_on(n.store.remove("/fill")).unwrap();
        n.failed.clear();
        n.store.log.clear();
        n.t += 600_000 + 1000;
        n.step();
        n.settle();
        assert!(n.failed.is_empty(), "{:?}", n.failed);
        assert_eq!(n.store.log, [paths::CONTACTS.to_string()]);
        let edited = n.dump();
        let mut n = Node::boot(n.shut_down());
        assert_eq!(n.dump(), edited, "the edit was saved");
    });
}

/// The table filled at boot with more contacts kept on flash: after a delete, a new contact
/// would land in a slot inside the kept files and never be saved, so it is refused with
/// "table full" instead of vanishing at the next reboot.
#[test]
fn a_full_table_with_kept_files_refuses_contacts_it_cannot_save() {
    on_big_stack(|| {
        let mut n = Node::boot(t1_volume(false, Some(&zephcore_contacts(360))));
        n.settle();
        let mut del = vec![CMD_REMOVE_CONTACT];
        del.extend_from_slice(&key(200));
        n.send(&del);
        assert_eq!(n.app.got.pop().map(|f| f[0]), Some(RESP_CODE_OK));
        n.settle();
        n.app.got.clear();
        n.send(&add_contact(5000, 0xFF));
        assert_eq!(
            n.app.got.pop(),
            Some(vec![RESP_CODE_ERR, ERR_CODE_TABLE_FULL]),
            "refused"
        );
        n.settle();
        let mut n = Node::boot(n.shut_down());
        let after = n.dump();
        assert!(!has_key(&after, &key(5000)), "nothing silently lost later");
        assert!(!has_key(&after, &key(200)), "the delete was saved");
        assert_eq!(after.len(), CONTACTS);
    });
}
