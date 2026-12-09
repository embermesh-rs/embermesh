//! The Settings editors: the node name (Device page), the radio preset and the TX power (Radio
//! page). Each takes the whole content area under a "‹ Device" or "‹ Radio" header; leaving it
//! (Backspace, trackball left, the back target or Cancel) changes nothing.
//!
//! Every change goes through a confirmation sheet ([`Change`]) before the UI asks the node. The
//! UI checks nothing the node checks: the node runs the same code as its CLI (`set name`,
//! `set radio`, `set tx`), and what that refuses comes back as a refusal. The UI only limits
//! what can be entered: printable ASCII up to the field size for the name, the presets of
//! [`crate::presets`] for the radio, and the board's range for the TX power.

use alloc::string::String;

use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{NODE_NAME_MAX, Name, RadioParams, SettingsLimits};
use crate::paint::Paint;
use crate::presets::{self, PRESETS};
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTENT, SURFACE, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// The node's name rule, shown under the name field (the node checks it).
pub const NAME_RULE: &str = "Not allowed: [ ] \\ : , ? *";

/// Shown in the name editor when the current name has characters the keyboard cannot type.
pub const NAME_UNTYPEABLE: &str = "Some characters can't be typed; Save drops them.";

/// The name field.
pub const NAME_FIELD: Rect = Rect::new(8, CONTENT.y + 26, 304, 26);
/// The Save button of the name and TX power editors.
pub const SAVE: Rect = Rect::new(8, CONTENT.y + 128, 148, 28);
/// The Cancel button of the name and TX power editors.
pub const CANCEL: Rect = Rect::new(164, CONTENT.y + 128, 148, 28);
/// The "-" button of the TX power editor.
pub const MINUS: Rect = Rect::new(8, CONTENT.y + 24, 64, 44);
/// The "+" button of the TX power editor.
pub const PLUS: Rect = Rect::new(248, CONTENT.y + 24, 64, 44);
/// Height of a preset row: also its touch target (full width).
pub const PRESET_ROW_H: u16 = 20;
/// Preset rows visible at once.
pub const PRESET_ROWS: usize = (CONTENT.h / PRESET_ROW_H) as usize;

/// An open editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Editor {
    /// The node name being typed.
    Name {
        /// The text (printable ASCII, at most [`NODE_NAME_MAX`] bytes).
        text: String,
    },
    /// The preset list.
    Preset {
        /// Highlighted preset.
        sel: usize,
        /// First visible preset.
        top: usize,
    },
    /// The TX power stepper.
    TxPower {
        /// The value shown, dBm.
        dbm: i8,
        /// The allowed range.
        limits: SettingsLimits,
    },
}

/// A touch target of an editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    /// Save (asks for confirmation).
    Save,
    /// Cancel.
    Cancel,
    /// One dBm less.
    Minus,
    /// One dBm more.
    Plus,
}

/// A change waiting for confirmation, or the restart question after one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// A new node name.
    Name(Name),
    /// Preset `PRESETS[i]`.
    Preset(usize),
    /// A new TX power.
    TxPower(i8),
    /// Restart now? `radio`: a radio change waits, so the node does not transmit until then.
    Restart {
        /// A radio change is waiting.
        radio: bool,
    },
}

