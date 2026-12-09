//! The Settings section of the COARSE UI: a short menu (Device, Radio, Bluetooth, Storage,
//! Keys) whose entries open pages of facts in scrolling 20 px rows. Storage is a link to the
//! Storage section. The Bluetooth page shows the pairing PIN masked until Enter (or a tap on its
//! row), then hides it again after [`crate::app::PIN_REVEAL_MS`].
//!
//! On a node that allows it ([`crate::model::UiNode::settings_limits`]), the Device page's Name
//! and the Radio page's Preset and TX power are editable rows ([`Kind::Edit`]) at the top of the
//! page: Up/Down moves between them, Enter, a click or a tap opens the editor
//! ([`crate::screens::edit`]). After a change that waits for a restart the Radio page also offers
//! "Restart now".

use alloc::vec::Vec;

use heapless::String as HString;

use crate::app::Ui;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{GpsStatus, NodeStatus, RadioState, StorageJob, StorageState, StorageStatus};
use crate::paint::Paint;
use crate::text::Face;
use crate::theme::{self, BG, CONTACTS, CONTENT, DIM, FOCUS, ROW_H as MENU_ROW_H, TEXT, TEXT2};
use crate::widgets;

/// Height of one row of a page.
pub const ROW_H: u16 = 20;
/// Page rows visible at once.
pub const VISIBLE: usize = (CONTENT.h / ROW_H) as usize;

/// An entry of the Settings menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// Name, firmware, key, power, GPS.
    Device,
    /// Radio settings.
    Radio,
    /// Pairing PIN and link state.
    Bluetooth,
    /// Opens the Storage section.
    Storage,
    /// Keyboard, trackball and touch help.
    Keys,
}

impl Entry {
    /// The menu, top to bottom.
    pub const ALL: [Entry; 5] = [
        Entry::Device,
        Entry::Radio,
        Entry::Bluetooth,
        Entry::Storage,
        Entry::Keys,
    ];

    /// Title in the menu and in the page header.
    pub fn title(self) -> &'static str {
        match self {
            Entry::Device => "Device",
            Entry::Radio => "Radio",
            Entry::Bluetooth => "Bluetooth",
            Entry::Storage => "Storage",
            Entry::Keys => "Keys",
        }
    }
}

/// What a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A group header.
    Header,
    /// A label and a value.
    Pair,
    /// Free text.
    Note,
    /// A warning line (amber).
    Warn,
    /// A label and a value that Enter opens for editing.
    Edit(Field),
}

/// An editable setting of a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// The node name (Device page).
    Name,
    /// The radio preset (Radio page).
    Preset,
    /// The TX power (Radio page).
    TxPower,
    /// Restart the node to apply waiting changes (Radio page).
    Restart,
}

/// One row of a Settings page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfoRow {
    /// Row type.
    pub kind: Kind,
    /// Label or header text.
    pub label: &'static str,
    /// Value text.
    pub value: HString<48>,
    /// Draw the value in the mono face.
    pub mono: bool,
}

fn pair(label: &'static str, value: HString<48>) -> InfoRow {
    InfoRow {
        kind: Kind::Pair,
        label,
        value,
        mono: false,
    }
}

fn note(label: &'static str) -> InfoRow {
    InfoRow {
        kind: Kind::Note,
        label,
        value: HString::new(),
        mono: false,
    }
}

/// The state in one or two words, without a percentage.
pub fn storage_state_word(st: &StorageStatus) -> &'static str {
    match st.state {
        StorageState::NoCard => "No card",
        StorageState::Starting => "Starting",
        StorageState::NeedsConsent => "Not set up",
        StorageState::Ready => "Ready",
        StorageState::Lost => "Card lost",
        StorageState::NotReadable(_) => "Not usable",
        StorageState::Working { what, .. } => match what {
            StorageJob::Opening => "Opening",
            StorageJob::Backup => "Backing up",
            StorageJob::DeleteOld => "Deleting",
        },
    }
}

/// The state line of the card, with a percentage while a job runs.
pub fn storage_state_text(st: &StorageStatus) -> HString<48> {
    match st.state {
        StorageState::Working { pct, .. } => fmt!(48, "{} {pct}%", storage_state_word(st)),
        _ => fmt!(48, "{}", storage_state_word(st)),
    }
}

/// True when the card is in use, so its numbers mean something.
pub fn storage_in_use(st: &StorageStatus) -> bool {
    matches!(st.state, StorageState::Ready | StorageState::Working { .. })
}

/// True when the node has a pairing PIN to show.
pub fn has_pin(s: &NodeStatus) -> bool {
    s.ble.pin.is_some()
}

