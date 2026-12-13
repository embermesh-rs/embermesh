//! The Radio section of the COARSE UI: the radio settings, a "Send advert" action and the
//! packet log, a monospace table of received packets (time, type, from, hops, SNR, RSSI), newest
//! first.

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;

use crate::app::Ui;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{NodeStatus, PacketInfo, PacketKind, RadioState};
use crate::paint::Paint;
use crate::screens::section;
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTENT, DIM, ERROR, TEXT, TEXT2};
use crate::tz::Tz;
use crate::widgets;

/// Height of a facts row.
const FACT_H: u16 = 20;
/// Height of an action row: also its touch target (full width).
pub const ACTION_H: u16 = 30;
/// Number of action rows: Send advert, Packet log.
pub const ACTIONS: usize = 2;
/// Height of a packet log row.
pub const PACKET_ROW_H: u16 = 16;
/// Packet log rows visible under the column header.
pub const PACKET_ROWS: usize = ((CONTENT.h - PACKET_ROW_H) / PACKET_ROW_H) as usize;
/// Most packets the UI keeps.
pub const PACKET_LOG_MAX: usize = 64;
/// What the empty packet log says.
pub const PACKETS_EMPTY: &str = "No packets heard yet. Received packets show here, newest first.";

/// Screen-local state of the Radio section.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RadioView {
    /// Focused action row (0 = Send advert, 1 = Packet log).
    pub sel: usize,
    /// The packet log page is open.
    pub packets: bool,
    /// First visible packet.
    pub top: usize,
}

/// True when the Send advert action is available.
pub fn advert_available(s: &NodeStatus) -> bool {
    matches!(s.radio.state, RadioState::Ok | RadioState::TxOff)
}

/// The rectangle of action row `i`: also its touch target.
pub fn action_rect(i: usize) -> Rect {
    Rect::new(
        0,
        CONTENT.bottom() as u16 - (ACTIONS - i) as u16 * ACTION_H,
        320,
        ACTION_H,
    )
}

fn facts(ui: &Ui, s: &NodeStatus) -> [(&'static str, HString<48>, Rgb565); 6] {
    let (state, scol) = match s.radio.state {
        RadioState::Starting => ("Starting", DIM),
        RadioState::Ok => ("Running", TEXT),
        RadioState::TxOff => ("TX off", theme::CONTACTS),
        RadioState::Fault => ("Error", ERROR),
    };
    let heard = match &s.last_heard {
        Some(h) => {
            let age = h
                .age_s
                .saturating_add(ui.now_ms.wrapping_sub(ui.status_at_ms) / 1000);
            let mut l = fmt!(48, "{} {}", h.name, format::age(Some(age)));
            if let Some(v) = h.snr_x4 {
                let _ =
                    core::fmt::Write::write_fmt(&mut l, format_args!(" {} dB", format::db_x4(v)));
            }
            l
        }
        None => fmt!(48, "Nothing yet"),
    };
    [
        ("State", fmt!(48, "{state}"), scol),
        (
            "Frequency",
            fmt!(48, "{} MHz", format::mhz(s.radio.freq_khz)),
            TEXT,
        ),
        (
            "Modulation",
            fmt!(
                48,
                "SF{} \u{b7} BW {} kHz \u{b7} CR 4/{}",
                s.radio.sf,
                format::bw_khz(s.radio.bw_hz),
                s.radio.cr
            ),
            TEXT,
        ),
        ("TX power", fmt!(48, "{} dBm", s.radio.tx_dbm), TEXT),
        (
            "Preset",
            match &s.radio.preset {
                Some(p) => fmt!(48, "{p}"),
                None => fmt!(48, "Custom"),
            },
            TEXT,
        ),
        ("Last heard", heard, TEXT),
    ]
}

/// Paints the Radio section's main page.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    let Some(s) = ui.status.as_ref() else {
        return;
    };
    for (i, (label, value, col)) in facts(ui, s).into_iter().enumerate() {
        let r = Rect::new(0, CONTENT.y + i as u16 * FACT_H, 320, FACT_H);
        p.cell(
            r,
            |h| {
                h.str(label).str(&value).u16(
                    embedded_graphics_core::prelude::IntoStorage::into_storage(col),
                );
            },
            |c| {
                c.fill_rect(r, BG);
                let y = r.y as i32;
                widgets::label(c, Face::Body, 8, y, FACT_H as i32, 96, label, TEXT2);
                widgets::label(c, Face::Body, 108, y, FACT_H as i32, 205, &value, col);
            },
        );
    }
    let avail = advert_available(s);
    for i in 0..ACTIONS {
        let r = action_rect(i);
        let focused = ui.radio.sel == i;
        let (label, enabled) = match i {
            0 => ("Send advert", avail),
            _ => ("Packet log", true),
        };
        let count = ui.packets.len();
        p.cell(
            r,
            |h| {
                h.u8(i as u8).bool(focused).bool(enabled).usize(count);
            },
            |c| {
                widgets::row_frame(c, r, focused, theme::RADIO);
                let y = r.y as i32;
                widgets::label(
                    c,
                    Face::Body,
                    12,
                    y,
                    ACTION_H as i32,
                    200,
                    label,
                    if enabled { TEXT } else { DIM },
                );
                if i == 1 {
                    let n = fmt!(16, "{count}");
                    widgets::label_right(c, Face::Small, 296, y, ACTION_H as i32, 60, &n, TEXT2);
                }
                widgets::label_right(
                    c,
                    Face::Body,
                    312,
                    y,
                    ACTION_H as i32,
                    12,
                    ">",
                    if focused { theme::RADIO } else { TEXT2 },
                );
            },
        );
    }
}

