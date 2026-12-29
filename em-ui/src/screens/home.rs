//! The COARSE UI home: six tiles in two rows (Chats, Contacts, Apps / Radio, Storage, Settings;
//! their hotkeys spell C-O-A-R-S-E), each with its title and one live summary line, and under
//! them a strip of the three newest things heard (direct messages, channel posts, adverts).
//!
//! Typing on a focused strip item starts a quick reply to that conversation. The target is fixed
//! when the first key is typed and always shown ("to Amélie:"), so traffic that reorders the strip
//! mid-typing can never redirect the reply.

use alloc::string::String;

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;

use crate::app::{HomeFocus, Section, Ui};
use crate::canvas::Canvas;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{
    ConvId, ConvKind, Name, NodeStatus, NotReadable, RadioState, StorageJob, StorageState,
};
use crate::paint::Paint;
use crate::screens::lists;
use crate::text::{self, Face};
use crate::theme::{self, BG, DIM, ERROR, FOCUS, SURFACE, TEXT, TEXT2};
use crate::tz::Tz;
use crate::widgets::{self, rect};

/// Width of a tile.
pub const TILE_W: u16 = 100;
/// Height of a tile.
pub const TILE_H: u16 = 56;
/// Horizontal gap between tiles.
pub const TILE_GAP_X: u16 = 6;
/// Vertical gap between tile rows (and above the first).
pub const TILE_GAP_Y: u16 = 4;
/// Left and right margin of the tile grid.
pub const TILE_MARGIN: u16 = 4;
/// Top of the first tile row (the status bar ends at 20, then a 4 px gap).
pub const TILES_Y: u16 = 20 + TILE_GAP_Y;
/// Top of the traffic strip.
pub const STRIP_Y: u16 = 144;
/// Height of one strip row.
pub const STRIP_ROW_H: u16 = 26;
/// Rows in the strip.
pub const STRIP_ROWS: usize = 3;
/// The quick reply field, under the row it answers.
pub const QUICK_FIELD: Rect = Rect::new(4, STRIP_Y + STRIP_ROW_H + 2, 312, 48);
/// Longest quick reply buffer (as the chat compose field).
pub const QUICK_CAP: usize = crate::screens::chat::COMPOSE_CAP;

/// Tile `i` (0..6, row by row): its drawn rectangle, also its touch target.
pub fn tile_rect(i: usize) -> Rect {
    let (col, row) = ((i % 3) as u16, (i / 3).min(1) as u16);
    Rect::new(
        TILE_MARGIN + col * (TILE_W + TILE_GAP_X),
        TILES_Y + row * (TILE_H + TILE_GAP_Y),
        TILE_W,
        TILE_H,
    )
}

/// The summary line inside tile `i`: the only part a change of its live value repaints.
pub fn summary_rect(i: usize) -> Rect {
    let r = tile_rect(i);
    Rect::new(r.x + 2, r.y + 30, r.w - 4, 20)
}

/// Strip row `k`: its drawn rectangle, also its touch target.
pub fn strip_row_rect(k: usize) -> Rect {
    Rect::new(0, STRIP_Y + k as u16 * STRIP_ROW_H, 320, STRIP_ROW_H)
}

/// What a strip row shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripKind {
    /// The last message of a direct conversation.
    Dm,
    /// The last post in a channel.
    Channel,
    /// A node heard advertising.
    Heard,
}

/// One row of the traffic strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StripItem {
    /// What it is.
    pub kind: StripKind,
    /// The conversation a reply goes to; `None` for a heard node that cannot chat.
    pub conv: Option<ConvId>,
    /// The heard contact's key prefix (heard rows).
    pub contact: Option<[u8; 6]>,
    /// Sender, channel or node name.
    pub name: Name,
    /// One line of preview.
    pub preview: HString<64>,
    /// Unix seconds, for ordering and the time column.
    pub time: u32,
}

/// The identity of a strip item: its conversation, or the direct conversation a heard node would
/// have. It survives the strip re-sorting, which a row index does not.
pub fn item_key(it: &StripItem) -> Option<ConvId> {
    it.conv.or(it.contact.map(ConvId::Dm))
}