/// Overwrites the value of the PIN row with NULs (best effort: the row is about to be dropped).
pub fn wipe_pin(rows: &mut [InfoRow]) {
    for r in rows.iter_mut().filter(|r| r.label == "PIN") {
        let n = r.value.len();
        r.value.clear();
        for _ in 0..n {
            let _ = r.value.push('\0');
        }
        core::hint::black_box(&r.value);
        r.value.clear();
    }
}

fn radio_state_word(s: RadioState) -> &'static str {
    match s {
        RadioState::Starting => "Starting",
        RadioState::Ok => "Running",
        RadioState::TxOff => "TX off",
        RadioState::Fault => "Error",
    }
}

/// The one-line summary of a menu entry.
pub fn entry_summary(e: Entry, s: &NodeStatus, st: &StorageStatus) -> HString<48> {
    match e {
        Entry::Device => fmt!(48, "{} \u{b7} {}", s.name, format::version(s.firmware)),
        Entry::Radio => fmt!(
            48,
            "{} MHz \u{b7} SF{} \u{b7} BW {}",
            format::mhz(s.radio.freq_khz),
            s.radio.sf,
            format::bw_khz(s.radio.bw_hz)
        ),
        Entry::Bluetooth => {
            let link = if !s.ble.enabled {
                "Off"
            } else if s.ble.connected {
                "Connected"
            } else {
                "On, idle"
            };
            match s.ble.bonded {
                Some(true) => fmt!(48, "{link} \u{b7} Paired"),
                _ => fmt!(48, "{link}"),
            }
        }
        Entry::Storage => storage_state_text(st),
        Entry::Keys => fmt!(48, "Keyboard, trackball and touch"),
    }
}

fn edit(field: Field, label: &'static str, value: HString<48>) -> InfoRow {
    InfoRow {
        kind: Kind::Edit(field),
        label,
        value,
        mono: false,
    }
}

/// What a page can edit, passed to [`build`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Editing {
    /// The node allows editing from the screen.
    pub enabled: bool,
    /// A change waits for a restart: offer "Restart now".
    pub restart: bool,
}

/// The index of the first editable row, if the page has one.
pub fn first_edit(rows: &[InfoRow]) -> Option<usize> {
    rows.iter().position(|r| matches!(r.kind, Kind::Edit(_)))
}

/// The editable row after (`d` > 0) or before (`d` < 0) row `from`, if any.
pub fn next_edit(rows: &[InfoRow], from: usize, d: isize) -> Option<usize> {
    if d > 0 {
        (from + 1..rows.len()).find(|&i| matches!(rows[i].kind, Kind::Edit(_)))
    } else {
        (0..from.min(rows.len()))
            .rev()
            .find(|&i| matches!(rows[i].kind, Kind::Edit(_)))
    }
}

/// The GPS rows of the Device page: the state, and the last position once there has been a
/// fix. Two rows at most, so they stay on the page's first screen under the Name editor.
fn gps_rows(g: &GpsStatus, v: &mut Vec<InfoRow>) {
    let live = g.on && g.fix;
    v.push(pair(
        "GPS",
        if !g.found {
            fmt!(48, "Not found")
        } else if !g.on {
            fmt!(48, "Off")
        } else if live {
            fmt!(48, "Fix \u{b7} {} satellites", g.sats)
        } else if g.sats > 0 {
            fmt!(48, "Searching \u{b7} {} satellites", g.sats)
        } else {
            fmt!(48, "Searching")
        },
    ));
    if !g.found {
        return;
    }
    if let Some((lat, lon)) = g.position_e6 {
        v.push(pair(
            if live { "Position" } else { "Last position" },
            fmt!(48, "{}, {}", format::degrees(lat), format::degrees(lon)),
        ));
    }
}