/// The short type name of a packet in the log.
pub fn kind_word(k: PacketKind) -> HString<8> {
    match k {
        PacketKind::Request => fmt!(8, "REQ"),
        PacketKind::Response => fmt!(8, "RESP"),
        PacketKind::Text => fmt!(8, "TXT"),
        PacketKind::Ack => fmt!(8, "ACK"),
        PacketKind::Advert => fmt!(8, "ADVERT"),
        PacketKind::GroupText => fmt!(8, "GRPTXT"),
        PacketKind::GroupData => fmt!(8, "GRPDAT"),
        PacketKind::AnonRequest => fmt!(8, "ANON"),
        PacketKind::Path => fmt!(8, "PATH"),
        PacketKind::Trace => fmt!(8, "TRACE"),
        PacketKind::Multipart => fmt!(8, "MULTI"),
        PacketKind::Control => fmt!(8, "CTRL"),
        PacketKind::RawCustom => fmt!(8, "RAW"),
        PacketKind::Other(t) => fmt!(8, "T{t:02X}"),
    }
}

/// Column x positions of the table: time, type, from (left aligned); hops, SNR, RSSI (right
/// edges).
const COL_TIME: i32 = 6;
const COL_TYPE: i32 = 60;
const COL_FROM: i32 = 104;
const COL_HOPS_R: i32 = 216;
const COL_SNR_R: i32 = 262;
const COL_RSSI_R: i32 = 306;

/// One packet as the table's cells: time, type, from, hops, SNR, RSSI.
pub fn packet_cells(pk: &PacketInfo, tz: Tz) -> [HString<24>; 6] {
    let time = match pk.time {
        Some(t) => {
            let c = format::civil(tz.to_local(t));
            fmt!(24, "{:02}:{:02}:{:02}", c.hour, c.minute, c.second)
        }
        None => fmt!(24, "--:--:--"),
    };
    [
        time,
        fmt!(24, "{}", kind_word(pk.kind)),
        if pk.from.is_empty() {
            fmt!(24, "?")
        } else {
            fmt!(24, "{}", pk.from)
        },
        fmt!(24, "{}", pk.hops),
        match pk.snr_x4 {
            Some(v) => fmt!(24, "{}", format::db_x4(v)),
            None => fmt!(24, "-"),
        },
        match pk.rssi_dbm {
            Some(v) => fmt!(24, "{v}"),
            None => fmt!(24, "-"),
        },
    ]
}

fn draw_cells(
    c: &mut crate::canvas::Canvas<'_>,
    y: i32,
    cells: &[&str; 6],
    col: Rgb565,
    from_col: Rgb565,
) {
    let f = Face::Mono.font();
    let h = PACKET_ROW_H as i32;
    let base = text::baseline_in(&f, y, h);
    text::draw(c, &f, COL_TIME, base, cells[0], col);
    text::draw(c, &f, COL_TYPE, base, cells[1], col);
    text::draw_ellipsized(
        c,
        &f,
        COL_FROM,
        base,
        cells[2],
        (COL_HOPS_R - 24 - COL_FROM) as u32,
        from_col,
    );
    for (s, right) in [
        (cells[3], COL_HOPS_R),
        (cells[4], COL_SNR_R),
        (cells[5], COL_RSSI_R),
    ] {
        text::draw_right(c, &f, right, base, s, 60, col);
    }
}

