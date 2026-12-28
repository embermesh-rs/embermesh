//! The bond and `/lfs` windows and the inactive OTA slot of the SPI flash (esp-storage), checked
//! against the partition table before any write.
//!
//! [`install`] takes the flash, reads the ESP-IDF partition table and requires the `bonds` and
//! `lfs` rows at the board's compiled-in offsets and sizes (and no other row over them); only
//! then do [`LfsRegion`] and [`BondRegion`] reach the flash. Before [`install`], or after it
//! returned a [`LayoutError`], every call of the regions returns [`FlashFault::ReadOnly`], so a
//! node flashed with a foreign table opens a degraded store and never writes. Nothing in this
//! module writes or erases before the check has passed.
//!
//! # The OTA slot
//!
//! On a board with OTA windows ([`BoardSpec::ota`]), [`install`] also checks `otadata`, `ota_0`
//! and `ota_1` against the table ([`check_ota_layout`]) and finds the slot the chip booted from
//! (the flash page the MMU maps, `booted_partition`). The other slot is the inactive one, and the
//! only one [`slot_erase`], [`slot_program`] and [`slot_read`] reach. It comes from the booted
//! slot's offset, never from `OtaUpdater::next_partition`, which returns the running slot when
//! `otadata` is blank. If the OTA check fails, or the chip booted from neither slot, there is no
//! inactive slot and OTA is off; the bond and `/lfs` windows work as before (a node still on the
//! table without OTA rows keeps its store). `otadata` is written only through [`with_updater`]
//! (`OtaUpdater`).
//!
//! # Blocking time
//!
//! esp-storage runs each flash operation with the flash cache off and interrupts masked (its
//! critical section, which the static here nests with), so nothing else on either core runs
//! meanwhile, the radio and BLE interrupts included. This module therefore keeps every
//! operation short: an erase is one 4 KiB sector per critical section, a program is at most one
//! 256-byte flash page, a read at most 256 bytes, and the lock is released between the pieces.
//! The worst case is one sector erase. It has not been measured on this firmware; the design
//! figure is 30 to 50 ms, and NOR flash data sheets allow a few hundred ms for a sector erase and
//! about 3 ms for a page program. Hardware checks (writes with BLE connected and RX running) are
//! to confirm it.

use core::cell::RefCell;

use em_app::storage::{BlockDevice, FlashFault};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use esp_bootloader_esp_idf::ota_updater::OtaUpdater;
use esp_bootloader_esp_idf::partitions::{
    PARTITION_TABLE_MAX_LEN, PartitionEntry, read_partition_table,
};
use esp_hal::peripherals::FLASH;
use esp_storage::{FlashStorage, FlashStorageError};
use log::{info, warn};

use crate::board::BoardSpec;
use crate::chip::ota::inactive_slot;
use crate::pure::partition::{
    BONDS_LEN, Entry, LFS_LEN, LayoutFault, OtaParts, Part, RangeFault, SECTOR, Window,
    check_erase, check_layout, check_ota_layout, check_read, check_write, data_block,
};

/// Erase block of both windows, bytes.
const BLOCK: usize = SECTOR as usize;
/// Read and program granularity of both windows, bytes (littlefs 2.1 on ZephCore uses 16).
const IO: usize = 16;
/// Blocks of the bond window.
const BOND_BLOCKS: usize = (BONDS_LEN / SECTOR) as usize;
/// Blocks of the `/lfs` window.
const LFS_BLOCKS: usize = (LFS_LEN / SECTOR) as usize;
/// Bytes per read or program call into esp-storage: one flash page, so one critical section
/// covers at most one page program.
const CHUNK: usize = 256;
/// Rows the partition table can hold (32 bytes each).
const MAX_ROWS: usize = PARTITION_TABLE_MAX_LEN / 32;
/// Flash word size: the alignment esp-storage needs for offsets, lengths and buffers.
const WORD: usize = 4;

