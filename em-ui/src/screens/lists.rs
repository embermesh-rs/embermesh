//! The Chats and Contacts sections of the COARSE UI: one row layout, two data sources.
//!
//! Chats merges the conversations and the channels (a channel with no messages yet is listed
//! after the conversations), with an All / DMs / Channels filter in the header. Contacts has an
//! All / Rpt / Comp / Room filter. Typing narrows either list by name.

use alloc::string::String;
use alloc::vec::Vec;

use heapless::String as HString;

use crate::app::{Section, Ui};
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{
    ChannelKind, ChannelSummary, ContactKind, ContactSummary, ConvKind, ConvSummary, PathInfo,
};
use crate::paint::Paint;
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTENT, ROW_H, ROWS, TEXT, TEXT2};
use crate::tz::Tz;
use crate::widgets::{self, rect};

/// Selection, scroll offset and filter of one list.
#[derive(Clone, Debug, Default)]
pub struct ListState {
    /// Selected position among the visible (filtered) items.
    pub sel: usize,
    /// First visible position.
    pub top: usize,
    /// Filter text typed so far.
    pub filter: String,
    /// Indices into the data of the items passing the filter, in order. For Chats an index past
    /// the conversations is a channel: `convs.len() + i` is `channels[i]`.
    pub visible: Vec<u16>,
    /// The chosen header filter pill (0 = All).
    pub kind: usize,
    /// The keyboard focus is on the header pills instead of the rows.
    pub on_pills: bool,
}

impl ListState {
    /// Number of items shown.
    pub fn len(&self) -> usize {
        self.visible.len()
    }

    /// True when no item is shown.
    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    /// Keeps `sel` inside the list and `top` so the selection is on screen.
    pub fn clamp(&mut self) {
        let n = self.len();
        self.sel = self.sel.min(n.saturating_sub(1));
        if self.sel < self.top {
            self.top = self.sel;
        }
        if self.sel >= self.top + ROWS {
            self.top = self.sel + 1 - ROWS;
        }
        self.top = self.top.min(n.saturating_sub(ROWS));
    }

    /// Moves the selection by `d` rows without wrapping.
    pub fn step(&mut self, d: isize) {
        let n = self.len();
        if n == 0 {
            return;
        }
        self.sel = self.sel.saturating_add_signed(d).min(n - 1);
        self.clamp();
    }

    /// Scrolls the window by `d` rows (positive = later items) without moving past either end,
    /// and pulls the selection into the window, so the clamp invariant holds.
    pub fn scroll_top(&mut self, d: isize) {
        let max = self.len().saturating_sub(ROWS);
        self.top = self.top.saturating_add_signed(d).min(max);
        self.sel = self.sel.clamp(self.top, self.top + ROWS - 1);
        self.clamp();
    }

    /// The position (among the visible items) of the row under screen row `row` (0-based from the
    /// top of the list area), when one is drawn there.
    pub fn pos_at_row(&self, row: usize) -> Option<usize> {
        let pos = self.top + row;
        (row < ROWS && pos < self.len()).then_some(pos)
    }

    /// Pages down by one screen, stopping at the last item.
    pub fn page_down(&mut self) {
        self.step(ROWS as isize);
    }

    /// The data index of the selected item.
    pub fn selected(&self) -> Option<usize> {
        self.visible.get(self.sel).map(|&i| i as usize)
    }
}

/// The drawn rectangle of list row `row` (0-based from the top of the list area).
pub fn row_rect(row: usize) -> Rect {
    Rect::new(0, CONTENT.y + row as u16 * ROW_H, 317, ROW_H)
}

/// The touch target of a list row: the full width, so the scrollbar column counts too.
pub fn row_hit(row: usize) -> Rect {
    Rect::new(0, CONTENT.y + row as u16 * ROW_H, 320, ROW_H)
}

/// ASCII case-insensitive substring match; an empty filter matches everything.
pub fn matches(name: &str, filter: &str) -> bool {
    if filter.is_empty() {
        return true;
    }
    let (n, f) = (name.as_bytes(), filter.as_bytes());
    n.windows(f.len()).any(|w| w.eq_ignore_ascii_case(f))
}

