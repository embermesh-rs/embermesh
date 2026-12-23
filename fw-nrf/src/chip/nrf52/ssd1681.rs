//! A small write-only SSD1681 e-paper driver (4-wire SPI, black and white) for the 1.54" 200x200
//! panel of the LilyGo T-Echo and the ThinkNode M1 and the 1.22" 192x176 one of the T-Echo Lite
//! (feature `epd-192x176`), over `embedded-hal-async` SPI and `embedded-hal` GPIO. The size is
//! the frame buffer's, [`WIDTH`] by [`HEIGHT`]; a smaller glass uses the first sources and gates.
//!
//! The panel is driven the way ZephCore's Zephyr `ssd16xx` driver and GxEPD2's `GxEPD2_154_D67`
//! do: waveforms come from the controller's OTP (no LUT is loaded), the internal temperature
//! sensor selects them (`TSSV` 0x80), and a refresh is one of
//!
//! - a **full** refresh (update control 0xF7, border waveform 0x05): about 1.5 s, flashes, clears
//!   ghosting; or
//! - a **partial** refresh (0xFF, border 0x80, HiZ, ZephCore's "no 1-pixel edge residue" value):
//!   about 0.4 s, no flash, leaves faint ghosts.
//!
//! [`Ssd1681::show`] does a full refresh for the first picture (and after a bus error) and
//! partial ones otherwise; the periodic full refresh that clears the ghosts is scheduled by the UI
//! (`pure::epd_sched`: every 16 partials, ZephCore's interval, but only when the user is idle),
//! which reads [`Ssd1681::partials`] and calls [`Ssd1681::show_full`].
//!
//! A partial refresh drives only the pixels where the BW RAM (0x24, the new picture) differs from
//! the second RAM (0x26, the previous one), so the second RAM must hold exactly what is on the
//! glass. Both planes are written after every refresh. The controller is NOT put in deep sleep
//! or reset between refreshes (ZephCore's Zephyr driver does not either): doing so lost the
//! previous picture on the bench, and every page change then left the old page on the glass
//! beside the new one. It stays idle with the analogue part off (update sequence bits 0x02,
//! 0x01) and keeps the picture with no power; it is reset only at the first refresh and after a
//! bus error.
//!
//! The frame buffer is the UI's 1 bit per pixel [`FrameBuf`] (a set bit is ink). The controller's
//! RAM is the other way round (1 is white), and the T-Echo's glass is mounted a quarter turn from the UI's orientation
//! (ZephCore's devicetree `rotation = <180>` on the panel's native orientation), so each row is
//! inverted and, when `turned` is set, taken from a column of the buffer on the way out. Only a
//! square buffer can be turned; on another size `turned` does nothing.

use embassy_futures::select::{Either, select};
use embassy_time::Timer;
use embedded_hal::digital::OutputPin;
use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiBus;

use super::st7735::Error;
use crate::pure::epd_power::EpdPower;
use crate::pure::mono::{FrameBuf, HEIGHT, ROW_BYTES, WIDTH};

/// Software reset.
const SWRESET: u8 = 0x12;
/// Driver output control (number of gate lines).
const DRIVER_OUTPUT: u8 = 0x01;
/// Data entry mode.
const DATA_ENTRY: u8 = 0x11;
/// Master activation.
const MASTER_ACTIVATION: u8 = 0x20;
/// Deep sleep mode (parameter 0x01: mode 1, RAM kept; only a hardware reset wakes it).
const DEEP_SLEEP: u8 = 0x10;
/// Display update control 1 (RAM bypass options).
const UPDATE_CTRL1: u8 = 0x21;
/// Display update control 2 (the update sequence).
const UPDATE_CTRL2: u8 = 0x22;
/// Write the black/white RAM (the picture).
const WRITE_BW: u8 = 0x24;
/// Write the second RAM (the previous picture; the partial waveform compares with it).
const WRITE_OLD: u8 = 0x26;
/// Border waveform control.
const BORDER: u8 = 0x3C;
/// Temperature sensor control.
const TEMP_SENSOR: u8 = 0x18;
/// RAM X address range.
const RAM_X_RANGE: u8 = 0x44;
/// RAM Y address range.
const RAM_Y_RANGE: u8 = 0x45;
/// RAM X address counter.
const RAM_X_COUNTER: u8 = 0x4E;
/// RAM Y address counter.
const RAM_Y_COUNTER: u8 = 0x4F;

/// Update sequence of a full refresh: enable clock and analogue, load temperature and the OTP
/// LUT, display with mode 1, disable analogue and clock.
const SEQ_FULL: u8 = 0xF7;
/// Update sequence of a partial refresh: as a full one, with display mode 2 (the OTP partial
/// waveform). Zephyr's `ssd16xx` sends 0xFF; without the two power-down bits (0xFC) the analogue
/// part stays on.
const SEQ_PARTIAL: u8 = 0xFF;
/// Border waveform of a full refresh: follows the source (a clean full reset).
const BORDER_FULL: u8 = 0x05;
/// Border waveform of a partial refresh: HiZ.
const BORDER_PARTIAL: u8 = 0x80;

