//! SPI2 shared between the SX1262, the T-Deck's ST7789 display and its microSD card (feature
//! `tdeck-ui`).
//!
//! One blocking-mode [`SpiDma`] sits in an async mutex. The radio talks to it through
//! [`RadioSpi`] (an `embedded_hal_async` `SpiDevice` at 8 MHz, from the radio's interrupt
//! executor), the display through [`DisplaySpi`] (40 MHz, from the thread executor) and the SD
//! card through [`SdSpi`] (400 kHz while the card starts, then 20 MHz, from the thread executor).
//! Each user owns its chip select; the bus clock is switched when another user had the bus last.
//!
//! The radio has priority. It raises [`RADIO_WANTS_BUS`] before it waits for the lock, and the
//! display does not take the lock while the flag is up. The display holds the lock for one strip
//! at most: the window commands and one DMA transfer of up to [`STRIP_BYTES`] already rendered
//! (about 2 ms at 40 MHz; strips are rendered outside the lock), and never yields while it holds
//! it, so the radio waits at most about one strip. The radio executor preempts the thread executor, so the radio runs as soon as the
//! lock is released.
//!
//! The blocking driver is used, as on the other boards (`chip::spi`), because esp-hal's async
//! drivers are bound to the context that creates them, and the radio service is built on the
//! thread executor and then moved to the radio's interrupt executor.
//!
//! The SD card takes the lock the way the display does (not while the radio wants it), but
//! blocking: [`SdSpi::session`] spins on the lock, so it can run from code that cannot await (a
//! FAT layer's block device). One session is one command, or one command and one 512-byte block.
//! While the card programs a written block it is polled in short sessions with the bus released
//! in between ([`SdSpi::wait_ready`]), so the radio can use the bus during the card's write time.
//!
//! The boot puts the card into SPI mode with [`sd_wake`] before any other traffic on the bus: a
//! card still in SD mode could answer the radio's or the display's traffic on its data line. The
//! storage task (`tdeck::sd_task`) then runs em-sdstore's card driver through [`SdPort`].
//!
//! [`bus_stats_task`] logs the longest lock hold of each user and the radio's longest wait for
//! the bus every 60 s at INFO.

use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::{Mutex, MutexGuard};
use embassy_time::{Duration, Instant, Timer};
use embedded_hal::spi::SpiBus;
use embedded_hal_async::spi::{ErrorType, Operation, SpiDevice};
use esp_hal::Blocking;
use esp_hal::dma::{DmaRxBuf, DmaTxBuf};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Level, Output, OutputConfig, Pull};
use esp_hal::peripherals::{DMA_CH0, SPI2};
use esp_hal::spi::master::{Config as SpiConfig, Spi, SpiDma};
use esp_hal::time::Rate;
use log::{error, info};

/// The radio's SPI clock.
pub const RADIO_MHZ: u32 = 8;
/// The display's SPI clock.
pub const DISPLAY_MHZ: u32 = 40;
/// The SD card's clock while it starts (the SD specification allows at most 400 kHz until the
/// card has left its idle state).
pub const SD_INIT_KHZ: u32 = 400;
/// The SD card's clock once it has started (a default-speed card takes up to 25 MHz).
pub const SD_MHZ: u32 = 20;
/// Pixels in one display strip: 6 full-width rows of the 320-pixel landscape panel. Half of
/// em-ui's 3840: one strip's DMA is about 0.8 ms at 40 MHz, which keeps the display's hold of
/// the bus (window commands plus DMA, plus whatever interrupts it) near 2 ms.
pub const STRIP_PIXELS: usize = 1920;
/// Bytes in one display strip (RGB565).
pub const STRIP_BYTES: usize = STRIP_PIXELS * 2;
/// The size of the bus's copy buffers for the radio's slice transfers (an SX1262 frame is at
/// most 255 bytes plus the command).
const CMD_BUF: usize = 512;

/// Set by the radio while it waits for the bus; the display does not take the lock while it is
/// set.
pub static RADIO_WANTS_BUS: AtomicBool = AtomicBool::new(false);

/// Who last configured the bus clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Radio,
    Display,
    /// The SD card at [`SD_INIT_KHZ`].
    SdInit,
    /// The SD card at [`SD_MHZ`].
    Sd,
}

impl Owner {
    fn config(self) -> SpiConfig {
        let rate = match self {
            Owner::Radio => Rate::from_mhz(RADIO_MHZ),
            Owner::Display => Rate::from_mhz(DISPLAY_MHZ),
            Owner::SdInit => Rate::from_khz(SD_INIT_KHZ),
            Owner::Sd => Rate::from_mhz(SD_MHZ),
        };
        SpiConfig::default().with_frequency(rate)
    }
}

