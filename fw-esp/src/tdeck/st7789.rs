//! A small ST7789 driver for the T-Deck panel (240x320, used as 320x240 landscape) over
//! [`DisplaySpi`]: the init sequence, windowed pixel writes, and sleep.
//!
//! Sleep: [`St7789::sleep`] sends DISPOFF and SLPIN (the panel stops its oscillator, booster and
//! source drivers; its frame memory is kept). [`St7789::wake`] sends SLPOUT and waits 5 ms;
//! [`St7789::display_on`] (DISPON) follows once a new frame is in the memory. The datasheet
//! (ST7789V, 9.1.11 and 9.1.12) wants 120 ms between an SLPOUT and the next SLPIN and between an
//! SLPIN and the next SLPOUT; both waits are kept here, so a quick off-on-off cannot break them.
//!
//! The order of the init steps follows mipidsi's ST7789 model (mipidsi 0.10, MIT licence:
//! software reset, sleep out, pixel format, address order, inversion, normal mode, display on);
//! the panel's power and gamma values are LilyGo's 2024 ones (as in ZephCore's `t_deck` board).
//! The panel has no reset line, so the reset is the SWRESET command.

use embassy_time::{Duration, Instant, Timer};
use esp_hal::dma::DmaTxBuf;

use crate::chip::shared_spi::{DisplaySpi, Window};

/// Panel width in the landscape orientation.
pub const WIDTH: u16 = 320;
/// Panel height in the landscape orientation.
pub const HEIGHT: u16 = 240;

const SWRESET: u8 = 0x01;
const SLPIN: u8 = 0x10;
const SLPOUT: u8 = 0x11;
const DISPOFF: u8 = 0x28;
const NORON: u8 = 0x13;
const INVON: u8 = 0x21;
const DISPON: u8 = 0x29;
const MADCTL: u8 = 0x36;
const COLMOD: u8 = 0x3A;
const PORCTRL: u8 = 0xB2;
const GCTRL: u8 = 0xB7;
const VCOMS: u8 = 0xBB;
const LCMCTRL: u8 = 0xC0;
const VDVVRHEN: u8 = 0xC2;
const VRHS: u8 = 0xC3;
const VDVSET: u8 = 0xC4;
const PWCTRL1: u8 = 0xD0;
const PVGAMCTRL: u8 = 0xE0;
const NVGAMCTRL: u8 = 0xE1;

/// MADCTL for landscape with the keyboard below the screen: row/column exchange (MV) and column
/// address order (MX), RGB order.
pub const MADCTL_LANDSCAPE: u8 = 0x60;
/// COLMOD: 16 bits per pixel (RGB565) on both the RGB and the control interface.
const COLMOD_RGB565: u8 = 0x55;