/// How long the controller may stay busy after a command, milliseconds (a full refresh is about
/// 1.5 s; more means the panel or the wiring is dead).
const BUSY_TIMEOUT_MS: u64 = 5000;
/// The frame buffer can be sent a quarter turned.
const SQUARE: bool = WIDTH == HEIGHT;
/// Rows of the picture sent per SPI transfer.
const ROWS_PER_WRITE: usize = 8;

/// The panel driver. `busy` reads high while the controller works.
#[derive(Debug)]
pub struct Ssd1681<S, O, B> {
    spi: S,
    cs: O,
    dc: O,
    rst: O,
    busy: B,
    turned: bool,
    /// Refreshes since the last full one (`u32::MAX`: none yet, the next is full).
    since_full: u32,
    /// Awake, asleep or not set up (see `pure::epd_power`).
    power: EpdPower,
}

impl<S: SpiBus, O: OutputPin, B: Wait> Ssd1681<S, O, B> {
    /// A driver over `spi` (write only, mode 0, 4 MHz at most) with the chip select, data/command
    /// (low = command) and reset lines; `cs` and `rst` must already be high. Touches nothing.
    pub fn new(spi: S, cs: O, dc: O, rst: O, busy: B, turned: bool) -> Self {
        Self {
            spi,
            cs,
            dc,
            rst,
            busy,
            turned,
            since_full: u32::MAX,
            power: EpdPower::new(),
        }
    }

    /// Waits for the controller to finish; an error if it stays busy for [`BUSY_TIMEOUT_MS`].
    async fn wait_idle(&mut self) -> Result<(), Error> {
        match select(
            self.busy.wait_for_low(),
            Timer::after_millis(BUSY_TIMEOUT_MS),
        )
        .await
        {
            Either::First(r) => r.map_err(|_| Error),
            Either::Second(()) => {
                crate::btrace!("epd: BUSY timeout");
                Err(Error)
            }
        }
    }

    /// Hardware reset, software reset and the fixed setup. Leaves the controller awake and idle.
    async fn wake(&mut self) -> Result<(), Error> {
        self.rst.set_low().map_err(|_| Error)?;
        Timer::after_millis(10).await;
        self.rst.set_high().map_err(|_| Error)?;
        Timer::after_millis(10).await;
        self.wait_idle().await?;
        self.command(SWRESET, &[]).await?;
        Timer::after_millis(10).await;
        self.wait_idle().await?;
        // The last gate line; scan order as reset. For the 192x176 glass this is the 0x00AF its
        // datasheet (GDEM0122T61) gives.
        self.command(DRIVER_OUTPUT, &[(HEIGHT - 1) as u8, 0x00, 0x00])
            .await?;
        // X and Y both increment, X first.
        self.command(DATA_ENTRY, &[0x03]).await?;
        // The internal temperature sensor selects the OTP waveform.
        self.command(TEMP_SENSOR, &[0x80]).await?;
        self.window().await?;
        Ok(())
    }

    /// The whole panel as the RAM window, counters at the origin.
    async fn window(&mut self) -> Result<(), Error> {
        let last_x = (ROW_BYTES - 1) as u8;
        let last_y = (HEIGHT - 1) as u8;
        self.command(RAM_X_RANGE, &[0x00, last_x]).await?;
        self.command(RAM_Y_RANGE, &[0x00, 0x00, last_y, 0x00])
            .await?;
        self.command(RAM_X_COUNTER, &[0x00]).await?;
        self.command(RAM_Y_COUNTER, &[0x00, 0x00]).await
    }

    /// Streams `fb` into the RAM plane `plane` (a write command), as the controller wants it.
    async fn write_plane(&mut self, plane: u8, fb: &FrameBuf) -> Result<(), Error> {
        self.window().await?;
        self.cs.set_low().map_err(|_| Error)?;
        let result = self.write_plane_rows(plane, fb).await;
        // Deselect even after a failed write.
        let deselect = self.cs.set_high().map_err(|_| Error);
        result.and(deselect)
    }

    async fn write_plane_rows(&mut self, plane: u8, fb: &FrameBuf) -> Result<(), Error> {
        self.dc.set_low().map_err(|_| Error)?;
        self.spi.write(&[plane]).await.map_err(|_| Error)?;
        self.dc.set_high().map_err(|_| Error)?;
        let mut buf = [0u8; ROW_BYTES * ROWS_PER_WRITE];
        for first in (0..HEIGHT).step_by(ROWS_PER_WRITE) {
            let rows = ROWS_PER_WRITE.min(HEIGHT - first);
            for (i, out) in buf
                .as_chunks_mut::<ROW_BYTES>()
                .0
                .iter_mut()
                .take(rows)
                .enumerate()
            {
                let y = first + i;
                for (j, o) in out.iter_mut().enumerate() {
                    let mut b = 0u8;
                    for bit in 0..8 {
                        let x = j * 8 + bit;
                        let ink = if SQUARE && self.turned {
                            // The glass is a quarter turn from the buffer: RAM row `y` is the
                            // buffer's column `HEIGHT - 1 - y`, read top to bottom.
                            fb.pixel(HEIGHT - 1 - y, x)
                        } else {
                            fb.pixel(x, y)
                        };
                        // A set bit is ink: black is 0 in the controller's RAM.
                        b |= u8::from(!ink) << (7 - bit);
                    }
                    *o = b;
                }
            }
            self.spi
                .write(&buf[..rows * ROW_BYTES])
                .await
                .map_err(|_| Error)?;
        }
        self.spi.flush().await.map_err(|_| Error)
    }