/// Why the flash windows were not installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// The partition table could not be read or does not parse.
    TableUnreadable,
    /// The table has no row with this label.
    Missing(&'static str),
    /// The row with this label is not at the compiled-in offset and size (or the flash is not
    /// the size the board expects: `"flash"`).
    Mismatch(&'static str),
}

impl From<LayoutFault> for LayoutError {
    fn from(f: LayoutFault) -> Self {
        match f {
            LayoutFault::Missing(l) => Self::Missing(l),
            LayoutFault::Mismatch(l) => Self::Mismatch(l),
        }
    }
}

/// The OTA slots of the running firmware, once the OTA layout check passed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OtaSlots {
    /// The board's OTA windows, as checked against the table.
    pub parts: OtaParts,
    /// The slot the chip booted from.
    pub booted: Part,
    /// The other slot: the only one an update writes.
    pub inactive: Part,
}

/// The flash and the windows, once the layout check passed.
struct Installed {
    flash: FlashStorage<'static>,
    bonds: Part,
    lfs: Part,
    ota: Option<OtaSlots>,
}

/// A region the windowed operations reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Region {
    /// The bond or the `/lfs` window.
    Data(Window),
    /// The inactive OTA slot.
    Slot,
    /// The running OTA slot, for reads only (the T-Deck's System info reads its image header).
    #[cfg(feature = "tdeck-ui")]
    Booted,
}

/// Whether [`write`] and [`erase`] may touch the region: not the running slot, which only reads
/// (only the T-Deck's build has it).
#[cfg(feature = "tdeck-ui")]
const fn writable(r: Region) -> bool {
    !matches!(r, Region::Booted)
}

impl Installed {
    /// The bounds of `r`; the inactive slot is read-only (absent) when OTA is off.
    fn part(&self, r: Region) -> Result<Part, FlashFault> {
        match r {
            Region::Data(Window::Bonds) => Ok(self.bonds),
            Region::Data(Window::Lfs) => Ok(self.lfs),
            Region::Slot => self.ota.map(|o| o.inactive).ok_or(FlashFault::ReadOnly),
            #[cfg(feature = "tdeck-ui")]
            Region::Booted => self.ota.map(|o| o.booted).ok_or(FlashFault::ReadOnly),
        }
    }
}

/// The installed flash; `None` until [`install`] passed.
static STATE: Mutex<CriticalSectionRawMutex, RefCell<Option<Installed>>> =
    Mutex::new(RefCell::new(None));

/// A buffer esp-storage can use without bouncing it through a 4 KiB stack buffer.
#[repr(C, align(4))]
struct Aligned([u8; CHUNK + WORD]);

fn map_range(e: RangeFault) -> FlashFault {
    match e {
        RangeFault::OutOfRange => FlashFault::OutOfRange,
        RangeFault::Misaligned => FlashFault::Misaligned,
    }
}

fn map_storage(e: FlashStorageError) -> FlashFault {
    match e {
        FlashStorageError::IoTimeout => FlashFault::Timeout,
        FlashStorageError::OutOfBounds => FlashFault::OutOfRange,
        FlashStorageError::NotAligned => FlashFault::Misaligned,
        _ => FlashFault::Failed,
    }
}

