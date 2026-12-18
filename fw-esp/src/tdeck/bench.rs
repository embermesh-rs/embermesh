//! The bench builds' display check (the verbose build, `ui-stress`): colour bars, UI swatches and
//! labelled orientation marks, drawn in DMA strips, then the redraw timings at 40 MHz logged at
//! INFO (a full frame, a 320x40 band and a 40x16 patch). The UI takes the panel over afterwards.
//!
//! Reading the picture: the words `TOP LEFT` and `TOP RIGHT` sit in the top corners when the
//! keyboard is below the screen; the bars from the left are white, yellow, cyan, green, magenta,
//! red, blue and black, each labelled with its initial (`K` for black); a one-pixel white frame
//! runs round the edge (a missing side means a window offset).

use em_ui::theme::rgb;
use embassy_time::{Instant, Timer};
use embedded_graphics_core::pixelcolor::IntoStorage;
use embedded_graphics_core::pixelcolor::Rgb565;
use esp_hal::dma::DmaTxBuf;
use log::info;

use super::st7789::{HEIGHT, St7789, WIDTH};
use crate::chip::shared_spi::{STRIP_PIXELS, Window};

/// The whole panel.
pub const SCREEN: Window = Window {
    x: 0,
    y: 0,
    w: WIDTH,
    h: HEIGHT,
};

// RGB565 colours.
const WHITE: u16 = 0xFFFF;
const YELLOW: u16 = 0xFFE0;
const CYAN: u16 = 0x07FF;
const GREEN: u16 = 0x07E0;
const MAGENTA: u16 = 0xF81F;
const RED: u16 = 0xF800;
const BLUE: u16 = 0x001F;
const BLACK: u16 = 0x0000;

/// The bars from the left, with their labels and the label colour.
const BARS: [(u16, u8, u16); 8] = [
    (WHITE, b'W', BLACK),
    (YELLOW, b'Y', BLACK),
    (CYAN, b'C', BLACK),
    (GREEN, b'G', BLACK),
    (MAGENTA, b'M', BLACK),
    (RED, b'R', WHITE),
    (BLUE, b'B', WHITE),
    (BLACK, b'K', WHITE),
];
/// Bar width: eight bars across the panel.
const BAR_W: u16 = WIDTH / 8;
/// The bars run between the label band and the swatches.
const BARS_TOP: u16 = 40;
const RAMP_TOP: u16 = 200;

/// Label glyphs are 3x5 cells scaled by this.
const SCALE: u16 = 3;
/// Horizontal advance of one glyph.
const ADVANCE: u16 = 4 * SCALE;

/// A 3x5 glyph, one row per byte, bit 2 the left column. Unknown characters are a box.
fn glyph(c: u8) -> [u8; 5] {
    match c {
        b'B' => [0b110, 0b101, 0b110, 0b101, 0b110],
        b'C' => [0b011, 0b100, 0b100, 0b100, 0b011],
        b'E' => [0b111, 0b100, 0b110, 0b100, 0b111],
        b'F' => [0b111, 0b100, 0b110, 0b100, 0b100],
        b'G' => [0b011, 0b100, 0b101, 0b101, 0b011],
        b'H' => [0b101, 0b101, 0b111, 0b101, 0b101],
        b'I' => [0b111, 0b010, 0b010, 0b010, 0b111],
        b'K' => [0b101, 0b101, 0b110, 0b101, 0b101],
        b'L' => [0b100, 0b100, 0b100, 0b100, 0b111],
        b'M' => [0b101, 0b111, 0b111, 0b101, 0b101],
        b'O' => [0b010, 0b101, 0b101, 0b101, 0b010],
        b'P' => [0b110, 0b101, 0b110, 0b100, 0b100],
        b'R' => [0b110, 0b101, 0b110, 0b101, 0b101],
        b'T' => [0b111, 0b010, 0b010, 0b010, 0b010],
        b'W' => [0b101, 0b101, 0b111, 0b111, 0b101],
        b'Y' => [0b101, 0b101, 0b010, 0b010, 0b010],
        b' ' => [0; 5],
        _ => [0b111, 0b101, 0b101, 0b101, 0b111],
    }
}

/// Whether pixel `(x, y)` is lit in `text` drawn with its top-left corner at `(x0, y0)`.
fn text_lit(x: u16, y: u16, x0: u16, y0: u16, text: &[u8]) -> bool {
    if x < x0 || y < y0 {
        return false;
    }
    let (dx, dy) = (x - x0, y - y0);
    let (col, row) = (dx / ADVANCE, dy / SCALE);
    let Some(&c) = text.get(usize::from(col)) else {
        return false;
    };
    let gx = (dx % ADVANCE) / SCALE;
    if row >= 5 || gx >= 3 {
        return false;
    }
    glyph(c)[usize::from(row)] & (0b100 >> gx) != 0
}

const TOP_LEFT: &[u8] = b"TOP LEFT";
const TOP_RIGHT: &[u8] = b"TOP RIGHT";
/// The labels' top row and the right label's left edge.
const LABEL_Y: u16 = 12;
const TOP_RIGHT_X: u16 = WIDTH - 6 - TOP_RIGHT.len() as u16 * ADVANCE;
/// The bar labels' top row.
const BAR_LABEL_Y: u16 = 176;

