//! The "System info" app: a scrolling page of facts about the device (firmware, memory, reset
//! reason, uptime, card), in the COARSE style.
//!
//! The page is not live. The UI reads the node when the app opens and about every
//! [`REFRESH_MS`] while it stays on screen ([`crate::app::Ui`] drives that from its tick); a draw
//! only reads what was stored. [`build_rows`] turns one reading into rows, and painting and
//! hit-testing both read [`layout`], so what is drawn is where a finger lands.
//!
//! Rows come in three kinds: a section heading, a label with a value, and a label with a value
//! and a bar (the two heaps). The page scrolls a row at a time under the trackball, a page at a
//! time under the Space key and in whole rows under a finger's drag.

use alloc::vec::Vec;

use heapless::String as HString;

use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::model::{HeapUse, StackUse, StorageState, StorageStatus, SystemInfo};
use crate::paint::Paint;
use crate::screens::settings::{storage_in_use, storage_state_word};
use crate::text::Face;
use crate::theme::{self, BG, CONTACTS, CONTENT, ERROR, FOCUS, SURFACE, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// How often the page reads the node while it is on screen, ms.
pub const REFRESH_MS: u32 = 5_000;
/// Height of a section heading.
pub const HEAD_H: u16 = 20;
/// Height of a label-and-value row.
pub const LINE_H: u16 = 20;
/// Height of a row with a bar under its label and value.
pub const BAR_ROW_H: u16 = 34;
/// Pixels a vertical drag must travel to scroll one row.
pub const DRAG_ROW_H: u16 = LINE_H;
/// Height of a bar.
const BAR_H: i32 = 8;
/// Left edge of the values.
const VALUE_X: i32 = 120;
/// A bar turns amber at this many percent used, and red at [`BAR_RED_PCT`].
const BAR_AMBER_PCT: u64 = 85;
/// See [`BAR_AMBER_PCT`].
const BAR_RED_PCT: u64 = 95;
/// The stack is flagged when fewer bytes than this were ever free.
const STACK_LOW_BYTES: u32 = 4 * 1024;

/// The band the rows use (the rows are 317 px wide; the scrollbar takes the last 3).
pub const AREA: Rect = CONTENT;

/// One row of the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// A section heading.
    Head(&'static str),
    /// A label and its value; `warn` draws the value in the warning colour.
    Line {
        /// Label.
        label: &'static str,
        /// Value.
        value: HString<112>,
        /// Draw the value as a warning.
        warn: bool,
    },
    /// A label and a value that opens the firmware-update page.
    Link {
        /// Label.
        label: &'static str,
        /// Value.
        value: HString<112>,
    },
    /// A label, a value and a bar of `used` over `size`.
    Bar {
        /// Label.
        label: &'static str,
        /// What the bar shows.
        heap: HeapUse,
    },
}

impl Row {
    /// The row's height.
    pub fn height(&self) -> u16 {
        match self {
            Row::Head(_) => HEAD_H,
            Row::Line { .. } | Row::Link { .. } => LINE_H,
            Row::Bar { .. } => BAR_ROW_H,
        }
    }
}

/// What the page does with an input event, for the UI to carry out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    /// Nothing more (the page may have scrolled).
    Stay,
    /// Leave the page for the Apps list.
    Back,
    /// Read the node again now.
    Refresh,
}

/// The state of the open page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// The first visible row.
    pub top: usize,
    /// When the node was last read (the UI's ms clock); `None`: not read yet, or a read asked for.
    pub at_ms: Option<u32>,
    /// The rows of the last reading.
    pub rows: Vec<Row>,
}

impl State {
    /// A page that has read nothing yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// True when the node should be read now: never read, asked for, or [`REFRESH_MS`] old.
    pub fn due(&self, now_ms: u32) -> bool {
        self.at_ms
            .is_none_or(|at| now_ms.wrapping_sub(at) >= REFRESH_MS)
    }

    /// When the next read is due, if the page has read once.
    pub fn deadline(&self) -> Option<u32> {
        self.at_ms.map(|at| at.wrapping_add(REFRESH_MS))
    }

    /// Takes a new reading. The scroll position stays where it was, unless the page got shorter.
    pub fn apply(&mut self, rows: Vec<Row>, now_ms: u32) {
        self.rows = rows;
        self.at_ms = Some(now_ms);
        self.top = self.top.min(max_top(&self.rows, AREA));
    }

