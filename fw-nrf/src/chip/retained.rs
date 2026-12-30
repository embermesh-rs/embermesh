//! The retained wall clock in `.em_retained`.
//!
//! Three words, `em_app::clock::encode_now(t)` (whose magic word also says whether a GPS time
//! is vouched for), and a fourth with the boot marker (a copy of `GPREGRET2`, which a watchdog
//! reset clears), in a NOLOAD section that the `memory.x` of `memory_x.rs`
//! places in its own 32-byte `RETAINED` memory region at a fixed address just below the stack
//! (0x20039FE0, but in the companions, whose stack is larger, 0x20037FE0 on the nRF52840 and
//! 0x200393E0 on the nRF54L15, 0x20039BE0 in its `-dev` image). The startup code never writes it,
//! so it survives a soft reset, a watchdog reset and a panic reset, and the address is the same in
//! every release build of a role, so it also survives a flash through the UF2 bootloader. A change between
//! a companion and another role reads another address: usually no kept clock, but after a change
//! there and back without a power cycle the block from before the first change can still be whole,
//! and the clock then resumes behind (a clock source or `time` corrects it). It cannot sit after
//! `.bss`: the bootloader/MBR
//! wipes RAM from the bottom up to about 0x2000D000 on every soft reset (measured on hardware),
//! and the linker asserts the block is above that. After a power cycle the words hold noise,
//! which the magic word and the check word reject; after a short supply dip they can still be
//! intact.
//!
//! Every accessor is a plain function: callers (the mesh hooks, the panic handler, the halts)
//! never touch the block. The one `unsafe` block in this module is the volatile access to it.

use core::mem::MaybeUninit;

use em_app::clock::{Keeper, Kept, decode};
use embassy_time::Instant;

use crate::pure::hibernate::HIBERNATING_WORD;

/// Words of the block: three of clock (`em_app::clock::encode_now`), one of boot marker, one of
/// slew lead (`em_app::clock::encode_lead`; older images do not know it). The nRF54L's own
/// retained words follow in the same 32-byte region, which leaves no room for a sixth.
const WORDS: usize = 5;
/// Index of the boot-marker word.
const MARK_WORD: usize = 3;
/// Index of the slew-lead word.
const LEAD_WORD: usize = 4;

/// The block. `static mut` because the volatile accesses below are its only users; it is never
/// referenced, only addressed through raw pointers.
#[unsafe(link_section = ".em_retained")]
static mut RETAINED: MaybeUninit<[u32; WORDS]> = MaybeUninit::uninit();

/// The time last kept in the block, for [`store_estimate`].
static KEEPER: Keeper = Keeper::new();

fn now_ms() -> u32 {
    // The wrapping millisecond clock the mesh uses.
    Instant::now().as_millis() as u32
}

/// Reads word `i` of the block (whatever the RAM holds at power-up if never written), and, if
/// `new` is given, replaces it. This is the one `unsafe` block of the module.
fn word(i: usize, new: Option<u32>) -> u32 {
    assert!(i < WORDS, "retained word index out of range");
    let base = (&raw mut RETAINED).cast::<MaybeUninit<u32>>();
    // SAFETY: `base` points at the 20-byte, 4-byte aligned static `RETAINED`, which is only
    // ever accessed through this function's volatile reads and writes (no references to it
    // exist), and `i < WORDS` (asserted above). The chip has one core; the only context that can
    // interrupt a caller is an interrupt handler, none of which touches the block, and the panic
    // handler runs with everything else stopped. The word is read as `MaybeUninit<u32>` (a
    // volatile read, so the compiler learns nothing about the value and cannot treat it as
    // undefined), and only then taken as a `u32`: powered RAM always holds some bit pattern,
    // which `decode` (clock) and `load_mark` (marker) validate with a magic and a check.
    unsafe {
        let old = base.add(i).read_volatile().assume_init();
        if let Some(w) = new {
            base.add(i).write_volatile(MaybeUninit::new(w));
        }
        old
    }
}

