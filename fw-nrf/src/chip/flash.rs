//! The blocking MPSL flash bridge and the two regions on it (P4-DESIGN section 5), from spike S4.
//!
//! littlefs2 and the bond store are synchronous, `nrf_mpsl::Flash` is async. The bridge spins on
//! the calling thread and polls the flash future each time its waker fires. Two things make that
//! work:
//!
//! 1. The timeslot callbacks (erase and program steps) run in MPSL's interrupts, so they progress
//!    while the thread spins.
//! 2. MPSL's low-priority work (`mpsl_low_priority_process`, which delivers the timeslot
//!    session-closed signal the next flash call waits for) is normally run by `mpsl_task` on the
//!    executor. That task cannot run while this thread is blocked, so the bridge calls the
//!    function itself on every spin.
//!
//! The price is that the whole thread executor (mesh loop, USB, BLE host) stalls for the duration
//! of each call; the radio executor (P3), MPSL and the controller's link layer keep running in
//! interrupts. Each call is bounded by [`OP_TIMEOUT_MS`].
//!
//! The bridge lives in one `static` guarded by a thread-mode mutex and is borrowed only inside a
//! single synchronous call, so it can never be reached from an interrupt or re-entered.

use core::cell::RefCell;
use core::future::Future;
use core::pin::pin;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

use super::FlashPeri;
use super::layout::{BOND_LEN, BOND_START, LFS_LEN, LFS_START, PAGE, PROG};
use crate::pure::window::Window;
use em_app::ThreadMode;
use em_app::storage::{BlockDevice, FlashFault};
use embassy_nrf::Peri;
use embassy_sync::blocking_mutex::Mutex;
use embassy_time::Instant;
use nrf_sdc::mpsl::{Flash, FlashError, MultiprotocolServiceLayer, raw};

/// Per-operation timeout of the bridge, milliseconds.
pub const OP_TIMEOUT_MS: u32 = 3000;

/// Holds a value that is only ever touched from thread mode (the mutex around it asserts that).
struct ThreadOnly<T>(T);

// SAFETY: the only `ThreadOnly` is inside `FLASH`, whose `ThreadMode` mutex panics when locked
// outside thread mode, so the value is never accessed from an interrupt; the chip has one core,
// so the thread-mode code is the only context that ever touches it. `Flash` is `!Send` only
// because it holds a reference to the (also thread-mode-only) `MultiprotocolServiceLayer`.
unsafe impl<T> Send for ThreadOnly<T> {}

/// Blocking flash access through MPSL timeslots.
#[derive(Debug)]
pub struct FlashBridge {
    _private: (),
}

static FLASH: Mutex<ThreadMode, RefCell<Option<ThreadOnly<Flash<'static>>>>> =
    Mutex::new(RefCell::new(None));

/// Set by [`WAKER`] when the future being driven by [`block_on`] is woken.
///
/// A static, not a local: `nrf_mpsl::Flash` keeps a clone of the waker in its global state after
/// the future finishes, and an MPSL interrupt may still wake it later. A late wake only sets the
/// flag, which at worst causes one spurious poll in the next `block_on`.
static WOKEN: AtomicBool = AtomicBool::new(false);

static WAKER_VTABLE: RawWakerVTable =
    RawWakerVTable::new(waker_clone, waker_wake, waker_wake, waker_drop);

fn waker_clone(_: *const ()) -> RawWaker {
    RawWaker::new(ptr::null(), &WAKER_VTABLE)
}

fn waker_wake(_: *const ()) {
    WOKEN.store(true, Ordering::Release);
}

fn waker_drop(_: *const ()) {}

/// Waker that sets [`WOKEN`]. Wakes may come from MPSL interrupts.
// SAFETY: the vtable functions ignore the data pointer and only touch the `WOKEN` atomic, so they
// are thread- and interrupt-safe, and clone and drop need no bookkeeping.
static WAKER: Waker = unsafe { Waker::from_raw(RawWaker::new(ptr::null(), &WAKER_VTABLE)) };

