//! A minimal write-only ST7735S driver (4-line SPI) for the 160x80 panels, over
//! `embedded-hal-async` SPI and `embedded-hal` GPIO.
//!
//! Hand written instead of `mipidsi`: this is the init sequence of Zephyr's `st7735r` driver as
//! ZephCore configures it for the T1 panel (N096-1608TBBIG09-C08), one flush path and nothing
//! else. The frame buffer is 1 bit per pixel ([`FrameBuf`]); a per tile colour
//! attribute map gives each pixel its colours; rows are expanded to RGB565 in a 320 byte line
//! buffer as they are sent. [`St7735::draw_window`] sends a picture (the splash's logo) the same
//! way, a row at a time, without the frame buffer.

use embassy_time::Timer;
use embedded_hal::digital::OutputPin;
use embedded_hal_async::spi::SpiBus;

use crate::pure::mono::{FrameBuf, HEIGHT, RGB_ROW_BYTES, WIDTH, expand_row_attr};
use crate::pure::theme::PALETTE;

/// Software reset.
const SWRESET: u8 = 0x01;
/// Sleep out.
const SLPOUT: u8 = 0x11;
/// Sleep in.
const SLPIN: u8 = 0x10;
/// Display inversion off.
const INVOFF: u8 = 0x20;
/// Display inversion on.
const INVON: u8 = 0x21;
/// Display off.
const DISPOFF: u8 = 0x28;
/// Display on.
const DISPON: u8 = 0x29;
/// Column address set.
const CASET: u8 = 0x2A;
/// Row address set.
const RASET: u8 = 0x2B;
/// Memory write.
const RAMWR: u8 = 0x2C;
/// Memory data access control.
const MADCTL: u8 = 0x36;
/// Interface pixel format.
const COLMOD: u8 = 0x3A;

/// The panel's fixed init, after the software reset and sleep out: frame rates, inversion
/// control, power control, VCOM and gamma (Zephyr `st7735r` defaults, which ZephCore's T1 devicetree
/// repeats), then the 16 bit pixel format.
const INIT: &[(u8, &[u8])] = &[
    (0xB1, &[0x01, 0x26, 0x2E]),
    (0xB2, &[0x01, 0x26, 0x2E]),
    (0xB3, &[0x01, 0x26, 0x2E, 0x01, 0x26, 0x2E]),
    (0xB4, &[0x07]),
    (0xC0, &[0xA2, 0x02, 0x84]),
    (0xC1, &[0xC1]),
    (0xC2, &[0x0A, 0x00]),
    (0xC3, &[0x8A, 0x2A]),
    (0xC4, &[0x8A, 0xEE]),
    (0xC5, &[0x0E]),
    (
        0xE0,
        &[
            0x0F, 0x1A, 0x0F, 0x18, 0x2F, 0x28, 0x20, 0x22, 0x1F, 0x1B, 0x23, 0x37, 0x00, 0x07,
            0x02, 0x10,
        ],
    ),
    (
        0xE1,
        &[
            0x0F, 0x1B, 0x0F, 0x17, 0x33, 0x2C, 0x29, 0x2E, 0x30, 0x2E, 0x30, 0x3B, 0x00, 0x07,
            0x03, 0x10,
        ],
    ),
    (COLMOD, &[0x05]),
];

/// How the panel glass is bonded and mounted (the board's value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Panel {
    /// Column offset of the visible window in the controller's RAM, in the rotated frame.
    pub x_offset: u8,
    /// Row offset of the visible window, in the rotated frame.
    pub y_offset: u8,
    /// MADCTL value: rotation, mirroring and RGB/BGR order.
    pub madctl: u8,
    /// Display inversion on.
    pub invert: bool,
}

/// A bus or pin failure; the cause is not kept (nothing can act on it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error;

/// The panel driver. All three control lines are active-low `OutputPin`s of one type.
#[derive(Debug)]
pub struct St7735<S, O> {
    spi: S,
    cs: O,
    dc: O,
    rst: O,
    panel: Panel,
}

impl<S: SpiBus, O: OutputPin> St7735<S, O> {
    /// A driver over `spi` (write only, mode 0) and the chip select, data/command (low =
    /// command) and reset lines. `cs` and `rst` must already be high. Touches nothing; call
    /// [`init`](Self::init).
    pub fn new(spi: S, cs: O, dc: O, rst: O, panel: Panel) -> Self {
        Self {
            spi,
            cs,
            dc,
            rst,
            panel,
        }
    }

    /// Resets the controller and runs the init sequence. The panel stays dark (display off)
    /// until [`set_display`](Self::set_display); the power rail must have settled.
    pub async fn init(&mut self) -> Result<(), Error> {
        self.rst.set_low().map_err(|_| Error)?;
        Timer::after_millis(2).await;
        self.rst.set_high().map_err(|_| Error)?;
        Timer::after_millis(120).await;
        self.command(SWRESET, &[]).await?;
        Timer::after_millis(120).await;
        self.command(SLPOUT, &[]).await?;
        Timer::after_millis(120).await;
        for &(cmd, data) in INIT {
            self.command(cmd, data).await?;
        }
        self.command(MADCTL, &[self.panel.madctl]).await?;
        let inv = if self.panel.invert { INVON } else { INVOFF };
        self.command(inv, &[]).await
    }