    /// Scrolls by `d` rows (negative is up), stopping at the first row and at the last page.
    pub fn scroll(&mut self, d: isize) {
        self.top = self
            .top
            .saturating_add_signed(d)
            .min(max_top(&self.rows, AREA));
    }

    /// Scrolls down by what is on the screen now.
    pub fn page_down(&mut self) {
        let shown = layout(&self.rows, self.top, AREA).len().max(1);
        self.scroll(shown as isize);
    }

    /// One key or trackball event. Left and Backspace leave; Enter and a click read again; the
    /// trackball scrolls a row, Space a page.
    pub fn input(&mut self, ev: InputEvent) -> Out {
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => Out::Back,
            InputEvent::Key(Key::Backspace) => Out::Back,
            InputEvent::Ball { dy, .. } if dy != 0 => {
                self.scroll(dy.signum() as isize);
                Out::Stay
            }
            InputEvent::Key(Key::Char(b' ')) => {
                self.page_down();
                Out::Stay
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => Out::Refresh,
            _ => Out::Stay,
        }
    }
}

/// Puts the row that opens the firmware-update page under the "Firmware" heading.
pub fn add_update_link(rows: &mut Vec<Row>, status: &str) {
    let at = rows
        .iter()
        .position(|r| matches!(r, Row::Head("Firmware")))
        .map_or(0, |i| i + 1);
    rows.insert(
        at,
        Row::Link {
            label: "Update",
            value: fmt!(112, "{status} \u{2192} open (F)"),
        },
    );
}

/// The row under (`x`, `y`) when it is the update link.
pub fn link_at(rows: &[Row], top: usize, x: u16, y: u16) -> bool {
    layout(rows, top, AREA)
        .into_iter()
        .any(|(i, r)| matches!(rows[i], Row::Link { .. }) && r.contains(i32::from(x), i32::from(y)))
}

/// The rows that fit from `top`: (row index, rectangle).
pub fn layout(rows: &[Row], top: usize, area: Rect) -> Vec<(usize, Rect)> {
    let mut v = Vec::with_capacity(10);
    let mut y = area.y;
    for (i, r) in rows.iter().enumerate().skip(top) {
        let h = r.height();
        if y + h > area.y + area.h {
            break;
        }
        v.push((i, Rect::new(0, y, 317, h)));
        y += h;
    }
    v
}

/// The largest scroll position: the last rows just fit.
pub fn max_top(rows: &[Row], area: Rect) -> usize {
    let mut h = 0u16;
    let mut top = rows.len();
    while top > 0 {
        let rh = rows[top - 1].height();
        if h + rh > area.h {
            break;
        }
        h += rh;
        top -= 1;
    }
    top
}

/// `a of b` and then `tail`, as a row's text.
fn pair(a: u64, b: u64, tail: core::fmt::Arguments<'_>) -> HString<112> {
    fmt!(112, "{} of {}{tail}", format::bytes(a), format::bytes(b))
}

/// `text` as a row's text, cut at the string's size.
fn text(text: &str) -> HString<112> {
    let mut s = HString::new();
    let _ = s.push_str(&text[..text.floor_char_boundary(112)]);
    s
}

/// A row's text that is one size.
fn size(n: u32) -> HString<112> {
    text(&format::bytes(u64::from(n)))
}

fn line(label: &'static str, value: HString<112>) -> Row {
    Row::Line {
        label,
        value,
        warn: false,
    }
}

/// Percent used, rounded down; 0 for an empty region.
pub fn percent(h: HeapUse) -> u8 {
    (u64::from(h.used) * 100)
        .checked_div(u64::from(h.size))
        .map_or(0, |p| p.min(100) as u8)
}