/// What one row shows, computed once for hashing and drawing.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RowView {
    title: HString<40>,
    tag: HString<12>,
    right: HString<12>,
    line2: HString<64>,
    unread: u16,
}

pub(crate) fn contact_kind_word(k: ContactKind) -> &'static str {
    match k {
        ContactKind::Companion => "Companion",
        ContactKind::Repeater => "Repeater",
        ContactKind::Room => "Room",
        ContactKind::Sensor => "Sensor",
        ContactKind::Unknown => "Unknown",
    }
}

fn channel_kind_word(k: ChannelKind) -> &'static str {
    match k {
        ChannelKind::Public => "Public",
        ChannelKind::Hashtag => "Hashtag",
        ChannelKind::Private => "Private",
    }
}

/// `direct`, `2 hops`, `1 hop`, `path unknown`.
pub fn path_word(p: PathInfo) -> HString<16> {
    match p {
        PathInfo::Direct => fmt!(16, "direct"),
        PathInfo::Hops(1) => fmt!(16, "1 hop"),
        PathInfo::Hops(n) => fmt!(16, "{n} hops"),
        PathInfo::Unknown => fmt!(16, "path unknown"),
    }
}

fn chat_row(c: &ConvSummary, now: Option<u32>, tz: Tz) -> RowView {
    let tag = match c.kind {
        ConvKind::Dm(ContactKind::Companion) | ConvKind::Dm(ContactKind::Unknown) => "DM",
        ConvKind::Dm(k) => contact_kind_word(k),
        ConvKind::Channel(k) => channel_kind_word(k),
    };
    let tag = if tag.eq_ignore_ascii_case(&c.name) {
        ""
    } else {
        tag
    };
    let line2 = if c.preview.is_empty() {
        HString::new()
    } else if c.preview_from_me {
        fmt!(64, "You: {}", c.preview)
    } else if !c.preview_sender.is_empty() && matches!(c.kind, ConvKind::Channel(_)) {
        fmt!(64, "{}: {}", c.preview_sender, c.preview)
    } else {
        fmt!(64, "{}", c.preview)
    };
    RowView {
        title: fmt!(40, "{}", c.name),
        tag: fmt!(12, "{tag}"),
        right: format::list_time(now, c.last_time, tz),
        line2,
        unread: c.unread,
    }
}

fn contact_row(c: &ContactSummary, age_s: Option<u32>) -> RowView {
    RowView {
        title: fmt!(40, "{}", c.name),
        tag: fmt!(12, "{}", contact_kind_word(c.kind)),
        right: fmt!(12, "{}", format::age(age_s)),
        line2: fmt!(64, "{}", path_word(c.path)),
        unread: 0,
    }
}

/// A channel without messages yet, listed in Chats after the conversations.
fn channel_row(c: &ChannelSummary) -> RowView {
    RowView {
        title: fmt!(40, "{}", c.name),
        tag: fmt!(12, "{}", channel_kind_word(c.kind)),
        right: HString::new(),
        line2: fmt!(64, "No messages yet"),
        unread: c.unread,
    }
}

/// Labels of the Chats filter pills.
pub const CHAT_KINDS: [&str; 3] = ["All", "DMs", "Channels"];
/// Labels of the Contacts filter pills.
pub const CONTACT_KINDS: [&str; 4] = ["All", "Rpt", "Comp", "Room"];

/// The filter pill labels of a list section.
pub fn kinds(section: Section) -> &'static [&'static str] {
    match section {
        Section::Contacts => &CONTACT_KINDS,
        _ => &CHAT_KINDS,
    }
}

/// True when a conversation passes Chats filter pill `kind`.
pub fn chat_kind_matches(id: crate::model::ConvId, kind: usize) -> bool {
    match kind {
        1 => matches!(id, crate::model::ConvId::Dm(_)),
        2 => matches!(id, crate::model::ConvId::Channel(_)),
        _ => true,
    }
}

