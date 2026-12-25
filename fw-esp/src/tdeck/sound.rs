//! The T-Deck's loudspeaker (feature `lua-apps`): tones over I2S0, through DMA channel 1.
//!
//! **A tone has an end.** Each tone is a chain of DMA descriptors that point at one small block of
//! samples ([`crate::pure::app_tone`]). The last one has no next, so the hardware runs out of samples
//! by itself. If the main thread is held up, the next note comes late, but none goes on sounding.
//!
//! **How a note is ended.** [`sound_task`] waits for the computed length with a timer and then stops
//! the transfer, whether or not the hardware says that it is done. esp-hal's own waits for the end of
//! an I2S transfer are not used: they look at the peripheral's idle bit in a loop without a limit, on
//! the main thread.
//!
//! **Memory.** In silence there is only the task and its statics. The buffer, the driver and its clock
//! exist from the first note of a sequence to the last. Without memory for the buffer the sequence is
//! dropped.
//!
//! **The buffer** ([`buffer::ToneBuf`]) is given back to the heap only once the DMA channel is known to
//! rest. If that cannot be shown in time, it is left allocated for good and nothing is played until the
//! next restart, so this can cost one buffer and no more.
//!
//! **A risk that is left.** Two loops in esp-hal have no limit, and there is no way around them:
//! `I2s::new` waits until the peripheral has taken its settings over, and `I2sTx::write` until the DMA's
//! queue has its first samples or the channel reports something. Both take a few cycles on working
//! hardware. Should one hang, the main thread hangs with it, [`silence`] too, and the watchdog restarts
//! the device after 30 s ([`crate::chip::wdt`]).
//!
//! The pins are low whenever nothing plays.
//!
//! **The log.** What an app can bring about by playing is logged once for each app at the most
//! ([`Warned`], [`new_session`]).

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use em_ui::app::app_api::{Note, Notes, SoundCmd};
use embassy_executor::Spawner;
use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::Timer;
use esp_hal::Blocking;
use esp_hal::gpio::{AnyPin, Level as PinLevel, Output, OutputConfig};
use esp_hal::i2s::master::{Channels, DataFormat, I2s, I2sTxDmaTransfer, TdmConfig};
use esp_hal::peripherals::{DMA_CH1, I2S0};
use esp_hal::time::Rate;
use log::{error, warn};

pub use crate::pure::app_tone::Level;
use crate::pure::app_tone::{self, Tone};
use buffer::ToneBuf;

/// How long after its computed end a tone is stopped, µs: the start of the transfer and the last
/// samples in the peripheral's own queue.
const MARGIN_US: u64 = 3_000;
/// How often [`silence`] looks, 1 ms apart, before it goes on without an answer.
const SILENCE_LOOKS: u32 = 50;

/// The hardware of the loudspeaker, from the board module.
pub struct SoundHw {
    /// The I2S controller.
    pub i2s: I2S0<'static>,
    /// Its DMA channel. [`buffer`] knows its number.
    pub dma: DMA_CH1<'static>,
    /// Word select (GPIO5).
    pub ws: AnyPin<'static>,
    /// Data (GPIO6).
    pub data: AnyPin<'static>,
    /// Bit clock (GPIO7).
    pub bck: AnyPin<'static>,
}

impl core::fmt::Debug for SoundHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SoundHw").finish_non_exhaustive()
    }
}

/// What the task is to do.
#[derive(Debug)]
enum Order {
    /// For an app.
    App(SoundCmd),
    /// The [`SAMPLE`], for the user who has set a level.
    Sample,
}

/// What the user hears of a new level.
const SAMPLE: Note = Note { hz: 660, ms: 150 };

/// Something that is logged once in a session.
#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum Warned {
    Notes = 1 << 0,
    NoMemory = 1 << 1,
    WrongMemory = 1 << 2,
    I2s = 1 << 3,
    Dma = 1 << 4,
    NoEnd = 1 << 5,
    NoSilence = 1 << 6,
}

impl Warned {
    /// Whether this is the first time since [`new_session`].
    fn first(self) -> bool {
        let bit = self as u8;
        WARNED.fetch_or(bit, Ordering::Relaxed) & bit == 0
    }
}

/// The [`Warned`] of this session, a bit for each.
static WARNED: AtomicU8 = AtomicU8::new(0);

/// The hardware from the board module, until [`start`] gives it to the task.
static HW: Mutex<CriticalSectionRawMutex, RefCell<Option<SoundHw>>> =
    Mutex::new(RefCell::new(None));
