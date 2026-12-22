//! A read cache of two erase blocks in front of a [`BlockDevice`] (feature `lfs-cache`).
//!
//! littlefs walks its directory log in thousands of 16 to 64 byte reads for every mount and
//! lookup. On the ESP32-S3 each one costs a flash command with the flash cache off, so they are
//! served from RAM instead. The cache outlives a mount: [`super::volume::Volume`] owns it.
//!
//! What keeps it from ever answering with old data:
//!
//! - [`BlockCache::programming`] and [`BlockCache::erasing`] forget every block touched, and are called
//!   before the operation, so it holds whether the operation works, fails or stops half way;
//! - the range programmed last is never served from or loaded into the cache by a read inside
//!   it: littlefs' check of what it just programmed reads the flash;
//! - [`BlockCache::clear`] forgets everything: for a format, whenever the device is handed out,
//!   and when a mount fails or littlefs finds corruption, so a misread block is read again.

use alloc::vec::Vec;

use zeroize::Zeroize;

use super::device::{BlockDevice, FlashFault};

/// Blocks held: the two halves of a littlefs directory pair.
const SLOTS: usize = 2;

/// One cached erase block.
struct Slot {
    /// The block `data` holds, if any.
    block: Option<usize>,
    /// A whole block, allocated on first use.
    data: Vec<u8>,
}

impl Slot {
    const EMPTY: Self = Self {
        block: None,
        data: Vec::new(),
    };
}

/// The cache. It allocates its buffers on first use; without memory for them every read goes to
/// the device.
pub(super) struct BlockCache {
    slots: [Slot; SLOTS],
    /// The slot used last; the other one is replaced next.
    newest: usize,
    /// The range (start, end) programmed last.
    programmed: (usize, usize),
    /// Counts the changes announced so far (programs, erases, clears).
    changes: u32,
}

/// A value worked out by scanning the volume, good until the next change to it.
pub(super) struct Memo<T> {
    value: Option<(u32, T)>,
}

impl<T: Copy> Memo<T> {
    pub(super) const fn new() -> Self {
        Self { value: None }
    }

    /// The value, unless the volume behind `cache` changed since it was set.
    pub(super) fn get(&self, cache: &BlockCache) -> Option<T> {
        self.value
            .and_then(|(at, v)| (at == cache.changes).then_some(v))
    }

    /// Keeps `value`, just read from the volume behind `cache`.
    pub(super) fn set(&mut self, cache: &BlockCache, value: T) {
        self.value = Some((cache.changes, value));
    }
}

impl BlockCache {
    pub(super) const fn new() -> Self {
        Self {
            slots: [Slot::EMPTY; SLOTS],
            newest: 0,
            programmed: (0, 0),
            changes: 0,
        }
    }

