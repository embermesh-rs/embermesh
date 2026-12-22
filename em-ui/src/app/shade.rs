//! The quick settings shade: a panel that draws over the top of the current screen, like the
//! notification shade of a phone.
//!
//! It holds a status line (battery, time, Bluetooth), a row of tiles (Bluetooth, GPS and a
//! flood advert, each only when the node offers it) and a brightness slider. The tiles use the
//! generic settings ([`SettingId::Bluetooth`], [`SettingId::Gps`]); the slider previews the
//! backlight while it moves and saves with Enter (or when the finger lifts), and the preview
//! goes back to the saved brightness when the shade closes without saving.
//!
//! Open it with Q wherever no text is being typed, or with a swipe down from the status bar.
//! Close it with Q, Backspace, a swipe up, or a tap below the panel. While it is open every
//! input goes to it (a confirm sheet it opens takes the input first).
//!
//! The panel is a few cells over the screen beneath. Closing it removes those cells, so only the
//! panel's own area is repainted.

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::Vec as HVec;

use crate::format::fmt;
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::model::{BatterySource, SettingId, SettingKind, SettingValue, UiNode};
use crate::paint::Paint;
use crate::screens::edit::Change;
use crate::screens::overlay::Sheet;
use crate::screens::radio;
use crate::screens::settings;
use crate::text::Face;
use crate::theme::{BG, CHANNELS, CONTACTS, DIM, FOCUS, HOME, STATUS, SURFACE, TEXT, TEXT2};
use crate::widgets::{self, rect};

use super::{Screen, Section, Ui};

/// The panel; a touch below it closes the shade.
pub const PANEL: Rect = Rect::new(0, 0, 320, 152);
/// Height of the panel while it carries the firmware row.
pub const PANEL_FW_H: u16 = 180;
/// The firmware row, shown while an update runs or waits.
pub const FW_ROW: Rect = Rect::new(8, 132, 304, 28);
/// The brightness row.
pub const SLIDER: Rect = Rect::new(8, 88, 304, 40);
/// The track inside the brightness row.
pub const TRACK: Rect = Rect::new(108, 102, 152, 12);
/// Most tiles.
const MAX_TILES: usize = 3;
/// A swipe must travel this far, in pixels, to open or close the shade.
pub const SWIPE_PX: i32 = 24;

/// A tile of the shade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    /// Bluetooth on or off.
    Ble,
    /// The GPS receiver on or off.
    Gps,
    /// A flood advert, after a confirm.
    Advert,
}

/// What has the keyboard focus in the shade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    /// Tile `i`.
    Tile(usize),
    /// The brightness row.
    Slider,
    /// The firmware row.
    Fw,
}

/// The open shade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shade {
    /// The focused element.
    pub focus: Focus,
    /// The last focused tile, where the focus returns from the slider.
    tile: usize,
    /// The brightness the slider shows (lit on the panel while it differs from the saved one).
    pub level: u8,
}

/// Where tile `i` is.
pub fn tile_rect(i: usize) -> Rect {
    rect(8 + i as i32 * 104, 28, 96, 52)
}

/// The panel, taller by the firmware row while one shows.
pub fn panel(fw: bool) -> Rect {
    if fw {
        Rect::new(0, 0, 320, PANEL_FW_H)
    } else {
        PANEL
    }
}

/// What a touch at (`x`, `y`) lands on while the shade is open.
pub(crate) fn hit(items: usize, slider: bool, fw: bool, x: u16, y: u16) -> super::touch::Target {
    use super::touch::Target;
    let (xi, yi) = (i32::from(x), i32::from(y));
    if !panel(fw).contains(xi, yi) {
        return Target::ShadeOutside;
    }
    if fw && FW_ROW.contains(xi, yi) {
        return Target::ShadeFw;
    }
    if slider && SLIDER.contains(xi, yi) {
        return Target::ShadeSlider;
    }
    (0..items)
        .find(|&i| tile_rect(i).contains(xi, yi))
        .map_or(Target::Inert, Target::ShadeTile)
}

impl Ui {
    /// True while the quick settings shade is open.
    pub fn shade_open(&self) -> bool {
        self.shade.is_some()
    }

    /// The tiles the node offers now.
    pub(crate) fn shade_items(&self) -> HVec<Item, MAX_TILES> {
        let mut v = HVec::new();
        let has = |id| settings::state(&self.settings_states, id).is_some_and(|s| s.desc.supported);
        if self.status.is_some() && has(SettingId::Bluetooth) {
            let _ = v.push(Item::Ble);
        }
        if has(SettingId::Gps) {
            let _ = v.push(Item::Gps);
        }
        if self.status.as_ref().is_some_and(radio::advert_available) {
            let _ = v.push(Item::Advert);
        }
        v
    }