/// The test picture's colour at `(x, y)`.
fn pattern(x: u16, y: u16) -> u16 {
    if x == 0 || y == 0 || x == WIDTH - 1 || y == HEIGHT - 1 {
        return WHITE;
    }
    if y < BARS_TOP {
        let lit =
            text_lit(x, y, 6, LABEL_Y, TOP_LEFT) || text_lit(x, y, TOP_RIGHT_X, LABEL_Y, TOP_RIGHT);
        return if lit { WHITE } else { BLACK };
    }
    if y < RAMP_TOP {
        let (bg, label, fg) = BARS[usize::from(x / BAR_W).min(BARS.len() - 1)];
        let label_x = (x / BAR_W) * BAR_W + (BAR_W - 3 * SCALE) / 2;
        return if text_lit(x, y, label_x, BAR_LABEL_Y, &[label]) {
            fg
        } else {
            bg
        };
    }
    // The bottom band: the UI's own colours next to pure black and white, through em-ui's
    // conversion, to check the colours of the UI path on the panel.
    let i = usize::from(x / (WIDTH / SWATCHES.len() as u16)).min(SWATCHES.len() - 1);
    SWATCHES[i].into_storage()
}

/// The swatches from the left: black, the UI's background, surface and text, the Chats accent,
/// and white.
const SWATCHES: [Rgb565; 6] = [
    rgb(0x00, 0x00, 0x00),
    em_ui::theme::BG,
    em_ui::theme::SURFACE,
    em_ui::theme::TEXT,
    em_ui::theme::CHATS,
    rgb(0xFF, 0xFF, 0xFF),
];

/// How long the bench builds keep the test picture before the UI takes over (to photograph it).
const HOLD_MS: u64 = 20_000;

/// The dark check: the left half pure black, the right half the UI's background, nothing bright,
/// so a camera that lifts dark scenes lifts both halves alike.
fn dark_pattern(x: u16, _y: u16) -> u16 {
    if x < WIDTH / 2 {
        0
    } else {
        em_ui::theme::BG.into_storage()
    }
}

/// Renders `area` of the picture `pat` into `out` (RGB565 big-endian, row-major).
fn render_with(area: Window, out: &mut [u8], pat: fn(u16, u16) -> u16) {
    let mut px = out.chunks_exact_mut(2);
    for y in area.y..area.y + area.h {
        for x in area.x..area.x + area.w {
            if let Some(p) = px.next() {
                p.copy_from_slice(&pat(x, y).to_be_bytes());
            }
        }
    }
}

/// The strips of `area`: its full width, as many rows as fit [`STRIP_PIXELS`] (at least one).
fn strips(area: Window) -> impl Iterator<Item = Window> {
    let rows = (STRIP_PIXELS / usize::from(area.w.max(1))).max(1);
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    (area.y..area.y + area.h)
        .step_by(usize::from(rows))
        .map(move |y| Window {
            x: area.x,
            y,
            w: area.w,
            h: rows.min(area.y + area.h - y),
        })
}

/// Draws `area` of the picture `pat` strip by strip, each rendered with the bus free and then
/// sent, as the UI does. Returns the buffer and the number of strips that failed to send.
async fn draw(
    lcd: &mut St7789,
    mut buf: DmaTxBuf,
    area: Window,
    pat: fn(u16, u16) -> u16,
) -> (DmaTxBuf, u32) {
    let mut failed = 0;
    for s in strips(area) {
        render_with(s, buf.as_mut_slice(), pat);
        let (sent, result) = lcd.write_window(s, buf).await;
        buf = sent;
        if result.is_err() {
            failed += 1;
        }
        // Let the other tasks run between strips (the bus is free here).
        embassy_futures::yield_now().await;
    }
    (buf, failed)
}

/// Redraw time of `area`, `runs` times: (mean, min, max) in microseconds, and the failed strips.
async fn time_redraw(
    lcd: &mut St7789,
    mut buf: DmaTxBuf,
    area: Window,
    runs: u32,
) -> (DmaTxBuf, (u64, u64, u64), u32) {
    let (mut sum, mut min, mut max, mut failed) = (0u64, u64::MAX, 0u64, 0u32);
    for _ in 0..runs {
        let t0 = Instant::now();
        let (b, f) = draw(lcd, buf, area, pattern).await;
        let us = t0.elapsed().as_micros();
        buf = b;
        failed += f;
        sum += us;
        min = min.min(us);
        max = max.max(us);
    }
    (buf, (sum / u64::from(runs.max(1)), min, max), failed)
}

/// Draws the test picture (the backlight must already be on to see it), logs the redraw timings,
/// holds the picture, then shows the dark check. Takes the strip buffer and hands it back.
pub async fn run(lcd: &mut St7789, buf: DmaTxBuf) -> DmaTxBuf {
    let t0 = Instant::now();
    let (buf, failed) = draw(lcd, buf, SCREEN, pattern).await;
    info!(
        "display: test picture drawn in {} us ({failed} strips failed)",
        t0.elapsed().as_micros()
    );
    let (buf, full, f1) = time_redraw(lcd, buf, SCREEN, 5).await;
    let band = Window {
        x: 0,
        y: RAMP_TOP,
        w: WIDTH,
        h: 40,
    };
    let (buf, strip, f2) = time_redraw(lcd, buf, band, 20).await;
    let patch = Window {
        x: 140,
        y: 112,
        w: 40,
        h: 16,
    };
    let (buf, partial, f3) = time_redraw(lcd, buf, patch, 50).await;
    info!(
        "display: redraw at 40 MHz, mean/min/max us: full 320x240 {}/{}/{}, band 320x40 {}/{}/{}, patch 40x16 {}/{}/{} ({} strips failed)",
        full.0,
        full.1,
        full.2,
        strip.0,
        strip.1,
        strip.2,
        partial.0,
        partial.1,
        partial.2,
        f1 + f2 + f3
    );
    info!("display: holding the test picture for {HOLD_MS} ms");
    Timer::after_millis(HOLD_MS).await;
    let (buf, _) = draw(lcd, buf, SCREEN, dark_pattern).await;
    info!("display: dark check (left black, right the UI background) for {HOLD_MS} ms");
    Timer::after_millis(HOLD_MS).await;
    buf
}