/// The next thing to do. A newer command replaces one the task has not seen.
static COMMAND: Signal<CriticalSectionRawMutex, Order> = Signal::new();
/// The task has the buffer, the driver or the clock.
static HELD: AtomicBool = AtomicBool::new(false);
/// The DMA channel did not come to rest once, and a buffer was given up for it.
static BROKEN: AtomicBool = AtomicBool::new(false);
/// The [`Level`], as its number.
static LEVEL: AtomicU8 = AtomicU8::new(Level::Low as u8);
/// The task runs.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Why a sample was not played: a [`NotPlayed`] as its number, or 0.
static NO_SAMPLE: AtomicU8 = AtomicU8::new(0);

/// Hands the hardware over (the board module's `take`).
pub fn provide(hw: SoundHw) {
    HW.lock(|c| *c.borrow_mut() = Some(hw));
}

/// Starts the task, with the rest of the T-Deck's tasks. Does nothing on a board without the hardware.
pub fn start(spawner: Spawner) {
    let Some(hw) = HW.lock(|c| c.borrow_mut().take()) else {
        return;
    };
    match sound_task(hw) {
        Ok(t) => {
            spawner.spawn(t);
            STARTED.store(true, Ordering::Relaxed);
        }
        Err(e) => error!("cannot spawn the sound task: {e:?}"),
    }
}

/// Plays notes in place of what plays now, or stops. Returns at once. A sequence that
/// [`app_tone::check`] refuses is not played, and neither is one while the level is [`Level::Off`].
pub fn command(c: SoundCmd) {
    COMMAND.signal(Order::App(c));
}

/// An app begins: what was logged once may be logged again.
pub fn new_session() {
    WARNED.store(0, Ordering::Relaxed);
}

/// Lets the user hear the level that was just set. [`take_no_sample`] tells if that did not work.
pub fn sample() {
    COMMAND.signal(Order::Sample);
}

/// Why a [`sample`] could not be played, once.
pub fn take_no_sample() -> Option<NotPlayed> {
    match NO_SAMPLE.swap(0, Ordering::Relaxed) {
        0 => None,
        n if n == NotPlayed::NoMemory as u8 => Some(NotPlayed::NoMemory),
        _ => Some(NotPlayed::Hardware),
    }
}

/// Tells the UI task that a sample was not played.
fn no_sample(why: NotPlayed) {
    NO_SAMPLE.store(why as u8, Ordering::Relaxed);
    super::app_shelf::nudge();
}

/// Whether there is a loudspeaker on this board.
pub fn is_there() -> bool {
    STARTED.load(Ordering::Relaxed)
}

/// Whether nothing can be played any more until the next restart.
pub fn is_broken() -> bool {
    BROKEN.load(Ordering::Relaxed)
}

/// Stops what plays, and says whether everything was given back: I2S, its clock and the memory. It
/// returns as soon as that is so, or `false` after [`SILENCE_LOOKS`] looks. To be called on the main
/// thread, where the task runs.
///
/// After `false` the caller goes on with what it does, such as closing an app:
///
/// - That is safe for the memory. The buffer belongs to the task or is given up for good, never to the
///   caller, and nothing of an app is in it.
/// - The device may not be silent yet. The tone that sounds has its own end, at most two seconds after
///   its start, and the stop still waits for the task, which plays no further tone to its end.
/// - The buffer of 3.6 KiB may still be taken, so what needs the internal memory next may not get it.
///   Once a buffer was given up it is gone until the next restart, and this is always `false`.
///
/// It counts looks, not time: the task gets its turn between two of them, also when something else has
/// just held up the main thread.
#[must_use = "after `false` the sound may go on for a moment and hold its memory"]
pub async fn silence() -> bool {
    command(SoundCmd::Stop);
    for _ in 0..SILENCE_LOOKS {
        if !HELD.load(Ordering::Acquire) {
            return !BROKEN.load(Ordering::Relaxed);
        }
        Timer::after_millis(1).await;
    }
    if Warned::NoSilence.first() {
        warn!("sound: no silence in time");
    }
    false
}

/// How loud notes are played.
pub fn level() -> Level {
    Level::from_number(LEVEL.load(Ordering::Relaxed)).unwrap_or_default()
}

/// Sets how loud the next note is played. [`Level::Off`] also stops what plays.
pub fn set_level(l: Level) {
    LEVEL.store(l as u8, Ordering::Relaxed);
    if l == Level::Off {
        command(SoundCmd::Stop);
    }
}

/// Drives the three pins low.
fn pins_low(hw: &mut SoundHw) {
    for pin in [&mut hw.bck, &mut hw.ws, &mut hw.data] {
        // The pad stays low after the driver is dropped.
        let _ = Output::new(pin.reborrow(), PinLevel::Low, OutputConfig::default());
    }
}