impl StripItem {
    /// Colour of the name: the conversation's colour, dim for adverts.
    pub fn accent(&self) -> Rgb565 {
        match self.kind {
            StripKind::Dm => theme::CHATS,
            StripKind::Channel => theme::CHANNELS,
            StripKind::Heard => DIM,
        }
    }
}

/// An open quick reply. The target is copied in when it starts and never follows the strip.
#[derive(Clone, Debug, PartialEq)]
pub struct QuickReply {
    /// Where the reply goes.
    pub conv: ConvId,
    /// Who it goes to, as shown in "to X:".
    pub name: Name,
    /// Conversation colour.
    pub accent: Rgb565,
    /// Typed text (ASCII from the keyboard).
    pub text: String,
    /// Most bytes the node accepts for this conversation.
    pub max_text: usize,
    /// [`ChannelSummary::tag`](crate::model::ChannelSummary::tag) of the target, if it is a channel.
    pub tag: Option<u32>,
}

impl QuickReply {
    /// True when the text exceeds the node's limit.
    pub fn too_long(&self) -> bool {
        self.text.len() > self.max_text
    }
}

fn preview_of(c: &crate::model::ConvSummary) -> HString<64> {
    if c.preview_from_me {
        fmt!(64, "You: {}", c.preview)
    } else if matches!(c.kind, ConvKind::Channel(_)) && !c.preview_sender.is_empty() {
        fmt!(64, "{}: {}", c.preview_sender, c.preview)
    } else {
        fmt!(64, "{}", c.preview)
    }
}

fn conv_item(c: &crate::model::ConvSummary) -> StripItem {
    StripItem {
        kind: match c.id {
            ConvId::Dm(_) => StripKind::Dm,
            ConvId::Channel(_) => StripKind::Channel,
        },
        conv: Some(c.id),
        contact: None,
        name: c.name.clone(),
        preview: preview_of(c),
        time: c.last_time,
    }
}

/// The strip: the newest three of the latest conversations and the latest heard nodes (a node
/// with both shows once, as whichever is newer). Adverts need
/// the wall clock to be ordered against messages, so without one only conversations show.
pub fn strip_items(ui: &Ui) -> heapless::Vec<StripItem, STRIP_ROWS> {
    let mut cands: heapless::Vec<StripItem, { 2 * STRIP_ROWS }> = heapless::Vec::new();
    for c in ui.convs.iter().take(STRIP_ROWS) {
        let _ = cands.push(conv_item(c));
    }
    if let Some(base) = ui.heard_base {
        let heard = ui
            .contacts
            .iter()
            .filter_map(|c| c.last_heard_age_s.map(|a| (c, a)))
            .take(STRIP_ROWS);
        for (c, age) in heard {
            let _ = cands.push(StripItem {
                kind: StripKind::Heard,
                conv: c.can_chat.then_some(ConvId::Dm(c.prefix)),
                contact: Some(c.prefix),
                name: c.name.clone(),
                preview: fmt!(
                    64,
                    "{} advert \u{b7} {}",
                    lists::contact_kind_word(c.kind),
                    lists::path_word(c.path)
                ),
                time: base.saturating_sub(age),
            });
        }
    }
    // Newest first; stable, so equal times keep the node's order. An insertion sort: there are at
    // most six, and the library sorts are several KiB of code in the image.
    for i in 1..cands.len() {
        let mut j = i;
        while j > 0 && cands[j - 1].time < cands[j].time {
            cands.swap(j - 1, j);
            j -= 1;
        }
    }
    // One row per node: its newest message or its advert, whichever came last.
    let mut out: heapless::Vec<StripItem, STRIP_ROWS> = heapless::Vec::new();
    for it in cands {
        let key = item_key(&it);
        if out.iter().any(|o| item_key(o) == key) {
            continue;
        }
        if out.push(it).is_err() {
            break;
        }
    }
    out
}

