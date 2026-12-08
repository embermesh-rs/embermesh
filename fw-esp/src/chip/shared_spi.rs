//! SPI2 shared between the SX1262 and the T-Deck's ST7789 display (feature `tdeck-ui`).
//!
//! One blocking-mode [`SpiDma`] sits in an async mutex. The radio talks to it through
//! [`RadioSpi`] (an `embedded_hal_async` `SpiDevice` at 8 MHz, from the radio's interrupt
//! executor) and the display through [`DisplaySpi`] (40 MHz, from the thread executor). Each user
//! owns its chip select; the bus clock is switched when the other user had the bus last.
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
//! [`bus_stats_task`] logs the longest lock hold of each user and the radio's longest wait for
//! the bus every 60 s at INFO.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_time::{Instant, Timer};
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

/// Longest display lock hold, microseconds, since the last stats line and since boot.
static DISPLAY_HOLD_US: Stat = Stat::new();
/// Longest radio lock hold, microseconds.
static RADIO_HOLD_US: Stat = Stat::new();
/// Longest radio wait for the lock, microseconds.
static RADIO_WAIT_US: Stat = Stat::new();
/// Display hold parts: lock to DMA start (clock switch, CASET/RASET/RAMWR), and the DMA itself.
static DISPLAY_HEAD_US: Stat = Stat::new();
static DISPLAY_DMA_US: Stat = Stat::new();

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

fn config(mhz: u32) -> SpiConfig {
    SpiConfig::default().with_frequency(Rate::from_mhz(mhz))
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
    let bus = Spi::new(spi, config(RADIO_MHZ))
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
        let mhz = match owner {
            Owner::Radio => RADIO_MHZ,
            Owner::Display => DISPLAY_MHZ,
        };
        // Both clocks are valid SPI2 configurations; a refusal would leave the old clock.
        if spi.apply_config(&config(mhz)).is_err() {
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
        (buf, result)
    }
}

/// How often [`bus_stats_task`] logs.
const STATS_PERIOD_S: u64 = 60;

/// Logs the bus figures every 60 s at INFO: the longest display and radio lock holds and the
/// radio's longest wait for the lock, over the last period and since boot, in microseconds.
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
    }
}

/// Logs a failed [`init`].
pub fn log_init_error(e: InitError) {
    error!("spi2: shared bus setup failed: {e:?}; no radio and no display");
}