/// Plays what [`command`] asks for.
#[embassy_executor::task]
async fn sound_task(mut hw: SoundHw) {
    pins_low(&mut hw);
    let mut next = None;
    loop {
        let c = match next.take() {
            Some(c) => c,
            None => COMMAND.wait().await,
        };
        let (notes, is_sample) = match c {
            Order::App(SoundCmd::Stop) => continue,
            Order::App(SoundCmd::Play(notes)) => (notes, false),
            Order::Sample => (Notes::from_iter([SAMPLE]), true),
        };
        if let Err(e) = app_tone::check(&notes) {
            if Warned::Notes.first() {
                warn!("sound: notes refused: {e:?}");
            }
            continue;
        }
        if level() == Level::Off {
            continue;
        }
        if is_broken() {
            if is_sample {
                no_sample(NotPlayed::Hardware);
            }
            continue;
        }
        HELD.store(true, Ordering::Release);
        #[cfg(feature = "lua-bench")]
        bench::begin();
        let played = play(&mut hw, &notes).await;
        pins_low(&mut hw);
        HELD.store(false, Ordering::Release);
        next = played.unwrap_or_else(|why| {
            if is_sample {
                no_sample(why);
            }
            None
        });
        if is_broken() {
            // The setting turns grey.
            super::app_shelf::nudge();
        }
        #[cfg(feature = "lua-bench")]
        bench::end();
    }
}

/// Why notes were not played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum NotPlayed {
    /// There was no memory for them.
    NoMemory = 1,
    /// The hardware did not take them, or it takes nothing any more.
    Hardware = 2,
}

/// Plays the notes. Returns early with a command that came meanwhile. The driver, its clock and the
/// buffer are gone when it returns.
async fn play(hw: &mut SoundHw, notes: &[Note]) -> Result<Option<Order>, NotPlayed> {
    let Some(buf) = ToneBuf::new() else {
        if Warned::NoMemory.first() {
            warn!("sound: no memory, notes dropped");
        }
        return Err(NotPlayed::NoMemory);
    };
    #[cfg(feature = "lua-bench")]
    bench::look_at_memory();
    let config = TdmConfig::new_tdm_philips()
        .with_sample_rate(Rate::from_hz(app_tone::RATE))
        .with_data_format(DataFormat::Data16Channel16)
        .with_channels(Channels::STEREO);
    let i2s = match I2s::new(hw.i2s.reborrow(), hw.dma.reborrow(), config) {
        Ok(i2s) => i2s,
        Err(e) => {
            if Warned::I2s.first() {
                error!("sound: I2S: {e:?}");
            }
            return Err(NotPlayed::Hardware);
        }
    };
    let mut tx = i2s
        .i2s_tx
        .with_bclk(hw.bck.reborrow())
        .with_ws(hw.ws.reborrow())
        .with_dout(hw.data.reborrow())
        .build();
    clock::set_divider();
    // After `tx`, so that it is dropped before it, while the driver still keeps the DMA's clock on.
    let mut buf = buf;
    for note in notes {
        let Some(tone) = Tone::new(*note) else {
            // A pause: `check` let nothing else through.
            let pause = Timer::after_millis(u64::from(note.ms));
            if let Either::First(c) = select(COMMAND.wait(), pause).await {
                return Ok(Some(c));
            }
            continue;
        };
        if !buf.fill(&tone, level()) {
            return Err(NotPlayed::Hardware);
        }
        #[cfg(feature = "lua-bench")]
        let since = embassy_time::Instant::now();
        let transfer = match tx.write(buf) {
            Ok(t) => t,
            // The buffer in the error looks after itself, as anywhere.
            Err((e, _, _)) => {
                if Warned::Dma.first() {
                    error!("sound: DMA: {e:?}");
                }
                return Err(NotPlayed::Hardware);
            }
        };
        #[cfg(not(feature = "lua-bench"))]
        let came = until_end(&transfer, tone.micros()).await;
        #[cfg(feature = "lua-bench")]
        let came = bench::observe(&transfer, tone.micros(), since).await;
        // This only asks the hardware to stop.
        (tx, buf) = transfer.stop();
        #[cfg(feature = "lua-bench")]
        let since = embassy_time::Instant::now();
        let rests = buf.rest();
        #[cfg(feature = "lua-bench")]
        bench::stopped(rests, since.elapsed());
        if came.is_some() || !rests {
            return Ok(came);
        }
    }
    Ok(None)
}

type Transfer<'d> = I2sTxDmaTransfer<'d, Blocking, ToneBuf>;

