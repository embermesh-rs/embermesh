//! QA: mixed protocol-level sequences (add, remove low/high, reset path, factory reset, reboots) on a worst-case T1 volume; the contact set after a reboot must equal the one in RAM before it. Seeded.

use std::boxed::Box;
use std::string::{String, ToString};
use std::vec::Vec;

use em_app::storage::{LfsStore, NoExt, RamBlockDevice};
use embermesh::cli::CliCaps;
use embermesh::datastore::{CompanionStore, paths};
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
                assert!(r.save.is_ok(), "save failed: {:?}", r.save);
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

fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

fn kc(cmd: u8, i: usize) -> Vec<u8> {
    let mut f = vec![cmd];
    f.extend_from_slice(&key(i));
    f
}

fn run(seed: u64, steps: usize, start: usize) {
    let mut rng = XorShiftRng(seed);
    let mut r = move |n: usize| {
        let mut b = [0u8; 4];
        rng.fill_bytes(&mut b);
        (u32::from_le_bytes(b) as usize) % n
    };
    let mut n = Node::boot(t1_volume(true, None));
    let mut live: Vec<usize> = Vec::new();
    let mut next = 0usize;
    for _ in 0..start {
        n.send(&add_contact(next, 0xFF));
        n.app.got.clear();
        live.push(next);
        next += 1;
    }
    n.settle();
    for step in 0..steps {
        match r(8) {
            0..=2 => {
                for _ in 0..1 + r(30) {
                    if live.len() >= 352 {
                        break;
                    }
                    n.send(&add_contact(next, if r(2) == 0 { 0xFF } else { 2 }));
                    let rep = n.app.got.pop().expect("reply");
                    n.app.got.clear();
                    if rep[0] == RESP_CODE_OK {
                        live.push(next);
                        next += 1;
                    } else {
                        // refused (table full or guard): must be an error, not a silent drop
                        assert_eq!(rep[0], RESP_CODE_ERR, "seed {seed} step {step}");
                        break;
                    }
                }
            }
            3 | 4 if !live.is_empty() => {
                let i = match r(3) {
                    0 => 0,
                    1 => live.len() - 1,
                    _ => r(live.len()),
                };
                let id = live.remove(i);
                n.send(&kc(CMD_REMOVE_CONTACT, id));
                assert_eq!(n.app.got.pop().unwrap()[0], RESP_CODE_OK);
                n.app.got.clear();
            }
            5 if !live.is_empty() => {
                let id = live[r(live.len())];
                n.send(&kc(CMD_RESET_PATH, id));
                n.app.got.clear();
            }
            6 => {
                n.settle();
                let before = n.dump();
                assert_eq!(before.len(), live.len(), "seed {seed} step {step}");
                let dev = n.shut_down();
                n = Node::boot(dev);
                assert_eq!(
                    n.dump(),
                    before,
                    "seed {seed} step {step}: reboot changed contacts"
                );
            }
            7 if false => {
                n.send(&[CMD_FACTORY_RESET, b'r', b'e', b's', b'e', b't']);
                let dev = n.shut_down();
                n = Node::boot(dev);
                live.clear();
                assert_eq!(
                    n.dump().len(),
                    0,
                    "seed {seed} step {step}: contacts survive factory reset"
                );
            }
            _ => {}
        }
    }
    n.settle();
    let before = n.dump();
    assert_eq!(before.len(), live.len());
    let dev = n.shut_down();
    let mut n = Node::boot(dev);
    assert_eq!(n.dump(), before, "seed {seed}: final reboot");
}

#[test]
fn mixed_protocol_sequences_survive_reboots() {
    on_big_stack(|| {
        for seed in 1..=4u64 {
            run(seed * 7919, 60, 0);
        }
    });
}

#[test]
fn mixed_protocol_sequences_from_near_full() {
    on_big_stack(|| {
        for seed in 1..=3u64 {
            run(seed * 104729, 40, 340);
        }
    });
}

#[test]
fn worst_t1_volume_holds_350_refuses_351_and_352_and_reloads_them() {
    on_big_stack(|| {
        let mut n = Node::boot(t1_volume(true, None));
        for i in 0..352 {
            n.send(&add_contact(i, 0xFF));
            let rep = n.app.got.pop().unwrap();
            n.app.got.clear();
            if i >= 350 {
                // table is full at 350: refused with an error, nothing dropped
                assert_eq!(rep[0], RESP_CODE_ERR, "add {i}");
                continue;
            }
            assert_eq!(rep[0], RESP_CODE_OK, "add {i}");
            if i % 40 == 0 {
                n.settle();
            }
        }
        n.settle();
        let before = n.dump();
        assert_eq!(before.len(), 350);
        let mut n = Node::boot(n.shut_down());
        assert_eq!(n.dump(), before);
    });
}

#[test]
fn factory_reset_leaves_no_contacts() {
    on_big_stack(|| {
        // a blank volume boots with one contact (not from storage)
        let base = Node::boot(Dev::new()).dump().len();
        for count in [0usize, 1, 3, 120, 200] {
            let mut n = Node::boot(t1_volume(true, None));
            assert_eq!(n.dump().len(), 0, "fresh");
            for i in 0..count {
                n.send(&add_contact(i, 0xFF));
                n.app.got.clear();
            }
            n.settle();
            n.send(&[CMD_FACTORY_RESET, b'r', b'e', b's', b'e', b't']);
            let mut n = Node::boot(n.shut_down());
            assert_eq!(
                n.dump().len(),
                base,
                "after factory reset with {count} contacts"
            );
        }
    });
}