    /// Runs the update sequence `seq` and waits for the panel.
    async fn activate(&mut self, seq: u8) -> Result<(), Error> {
        self.command(UPDATE_CTRL2, &[seq]).await?;
        self.command(MASTER_ACTIVATION, &[]).await?;
        let t0 = embassy_time::Instant::now();
        let r = self.wait_idle().await;
        crate::btrace!(
            "epd: update {seq:#04x} busy {} ms",
            t0.elapsed().as_millis()
        );
        r
    }

    /// Refreshes the panel with `fb`: `full` flashes the whole panel, otherwise the controller
    /// moves only the pixels that changed from the previous picture. Resets the controller
    /// first if it has not been set up.
    async fn refresh(&mut self, fb: &FrameBuf, full: bool) -> Result<(), Error> {
        let result = self.refresh_awake(fb, full).await;
        if result.is_err() {
            // Force a reset and a full refresh next time; the controller state is unknown.
            self.power.failed();
            self.since_full = u32::MAX;
        }
        result
    }

    async fn refresh_awake(&mut self, fb: &FrameBuf, full: bool) -> Result<(), Error> {
        // After a deep sleep (or at the first picture, or after an error) the controller is
        // reset and set up again, and the refresh is a full one: it rewrites both RAM planes, so
        // the base image of the next partial is right whatever the RAM held.
        let plan = self.power.plan(full);
        let full = plan.full;
        if plan.reset {
            self.wake().await?;
        }
        // Sources from S0 (bit 7 of the second byte clear), on both glasses. A full refresh ignores
        // the second RAM plane (bypassed as 0, GxEPD2's 0x40); a partial one compares with it.
        self.command(UPDATE_CTRL1, &[if full { 0x40 } else { 0x00 }, 0x00])
            .await?;
        self.command(BORDER, &[if full { BORDER_FULL } else { BORDER_PARTIAL }])
            .await?;
        self.write_plane(WRITE_BW, fb).await?;
        self.activate(if full { SEQ_FULL } else { SEQ_PARTIAL })
            .await?;
        // The next partial refresh compares with this picture.
        self.write_plane(WRITE_OLD, fb).await?;
        self.since_full = if full {
            0
        } else {
            self.since_full.saturating_add(1)
        };
        self.power.refreshed();
        Ok(())
    }

    /// Puts the controller in deep sleep (the panel keeps its picture) if it is awake; the next
    /// refresh wakes it with a hardware reset and is a full one. Does nothing if it is asleep or
    /// not set up. On an error the controller is treated as unknown (reset at the next refresh).
    pub async fn deep_sleep(&mut self) -> Result<(), Error> {
        if !self.power.sleep_due() {
            return Ok(());
        }
        // Normally idle already; if a refresh hung, the timeout ends the wait and the reset at
        // the next refresh recovers the controller.
        let result = match self.wait_idle().await {
            Ok(()) => self.command(DEEP_SLEEP, &[0x01]).await,
            Err(e) => Err(e),
        };
        match result {
            Ok(()) => self.power.slept(),
            Err(_) => {
                self.power.failed();
                self.since_full = u32::MAX;
            }
        }
        result
    }

    /// Full refresh of `fb` (the splash, notices, the first page); takes its dirty mark.
    pub async fn show_full(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        fb.take_dirty();
        self.refresh(fb, true).await
    }

    /// Partial refreshes since the last full one (0 right after a full one or a bus error).
    pub fn partials(&self) -> u32 {
        if self.since_full == u32::MAX {
            0
        } else {
            self.since_full
        }
    }

    /// Shows `fb` if it changed since the last call: a partial refresh, or a full one for the
    /// first picture (and after a bus error). True if the panel was refreshed.
    pub async fn show(&mut self, fb: &mut FrameBuf) -> Result<bool, Error> {
        if fb.take_dirty().is_none() {
            return Ok(false);
        }
        let full = self.since_full == u32::MAX;
        self.refresh(fb, full).await?;
        Ok(true)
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

// The window commands send the last byte column and row as one byte each.
const _: () = assert!(
    WIDTH <= 200 && WIDTH.is_multiple_of(8) && HEIGHT <= 200,
    "the SSD1681 drives at most 200x200, in whole bytes per row"
);
