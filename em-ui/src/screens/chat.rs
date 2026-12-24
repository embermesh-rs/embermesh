//! The chat view: header, message history, compose field.
//!
//! While the node's clock is valid, a day divider ("Today", "Yesterday", a weekday within the
//! last week, else the date; UTC, like every time on this screen) sits above the first message
//! of each day. A divider is one more row of the history: it scrolls with the messages and is
//! drawn inside the same message-area cell, so it adds no redraws of its own. It trails the
//! message above it (it is the last row of that message), so the reader's place, the selection
//! and the touch targets stay on real messages.

use alloc::string::String;
use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;

use crate::canvas::Canvas;
use crate::font::Font;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{ConvId, Delivery, Message, Name};
use crate::paint::Paint;
use crate::text::{self, Face};
use crate::theme::{BG, CHANNELS, ERROR, FOCUS, HEADER, SURFACE, TEXT, TEXT2};
use crate::tz::Tz;
use crate::widgets::{self, rect};

/// The message area between the header and the compose field.
pub const VIEW: Rect = Rect::new(0, 44, 320, 162);
/// The compose field.
pub const COMPOSE: Rect = Rect::new(8, 210, 304, 26);
/// The compose strip's touch target: from the message area down to the panel edge palm margin.
pub const COMPOSE_HIT: Rect = Rect::new(0, VIEW.y + VIEW.h, 320, 32);
/// The back arrow's touch target in the header.
pub const BACK_HIT: Rect = crate::theme::BACK_HIT;
/// Rows are 14 to 24 px tall; a drag moves the history by this many pixels per row.
pub const DRAG_ROW_H: i32 = 16;
/// The "N new" pill is this far above the bottom of the message area ...
const PILL_BOTTOM_GAP: i32 = 24;
/// ... this tall ...
const PILL_H: i32 = 18;
/// ... and its touch target grows by this much above and below.
const PILL_HIT_GROW: i32 = 5;
/// Height of a meta row.
const META_H: u8 = 16;
/// Height of a text row.
const TEXT_H: u8 = 18;
/// Height of a note row.
const NOTE_H: u8 = 14;
/// Height of a day divider row.
const DAY_H: u8 = 20;
/// Space after the last row of a message.
const GAP: u8 = 6;
/// Text wrap width.
const WRAP_W: u32 = 304;
/// Messages loaded when a chat opens, and per request for older ones.
pub const PAGE: usize = 40;
/// Most messages kept loaded; a reload beyond this drops the oldest ones.
pub const MAX_LOADED: usize = 300;
/// Longest compose buffer; longer than any limit so "Too long" can show.
pub const COMPOSE_CAP: usize = 255;

/// Where keys go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    /// The message area: Up/Down scroll, Left goes back.
    Messages,
    /// The compose field.
    Compose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    Meta,
    Text {
        start: u16,
        end: u16,
    },
    NoPath,
    FailedHint,
    /// A day divider above the next message: that message's day number (days since 1970, UTC).
    Day(u32),
}

#[derive(Clone, Copy, Debug)]
struct Row {
    msg: u16,
    kind: RowKind,
    h: u8,
}

/// An open conversation.
#[derive(Clone, Debug)]
pub struct Chat {
    /// Which conversation.
    pub conv: ConvId,
    /// Name shown in the header.
    pub title: Name,
    /// Header right side: route or channel kind.
    pub route: heapless::String<24>,
    /// [`ChannelSummary::tag`](crate::model::ChannelSummary::tag) of an open channel.
    pub tag: Option<u32>,
    /// Accent colour.
    pub accent: Rgb565,
    /// Loaded messages, oldest first.
    pub msgs: Vec<Message>,
    rows: Vec<Row>,
    /// Rows hidden below the viewport (0 = pinned to the newest).
    pub scroll: usize,
    /// Key focus.
    pub focus: Focus,
    /// Compose text (ASCII, typed on the keyboard).
    pub compose: String,
    /// Caret position in bytes.
    pub cursor: usize,
    /// Most bytes the node accepts.
    pub max_text: usize,
    /// Messages that arrived while scrolled up.
    pub new_count: u16,
    /// No older messages exist.
    pub exhausted: bool,
    /// Today's day number in the chat's zone while the node's clock is valid; `None` draws no
    /// dividers.
    today: Option<u32>,
    /// The zone the day dividers and times are shown in.
    tz: Tz,
}