/// The bus: the DMA driver (out of its slot only while a display strip is in flight) and the
/// user whose clock it runs at.
struct Bus {
    spi: Option<SpiDma<'static, Blocking>>,
    owner: Owner,
    /// The MISO pin driver that set its pull-up, kept for the whole run.
    _miso: Input<'static>,
}

/// The shared bus; `None` until [`init`].
static BUS: Mutex<CriticalSectionRawMutex, Option<Bus>> = Mutex::new(None);

/// When the display last sent a strip (the 64-bit ms clock since boot, which never wraps), for
/// [`display_idle_ms`]. A lock, not an atomic: the chip has no 64-bit atomics.
static DISPLAY_LAST_MS: BlockingMutex<CriticalSectionRawMutex, Cell<u64>> =
    BlockingMutex::new(Cell::new(0));

/// Milliseconds since the display last sent a strip ([`DisplaySpi::write_window`]), saturating:
/// the storage task paces its background work while the display draws. A store that raced past
/// the clock read reads as "just now".
pub fn display_idle_ms() -> u32 {
    let last = DISPLAY_LAST_MS.lock(Cell::get);
    crate::pure::sd_policy::since(last, Instant::now().as_millis())
}

/// Longest display lock hold, microseconds, since the last stats line and since boot.
static DISPLAY_HOLD_US: Stat = Stat::new();
/// Longest radio lock hold, microseconds.
static RADIO_HOLD_US: Stat = Stat::new();
/// Longest radio wait for the lock, microseconds.
static RADIO_WAIT_US: Stat = Stat::new();
/// Display hold parts: lock to DMA start (clock switch, CASET/RASET/RAMWR), and the DMA itself.
static DISPLAY_HEAD_US: Stat = Stat::new();
static DISPLAY_DMA_US: Stat = Stat::new();
/// Longest SD lock hold (one session), microseconds.
static SD_HOLD_US: Stat = Stat::new();
/// Longest time the SD card took to program a written block, microseconds (with the bus released
/// between polls).
static SD_BUSY_US: Stat = Stat::new();
/// SD sessions since boot, and those that held the lock longer than 1 ms and 2 ms.
static SD_SESSIONS: AtomicU32 = AtomicU32::new(0);
static SD_OVER_1MS: AtomicU32 = AtomicU32::new(0);
static SD_OVER_2MS: AtomicU32 = AtomicU32::new(0);

/// A maximum over the current stats window and over the whole run.
struct Stat {
    window: AtomicU32,
    run: AtomicU32,
}

impl Stat {
    const fn new() -> Self {
        Self {
            window: AtomicU32::new(0),
            run: AtomicU32::new(0),
        }
    }

    fn record(&self, us: u64) {
        let us = u32::try_from(us).unwrap_or(u32::MAX);
        self.window.fetch_max(us, Ordering::Relaxed);
        self.run.fetch_max(us, Ordering::Relaxed);
    }

    /// The window's maximum (then cleared) and the run's.
    fn take(&self) -> (u32, u32) {
        (
            self.window.swap(0, Ordering::Relaxed),
            self.run.load(Ordering::Relaxed),
        )
    }
}

/// Why the shared bus could not be set up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitError {
    /// SPI2 refused its configuration.
    Config,
    /// The DMA descriptors did not fit the buffers.
    Dma,
}

/// Sets up SPI2 with DMA on the given pins, MISO pulled up (the panel and the SD card leave it
/// floating), at the radio's clock. Call once, before the radio or the display use the bus; every
/// chip select on the bus must already be driven high.
///
/// # Errors
///
/// [`InitError`] when SPI2 or the DMA buffers refuse their setup (a build bug, not a hardware
/// fault).
pub fn init(
    spi: SPI2<'static>,
    sck: AnyPin<'static>,
    mosi: AnyPin<'static>,
    miso: AnyPin<'static>,
    dma: DMA_CH0<'static>,
) -> Result<(), InitError> {
    let rx: DmaRxBuf = esp_hal::dma_rx_buffer!(CMD_BUF).map_err(|_| InitError::Dma)?;
    let tx: DmaTxBuf = esp_hal::dma_tx_buffer!(CMD_BUF).map_err(|_| InitError::Dma)?;
    // The pull-up stays: the input signal handed to the SPI is frozen, so the SPI does not
    // reconfigure the pad, and the driver that set it is kept in the bus state.
    let miso = Input::new(miso, InputConfig::default().with_pull(Pull::Up));
    let bus = Spi::new(spi, Owner::Radio.config())
        .map_err(|_| InitError::Config)?
        .with_sck(sck)
        .with_mosi(mosi)
        .with_miso(miso.peripheral_input())
        .with_dma(dma)
        .with_buffers(rx, tx);
    // Nothing else holds the lock before the radio and display tasks start.
    match BUS.try_lock() {
        Ok(mut g) => {
            *g = Some(Bus {
                spi: Some(bus),
                owner: Owner::Radio,
                _miso: miso,
            });
            Ok(())
        }
        Err(_) => Err(InitError::Config),
    }
}