/// Builds the rows of a page from a status. The PIN shows as bullets unless `reveal`.
/// [`Entry::Storage`] is a link, not a page: it has no rows.
pub fn build(page: Entry, s: &NodeStatus, reveal: bool, editing: Editing) -> Vec<InfoRow> {
    let mut v = Vec::with_capacity(12);
    match page {
        Entry::Device => {
            if editing.enabled {
                v.push(edit(Field::Name, "Name", fmt!(48, "{}", s.name)));
            } else {
                v.push(pair("Name", fmt!(48, "{}", s.name)));
            }
            v.push(pair("Firmware", fmt!(48, "{}", s.firmware)));
            v.push(pair("Build", fmt!(48, "{}", s.build)));
            let mut key = pair("Public key", format::hex_groups::<48>(&s.pub_key[..8]));
            key.mono = true;
            v.push(key);
            v.push(pair("Contacts", fmt!(48, "{} known", s.contacts_known)));
            match s.battery {
                Some(b) => {
                    v.push(pair("Battery", fmt!(48, "{} mV  {}%", b.mv, b.percent)));
                    v.push(pair(
                        "Charging",
                        match b.charging {
                            Some(true) => fmt!(48, "Yes"),
                            Some(false) => fmt!(48, "No"),
                            None => fmt!(48, "Unknown"),
                        },
                    ));
                }
                None => v.push(pair("Battery", fmt!(48, "Not available"))),
            }
            if let Some(g) = &s.gps {
                gps_rows(g, &mut v);
            }
        }
        Entry::Radio => {
            if editing.enabled {
                v.push(edit(
                    Field::Preset,
                    "Preset",
                    fmt!(48, "{}", crate::screens::edit::preset_word(s)),
                ));
                v.push(edit(
                    Field::TxPower,
                    "TX power",
                    fmt!(48, "{} dBm", s.radio.tx_dbm),
                ));
                if editing.restart {
                    v.push(edit(
                        Field::Restart,
                        "Restart",
                        fmt!(48, "Apply the changes now"),
                    ));
                }
            }
            v.push(pair(
                "State",
                fmt!(48, "{}", radio_state_word(s.radio.state)),
            ));
            v.push(pair(
                "Frequency",
                fmt!(48, "{} MHz", format::mhz(s.radio.freq_khz)),
            ));
            v.push(pair("Spreading", fmt!(48, "SF{}", s.radio.sf)));
            v.push(pair(
                "Bandwidth",
                fmt!(48, "{} kHz", format::bw_khz(s.radio.bw_hz)),
            ));
            v.push(pair("Coding rate", fmt!(48, "4/{}", s.radio.cr)));
            if !editing.enabled {
                v.push(pair("TX power", fmt!(48, "{} dBm", s.radio.tx_dbm)));
                if let Some(p) = &s.radio.preset {
                    v.push(pair("Preset", fmt!(48, "{p}")));
                }
            }
        }
        Entry::Bluetooth => {
            v.push(pair(
                "PIN",
                match s.ble.pin {
                    None => fmt!(48, "Not set"),
                    Some(p) if reveal => fmt!(48, "{p:06}"),
                    Some(_) => fmt!(48, "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"),
                },
            ));
            v.push(pair(
                "Pairing",
                match s.ble.bonded {
                    Some(true) => fmt!(48, "Paired"),
                    Some(false) => fmt!(48, "Not paired"),
                    None => fmt!(48, "Unknown"),
                },
            ));
            v.push(pair(
                "Link",
                if !s.ble.enabled {
                    fmt!(48, "Off")
                } else if s.ble.connected {
                    fmt!(48, "Connected")
                } else {
                    fmt!(48, "Idle")
                },
            ));
            if has_pin(s) {
                v.push(note("Enter or a tap on the PIN shows it for 10 s"));
            }
        }
        Entry::Storage => {}
        Entry::Keys => {
            v.push(note("Trackball moves, click or Enter opens"));
            v.push(note("C O A R S E open the Home tiles"));
            v.push(note("Left or Backspace goes back"));
            v.push(note("Type on a recent item to reply"));
            v.push(note("Right on a recent item opens its chat"));
            v.push(note("Lists: type to filter, Space pages"));
            v.push(note(", and . change the list filter"));
            v.push(note("Touch: tap opens, drag scrolls"));
            v.push(note("Backspace in a section goes Home"));
            v.push(note("Backspace on an empty reply cancels it"));
            v.push(note("In a chat, Enter on a message: details"));
            v.push(note("Up from the first row: the list filter"));
        }
    }
    v
}

/// The touch target of the PIN row visible at screen row `i`: the 20 px row grown by 4 px each
/// way to the 28 px minimum.
fn pin_hit_rect(i: usize) -> Rect {
    Rect::new(
        0,
        CONTENT.y + i as u16 * ROW_H - PIN_HIT_GROW,
        320,
        ROW_H + 2 * PIN_HIT_GROW,
    )
}

/// Vertical growth of the PIN row touch target.
const PIN_HIT_GROW: u16 = 4;

/// The editable row under (`x`, `y`) on a page scrolled to `top`: the 20 px row grown by 4 px
/// each way, as the PIN row's.
pub fn edit_row_at(rows: &[InfoRow], top: usize, x: u16, y: u16) -> Option<usize> {
    (0..VISIBLE).map(|i| top + i).find(|&i| {
        rows.get(i).is_some_and(|r| matches!(r.kind, Kind::Edit(_)))
            && pin_hit_rect(i - top).contains(x as i32, y as i32)
    })
}

/// True when (`x`, `y`) hits the visible PIN row of a page scrolled to `top`.
pub fn pin_row_hit(rows: &[InfoRow], top: usize, x: u16, y: u16) -> bool {
    (0..VISIBLE).any(|i| {
        rows.get(top + i).is_some_and(|r| r.label == "PIN")
            && pin_hit_rect(i).contains(x as i32, y as i32)
    })
}

