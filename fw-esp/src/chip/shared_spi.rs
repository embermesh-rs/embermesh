//! SPI2 shared between the SX1262, the T-Deck's ST7789 display and its microSD card (feature
//! `tdeck-ui`).
//!
//! One blocking-mode [`SpiDma`] sits in an async mutex. The radio talks to it through
//! [`RadioSpi`] (an `embedded_hal_async` `SpiDevice` at 8 MHz, from the radio's interrupt
//! executor), the display through [`DisplaySpi`] (40 MHz, from the thread executor) and the SD
//! card through [`SdSpi`] (400 kHz while the card starts, then 20 MHz, from the thread executor).
//! Each user owns its chip select; the bus clock is switched when another user had the bus last.
//!
//! The display does not hold the lock while a strip is sent. [`DisplaySpi::start_window`] sends the
//! window commands, starts the DMA and releases the lock; the running transfer stays in the bus
//! ([`InFlight`]) with the display's chip select, so the UI can render the next strip meanwhile.
//! The transfer holds the SPI driver: nobody can use the bus, or switch its clock, before the strip
//! has ended. So everybody who takes the lock first settles the bus: waits for the DMA, raises the
//! display's chip select and gets the driver back. The display and the SD card do that as part of
//! taking the lock ([`display_lock`], [`sd_lock`]), the radio with [`settle_radio`]. The SD card's
//! wait for a strip ends at its lock deadline: it then leaves the strip alone and fails with
//! [`LinkError::Busy`].
//!
//! The radio has priority. It raises [`RADIO_WANTS_BUS`] before it waits for the lock, and the
//! display and the SD card do not go on with the lock while the flag is up, also when it was raised
//! while they waited for a strip to end. So the radio waits at most for the window commands and the
//! one DMA transfer of up to [`STRIP_BYTES`] of a display strip, or for one SD session. The radio
//! executor preempts the thread executor, so the radio runs as soon as the lock is released. With
//! the lock it sleeps on a timer while a strip ends: at its priority a spin would hold up all else.
//! The display and the SD card spin instead. Both run on the thread executor, where the SD card
//! spins for the lock too, so neither may yield while it has the lock.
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
//! [`bus_stats_task`] logs the longest time each user kept the bus and the radio's longest wait for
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
use esp_hal::spi::master::{Config as SpiConfig, Spi, SpiDma, SpiDmaTransfer};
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
/// How long the radio sleeps between two looks at a strip that should have ended, microseconds.
const NAP_US: u64 = 20;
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

/// A display strip that the DMA is sending. It needs no lock and no task: the buffer is static
/// memory, and the transfer keeps the SPI's clock on until it is taken apart.
struct InFlight {
    transfer: SpiDmaTransfer<'static, Blocking, DmaTxBuf>,
    /// The display's chip select, low until the strip has ended.
    cs: Output<'static>,
    /// When the display got the bus for it.
    claimed: Instant,
    /// When the DMA started.
    started: Instant,
    /// How long its bytes take at the display's clock.
    wire: Duration,
}

