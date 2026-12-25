//! The strip buffers of the display, and the one loop that draws with them.
//!
//! A picture goes to the panel in strips of at most [`STRIP_PIXELS`]. With two buffers the next
//! strip is rendered while the DMA sends the current one ([`crate::pure::strip_order`] has the
//! order); with one, each strip is sent before the next is rendered. The bus is locked only while a
//! strip is started or taken back, never while one is rendered, and no strip is under way when
//! [`Strips::send`] returns.
//!
//! A [`Strips::send`] that is dropped halfway can leave a strip under way. It stays with the bus,
//! which waits for its end before any other use, and the next call here takes its buffer back.
//!
//! The update and Lua benches (`ota-bench`, `lua-bench`) can switch between one and two buffers with
//! the console line `ui strips 1` or `ui strips 2`. From then on the times of every full frame are
//! logged, until `ui strips off`.

use embassy_time::Instant;
use esp_hal::dma::DmaTxBuf;
use zeroize::Zeroize as _;

use super::st7789::St7789;
use crate::chip::shared_spi::{STRIP_BYTES, Window};
use crate::pure::strip_order::{Step, StripOrder};

/// How the strips of a picture are paced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// Yield to the other tasks after each strip (normal drawing).
    Yield,
    /// No yield between strips: the whole picture goes out in one run. Only for the first frame
    /// after the boot splash, so Home replaces the splash in one sweep even while the boot's
    /// background work (the card's free-space count, paced while the display draws) runs. The bus
    /// is still taken per strip, so the radio (on its own interrupt executor) is not held off.
    Burst,
}

/// What came of a [`Strips::send`], and where its time went. The times are measured in the bench
/// builds only (`ota-bench`, `lua-bench`, `ui-stress`) and are 0 in every other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sent {
    /// Drawn with two buffers, not with one.
    pub two: bool,
    /// Strips, with those that failed.
    pub strips: u32,
    /// Strips that did not reach the panel, which shows stale pixels there.
    pub failed: u32,
    /// Pixels of all strips, with those that failed.
    pub asked: u32,
    /// Pixels of the strips that did not fail.
    pub pixels: u32,
    /// Rendering, microseconds.
    pub render_us: u32,
    /// Waiting for the end of a strip that was under way, microseconds.
    pub wait_us: u32,
    /// Starting strips, microseconds: getting the bus and sending the window commands.
    pub send_us: u32,
    /// Yielding to the other tasks, microseconds: what they took.
    pub yield_us: u32,
}

impl core::fmt::Display for Sent {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "render {} wait {} send {} yield {} us",
            self.render_us, self.wait_us, self.send_us, self.yield_us
        )
    }
}

#[cfg(feature = "ui-stress")]
impl Sent {
    /// Adds the figures of another picture; `two` is that picture's.
    pub fn add(&mut self, other: &Self) {
        self.two = other.two;
        self.strips += other.strips;
        self.failed += other.failed;
        self.asked += other.asked;
        self.pixels += other.pixels;
        self.render_us += other.render_us;
        self.wait_us += other.wait_us;
        self.send_us += other.send_us;
        self.yield_us += other.yield_us;
    }

    /// The mean times of one of `frames` pictures that were added up; the counts stay the sums.
    #[must_use]
    pub fn mean(mut self, frames: u32) -> Self {
        let n = frames.max(1);
        for us in [
            &mut self.render_us,
            &mut self.wait_us,
            &mut self.send_us,
            &mut self.yield_us,
        ] {
            *us /= n;
        }
        self
    }
}

/// Measures one stretch of time after the other, in the builds that report the times.
struct Lap(Instant);

impl Lap {
    /// The images for use do not measure: nothing there reads the times.
    const ON: bool = cfg!(any(
        feature = "ota-bench",
        feature = "lua-bench",
        feature = "ui-stress"
    ));

    /// Microseconds since the last call.
    fn us(&mut self) -> u32 {
        if !Self::ON {
            return 0;
        }
        let now = Instant::now();
        let us = (now - self.0).as_micros();
        self.0 = now;
        u32::try_from(us).unwrap_or(u32::MAX)
    }
}

/// The strip buffers. One of them is `None` only while the bus has it, or after a dropped
/// [`Strips::send`], until the next call.
pub struct Strips {
    bufs: [Option<DmaTxBuf>; 2],
    /// There are two buffers.
    two: bool,
}

impl core::fmt::Debug for Strips {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Strips")
            .field("two", &self.two)
            .finish_non_exhaustive()
    }
}

impl Strips {
    /// Takes the buffers, which are static memory: call it once. Goes on with one buffer when the
    /// second cannot be had; `None` without any.
    pub fn take() -> Option<Self> {
        let first = esp_hal::dma_tx_buffer!(STRIP_BYTES).ok()?;
        let second = esp_hal::dma_tx_buffer!(STRIP_BYTES).ok();
        if second.is_none() {
            log::warn!("display: only one strip buffer");
        }
        Some(Self {
            two: second.is_some(),
            bufs: [Some(first), second],
        })
    }

    /// Whether the next picture is drawn with two buffers.
    fn overlaps(&self) -> bool {
        #[cfg(any(feature = "ota-bench", feature = "lua-bench"))]
        if bench::one_buffer() {
            return false;
        }
        self.two
    }

    /// Waits for a strip that a dropped call left under way, and takes its buffer back.
    async fn recover(&mut self, lcd: &mut St7789) {
        if let Some(buf) = lcd.finish_window().await
            && let Some(empty) = self.bufs.iter_mut().find(|b| b.is_none())
        {
            *empty = Some(buf);
        }
    }

