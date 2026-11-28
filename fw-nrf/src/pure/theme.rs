//! The T1's colour theme: a 16 entry RGB565 palette and the colour indices the UI draws with.
//!
//! The values are ZephCore's `ui_pages.c` palette (`UI_COLOR_*`), which it uses on its colour
//! TFT boards. A colour is an index into [`PALETTE`], so the frame buffer's per-tile attribute
//! (foreground and background) is one byte.

/// A palette index (0..=15).
pub type Color = u8;

/// Background.
pub const BLACK: Color = 0;
/// Values and body text (`UI_COLOR_VALUE`).
pub const WHITE: Color = 1;
/// Titles and the node name, a soft white (`UI_COLOR_TITLE`); also the dim / disabled colour,
/// which on a small TFT must stay light or the gamma crushes it to black (`UI_COLOR_DIM`).
pub const DIM: Color = 2;
/// Good and active states (`UI_COLOR_OK`, `UI_COLOR_ACTIVE`).
pub const OK: Color = 3;
/// Needs attention (`UI_COLOR_WARN`).
pub const WARN: Color = 4;
/// Errors and low battery (`UI_COLOR_ERROR`).
pub const ERROR: Color = 5;
/// Transmit (`UI_COLOR_TX`).
pub const TX: Color = 6;
/// Highlights with no state (the pairing code).
pub const INFO: Color = 7;
/// Separators (`UI_COLOR_FAINT`).
pub const FAINT: Color = 8;

/// The palette, RGB565. Unused entries are white.
pub const PALETTE: [u16; 16] = [
    0x0000, 0xFFFF, 0xEF7D, 0x07E0, 0xFFA0, 0xF800, 0xFD20, 0x07FF, 0x4208, 0xFFFF, 0xFFFF, 0xFFFF,
    0xFFFF, 0xFFFF, 0xFFFF, 0xFFFF,
];

/// Colour for a battery percentage: red at 15 % or less, amber at 30 % or less, else green
/// (ZephCore's thresholds).
pub const fn battery(pct: u8) -> Color {
    if pct <= 15 {
        ERROR
    } else if pct <= 30 {
        WARN
    } else {
        OK
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_thresholds_match_zephcore() {
        assert_eq!(battery(0), ERROR);
        assert_eq!(battery(15), ERROR);
        assert_eq!(battery(16), WARN);
        assert_eq!(battery(30), WARN);
        assert_eq!(battery(31), OK);
        assert_eq!(battery(100), OK);
    }

    #[test]
    fn palette_has_black_first_and_distinct_theme_colours() {
        assert_eq!(PALETTE[usize::from(BLACK)], 0);
        let theme = [WHITE, DIM, OK, WARN, ERROR, TX, INFO, FAINT];
        for (i, a) in theme.iter().enumerate() {
            for b in &theme[i + 1..] {
                assert_ne!(PALETTE[usize::from(*a)], PALETTE[usize::from(*b)]);
            }
        }
    }
}