/// Switches the bus to `owner`'s clock if the other user had it last.
fn claim(
    bus: &mut Bus,
    owner: Owner,
) -> Result<&mut SpiDma<'static, Blocking>, esp_hal::spi::Error> {
    let Some(spi) = bus.spi.as_mut() else {
        // Only a panic during a display strip could leave the slot empty.
        return Err(esp_hal::spi::Error::Unsupported);
    };
    if bus.owner != owner {
        // Every clock is a valid SPI2 configuration; a refusal would leave the old clock.
        if spi.apply_config(&owner.config()).is_err() {
            return Err(esp_hal::spi::Error::Unsupported);
        }
        bus.owner = owner;
    }
    Ok(spi)
}

/// Deasserts a chip select when dropped, so a cancelled transaction cannot leave a chip selected.
struct CsGuard<'a>(&'a mut Output<'static>);

impl Drop for CsGuard<'_> {
    fn drop(&mut self) {
        self.0.set_high();
    }
}

// --- the radio ---------------------------------------------------------------------------------

/// The radio's side of the shared bus: an `SpiDevice` with its NSS line.
pub struct RadioSpi {
    cs: Output<'static>,
}

impl core::fmt::Debug for RadioSpi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RadioSpi").finish_non_exhaustive()
    }
}

impl RadioSpi {
    /// `cs` must already be driven high (deselected).
    pub fn new(cs: Output<'static>) -> Self {
        Self { cs }
    }
}

impl ErrorType for RadioSpi {
    type Error = esp_hal::spi::Error;
}

/// [`RADIO_WANTS_BUS`] raised while it lives: lowered when the radio has the lock, and also when
/// its wait is cancelled, so the display is never shut out by a wait that went away.
struct WantsBus;

impl WantsBus {
    fn raise() -> Self {
        RADIO_WANTS_BUS.store(true, Ordering::Release);
        Self
    }
}

impl Drop for WantsBus {
    fn drop(&mut self) {
        RADIO_WANTS_BUS.store(false, Ordering::Release);
    }
}

impl SpiDevice for RadioSpi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        let asked = Instant::now();
        let mut guard = {
            let _wants = WantsBus::raise();
            BUS.lock().await
        };
        let got = Instant::now();
        RADIO_WAIT_US.record((got - asked).as_micros());
        let result = match guard.as_mut() {
            Some(bus) => radio_ops(bus, &mut self.cs, ops).await,
            None => Err(esp_hal::spi::Error::Unsupported),
        };
        drop(guard);
        RADIO_HOLD_US.record(got.elapsed().as_micros());
        result
    }
}

async fn radio_ops(
    bus: &mut Bus,
    cs: &mut Output<'static>,
    ops: &mut [Operation<'_, u8>],
) -> Result<(), esp_hal::spi::Error> {
    let spi = claim(bus, Owner::Radio)?;
    cs.set_low();
    let _cs = CsGuard(cs);
    for op in ops.iter_mut() {
        match op {
            Operation::Read(b) => SpiBus::read(spi, b)?,
            Operation::Write(b) => SpiBus::write(spi, b)?,
            Operation::Transfer(r, w) => SpiBus::transfer(spi, r, w)?,
            Operation::TransferInPlace(b) => SpiBus::transfer_in_place(spi, b)?,
            Operation::DelayNs(ns) => Timer::after_nanos(u64::from(*ns)).await,
        }
    }
    SpiBus::flush(spi)
}

// --- the display -------------------------------------------------------------------------------

/// A display window in panel coordinates (after the MADCTL rotation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Window {
    /// Left column.
    pub x: u16,
    /// Top row.
    pub y: u16,
    /// Width in pixels.
    pub w: u16,
    /// Height in pixels.
    pub h: u16,
}

impl Window {
    /// Pixels in the window.
    pub const fn pixels(&self) -> usize {
        self.w as usize * self.h as usize
    }

    /// The CASET and RASET parameters: start and end column, start and end row, big-endian.
    pub fn caset_raset(&self) -> ([u8; 4], [u8; 4]) {
        let end = |start: u16, len: u16| start.saturating_add(len.saturating_sub(1));
        let (x0, x1) = (self.x, end(self.x, self.w));
        let (y0, y1) = (self.y, end(self.y, self.h));
        let [a, b] = x0.to_be_bytes();
        let [c, d] = x1.to_be_bytes();
        let [e, f] = y0.to_be_bytes();
        let [g, h] = y1.to_be_bytes();
        ([a, b, c, d], [e, f, g, h])
    }
}

/// ST7789 column address set.
const CASET: u8 = 0x2A;
/// ST7789 row address set.
const RASET: u8 = 0x2B;
/// ST7789 memory write.
const RAMWR: u8 = 0x2C;