/// True when a contact passes Contacts filter pill `kind`.
pub fn contact_kind_matches(k: ContactKind, kind: usize) -> bool {
    match kind {
        1 => k == ContactKind::Repeater,
        2 => k == ContactKind::Companion,
        3 => k == ContactKind::Room,
        _ => true,
    }
}

fn row_view(ui: &Ui, section: Section, data_idx: usize) -> Option<RowView> {
    let now = ui.now_unix();
    match section {
        Section::Chats => match ui.convs.get(data_idx) {
            Some(c) => Some(chat_row(c, now, ui.tz)),
            None => ui.channels.get(data_idx - ui.convs.len()).map(channel_row),
        },
        Section::Contacts => ui.contacts.get(data_idx).map(|c| {
            let age = c
                .last_heard_age_s
                .map(|a| a.saturating_add(ui.now_ms.wrapping_sub(ui.contacts_at_ms) / 1000));
            contact_row(c, age)
        }),
        _ => None,
    }
}

fn draw_row(
    c: &mut crate::canvas::Canvas<'_>,
    r: Rect,
    v: &RowView,
    focused: bool,
    accent: embedded_graphics_core::pixelcolor::Rgb565,
) {
    widgets::row_frame(c, r, focused, accent);
    let (x0, y0) = (r.x as i32, r.y as i32);
    let small = Face::Small.font();
    if v.unread > 0 {
        c.fill_rect(rect(x0 + 4, y0 + 8, 4, 4), accent);
    }
    // Right column: time on line 1, badge on line 2.
    let right_edge = r.right() as i32 - 8;
    let right_w = text::width(&small, &v.right) as i32;
    if !v.right.is_empty() {
        let base = y0 + 15;
        text::draw(c, &small, right_edge - right_w, base, &v.right, TEXT2);
    }
    let tag_w = if v.tag.is_empty() {
        0
    } else {
        text::width(&small, &v.tag) as i32 + 6
    };
    let title_face = if v.unread > 0 {
        Face::BodyBold
    } else {
        Face::Body
    };
    let title_max = right_edge - 8 - if right_w > 0 { right_w + 8 } else { 0 } - tag_w - 8;
    let tf = title_face.font();
    let end = text::draw_ellipsized(c, &tf, 12, y0 + 15, &v.title, title_max.max(0) as u32, TEXT);
    if tag_w > 0 {
        text::draw(c, &small, end + 6, y0 + 15, &v.tag, TEXT2);
    }
    let mut line2_right = right_edge;
    if v.unread > 0 {
        let w = widgets::badge(c, right_edge, y0 + 19, 14, v.unread, accent);
        line2_right -= w + 6;
    }
    text::draw_ellipsized(
        c,
        &small,
        12,
        y0 + 31,
        &v.line2,
        (line2_right - 12).max(0) as u32,
        TEXT2,
    );
}

/// What the empty list says.
fn empty_text(section: Section, filter: &str, kind: usize) -> String {
    let what = match section {
        Section::Chats => "chats",
        _ => "contacts",
    };
    if !filter.is_empty() {
        return alloc::format!("No {what} match '{filter}'. Backspace clears.");
    }
    if kind > 0 {
        return alloc::format!("No {what} of this kind. Press , or . to change the filter.");
    }
    String::from(match section {
        Section::Chats => {
            "No conversations yet. Open Contacts and press Enter on a name to start one."
        }
        _ => "No contacts yet. Send an advert from Radio and wait for others to answer.",
    })
}