    /// The slider's lowest, highest and step, when the node offers a brightness setting.
    pub(crate) fn shade_range(&self) -> Option<(i32, i32, i32)> {
        let st = settings::state(&self.settings_states, SettingId::Brightness)?;
        match st.desc.kind {
            SettingKind::Int(s) if st.desc.supported => Some((s.min, s.max, s.step.max(1))),
            _ => None,
        }
    }

    /// Test hook: what has the focus in the open shade.
    #[cfg(test)]
    pub(crate) fn shade_focus(&self) -> Focus {
        self.shade.map_or(Focus::Slider, |s| s.focus)
    }

    /// Opens the shade, unless something holds the screen.
    #[inline(never)]
    pub(super) fn open_shade(&mut self) {
        if self.shade.is_some()
            || self.splash
            || !self.screen_on
            || self.sheet.is_some()
            || self.fw.sheet.is_some()
            || self.pass.active
            || self.edit.is_some()
        {
            return;
        }
        let focus = if self.shade_items().is_empty() {
            Focus::Slider
        } else {
            Focus::Tile(0)
        };
        self.shade = Some(Shade {
            focus,
            tile: 0,
            level: self.display.brightness_pct,
        });
        self.hold = None;
    }

    /// Closes the shade. An unsaved brightness goes back at the next preview sync.
    pub(super) fn close_shade(&mut self) {
        self.shade = None;
    }

    /// Whether a Q key opens the shade now: not while text is being typed (a chat, a quick
    /// reply, an editor, a list's filter, a reply started from the strip) or a sheet is up.
    #[inline(never)]
    pub(super) fn shade_key_ok(&self) -> bool {
        self.shade.is_none()
            && !self.splash
            && self.sheet.is_none()
            && self.fw.sheet.is_none()
            && !self.pass.active
            && self.chat.is_none()
            && self.quick.is_none()
            && self.edit.is_none()
            && match self.screen {
                Screen::Home => matches!(self.home_focus, super::HomeFocus::Tile(_)),
                Screen::Section(s) => !s.is_list() || s == Section::Storage,
            }
    }

    /// One key or trackball event while the shade is open.
    #[inline(never)]
    pub(super) fn shade_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let Some(mut sh) = self.shade else {
            return;
        };
        let n = self.shade_items().len();
        let range = self.shade_range();
        let fw = self.fw_shade_row().is_some();
        match ev {
            InputEvent::Key(Key::Char(b'q' | b'Q') | Key::Backspace | Key::Other(0x1B)) => {
                self.close_shade();
                return;
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => {
                match sh.focus {
                    Focus::Tile(i) => self.shade_activate(i, node),
                    Focus::Slider => self.shade_commit(node),
                    Focus::Fw => self.shade_fw(),
                }
                return;
            }
            InputEvent::Ball { dx, dy } => match sh.focus {
                Focus::Tile(i) if dx != 0 => {
                    let j = i.saturating_add_signed(dx.signum().into()).min(n - 1);
                    sh.focus = Focus::Tile(j);
                }
                Focus::Tile(i) if dy > 0 && range.is_some() => {
                    sh.tile = i;
                    sh.focus = Focus::Slider;
                }
                Focus::Tile(i) if dy > 0 && fw => {
                    sh.tile = i;
                    sh.focus = Focus::Fw;
                }
                Focus::Slider if dy > 0 && fw => sh.focus = Focus::Fw,
                Focus::Fw if dy < 0 && range.is_some() => sh.focus = Focus::Slider,
                Focus::Fw if dy < 0 && n > 0 => sh.focus = Focus::Tile(sh.tile.min(n - 1)),
                Focus::Slider if dx != 0 => {
                    if let Some((lo, hi, step)) = range {
                        let v = i32::from(sh.level) + i32::from(dx.signum()) * step;
                        sh.level = v.max(lo).min(hi) as u8; // 10..=100
                    }
                }
                Focus::Slider if dy < 0 && n > 0 => sh.focus = Focus::Tile(sh.tile.min(n - 1)),
                _ => {}
            },
            _ => {}
        }
        self.shade = Some(sh);
    }