/// The display's side of the shared bus: its chip select and data/command line.
pub struct DisplaySpi {
    cs: Output<'static>,
    dc: Output<'static>,
}

impl core::fmt::Debug for DisplaySpi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DisplaySpi").finish_non_exhaustive()
    }
}

/// Waits until the radio does not want the bus, then takes the lock.
async fn display_lock()
-> embassy_sync::mutex::MutexGuard<'static, CriticalSectionRawMutex, Option<Bus>> {
    loop {
        while RADIO_WANTS_BUS.load(Ordering::Acquire) {
            embassy_futures::yield_now().await;
        }
        let guard = BUS.lock().await;
        // The radio may have raised the flag while this task waited for the lock: let it go first.
        if !RADIO_WANTS_BUS.load(Ordering::Acquire) {
            return guard;
        }
    }
}

/// Writes `cmd` (DC low), then `params` (DC high), on an already claimed bus.
fn send(
    spi: &mut SpiDma<'static, Blocking>,
    dc: &mut Output<'static>,
    cmd: u8,
    params: &[u8],
) -> Result<(), esp_hal::spi::Error> {
    dc.set_low();
    SpiBus::write(spi, &[cmd])?;
    dc.set_high();
    if !params.is_empty() {
        SpiBus::write(spi, params)?;
    }
    Ok(())
}

impl DisplaySpi {
    /// Takes the display's chip select (already driven high, from the board's start, so the
    /// panel ignores the radio's traffic until now) and its data/command pin (driven high here).
    pub fn new(cs: Output<'static>, dc: AnyPin<'static>) -> Self {
        Self {
            cs,
            dc: Output::new(dc, Level::High, OutputConfig::default()),
        }
    }

    /// Sends one command with its parameters.
    ///
    /// # Errors
    ///
    /// The SPI driver's error, or [`esp_hal::spi::Error::Unsupported`] before [`init`].
    pub async fn command(&mut self, cmd: u8, params: &[u8]) -> Result<(), esp_hal::spi::Error> {
        let mut guard = display_lock().await;
        let start = Instant::now();
        let result = match guard.as_mut() {
            Some(bus) => match claim(bus, Owner::Display) {
                Ok(spi) => {
                    self.cs.set_low();
                    let _cs = CsGuard(&mut self.cs);
                    send(spi, &mut self.dc, cmd, params)
                }
                Err(e) => Err(e),
            },
            None => Err(esp_hal::spi::Error::Unsupported),
        };
        drop(guard);
        DISPLAY_HOLD_US.record(start.elapsed().as_micros());
        result
    }

    /// Writes `buf` (the window's pixels, already rendered: RGB565 big-endian, `area.pixels() * 2`
    /// bytes) into `area`: takes the lock once the radio does not want the bus, switches to the
    /// display clock, sends CASET, RASET and RAMWR, sends `buf` by DMA, waits for its end and
    /// releases the lock. The bus is held for the commands and the one DMA transfer (about 2 ms for
    /// a full strip at 40 MHz), never across a yield; render the next strip after this returns.
    ///
    /// Returns the buffer; the result is `Err` when the transfer could not run (the panel then
    /// shows stale pixels in `area`).
    ///
    /// # Errors
    ///
    /// The SPI driver's error; a window larger than the buffer is `Unsupported`.
    pub async fn write_window(
        &mut self,
        area: Window,
        mut buf: DmaTxBuf,
    ) -> (DmaTxBuf, Result<(), esp_hal::spi::Error>) {
        let len = area.pixels() * 2;
        if len == 0 || len > buf.capacity() {
            return (buf, Err(esp_hal::spi::Error::Unsupported));
        }
        buf.set_length(len);
        let (caset, raset) = area.caset_raset();
        let mut guard = display_lock().await;
        let start = Instant::now();
        let Some(bus) = guard.as_mut() else {
            drop(guard);
            return (buf, Err(esp_hal::spi::Error::Unsupported));
        };
        let header = claim(bus, Owner::Display).and_then(|spi| {
            self.cs.set_low();
            send(spi, &mut self.dc, CASET, &caset)?;
            send(spi, &mut self.dc, RASET, &raset)?;
            send(spi, &mut self.dc, RAMWR, &[])
        });
        let (buf, result) = match header {
            Err(e) => (buf, Err(e)),
            Ok(()) => match bus.spi.take() {
                None => (buf, Err(esp_hal::spi::Error::Unsupported)),
                Some(spi) => match spi.write_buffer(len, buf) {
                    Ok(transfer) => {
                        let dma_start = Instant::now();
                        DISPLAY_HEAD_US.record((dma_start - start).as_micros());
                        while !transfer.is_done() {
                            core::hint::spin_loop();
                        }
                        DISPLAY_DMA_US.record(dma_start.elapsed().as_micros());
                        let (spi, buf) = transfer.wait();
                        bus.spi = Some(spi);
                        (buf, Ok(()))
                    }
                    Err((e, spi, buf)) => {
                        bus.spi = Some(spi);
                        (buf, Err(e))
                    }
                },
            },
        };
        self.cs.set_high();
        drop(guard);
        DISPLAY_HOLD_US.record(start.elapsed().as_micros());
        let now = Instant::now().as_millis();
        DISPLAY_LAST_MS.lock(|t| t.set(now));
        (buf, result)
    }
}