/// The summary line of a tile and its colour.
pub fn tile_summary(ui: &Ui, s: Section) -> (HString<24>, Rgb565) {
    let Some(st) = ui.status.as_ref() else {
        return (fmt!(24, "\u{2026}"), DIM);
    };
    match s {
        Section::Chats => match st.unread_total {
            0 => (fmt!(24, "No unread"), TEXT2),
            n => (fmt!(24, "{n} unread"), theme::CHATS),
        },
        Section::Contacts => (
            fmt!(
                24,
                "{} \u{b7} {} <1h",
                st.contacts_known,
                ui.contacts_recent
            ),
            TEXT2,
        ),
        #[cfg(feature = "apps")]
        Section::Apps if ui.apps.card.kept.is_some() => (fmt!(24, "App running"), TEXT2),
        Section::Apps => match ui.apps.offered.len() {
            0 => (fmt!(24, "No apps"), DIM),
            1 => (fmt!(24, "1 app"), TEXT2),
            n => (fmt!(24, "{n} apps"), TEXT2),
        },
        Section::Radio => radio_summary(st),
        Section::Storage => storage_summary(&ui.storage),
        Section::Settings => (fmt!(24, "{}", st.name), TEXT2),
    }
}

fn radio_summary(s: &NodeStatus) -> (HString<24>, Rgb565) {
    match s.radio.state {
        RadioState::Starting => (fmt!(24, "Starting\u{2026}"), DIM),
        RadioState::Fault => (fmt!(24, "Radio error"), ERROR),
        RadioState::TxOff => (
            fmt!(24, "{} TX off", format::mhz(s.radio.freq_khz)),
            theme::CONTACTS,
        ),
        RadioState::Ok => (
            fmt!(24, "{} SF{}", format::mhz(s.radio.freq_khz), s.radio.sf),
            TEXT2,
        ),
    }
}

/// The Storage tile line: `SD ok`, `No card`, `81% full`, `Backup 42%` ...
pub fn storage_summary(st: &crate::model::StorageStatus) -> (HString<24>, Rgb565) {
    match st.state {
        StorageState::Ready if st.full => (fmt!(24, "Card full"), theme::CONTACTS),
        StorageState::NotReadable(NotReadable::Full) => (fmt!(24, "Card full"), ERROR),
        StorageState::Ready if st.damaged => (fmt!(24, "Data damaged"), theme::CONTACTS),
        StorageState::Ready if st.warn => {
            let used = st.total_mb.saturating_sub(st.free_mb) as u64 * 100;
            let pct = used.checked_div(st.total_mb as u64).unwrap_or(100);
            (fmt!(24, "{pct}% full"), theme::CONTACTS)
        }
        StorageState::Ready => (fmt!(24, "SD ok"), TEXT2),
        StorageState::NoCard => (fmt!(24, "No card"), DIM),
        StorageState::Starting => (fmt!(24, "Reading\u{2026}"), TEXT2),
        StorageState::NeedsConsent => (fmt!(24, "New card"), theme::CONTACTS),
        StorageState::Lost => (fmt!(24, "Card lost"), ERROR),
        StorageState::NotWritable => (fmt!(24, "Not writable"), ERROR),
        StorageState::NotReadable(_) => (fmt!(24, "Not usable"), ERROR),
        StorageState::Working { what, pct } => {
            let w = match what {
                StorageJob::Opening => "Opening",
                StorageJob::Backup => "Backup",
                StorageJob::DeleteOld => "Deleting",
            };
            (fmt!(24, "{w} {pct}%"), TEXT2)
        }
    }
}

fn draw_tile(c: &mut Canvas<'_>, r: Rect, s: Section, focused: bool) {
    let accent = s.accent();
    c.fill_rect(r, if focused { FOCUS } else { SURFACE });
    let (x, y, w) = (r.x as i32, r.y as i32, r.w as i32);
    if focused {
        // A 2 px light outline, the colour band just inside it.
        widgets::outline(c, r, TEXT);
        widgets::outline(c, rect(x + 1, y + 1, w - 2, r.h as i32 - 2), TEXT);
        c.fill_rect(rect(x + 2, y + 2, w - 4, 2), accent);
    } else {
        c.fill_rect(rect(x, y, w, 2), accent);
    }
    let title = s.title();
    let bold = Face::BodyBold.font();
    let base = text::baseline_in(&bold, y + 6, 22);
    text::draw(c, &bold, x + 8, base, title, TEXT);
    // Underline the hotkey letter in the section colour: together they spell C-O-A-R-S-E.
    let pos = s.hotkey_pos();
    if let (Some(pre), Some(letter)) = (title.get(..pos), title.get(pos..pos + 1)) {
        let lx = x + 8 + text::width(&bold, pre) as i32;
        let lw = text::width(&bold, letter) as i32;
        c.fill_rect(rect(lx, base + 2, lw, 2), accent);
    }
    if focused {
        widgets::label_right(c, Face::BodyBold, x + w - 8, y + 6, 22, 12, ">", TEXT);
    }
}