/// Paints the packet log page.
pub fn paint_packets(ui: &Ui, p: &mut Paint<'_, '_>) {
    if ui.packets.is_empty() {
        section::paint_message(p, PACKETS_EMPTY, TEXT2);
        return;
    }
    let hr = Rect::new(0, CONTENT.y, 320, PACKET_ROW_H);
    p.cell(
        hr,
        |h| {
            h.u8(7);
        },
        |c| {
            c.fill_rect(hr, theme::SURFACE);
            draw_cells(
                c,
                hr.y as i32,
                &["TIME", "TYPE", "FROM", "HOP", "SNR", "RSSI"],
                theme::RADIO,
                theme::RADIO,
            );
        },
    );
    let top = ui.radio.top;
    for i in 0..PACKET_ROWS {
        let r = Rect::new(
            0,
            CONTENT.y + (i as u16 + 1) * PACKET_ROW_H,
            317,
            PACKET_ROW_H,
        );
        let Some(pk) = ui.packets.get(top + i) else {
            p.cell(
                r,
                |h| {
                    h.u8(0);
                },
                |c| c.fill_rect(r, BG),
            );
            continue;
        };
        let cells = packet_cells(pk, ui.tz);
        let advert = pk.kind == PacketKind::Advert;
        p.cell(
            r,
            |h| {
                for s in &cells {
                    h.str(s);
                }
                h.bool(i % 2 == 1);
            },
            |c| {
                c.fill_rect(r, if i % 2 == 1 { theme::SURFACE } else { BG });
                let strs = [
                    cells[0].as_str(),
                    cells[1].as_str(),
                    cells[2].as_str(),
                    cells[3].as_str(),
                    cells[4].as_str(),
                    cells[5].as_str(),
                ];
                draw_cells(
                    c,
                    r.y as i32,
                    &strs,
                    if advert { TEXT2 } else { TEXT },
                    if pk.from.is_empty() { DIM } else { TEXT },
                );
            },
        );
    }
    let sb = Rect::new(317, CONTENT.y + PACKET_ROW_H, 3, CONTENT.h - PACKET_ROW_H);
    let (n, t) = (ui.packets.len(), top);
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(t);
        },
        |c| widgets::scrollbar(c, sb, n, t, PACKET_ROWS, theme::RADIO),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Name;

    #[test]
    fn actions_sit_under_the_facts_and_are_28_px() {
        assert_eq!(action_rect(1).bottom(), CONTENT.bottom());
        assert!(action_rect(0).y >= CONTENT.y + 6 * FACT_H);
        const { assert!(ACTION_H >= 28) };
        assert_eq!(PACKET_ROWS, 10);
    }

    #[test]
    fn packet_cells_cover_every_field() {
        let mut from = Name::new();
        let _ = from.push_str("Hopper-rpt");
        let pk = PacketInfo {
            time: Some(crate::sim::SAMPLE_NOW),
            kind: PacketKind::Advert,
            from,
            hops: 2,
            snr_x4: Some(-33),
            rssi_dbm: Some(-97),
        };
        let c = packet_cells(&pk, Tz::UTC);
        assert_eq!(
            [c[0].as_str(), &c[1], &c[2], &c[3], &c[4], &c[5]],
            ["12:41:07", "ADVERT", "Hopper-rpt", "2", "-8.2", "-97"]
        );
        let none = PacketInfo {
            time: None,
            kind: PacketKind::Other(0x0D),
            from: Name::new(),
            hops: 0,
            snr_x4: None,
            rssi_dbm: None,
        };
        let c = packet_cells(&none, Tz::UTC);
        assert_eq!(
            [c[0].as_str(), &c[1], &c[2], &c[4], &c[5]],
            ["--:--:--", "T0D", "?", "-", "-"]
        );
        assert_eq!(PacketKind::from_payload_type(4), PacketKind::Advert);
        assert_eq!(PacketKind::from_payload_type(0x0E), PacketKind::Other(0x0E));
    }
}