impl Change {
    /// Sheet title.
    pub fn title(&self) -> &'static str {
        match self {
            Change::Name(_) => "Save name?",
            Change::Preset(_) => "Change radio?",
            Change::TxPower(_) => "Change TX power?",
            Change::Restart { .. } => "Restart now?",
        }
    }

    /// Sheet buttons: the first does it, the second leaves it.
    pub fn buttons(&self) -> [&'static str; 2] {
        match self {
            Change::Name(_) | Change::TxPower(_) => ["Save", "Cancel"],
            Change::Preset(_) => ["Change radio", "Cancel"],
            Change::Restart { .. } => ["Restart now", "Later"],
        }
    }

    /// The button highlighted when the sheet opens: Cancel for a radio or power change (they
    /// take the node off its mesh if wrong), the action otherwise.
    pub fn default_sel(&self) -> usize {
        match self {
            Change::Name(_) | Change::Restart { .. } => 0,
            Change::Preset(_) | Change::TxPower(_) => 1,
        }
    }

    /// Paragraph under the title.
    pub fn body(&self) -> Option<&'static str> {
        match self {
            Change::Name(_) => None,
            Change::Preset(_) => {
                Some("Applies after a restart; the node does not transmit until then.")
            }
            Change::TxPower(_) => Some("Applies after a restart."),
            Change::Restart { radio: true } => Some(
                "Saved. The new radio settings apply after a restart; until then the node \
                 does not transmit.",
            ),
            Change::Restart { radio: false } => Some("Saved. The change applies after a restart."),
        }
    }

    /// Detail lines (label, value).
    pub fn lines(&self) -> heapless::Vec<(&'static str, heapless::String<40>), 3> {
        let mut v = heapless::Vec::new();
        match self {
            Change::Name(n) => {
                let _ = v.push(("Name", fmt!(40, "{n}")));
            }
            Change::Preset(i) => {
                if let Some(p) = PRESETS.get(*i) {
                    let _ = v.push(("Preset", fmt!(40, "{}", p.name)));
                    let _ = v.push(("Radio", radio_line(&p.radio)));
                }
            }
            Change::TxPower(d) => {
                let _ = v.push(("Power", fmt!(40, "{d} dBm")));
            }
            Change::Restart { .. } => {}
        }
        v
    }
}

/// `910.525 MHz SF7 BW62.5 CR5`.
pub fn radio_line(r: &RadioParams) -> heapless::String<40> {
    fmt!(
        40,
        "{} MHz SF{} BW{} CR{}",
        format::mhz(r.freq_khz),
        r.sf,
        format::bw_khz(r.bw_hz),
        r.cr
    )
}

/// The settings a status reports, as [`RadioParams`].
pub fn params_of(s: &crate::model::NodeStatus) -> RadioParams {
    RadioParams {
        freq_khz: s.radio.freq_khz,
        bw_hz: s.radio.bw_hz,
        sf: s.radio.sf,
        cr: s.radio.cr,
    }
}

/// What the Preset row shows: the preset's name, or "Custom" for settings no preset has.
pub fn preset_word(s: &crate::model::NodeStatus) -> Name {
    presets::label(&params_of(s)).unwrap_or_else(|| {
        let mut n = Name::new();
        let _ = n.push_str("Custom");
        n
    })
}

/// A byte the name editor can type (printable ASCII).
fn typeable(b: u8) -> bool {
    (0x20..=0x7E).contains(&b)
}

/// Whether `name` has characters the name editor cannot type (they are not in its text, so a
/// saved name loses them): the editor says so ([`NAME_UNTYPEABLE`]).
pub fn has_untypeable(name: &str) -> bool {
    !name.bytes().all(typeable)
}

impl Editor {
    /// A name editor holding `current` (without the characters the keyboard cannot type; see
    /// [`has_untypeable`]).
    pub fn name(current: &str) -> Self {
        let mut text = String::new();
        for b in current.bytes() {
            if text.len() < NODE_NAME_MAX && typeable(b) {
                text.push(b as char);
            }
        }
        Editor::Name { text }
    }

    /// A preset list with the current settings' first preset highlighted (else the first).
    pub fn preset(current: &RadioParams) -> Self {
        let sel = presets::find(current).unwrap_or(0);
        let top = sel
            .saturating_sub(PRESET_ROWS / 2)
            .min(PRESETS.len() - PRESET_ROWS);
        Editor::Preset { sel, top }
    }

    /// A TX power stepper at `current`, clamped to `limits`.
    pub fn tx_power(current: i8, limits: SettingsLimits) -> Self {
        Editor::TxPower {
            dbm: current.clamp(limits.tx_min_dbm, limits.tx_max_dbm.max(limits.tx_min_dbm)),
            limits,
        }
    }

