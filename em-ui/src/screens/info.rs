//! The Info screen: read-only facts in scrolling rows.

use alloc::vec::Vec;

use heapless::String as HString;

use crate::app::Ui;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{NodeStatus, RadioState};
use crate::paint::Paint;
use crate::text::Face;
use crate::theme::{self, BG, CONTENT, TEXT, TEXT2};
use crate::widgets;

/// Height of one row.
pub const ROW_H: u16 = 20;
/// Rows visible at once.
pub const VISIBLE: usize = (CONTENT.h / ROW_H) as usize;

/// What a row is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A group header.
    Header,
    /// A label and a value.
    Pair,
    /// Free text.
    Note,
}

/// One row of the Info screen.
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

fn header(label: &'static str) -> InfoRow {
    InfoRow {
        kind: Kind::Header,
        label,
        value: HString::new(),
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

/// Index of the PIN row in the list built by [`build`].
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

/// Builds the rows from a status. The PIN shows as bullets unless `reveal`.
pub fn build(s: &NodeStatus, reveal: bool) -> Vec<InfoRow> {
    let mut v = Vec::with_capacity(32);
    v.push(header("Device"));
    v.push(pair("Name", fmt!(48, "{}", s.name)));
    v.push(pair("Firmware", fmt!(48, "{}", s.firmware)));
    v.push(pair("Build", fmt!(48, "{}", s.build)));
    v.push(header("Radio"));
    let state = match s.radio.state {
        RadioState::Starting => "Starting",
        RadioState::Ok => "Running",
        RadioState::TxOff => "TX off",
        RadioState::Fault => "Error",
    };
    v.push(pair("State", fmt!(48, "{state}")));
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
    v.push(pair("TX power", fmt!(48, "{} dBm", s.radio.tx_dbm)));
    if let Some(p) = &s.radio.preset {
        v.push(pair("Preset", fmt!(48, "{p}")));
    }
    v.push(header("Identity"));
    let mut key = pair("Public key", format::hex_groups::<48>(&s.pub_key[..8]));
    key.mono = true;
    v.push(key);
    v.push(pair("Contacts", fmt!(48, "{} known", s.contacts_known)));
    v.push(header("Bluetooth"));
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
    v.push(header("Power"));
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
    v.push(header("Keys"));
    v.push(note("Trackball: move, click selects"));
    v.push(note("Left / Right or , . switch tabs"));
    v.push(note("Backspace goes back, or Home"));
    v.push(note("Space pages down in lists"));
    v
}

/// The touch target of the PIN row when it is visible at screen row `i`: the 20 px row grown by
/// 4 px each way to the 28 px minimum.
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

/// True when (`x`, `y`) hits the visible PIN row of a list scrolled to `top`.
pub fn pin_row_hit(rows: &[InfoRow], top: usize, x: u16, y: u16) -> bool {
    (0..VISIBLE).any(|i| {
        rows.get(top + i).is_some_and(|r| r.label == "PIN")
            && pin_hit_rect(i).contains(x as i32, y as i32)
    })
}

/// Paints the Info content area.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    let accent = theme::INFO;
    let top = ui.info_top;
    for i in 0..VISIBLE {
        let Some(row) = ui.info_rows.get(top + i) else {
            break;
        };
        let r = Rect::new(0, CONTENT.y + i as u16 * ROW_H, 317, ROW_H);
        p.cell(
            r,
            |h| {
                h.u8(row.kind as u8)
                    .str(row.label)
                    .str(&row.value)
                    .bool(row.mono);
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
}
