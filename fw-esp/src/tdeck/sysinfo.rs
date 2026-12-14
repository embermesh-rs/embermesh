//! What the on-device "System info" app shows about this firmware (the UI's
//! `em_ui::model::SystemInfo`): the running slot and its image size, the static RAM, the heaps,
//! the main stack's high-water mark and the reset reason.
//!
//! The bridge calls [`read`] on the mesh task, outside its lock, at most every five seconds
//! (`em_app::ui_bridge::SYSTEM_PERIOD_MS`), and hands the last reading to the UI. Nothing here
//! allocates or blocks beyond short critical sections: the heap's counters and, once, the image
//! header's few small flash reads.
//!
//! Where each value comes from:
//!
//! - slot: the OTA slot the chip booted from (`chip::flash::ota_slots`), its label and length;
//! - image length: the running slot's own image header, walked segment by segment
//!   ([`crate::pure::sysinfo::image_len`]), read once;
//! - static RAM: the linker's `.data` and `.bss` bounds (`chip::sysmem::static_ram`);
//! - heaps: `esp_alloc::HEAP.stats()`, region by region, split by the regions' capability
//!   (internal or external). esp-alloc 0.11 keeps counters and offers no largest free block
//!   without walking the heap, so there is none;
//! - stack: the painted main stack (`chip::sysmem::main_stack`);
//! - reset reason: the text the boot made for `get pwrmgt.bootreason`, kept by
//!   [`set_reset_reason`].

use core::cell::{Cell, RefCell};

use em_ui::model::{HeapUse, RESET_REASON_MAX, StackUse, SystemInfo};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use esp_alloc::MemoryCapability;
use log::warn;

use crate::chip::{flash, sysmem};
use crate::pure::reset::REASON_LEN;
use crate::pure::sysinfo::image_len;

// The UI keeps the whole reason the boot made.
const _: () = assert!(REASON_LEN == RESET_REASON_MAX);

/// The text of the last reset, set once at boot.
static RESET: Mutex<CriticalSectionRawMutex, RefCell<heapless::String<RESET_REASON_MAX>>> =
    Mutex::new(RefCell::new(heapless::String::new()));

/// The running image's length: `None` until it was read, `Some(None)` if it could not be.
static IMAGE: Mutex<CriticalSectionRawMutex, Cell<Option<Option<u32>>>> =
    Mutex::new(Cell::new(None));

/// Keeps the text of the last reset for the System info (the boot calls it once).
pub fn set_reset_reason(text: &str) {
    RESET.lock(|r| {
        let mut r = r.borrow_mut();
        r.clear();
        // The text is at most `REASON_LEN`, the size of this string; a longer one is cut.
        let _ = r.push_str(&text[..text.floor_char_boundary(RESET_REASON_MAX)]);
    });
}

/// The length of the running image, read from its header the first time.
fn running_image_len(slot_len: u32) -> Option<u32> {
    if let Some(known) = IMAGE.lock(Cell::get) {
        return known;
    }
    let len = image_len(slot_len, |off, buf| flash::booted_read(off, buf).is_ok());
    if len.is_none() {
        warn!("sysinfo: the running image's header is unreadable");
    }
    IMAGE.lock(|c| c.set(Some(len)));
    len
}

/// The internal and the PSRAM heap, summed over the regions of each kind.
fn heaps() -> (Option<HeapUse>, Option<HeapUse>) {
    let stats = esp_alloc::HEAP.stats();
    let (mut internal, mut external): (Option<HeapUse>, Option<HeapUse>) = (None, None);
    for r in stats.region_stats.iter().flatten() {
        let slot = if r.capabilities.contains(MemoryCapability::External) {
            &mut external
        } else if r.capabilities.contains(MemoryCapability::Internal) {
            &mut internal
        } else {
            continue;
        };
        let add = |a: u32, b: usize| a.saturating_add(u32::try_from(b).unwrap_or(u32::MAX));
        let h = slot.get_or_insert_with(HeapUse::default);
        h.size = add(h.size, r.size);
        h.used = add(h.used, r.used);
    }
    (internal, external)
}

/// One reading of everything the System info shows.
pub fn read() -> SystemInfo {
    let mut info = SystemInfo::default();
    if let Some(slots) = flash::ota_slots() {
        let _ = info.slot.push_str(slots.booted.label);
        info.slot_bytes = Some(slots.booted.len);
        info.image_bytes = running_image_len(slots.booted.len);
    }
    info.static_ram = Some(sysmem::static_ram());
    (info.heap_internal, info.heap_psram) = heaps();
    info.stack = sysmem::main_stack().map(|(size, min_free)| StackUse { size, min_free });
    RESET.lock(|r| info.reset_reason = r.borrow().clone());
    info
}