/// Waits for the end of a tone of `micros` by the clock, or for a command, which it returns.
async fn until_end(transfer: &Transfer<'_>, micros: u64) -> Option<Order> {
    match select(COMMAND.wait(), Timer::after_micros(micros + MARGIN_US)).await {
        Either::First(c) => Some(c),
        Either::Second(()) => {
            if !transfer.is_done() && Warned::NoEnd.first() {
                warn!("sound: a tone had not ended by itself");
            }
            None
        }
    }
}

/// The clock of the transmitter, which esp-hal sets wrongly.
mod clock {
    #![allow(unsafe_code)] // Register fields, see the SAFETY comment.

    use esp_hal::peripherals::I2S0;

    use crate::pure::app_tone::CLOCK_DIVIDER;

    /// Sets the divider of the I2S clock to [`CLOCK_DIVIDER`], without a fraction. To be called after
    /// esp-hal has set the transmitter up and before the first transfer; esp-hal does not touch the
    /// divider again after that.
    ///
    /// esp-hal 1.2.2 sets `yn1` for a divider without a fraction, and the chip then divides by one
    /// more: on the device all tones were longer by 41/40. It also writes all parts of the divider at
    /// once, while ESP-IDF (`i2s_ll_tx_set_raw_clk_div`) goes through a small divider and writes one
    /// part at a time, as is done here. 1.2.3 is the same. esp-hal 1.3.0 does both as ESP-IDF, so this
    /// can go with an update to it.
    pub(super) fn set_divider() {
        let i2s = I2S0::regs();
        let (whole, part) = (i2s.tx_clkm_conf(), i2s.tx_clkm_div_conf());
        // SAFETY: the fields take any number of their width, and these are dividers that ESP-IDF uses
        // too. They concern only the clock of this transmitter, which runs already while no transfer
        // has begun, and nobody else writes these registers: the driver that the caller holds has the
        // peripheral.
        unsafe {
            whole.modify(|_, w| w.tx_clkm_div_num().bits(2));
            part.modify(|_, w| w.tx_clkm_div_yn1().clear_bit());
            part.modify(|_, w| w.tx_clkm_div_y().bits(1));
            part.modify(|_, w| w.tx_clkm_div_z().bits(0));
            part.modify(|_, w| w.tx_clkm_div_x().bits(0));
            // The target: ESP-IDF now writes `yn1`, `z`, `y` and `x`, of which only `y` changes.
            part.modify(|_, w| w.tx_clkm_div_y().bits(0));
            whole.modify(|_, w| w.tx_clkm_div_num().bits(CLOCK_DIVIDER));
        }
    }
}

/// The DMA buffer, with the `unsafe` for it.
mod buffer {
    #![allow(unsafe_code)] // Memory for the DMA, see the SAFETY comments.

    use core::alloc::{GlobalAlloc as _, Layout};
    use core::ptr::NonNull;
    use core::sync::atomic::{Ordering, compiler_fence};

    use esp_alloc::MemoryCapability;
    use esp_hal::delay::Delay;
    use esp_hal::dma::{BurstConfig, DmaDescriptor, DmaTxBuffer, Preparation};
    use esp_hal::peripherals::DMA;
    use esp_hal::time::{Duration, Instant};
    use log::error;

    use super::{BROKEN, Level, Warned};
    use crate::pure::app_tone::{BLOCK_MAX, CHAIN_MAX, Tone};
    use crate::pure::memmap::is_internal_dram;

    /// The number of the DMA channel in [`super::SoundHw::dma`].
    const CHANNEL: usize = 1;
    /// How long the channel has to come to rest after its reset. It takes a few bus cycles.
    const REST_MAX: Duration = Duration::from_micros(200);
    /// Bytes of a frame: 16 bits for each side.
    const FRAME: usize = size_of::<u32>();

    /// What the DMA reads.
    #[repr(C)]
    struct Memory {
        /// All of them point at `frames`.
        chain: [DmaDescriptor; CHAIN_MAX],
        /// The block of samples; both halves of a frame are the same.
        frames: [u32; BLOCK_MAX],
    }

    // What the DMA takes: three words for a descriptor, on a word, and 12 bits for the length.
    const _: () = assert!(size_of::<DmaDescriptor>() == 12 && align_of::<Memory>() == 4);
    const _: () = assert!(BLOCK_MAX * FRAME < 4096);

    /// The samples and descriptors of one tone, in internal memory of its own.
    ///
    /// It goes into a transfer whole and comes back from it. From [`DmaTxBuffer::prepare`] until
    /// [`rest`](Self::rest) has said `true` the hardware may still read it: then it is not written
    /// and not freed, also not by its `Drop`, whichever way it got there.
    pub(super) struct ToneBuf {
        memory: NonNull<Memory>,
        /// The descriptors in use.
        used: usize,
        /// The DMA may have it.
        lent: bool,
    }

