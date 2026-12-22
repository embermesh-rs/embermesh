//! How long the main thread stands still for one settings save on the ESP32-S3's `/lfs`, from
//! the device calls the save makes and the times measured on a T-Deck.
//!
//! Nothing in a save yields, so the display stands still for it. This counts the flash time only;
//! littlefs' own work comes on top (on the board a save takes about 0.1 s in all). Without the
//! read cache (feature `lfs-cache`) the worst save here takes 330 ms:
//! `cargo test -p em-app --features lfs-cache --test prefs_save_flash_time -- --nocapture`.

use std::cell::Cell;
use std::rc::Rc;

use em_app::storage::{BlockDevice, FlashFault, LfsStore, NoExt, RamBlockDevice};
use embermesh::datastore::{CONTACT_RECORD_SIZE, CompanionStore, ContactRecord, paths};
use embermesh::prefs::{BuildDefaults, NodePrefs};
use embermesh::storage::Storage;
use embermesh::storage::ram::block_on;

type Img = RamBlockDevice<{ 96 * 4096 }>;

/// Longest a save may hold the main thread, microseconds.
const LIMIT_US: u64 = 150_000;
/// Saves: more than one round of littlefs filling and compacting the root directory.
const SAVES: u32 = 60;
const CONTACTS: u32 = 100;

/// Counts the reads and adds up the time of every call (T-Deck, 2026-12-22: a read of 16 bytes
/// 15 us and of 256 bytes 45 us, at most 256 bytes per flash command; a program 76 us; a sector
/// erase 19 ms).
struct Timed {
    img: Box<Img>,
    reads: Rc<Cell<u64>>,
    ns: Rc<Cell<u64>>,
}

impl Timed {
    fn add(&self, ns: u64) {
        self.ns.set(self.ns.get() + ns);
    }
}

impl BlockDevice for Timed {
    const BLOCK_SIZE: usize = Img::BLOCK_SIZE;
    const BLOCK_COUNT: usize = Img::BLOCK_COUNT;
    const READ_SIZE: usize = Img::READ_SIZE;
    const PROG_SIZE: usize = Img::PROG_SIZE;

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        self.reads.set(self.reads.get() + 1);
        self.add(buf.len().div_ceil(256) as u64 * 12_900 + buf.len() as u64 * 126);
        self.img.read(off, buf)
    }

    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
        self.add(data.len().div_ceil(256) as u64 * 76_000);
        self.img.write(off, data)
    }

    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
        self.add(u64::from(len / 4096) * 19_000_000);
        self.img.erase(off, len)
    }
}

#[test]
fn a_settings_save_does_not_hold_the_main_thread() {
    let (reads, ns) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let dev = Timed {
        img: Box::new(Img::new()),
        reads: reads.clone(),
        ns: ns.clone(),
    };
    let (lfs, _) = LfsStore::<_, NoExt>::open(dev, None);
    let build = BuildDefaults::default();
    let mut store = CompanionStore::new(lfs, build);
    block_on(store.save_contacts(|i| {
        (i < CONTACTS).then(|| ContactRecord::from_bytes(&[i as u8 + 1; CONTACT_RECORD_SIZE]))
    }))
    .expect("contacts");
    let mut prefs = NodePrefs::companion(&build);
    let mut worst = (0, 0, 0);
    for i in 0..SAVES {
        prefs.tz_offset = if i % 2 == 0 { 1.0 } else { 2.0 };
        reads.set(0);
        ns.set(0);
        // What the companion role and the mesh loop do for `SaveMask::PREFS`, with no yield.
        assert!(block_on(store.save_prefs(&prefs)).expect("prefs"));
        block_on(store.storage().free_blocks(paths::CONTACTS)).expect("free blocks");
        block_on(store.contacts_chunk_count()).expect("chunks");
        block_on(store.storage().usage()).expect("usage");
        worst = worst.max((ns.get() / 1000, reads.get(), i));
    }
    let (us, n, i) = worst;
    println!("worst save: number {i}, {us} us of flash time, {n} reads");
    assert!(us <= LIMIT_US, "save {i} takes {us} us in {n} reads");
}