/// Takes the flash, checks `bonds`/`lfs` against `spec`, installs it in a
/// `CriticalSectionRawMutex` static.
///
/// # Errors
///
/// [`LayoutError`] if the table cannot be read or a window differs from `spec`; the regions then
/// stay read-only. A second call after a success does nothing and returns `Ok`.
pub fn install(flash: FLASH<'static>, spec: &'static BoardSpec) -> Result<(), LayoutError> {
    if STATE.lock(|s| s.borrow().is_some()) {
        return Ok(());
    }
    let mut flash = FlashStorage::new(flash);
    // The windows are the geometry the stores were built for.
    if spec.bonds.len != BONDS_LEN {
        return Err(LayoutError::Mismatch(spec.bonds.label));
    }
    if spec.lfs.len != LFS_LEN {
        return Err(LayoutError::Mismatch(spec.lfs.label));
    }
    // The flash size is read from the bootloader header that espflash wrote.
    if flash.capacity() < spec.flash_size as usize {
        warn!(
            "flash: header says {} KiB, board has {} KiB",
            flash.capacity() / 1024,
            spec.flash_size / 1024
        );
        return Err(LayoutError::Mismatch("flash"));
    }
    let mut buf = [0u8; PARTITION_TABLE_MAX_LEN];
    let table = read_partition_table(&mut flash, &mut buf).map_err(|_| {
        warn!("flash: partition table unreadable");
        LayoutError::TableUnreadable
    })?;
    let mut rows: heapless::Vec<PartitionEntry, MAX_ROWS> = heapless::Vec::new();
    for e in table.iter() {
        // The table cannot hold more rows than MAX_ROWS; a row that does not fit would be a bug,
        // and the layout is then refused rather than checked partially.
        rows.push(e).map_err(|_| LayoutError::TableUnreadable)?;
    }
    let entries = rows.iter().map(|e| Entry {
        label: e.label_as_str(),
        offset: e.offset(),
        len: e.len(),
    });
    check_layout(spec.bonds, spec.lfs, spec.flash_size, entries.clone()).map_err(|f| {
        warn!("flash: layout {f:?}; the store stays read-only");
        LayoutError::from(f)
    })?;
    info!(
        "flash: bonds {:#x}+{:#x}, lfs {:#x}+{:#x}",
        spec.bonds.offset, spec.bonds.len, spec.lfs.offset, spec.lfs.len
    );
    let ota = spec.ota.and_then(|parts| {
        if let Err(f) = check_ota_layout(&parts, spec.flash_size, entries.clone()) {
            warn!("ota: layout {f:?}; OTA updates are off");
            return None;
        }
        let booted = match table.booted_partition() {
            Ok(Some(e)) => e.offset(),
            _ => {
                warn!("ota: booted partition unknown; OTA updates are off");
                return None;
            }
        };
        let Some((booted, inactive)) = inactive_slot(&parts, booted) else {
            warn!("ota: booted from {booted:#x}, not an OTA slot; OTA updates are off");
            return None;
        };
        info!(
            "ota: running {} at {:#x}, inactive {} at {:#x}+{:#x}",
            booted.label, booted.offset, inactive.label, inactive.offset, inactive.len
        );
        Some(OtaSlots {
            parts,
            booted,
            inactive,
        })
    });
    STATE.lock(|s| {
        *s.borrow_mut() = Some(Installed {
            flash,
            bonds: spec.bonds,
            lfs: spec.lfs,
            ota,
        });
    });
    Ok(())
}

/// The OTA slots, if [`install`] passed and the OTA layout check found an inactive slot.
pub fn ota_slots() -> Option<OtaSlots> {
    STATE.lock(|s| s.borrow().as_ref().and_then(|i| i.ota))
}

/// Runs `f` on the installed flash inside one critical section, or refuses with
/// [`FlashFault::ReadOnly`].
fn with<R>(f: impl FnOnce(&mut Installed) -> Result<R, FlashFault>) -> Result<R, FlashFault> {
    STATE.lock(|s| match s.borrow_mut().as_mut() {
        Some(i) => f(i),
        None => Err(FlashFault::ReadOnly),
    })
}

/// Reads `buf.len()` bytes at `off` of region `w`; any alignment. The driver reads into a stack
/// buffer (internal RAM, see [`write`]); `buf` is filled from it after the read.
fn read(w: Region, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
    let len = with(|i| Ok(i.part(w)?.len))?;
    check_read(len, off, buf.len()).map_err(map_range)?;
    let mut done = 0;
    while done < buf.len() {
        // `off + done` stays below the window length, which fits u32.
        let at = off + done as u32;
        let head = at as usize % WORD;
        let take = (buf.len() - done).min(CHUNK - head);
        let span = (head + take).next_multiple_of(WORD);
        let mut bounce = Aligned([0; CHUNK + WORD]);
        with(|i| {
            let abs = i.part(w)?.offset + at - head as u32;
            let words = &mut bounce.0[..span];
            // Always aligned (`Aligned`), but the compiler loses track of that in the slicing.
            // This check tells it again, so it drops `read_nor`'s path for unaligned buffers,
            // whose 4 KiB buffer would otherwise be in the stack frame of every read.
            if !(words.as_ptr() as usize).is_multiple_of(WORD) {
                return Err(FlashFault::Misaligned);
            }
            i.flash.read_nor(abs, words).map_err(map_storage)
        })?;
        buf[done..done + take].copy_from_slice(&bounce.0[head..head + take]);
        done += take;
    }
    Ok(())
}