    impl ToneBuf {
        /// Takes the memory; `None` if there is none.
        pub(super) fn new() -> Option<Self> {
            let layout = Layout::new::<Memory>();
            // SAFETY: the heap's own call, with a layout that is not empty.
            let p =
                unsafe { esp_alloc::HEAP.alloc_caps(MemoryCapability::Internal.into(), layout) };
            let memory = NonNull::new(p.cast::<Memory>())?;
            let (first, last) = (p as usize, p as usize + layout.size() - 1);
            if !memory.is_aligned() || !is_internal_dram(first) || !is_internal_dram(last) {
                if Warned::WrongMemory.first() {
                    error!("sound: the buffer is not in internal memory");
                }
                // SAFETY: allocated just above with this layout, and nobody else has it.
                unsafe { esp_alloc::HEAP.dealloc(p, layout) };
                return None;
            }
            // SAFETY: it is as large as a `Memory` and aligned for it, and nobody else has it. Zeros
            // are a valid `Memory`: null pointers, and numbers.
            unsafe { memory.write_bytes(0, 1) };
            Some(Self {
                memory,
                used: 0,
                lent: false,
            })
        }

        /// The memory, for the CPU; `None` while the DMA may have it.
        fn memory(&mut self) -> Option<&mut Memory> {
            if self.lent {
                return None;
            }
            // SAFETY: `new` made it valid, only `self` owns it, and the reference borrows `self`. The
            // DMA does not read it: `rest` has said so since it was last lent.
            Some(unsafe { self.memory.as_mut() })
        }

        /// Writes the tone and its chain. `false`: the DMA still has the buffer, and nothing was done.
        pub(super) fn fill(&mut self, tone: &Tone, level: Level) -> bool {
            let Some(memory) = self.memory() else {
                return false;
            };
            for (frame, sample) in memory.frames.iter_mut().zip(tone.samples(level)) {
                let half = u32::from(sample.cast_unsigned());
                *frame = half << 16 | half;
            }
            let data = memory.frames.as_mut_ptr().cast::<u8>();
            let first = memory.chain.as_mut_ptr();
            // At most `CHAIN_MAX` parts, all but the last of them whole blocks.
            let parts = tone.chain().count().min(CHAIN_MAX);
            for (i, (d, frames)) in memory.chain.iter_mut().zip(tone.chain()).enumerate() {
                *d = DmaDescriptor::EMPTY;
                d.set_size(frames * FRAME);
                d.set_length(frames * FRAME);
                d.buffer = data;
                if i + 1 < parts {
                    d.next = first.wrapping_add(i + 1);
                }
            }
            self.used = parts;
            true
        }

        /// Makes the DMA channel stop and forget the buffer, and says whether that is certain. Takes
        /// at most [`REST_MAX`] and a little. It ends a transfer that is still going on.
        pub(super) fn rest(&mut self) -> bool {
            if self.lent && channel_rests() {
                self.lent = false;
            }
            !self.lent
        }
    }

    /// Brings the channel to rest.
    ///
    /// esp-hal's stop only sets the stop bit, after which the channel takes no *new* descriptor. The
    /// one at hand goes on, or waits for room in the queue to an I2S that no longer takes anything. So
    /// the channel is reset, which empties its queue and puts its state machine to idle, and that is
    /// read back. The delay after it is longer than any burst that was on the bus at the reset. The
    /// DMA's clock is on in any case: the shared SPI bus has channel 0 for the whole run.
    fn channel_rests() -> bool {
        let ch = DMA::regs().ch(CHANNEL);
        ch.out_link().modify(|_, w| w.outlink_stop().set_bit());
        ch.out_conf0().modify(|_, w| w.out_rst().set_bit());
        ch.out_conf0().modify(|_, w| w.out_rst().clear_bit());
        let since = Instant::now();
        loop {
            // The clock is read before the bit. So the last look is one after the time was up, and an
            // interruption of any length at any place cannot make a channel at rest look busy.
            let last = since.elapsed() > REST_MAX;
            if ch.out_link().read().outlink_park().bit_is_set() {
                break;
            }
            if last {
                return false;
            }
        }
        Delay::new().delay_micros(2);
        if ch.out_link().read().outlink_park().bit_is_clear() {
            return false;
        }
        // What the caller now does to the buffer stays after the reads above.
        compiler_fence(Ordering::SeqCst);
        true
    }

    impl Drop for ToneBuf {
        fn drop(&mut self) {
            if !self.rest() {
                // Left allocated for good: the hardware may still read it.
                BROKEN.store(true, Ordering::Relaxed);
                error!("sound: the DMA does not rest; its buffer is lost, and no more sound");
                return;
            }
            // SAFETY: allocated in `new` with this layout, given back only here, and the DMA rests.
            unsafe {
                esp_alloc::HEAP.dealloc(self.memory.as_ptr().cast(), Layout::new::<Memory>());
            }
        }
    }