fn draw_strip_row(
    c: &mut Canvas<'_>,
    r: Rect,
    it: &StripItem,
    focused: bool,
    now: Option<u32>,
    tz: Tz,
) {
    let accent = it.accent();
    widgets::row_frame(
        c,
        r,
        focused,
        if it.kind == StripKind::Heard {
            TEXT2
        } else {
            accent
        },
    );
    let (y, h) = (r.y as i32, r.h as i32);
    let time = format::list_time(now, it.time, tz);
    let small = Face::Small.font();
    let tw = text::width(&small, &time) as i32;
    let dim = it.kind == StripKind::Heard;
    widgets::label_right(
        c,
        Face::Small,
        312,
        y,
        h,
        60,
        &time,
        if dim { DIM } else { TEXT2 },
    );
    let name_face = if dim { Face::Body } else { Face::BodyBold };
    let end = widgets::label(c, name_face, 10, y, h, 112, &it.name, accent);
    widgets::label(
        c,
        Face::Small,
        end + 8,
        y,
        h,
        312 - tw - 8 - (end + 8),
        &it.preview,
        if dim { DIM } else { TEXT2 },
    );
}

fn draw_quick_field(c: &mut Canvas<'_>, q: &QuickReply) {
    let r = QUICK_FIELD;
    c.fill_rect(r, SURFACE);
    widgets::outline(c, r, q.accent);
    let (x, y) = (r.x as i32 + 8, r.y as i32);
    let (counter, ccol) = if q.too_long() {
        (fmt!(16, "Too long"), ERROR)
    } else {
        (fmt!(16, "{}/{}", q.text.len(), q.max_text), TEXT2)
    };
    let small = Face::Small.font();
    let cw = text::width(&small, &counter) as i32;
    widgets::label_right(
        c,
        Face::Small,
        r.right() as i32 - 8,
        y + 2,
        20,
        cw,
        &counter,
        ccol,
    );
    let to = fmt!(48, "to {}:", q.name);
    widgets::label(
        c,
        Face::BodyBold,
        x,
        y + 2,
        20,
        296 - cw - 16,
        &to,
        q.accent,
    );
    // The tail of the text that fits, with the caret at its end.
    let body = Face::Body.font();
    let avail = (r.w as i32 - 16 - 2).max(0) as u32;
    let mut start = q.text.len();
    let mut w = 0u32;
    for (i, ch) in q.text.char_indices().rev() {
        let a = body.advance_q4(ch).div_ceil(16);
        if w + a > avail {
            break;
        }
        w += a;
        start = i;
    }
    let base = text::baseline_in(&body, y + 22, 22);
    let tail = q.text.get(start..).unwrap_or("");
    if tail.is_empty() {
        text::draw(c, &body, x + 4, base, "Type your reply", DIM);
    } else {
        text::draw(c, &body, x, base, tail, TEXT);
    }
    let cx = x + text::width(&body, tail) as i32;
    c.fill_rect(rect(cx, y + 26, 1, 16), TEXT);
}