// --- the SD card -------------------------------------------------------------------------------

/// The SD card's clock for one session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdSpeed {
    /// [`SD_INIT_KHZ`], until the card has left its idle state.
    Init400k,
    /// [`SD_MHZ`].
    Fast20M,
}

impl SdSpeed {
    const fn owner(self) -> Owner {
        match self {
            SdSpeed::Init400k => Owner::SdInit,
            SdSpeed::Fast20M => Owner::Sd,
        }
    }
}

/// Why an SD session could not run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The shared bus was never set up ([`init`] failed or did not run).
    NoBus,
    /// The bus stayed taken for [`SD_LOCK_TIMEOUT_MS`].
    Busy,
    /// The SPI driver refused a transfer.
    Spi(esp_hal::spi::Error),
}

impl From<esp_hal::spi::Error> for LinkError {
    fn from(e: esp_hal::spi::Error) -> Self {
        LinkError::Spi(e)
    }
}

impl core::fmt::Display for LinkError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            LinkError::NoBus => f.write_str("the shared SPI bus is not set up"),
            LinkError::Busy => f.write_str("the shared SPI bus stayed taken"),
            LinkError::Spi(e) => write!(f, "SPI transfer failed: {e:?}"),
        }
    }
}

impl core::error::Error for LinkError {}

/// How long [`SdSpi::session`] waits for the bus before it gives up. The radio and the display
/// hold it for a few milliseconds at most, so this is only reached when something is stuck.
pub const SD_LOCK_TIMEOUT_MS: u64 = 50;

/// The SD card's chip select until [`SdSpi::take`] (driven high from the board's start).
static SD_CS: BlockingMutex<CriticalSectionRawMutex, Cell<Option<Output<'static>>>> =
    BlockingMutex::new(Cell::new(None));

/// Hands the SD card's chip select over (the board module's `take`). `cs` must already be driven
/// high.
pub fn provide_sd_cs(cs: Output<'static>) {
    SD_CS.lock(|c| c.set(Some(cs)));
}

/// Takes the bus lock for the SD card, blocking: waits while the radio wants the bus, then spins
/// on the lock. Called from the thread executor only, where the display never holds the lock
/// across a yield; the radio's executor preempts the spin.
fn sd_lock() -> Result<MutexGuard<'static, CriticalSectionRawMutex, Option<Bus>>, LinkError> {
    let deadline = Instant::now() + Duration::from_millis(SD_LOCK_TIMEOUT_MS);
    loop {
        if !RADIO_WANTS_BUS.load(Ordering::Acquire)
            && let Ok(guard) = BUS.try_lock()
        {
            // The radio may have raised the flag between the check and the lock: let it go first.
            if !RADIO_WANTS_BUS.load(Ordering::Acquire) {
                return Ok(guard);
            }
            drop(guard);
        }
        if Instant::now() >= deadline {
            return Err(LinkError::Busy);
        }
        core::hint::spin_loop();
    }
}

/// The SD card's transfers inside one [`SdSpi::session`], with the card selected.
pub struct SdIo<'a> {
    spi: &'a mut SpiDma<'static, Blocking>,
}

impl core::fmt::Debug for SdIo<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SdIo").finish_non_exhaustive()
    }
}

impl SdIo<'_> {
    /// Sends `bytes`; what the card sends back is dropped.
    ///
    /// # Errors
    ///
    /// The SPI driver's error.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        SpiBus::write(self.spi, bytes)?;
        Ok(())
    }

    /// Reads `buf.len()` bytes while sending 0xFF (the card needs its data-in line high while it
    /// answers).
    ///
    /// # Errors
    ///
    /// The SPI driver's error.
    pub fn read(&mut self, buf: &mut [u8]) -> Result<(), LinkError> {
        buf.fill(0xFF);
        SpiBus::transfer_in_place(self.spi, buf)?;
        Ok(())
    }

    /// Reads one byte while sending 0xFF.
    ///
    /// # Errors
    ///
    /// The SPI driver's error.
    pub fn byte(&mut self) -> Result<u8, LinkError> {
        let mut b = [0xFF];
        SpiBus::transfer_in_place(self.spi, &mut b)?;
        Ok(b[0])
    }
}

/// 0xFF bytes for the clocks sent with every chip select high.
const IDLE: [u8; 16] = [0xFF; 16];