/// One init step: command, parameters, delay after it in milliseconds.
type Step = (u8, &'static [u8], u64);

/// The init sequence after SWRESET.
const INIT: &[Step] = &[
    (SLPOUT, &[], 120),
    (COLMOD, &[COLMOD_RGB565], 0),
    (MADCTL, &[MADCTL_LANDSCAPE], 0),
    (PORCTRL, &[0x0C, 0x0C, 0x00, 0x33, 0x33], 0),
    (GCTRL, &[0x75], 0),
    (VCOMS, &[0x1A], 0),
    (LCMCTRL, &[0x2C], 0),
    (VDVVRHEN, &[0x01], 0),
    (VRHS, &[0x13], 0),
    (VDVSET, &[0x20], 0),
    (PWCTRL1, &[0xA4, 0xA1], 0),
    (
        PVGAMCTRL,
        &[
            0xD0, 0x0D, 0x14, 0x0D, 0x0D, 0x09, 0x38, 0x44, 0x4E, 0x3A, 0x17, 0x18, 0x2F, 0x30,
        ],
        0,
    ),
    (
        NVGAMCTRL,
        &[
            0xD0, 0x09, 0x0F, 0x08, 0x07, 0x14, 0x37, 0x44, 0x4D, 0x38, 0x15, 0x16, 0x2C, 0x3E,
        ],
        0,
    ),
    (INVON, &[], 0),
    (NORON, &[], 10),
    (DISPON, &[], 10),
];

/// The least time between SLPOUT and the next SLPIN, and between SLPIN and the next SLPOUT.
const SLEEP_TOGGLE_MS: u64 = 120;
/// The wait after SLPOUT (or SLPIN) before the next command.
const SLEEP_CMD_MS: u64 = 5;

/// The ST7789 on its bus.
#[derive(Debug)]
pub struct St7789 {
    spi: DisplaySpi,
    /// When the last SLPIN or SLPOUT went out.
    toggled: Option<Instant>,
    /// In sleep (after [`St7789::sleep`], until [`St7789::wake`]).
    asleep: bool,
}

impl St7789 {
    /// The panel on `spi`; nothing is sent until [`St7789::init`].
    pub fn new(spi: DisplaySpi) -> Self {
        Self {
            spi,
            toggled: None,
            asleep: false,
        }
    }

    /// Waits until [`SLEEP_TOGGLE_MS`] have passed since the last SLPIN or SLPOUT.
    async fn toggle_gap(&self) {
        if let Some(t) = self.toggled {
            Timer::at(t + Duration::from_millis(SLEEP_TOGGLE_MS)).await;
        }
    }

    /// Whether the panel is in sleep.
    pub fn is_asleep(&self) -> bool {
        self.asleep
    }

    /// Turns the panel fully off: DISPOFF, then SLPIN. Call with the backlight already off. Does
    /// nothing when it is asleep already.
    ///
    /// # Errors
    ///
    /// The SPI error of the command that failed (the panel may then still be on).
    pub async fn sleep(&mut self) -> Result<(), esp_hal::spi::Error> {
        if self.asleep {
            return Ok(());
        }
        self.spi.command(DISPOFF, &[]).await?;
        self.toggle_gap().await;
        self.spi.command(SLPIN, &[]).await?;
        self.toggled = Some(Instant::now());
        self.asleep = true;
        Timer::after_millis(SLEEP_CMD_MS).await;
        Ok(())
    }

    /// Takes the panel out of sleep (SLPOUT) with the display still off: write a new frame, then
    /// [`St7789::display_on`]. Does nothing when it is awake.
    ///
    /// # Errors
    ///
    /// The SPI error of SLPOUT.
    pub async fn wake(&mut self) -> Result<(), esp_hal::spi::Error> {
        if !self.asleep {
            return Ok(());
        }
        self.toggle_gap().await;
        self.spi.command(SLPOUT, &[]).await?;
        self.toggled = Some(Instant::now());
        self.asleep = false;
        Timer::after_millis(SLEEP_CMD_MS).await;
        Ok(())
    }

    /// Shows the frame memory (DISPON).
    ///
    /// # Errors
    ///
    /// The SPI error of DISPON.
    pub async fn display_on(&mut self) -> Result<(), esp_hal::spi::Error> {
        self.spi.command(DISPON, &[]).await
    }

    /// Resets the panel (SWRESET) and runs the init sequence. The panel then shows whatever its
    /// memory holds: draw before turning the backlight on.
    ///
    /// # Errors
    ///
    /// The SPI error of the first command that failed.
    pub async fn init(&mut self) -> Result<(), esp_hal::spi::Error> {
        self.spi.command(SWRESET, &[]).await?;
        Timer::after_millis(150).await;
        for &(cmd, params, delay_ms) in INIT {
            self.spi.command(cmd, params).await?;
            if cmd == SLPOUT {
                self.toggled = Some(Instant::now());
            }
            if delay_ms > 0 {
                Timer::after_millis(delay_ms).await;
            }
        }
        self.asleep = false;
        Ok(())
    }

    /// Starts sending `buf` (already rendered, RGB565 big-endian, `area.pixels() * 2` bytes) to
    /// `area` by DMA (see [`DisplaySpi::start_window`]).
    ///
    /// # Errors
    ///
    /// The SPI error; the buffer is then still in `buf`.
    pub async fn start_window(
        &mut self,
        area: Window,
        buf: &mut Option<DmaTxBuf>,
    ) -> Result<(), esp_hal::spi::Error> {
        self.spi.start_window(area, buf).await
    }

    /// Waits for the strip that is being sent and returns its buffer (see
    /// [`DisplaySpi::finish_window`]).
    pub async fn finish_window(&mut self) -> Option<DmaTxBuf> {
        self.spi.finish_window().await
    }
}