/// The drawn rectangle of menu row `i`: also its touch target.
pub fn menu_row(i: usize) -> Rect {
    Rect::new(0, CONTENT.y + i as u16 * MENU_ROW_H, 320, MENU_ROW_H)
}

/// Paints the Settings menu.
pub fn paint_menu(ui: &Ui, p: &mut Paint<'_, '_>, sel: usize) {
    let Some(s) = ui.status.as_ref() else {
        return;
    };
    for (i, e) in Entry::ALL.into_iter().enumerate() {
        let r = menu_row(i);
        let focused = i == sel;
        let line = entry_summary(e, s, &ui.storage);
        p.cell(
            r,
            |h| {
                h.u8(i as u8).str(&line).bool(focused);
            },
            |c| {
                widgets::row_frame(c, r, focused, theme::SETTINGS);
                let y = r.y as i32;
                widgets::label(c, Face::Body, 12, y + 2, 18, 260, e.title(), TEXT);
                widgets::label(c, Face::Small, 12, y + 18, 16, 270, &line, TEXT2);
                widgets::label_right(
                    c,
                    Face::Body,
                    312,
                    y,
                    MENU_ROW_H as i32,
                    12,
                    ">",
                    if focused { TEXT } else { DIM },
                );
            },
        );
    }
}

fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::Header => 0,
        Kind::Pair => 1,
        Kind::Note => 2,
        Kind::Warn => 3,
        Kind::Edit(f) => 4 + f as u8,
    }
}

/// Paints the rows of the open page.
pub fn paint_page(ui: &Ui, p: &mut Paint<'_, '_>) {
    let accent = theme::SETTINGS;
    let top = ui.info_top;
    for i in 0..VISIBLE {
        let Some(row) = ui.info_rows.get(top + i) else {
            break;
        };
        let r = Rect::new(0, CONTENT.y + i as u16 * ROW_H, 317, ROW_H);
        let focused = matches!(row.kind, Kind::Edit(_)) && ui.info_sel == top + i;
        p.cell(
            r,
            |h| {
                h.u8(kind_code(row.kind))
                    .str(row.label)
                    .str(&row.value)
                    .bool(row.mono)
                    .bool(focused);
            },
            |c| {
                c.fill_rect(r, BG);
                let y = r.y as i32;
                match row.kind {
                    Kind::Header => {
                        widgets::label(
                            c,
                            Face::Small,
                            8,
                            y + 2,
                            ROW_H as i32 - 2,
                            300,
                            row.label,
                            accent,
                        );
                    }
                    Kind::Pair => {
                        widgets::label(c, Face::Body, 8, y, ROW_H as i32, 96, row.label, TEXT2);
                        let face = if row.mono { Face::Mono } else { Face::Body };
                        widgets::label(c, face, 108, y, ROW_H as i32, 205, &row.value, TEXT);
                    }
                    Kind::Note => {
                        widgets::label(c, Face::Small, 8, y, ROW_H as i32, 300, row.label, TEXT2);
                    }
                    Kind::Warn => {
                        widgets::label(c, Face::Body, 8, y, ROW_H as i32, 300, row.label, CONTACTS);
                    }
                    Kind::Edit(_) => {
                        if focused {
                            c.fill_rect(r, FOCUS);
                            c.fill_rect(Rect::new(0, r.y, 3, r.h), theme::HOME);
                        }
                        widgets::label(c, Face::Body, 8, y, ROW_H as i32, 96, row.label, TEXT2);
                        widgets::label(c, Face::Body, 108, y, ROW_H as i32, 190, &row.value, TEXT);
                        widgets::label_right(
                            c,
                            Face::Body,
                            312,
                            y,
                            ROW_H as i32,
                            12,
                            ">",
                            if focused { TEXT } else { DIM },
                        );
                    }
                }
            },
        );
    }
    let sb = Rect::new(317, CONTENT.y, 3, CONTENT.h);
    let (n, t) = (ui.info_rows.len(), top);
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(t);
        },
        |c| widgets::scrollbar(c, sb, n, t, VISIBLE, accent),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_clears_only_the_pin_row() {
        let mut rows = alloc::vec![
            pair("Name", fmt!(48, "Zed")),
            pair("PIN", fmt!(48, "123456"))
        ];
        wipe_pin(&mut rows);
        assert_eq!(rows[0].value.as_str(), "Zed");
        assert!(rows[1].value.is_empty());
    }

    #[test]
    fn the_menu_fills_the_content_area_with_28_px_targets() {
        assert_eq!(menu_row(0).y, CONTENT.y);
        assert_eq!(menu_row(Entry::ALL.len() - 1).bottom(), CONTENT.bottom());
        assert!(menu_row(0).h >= 28);
    }
}