impl Chat {
    /// A chat with no messages loaded yet.
    pub fn new(conv: ConvId, title: Name, accent: Rgb565, max_text: usize) -> Self {
        Chat {
            conv,
            title,
            route: heapless::String::new(),
            tag: None,
            accent,
            msgs: Vec::new(),
            rows: Vec::new(),
            scroll: 0,
            focus: Focus::Messages,
            compose: String::new(),
            cursor: 0,
            max_text,
            new_count: 0,
            exhausted: false,
            today: None,
            tz: Tz::UTC,
        }
    }

    /// Test hook: the number of day divider rows.
    #[cfg(test)]
    pub(crate) fn day_rows(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| matches!(r.kind, RowKind::Day(_)))
            .count()
    }

    /// Test hook: the day numbers of the divider rows, top to bottom.
    #[cfg(test)]
    pub(crate) fn divider_days(&self) -> Vec<u32> {
        self.rows
            .iter()
            .filter_map(|r| match r.kind {
                RowKind::Day(d) => Some(d),
                _ => None,
            })
            .collect()
    }

    /// Today's day number while the clock is valid (`None`: no clock, no day dividers).
    pub fn today(&self) -> Option<u32> {
        self.today
    }

    /// Sets today's day number (from the node's clock; `None` without one). The rows are laid
    /// out again only when the day changed, keeping the reader's place.
    pub fn set_today(&mut self, today: Option<u32>) {
        if self.today == today {
            return;
        }
        let anchor = self.anchor();
        self.today = today;
        self.relayout();
        self.restore_anchor(anchor);
    }

    /// Sets the time zone of the dividers and times; the rows are laid out again (keeping the
    /// reader's place) when it changed.
    pub fn set_tz(&mut self, tz: Tz) {
        if self.tz == tz {
            return;
        }
        let anchor = self.anchor();
        self.tz = tz;
        self.relayout();
        self.restore_anchor(anchor);
    }

    /// Rebuilds the row list from the messages.
    fn relayout(&mut self) {
        self.rows.clear();
        let body = Face::Body.font();
        // The latest day shown so far.
        let mut prev_day: Option<u32> = None;
        for (mi, m) in self.msgs.iter().enumerate() {
            let mi16 = mi.min(u16::MAX as usize) as u16;
            // A divider where the day moves forward; a message without a time (0) starts no new
            // day. Messages come in arrival order with their senders' times: one from a sender
            // whose clock is wrong (a day in 2023 between two of today) gets no divider, so the
            // list does not read "Today", "2023", "Today". A day after today (a clock ahead)
            // starts none either: it would hold back the dividers of every later message.
            if let Some(today) = self.today
                && m.time != 0
            {
                let day = format::day_of(m.time, self.tz);
                if day <= today && prev_day.is_none_or(|p| day > p) {
                    // It trails the message above (the first loaded message has none: its own).
                    self.rows.push(Row {
                        msg: mi16.saturating_sub(1),
                        kind: RowKind::Day(day),
                        h: DAY_H,
                    });
                    prev_day = Some(day);
                }
            }
            self.rows.push(Row {
                msg: mi16,
                kind: RowKind::Meta,
                h: META_H,
            });
            let rows = &mut self.rows;
            text::wrap(&body, &m.text, WRAP_W, &mut |r| {
                rows.push(Row {
                    msg: mi16,
                    kind: RowKind::Text {
                        start: r.start as u16,
                        end: r.end as u16,
                    },
                    h: TEXT_H,
                });
            });
            if m.sent_as_flood {
                rows.push(Row {
                    msg: mi16,
                    kind: RowKind::NoPath,
                    h: NOTE_H,
                });
            }
            if m.delivery == Some(Delivery::Failed) {
                rows.push(Row {
                    msg: mi16,
                    kind: RowKind::FailedHint,
                    h: NOTE_H,
                });
            }
            if let Some(last) = self.rows.last_mut() {
                last.h += GAP;
            }
        }
        self.scroll = self.scroll.min(self.max_scroll());
    }

    /// Replaces the loaded messages (oldest first), keeping the reader's place when scrolled up.
    pub fn set_messages(&mut self, msgs: Vec<Message>) {
        let anchor = self.anchor();
        self.msgs = msgs;
        self.relayout();
        self.restore_anchor(anchor);
    }

    /// Scrolls back to `anchor` (taken by [`Chat::anchor`] before a relayout) when scrolled up.
    fn restore_anchor(&mut self, anchor: Option<(crate::model::MsgId, usize)>) {
        if self.scroll > 0 {
            self.scroll = match anchor.and_then(|(id, off)| self.find_row(id, off)) {
                Some(row) => self.rows.len() - 1 - row,
                None => self.scroll,
            };
            self.scroll = self.scroll.min(self.max_scroll());
        }
    }

    /// Prepends older messages (oldest first). The bottom-anchored scroll stays valid.
    pub fn prepend(&mut self, mut older: Vec<Message>, wanted: usize) {
        if older.len() < wanted {
            self.exhausted = true;
        }
        older.append(&mut self.msgs);
        self.msgs = older;
        self.relayout();
    }

    /// The message at the bottom of the viewport and the row offset inside it.
    fn anchor(&self) -> Option<(crate::model::MsgId, usize)> {
        let idx = self.rows.len().checked_sub(1)?.checked_sub(self.scroll)?;
        let row = self.rows.get(idx)?;
        let first = self.rows.iter().position(|r| r.msg == row.msg)?;
        Some((self.msgs.get(row.msg as usize)?.id, idx - first))
    }

    fn find_row(&self, id: crate::model::MsgId, off: usize) -> Option<usize> {
        let mi = self.msgs.iter().position(|m| m.id == id)?;
        let first = self.rows.iter().position(|r| r.msg as usize == mi)?;
        let count = self.rows.iter().filter(|r| r.msg as usize == mi).count();
        Some(first + off.min(count - 1))
    }

    /// Largest useful scroll: the oldest loaded row at the top of the viewport.
    pub fn max_scroll(&self) -> usize {
        let mut used = 0u32;
        let mut fit = 0usize;
        for (i, r) in self.rows.iter().enumerate() {
            used += r.h as u32;
            if used > VIEW.h as u32 {
                break;
            }
            fit = i;
        }
        self.rows.len().saturating_sub(1).saturating_sub(fit)
    }

    /// Scrolls so the first of the newest `unread` messages is at the top of the viewport.
    pub fn scroll_to_first_unread(&mut self, unread: usize) {
        self.scroll = 0;
        if unread == 0 || unread > self.msgs.len() {
            return;
        }
        let mi = self.msgs.len() - unread;
        let Some(mut first) = self.rows.iter().position(|r| r.msg as usize == mi) else {
            return;
        };
        // Show the day divider above it too.
        if first > 0 && matches!(self.rows[first - 1].kind, RowKind::Day(_)) {
            first -= 1;
        }
        // Last row that still fits when `first` is the top row.
        let mut used = 0u32;
        let mut last = first;
        for (i, r) in self.rows.iter().enumerate().skip(first) {
            used += r.h as u32;
            if used > VIEW.h as u32 {
                break;
            }
            last = i;
        }
        self.scroll = (self.rows.len() - 1 - last).min(self.max_scroll());
    }

    /// Visible rows: `(first, last, y of first)`.
    fn visible(&self) -> Option<(usize, usize, i32)> {
        let last = self.rows.len().checked_sub(1)?.checked_sub(self.scroll)?;
        let mut used = 0i32;
        let mut first = last + 1;
        for i in (0..=last).rev() {
            let h = self.rows[i].h as i32;
            if used + h > VIEW.h as i32 {
                break;
            }
            used += h;
            first = i;
        }
        if first > last {
            return None;
        }
        Some((first, last, VIEW.bottom() as i32 - used))
    }

    /// The index into [`Chat::msgs`] of the message drawn at screen row `y`, if any: all rows of a
    /// message (meta, text, notes and the gap below) count. The gap above the oldest visible
    /// row belongs to no message.
    pub fn message_at(&self, y: u16) -> Option<usize> {
        let (first, last, mut top) = self.visible()?;
        let y = y as i32;
        for row in &self.rows[first..=last] {
            let bottom = top + row.h as i32;
            if y >= top && y < bottom {
                // A day divider is no message.
                return (!matches!(row.kind, RowKind::Day(_))).then_some(row.msg as usize);
            }
            top = bottom;
        }
        None
    }

    /// The "N new" pill: its drawn rectangle and text, while it is shown.
    pub fn pill(&self) -> Option<(Rect, heapless::String<32>)> {
        if self.msgs.is_empty()
            || self.visible().is_none()
            || self.new_count == 0
            || self.scroll == 0
        {
            return None;
        }
        let s = if self.new_count == 1 {
            fmt!(32, "\u{2193} 1 new message")
        } else {
            fmt!(32, "\u{2193} {} new messages", self.new_count)
        };
        let w = text::width(&Face::Small.font(), &s) as i32 + 20;
        let r = rect(
            (320 - w) / 2,
            VIEW.bottom() as i32 - PILL_BOTTOM_GAP,
            w,
            PILL_H,
        );
        Some((r, s))
    }

    /// True when (`x`, `y`) is on the pill or within its touch margin above and below.
    pub fn pill_hit(&self, x: u16, y: u16) -> bool {
        self.pill().is_some_and(|(r, _)| {
            let top = r.y as i32 - PILL_HIT_GROW;
            let (x, y) = (x as i32, y as i32);
            x >= r.x as i32
                && x < r.right() as i32
                && y >= top
                && y < r.bottom() as i32 + PILL_HIT_GROW
        })
    }

    /// The message the click action applies to: the one at the bottom of the viewport.
    pub fn selected(&self) -> Option<&Message> {
        let (_, last, _) = self.visible()?;
        self.msgs.get(self.rows[last].msg as usize)
    }

    /// Scrolls by `d` rows (positive = older). Returns true when it moved.
    pub fn scroll_by(&mut self, d: isize) -> bool {
        let new = self.scroll.saturating_add_signed(d).min(self.max_scroll());
        let moved = new != self.scroll;
        self.scroll = new;
        moved
    }

    /// True when the view shows the newest message.
    pub fn pinned(&self) -> bool {
        self.scroll == 0
    }

    /// Inserts an ASCII character at the caret. Returns false when the buffer is full.
    pub fn insert(&mut self, b: u8) -> bool {
        if self.compose.len() >= COMPOSE_CAP || !(0x20..=0x7E).contains(&b) {
            return false;
        }
        self.compose.insert(self.cursor, b as char);
        self.cursor += 1;
        true
    }

    /// Erases the byte before the caret. Returns false when there was nothing to erase.
    pub fn erase(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        self.compose.remove(self.cursor);
        true
    }

    /// Moves the caret by one byte.
    pub fn move_cursor(&mut self, d: i8) {
        let n = self.compose.len();
        self.cursor = if d < 0 {
            self.cursor.saturating_sub(1)
        } else {
            (self.cursor + 1).min(n)
        };
    }

    /// True when the compose text exceeds the node's limit.
    pub fn too_long(&self) -> bool {
        self.compose.len() > self.max_text
    }
}