/// The rows of one reading.
///
/// `fw` and `build` are the node status's version and build (empty before the status is read),
/// `uptime_s` the node's uptime at the reading and `card` the card as read with it. A value the
/// node did not fill leaves its row out.
pub fn build_rows(
    info: &SystemInfo,
    card: &StorageStatus,
    uptime_s: u32,
    fw: &str,
    build: &str,
) -> Vec<Row> {
    let mut v = Vec::with_capacity(16);
    v.push(Row::Head("Firmware"));
    if !fw.is_empty() {
        v.push(line("Version", text(&format::version(fw))));
    }
    if !build.is_empty() {
        v.push(line("Build", text(build)));
    }
    if !info.slot.is_empty() {
        v.push(line("Running slot", text(&info.slot)));
    }
    match (info.image_bytes, info.slot_bytes) {
        (Some(img), Some(slot)) => {
            let pct = (u64::from(img) * 100)
                .checked_div(u64::from(slot))
                .unwrap_or(0);
            v.push(line(
                "Image",
                pair(img.into(), slot.into(), format_args!(" ({pct}%)")),
            ));
        }
        (Some(img), None) => v.push(line("Image", size(img))),
        (None, Some(slot)) => v.push(line("Slot size", size(slot))),
        (None, None) => {}
    }
    v.push(Row::Head("Memory"));
    if let Some(n) = info.static_ram {
        v.push(line("Static, no heap", size(n)));
    }
    if let Some(h) = info.heap_internal {
        v.push(Row::Bar {
            label: "Internal heap",
            heap: h,
        });
    }
    if let Some(h) = info.heap_psram {
        v.push(Row::Bar {
            label: "PSRAM heap",
            heap: h,
        });
    }
    if let Some(StackUse { size, min_free }) = info.stack {
        v.push(Row::Line {
            label: "Stack free",
            value: pair(min_free.into(), size.into(), format_args!(" at worst")),
            warn: min_free < STACK_LOW_BYTES,
        });
    }
    v.push(Row::Head("Device"));
    if !info.reset_reason.is_empty() {
        v.push(line("Last reset", text(&info.reset_reason)));
    }
    v.push(line("Uptime", text(&format::uptime(uptime_s))));
    v.push(card_row(card));
    v
}

/// The card's row: its use, or the word for its state.
fn card_row(card: &StorageStatus) -> Row {
    if storage_in_use(card) && card.total_mb > 0 {
        let used = card.total_mb.saturating_sub(card.free_mb);
        let pct = u64::from(used) * 100 / u64::from(card.total_mb);
        Row::Line {
            label: "SD card",
            value: pair(
                u64::from(used) << 20,
                u64::from(card.total_mb) << 20,
                format_args!(" used"),
            ),
            warn: card.warn || pct >= BAR_AMBER_PCT,
        }
    } else {
        Row::Line {
            label: "SD card",
            value: text(storage_state_word(card)),
            warn: matches!(
                card.state,
                StorageState::Lost | StorageState::NotWritable | StorageState::NotReadable(_)
            ),
        }
    }
}

/// Paints the page's rows and scrollbar.
pub fn paint(
    p: &mut Paint<'_, '_>,
    st: &State,
    accent: embedded_graphics_core::pixelcolor::Rgb565,
) {
    let laid = layout(&st.rows, st.top, AREA);
    let mut used = AREA.y;
    for &(i, r) in &laid {
        let row = &st.rows[i];
        used = r.y + r.h;
        p.cell(
            r,
            |h| match row {
                Row::Head(t) => {
                    h.u8(1).str(t);
                }
                Row::Line { label, value, warn } => {
                    h.u8(2).str(label).str(value).bool(*warn);
                }
                Row::Link { label, value } => {
                    h.u8(4).str(label).str(value);
                }
                Row::Bar { label, heap } => {
                    h.u8(3).str(label).u32(heap.size).u32(heap.used);
                }
            },
            |c| paint_row(c, row, r, accent),
        );
    }
    let rest = Rect::new(0, used, 317, (AREA.y + AREA.h).saturating_sub(used));
    p.cell(
        rest,
        |h| {
            h.u8(0xF3);
        },
        |c| c.fill_rect(rest, BG),
    );
    let sb = Rect::new(317, AREA.y, 3, AREA.h);
    let (n, top, vis) = (st.rows.len(), st.top, laid.len());
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(top).usize(vis);
        },
        |c| widgets::scrollbar(c, sb, n, top, vis.max(1), accent),
    );
}