/// The bus: the DMA driver (out of its slot only while a display strip is in flight) and the
/// user whose clock it runs at.
struct Bus {
    spi: Option<SpiDma<'static, Blocking>>,
    /// The strip being sent; it has the driver.
    in_flight: Option<InFlight>,
    /// The buffer of a strip that has ended and the display's chip select (high), until the display
    /// takes them back ([`DisplaySpi::finish_window`]).
    done: Option<(DmaTxBuf, Output<'static>)>,
    owner: Owner,
    /// The MISO pin driver that set its pull-up, kept for the whole run.
    _miso: Input<'static>,
}

/// The shared bus; `None` until [`init`].
static BUS: Mutex<CriticalSectionRawMutex, Option<Bus>> = Mutex::new(None);

/// When the display last started a strip (the 64-bit ms clock since boot, which never wraps), for
/// [`display_idle_ms`]. A lock, not an atomic: the chip has no 64-bit atomics.
static DISPLAY_LAST_MS: BlockingMutex<CriticalSectionRawMutex, Cell<u64>> =
    BlockingMutex::new(Cell::new(0));

/// Milliseconds since the display last started a strip ([`DisplaySpi::start_window`]), saturating:
/// the storage task paces its background work while the display draws. A store that raced past
/// the clock read reads as "just now".
pub fn display_idle_ms() -> u32 {
    let last = DISPLAY_LAST_MS.lock(Cell::get);
    crate::pure::sd_policy::since(last, Instant::now().as_millis())
}

/// Longest time the display kept the bus from the others, microseconds, since the last stats line
/// and since boot: a command's lock hold, or a strip's window commands and DMA. The lock is free
/// during the DMA, but the bus is not.
static DISPLAY_HOLD_US: Stat = Stat::new();
/// Longest time the radio used the bus in one transaction, microseconds, after any strip had ended
/// (that wait counts in [`RADIO_WAIT_US`]).
static RADIO_HOLD_US: Stat = Stat::new();
/// Longest radio wait for the bus, microseconds: for the lock, and then for the end of a strip.
static RADIO_WAIT_US: Stat = Stat::new();
/// Display hold parts: lock to DMA start (clock switch, CASET/RASET/RAMWR), and the DMA itself.
/// The DMA's end is seen only when somebody waits for it. For a strip that had ended before anybody
/// looked, the time its bytes take at the display's clock counts.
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
                in_flight: None,
                done: None,
                owner: Owner::Radio,
                _miso: miso,
            });
            Ok(())
        }
        Err(_) => Err(InitError::Config),
    }
}

/// Whether the DMA is still sending a strip.
fn sending(bus: &Bus) -> bool {
    bus.in_flight
        .as_ref()
        .is_some_and(|f| !f.transfer.is_done())
}

/// Makes the bus usable again after a display strip, under the lock and before anything else is
/// done with it: waits for the DMA, spinning (at most one strip, about 0.8 ms), raises the display's
/// chip select, puts the driver back and keeps the buffer and the chip select for the display. Does
/// nothing when no strip was sent. For the thread executor; the radio has [`settle_radio`].
fn settle(bus: &mut Bus) {
    settle_by(bus, None);
}

/// [`settle`] that gives up at `deadline`. Returns false then, with a strip still sending: it is
/// left untouched in the bus for the next user. Once the strip has ended the deadline is not
/// checked: it is taken apart and this returns true.
///
/// It bounds only the caller's wait. The display's next [`settle`] still waits for such a strip without
/// a limit, so this does not cure a DMA that never ends.
fn settle_by(bus: &mut Bus, deadline: Option<Instant>) -> bool {
    let waited = sending(bus);
    while sending(bus) {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return false;
        }
        core::hint::spin_loop();
    }
    unpark(bus, waited);
    true
}

/// [`settle`] for the radio's interrupt executor: sleeps until the strip should have ended, then in
/// steps of [`NAP_US`]. A wait that is dropped leaves the strip in the bus for the next user.
async fn settle_radio(bus: &mut Bus) {
    let waited = sending(bus);
    if waited && let Some(due) = bus.in_flight.as_ref().map(|f| f.started + f.wire) {
        Timer::at(due).await;
    }
    while sending(bus) {
        Timer::after_micros(NAP_US).await;
    }
    unpark(bus, waited);
}

/// Takes a strip that has ended apart. `waited`: its end was waited for, so it is now.
fn unpark(bus: &mut Bus, waited: bool) {
    let Some(InFlight {
        transfer,
        mut cs,
        claimed,
        started,
        wire,
    }) = bus.in_flight.take()
    else {
        return;
    };
    // Returns at once: the transfer is done.
    let (spi, buf) = transfer.wait();
    cs.set_high();
    let dma = if waited { started.elapsed() } else { wire };
    DISPLAY_DMA_US.record(dma.as_micros());
    DISPLAY_HOLD_US.record((started - claimed + dma).as_micros());
    bus.spi = Some(spi);
    bus.done = Some((buf, cs));
}