/// Drives `fut` to completion on this thread while MPSL's low-priority processing keeps running.
/// `fut` is polled once at the start and then only after its waker fires. Gives up after
/// [`OP_TIMEOUT_MS`]: the future is dropped, which closes its timeslot session; the flash
/// operation it started may be left partly done (a half-erased page or a short write), so a
/// timeout means the touched range is in an unknown state.
///
/// Must be called in thread mode: in an interrupt handler, the MPSL interrupts this waits on
/// might not be able to preempt it.
fn block_on<F: Future>(fut: F) -> Result<F::Output, FlashFault> {
    debug_assert!(
        cortex_m::peripheral::SCB::vect_active()
            == cortex_m::peripheral::scb::VectActive::ThreadMode,
        "flash block_on called from an exception handler"
    );
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(&WAKER);
    let start = Instant::now();
    // The first poll is unconditional: it registers the waker and starts the operation.
    WOKEN.store(true, Ordering::Relaxed);
    loop {
        if WOKEN.swap(false, Ordering::Acquire)
            && let Poll::Ready(v) = fut.as_mut().poll(&mut cx)
        {
            return Ok(v);
        }
        process_mpsl_low_priority();
        super::wdt::kick();
        if start.elapsed().as_millis() > u64::from(OP_TIMEOUT_MS) {
            return Err(FlashFault::Timeout);
        }
    }
}

/// Runs MPSL's low-priority work, which `mpsl_task` cannot do while [`block_on`] blocks the
/// executor. This is what delivers the timeslot session-closed signal that wakes the flash
/// future.
fn process_mpsl_low_priority() {
    // SAFETY: `mpsl_low_priority_process` must not run concurrently with itself and must be
    // called from thread context (checked by the `debug_assert` in `block_on`, its only caller).
    // Its only other caller is `MultiprotocolServiceLayer::run`, polled by `mpsl_task` on this
    // same single-threaded thread-mode executor; that task cannot be running while this thread is
    // inside a blocking flash call, and nothing calls it from an interrupt.
    unsafe { raw::mpsl_low_priority_process() };
}

fn map_err(e: FlashError) -> FlashFault {
    match e {
        FlashError::OutOfBounds => FlashFault::OutOfRange,
        FlashError::Unaligned => FlashFault::Misaligned,
        FlashError::Mpsl(_) => FlashFault::Failed,
    }
}

/// 4-byte aligned scratch for sources that are not.
#[repr(align(4))]
struct Aligned([u8; 64]);

impl FlashBridge {
    /// Takes the flash controller and makes the bridge available to every region.
    ///
    /// # Panics
    ///
    /// If the MPSL flash was already taken (called twice).
    pub fn install(
        mpsl: &'static MultiprotocolServiceLayer<'static>,
        flash: Peri<'static, FlashPeri>,
    ) {
        let flash = Flash::take(mpsl, flash);
        FLASH.lock(|c| *c.borrow_mut() = Some(ThreadOnly(flash)));
    }

    /// Whether the bridge is installed.
    pub fn is_installed() -> bool {
        FLASH.lock(|c| c.borrow().is_some())
    }