fn delivery_word(d: Delivery) -> (&'static str, Rgb565) {
    match d {
        Delivery::Sending => ("Sending", TEXT2),
        Delivery::Sent => ("Sent", TEXT2),
        Delivery::Repeated => ("Repeated", TEXT2),
        Delivery::Acked => ("Acked", CHANNELS),
        Delivery::Failed => ("Failed", ERROR),
    }
}

fn draw_messages(c: &mut Canvas<'_>, chat: &Chat, focused_zone: bool) {
    c.fill_rect(VIEW, BG);
    if chat.msgs.is_empty() {
        widgets::paragraph_center(
            c,
            Face::Body,
            VIEW,
            "No messages yet. Type below and press Enter.",
            TEXT2,
        );
        return;
    }
    let Some((first, last, mut y)) = chat.visible() else {
        return;
    };
    let small = Face::Small.font();
    let body = Face::Body.font();
    let selected_msg = chat.rows[last].msg;
    for row in &chat.rows[first..=last] {
        let Some(m) = chat.msgs.get(row.msg as usize) else {
            y += row.h as i32;
            continue;
        };
        if focused_zone && row.msg == selected_msg && !matches!(row.kind, RowKind::Day(_)) {
            c.fill_rect(rect(0, y, 2, row.h as i32), chat.accent);
        }
        match row.kind {
            RowKind::Day(day) => draw_day(c, &small, y, day, chat.today),
            RowKind::Meta => {
                let base = text::baseline_in(&small, y, META_H as i32);
                let left = if m.outgoing {
                    Some((if m.via_app { "You via phone" } else { "You" }, chat.accent))
                } else if !m.sender.is_empty() {
                    Some((m.sender.as_str(), TEXT))
                } else {
                    None
                };
                let mut right_w = 0;
                let t = format::hhmm(m.time, chat.tz);
                let word = m.delivery.map(delivery_word);
                let mut right = fmt!(24, "{t}");
                if let Some((w, _)) = word {
                    let _ = right.push_str("  ");
                    let _ = right.push_str(w);
                }
                right_w += text::width(&small, &right) as i32;
                let rx = 312 - right_w;
                if let Some((s, col)) = left {
                    text::draw_ellipsized(c, &small, 8, base, s, (rx - 16).max(0) as u32, col);
                }
                text::draw(c, &small, rx, base, &t, TEXT2);
                if let Some((w, col)) = word {
                    let wx = rx + text::width(&small, &t) as i32 + text::width(&small, "  ") as i32;
                    text::draw(c, &small, wx, base, w, col);
                }
            }
            RowKind::Text { start, end } => {
                let base = text::baseline_in(&body, y, TEXT_H as i32);
                let line = m.text.get(start as usize..end as usize).unwrap_or("");
                text::draw(c, &body, 8, base, line, TEXT);
            }
            RowKind::NoPath => {
                let base = text::baseline_in(&small, y, NOTE_H as i32);
                text::draw(c, &small, 8, base, "No path. Sent as flood.", TEXT2);
            }
            RowKind::FailedHint => {
                let base = text::baseline_in(&small, y, NOTE_H as i32);
                text::draw(c, &small, 8, base, "Failed. Click to retry", ERROR);
            }
        }
        y += row.h as i32;
    }
    if let Some((r, s)) = chat.pill() {
        c.fill_rect(r, chat.accent);
        widgets::label_center(c, Face::Small, r, &s, BG);
    }
}