/// Programs `data` at `off` of region `w`, `IO` aligned, one page per critical section.
///
/// `data` may live anywhere, PSRAM included: each page is first copied into a stack buffer and
/// only that buffer is handed to the driver. Keep it so. The cache is off while the flash is
/// programmed, so a source in PSRAM (or in mapped flash) could not be read then; stacks are
/// always in internal RAM (esp-rtos allocates them from internal memory).
fn write(w: Region, off: u32, data: &[u8]) -> Result<(), FlashFault> {
    #[cfg(feature = "tdeck-ui")]
    {
        debug_assert!(writable(w), "write to a read-only region");
        if !writable(w) {
            return Err(FlashFault::ReadOnly);
        }
    }
    let len = with(|i| Ok(i.part(w)?.len))?;
    check_write(len, IO as u32, off, data.len()).map_err(map_range)?;
    for (n, piece) in data.chunks(CHUNK).enumerate() {
        let mut bounce = Aligned([0; CHUNK + WORD]);
        debug_assert!(
            crate::pure::memmap::is_internal_dram(bounce.0.as_ptr() as usize),
            "flash bounce buffer outside internal RAM"
        );
        bounce.0[..piece.len()].copy_from_slice(piece);
        let at = off + (n * CHUNK) as u32;
        with(|i| {
            let abs = i.part(w)?.offset + at;
            let words = &bounce.0[..piece.len()];
            // As in `read`: always aligned, and the check keeps a 4 KiB buffer off the stack.
            if !(words.as_ptr() as usize).is_multiple_of(WORD) {
                return Err(FlashFault::Misaligned);
            }
            i.flash.write_nor(abs, words).map_err(map_storage)
        })?;
    }
    Ok(())
}

/// Erases `len` bytes at `off` of region `w`, block aligned, one sector per critical section.
fn erase(w: Region, off: u32, len: u32) -> Result<(), FlashFault> {
    #[cfg(feature = "tdeck-ui")]
    {
        debug_assert!(writable(w), "erase of a read-only region");
        if !writable(w) {
            return Err(FlashFault::ReadOnly);
        }
    }
    let wlen = with(|i| Ok(i.part(w)?.len))?;
    check_erase(wlen, SECTOR, off, len).map_err(map_range)?;
    for at in (off..off + len).step_by(BLOCK) {
        with(|i| {
            let abs = i.part(w)?.offset + at;
            i.flash.erase(abs, abs + SECTOR).map_err(map_storage)
        })?;
    }
    Ok(())
}

/// The `/lfs` window (96 blocks of 4 KiB).
#[derive(Debug, Default)]
pub struct LfsRegion;

impl LfsRegion {
    /// A handle on the window; it reaches the flash only after [`install`].
    pub const fn new() -> Self {
        Self
    }
}

/// The bond store window (4 blocks of 4 KiB: the A/B slots).
#[derive(Debug, Default)]
pub struct BondRegion;

impl BondRegion {
    /// A handle on the window; it reaches the flash only after [`install`].
    pub const fn new() -> Self {
        Self
    }
}

impl BlockDevice for LfsRegion {
    const BLOCK_SIZE: usize = BLOCK;
    const BLOCK_COUNT: usize = LFS_BLOCKS;
    const READ_SIZE: usize = IO;
    const PROG_SIZE: usize = IO;

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        read(Region::Data(Window::Lfs), off, buf)
    }

    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
        write(Region::Data(Window::Lfs), off, data)
    }

    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
        erase(Region::Data(Window::Lfs), off, len)
    }
}