/// Paints a list section's content (the header is painted by the caller).
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>, section: Section) {
    let ls = &ui.lists[section.list_index()];
    let accent = section.accent();
    if !ui.loaded {
        for i in 0..3u16 {
            let r = Rect::new(0, CONTENT.y + i * ROW_H, 317, ROW_H);
            p.cell(
                r,
                |h| {
                    h.u8(1);
                },
                |c| {
                    c.fill_rect(r, BG);
                    c.fill_rect(rect(12, r.y as i32 + 8, 120, 10), theme::SURFACE);
                    c.fill_rect(rect(12, r.y as i32 + 23, 200, 8), theme::SURFACE);
                },
            );
        }
        return;
    }
    if ls.is_empty() {
        let msg = empty_text(section, &ls.filter, ls.kind);
        p.cell(
            CONTENT,
            |h| {
                h.str(&msg);
            },
            |c| {
                c.fill_rect(CONTENT, BG);
                widgets::paragraph_center(c, Face::Body, CONTENT, &msg, TEXT2);
            },
        );
        return;
    }
    for row in 0..ROWS {
        let pos = ls.top + row;
        let Some(&di) = ls.visible.get(pos) else {
            break;
        };
        let Some(v) = row_view(ui, section, di as usize) else {
            continue;
        };
        let focused = pos == ls.sel && !ls.on_pills;
        let r = row_rect(row);
        p.cell(
            r,
            |h| {
                h.str(&v.title)
                    .str(&v.tag)
                    .str(&v.right)
                    .str(&v.line2)
                    .u16(v.unread)
                    .bool(focused);
            },
            |c| draw_row(c, r, &v, focused, accent),
        );
    }
    let sb = Rect::new(317, CONTENT.y, 3, CONTENT.h);
    let (n, top) = (ls.len(), ls.top);
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(top);
        },
        |c| widgets::scrollbar(c, sb, n, top, ROWS, accent),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(n: usize) -> ListState {
        ListState {
            visible: (0..n as u16).collect(),
            ..ListState::default()
        }
    }

    #[test]
    fn selection_scrolls_without_wrapping() {
        let mut l = state(12);
        l.step(-1);
        assert_eq!((l.sel, l.top), (0, 0));
        for _ in 0..5 {
            l.step(1);
        }
        assert_eq!((l.sel, l.top), (5, 1));
        l.page_down();
        assert_eq!((l.sel, l.top), (10, 6));
        l.page_down();
        assert_eq!((l.sel, l.top), (11, 7));
        l.step(100);
        assert_eq!(l.sel, 11);
        l.step(-100);
        assert_eq!((l.sel, l.top), (0, 0));
    }

    #[test]
    fn clamp_survives_shrinking_and_empty() {
        let mut l = state(12);
        l.step(11);
        l.visible.truncate(3);
        l.clamp();
        assert_eq!((l.sel, l.top), (2, 0));
        l.visible.clear();
        l.clamp();
        l.step(1);
        assert_eq!((l.sel, l.top, l.selected()), (0, 0, None));
    }

    #[test]
    fn scroll_top_clamps_and_keeps_the_selection_inside() {
        let mut l = state(12);
        l.step(100);
        assert_eq!((l.sel, l.top), (11, 7));
        l.scroll_top(-5);
        assert_eq!((l.sel, l.top), (6, 2), "selection pulled into top..top+4");
        l.scroll_top(-100);
        assert_eq!((l.sel, l.top), (4, 0));
        l.scroll_top(100);
        assert_eq!((l.sel, l.top), (7, 7));
        assert!(l.sel >= l.top && l.sel < l.top + ROWS);
        let mut short = state(3);
        short.scroll_top(4);
        assert_eq!((short.sel, short.top), (0, 0));
        let mut empty = state(0);
        empty.scroll_top(-3);
        empty.scroll_top(3);
        assert_eq!((empty.sel, empty.top), (0, 0));
    }

    #[test]
    fn pos_at_row_needs_a_drawn_row() {
        let l = state(3);
        assert_eq!(l.pos_at_row(2), Some(2));
        assert_eq!(l.pos_at_row(3), None);
        assert_eq!(l.pos_at_row(ROWS), None);
    }

    #[test]
    fn filter_matching() {
        assert!(matches("Hopper-rpt", "hop"));
        assert!(matches("Hopper-rpt", "RPT"));
        assert!(matches("x", ""));
        assert!(!matches("Hopper", "hopperx"));
        assert!(!matches("", "a"));
        assert!(matches("caf\u{e9} bar", "bar"));
    }
}