/// A day divider: the label centred between two hairlines.
fn draw_day(c: &mut Canvas<'_>, small: &Font<'_>, y: i32, day: u32, today: Option<u32>) {
    let Some(today) = today else {
        return;
    };
    let label = format::day_label(today.saturating_mul(86_400), day.saturating_mul(86_400));
    let w = text::width(small, &label) as i32;
    let x = (320 - w) / 2;
    let mid = y + (DAY_H as i32 - 2) / 2;
    c.fill_rect(rect(8, mid, (x - 16).max(0), 1), FOCUS);
    c.fill_rect(rect(x + w + 8, mid, (304 - x - w).max(0), 1), FOCUS);
    let base = text::baseline_in(small, y, DAY_H as i32 - 2);
    text::draw(c, small, x, base, &label, TEXT2);
}

fn draw_compose(c: &mut Canvas<'_>, chat: &Chat) {
    let focused = chat.focus == Focus::Compose;
    c.fill_rect(COMPOSE, SURFACE);
    if focused {
        widgets::outline(c, COMPOSE, chat.accent);
    }
    let small = Face::Small.font();
    let body = Face::Body.font();
    let (counter, ccol) = if chat.too_long() {
        (fmt!(16, "Too long"), ERROR)
    } else {
        (fmt!(16, "{}/{}", chat.compose.len(), chat.max_text), TEXT2)
    };
    let cw = text::width(&small, &counter) as i32;
    let cbase = text::baseline_in(&small, COMPOSE.y as i32, COMPOSE.h as i32);
    text::draw(
        c,
        &small,
        COMPOSE.right() as i32 - 8 - cw,
        cbase,
        &counter,
        ccol,
    );
    let x0 = COMPOSE.x as i32 + 8;
    let avail = (COMPOSE.right() as i32 - 8 - cw - 8 - x0).max(0) as u32;
    let base = text::baseline_in(&body, COMPOSE.y as i32, COMPOSE.h as i32);
    if chat.compose.is_empty() {
        let hint = fmt!(48, "Message {}", chat.title);
        text::draw_ellipsized(c, &body, x0, base, &hint, avail, TEXT2);
        if focused {
            c.fill_rect(rect(x0, COMPOSE.y as i32 + 5, 1, 16), TEXT);
        }
        return;
    }
    // Show the tail that ends at the caret when the text is wider than the field.
    let upto = &chat.compose[..chat.cursor.min(chat.compose.len())];
    let mut start = upto.len();
    let mut w = 0u32;
    for (i, ch) in upto.char_indices().rev() {
        let a = body.advance_q4(ch).div_ceil(16);
        if w + a > avail.saturating_sub(2) {
            break;
        }
        w += a;
        start = i;
    }
    let before = &chat.compose[start..chat.cursor];
    let rest_start = start;
    let old = c.set_clip(rect(x0, COMPOSE.y as i32, avail as i32, COMPOSE.h as i32));
    text::draw(c, &body, x0, base, &chat.compose[rest_start..], TEXT);
    if focused {
        let cx = x0 + text::width(&body, before) as i32;
        c.fill_rect(rect(cx, COMPOSE.y as i32 + 5, 1, 16), TEXT);
    }
    c.restore_clip(old);
}