impl BlockDevice for BondRegion {
    const BLOCK_SIZE: usize = BLOCK;
    const BLOCK_COUNT: usize = BOND_BLOCKS;
    const READ_SIZE: usize = IO;
    const PROG_SIZE: usize = IO;

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        read(Region::Data(Window::Bonds), off, buf)
    }

    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
        write(Region::Data(Window::Bonds), off, data)
    }

    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
        erase(Region::Data(Window::Bonds), off, len)
    }
}

/// Erases the whole bond window (factory reset), one block at a time.
///
/// # Errors
///
/// [`FlashFault`] if the window is not installed or an erase fails.
pub fn erase_bond_region() -> Result<(), FlashFault> {
    erase(Region::Data(Window::Bonds), 0, BONDS_LEN)
}

/// Blocks [`erase_data_block`] covers: 4 bond blocks, then 96 `/lfs` blocks (the fault console).
pub const DATA_BLOCKS: u32 = (BOND_BLOCKS + LFS_BLOCKS) as u32;

/// Erases data block `i` (`0..DATA_BLOCKS`). The caller feeds the watchdog and yields between
/// blocks.
///
/// # Errors
///
/// [`FlashFault::OutOfRange`] for `i >= DATA_BLOCKS`; otherwise as [`erase_bond_region`].
pub fn erase_data_block(i: u32) -> Result<(), FlashFault> {
    let (w, off) =
        data_block(i, BOND_BLOCKS as u32, LFS_BLOCKS as u32).ok_or(FlashFault::OutOfRange)?;
    erase(Region::Data(w), off, SECTOR)
}

// --- the inactive OTA slot ------------------------------------------------------------------------

/// Erases the 4 KiB sector at `off` of the inactive OTA slot (one critical section).
///
/// # Errors
///
/// [`FlashFault::ReadOnly`] without an inactive slot; [`FlashFault::OutOfRange`] or
/// [`FlashFault::Misaligned`] for a sector outside the slot or off a sector boundary; a driver
/// fault.
pub(crate) fn slot_erase(off: u32) -> Result<(), FlashFault> {
    erase(Region::Slot, off, SECTOR)
}

/// Programs `data` at `off` of the inactive OTA slot, one 256-byte page per critical section.
/// `off` and `data.len()` are multiples of 16.
///
/// # Errors
///
/// As [`slot_erase`].
pub(crate) fn slot_program(off: u32, data: &[u8]) -> Result<(), FlashFault> {
    write(Region::Slot, off, data)
}

/// Reads `buf.len()` bytes at `off` of the inactive OTA slot.
///
/// # Errors
///
/// As [`slot_erase`].
pub(crate) fn slot_read(off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
    read(Region::Slot, off, buf)
}

/// Reads `buf.len()` bytes at `off` of the running application slot (read-only; there is no way
/// to write or erase it). Only the T-Deck's System info uses it, to read its image header.
///
/// # Errors
///
/// [`FlashFault::ReadOnly`] without OTA slots; [`FlashFault::OutOfRange`] past the slot.
#[cfg(feature = "tdeck-ui")]
pub(crate) fn booted_read(off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
    read(Region::Booted, off, buf)
}

/// Runs `f` on an `OtaUpdater` over the installed flash: the only way this firmware writes
/// `otadata`.
///
/// The whole call is one critical section: an `otadata` update rewrites one or two 4 KiB sectors
/// (about 70 ms for both), and nothing else may reach the flash meanwhile. Callers use it at
/// boot, once per run and once per update.
///
/// # Errors
///
/// [`FlashFault::ReadOnly`] if the flash is not installed or the OTA layout check did not pass;
/// [`FlashFault::Failed`] if the updater cannot read the table.
pub(crate) fn with_updater<R>(
    f: impl FnOnce(&mut OtaUpdater<'_, 'static>) -> R,
) -> Result<R, FlashFault> {
    with(|i| {
        if i.ota.is_none() {
            return Err(FlashFault::ReadOnly);
        }
        let mut buf = [0u8; PARTITION_TABLE_MAX_LEN];
        let mut updater =
            OtaUpdater::new(&mut i.flash, &mut buf).map_err(|_| FlashFault::Failed)?;
        Ok(f(&mut updater))
    })
}