/// The SD card's side of the shared bus: its chip select. All of it is blocking (see the module
/// documentation); use it from the thread executor only.
pub struct SdSpi {
    cs: Output<'static>,
}

impl core::fmt::Debug for SdSpi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SdSpi").finish_non_exhaustive()
    }
}

impl SdSpi {
    /// Takes the SD card's chip select from the board. `None` on a board that has no card slot,
    /// or once it has been taken.
    pub fn take() -> Option<Self> {
        SD_CS.lock(Cell::take).map(|cs| Self { cs })
    }

    /// Gives the chip select back (still driven high), for a later [`SdSpi::take`].
    pub fn give_back(self) {
        provide_sd_cs(self.cs);
    }

    /// Runs `f` with the card selected at `speed`: takes the bus (not while the radio wants it),
    /// switches the clock, drives the chip select low, runs `f`, drives it high, sends one more
    /// byte of clocks so the card lets go of its data-out line, and releases the bus. Keep `f` to
    /// one command, or one command and one 512-byte block: the radio waits for the whole session.
    ///
    /// # Errors
    ///
    /// [`LinkError`] when the bus could not be had (converted into `E`), or `f`'s error.
    pub fn session<R, E: From<LinkError>>(
        &mut self,
        speed: SdSpeed,
        f: impl FnOnce(&mut SdIo<'_>) -> Result<R, E>,
    ) -> Result<R, E> {
        let mut guard = sd_lock()?;
        let start = Instant::now();
        let result = match guard.as_mut() {
            None => Err(LinkError::NoBus.into()),
            Some(bus) => match claim(bus, speed.owner()) {
                Err(e) => Err(LinkError::from(e).into()),
                Ok(spi) => {
                    self.cs.set_low();
                    let result = {
                        let _cs = CsGuard(&mut self.cs);
                        f(&mut SdIo { spi: &mut *spi })
                    };
                    // With the chip select high again: the card frees its data-out line on the
                    // next clock edge, before the radio reads its own answers on that line.
                    match (SpiBus::write(spi, &IDLE[..1]), result) {
                        (Ok(()), result) | (Err(_), result @ Err(_)) => result,
                        (Err(e), Ok(_)) => Err(LinkError::from(e).into()),
                    }
                }
            },
        };
        drop(guard);
        record_sd_hold(start.elapsed().as_micros());
        result
    }

    /// Sends `bytes` bytes of 0xFF at `speed` with every chip select on the bus high (the card's
    /// power-up clocks: at least 74 clocks before its first command).
    ///
    /// # Errors
    ///
    /// [`LinkError`].
    pub fn idle_clocks(&mut self, speed: SdSpeed, bytes: usize) -> Result<(), LinkError> {
        let mut guard = sd_lock()?;
        let start = Instant::now();
        let result = match guard.as_mut() {
            None => Err(LinkError::NoBus),
            Some(bus) => claim(bus, speed.owner())
                .map_err(LinkError::from)
                .and_then(|spi| {
                    let mut left = bytes;
                    while left > 0 {
                        let n = left.min(IDLE.len());
                        SpiBus::write(spi, &IDLE[..n])?;
                        left -= n;
                    }
                    Ok(())
                }),
        };
        drop(guard);
        record_sd_hold(start.elapsed().as_micros());
        result
    }

    /// Busy-waits `us` microseconds without the bus (the radio runs meanwhile; the thread
    /// executor does not).
    pub fn delay_us(&mut self, us: u32) {
        esp_hal::delay::Delay::new().delay_micros(us);
    }

    /// Waits until the card has finished programming a written block: polls its data-out line in
    /// short sessions (high = ready), with the bus released for `poll_us` between them, for at
    /// most `timeout_ms`. Records the wait in the bus statistics. Returns whether the card got
    /// ready in time.
    ///
    /// # Errors
    ///
    /// [`LinkError`].
    pub fn wait_ready(&mut self, poll_us: u32, timeout_ms: u64) -> Result<bool, LinkError> {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(timeout_ms);
        let ready = loop {
            // The first byte after the chip select goes low may still show the line floating
            // up; the card drives it low again within a byte while it is busy.
            let ready = self.session(SdSpeed::Fast20M, |io| {
                let mut b = [0xFF; 2];
                io.read(&mut b)?;
                Ok::<_, LinkError>(b[1] == 0xFF)
            })?;
            if ready {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            self.delay_us(poll_us);
        };
        SD_BUSY_US.record(start.elapsed().as_micros());
        Ok(ready)
    }
}

/// The card's side of the bus for em-sdstore's driver ([`em_sdstore::SdCard`]): a handle that
/// borrows the card's chip select from the bus state for each session and puts it back after, so
/// a dropped driver (a store that failed to open, a card that was lost) loses nothing and the
/// next [`SdPort`] works again. Blocking, thread executor only (see the module documentation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SdPort;

impl SdPort {
    /// Runs `f` with the chip select borrowed as an [`SdSpi`].
    fn with_spi<R>(f: impl FnOnce(&mut SdSpi) -> R) -> Result<R, em_sdstore::LinkError> {
        let mut spi = SdSpi::take().ok_or(em_sdstore::LinkError::NoBus)?;
        let r = f(&mut spi);
        spi.give_back();
        Ok(r)
    }
}

impl From<em_sdstore::Speed> for SdSpeed {
    fn from(s: em_sdstore::Speed) -> Self {
        match s {
            em_sdstore::Speed::Init400k => SdSpeed::Init400k,
            em_sdstore::Speed::Fast20M => SdSpeed::Fast20M,
        }
    }
}

impl From<LinkError> for em_sdstore::LinkError {
    fn from(e: LinkError) -> Self {
        match e {
            LinkError::NoBus => em_sdstore::LinkError::NoBus,
            LinkError::Busy => em_sdstore::LinkError::Busy,
            LinkError::Spi(_) => em_sdstore::LinkError::Transfer,
        }
    }
}

/// A monotonic microsecond clock (the time driver's).
fn now_us() -> u64 {
    Instant::now().as_micros()
}

impl em_sdstore::SdIo for SdIo<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), em_sdstore::LinkError> {
        SdIo::write(self, bytes).map_err(Into::into)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<(), em_sdstore::LinkError> {
        SdIo::read(self, buf).map_err(Into::into)
    }