    /// Header title.
    pub fn title(&self) -> &'static str {
        match self {
            Editor::Name { .. } => "Node name",
            Editor::Preset { .. } => "Radio preset",
            Editor::TxPower { .. } => "TX power",
        }
    }

    /// Name of the page the editor returns to.
    pub fn back(&self) -> &'static str {
        match self {
            Editor::Name { .. } => "Device",
            _ => "Radio",
        }
    }

    /// Types one byte into the name (printable ASCII only, up to the field size). Returns
    /// whether it was taken.
    pub fn type_byte(&mut self, b: u8) -> bool {
        match self {
            Editor::Name { text } if text.len() < NODE_NAME_MAX && typeable(b) => {
                text.push(b as char);
                true
            }
            _ => false,
        }
    }

    /// Erases the last byte of the name. Returns false when there was nothing to erase.
    pub fn erase(&mut self) -> bool {
        match self {
            Editor::Name { text } => text.pop().is_some(),
            _ => false,
        }
    }

    /// Moves the preset highlight or steps the power by `d` (positive: down the list, more
    /// power).
    pub fn step(&mut self, d: isize) {
        match self {
            Editor::Preset { sel, top } => {
                *sel = sel.saturating_add_signed(d).min(PRESETS.len() - 1);
                keep_visible(sel, top);
            }
            Editor::TxPower { dbm, limits } => {
                let v = (*dbm as isize + d).clamp(
                    limits.tx_min_dbm as isize,
                    limits.tx_max_dbm.max(limits.tx_min_dbm) as isize,
                );
                *dbm = v as i8;
            }
            Editor::Name { .. } => {}
        }
    }

    /// The preset list: one page down (Space), wrapping to the top at the end.
    pub fn page(&mut self) {
        if let Editor::Preset { sel, top } = self {
            *sel = if *sel + 1 >= PRESETS.len() {
                0
            } else {
                (*sel + PRESET_ROWS).min(PRESETS.len() - 1)
            };
            keep_visible(sel, top);
        }
    }

    /// The preset list: jumps to the next preset whose name starts with `b` (either case).
    pub fn jump(&mut self, b: u8) {
        if let Editor::Preset { sel, top } = self {
            let n = PRESETS.len();
            if let Some(i) = (1..=n).map(|k| (*sel + k) % n).find(|&i| {
                PRESETS[i]
                    .name
                    .as_bytes()
                    .first()
                    .is_some_and(|f| f.eq_ignore_ascii_case(&b))
            }) {
                *sel = i;
                keep_visible(sel, top);
            }
        }
    }

    /// Scrolls the preset list by `d` rows (a drag), keeping the highlight on screen.
    pub fn scroll(&mut self, d: isize) {
        if let Editor::Preset { sel, top } = self {
            *top = top
                .saturating_add_signed(d)
                .min(PRESETS.len() - PRESET_ROWS);
            *sel = (*sel).clamp(*top, *top + PRESET_ROWS - 1);
        }
    }

    /// The change Enter asks to confirm, or `None` when there is nothing to change (the value is
    /// the current one, or the name is empty).
    pub fn change(&self, s: &crate::model::NodeStatus) -> Option<Change> {
        match self {
            Editor::Name { text } => {
                if text.is_empty() || text.as_str() == s.name.as_str() {
                    return None;
                }
                let mut n = Name::new();
                let _ = n.push_str(text);
                Some(Change::Name(n))
            }
            Editor::Preset { sel, .. } => {
                (PRESETS[*sel].radio != params_of(s)).then_some(Change::Preset(*sel))
            }
            Editor::TxPower { dbm, .. } => {
                (*dbm != s.radio.tx_dbm).then_some(Change::TxPower(*dbm))
            }
        }
    }

    /// The editor button at (`x`, `y`), if any.
    pub fn button_at(&self, x: u16, y: u16) -> Option<Button> {
        let (x, y) = (x as i32, y as i32);
        let hits = |r: Rect| r.contains(x, y);
        match self {
            Editor::Name { .. } => {}
            Editor::TxPower { .. } => {
                if hits(MINUS) {
                    return Some(Button::Minus);
                }
                if hits(PLUS) {
                    return Some(Button::Plus);
                }
            }
            Editor::Preset { .. } => return None,
        }
        if hits(SAVE) {
            Some(Button::Save)
        } else if hits(CANCEL) {
            Some(Button::Cancel)
        } else {
            None
        }
    }

    /// The preset row at screen row `y`, if any.
    pub fn preset_at(&self, y: u16) -> Option<usize> {
        let Editor::Preset { top, .. } = self else {
            return None;
        };
        if !CONTENT.contains(10, y as i32) {
            return None;
        }
        let i = top + ((y - CONTENT.y) / PRESET_ROW_H) as usize;
        (i < PRESETS.len()).then_some(i)
    }

    /// The hint bar text.
    pub fn hint(&self) -> &'static str {
        match self {
            Editor::Name { .. } => "Type the name   Enter save   Bksp on empty: cancel",
            Editor::Preset { .. } => "Up/Down move  Type: jump  Enter choose  Bksp back",
            Editor::TxPower { .. } => "Up/Down change   Enter save   Bksp cancel",
        }
    }
}