    fn with<T>(
        f: impl FnOnce(&mut Flash<'static>) -> Result<T, FlashFault>,
    ) -> Result<T, FlashFault> {
        FLASH.lock(|c| match c.borrow_mut().as_mut() {
            Some(flash) => f(&mut flash.0),
            None => Err(FlashFault::Failed),
        })
    }

    fn read(addr: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        Self::with(|f| f.read(addr, buf).map_err(map_err))
    }

    /// Erases `from..to` (page aligned) one page at a time: each page gets its own
    /// [`OP_TIMEOUT_MS`] budget in [`block_on`], and the watchdog is reloaded between pages
    /// ([`block_on`] kicks it while it waits and this does between pages), so a long erase is
    /// neither cut short nor a reset.
    ///
    /// A page whose erase timed out is abandoned mid-flight: [`block_on`] drops the future, which
    /// closes the timeslot session, but the page may be left half-erased, so the caller must
    /// treat the whole range as dirty on `Err` (littlefs and the bond store both do: an
    /// unreadable or failing-CRC page is rewritten).
    pub fn erase(from: u32, to: u32) -> Result<(), FlashFault> {
        let mut at = from;
        while at < to {
            let next = (at + PAGE).min(to);
            Self::erase_page_range(at, next)?;
            super::wdt::kick();
            at = next;
        }
        Ok(())
    }

    fn erase_page_range(from: u32, to: u32) -> Result<(), FlashFault> {
        crate::btrace!("FLASH erase begin {:#x} (thread blocked)", from);
        let t0 = Instant::now();
        let r = Self::with(|f| block_on(f.erase(from, to))?.map_err(map_err));
        crate::btrace!("FLASH erase end {} ms", t0.elapsed().as_millis());
        r
    }

    fn write(addr: u32, data: &[u8]) -> Result<(), FlashFault> {
        crate::btrace!("FLASH write {:#x} {} B (thread blocked)", addr, data.len());
        Self::with(|f| {
            if data.as_ptr().align_offset(4) == 0 {
                return block_on(f.write(addr, data))?.map_err(map_err);
            }
            // MPSL reads the source as words: bounce an unaligned source through aligned scratch.
            let mut scratch = Aligned([0; 64]);
            let mut at = addr;
            for chunk in data.chunks(scratch.0.len()) {
                scratch.0[..chunk.len()].copy_from_slice(chunk);
                block_on(f.write(at, &scratch.0[..chunk.len()]))?.map_err(map_err)?;
                at += chunk.len() as u32;
            }
            Ok(())
        })
    }
}

/// Reads, programs and erases inside `w` through the bridge, after the range and alignment checks.
fn read_in(w: Window, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
    let a = w.read_addr(off, buf.len())?;
    FlashBridge::read(a, buf)
}

fn write_in(w: Window, off: u32, data: &[u8]) -> Result<(), FlashFault> {
    let a = w.write_addr(off, data.len())?;
    if data.is_empty() {
        return Ok(());
    }
    FlashBridge::write(a, data)
}

fn erase_in(w: Window, off: u32, len: u32) -> Result<(), FlashFault> {
    let a = w.erase_addr(off, len)?;
    if len == 0 {
        return Ok(());
    }
    FlashBridge::erase(a, a + len)
}

/// `/lfs`: `layout::LFS_START` for `LFS_LEN` bytes (nRF52: 0xD4000..0xF4000, 32 blocks of 4096).
#[derive(Debug, Clone, Copy, Default)]
pub struct LfsRegion {}

impl LfsRegion {
    /// The region handle.
    pub const fn new() -> Self {
        Self {}
    }

    const WINDOW: Window = Window {
        start: LFS_START,
        len: LFS_LEN,
        prog: PROG,
    };
}

/// The bond store region: `layout::BOND_START` for `BOND_LEN` bytes (nRF52: 0xD0000..0xD4000).
#[derive(Debug, Clone, Copy, Default)]
pub struct BondRegion {}

impl BondRegion {
    /// The region handle.
    pub const fn new() -> Self {
        Self {}
    }

    const WINDOW: Window = Window {
        start: BOND_START,
        len: BOND_LEN,
        prog: PROG,
    };
}

/// Erases the whole bond region synchronously through the bridge (factory reset: the bonds'
/// LTKs must be gone before the reboot, with or without a BLE task). Tries up to
/// [`BOND_ERASE_TRIES`] times.
///
/// # Errors
///
/// The last [`FlashFault`] if every try failed.
pub fn erase_bond_region() -> Result<(), FlashFault> {
    let mut last = Ok(());
    for _ in 0..BOND_ERASE_TRIES {
        last = BondRegion::new().erase(0, BOND_LEN);
        if last.is_ok() {
            break;
        }
    }
    last
}

/// Tries of [`erase_bond_region`].
pub const BOND_ERASE_TRIES: u32 = 3;

impl BlockDevice for LfsRegion {
    const BLOCK_SIZE: usize = PAGE as usize;
    const BLOCK_COUNT: usize = (LFS_LEN / PAGE) as usize;
    const READ_SIZE: usize = 16;
    const PROG_SIZE: usize = 16;

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        read_in(Self::WINDOW, off, buf)
    }
    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
        write_in(Self::WINDOW, off, data)
    }
    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
        erase_in(Self::WINDOW, off, len)
    }
}

impl BlockDevice for BondRegion {
    const BLOCK_SIZE: usize = PAGE as usize;
    const BLOCK_COUNT: usize = (BOND_LEN / PAGE) as usize;
    // The flash's program unit: 4 bytes on the nRF52 NVMC, one 16-byte line on the nRF54L RRAM.
    const READ_SIZE: usize = PROG as usize;
    const PROG_SIZE: usize = PROG as usize;

    fn read(&mut self, off: u32, buf: &mut [u8]) -> Result<(), FlashFault> {
        read_in(Self::WINDOW, off, buf)
    }
    fn write(&mut self, off: u32, data: &[u8]) -> Result<(), FlashFault> {
        write_in(Self::WINDOW, off, data)
    }
    fn erase(&mut self, off: u32, len: u32) -> Result<(), FlashFault> {
        erase_in(Self::WINDOW, off, len)
    }
}