/// Switches the bus to `owner`'s clock if the other user had it last. The bus must be settled: a
/// strip in flight has the driver, and this then refuses.
fn claim(
    bus: &mut Bus,
    owner: Owner,
) -> Result<&mut SpiDma<'static, Blocking>, esp_hal::spi::Error> {
    let Some(spi) = bus.spi.as_mut() else {
        // A strip is in flight: the caller did not settle the bus.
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
        // The lock is the radio's: nobody else can start anything while it waits for a strip.
        if let Some(bus) = guard.as_mut() {
            settle_radio(bus).await;
        }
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
    /// `None` from the start of a strip until [`DisplaySpi::finish_window`]: the bus has it.
    cs: Option<Output<'static>>,
    dc: Output<'static>,
}

impl core::fmt::Debug for DisplaySpi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DisplaySpi").finish_non_exhaustive()
    }
}

/// Waits until the radio does not want the bus, then takes the lock and settles the bus.
async fn display_lock()
-> embassy_sync::mutex::MutexGuard<'static, CriticalSectionRawMutex, Option<Bus>> {
    loop {
        while RADIO_WANTS_BUS.load(Ordering::Acquire) {
            embassy_futures::yield_now().await;
        }
        let mut guard = BUS.lock().await;
        if let Some(bus) = guard.as_mut() {
            settle(bus);
        }
        // The radio may have raised the flag while this task waited for the lock or for the end of
        // a strip: let it go first.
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
            cs: Some(cs),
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
            Some(bus) => self.command_on(bus, cmd, params),
            None => Err(esp_hal::spi::Error::Unsupported),
        };
        drop(guard);
        DISPLAY_HOLD_US.record(start.elapsed().as_micros());
        result
    }

    /// [`DisplaySpi::command`] on the settled bus.
    fn command_on(
        &mut self,
        bus: &mut Bus,
        cmd: u8,
        params: &[u8],
    ) -> Result<(), esp_hal::spi::Error> {
        // After a strip that nobody finished the chip select is still with the bus.
        let mut done = bus.done.take();
        let parked = done.as_mut().map(|(_, cs)| cs);
        let result = match self.cs.as_mut().or(parked) {
            Some(cs) => claim(bus, Owner::Display).and_then(|spi| {
                cs.set_low();
                let _cs = CsGuard(cs);
                send(spi, &mut self.dc, cmd, params)
            }),
            None => Err(esp_hal::spi::Error::Unsupported),
        };
        bus.done = done;
        result
    }

    /// Starts sending `buf` (the window's pixels, already rendered: RGB565 big-endian,
    /// `area.pixels() * 2` bytes) into `area`: takes the lock once the radio does not want the bus,
    /// switches to the display clock, sends CASET, RASET and RAMWR, starts the DMA and releases the
    /// lock. The bus then has the buffer until [`DisplaySpi::finish_window`], which has to be called
    /// before the next strip is started.
    ///
    /// `buf` is taken only once the lock is held, and nothing is awaited after that: when this is
    /// dropped the buffer is either still in `buf` or with the bus.
    ///
    /// # Errors
    ///
    /// The SPI driver's error; `Unsupported` for a window that is empty or larger than the buffer,
    /// without a buffer, and while an earlier strip was not finished. The buffer is then in `buf`,
    /// the chip select is high, and the panel shows stale pixels in `area`.
    pub async fn start_window(
        &mut self,
        area: Window,
        buf: &mut Option<DmaTxBuf>,
    ) -> Result<(), esp_hal::spi::Error> {
        let len = area.pixels() * 2;
        if len == 0 || buf.as_ref().is_none_or(|b| len > b.capacity()) {
            return Err(esp_hal::spi::Error::Unsupported);
        }
        let mut guard = display_lock().await;
        let claimed = Instant::now();
        let result = match guard.as_mut() {
            Some(bus) => self.start_on(bus, area, len, buf, claimed),
            None => Err(esp_hal::spi::Error::Unsupported),
        };
        drop(guard);
        if result.is_err() {
            // A strip that started is recorded at its end.
            DISPLAY_HOLD_US.record(claimed.elapsed().as_micros());
        }
        let now = Instant::now().as_millis();
        DISPLAY_LAST_MS.lock(|t| t.set(now));
        result
    }

    /// [`DisplaySpi::start_window`] on the settled bus, for `len` bytes.
    fn start_on(
        &mut self,
        bus: &mut Bus,
        area: Window,
        len: usize,
        buf: &mut Option<DmaTxBuf>,
        claimed: Instant,
    ) -> Result<(), esp_hal::spi::Error> {
        let mut cs = self.cs.take().ok_or(esp_hal::spi::Error::Unsupported)?;
        let (caset, raset) = area.caset_raset();
        let header = claim(bus, Owner::Display).and_then(|spi| {
            cs.set_low();
            send(spi, &mut self.dc, CASET, &caset)?;
            send(spi, &mut self.dc, RASET, &raset)?;
            send(spi, &mut self.dc, RAMWR, &[])
        });
        let started = match (header, bus.spi.take(), buf.take()) {
            (Ok(()), Some(spi), Some(mut full)) => {
                full.set_length(len);
                spi.write_buffer(len, full)
                    .map_err(|(e, spi, full)| (e, Some(spi), Some(full)))
            }
            (header, spi, full) => {
                let e = header.err().unwrap_or(esp_hal::spi::Error::Unsupported);
                Err((e, spi, full))
            }
        };
        match started {
            Ok(transfer) => {
                let started = Instant::now();
                DISPLAY_HEAD_US.record((started - claimed).as_micros());
                bus.in_flight = Some(InFlight {
                    transfer,
                    cs,
                    claimed,
                    started,
                    wire: Duration::from_micros(len as u64 * 8 / u64::from(DISPLAY_MHZ)),
                });
                Ok(())
            }
            Err((e, spi, full)) => {
                cs.set_high();
                self.cs = Some(cs);
                bus.spi = spi;
                *buf = full;
                Err(e)
            }
        }
    }

    /// Waits for the strip that is being sent and returns its buffer; `None` when none was started
    /// since the last call. When this is dropped the buffer stays with the bus, for the next call.
    pub async fn finish_window(&mut self) -> Option<DmaTxBuf> {
        if self.cs.is_some() {
            return None;
        }
        let mut guard = display_lock().await;
        let (buf, cs) = guard.as_mut()?.done.take()?;
        self.cs = Some(cs);
        Some(buf)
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
    /// The bus stayed taken, or a display strip was still being sent, for [`SD_LOCK_TIMEOUT_MS`].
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

/// How long [`SdSpi::session`] waits for the bus, also for a display strip to end, before it gives
/// up. The radio and the display hold it for a few milliseconds at most, so this is only reached
/// when something is stuck.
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
/// on the lock and settles the bus, all within [`SD_LOCK_TIMEOUT_MS`]: past it, also with a strip
/// still sending, it releases the lock and returns [`LinkError::Busy`]. A strip that is still
/// sending is not touched. Called from the thread executor only, where the display never
/// holds the lock across a yield; the radio's executor preempts the spin.
fn sd_lock() -> Result<MutexGuard<'static, CriticalSectionRawMutex, Option<Bus>>, LinkError> {
    let deadline = Instant::now() + Duration::from_millis(SD_LOCK_TIMEOUT_MS);
    loop {
        if !RADIO_WANTS_BUS.load(Ordering::Acquire)
            && let Ok(mut guard) = BUS.try_lock()
        {
            if let Some(bus) = guard.as_mut()
                && !settle_by(bus, Some(deadline))
            {
                // Strip still sending at the deadline: leave it for the next user.
                return Err(LinkError::Busy);
            }
            // The radio may have raised the flag since the check, also while a strip ended: let it
            // go first.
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
    settle(bus);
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
    /// Longest time the display kept the bus: a command, or a strip with its DMA.
    pub display_hold_us: u32,
    /// Longest time the radio used the bus in one transaction, after any strip had ended.
    pub radio_hold_us: u32,
    /// Longest radio wait for the bus.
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

/// Logs the bus figures every 60 s at INFO: how long the display and the radio kept the bus at most
/// and the radio's longest wait for it, over the last period and since boot, in microseconds; the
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