    fn now_us(&self) -> u64 {
        now_us()
    }
}

impl em_sdstore::SdLink for SdPort {
    fn session<R>(
        &mut self,
        speed: em_sdstore::Speed,
        f: &mut dyn FnMut(&mut dyn em_sdstore::SdIo) -> R,
    ) -> Result<R, em_sdstore::LinkError> {
        Self::with_spi(|spi| spi.session(speed.into(), |io| Ok::<_, LinkError>(f(io))))?
            .map_err(Into::into)
    }

    fn idle_clocks(
        &mut self,
        speed: em_sdstore::Speed,
        bytes: usize,
    ) -> Result<(), em_sdstore::LinkError> {
        Self::with_spi(|spi| spi.idle_clocks(speed.into(), bytes))?.map_err(Into::into)
    }

    fn delay_us(&mut self, us: u32) {
        esp_hal::delay::Delay::new().delay_micros(us);
    }

    fn now_us(&self) -> u64 {
        now_us()
    }

    fn wait_ready(&mut self, poll_us: u32, timeout_ms: u32) -> Result<bool, em_sdstore::LinkError> {
        Self::with_spi(|spi| spi.wait_ready(poll_us, u64::from(timeout_ms)))?.map_err(Into::into)
    }
}

fn record_sd_hold(us: u64) {
    SD_HOLD_US.record(us);
    SD_SESSIONS.fetch_add(1, Ordering::Relaxed);
    if us > 1000 {
        SD_OVER_1MS.fetch_add(1, Ordering::Relaxed);
    }
    if us > 2000 {
        SD_OVER_2MS.fetch_add(1, Ordering::Relaxed);
    }
}

/// CMD0 (GO_IDLE_STATE) with its CRC, preceded by one byte of clocks.
const CMD0: [u8; 7] = [0xFF, 0x40, 0, 0, 0, 0, 0x95];
/// R1 "in idle state".
const R1_IDLE: u8 = 0x01;
/// CMD0 tries before [`sd_wake`] gives up.
const WAKE_TRIES: u32 = 3;

/// [`sd_wake`]'s bus traffic: the power-up clocks with the card deselected, then CMD0 until the
/// card answers "idle". Returns the last R1 (0xFF: no answer).
fn wake_card(bus: &mut Bus, cs: &mut Output<'static>) -> u8 {
    let Ok(spi) = claim(bus, Owner::SdInit) else {
        return 0xFF;
    };
    if SpiBus::write(spi, &IDLE[..10]).is_err() {
        return 0xFF;
    }
    let mut r1 = 0xFF;
    for _ in 0..WAKE_TRIES {
        cs.set_low();
        r1 = cmd0(spi);
        cs.set_high();
        // One byte of clocks with the card deselected, so it lets go of its data-out line.
        let _ = SpiBus::write(spi, &IDLE[..1]);
        if r1 == R1_IDLE {
            break;
        }
    }
    r1
}

/// Sends CMD0 and returns its R1, which comes within 8 bytes after it (0xFF: none). One
/// transfer: the command, then 8 bytes of 0xFF during which the card answers.
fn cmd0(spi: &mut SpiDma<'static, Blocking>) -> u8 {
    let mut buf = [0xFF; CMD0.len() + 8];
    buf[..CMD0.len()].copy_from_slice(&CMD0);
    if SpiBus::transfer_in_place(spi, &mut buf).is_err() {
        return 0xFF;
    }
    buf[CMD0.len()..]
        .iter()
        .copied()
        .find(|b| b & 0x80 == 0)
        .unwrap_or(0xFF)
}

/// Puts the SD card into SPI mode, so that it ignores the radio's and the display's traffic:
/// 80 clocks at 400 kHz with every chip select high, then CMD0 until the card answers "idle"
/// (three tries, a few milliseconds in all). Call once the peripheral rail has settled and before
/// anything else uses the bus (before the radio's executor starts). The card is started fully
/// later, by its own user. Without a card it costs about 2 ms and logs that nothing answered.
/// Returns whether a card answered "idle".
///
/// It runs before any other bus user, so it uses the bus directly rather than through
/// [`SdSpi::session`] (which keeps the session code out of images that only wake the card).
pub fn sd_wake() -> bool {
    // No chip select: a board without a card slot.
    let Some(mut cs) = SD_CS.lock(Cell::take) else {
        return false;
    };
    // 0xFF: nothing drove the data line (no card), or the bus was not there.
    let r1 = match BUS.try_lock() {
        Ok(mut guard) => guard.as_mut().map_or(0xFF, |bus| wake_card(bus, &mut cs)),
        Err(_) => 0xFF,
    };
    provide_sd_cs(cs);
    let idle = r1 == R1_IDLE;
    if idle {
        info!("sd: card in SPI mode");
    } else {
        info!("sd: no card answered");
    }
    idle
}

/// The bus figures since boot, for a bench report: maxima in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BusPeaks {
    /// Longest display lock hold.
    pub display_hold_us: u32,
    /// Longest radio lock hold.
    pub radio_hold_us: u32,
    /// Longest radio wait for the lock.
    pub radio_wait_us: u32,
    /// Longest SD lock hold (one session).
    pub sd_hold_us: u32,
    /// Longest SD write-busy time (bus released between polls).
    pub sd_busy_us: u32,
    /// SD sessions, and those over 1 ms and 2 ms.
    pub sd_sessions: u32,
    /// SD sessions that held the bus longer than 1 ms.
    pub sd_over_1ms: u32,
    /// SD sessions that held the bus longer than 2 ms.
    pub sd_over_2ms: u32,
}