    /// Does what tile `i` says.
    #[inline(never)]
    pub(super) fn shade_activate(&mut self, i: usize, node: &mut dyn UiNode) {
        let Some(&item) = self.shade_items().get(i) else {
            return;
        };
        if let Some(Shade { focus, .. }) = self.shade.as_mut() {
            *focus = Focus::Tile(i);
        }
        match item {
            Item::Ble => {
                let Some(ble) = self.status.as_ref().map(|s| s.ble) else {
                    return;
                };
                let (id, value) = (SettingId::Bluetooth, SettingValue::Bool(!ble.enabled));
                if ble.enabled && ble.connected {
                    // Switching off drops the phone: ask first.
                    let change = Change::BleOff;
                    self.sheet = Some(Sheet::Confirm {
                        sel: change.default_sel(),
                        change,
                    });
                } else {
                    match self.check(node, id, &value) {
                        Ok(()) => self.submit(node, id, value),
                        Err(e) => self.show_refusal(id, &e),
                    }
                }
            }
            Item::Gps => {
                let on = matches!(
                    settings::state(&self.settings_states, SettingId::Gps).map(|s| &s.value),
                    Some(SettingValue::Bool(true))
                );
                self.propose(node, SettingId::Gps, SettingValue::Bool(!on));
            }
            Item::Advert => {
                // A flood advert transmits: always asked.
                let change = Change::Advert;
                self.sheet = Some(Sheet::Confirm {
                    sel: change.default_sel(),
                    change,
                });
            }
        }
    }

    /// The firmware row: progress opens the update page, a waiting image opens its sheet.
    #[inline(never)]
    pub(super) fn shade_fw(&mut self) {
        let Some(row) = self.fw_shade_row() else {
            return;
        };
        self.close_shade();
        match row {
            super::fw::ShadeRow::Progress(_) => self.open_firmware(),
            super::fw::ShadeRow::Confirm => self.fw_review(),
        }
    }

    /// Saves the brightness the slider shows, when it differs from the saved one.
    #[inline(never)]
    pub(super) fn shade_commit(&mut self, node: &mut dyn UiNode) {
        let Some(sh) = self.shade else {
            return;
        };
        if sh.level != self.display.brightness_pct {
            self.propose(
                node,
                SettingId::Brightness,
                SettingValue::Int(i32::from(sh.level)),
            );
        }
    }

    /// Puts the slider where a touch at column `x` is, and focuses it.
    #[inline(never)]
    pub(super) fn shade_set_x(&mut self, x: i32) {
        let Some((lo, hi, step)) = self.shade_range() else {
            return;
        };
        let w = i32::from(TRACK.w);
        let steps = (hi - lo) / step + 1;
        let idx = (x - i32::from(TRACK.x)).max(0).min(w - 1) * steps / w;
        if let Some(sh) = self.shade.as_mut() {
            sh.level = (lo + idx * step).min(hi) as u8; // 10..=100
            sh.focus = Focus::Slider;
        }
    }

    /// The brightness to light the panel at while the shade shows an unsaved one.
    #[inline(never)]
    pub(super) fn shade_preview(&self) -> Option<u8> {
        self.shade
            .map(|s| s.level)
            .filter(|&l| l != self.display.brightness_pct)
    }

