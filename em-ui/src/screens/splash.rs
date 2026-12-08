//! The boot splash of the COARSE UI: the EmberMesh flame and wordmark with the firmware version,
//! centred on the background, from the first frame until the node is ready (see
//! [`crate::app::SPLASH_MIN_MS`] and [`crate::app::SPLASH_MAX_MS`]).

use crate::geom::Rect;
use crate::logo;
use crate::model::NodeStatus;
use crate::paint::Paint;
use crate::text::Face;
use crate::theme::{BG, TEXT2};
use crate::widgets;

/// Top of the icon.
const ICON_Y: i32 = 40;
/// Gap between the icon and the wordmark.
const GAP: i32 = 14;
/// Band of the version line.
pub const VERSION: Rect = Rect::new(0, 178, 320, 20);

/// Paints the splash over the whole screen. `status` gives the version once the node has
/// reported it.
pub fn paint(p: &mut Paint<'_, '_>, status: Option<&NodeStatus>) {
    let (icon, word) = (logo::icon(), logo::wordmark());
    let version = status.map(|s| crate::format::fmt!(32, "v{}", s.firmware));
    p.cell(
        Rect::SCREEN,
        |h| {
            h.u8(9).str(version.as_deref().unwrap_or(""));
        },
        |c| {
            c.fill_rect(Rect::SCREEN, BG);
            let ix = (320 - icon.width() as i32) / 2;
            icon.draw(c, ix, ICON_Y);
            let wy = ICON_Y + icon.height() as i32 + GAP;
            word.draw(c, (320 - word.width() as i32) / 2, wy);
            if let Some(v) = &version {
                widgets::label_center(c, Face::Body, VERSION, v, TEXT2);
            }
        },
    );
}