/// Paints the chat: header, messages, compose.
pub fn paint(p: &mut Paint<'_, '_>, chat: &Chat) {
    // Header.
    p.cell(
        HEADER,
        |h| {
            h.str(&chat.title).str(&chat.route);
        },
        |c| {
            c.fill_rect(HEADER, SURFACE);
            crate::screens::section::chevron(
                c,
                8,
                HEADER.y as i32 + (HEADER.h as i32 - 2) / 2,
                chat.accent,
            );
            let rw = text::width(&Face::Small.font(), &chat.route) as i32;
            widgets::label(
                c,
                Face::BodyBold,
                28,
                HEADER.y as i32,
                HEADER.h as i32 - 2,
                320 - 28 - 12 - rw - 8,
                &chat.title,
                TEXT,
            );
            widgets::label_right(
                c,
                Face::Small,
                312,
                HEADER.y as i32,
                HEADER.h as i32 - 2,
                200,
                &chat.route,
                TEXT2,
            );
            c.fill_rect(Rect::new(0, HEADER.y + HEADER.h - 2, 320, 2), chat.accent);
        },
    );
    // Messages: hash only what is visible.
    let zone = chat.focus == Focus::Messages;
    p.cell(
        VIEW,
        |h| {
            h.usize(chat.scroll)
                .u32(chat.today.unwrap_or(u32::MAX))
                .u16(chat.new_count)
                .bool(zone)
                .usize(chat.msgs.len());
            if let Some((first, last, _)) = chat.visible() {
                let mut seen = u16::MAX;
                for r in &chat.rows[first..=last] {
                    if r.msg == seen {
                        continue;
                    }
                    seen = r.msg;
                    if let Some(m) = chat.msgs.get(r.msg as usize) {
                        h.u32(m.id.0)
                            .u32(chat.tz.to_local(m.time))
                            .str(&m.text)
                            .str(&m.sender)
                            .bool(m.outgoing)
                            .bool(m.sent_as_flood)
                            .bool(m.via_app)
                            .u8(m.delivery.map_or(9, |d| d as u8));
                    }
                }
                h.usize(first).usize(last);
            }
        },
        |c| draw_messages(c, chat, zone),
    );
    p.cell(
        COMPOSE,
        |h| {
            h.str(&chat.compose)
                .usize(chat.cursor)
                .usize(chat.max_text)
                .bool(chat.focus == Focus::Compose)
                .str(&chat.title);
        },
        |c| draw_compose(c, chat),
    );
}

