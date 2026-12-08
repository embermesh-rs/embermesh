//! Palette and layout constants (see the screen spec: 4 px grid, 8 px side margin, 36 px rows).

use embedded_graphics_core::pixelcolor::Rgb565;

use crate::geom::Rect;

/// 8-bit RGB to RGB565 (truncating, as the panel's own conversion does).
pub const fn rgb(r: u8, g: u8, b: u8) -> Rgb565 {
    Rgb565::new(r >> 3, g >> 2, b >> 3)
}

/// Background #10141A.
pub const BG: Rgb565 = rgb(0x10, 0x14, 0x1A);
/// Surface #1B222B.
pub const SURFACE: Rgb565 = rgb(0x1B, 0x22, 0x2B);
/// Focus fill #26313D.
pub const FOCUS: Rgb565 = rgb(0x26, 0x31, 0x3D);
/// Text #F2F5F8.
pub const TEXT: Rgb565 = rgb(0xF2, 0xF5, 0xF8);
/// Secondary text #A9B4C0.
pub const TEXT2: Rgb565 = rgb(0xA9, 0xB4, 0xC0);
/// Dimmed text for disabled things.
pub const DIM: Rgb565 = rgb(0x6C, 0x78, 0x85);
/// Home accent #5EB1FF.
pub const HOME: Rgb565 = rgb(0x5E, 0xB1, 0xFF);
/// Chats accent #FF6FD8.
pub const CHATS: Rgb565 = rgb(0xFF, 0x6F, 0xD8);
/// Contacts accent #FFC247.
pub const CONTACTS: Rgb565 = rgb(0xFF, 0xC2, 0x47);
/// Channels accent #5EE08A.
pub const CHANNELS: Rgb565 = rgb(0x5E, 0xE0, 0x8A);
/// Info accent #B6A4FF.
pub const INFO: Rgb565 = rgb(0xB6, 0xA4, 0xFF);
/// Error #FF6B6B.
pub const ERROR: Rgb565 = rgb(0xFF, 0x6B, 0x6B);

/// Status bar band.
pub const STATUS: Rect = Rect::new(0, 0, 320, 20);
/// Tab strip (or the chat header) band.
pub const TABS: Rect = Rect::new(0, 20, 320, 24);
/// Content area between the tab strip and the hint bar: five 36 px rows.
pub const CONTENT: Rect = Rect::new(0, 44, 320, 180);
/// Hint bar band.
pub const HINT: Rect = Rect::new(0, 224, 320, 16);
/// Width of one tab in the strip.
pub const TAB_W: u16 = 64;
/// How far a tab or header touch target grows up into the status bar (the drawn strip is only
/// 24 px tall, under the 28 px minimum).
pub const TAB_HIT_GROW: u16 = 4;
/// Touch target of the tab strip (and of the chat header): the strip grown into the status bar.
pub const TABS_HIT: Rect = Rect::new(0, TABS.y - TAB_HIT_GROW, 320, TABS.h + TAB_HIT_GROW);
/// Height of a list row.
pub const ROW_H: u16 = 36;
/// Rows visible in a list.
pub const ROWS: usize = 5;
/// Side margin.
pub const MARGIN: i32 = 8;

#[cfg(test)]
mod tests {
    use embedded_graphics_core::pixelcolor::RgbColor;
    use embedded_graphics_core::prelude::IntoStorage;

    use super::*;

    #[test]
    fn palette_matches_the_spec_values() {
        // The spec's hand-computed RGB565 values, spot-checked against the conversion.
        assert_eq!(BG.into_storage(), 0x10A3);
        assert_eq!(SURFACE.into_storage(), 0x1905);
        assert_eq!(FOCUS.into_storage(), 0x2187);
        assert_eq!(HOME.into_storage(), 0x5D9F);
        assert_eq!(CHATS.into_storage(), 0xFB7B);
        assert_eq!(CHANNELS.into_storage(), 0x5F11);
        // The spec lists 0xFB6D for the error colour, which is a slip: #FF6B6B truncates to 31/26/13.
        assert_eq!(ERROR.into_storage(), 0xFB4D);
        assert_eq!(TEXT.into_storage(), 0xF7BF);
        assert_eq!(TEXT2.into_storage(), 0xADB8);
        assert_eq!(CONTACTS.into_storage(), 0xFE08);
        assert_eq!(INFO.into_storage(), 0xB53F);
        assert_eq!(TEXT.r(), 0x1E);
    }
}