fn paint_row(
    c: &mut crate::Canvas<'_>,
    row: &Row,
    r: Rect,
    accent: embedded_graphics_core::pixelcolor::Rgb565,
) {
    c.fill_rect(r, BG);
    let (y, h) = (r.y as i32, r.h as i32);
    match row {
        Row::Head(t) => {
            widgets::label(c, Face::Small, 8, y + 4, h - 4, 300, t, accent);
            c.fill_rect(Rect::new(8, r.y + r.h - 1, 304, 1), SURFACE);
        }
        Row::Line { label, value, warn } => {
            widgets::label(c, Face::Body, 8, y, h, VALUE_X - 8 - 4, label, TEXT2);
            let col = if *warn { CONTACTS } else { TEXT };
            widgets::label(c, Face::Body, VALUE_X, y, h, 312 - VALUE_X, value, col);
        }
        Row::Link { label, value } => {
            widgets::label(c, Face::Body, 8, y, h, VALUE_X - 8 - 4, label, TEXT2);
            widgets::label(c, Face::Body, VALUE_X, y, h, 312 - VALUE_X, value, accent);
        }
        Row::Bar { label, heap } => {
            let top_h = LINE_H as i32;
            widgets::label(c, Face::Body, 8, y, top_h, VALUE_X - 8 - 4, label, TEXT2);
            let text = pair(heap.used.into(), heap.size.into(), format_args!(""));
            let pct = percent(*heap);
            let col = bar_color(*heap);
            widgets::label(
                c,
                Face::Body,
                VALUE_X,
                y,
                top_h,
                312 - VALUE_X,
                &text,
                if col == theme::INFO { TEXT } else { col },
            );
            let bar = rect(8, y + top_h + 2, 304 - 40, BAR_H);
            draw_bar(c, bar, *heap, col);
            let pct_text = fmt!(8, "{pct}%");
            widgets::label_right(
                c,
                Face::Small,
                312,
                y + top_h - 2,
                h - top_h + 2,
                36,
                &pct_text,
                TEXT2,
            );
        }
    }
}

/// The colour of a heap's bar: violet, amber from 85 % used, red from 95 %.
pub fn bar_color(h: HeapUse) -> embedded_graphics_core::pixelcolor::Rgb565 {
    let pct = u64::from(percent(h));
    if pct >= BAR_RED_PCT {
        ERROR
    } else if pct >= BAR_AMBER_PCT {
        CONTACTS
    } else {
        theme::INFO
    }
}

/// Pixels of `bar` that are filled for `heap`: at least one pixel when anything is used, and
/// never more than the bar.
pub fn filled(bar_w: u16, heap: HeapUse) -> u16 {
    if heap.size == 0 || heap.used == 0 {
        return 0;
    }
    let w = u64::from(bar_w) * u64::from(heap.used.min(heap.size)) / u64::from(heap.size);
    (w as u16).clamp(1, bar_w)
}