/// Title for the header of a conversation we know nothing else about.
pub fn fallback_title() -> Name {
    let mut n = Name::new();
    let _ = n.push_str("Chat");
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MsgId, Route};
    use crate::theme;

    fn msg(id: u32, text: &str, outgoing: bool) -> Message {
        let mut t = heapless::String::new();
        let _ = t.push_str(text);
        Message {
            id: MsgId(id),
            conv: ConvId::Channel(0),
            outgoing,
            sender: Name::new(),
            time: 1_700_000_000 + id,
            text: t,
            delivery: outgoing.then_some(Delivery::Sent),
            route: Route::Unknown,
            snr_x4: None,
            sent_as_flood: false,
            via_app: false,
            other_channel: false,
            #[cfg(feature = "apps")]
            by_card_app: false,
        }
    }

    fn chat_with(n: u32) -> Chat {
        let mut c = Chat::new(ConvId::Channel(0), fallback_title(), theme::CHATS, 160);
        c.set_messages((0..n).map(|i| msg(i, "hello there", i % 2 == 0)).collect());
        c
    }

    #[test]
    fn scroll_is_bounded_and_anchored() {
        let mut c = chat_with(30);
        assert_eq!(c.scroll, 0);
        assert!(!c.scroll_by(-1), "already at the newest");
        for _ in 0..1000 {
            c.scroll_by(1);
        }
        assert_eq!(c.scroll, c.max_scroll());
        assert!(c.max_scroll() > 0);
        // Scroll up a little, then a new message arrives: the reader keeps their place.
        c.scroll = 3;
        let before = c.selected().map(|m| m.id);
        let mut msgs = c.msgs.clone();
        msgs.push(msg(99, "new", false));
        c.set_messages(msgs);
        assert_eq!(c.selected().map(|m| m.id), before);
        assert!(c.scroll > 3);
        // Pinned view stays pinned.
        let mut c = chat_with(5);
        let mut msgs = c.msgs.clone();
        msgs.push(msg(99, "new", false));
        c.set_messages(msgs);
        assert_eq!(c.scroll, 0);
    }

    #[test]
    fn short_history_cannot_scroll() {
        let mut c = chat_with(2);
        assert_eq!(c.max_scroll(), 0);
        assert!(!c.scroll_by(1));
        let c = chat_with(0);
        assert!(c.selected().is_none());
        assert_eq!(c.max_scroll(), 0);
    }

    #[test]
    fn opens_at_first_unread() {
        let mut c = chat_with(30);
        c.scroll_to_first_unread(3);
        assert_eq!(
            c.scroll, 0,
            "three unread fit below the fold of the viewport"
        );
        c.scroll_to_first_unread(25);
        assert!(c.scroll > 0);
        c.scroll_to_first_unread(500);
        assert_eq!(c.scroll, 0);
    }

    #[test]
    fn prepend_marks_exhaustion() {
        let mut c = chat_with(5);
        c.prepend(Vec::new(), PAGE);
        assert!(c.exhausted);
        let mut c = chat_with(5);
        c.prepend(alloc::vec![msg(100, "old", false)], 1);
        assert!(!c.exhausted);
        assert_eq!(c.msgs.len(), 6);
    }

    #[test]
    fn compose_editing() {
        let mut c = chat_with(0);
        assert!(!c.erase());
        for b in b"hello" {
            assert!(c.insert(*b));
        }
        c.move_cursor(-1);
        c.insert(b'X');
        assert_eq!(c.compose, "hellXo");
        assert!(c.erase());
        assert_eq!(c.compose, "hello");
        c.move_cursor(1);
        c.move_cursor(1);
        assert_eq!(c.cursor, 5);
        assert!(!c.insert(0x07));
        for _ in 0..400 {
            c.insert(b'a');
        }
        assert_eq!(c.compose.len(), COMPOSE_CAP);
        assert!(c.too_long());
    }
}