    /// Reads `buf.len()` bytes at `off`, from the cached blocks where possible.
    pub(super) fn read<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        off: u32,
        buf: &mut [u8],
    ) -> Result<(), FlashFault> {
        let start = usize::try_from(off).map_err(|_| FlashFault::OutOfRange)?;
        let end = start.checked_add(buf.len()).ok_or(FlashFault::OutOfRange)?;
        // Outside the device: its own range check answers.
        if end > D::BLOCK_SIZE * D::BLOCK_COUNT
            || (self.programmed.0 <= start && end <= self.programmed.1)
        {
            return dev.read(off, buf);
        }
        let mut at = start;
        let mut rest = buf;
        while !rest.is_empty() {
            let within = at % D::BLOCK_SIZE;
            let n = rest.len().min(D::BLOCK_SIZE - within);
            let (part, tail) = rest.split_at_mut(n);
            match self.block(dev, at / D::BLOCK_SIZE)? {
                Some(data) => part.copy_from_slice(&data[within..within + n]),
                None => dev.read(offset(at)?, part)?,
            }
            at += n;
            rest = tail;
        }
        Ok(())
    }

    /// The contents of `block`, loaded if it is not held; `None` without memory for it.
    fn block<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        block: usize,
    ) -> Result<Option<&[u8]>, FlashFault> {
        let i = match self.slots.iter().position(|s| s.block == Some(block)) {
            Some(i) => i,
            None => {
                let i = (self.newest + 1) % SLOTS;
                let slot = &mut self.slots[i];
                // Not valid until the whole block is in.
                slot.block = None;
                if slot.data.len() != D::BLOCK_SIZE {
                    if slot.data.try_reserve_exact(D::BLOCK_SIZE).is_err() {
                        return Ok(None);
                    }
                    slot.data.resize(D::BLOCK_SIZE, 0);
                }
                dev.read(offset(block * D::BLOCK_SIZE)?, &mut slot.data)?;
                slot.block = Some(block);
                i
            }
        };
        self.newest = i;
        Ok(Some(&self.slots[i].data))
    }

    /// Forgets every block that `len` bytes at `off` touch. Call it before the device changes
    /// them.
    fn forget<D: BlockDevice>(&mut self, off: usize, len: usize) {
        self.changes = self.changes.wrapping_add(1);
        let end = off.saturating_add(len);
        for s in &mut self.slots {
            if s.block
                .is_some_and(|b| b * D::BLOCK_SIZE < end && off < (b + 1) * D::BLOCK_SIZE)
            {
                s.block = None;
            }
        }
    }

    /// To be called before `len` bytes at `off` are programmed.
    pub(super) fn programming<D: BlockDevice>(&mut self, off: usize, len: usize) {
        self.forget::<D>(off, len);
        self.programmed = (off, off.saturating_add(len));
    }

    /// To be called before `len` bytes at `off` are erased.
    pub(super) fn erasing<D: BlockDevice>(&mut self, off: usize, len: usize) {
        self.forget::<D>(off, len);
    }

    /// Forgets everything and wipes the buffers (they may hold keys).
    pub(super) fn clear(&mut self) {
        for s in &mut self.slots {
            s.block = None;
            s.data.as_mut_slice().zeroize();
        }
        self.programmed = (0, 0);
        self.changes = self.changes.wrapping_add(1);
    }
}

fn offset(at: usize) -> Result<u32, FlashFault> {
    u32::try_from(at).map_err(|_| FlashFault::OutOfRange)
}

#[cfg(test)]
mod tests {
    use core::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::vec;
    use std::vec::Vec;

    use embermesh::storage::ram::block_on;
    use embermesh::storage::{SliceSource, Storage, StoreError};
    use littlefs2::io::Error as LfsError;

    use super::super::LfsStore;
    use super::super::device::{NoExt, RamBlockDevice};
    use super::super::volume::Volume;
    use super::*;

    const B: usize = 4096;
    type Ram = RamBlockDevice<{ 5 * B }>;

    /// A RAM flash that counts its reads and can fail a write or an erase after doing half of it.
    struct Dev {
        ram: Ram,
        reads: Vec<(u32, usize)>,
        torn: bool,
    }

    impl Dev {
        /// Block `b` is filled with `b + 1`.
        fn new() -> Self {
            let mut ram = Ram::new();
            for (b, block) in ram.as_mut_slice().chunks_mut(B).enumerate() {
                block.fill(b as u8 + 1);
            }
            Self {
                ram,
                reads: Vec::new(),
                torn: false,
            }
        }
    }

    impl BlockDevice for Dev {
        const BLOCK_SIZE: usize = B;
        const BLOCK_COUNT: usize = Ram::BLOCK_COUNT;
        const READ_SIZE: usize = 16;
        const PROG_SIZE: usize = 16;

        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
            self.reads.push((off, buf.len()));
            self.ram.read(off, buf)
        }

        fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
            if self.torn {
                self.ram.write(off, &data[..data.len() / 2])?;
                return Err(FlashFault::Failed);
            }
            self.ram.write(off, data)
        }

        fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
            if self.torn {
                let (off, len) = (off as usize, len as usize);
                self.ram.as_mut_slice()[off..off + len / 2].fill(0xFF);
                return Err(FlashFault::Timeout);
            }
            self.ram.erase(off, len)
        }
    }

    /// The cache over a device, used as the volume's adapter uses it.
    struct Rig {
        dev: Dev,
        cache: BlockCache,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                dev: Dev::new(),
                cache: BlockCache::new(),
            }
        }

        fn read(&mut self, off: usize, len: usize) -> Vec<u8> {
            let mut v = vec![0; len];
            self.cache.read(&mut self.dev, off as u32, &mut v).unwrap();
            v
        }

        /// Reads through the cache, checks the answer against the flash, and returns how many
        /// device reads it took.
        fn check(&mut self, off: usize, len: usize) -> usize {
            self.dev.reads.clear();
            let got = self.read(off, len);
            assert!(
                got == self.dev.ram.as_slice()[off..off + len],
                "stale data at {off}+{len}"
            );
            self.dev.reads.len()
        }

        fn write(&mut self, off: usize, data: &[u8]) -> Result<(), FlashFault> {
            self.cache.programming::<Dev>(off, data.len());
            self.dev.write(off as u32, data)
        }

        fn erase(&mut self, off: usize, len: usize) -> Result<(), FlashFault> {
            self.cache.erasing::<Dev>(off, len);
            self.dev.erase(off as u32, len as u32)
        }
    }

    #[test]
    fn small_reads_of_two_blocks_cost_one_device_read_each() {
        let mut r = Rig::new();
        for at in (0..2 * B).step_by(16) {
            r.read(at, 16);
        }
        assert_eq!(r.dev.reads, [(0, B), (B as u32, B)]);
    }

    #[test]
    fn a_third_block_replaces_the_one_used_longest_ago() {
        let mut r = Rig::new();
        r.check(0, 16);
        r.check(B, 16);
        assert_eq!(r.check(16, 16), 0, "block 0 is held, and now the newest");
        assert_eq!(r.check(2 * B, 16), 1, "block 2 replaces block 1");
        assert_eq!(r.check(0, 16), 0);
        assert_eq!(r.check(2 * B + 64, 16), 0);
        assert_eq!(r.check(B, 16), 1, "block 1 was dropped");
    }

    #[test]
    fn a_read_over_a_block_border_takes_each_part_from_its_block() {
        let mut r = Rig::new();
        assert_eq!(r.check(B - 32, 64), 2);
        assert_eq!(r.check(B - 32, 64), 0);
        // One half held, the other not.
        assert_eq!(r.check(2 * B - 16, 32), 1);
        // More blocks than the cache holds.
        r.check(16, 4 * B);
        r.check(0, 5 * B);
        // One of the two blocks changed.
        r.check(B - 32, 64);
        r.write(B, &[0; 16]).unwrap();
        assert_eq!(r.check(B - 32, 64), 1);
    }

    #[test]
    fn a_program_drops_its_blocks_only() {
        let mut r = Rig::new();
        r.check(0, 16);
        r.check(B, 16);
        r.write(B + 64, &[0; 64]).unwrap();
        assert_eq!(r.check(0, 64), 0, "the other block stays");
        assert_eq!(r.check(B, 256), 1);
        // Over the border: both go.
        r.write(B - 16, &[0; 32]).unwrap();
        assert_eq!(r.check(B - 64, 128), 2);
    }

    #[test]
    fn the_read_back_of_a_program_always_reads_the_flash() {
        let mut r = Rig::new();
        r.check(0, 16);
        r.write(128, &[0; 64]).unwrap();
        // Its block is not loaded for it, however often it is read, or in how small pieces.
        for (at, n) in [(128, 64), (128, 16), (176, 16), (128, 64)] {
            assert_eq!(r.check(at, n), 1);
            assert_eq!(r.dev.reads, [(at as u32, n)]);
        }
        // Not even when the block has been loaded since by a read next to it.
        r.check(0, 16);
        assert_eq!(r.check(0, 16), 0);
        assert_eq!(r.check(128, 64), 1);
        // A bit that did not take shows up in the read-back.
        r.dev.ram.as_mut_slice()[130] = 0x40;
        assert_eq!(r.read(128, 64)[2], 0x40);
    }

    #[test]
    fn an_erase_drops_every_block_it_covers() {
        let mut r = Rig::new();
        r.check(B, 16);
        r.check(2 * B, 16);
        r.erase(B, B).unwrap();
        assert_eq!(r.check(2 * B, 16), 0, "the block after it stays");
        assert_eq!(r.check(B, 16), 1);
        r.erase(0, 3 * B).unwrap();
        assert_eq!(r.check(B, 16), 1);
        assert_eq!(r.check(2 * B, 16), 1);
    }

    #[test]
    fn a_failed_program_or_erase_drops_the_block_too() {
        let mut r = Rig::new();
        r.dev.torn = true;
        r.check(0, 16);
        assert_eq!(r.write(0, &[0; 64]), Err(FlashFault::Failed));
        assert_eq!(r.check(0, 128), 1);
        r.check(B, 16);
        assert_eq!(r.erase(B, B), Err(FlashFault::Timeout));
        assert_eq!(r.check(B, B), 1);
    }

    #[test]
    fn a_failed_load_is_an_error_and_leaves_nothing_behind() {
        let mut r = Rig::new();
        r.check(0, 16);
        r.check(B, 16);
        r.dev.ram.fail_reads = true;
        let mut b = [0; 16];
        assert_eq!(
            r.cache.read(&mut r.dev, 2 * B as u32, &mut b),
            Err(FlashFault::Failed)
        );
        r.dev.ram.fail_reads = false;
        assert_eq!(r.check(2 * B, 16), 1);
        // Block 0 made room for the failed load: it must not answer for block 2 or itself.
        assert_eq!(r.check(0, 16), 1);
    }

    #[test]
    fn a_read_outside_the_device_is_refused() {
        let mut r = Rig::new();
        let mut b = [0; 32];
        for off in [5 * B - 16, 5 * B, u32::MAX as usize - 8] {
            assert_eq!(
                r.cache.read(&mut r.dev, off as u32, &mut b),
                Err(FlashFault::OutOfRange)
            );
        }
        assert!(r.read(0, 0).is_empty());
    }

    #[test]
    fn clear_forgets_and_wipes_everything() {
        let mut r = Rig::new();
        r.check(0, 16);
        r.check(B, 16);
        r.cache.clear();
        assert!(
            r.cache
                .slots
                .iter()
                .all(|s| s.data.len() == B && s.data.iter().all(|&x| x == 0))
        );
        r.dev.ram.as_mut_slice().fill(0x77);
        assert_eq!(r.check(0, 16), 1);
        assert_eq!(r.check(B, 16), 1);
    }

    /// Random reads, programs and erases, some failing half way: the cache always answers with
    /// what the flash holds.
    #[test]
    fn random_operations_never_show_old_data() {
        let mut r = Rig::new();
        let mut x = 0x2545_F491_u32;
        let mut rnd = |n: usize| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize % n
        };
        for _ in 0..20_000 {
            r.dev.torn = rnd(8) == 0;
            let off = rnd(5 * B / 16 - 16) * 16;
            match rnd(16) {
                0 => drop(r.erase(rnd(5) * B, B)),
                1..=4 => drop(r.write(off, &vec![rnd(256) as u8; 32 * (1 + rnd(4))])),
                _ => drop(r.check(off, 1 + rnd(256))),
            }
        }
    }

    #[test]
    fn a_format_and_a_raw_write_clear_the_volumes_cache() {
        let path = littlefs2::path!("/f");
        let mut v = Volume::new(Ram::new());
        v.format().unwrap();
        v.with_fs(|fs| fs.write(path, b"old")).unwrap();
        assert!(v.with_fs(|fs| Ok(fs.exists(path))).unwrap());
        v.format().unwrap();
        assert!(!v.with_fs(|fs| Ok(fs.exists(path))).unwrap());
        // The raw device: everything erased behind the volume's back.
        v.device_mut().as_mut_slice().fill(0xFF);
        assert!(v.with_fs(|fs| Ok(fs.exists(path))).is_err());
    }
    /// Faults a [`Faulty`] flash is told to make, from outside the store that owns it, so the
    /// store keeps its cache (`device_mut` would clear it).
    #[derive(Default)]
    struct Faults {
        /// Tear the program after this many more: half of it lands, then an error.
        tear_program: Cell<Option<u32>>,
        /// The same for an erase.
        tear_erase: Cell<Option<u32>>,
        /// The same, counting only erases of the root directory's blocks (0 and 1): the ones the
        /// cache holds when littlefs compacts the directory.
        tear_dir_erase: Cell<Option<u32>>,
        /// Program one wrong bit after this many more programs, and report success.
        bad_program: Cell<Option<u32>>,
        /// Block of the program that went wrong.
        bad_block: Cell<Option<usize>>,
        /// Blocks erased after that.
        erased_since: RefCell<Vec<usize>>,
        /// Reads return garbage, and report success.
        misread: Cell<bool>,
    }

    /// Whether the countdown in `c` is due now.
    fn due(c: &Cell<Option<u32>>) -> bool {
        let n = c.get();
        c.set(n.and_then(|n| n.checked_sub(1)));
        n == Some(0)
    }

    struct Faulty {
        ram: Ram16,
        faults: Rc<Faults>,
    }

    type Ram16 = RamBlockDevice<{ 16 * B }>;
    type Store = LfsStore<Faulty, NoExt>;

    impl Faulty {
        fn new() -> (Self, Rc<Faults>) {
            let faults = Rc::new(Faults::default());
            let dev = Self {
                ram: Ram16::new(),
                faults: faults.clone(),
            };
            (dev, faults)
        }
    }

    impl BlockDevice for Faulty {
        const BLOCK_SIZE: usize = B;
        const BLOCK_COUNT: usize = Ram16::BLOCK_COUNT;
        const READ_SIZE: usize = 16;
        const PROG_SIZE: usize = 16;

        fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
            self.ram.read(off, buf)?;
            if self.faults.misread.get() {
                buf.iter_mut().for_each(|b| *b ^= 0x5A);
            }
            Ok(())
        }

        fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
            let at = off as usize;
            if due(&self.faults.tear_program) {
                for (d, s) in self.ram.as_mut_slice()[at..]
                    .iter_mut()
                    .zip(data)
                    .take(data.len() / 2)
                {
                    *d &= *s;
                }
                return Err(FlashFault::Failed);
            }
            if due(&self.faults.bad_program) {
                self.faults.bad_block.set(Some(at / B));
                let mut data = data.to_vec();
                data[5] ^= 0x10;
                return self.ram.write(off, &data);
            }
            self.ram.write(off, data)
        }

        fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
            let (at, n) = (off as usize, len as usize);
            if due(&self.faults.tear_erase) || (at / B < 2 && due(&self.faults.tear_dir_erase)) {
                self.ram.as_mut_slice()[at..at + n / 2].fill(0xFF);
                return Err(FlashFault::Timeout);
            }
            if self.faults.bad_block.get().is_some() {
                self.faults.erased_since.borrow_mut().push(at / B);
            }
            self.ram.erase(off, len)
        }
    }

    fn put(s: &mut Store, path: &str, data: &[u8]) -> Result<(), StoreError> {
        block_on(s.write_atomic(path, &mut SliceSource::new(data)))
    }

    fn get<D: BlockDevice>(s: &mut LfsStore<D, NoExt>, path: &str) -> Option<Vec<u8>> {
        let mut v = vec![0; block_on(s.len(path)).ok()? as usize];
        let n = block_on(s.read(path, 0, &mut v)).unwrap();
        assert_eq!(n, v.len());
        Some(v)
    }

    /// Every block held is what the flash holds.
    fn assert_coherent(s: &Store) {
        let ram = s.internal.vol.device().ram.as_slice();
        for slot in &s.internal.vol.cache().slots {
            if let Some(b) = slot.block {
                assert!(slot.data == ram[b * B..][..B], "old data held of block {b}");
            }
        }
    }

    const PATHS: [&str; 4] = ["/prefs.json", "/contacts3.000", "/contacts3.001", "/d/x"];

    /// Checks `s` against a store that has read nothing yet from the same flash.
    fn assert_as_fresh(s: &mut Store) {
        assert_coherent(s);
        let (mut fresh, _) = LfsStore::<_, NoExt>::open(s.internal.vol.device().ram.clone(), None);
        for p in PATHS {
            assert!(get(s, p) == get(&mut fresh, p), "{p}");
        }
        assert_eq!(
            block_on(s.contacts_chunk_count()),
            block_on(fresh.contacts_chunk_count())
        );
        assert_eq!(block_on(s.usage()), block_on(fresh.usage()));
        assert_eq!(
            block_on(s.free_blocks(PATHS[1])),
            block_on(fresh.free_blocks(PATHS[1]))
        );
        assert_coherent(s);
    }

    /// Writes with one torn device call, at each of the first `calls` in turn, on a store that
    /// stays in use.
    /// Returns how many faults were hit.
    fn torn_sweep(arm: fn(&Faults) -> &Cell<Option<u32>>, calls: u32) -> u32 {
        let (dev, faults) = Faulty::new();
        let (mut s, _) = Store::open(dev, None);
        for (i, p) in PATHS.iter().enumerate() {
            put(&mut s, p, &[i as u8; 900]).unwrap();
        }
        let mut hit = 0;
        for i in 0..150u32 {
            // Everything is scanned and held before the fault.
            assert_as_fresh(&mut s);
            let p = PATHS[i as usize % PATHS.len()];
            let old = get(&mut s, p);
            let new = vec![i as u8; 300 + i as usize];
            arm(&faults).set(Some(i % calls));
            let r = put(&mut s, p, &new);
            let was_hit = arm(&faults).replace(None).is_none();
            hit += u32::from(was_hit);
            assert!(r.is_ok() || was_hit, "{i}: {r:?}");
            assert_as_fresh(&mut s);
            let now = get(&mut s, p);
            assert!(
                now.as_ref() == Some(&new) || (r.is_err() && now == old),
                "{i}: neither the old nor the new file"
            );
            // And it can still be written.
            put(&mut s, p, &new).unwrap();
            assert!(get(&mut s, p) == Some(new));
        }
        hit
    }

    #[test]
    fn a_store_in_use_sees_the_flash_after_a_torn_program() {
        assert!(torn_sweep(|f| &f.tear_program, 13) > 100);
    }

    #[test]
    fn a_store_in_use_sees_the_flash_after_a_torn_erase() {
        assert!(torn_sweep(|f| &f.tear_erase, 3) > 40);
        assert!(torn_sweep(|f| &f.tear_dir_erase, 1) > 3);
    }

    #[test]
    fn littlefs_moves_a_file_off_a_program_that_did_not_take() {
        let data: Vec<u8> = (0..3000u32).map(|i| (i * 7) as u8).collect();
        let mut moved = 0;
        for nth in 0.. {
            let (dev, faults) = Faulty::new();
            let (mut s, _) = Store::open(dev, None);
            put(&mut s, "/prefs.json", b"old").unwrap();
            faults.bad_program.set(Some(nth));
            put(&mut s, "/prefs.json", &data).unwrap();
            let Some(bad) = faults.bad_block.get() else {
                break; // Past the last program of the write.
            };
            // Blocks 0 and 1 are the root directory; the others hold the file.
            if bad > 1 {
                let since = faults.erased_since.borrow();
                assert!(
                    since.iter().any(|&b| b > 1 && b != bad),
                    "program {nth}: not moved off block {bad}"
                );
                moved += 1;
            }
            assert!(get(&mut s, "/prefs.json").as_ref() == Some(&data), "{nth}");
            assert_as_fresh(&mut s);
        }
        assert!(moved >= data.len() / 64, "{moved}");
    }

    /// Whether any buffer holds a run of the file's bytes, valid or not.
    fn holds(s: &Store, byte: u8) -> bool {
        let slots = &s.internal.vol.cache().slots;
        slots
            .iter()
            .any(|s| s.data.windows(64).any(|w| w == [byte; 64]))
    }

    #[test]
    fn a_format_wipes_a_held_file_even_if_it_fails() {
        for fail in [false, true] {
            let (dev, faults) = Faulty::new();
            let (mut s, _) = Store::open(dev, None);
            put(&mut s, "/prefs.json", &[0xA7; 2000]).unwrap();
            get(&mut s, "/prefs.json").unwrap();
            assert!(holds(&s, 0xA7), "the data block is held");
            // The first erase fails: no later read replaces what the cache held.
            faults.tear_erase.set(fail.then_some(0));
            assert_eq!(block_on(s.format()).is_err(), fail);
            assert!(!holds(&s, 0xA7), "failing format: {fail}");
            assert_coherent(&s);
        }
    }

    #[test]
    fn a_misread_does_not_outlive_the_failed_mount() {
        let (dev, faults) = Faulty::new();
        let mut v = Volume::new(dev);
        v.format().unwrap();
        let path = littlefs2::path!("/f");
        v.with_fs(|fs| fs.write(path, b"kept")).unwrap();
        // Nothing held, then every block loaded wrong.
        let _ = v.device_mut();
        faults.misread.set(true);
        assert!(v.with_fs(|fs| Ok(fs.exists(path))).is_err());
        faults.misread.set(false);
        assert!(v.with_fs(|fs| Ok(fs.exists(path))).unwrap());
    }

    #[test]
    fn corruption_clears_the_cache_and_a_missing_file_does_not() {
        let mut v = Volume::new(Ram16::new());
        v.format().unwrap();
        let held = |v: &Volume<Ram16>| v.cache().slots.iter().any(|s| s.block.is_some());
        let r = v.with_fs(|fs| fs.metadata(littlefs2::path!("/none")).map(|_| ()));
        assert_eq!(r, Err(LfsError::NO_SUCH_ENTRY));
        assert!(held(&v));
        assert!(v.with_fs(|_| Err::<(), _>(LfsError::CORRUPTION)).is_err());
        assert!(!held(&v));
    }
}