fn keep_visible(sel: &mut usize, top: &mut usize) {
    if *sel < *top {
        *top = *sel;
    } else if *sel >= *top + PRESET_ROWS {
        *top = *sel + 1 - PRESET_ROWS;
    }
}

/// Paints the open editor (the header is the section's).
pub fn paint(p: &mut Paint<'_, '_>, ed: &Editor, s: &crate::model::NodeStatus) {
    let accent = theme::SETTINGS;
    match ed {
        Editor::Name { text } => {
            let r = Rect::new(0, CONTENT.y, 320, CONTENT.h);
            let enabled = ed.change(s).is_some();
            let untypeable = has_untypeable(s.name.as_str());
            p.cell(
                r,
                |h| {
                    h.u8(1).str(text).bool(enabled).bool(untypeable);
                },
                |c| {
                    c.fill_rect(r, BG);
                    let y = CONTENT.y as i32;
                    widgets::label(c, Face::Small, 8, y + 4, 18, 300, "Node name", TEXT2);
                    c.fill_rect(NAME_FIELD, SURFACE);
                    widgets::outline(c, NAME_FIELD, theme::HOME);
                    let small = Face::Small.font();
                    let body = Face::Body.font();
                    let counter = fmt!(12, "{}/{}", text.len(), NODE_NAME_MAX);
                    let cw = text::width(&small, &counter) as i32;
                    let fy = NAME_FIELD.y as i32;
                    let fh = NAME_FIELD.h as i32;
                    text::draw(
                        c,
                        &small,
                        NAME_FIELD.right() as i32 - 8 - cw,
                        text::baseline_in(&small, fy, fh),
                        &counter,
                        TEXT2,
                    );
                    let x0 = NAME_FIELD.x as i32 + 8;
                    let w = text::width(&body, text) as i32;
                    text::draw(c, &body, x0, text::baseline_in(&body, fy, fh), text, TEXT);
                    c.fill_rect(rect(x0 + w + 1, fy + 5, 1, 16), TEXT);
                    widgets::label(c, Face::Small, 8, fy + fh + 6, 18, 304, NAME_RULE, TEXT2);
                    widgets::label(
                        c,
                        Face::Small,
                        8,
                        fy + fh + 24,
                        18,
                        304,
                        "Up to 31 characters. Adverts carry it.",
                        TEXT2,
                    );
                    if untypeable {
                        widgets::label(
                            c,
                            Face::Small,
                            8,
                            fy + fh + 42,
                            18,
                            304,
                            NAME_UNTYPEABLE,
                            theme::CONTACTS,
                        );
                    }
                    widgets::button(c, SAVE, "Save", enabled, enabled, theme::HOME);
                    widgets::button(c, CANCEL, "Cancel", false, true, theme::HOME);
                },
            );
        }
        Editor::TxPower { dbm, limits } => {
            let r = Rect::new(0, CONTENT.y, 320, CONTENT.h);
            let changed = ed.change(s).is_some();
            p.cell(
                r,
                |h| {
                    h.u8(2)
                        .i32(*dbm as i32)
                        .i32(limits.tx_min_dbm as i32)
                        .i32(limits.tx_max_dbm as i32)
                        .bool(changed);
                },
                |c| {
                    c.fill_rect(r, BG);
                    let at_min = *dbm <= limits.tx_min_dbm;
                    let at_max = *dbm >= limits.tx_max_dbm;
                    widgets::button(c, MINUS, "-", false, !at_min, theme::HOME);
                    widgets::button(c, PLUS, "+", false, !at_max, theme::HOME);
                    let value = fmt!(12, "{dbm} dBm");
                    let mid = Rect::new(
                        MINUS.x + MINUS.w,
                        MINUS.y,
                        PLUS.x - MINUS.x - MINUS.w,
                        MINUS.h,
                    );
                    widgets::label_center(c, Face::LargeBold, mid, &value, TEXT);
                    let y = MINUS.bottom() as i32 + 8;
                    let range = fmt!(
                        48,
                        "Range {} to {} dBm (this board)",
                        limits.tx_min_dbm,
                        limits.tx_max_dbm
                    );
                    widgets::label(c, Face::Small, 8, y, 18, 304, &range, TEXT2);
                    widgets::label(
                        c,
                        Face::Small,
                        8,
                        y + 18,
                        18,
                        304,
                        "Applies after a restart.",
                        TEXT2,
                    );
                    widgets::button(c, SAVE, "Save", changed, changed, theme::HOME);
                    widgets::button(c, CANCEL, "Cancel", false, true, theme::HOME);
                },
            );
        }
        Editor::Preset { sel, top } => {
            let current = params_of(s);
            for i in 0..PRESET_ROWS {
                let idx = top + i;
                let r = Rect::new(0, CONTENT.y + i as u16 * PRESET_ROW_H, 317, PRESET_ROW_H);
                let Some(pr) = PRESETS.get(idx) else {
                    p.cell(
                        r,
                        |h| {
                            h.u8(0);
                        },
                        |c| c.fill_rect(r, BG),
                    );
                    continue;
                };
                let focused = idx == *sel;
                let is_current = pr.radio == current;
                let right = fmt!(
                    24,
                    "{} SF{} {}",
                    format::mhz(pr.radio.freq_khz),
                    pr.radio.sf,
                    format::bw_khz(pr.radio.bw_hz)
                );
                p.cell(
                    r,
                    |h| {
                        h.usize(idx).bool(focused).bool(is_current);
                    },
                    |c| {
                        c.fill_rect(r, if focused { theme::FOCUS } else { BG });
                        if focused {
                            c.fill_rect(Rect::new(0, r.y, 3, r.h), theme::HOME);
                        }
                        let y = r.y as i32;
                        let h = r.h as i32;
                        if is_current {
                            widgets::label(c, Face::Small, 8, y, h, 12, "\u{2022}", theme::HOME);
                        }
                        let col = if is_current { theme::HOME } else { TEXT };
                        widgets::label(c, Face::Body, 20, y, h, 168, pr.name, col);
                        widgets::label_right(
                            c,
                            Face::Small,
                            312,
                            y,
                            h,
                            120,
                            &right,
                            if focused { TEXT } else { TEXT2 },
                        );
                    },
                );
            }
            let sb = Rect::new(317, CONTENT.y, 3, CONTENT.h);
            let t = *top;
            p.cell(
                sb,
                |h| {
                    h.usize(t);
                },
                |c| widgets::scrollbar(c, sb, PRESETS.len(), t, PRESET_ROWS, accent),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIM: SettingsLimits = SettingsLimits {
        tx_min_dbm: -9,
        tx_max_dbm: 22,
    };

    #[test]
    fn the_name_field_takes_printable_ascii_up_to_31_bytes() {
        let mut e = Editor::name("");
        assert!(!e.type_byte(0x07));
        assert!(!e.type_byte(0x7F));
        for _ in 0..40 {
            e.type_byte(b'a');
        }
        let Editor::Name { text } = &e else {
            unreachable!()
        };
        assert_eq!(text.len(), NODE_NAME_MAX);
        // The rule characters are typed: the node decides about them.
        let mut e = Editor::name("A");
        assert!(e.type_byte(b':'));
        assert!(e.erase() && e.erase() && !e.erase());
        // A current name with bytes the keyboard cannot type keeps only the typeable ones, and
        // the editor says so.
        let e = Editor::name("Zo\u{eb}");
        assert_eq!(e, Editor::Name { text: "Zo".into() });
        assert!(has_untypeable("Zo\u{eb}"));
        assert!(has_untypeable("a\tb"));
        assert!(!has_untypeable("ZDeck01 [x]~"));
        assert!(!has_untypeable(""));
        // The note fits its line without an ellipsis.
        assert!(text::width(&Face::Small.font(), NAME_UNTYPEABLE) <= 304);
    }

    #[test]
    fn the_power_stays_in_the_board_range() {
        let mut e = Editor::tx_power(30, LIM);
        assert_eq!(
            e,
            Editor::TxPower {
                dbm: 22,
                limits: LIM
            }
        );
        e.step(5);
        assert!(matches!(e, Editor::TxPower { dbm: 22, .. }));
        for _ in 0..100 {
            e.step(-1);
        }
        assert!(matches!(e, Editor::TxPower { dbm: -9, .. }));
        assert!(matches!(
            Editor::tx_power(-20, LIM),
            Editor::TxPower { dbm: -9, .. }
        ));
    }

    #[test]
    fn the_preset_list_scrolls_with_its_highlight() {
        let mut e = Editor::preset(&RadioParams {
            freq_khz: 906_000,
            bw_hz: 500_000,
            sf: 11,
            cr: 5,
        });
        assert_eq!(e, Editor::Preset { sel: 0, top: 0 });
        for _ in 0..100 {
            e.step(1);
        }
        let Editor::Preset { sel, top } = e else {
            unreachable!()
        };
        assert_eq!(sel, PRESETS.len() - 1);
        assert_eq!(top, PRESETS.len() - PRESET_ROWS);
        e.page();
        assert_eq!(e, Editor::Preset { sel: 0, top: 0 });
        e.jump(b'u');
        let Editor::Preset { sel, .. } = e else {
            unreachable!()
        };
        assert_eq!(PRESETS[sel].name, "USA");
        e.jump(b'U');
        let Editor::Preset { sel, .. } = e else {
            unreachable!()
        };
        assert_eq!(PRESETS[sel].name, "USA - Southern California");
        e.scroll(-100);
        assert_eq!(
            e,
            Editor::Preset {
                sel: PRESET_ROWS - 1,
                top: 0
            }
        );
        assert_eq!(e.preset_at(CONTENT.y + 2 * PRESET_ROW_H + 3), Some(2));
        assert_eq!(e.preset_at(CONTENT.y - 1), None);
    }

    #[test]
    fn changes_name_their_sheets() {
        assert_eq!(Change::Preset(0).default_sel(), 1);
        assert_eq!(Change::TxPower(3).default_sel(), 1);
        assert_eq!(Change::Restart { radio: true }.default_sel(), 0);
        let l = Change::Preset(0).lines();
        assert_eq!(l[0].1.as_str(), "Australia");
        assert_eq!(l[1].1.as_str(), "915.800 MHz SF10 BW250 CR5");
        assert!(Change::Restart { radio: false }.body().is_some());
    }
}