    /// Draws `windows`, in their order, each of at most [`STRIP_PIXELS`] pixels: `render` fills the
    /// bytes of a window (RGB565 big-endian, row by row), which are then sent. A strip that fails is
    /// counted, and drawing goes on. Nothing is under way when this returns.
    ///
    /// [`STRIP_PIXELS`]: crate::chip::shared_spi::STRIP_PIXELS
    pub async fn send(
        &mut self,
        lcd: &mut St7789,
        windows: impl Iterator<Item = Window>,
        pace: Pace,
        render: impl FnMut(Window, &mut [u8]),
    ) -> Sent {
        let (mut windows, mut render) = (windows, render);
        let sent = self.run(lcd, &mut windows, pace, &mut render).await;
        #[cfg(any(feature = "ota-bench", feature = "lua-bench"))]
        bench::note(&sent);
        sent
    }

    /// See [`Strips::send`]. Not generic, so the images hold it once.
    async fn run(
        &mut self,
        lcd: &mut St7789,
        windows: &mut dyn Iterator<Item = Window>,
        pace: Pace,
        render: &mut dyn FnMut(Window, &mut [u8]),
    ) -> Sent {
        self.recover(lcd).await;
        let two = self.overlaps();
        let mut order = StripOrder::new(two);
        let mut sent = Sent {
            two,
            ..Sent::default()
        };
        let mut next = windows.next();
        // The window that was rendered last.
        let mut ready = Window::default();
        let mut lap = Lap(Instant::now());
        loop {
            // One strip more is on its way or sent: time for the other tasks.
            let mut pause = false;
            match order.step(next.is_some()) {
                Step::Render(slot) => {
                    // The order renders only when there is a window.
                    ready = next.take().unwrap_or_default();
                    next = windows.next();
                    if let Some(buf) = &mut self.bufs[slot.index()]
                        && let Some(out) = buf.as_mut_slice().get_mut(..ready.pixels() * 2)
                    {
                        render(ready, out);
                    }
                    sent.render_us += lap.us();
                }
                Step::Start(slot) => {
                    let pixels = ready.pixels() as u32;
                    sent.strips += 1;
                    sent.asked += pixels;
                    match lcd.start_window(ready, &mut self.bufs[slot.index()]).await {
                        Ok(()) => sent.pixels += pixels,
                        Err(_) => sent.failed += 1,
                    }
                    sent.send_us += lap.us();
                    pause = two;
                }
                Step::Finish(slot) => {
                    // Nothing comes back for a strip that failed to start: its buffer is here.
                    if let Some(buf) = lcd.finish_window().await {
                        self.bufs[slot.index()] = Some(buf);
                    }
                    sent.wait_us += lap.us();
                    // With one buffer the bus is free here, and only here.
                    pause = !two;
                }
                Step::Done => break,
            }
            if pause && pace == Pace::Yield {
                embassy_futures::yield_now().await;
                sent.yield_us += lap.us();
            }
        }
        if pace == Pace::Burst {
            embassy_futures::yield_now().await;
            sent.yield_us += lap.us();
        }
        sent
    }

    /// Overwrites all of both buffers with zeros, after waiting for a strip that is under way, so
    /// that nothing of what was drawn stays in them.
    pub async fn wipe(&mut self, lcd: &mut St7789) {
        self.recover(lcd).await;
        for buf in self.bufs.iter_mut().flatten() {
            buf.as_mut_slice().zeroize();
        }
    }
}

/// The console's switch between one and two buffers, and the times of the full frames (bench only).
#[cfg(any(feature = "ota-bench", feature = "lua-bench"))]
pub mod bench {
    use core::sync::atomic::{AtomicBool, Ordering};

    use log::info;

    use super::Sent;
    use crate::chip::shared_spi::bus_peaks;
    use crate::tdeck::st7789::{HEIGHT, WIDTH};

    /// Draw with one buffer, although there are two.
    static ONE: AtomicBool = AtomicBool::new(false);
    /// Log the full frames.
    static LOG: AtomicBool = AtomicBool::new(false);

    pub(super) fn one_buffer() -> bool {
        ONE.load(Ordering::Relaxed)
    }

    /// Logs the times of a full frame, also of one with failed strips, with the bus peaks since boot.
    pub(super) fn note(sent: &Sent) {
        if !LOG.load(Ordering::Relaxed) || sent.asked != u32::from(WIDTH) * u32::from(HEIGHT) {
            return;
        }
        let peaks = bus_peaks();
        info!(
            "strips: {} buffer(s): full frame, {} strips ({} failed): {sent}; peaks since boot: radio wait {} display hold {} us",
            if sent.two { 2 } else { 1 },
            sent.strips,
            sent.failed,
            peaks.radio_wait_us,
            peaks.display_hold_us
        );
    }

    /// A `ui strips ...` line without its `ui strips`; returns the reply. The next picture is drawn
    /// that way.
    pub fn command(arg: &[u8]) -> &'static [u8] {
        let (one, log, reply): (_, _, &[u8]) = match arg.trim_ascii() {
            b"1" => (true, true, b"OK one buffer; full frames go to the log"),
            b"2" => (false, true, b"OK two buffers; full frames go to the log"),
            b"off" => (one_buffer(), false, b"OK full frames are not logged"),
            _ => return b"ERR ui strips: 1 | 2 | off",
        };
        ONE.store(one, Ordering::Relaxed);
        LOG.store(log, Ordering::Relaxed);
        reply
    }
}