    /// Paints the shade over the screen: one cell for the panel with its status line and hint,
    /// one per tile and one for the brightness row.
    #[inline(never)]
    pub(super) fn paint_shade(&self, p: &mut Paint<'_, '_>) {
        let Some(sh) = self.shade else {
            return;
        };
        let items = self.shade_items();
        let range = self.shade_range();
        let slider = sh.focus == Focus::Slider;
        let s = self.status.as_ref();
        let batt = match s.and_then(|s| s.battery) {
            Some(b) if b.source == BatterySource::External => fmt!(24, "Battery USB"),
            Some(b) if b.source == BatterySource::Cell => fmt!(24, "Battery {}%", b.percent),
            _ => fmt!(24, "Battery --"),
        };
        let clock = self.clock_text();
        // 0 off, 1 on, 2 connected.
        let ble = s.map_or(0, |s| u8::from(s.ble.enabled) + u8::from(s.ble.connected));
        let fw_row = self.fw_shade_row();
        let panel = panel(fw_row.is_some());
        let hint = match (range.is_some() && slider, items.is_empty()) {
            _ if sh.focus == Focus::Fw => "Enter open   Q or Bksp close",
            (true, _) => "Left/Right set   Enter save   Q close",
            (_, false) => "Move   Enter switch   Q or Bksp close",
            _ => "Q or Bksp close",
        };
        p.cell(
            panel,
            |h| {
                h.str(&batt).str(&clock).u8(ble).str(hint).u16(panel.h);
            },
            |c| {
                c.fill_rect(panel, SURFACE);
                c.fill_rect(Rect::new(0, STATUS.h, panel.w, 1), FOCUS);
                c.fill_rect(Rect::new(0, panel.h - 2, panel.w, 2), HOME);
                widgets::label(c, Face::Small, 8, 0, 20, 108, &batt, TEXT2);
                widgets::label_center(c, Face::Body, Rect::new(124, 0, 72, 20), &clock, TEXT);
                let word = ["BLE off", "BLE not connected", "BLE connected"][usize::from(ble)];
                let col = [DIM, TEXT2, HOME][usize::from(ble)];
                widgets::label_right(c, Face::Small, 312, 0, 20, 108, word, col);
                let r = Rect::new(0, panel.h - 20, 320, 16);
                widgets::label_center(c, Face::Small, r, hint, TEXT2);
            },
        );
        if let Some(row) = fw_row {
            let focused = sh.focus == Focus::Fw;
            let (word, pct) = self.fw_shade_text(row);
            p.cell(
                FW_ROW,
                |h| {
                    h.str(&word).bool(focused).u8(pct.unwrap_or(255));
                },
                |c| {
                    let r = FW_ROW;
                    c.fill_rect(r, if focused { FOCUS } else { BG });
                    widgets::outline(c, r, if focused { HOME } else { FOCUS });
                    widgets::label(c, Face::Body, 16, i32::from(r.y), 24, 280, &word, TEXT);
                    if let Some(p) = pct {
                        let track = rect(16, i32::from(r.y) + 22, 280, 3);
                        c.fill_rect(track, FOCUS);
                        c.fill_rect(
                            rect(16, i32::from(r.y) + 22, 280 * i32::from(p) / 100, 3),
                            HOME,
                        );
                    }
                },
            );
        }
        for (i, &item) in items.iter().enumerate() {
            let (name, state, on, accent) = self.tile_info(item);
            let focused = sh.focus == Focus::Tile(i);
            let r = tile_rect(i);
            p.cell(
                r,
                |h| {
                    h.str(state).bool(focused).u8(item as u8);
                },
                |c| {
                    c.fill_rect(r, if focused { FOCUS } else { BG });
                    widgets::outline(c, r, if on { accent } else { FOCUS });
                    let top = Rect::new(r.x, r.y + 6, r.w, 20);
                    widgets::label_center(c, Face::BodyBold, top, name, TEXT);
                    let low = Rect::new(r.x, r.y + 28, r.w, 18);
                    widgets::label_center(
                        c,
                        Face::Small,
                        low,
                        state,
                        if on { accent } else { DIM },
                    );
                },
            );
        }
        if let Some((lo, hi, step)) = range {
            let level = i32::from(sh.level);
            p.cell(
                SLIDER,
                |h| {
                    h.u8(sh.level).bool(slider);
                },
                |c| {
                    let r = SLIDER;
                    c.fill_rect(r, if slider { FOCUS } else { BG });
                    widgets::outline(c, r, if slider { HOME } else { FOCUS });
                    widgets::label(c, Face::Body, 16, 88, 40, 88, "Brightness", TEXT);
                    c.fill_rect(TRACK, FOCUS);
                    let lit = i32::from(TRACK.w) * (level - lo + step) / (hi - lo + step);
                    c.fill_rect(
                        rect(TRACK.x.into(), TRACK.y.into(), lit, TRACK.h.into()),
                        HOME,
                    );
                    let t = fmt!(8, "{level}%");
                    widgets::label_right(c, Face::Body, 304, 88, 40, 40, &t, TEXT);
                },
            );
        }
    }

    /// Name, state word, on and accent colour of a tile.
    #[inline(never)]
    fn tile_info(&self, item: Item) -> (&'static str, &'static str, bool, Rgb565) {
        match item {
            Item::Ble => {
                let b = self.status.as_ref().map(|s| s.ble);
                match b {
                    Some(b) if b.enabled && b.connected => ("Bluetooth", "Connected", true, HOME),
                    Some(b) if b.enabled => ("Bluetooth", "On", true, HOME),
                    _ => ("Bluetooth", "Off", false, HOME),
                }
            }
            Item::Gps => {
                let on = matches!(
                    settings::state(&self.settings_states, SettingId::Gps).map(|s| &s.value),
                    Some(SettingValue::Bool(true))
                );
                ("GPS", if on { "On" } else { "Off" }, on, CHANNELS)
            }
            Item::Advert => ("Advert", "Send now", true, CONTACTS),
        }
    }
}