fn draw_bar(
    c: &mut crate::Canvas<'_>,
    bar: Rect,
    heap: HeapUse,
    col: embedded_graphics_core::pixelcolor::Rgb565,
) {
    c.fill_rect(bar, FOCUS);
    let w = filled(bar.w, heap);
    if w > 0 {
        c.fill_rect(Rect::new(bar.x, bar.y, w, bar.h), col);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{NotReadable, StorageStatus};

    fn info() -> SystemInfo {
        SystemInfo {
            slot: HString::try_from("ota_0").unwrap(),
            image_bytes: Some(1_433_600),
            slot_bytes: Some(3 << 20),
            static_ram: Some(150_000),
            heap_internal: Some(HeapUse {
                size: 147_456,
                used: 61_440,
            }),
            heap_psram: Some(HeapUse {
                size: 8 << 20,
                used: 2 << 20,
            }),
            stack: Some(StackUse {
                size: 148_000,
                min_free: 90_000,
            }),
            reset_reason: HString::try_from("Power on").unwrap(),
        }
    }

    fn text_of(rows: &[Row], label: &str) -> Option<HString<112>> {
        rows.iter().find_map(|r| match r {
            Row::Line {
                label: l, value, ..
            } if *l == label => Some(value.clone()),
            _ => None,
        })
    }

    #[test]
    fn a_full_reading_has_every_row() {
        let card = StorageStatus {
            state: StorageState::Ready,
            total_mb: 30_436,
            free_mb: 10_000,
            ..Default::default()
        };
        let rows = build_rows(&info(), &card, 3 * 3600 + 120, "1.19.0.1", "2026-12-13");
        assert_eq!(text_of(&rows, "Version").unwrap().as_str(), "v1.19.0.1");
        assert_eq!(text_of(&rows, "Build").unwrap().as_str(), "2026-12-13");
        assert_eq!(text_of(&rows, "Running slot").unwrap().as_str(), "ota_0");
        assert_eq!(
            text_of(&rows, "Image").unwrap().as_str(),
            "1.37 MiB of 3.00 MiB (45%)"
        );
        assert_eq!(
            text_of(&rows, "Static, no heap").unwrap().as_str(),
            "146 KiB"
        );
        assert_eq!(
            text_of(&rows, "Stack free").unwrap().as_str(),
            "87.9 KiB of 145 KiB at worst"
        );
        assert_eq!(text_of(&rows, "Last reset").unwrap().as_str(), "Power on");
        assert_eq!(text_of(&rows, "Uptime").unwrap().as_str(), "3h 02m");
        assert_eq!(
            text_of(&rows, "SD card").unwrap().as_str(),
            "20.0 GiB of 29.7 GiB used"
        );
        let bars = rows.iter().filter(|r| matches!(r, Row::Bar { .. })).count();
        assert_eq!(bars, 2);
    }

    #[test]
    fn what_the_node_cannot_say_leaves_its_row_out() {
        let rows = build_rows(&SystemInfo::default(), &StorageStatus::default(), 5, "", "");
        for gone in [
            "Version",
            "Build",
            "Running slot",
            "Image",
            "Static, no heap",
            "Stack free",
            "Last reset",
        ] {
            assert!(text_of(&rows, gone).is_none(), "{gone}");
        }
        assert!(!rows.iter().any(|r| matches!(r, Row::Bar { .. })));
        // Uptime and the card always show.
        assert_eq!(text_of(&rows, "Uptime").unwrap().as_str(), "5s");
        assert_eq!(text_of(&rows, "SD card").unwrap().as_str(), "No card");
        // An image whose slot is not known still shows its size; a slot with no image its size.
        let img = SystemInfo {
            image_bytes: Some(2048),
            ..Default::default()
        };
        let rows = build_rows(&img, &StorageStatus::default(), 0, "", "");
        assert_eq!(text_of(&rows, "Image").unwrap().as_str(), "2.00 KiB");
        let slot = SystemInfo {
            slot_bytes: Some(2048),
            ..Default::default()
        };
        let rows = build_rows(&slot, &StorageStatus::default(), 0, "", "");
        assert_eq!(text_of(&rows, "Slot size").unwrap().as_str(), "2.00 KiB");
    }

    #[test]
    fn the_longest_reset_reason_is_kept_whole() {
        // A reason that fills the model's string (more than 64 bytes) must not vanish.
        let mut i = info();
        let long: std::string::String = "r".repeat(crate::model::RESET_REASON_MAX);
        i.reset_reason = HString::try_from(long.as_str()).unwrap();
        let rows = build_rows(&i, &StorageStatus::default(), 0, "", "");
        assert_eq!(text_of(&rows, "Last reset").unwrap().as_str(), long);
    }

    #[test]
    fn the_card_row_follows_the_card_state() {
        let mut card = StorageStatus {
            state: StorageState::NotReadable(NotReadable::NotFat),
            ..Default::default()
        };
        let Row::Line { value, warn, .. } = card_row(&card) else {
            panic!("a line");
        };
        assert_eq!(value.as_str(), "Not usable");
        assert!(warn);
        card.state = StorageState::Ready;
        card.total_mb = 0;
        let Row::Line { value, .. } = card_row(&card) else {
            panic!("a line");
        };
        assert_eq!(value.as_str(), "Ready", "no size to divide by");
        card.total_mb = 1000;
        card.free_mb = 100;
        let Row::Line { warn, .. } = card_row(&card) else {
            panic!("a line");
        };
        assert!(warn, "90 % used");
        // More free than the whole card (a bad reading) counts as nothing used.
        card.free_mb = 2000;
        let Row::Line { value, .. } = card_row(&card) else {
            panic!("a line");
        };
        assert_eq!(value.as_str(), "0 B of 1000 MiB used");
    }

    #[test]
    fn a_low_stack_is_flagged() {
        let mut i = info();
        i.stack = Some(StackUse {
            size: 10_000,
            min_free: 1000,
        });
        let rows = build_rows(&i, &StorageStatus::default(), 0, "", "");
        assert!(rows.iter().any(|r| matches!(
            r,
            Row::Line {
                label: "Stack free",
                warn: true,
                ..
            }
        )));
    }

    #[test]
    fn percent_and_bar_edges() {
        let h = |size, used| HeapUse { size, used };
        assert_eq!(percent(h(0, 0)), 0);
        assert_eq!(percent(h(0, 5)), 0, "no size");
        assert_eq!(percent(h(100, 37)), 37);
        assert_eq!(percent(h(100, 400)), 100, "used past size is clamped");
        assert_eq!(percent(h(u32::MAX, u32::MAX)), 100);
        assert_eq!(filled(100, h(0, 0)), 0);
        assert_eq!(filled(100, h(1000, 0)), 0);
        assert_eq!(filled(100, h(1000, 1)), 1, "a little used still shows");
        assert_eq!(filled(100, h(1000, 500)), 50);
        assert_eq!(filled(100, h(1000, 5000)), 100);
        assert_eq!(filled(100, h(u32::MAX, u32::MAX)), 100);
        assert_eq!(bar_color(h(100, 84)), theme::INFO);
        assert_eq!(bar_color(h(100, 85)), CONTACTS);
        assert_eq!(bar_color(h(100, 95)), ERROR);
        assert_ne!(bar_color(h(100, 10)), bar_color(h(100, 99)));
    }

    #[test]
    fn rows_scroll_to_the_last_page_and_no_further() {
        let rows = build_rows(&info(), &StorageStatus::default(), 0, "1.0", "b");
        let total: u16 = rows.iter().map(Row::height).sum();
        assert!(total > AREA.h, "the sample page needs scrolling: {total}");
        let max = max_top(&rows, AREA);
        assert!(max > 0 && max < rows.len());
        // The last page ends exactly at the last row.
        let last = layout(&rows, max, AREA);
        assert_eq!(last.last().map(|&(i, _)| i), Some(rows.len() - 1));
        // One row earlier, the last row no longer fits.
        let before = layout(&rows, max - 1, AREA);
        assert_ne!(before.last().map(|&(i, _)| i), Some(rows.len() - 1));
        let mut st = State::new();
        st.apply(rows, 0);
        st.scroll(-5);
        assert_eq!(st.top, 0);
        st.scroll(1000);
        assert_eq!(st.top, max);
        // No row is laid out past the content band or into the scrollbar column.
        for &(_, r) in &layout(&st.rows, 0, AREA) {
            assert!(r.bottom() <= AREA.bottom() && r.right() <= 317);
        }
    }

    #[test]
    fn an_empty_page_has_nothing_to_scroll() {
        assert_eq!(max_top(&[], AREA), 0);
        assert!(layout(&[], 0, AREA).is_empty());
        let mut st = State::new();
        st.scroll(3);
        st.page_down();
        assert_eq!(st.top, 0);
    }

    #[test]
    fn refresh_timing() {
        let mut st = State::new();
        assert!(st.due(0), "never read");
        assert_eq!(st.deadline(), None);
        st.apply(Vec::new(), 1000);
        assert!(!st.due(1000));
        assert!(!st.due(1000 + REFRESH_MS - 1));
        assert!(st.due(1000 + REFRESH_MS));
        assert_eq!(st.deadline(), Some(1000 + REFRESH_MS));
        // The ms clock wraps.
        st.apply(Vec::new(), u32::MAX - 1000);
        assert!(!st.due(u32::MAX));
        assert!(st.due((u32::MAX - 1000).wrapping_add(REFRESH_MS)));
    }

    #[test]
    fn input_scrolls_leaves_and_refreshes() {
        let mut st = State::new();
        st.apply(
            build_rows(&info(), &StorageStatus::default(), 0, "1.0", "b"),
            0,
        );
        let ball = |dx, dy| InputEvent::Ball { dx, dy };
        assert_eq!(st.input(ball(0, 1)), Out::Stay);
        assert_eq!(st.top, 1);
        assert_eq!(st.input(ball(0, -1)), Out::Stay);
        assert_eq!(st.top, 0);
        assert_eq!(st.input(InputEvent::Key(Key::Char(b' '))), Out::Stay);
        assert!(st.top > 1, "a page");
        assert_eq!(st.input(ball(-1, 0)), Out::Back);
        assert_eq!(st.input(InputEvent::Key(Key::Backspace)), Out::Back);
        assert_eq!(st.input(InputEvent::Click), Out::Refresh);
        assert_eq!(st.input(InputEvent::Key(Key::Enter)), Out::Refresh);
        assert_eq!(st.input(ball(1, 0)), Out::Stay, "right does nothing");
        assert_eq!(st.input(InputEvent::Key(Key::Char(b'x'))), Out::Stay);
    }
}