/// Reads the three clock words, and, if `new` is given, replaces them.
fn access(new: Option<[u32; 3]>) -> [u32; 3] {
    let mut old = [0u32; 3];
    for (i, slot) in old.iter_mut().enumerate() {
        *slot = word(i, new.map(|w| w[i]));
    }
    old
}

/// High half of the marker word: a magic that random RAM almost never matches.
const MARK_MAGIC: u32 = 0xB007_0000;

/// The boot marker byte kept next to the clock, as a copy of `GPREGRET2`: the watchdog reset
/// clears `GPREGRET2` (measured on the Heltec T1), but this RAM survives it.
pub fn load_mark() -> Option<u8> {
    let w = word(MARK_WORD, None);
    let byte = (w & 0xFF) as u8;
    let check = ((w >> 8) & 0xFF) as u8;
    (w & 0xFFFF_0000 == MARK_MAGIC && check == !byte).then_some(byte)
}

/// Stores the marker byte (0 for "no marker"; that is a valid, empty marker).
pub fn store_mark(byte: u8) {
    word(
        MARK_WORD,
        Some(MARK_MAGIC | (u32::from(!byte) << 8) | u32::from(byte)),
    );
}

/// Marks in the marker word that the node hibernates on a low battery, or goes down to. The word
/// then holds no boot marker; the next marker written replaces it, so it lasts for one boot. Unlike
/// the shutdown marker it needs no working flash.
pub fn store_hibernating() {
    word(MARK_WORD, Some(HIBERNATING_WORD));
}

/// Whether [`store_hibernating`] was the last to write the marker word.
pub fn load_hibernating() -> bool {
    word(MARK_WORD, None) == HIBERNATING_WORD
}

/// The time saved before the last reset, if the retained block is intact and plausible.
pub fn load() -> Option<u32> {
    decode(access(None))
}

/// Writes the clock words and the slew-lead word.
fn write(k: Kept) {
    access(Some(k.clock));
    word(LEAD_WORD, Some(k.lead));
}

/// Saves `t` (Unix seconds) in the retained block, and returns whether it did. A time outside `em_app::clock::is_storable`
/// (not after 2026-03-01, or more than 20 years past the build) is refused.
pub fn store(t: u32) -> bool {
    KEEPER
        .store(t, now_ms(), crate::BUILD_EPOCH)
        .map(write)
        .is_some()
}

/// An explicit clock set: [`store`], but a time too early to be kept discards the retained one.
pub fn set(t: u32) {
    if let Some(k) = KEEPER.set(t, now_ms(), crate::BUILD_EPOCH) {
        write(k);
    }
}

/// Saves the part of a slew still to run (`lead_secs`, 0 for none) with the time `shown` that
/// was stored with it, so a reset in the middle of a slew can resume it.
pub fn store_lead(shown: u32, lead_secs: u32) {
    word(LEAD_WORD, Some(KEEPER.store_lead(shown, lead_secs)));
}

/// The slew-lead word, for `em_app::clock::restore_slew` at boot.
pub fn load_lead_word() -> u32 {
    word(LEAD_WORD, None)
}

/// Saves the best estimate of the current time: the last stored time plus the uptime since. Does
/// nothing if no time is kept. For the panic handler and the halts, which have no wall clock at
/// hand.
pub fn store_estimate() {
    if let Some(k) = KEEPER.estimate(now_ms(), crate::BUILD_EPOCH) {
        write(k);
    }
}

/// The raw words of the retained block, for `em_app::clock::restore` at boot.
///
/// A restored time is never earlier than the build epoch (the firmware cannot have run before it
/// was built), so a stale or corrupted-but-valid block cannot pull the clock back before it.
pub fn load_words() -> [u32; 3] {
    em_app::clock::clamp_restored(access(None), crate::BUILD_EPOCH)
}