    /// Display on or off (RAM keeps its content).
    pub async fn set_display(&mut self, on: bool) -> Result<(), Error> {
        self.command(if on { DISPON } else { DISPOFF }, &[]).await
    }

    /// Sleep in (about 10 uA) or out; leaving sleep needs 120 ms before the next command.
    pub async fn set_sleep(&mut self, sleep: bool) -> Result<(), Error> {
        self.command(if sleep { SLPIN } else { SLPOUT }, &[])
            .await?;
        Timer::after_millis(120).await;
        Ok(())
    }

    /// Sends the rows of `fb` that changed since the last flush; true if there were any.
    pub async fn flush(&mut self, fb: &mut FrameBuf) -> Result<bool, Error> {
        match fb.take_dirty() {
            Some((lo, hi)) => {
                self.flush_rows(fb, lo, hi).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Sends every row of `fb`.
    pub async fn flush_all(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        fb.take_dirty();
        self.flush_rows(fb, 0, HEIGHT - 1).await
    }

    /// Sends rows `lo..=hi` (clamped to the panel) full width.
    pub async fn flush_rows(&mut self, fb: &FrameBuf, lo: usize, hi: usize) -> Result<(), Error> {
        let hi = hi.min(HEIGHT - 1);
        if lo > hi {
            return Ok(());
        }
        let mut y = lo;
        self.draw_window(0, lo, WIDTH, hi - lo + 1, &mut |line| {
            if let Some(bits) = fb.row(y) {
                let attrs = fb.attr_row(y).unwrap_or(&[]);
                expand_row_attr(bits, attrs, &PALETTE, line);
            }
            y += 1;
        })
        .await
    }

    /// Sends a `w` by `h` picture at `(x, y)` straight to the panel, bypassing the frame buffer:
    /// `row` fills each row's big-endian RGB565 bytes (`2 * w`), top to bottom. The next flush
    /// of those rows paints over it. A window that does not fit the panel is an error and sends
    /// nothing.
    pub async fn draw_window(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        row: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), Error> {
        if w == 0 || h == 0 || x + w > WIDTH || y + h > HEIGHT {
            return Err(Error);
        }
        let x0 = u16::from(self.panel.x_offset) + x as u16;
        let y0 = u16::from(self.panel.y_offset) + y as u16;
        // All fit a u16 (checked against `WIDTH` 160 and `HEIGHT` 80 above, plus a u8 offset).
        self.command(CASET, &window(x0, x0 + w as u16 - 1)).await?;
        self.command(RASET, &window(y0, y0 + h as u16 - 1)).await?;

        self.cs.set_low().map_err(|_| Error)?;
        let result = self.write_window(w, h, row).await;
        // Deselect even after a failed write.
        let deselect = self.cs.set_high().map_err(|_| Error);
        result.and(deselect)
    }

    /// RAMWR and `h` rows of `w` pixels from `row`, with the chip already selected. (`row` is a
    /// trait object so the frame buffer flush and the logo share one copy of this code.)
    async fn write_window(
        &mut self,
        w: usize,
        h: usize,
        row: &mut dyn FnMut(&mut [u8]),
    ) -> Result<(), Error> {
        self.dc.set_low().map_err(|_| Error)?;
        self.spi.write(&[RAMWR]).await.map_err(|_| Error)?;
        self.dc.set_high().map_err(|_| Error)?;
        let mut line = [0u8; RGB_ROW_BYTES];
        let line = &mut line[..w * 2];
        for _ in 0..h {
            row(line);
            self.spi.write(line).await.map_err(|_| Error)?;
        }
        self.spi.flush().await.map_err(|_| Error)
    }

    /// One command with its parameters, as one chip-select cycle.
    async fn command(&mut self, cmd: u8, data: &[u8]) -> Result<(), Error> {
        self.cs.set_low().map_err(|_| Error)?;
        let result = self.write_command(cmd, data).await;
        let deselect = self.cs.set_high().map_err(|_| Error);
        result.and(deselect)
    }

    async fn write_command(&mut self, cmd: u8, data: &[u8]) -> Result<(), Error> {
        self.dc.set_low().map_err(|_| Error)?;
        self.spi.write(&[cmd]).await.map_err(|_| Error)?;
        if !data.is_empty() {
            self.dc.set_high().map_err(|_| Error)?;
            self.spi.write(data).await.map_err(|_| Error)?;
        }
        self.spi.flush().await.map_err(|_| Error)
    }
}

/// CASET/RASET parameters: start and end, big endian.
fn window(start: u16, end: u16) -> [u8; 4] {
    let (s, e) = (start.to_be_bytes(), end.to_be_bytes());
    [s[0], s[1], e[0], e[1]]
}