/// The bus figures since boot.
pub fn bus_peaks() -> BusPeaks {
    BusPeaks {
        display_hold_us: DISPLAY_HOLD_US.run.load(Ordering::Relaxed),
        radio_hold_us: RADIO_HOLD_US.run.load(Ordering::Relaxed),
        radio_wait_us: RADIO_WAIT_US.run.load(Ordering::Relaxed),
        sd_hold_us: SD_HOLD_US.run.load(Ordering::Relaxed),
        sd_busy_us: SD_BUSY_US.run.load(Ordering::Relaxed),
        sd_sessions: SD_SESSIONS.load(Ordering::Relaxed),
        sd_over_1ms: SD_OVER_1MS.load(Ordering::Relaxed),
        sd_over_2ms: SD_OVER_2MS.load(Ordering::Relaxed),
    }
}

/// How often [`bus_stats_task`] logs.
const STATS_PERIOD_S: u64 = 60;

/// Logs the bus figures every 60 s at INFO: the longest display and radio lock holds and the
/// radio's longest wait for the lock, over the last period and since boot, in microseconds; the
/// SD card's longest hold and write-busy time and how many SD sessions held the bus over 1 and
/// 2 ms.
#[embassy_executor::task]
pub async fn bus_stats_task() -> ! {
    loop {
        Timer::after_secs(STATS_PERIOD_S).await;
        let (dh, dh_run) = DISPLAY_HOLD_US.take();
        let (rh, rh_run) = RADIO_HOLD_US.take();
        let (rw, rw_run) = RADIO_WAIT_US.take();
        let (head, _) = DISPLAY_HEAD_US.take();
        let (dma, _) = DISPLAY_DMA_US.take();
        info!(
            "spi2: max us last {STATS_PERIOD_S} s / since boot: display hold {dh}/{dh_run}, radio hold {rh}/{rh_run}, radio wait {rw}/{rw_run}"
        );
        info!("spi2: display hold parts, max us last period: header {head}, dma {dma}");
        let (sh, sh_run) = SD_HOLD_US.take();
        let (sb, sb_run) = SD_BUSY_US.take();
        info!(
            "spi2: sd hold {sh}/{sh_run}, sd write busy {sb}/{sb_run}; sd sessions since boot {}, over 1 ms {}, over 2 ms {}",
            SD_SESSIONS.load(Ordering::Relaxed),
            SD_OVER_1MS.load(Ordering::Relaxed),
            SD_OVER_2MS.load(Ordering::Relaxed)
        );
    }
}

/// Logs a failed [`init`].
pub fn log_init_error(e: InitError) {
    error!("spi2: shared bus setup failed: {e:?}; no radio and no display");
}