    // SAFETY: the descriptors and the samples are one block on the heap that the buffer owns, so moving
    // the buffer moves neither. They are in internal memory (`new`), on a word, within the descriptors'
    // limits (the assertions above), and the chain ends (`fill`). While the buffer is lent nothing
    // writes or frees them (`memory`, `drop`), and it stays lent after a transfer until the channel
    // rests. Forgetting the buffer or the transfer only leaks them.
    unsafe impl DmaTxBuffer for ToneBuf {
        type View = Self;
        type Final = Self;

        fn prepare(&mut self) -> Preparation {
            // Called again without a rest in between it changes nothing: the DMA does not write to the
            // descriptors, so they are as they were left here.
            let used = self.used;
            if let Some(memory) = self.memory() {
                for (i, d) in memory.chain[..used].iter_mut().enumerate() {
                    d.reset_for_tx(i + 1 == used);
                }
            }
            self.lent = true;
            Preparation {
                start: self.memory.as_ptr().cast(),
                accesses_psram: false,
                burst_transfer: BurstConfig::DEFAULT,
                check_owner: Some(true),
                // So the DMA only ever reads this memory.
                auto_write_back: false,
            }
        }

        fn into_view(self) -> Self {
            self
        }

        fn from_view(view: Self) -> Self {
            view
        }
    }
}

/// The bench's figures (`lua sound ...`, see [`super::app_bench`]).
#[cfg(feature = "lua-bench")]
pub(super) mod bench {
    use core::cell::Cell;
    use core::sync::atomic::{AtomicU32, AtomicUsize};

    use embassy_time::{Duration, Instant};
    use log::info;
    use meshcore::rng::Rng as _;

    use super::*;
    use crate::pure::app_tone::{Ending, Seen, ending};
    use crate::tdeck::apps::internal_free;

    /// How long a tone that has not ended is watched beyond [`MARGIN_US`], µs.
    const WATCH_US: u64 = 100_000;
    /// How often it is looked at in [`Mode::Watch`], µs.
    const LOOK_US: u64 = 500;
    /// The most rounds of [`cut`].
    pub(in crate::tdeck) const CUTS_MAX: u32 = 1_000;