/// Paints the home: tiles, then the strip (or the quick reply).
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    let quick = ui.quick.as_ref();
    for s in Section::ALL {
        let i = s.index();
        let r = tile_rect(i);
        let focused = quick.is_none() && ui.home_focus == HomeFocus::Tile(i);
        p.cell(
            r,
            |h| {
                h.u8(i as u8).bool(focused);
            },
            |c| draw_tile(c, r, s, focused),
        );
        let (line, col) = tile_summary(ui, s);
        let sr = summary_rect(i);
        p.cell(
            sr,
            |h| {
                h.str(&line)
                    .u16(embedded_graphics_core::prelude::IntoStorage::into_storage(
                        col,
                    ))
                    .bool(focused);
            },
            |c| {
                c.fill_rect(sr, if focused { FOCUS } else { SURFACE });
                widgets::label(
                    c,
                    Face::Small,
                    sr.x as i32 + 6,
                    sr.y as i32,
                    sr.h as i32,
                    sr.w as i32 - 10,
                    &line,
                    col,
                );
            },
        );
    }
    let now = ui.now_unix();
    let strip_area = Rect::new(0, STRIP_Y, 320, STRIP_ROW_H * STRIP_ROWS as u16);
    if let Some(q) = quick {
        // The row being answered (looked up by its fixed target, not by position) and the field.
        let item = ui
            .convs
            .iter()
            .find(|c| c.id == q.conv)
            .map(conv_item)
            .unwrap_or_else(|| StripItem {
                kind: match q.conv {
                    ConvId::Dm(_) => StripKind::Dm,
                    ConvId::Channel(_) => StripKind::Channel,
                },
                conv: Some(q.conv),
                contact: None,
                name: q.name.clone(),
                preview: HString::new(),
                time: 0,
            });
        let r = strip_row_rect(0);
        // The row being answered is always the focused one.
        let focused = true;
        p.cell(
            r,
            |h| {
                h.u8(2)
                    .str(&item.name)
                    .str(&item.preview)
                    .u32(item.time)
                    .u8(item.kind as u8)
                    .bool(focused);
                // The time column follows the wall clock's day.
                h.str(&format::list_time(now, item.time, ui.tz));
            },
            |c| draw_strip_row(c, r, &item, focused, now, ui.tz),
        );
        let gap = Rect::new(
            0,
            r.bottom() as u16,
            320,
            strip_area.bottom() as u16 - r.bottom() as u16,
        );
        p.cell(
            gap,
            |h| {
                h.u8(3);
            },
            |c| c.fill_rect(gap, BG),
        );
        p.cell(
            QUICK_FIELD,
            |h| {
                h.str(&q.text).str(&q.name).usize(q.max_text).u16(
                    embedded_graphics_core::prelude::IntoStorage::into_storage(q.accent),
                );
            },
            |c| draw_quick_field(c, q),
        );
        return;
    }
    let items = strip_items(ui);
    if items.is_empty() {
        let msg = if ui.loaded {
            "No messages or adverts yet"
        } else {
            ""
        };
        p.cell(
            strip_area,
            |h| {
                h.str(msg);
            },
            |c| {
                c.fill_rect(strip_area, BG);
                let r = strip_row_rect(0);
                widgets::label(c, Face::Small, 10, r.y as i32, r.h as i32, 300, msg, DIM);
            },
        );
        return;
    }
    for k in 0..STRIP_ROWS {
        let r = strip_row_rect(k);
        let focused = ui.home_focus == HomeFocus::Strip(k);
        match items.get(k) {
            Some(it) => p.cell(
                r,
                |h| {
                    h.u8(1)
                        .str(&it.name)
                        .str(&it.preview)
                        .u32(it.time)
                        .u8(it.kind as u8)
                        .bool(focused);
                    // The time column follows the wall clock's day.
                    h.str(&format::list_time(now, it.time, ui.tz));
                },
                |c| draw_strip_row(c, r, it, focused, now, ui.tz),
            ),
            None => p.cell(
                r,
                |h| {
                    h.u8(0);
                },
                |c| c.fill_rect(r, BG),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::HINT;

    #[test]
    fn the_grid_matches_the_spec() {
        // 4 px side margin, 6 px column gap, 4 px row gap, tiles in y 20..140.
        assert_eq!(tile_rect(0), Rect::new(4, 24, 100, 56));
        assert_eq!(tile_rect(2).right(), 316);
        assert_eq!(tile_rect(4).x, 110);
        assert_eq!(tile_rect(5).bottom(), 140);
        assert_eq!(strip_row_rect(0).y, 144);
        assert_eq!(strip_row_rect(2).bottom(), 222);
        assert!(QUICK_FIELD.bottom() <= HINT.y as u32);
        for i in 0..6 {
            let (t, s) = (tile_rect(i), summary_rect(i));
            assert_eq!(t.intersect(&s), Some(s), "summary inside tile {i}");
            assert!(t.w >= 28 && t.h >= 28);
        }
    }
}