    /// How the end of a tone is observed.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub(in crate::tdeck) enum Mode {
        /// The wait of every image, [`until_end`], and one look after it.
        Plain,
        /// Looks every [`LOOK_US`], to tell when the hardware ended it.
        Watch,
        /// Looks without a pause, so that nothing else runs on the main thread until it is over.
        Stall,
        /// As `Plain`, without a line in the log ([`cut`]).
        Quiet,
    }

    impl Mode {
        fn from_number(n: u8) -> Self {
            match n {
                1 => Self::Watch,
                2 => Self::Stall,
                3 => Self::Quiet,
                _ => Self::Plain,
            }
        }
    }

    /// The mode of the next sequence. It is taken when that begins, so the end of the one before it
    /// does not matter.
    static NEXT_MODE: AtomicU8 = AtomicU8::new(Mode::Plain as u8);
    /// The mode of the sequence that plays.
    static MODE: AtomicU8 = AtomicU8::new(Mode::Plain as u8);
    /// Free internal memory before a sequence, and the least while it had its buffer (`usize::MAX`: it
    /// had none).
    static BEFORE: AtomicUsize = AtomicUsize::new(0);
    static DURING: AtomicUsize = AtomicUsize::new(usize::MAX);
    /// The tones of the sequence, and those that were as expected: idle when they were to be stopped, and
    /// in the modes that can tell, ended in time.
    static TONES: AtomicU32 = AtomicU32::new(0);
    static ENDED: AtomicU32 = AtomicU32::new(0);
    /// Since [`cut`] began: stopped tones, those cut off by a command, those after which the channel
    /// came to rest, and the longest time that took, µs.
    static STOPPED: AtomicU32 = AtomicU32::new(0);
    static CUT_OFF: AtomicU32 = AtomicU32::new(0);
    static RESTED: AtomicU32 = AtomicU32::new(0);
    static LONGEST_US: AtomicU32 = AtomicU32::new(0);

    /// The clock registers of the transmitter.
    #[derive(Clone, Copy)]
    struct Clock {
        whole: u8,
        x: u16,
        y: u16,
        z: u16,
        yn1: bool,
        bck: u8,
    }

    /// As they were when the last tone of the sequence had just begun.
    static CLOCK: Mutex<CriticalSectionRawMutex, Cell<Option<Clock>>> = Mutex::new(Cell::new(None));

    /// Notes the clock registers.
    fn look_at_clock() {
        let i2s = I2S0::regs();
        let part = i2s.tx_clkm_div_conf().read();
        let clock = Clock {
            whole: i2s.tx_clkm_conf().read().tx_clkm_div_num().bits(),
            x: part.tx_clkm_div_x().bits(),
            y: part.tx_clkm_div_y().bits(),
            z: part.tx_clkm_div_z().bits(),
            yn1: part.tx_clkm_div_yn1().bit(),
            bck: i2s.tx_conf1().read().tx_bck_div_num().bits(),
        };
        CLOCK.lock(|c| c.set(Some(clock)));
    }

    /// Plays notes and observes them in this mode.
    pub(in crate::tdeck) fn play(notes: Notes, mode: Mode) {
        new_session();
        NEXT_MODE.store(mode as u8, Ordering::Relaxed);
        command(SoundCmd::Play(notes));
    }

    fn mode() -> Mode {
        Mode::from_number(MODE.load(Ordering::Relaxed))
    }

    /// A sequence begins.
    pub(super) fn begin() {
        MODE.store(
            NEXT_MODE.swap(Mode::Plain as u8, Ordering::Relaxed),
            Ordering::Relaxed,
        );
        BEFORE.store(internal_free(), Ordering::Relaxed);
        DURING.store(usize::MAX, Ordering::Relaxed);
        TONES.store(0, Ordering::Relaxed);
        ENDED.store(0, Ordering::Relaxed);
        CLOCK.lock(|c| c.set(None));
    }

    /// The sequence has its buffer.
    pub(super) fn look_at_memory() {
        DURING.fetch_min(internal_free(), Ordering::Relaxed);
    }

    /// After a tone was stopped, with how long the channel took to rest or was waited for. An
    /// interruption meanwhile counts too, so this can be longer than the limit.
    pub(super) fn stopped(rests: bool, took: Duration) {
        STOPPED.fetch_add(1, Ordering::Relaxed);
        RESTED.fetch_add(u32::from(rests), Ordering::Relaxed);
        let us = u32::try_from(took.as_micros()).unwrap_or(u32::MAX);
        LONGEST_US.fetch_max(us, Ordering::Relaxed);
        if !rests {
            warn!("sound: the DMA does not rest");
        }
    }

    /// The sequence is over and has given everything back.
    pub(super) fn end() {
        if mode() == Mode::Quiet {
            return;
        }
        // Before the line that ends the sequence in the log.
        if let Some(c) = CLOCK.lock(Cell::get) {
            let Clock {
                whole,
                x,
                y,
                z,
                yn1,
                bck,
            } = c;
            // The register of the bit clock holds one less than its divider.
            info!(
                "sound: CLOCK while playing: integer {whole} x {x} y {y} z {z} yn1 {yn1}, bck divider {}",
                u16::from(bck) + 1
            );
        }
        let mut during = heapless::String::<12>::new();
        // A usize of this chip has at most ten digits.
        let _ = match DURING.load(Ordering::Relaxed) {
            usize::MAX => during.push('-').map_err(|_| core::fmt::Error),
            n => core::fmt::write(&mut during, format_args!("{n}")),
        };
        info!(
            "sound: END {} of {} tones as expected; internal free before {} during {during} after {}; broken {}",
            ENDED.load(Ordering::Relaxed),
            TONES.load(Ordering::Relaxed),
            BEFORE.load(Ordering::Relaxed),
            internal_free(),
            BROKEN.load(Ordering::Relaxed)
        );
    }

    /// The state for the console: level, held, broken.
    pub(in crate::tdeck) fn state() -> (Level, bool, bool) {
        (
            level(),
            HELD.load(Ordering::Relaxed),
            BROKEN.load(Ordering::Relaxed),
        )
    }

    /// Times [`silence`].
    pub(in crate::tdeck) async fn time_silence() {
        let (since, held) = (Instant::now(), HELD.load(Ordering::Relaxed));
        let all = silence().await;
        info!(
            "sound: SILENCE {all} after {} us; played before {held}, held now {}, internal free {}",
            since.elapsed().as_micros(),
            HELD.load(Ordering::Relaxed),
            internal_free()
        );
    }

    /// Plays a tone and silences it at a random point, `rounds` times. By turns the tone is long, so
    /// that it is cut in the middle, and short, so that many cuts fall around its end.
    pub(in crate::tdeck) async fn cut(rounds: u32) {
        for count in [&STOPPED, &CUT_OFF, &RESTED, &LONGEST_US] {
            count.store(0, Ordering::Relaxed);
        }
        let before = internal_free();
        let (mut done, mut not_silent, mut slowest) = (0_u32, 0_u32, 0_u64);
        while done < rounds && !BROKEN.load(Ordering::Relaxed) {
            let mut random = [0; 4];
            crate::RNG.rng().fill_bytes(&mut random);
            let [a, b, c, d] = random;
            let mut notes = Notes::new();
            // It is empty.
            let _ = notes.push(Note {
                hz: 100 + u16::from_le_bytes([a, b]) % 3_901,
                ms: if done % 2 == 0 { 2_000 } else { 35 },
            });
            play(notes, Mode::Quiet);
            // Up to 66 ms: two to four blocks of samples.
            Timer::after_micros(300 + u64::from(u16::from_le_bytes([c, d]))).await;
            let since = Instant::now();
            not_silent += u32::from(!silence().await);
            slowest = slowest.max(since.elapsed().as_micros());
            done += 1;
        }
        let read = |n: &AtomicU32| n.load(Ordering::Relaxed);
        info!(
            "sound: CUT {done} rounds: channel rested {} of {}, cut off {}, longest rest {} us",
            read(&RESTED),
            read(&STOPPED),
            read(&CUT_OFF),
            read(&LONGEST_US)
        );
        info!(
            "sound: CUT not silent {not_silent}, slowest silence {slowest} us; internal free before {before} after {}; broken {}",
            internal_free(),
            BROKEN.load(Ordering::Relaxed)
        );
    }

    /// Waits for the end of a tone as [`until_end`] does, and logs what the hardware did. `since` is
    /// from before the transfer began: taken after it, an interruption in between would make a good
    /// tone look too short. As it is, a long one can make it look late, so repeat a single late end.
    pub(super) async fn observe(
        transfer: &Transfer<'_>,
        micros: u64,
        since: Instant,
    ) -> Option<Order> {
        look_at_clock();
        let mode = mode();
        look_at_memory();
        TONES.fetch_add(1, Ordering::Relaxed);
        let came = match mode {
            Mode::Plain | Mode::Quiet => {
                let came = until_end(transfer, micros).await;
                if came.is_none() && transfer.is_done() {
                    ENDED.fetch_add(1, Ordering::Relaxed);
                    if mode == Mode::Plain {
                        info!("sound: tone of {micros} us IDLE when it was to be stopped");
                    }
                }
                came
            }
            Mode::Watch | Mode::Stall => watch(transfer, micros, since, mode == Mode::Stall).await,
        };
        if came.is_some() {
            CUT_OFF.fetch_add(1, Ordering::Relaxed);
            if mode != Mode::Quiet {
                let us = since.elapsed().as_micros();
                info!("sound: tone cut off after {us} us");
            }
        }
        came
    }

    /// Looks at the I2S until it is idle and the time of the tone is over. Nothing here stops the
    /// transfer, so an end that is seen is the hardware's own.
    async fn watch(
        transfer: &Transfer<'_>,
        micros: u64,
        since: Instant,
        stall: bool,
    ) -> Option<Order> {
        // The idle bit is also set before the peripheral has begun.
        let mut seen = Seen::default();
        let mut last = 0;
        loop {
            // The time of a busy look is taken before it and that of an idle one after it, so the end
            // lies between the two.
            let before = since.elapsed().as_micros();
            let done = transfer.is_done();
            let now = since.elapsed().as_micros();
            seen.gap = seen.gap.max(now - last);
            last = now;
            if seen.idle.is_none() {
                if !done {
                    seen.busy = Some(before);
                } else if seen.busy.is_some() {
                    seen.idle = Some(now);
                }
            }
            let more = if seen.idle.is_none() { WATCH_US } else { 0 };
            // By the time before the look, so that there is one after the time was up.
            if before >= micros + MARGIN_US + more {
                break;
            }
            if stall {
                continue;
            }
            let look = Timer::after_micros(LOOK_US);
            if let Either::First(c) = select(COMMAND.wait(), look).await {
                return Some(c);
            }
        }
        let look = if stall { 0 } else { LOOK_US };
        let what = match ending(micros, MARGIN_US, look, seen) {
            Ending::InTime => {
                ENDED.fetch_add(1, Ordering::Relaxed);
                "ENDED BY ITSELF"
            }
            Ending::Early => "ENDED EARLY",
            Ending::Late => "ENDED LATE",
            Ending::NotEnded => "DID NOT END",
            Ending::NeverPlayed => "NEVER SEEN PLAYING",
            Ending::Unclear => "UNCLEAR, main thread was busy",
        };
        let Seen { busy, idle, gap } = seen;
        info!(
            "sound: tone of {micros} us {what}: idle at {idle:?}, busy until {busy:?}, longest gap {gap} us, stall {stall}"
        );
        None
    }
}
