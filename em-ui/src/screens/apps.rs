//! The Apps section of the COARSE UI: the list of apps the node offers, and the app that is
//! open.
//!
//! The built-in app model is small on purpose. A built-in app is a variant of the closed enum
//! [`BuiltIn`] with its own state in [`Open`], its own painting and its own input, in a module of
//! its own (today only [`sysinfo`]); nothing is dynamic, so no trait objects. The node decides what
//! it offers: [`offered`] asks it, and an app the node cannot serve has no row. A new built-in app
//! adds a variant of [`BuiltIn`] and of [`Open`], a row in [`offered`] and its module. (The Lua apps
//! of the card are another matter: see `card_apps`, with the feature `apps`.)
//!
//! The list rows are 36 px high like every list in the UI. Five rows fit ([`ROWS`]); a longer list
//! scrolls with the focus, and shows its position and a scrollbar.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::app::Ui;
use crate::geom::Rect;
use crate::model::UiNode;
use crate::paint::Paint;
#[cfg(feature = "apps")]
use crate::screens::card_apps::{self, CardView};
use crate::screens::section;
use crate::screens::sysinfo;
use crate::screens::update;
use crate::text::Face;
use crate::theme::{self, BG, CONTENT, ROW_H, ROWS, TEXT, TEXT2};
use crate::widgets;

/// A built-in app of the Apps section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltIn {
    /// Facts about the device: firmware, memory, reset reason, uptime, card.
    SystemInfo,
    /// Check for a firmware update, upload one over Wi-Fi or Bluetooth, and its settings.
    Firmware,
}

impl BuiltIn {
    /// Every built-in app the firmware can have, in list order.
    pub const ALL: [BuiltIn; 2] = [BuiltIn::SystemInfo, BuiltIn::Firmware];

    /// The name in the list and in the header.
    pub fn title(self) -> &'static str {
        match self {
            BuiltIn::SystemInfo => "System info",
            BuiltIn::Firmware => "Firmware update",
        }
    }

    /// One line under the name in the list.
    pub fn blurb(self) -> &'static str {
        match self {
            BuiltIn::SystemInfo => "Firmware, memory, uptime, card",
            BuiltIn::Firmware => "Check, web upload, settings",
        }
    }
}

/// An open app and its state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Open {
    /// The System info page.
    SystemInfo(sysinfo::State),
    /// The firmware-update page.
    Firmware(Box<update::State>),
}

impl Open {
    /// The app this is.
    pub fn id(&self) -> BuiltIn {
        match self {
            Open::SystemInfo(_) => BuiltIn::SystemInfo,
            Open::Firmware(_) => BuiltIn::Firmware,
        }
    }

    /// A fresh state for `id`.
    pub fn new(id: BuiltIn) -> Open {
        match id {
            BuiltIn::SystemInfo => Open::SystemInfo(sysinfo::State::new()),
            BuiltIn::Firmware => Open::Firmware(Box::new(update::State::new())),
        }
    }
}

/// A row of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    /// A built-in app.
    Built(BuiltIn),
    /// The app that runs in the background: the first row of all, in place of its row further down.
    #[cfg(feature = "apps")]
    Kept,
    /// "Allowed apps": the approvals, also those of apps that are not on the card.
    #[cfg(feature = "apps")]
    Allowed,
    /// The app of the card at this index of [`CardView::apps`].
    #[cfg(feature = "apps")]
    Card(usize),
    /// A word about the card.
    #[cfg(feature = "apps")]
    Status(card_apps::Status),
}

/// What a row is, apart from where it stands: the focus stays on it when the list changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKey {
    /// A built-in app.
    Built(BuiltIn),
    /// "Allowed apps".
    #[cfg(feature = "apps")]
    Allowed,
    /// The app of the card with this id, also while it runs in the background.
    #[cfg(feature = "apps")]
    Card(heapless::String<8>),
    /// A word about the card.
    #[cfg(feature = "apps")]
    Status(card_apps::Status),
}

impl Row {
    /// Whether the focus can rest on the row.
    pub fn focusable(self) -> bool {
        match self {
            Row::Built(_) => true,
            #[cfg(feature = "apps")]
            Row::Kept | Row::Allowed | Row::Card(_) => true,
            #[cfg(feature = "apps")]
            Row::Status(s) => s.focusable(),
        }
    }
}

/// The state of the Apps section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppsView {
    /// The apps the node offers, in list order.
    pub offered: Vec<BuiltIn>,
    /// Every row of the list, top to bottom.
    pub rows: Vec<Row>,
    /// The focused list row (an index into `rows`).
    pub sel: usize,
    /// The first visible row.
    pub top: usize,
    /// The open app, if any.
    pub open: Option<Open>,
    /// Ask the node again what it offers at the next chance (set when the section opens).
    pub probe: bool,
    /// The apps of the card.
    #[cfg(feature = "apps")]
    pub card: CardView,
}

impl AppsView {
    /// A view with nothing offered yet and a probe waiting.
    pub fn new() -> Self {
        AppsView {
            probe: true,
            ..Self::default()
        }
    }

    /// The row `i`.
    pub fn row(&self, i: usize) -> Option<Row> {
        self.rows.get(i).copied()
    }

    /// What row `i` is.
    pub fn key(&self, i: usize) -> Option<RowKey> {
        Some(match self.row(i)? {
            Row::Built(b) => RowKey::Built(b),
            #[cfg(feature = "apps")]
            Row::Kept => {
                let id = self.card.kept.as_ref()?.run().id;
                RowKey::Card(heapless::String::try_from(id.as_str()).ok()?)
            }
            #[cfg(feature = "apps")]
            Row::Allowed => RowKey::Allowed,
            #[cfg(feature = "apps")]
            Row::Card(n) => RowKey::Card(self.card.apps.get(n)?.id.clone()),
            #[cfg(feature = "apps")]
            Row::Status(s) => RowKey::Status(s),
        })
    }

    /// Moves the focus by `d` rows to the next one that can have it, stopping at both ends.
    pub fn step(&mut self, d: isize) {
        let mut at = self.sel;
        let mut moved = false;
        while let Some(next) = at.checked_add_signed(d.signum()) {
            match self.rows.get(next) {
                None => break,
                Some(r) if r.focusable() => {
                    at = next;
                    moved = true;
                    break;
                }
                Some(_) => at = next,
            }
        }
        if moved {
            self.sel = at;
        }
        self.follow();
    }

    /// The row the focus rests on, when it can.
    pub fn focused(&self) -> Option<Row> {
        self.row(self.sel).filter(|r| r.focusable())
    }

    /// The focused built-in app.
    pub fn selected(&self) -> Option<BuiltIn> {
        match self.focused()? {
            Row::Built(b) => Some(b),
            #[cfg(feature = "apps")]
            _ => None,
        }
    }

    /// Scrolls so that the focus is seen. Rows above the first one that can have the focus, and
    /// below the last, are only labels, and show with it.
    pub fn follow(&mut self) {
        let max = self.rows.len().saturating_sub(ROWS);
        if self.rows.iter().position(|r| r.focusable()) == Some(self.sel) {
            self.top = 0;
        } else if self.rows.iter().rposition(|r| r.focusable()) == Some(self.sel) {
            // The labels below the last row that can have the focus show with it.
            self.top = max;
        } else if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + ROWS {
            self.top = self.sel + 1 - ROWS;
        }
        self.top = self.top.min(max);
    }

    /// Scrolls by `d` rows without moving the focus.
    pub fn scroll(&mut self, d: isize) {
        let max = self.rows.len().saturating_sub(ROWS);
        self.top = self.top.saturating_add_signed(d).min(max);
    }

    /// Puts the focus on the first row that can have it.
    pub fn focus_first(&mut self) {
        self.sel = self.rows.iter().position(|r| r.focusable()).unwrap_or(0);
        self.top = 0;
    }

    /// Rebuilds `rows` from what is known, and keeps the focus on the row it was on, or else on the
    /// nearest row that can have it.
    pub fn rebuild(&mut self) {
        let was = self.key(self.sel);
        self.rebuild_from(was);
    }

    /// Like [`AppsView::rebuild`], with the key of the focused row taken before the data under
    /// the rows changed (a card row is an index into the apps of the card).
    pub fn rebuild_from(&mut self, was: Option<RowKey>) {
        #[allow(unused_mut)]
        let mut rows: Vec<Row> = self.offered.iter().map(|&b| Row::Built(b)).collect();
        #[cfg(feature = "apps")]
        if self.card.supported && self.card.kept.is_some() {
            rows.insert(0, Row::Kept);
        }
        #[cfg(feature = "apps")]
        self.card.rows_into(&mut rows);
        self.rows = rows;
        let found =
            was.and_then(|k| (0..self.rows.len()).find(|&i| self.key(i).as_ref() == Some(&k)));
        self.sel = match found {
            Some(i) => i,
            None => self.nearest_focusable(self.sel),
        };
        self.follow();
    }

    /// The row from `i` that can have the focus: `i` itself, else the next below, else the next
    /// above.
    fn nearest_focusable(&self, i: usize) -> usize {
        let i = i.min(self.rows.len().saturating_sub(1));
        let after = (i..self.rows.len()).find(|&j| self.rows[j].focusable());
        let before = (0..i).rev().find(|&j| self.rows[j].focusable());
        after.or(before).unwrap_or(i)
    }

    /// Sets what the node offers; closes an open app that is no longer offered.
    pub fn set_offered(&mut self, offered: Vec<BuiltIn>) {
        self.offered = offered;
        self.rebuild();
        if self
            .open
            .as_ref()
            .is_some_and(|o| !self.offered.contains(&o.id()))
        {
            self.open = None;
        }
    }
}

/// The apps `node` offers. Asking reads the node, so the UI does it when the section opens, not
/// on a draw.
pub fn offered(node: &dyn UiNode) -> Vec<BuiltIn> {
    let mut v = Vec::new();
    if node.system_info().is_some() {
        v.push(BuiltIn::SystemInfo);
    }
    if node.update_view().is_some() {
        v.push(BuiltIn::Firmware);
    }
    v
}

/// The drawn rectangle of visible list row `i` (0 is the first one shown): also its touch target
/// (the full width).
pub fn row_rect(i: usize) -> Rect {
    Rect::new(0, CONTENT.y + i as u16 * ROW_H, 320, ROW_H)
}

/// The scrollbar of a list longer than the rows that fit.
pub const SCROLLBAR: Rect = Rect::new(316, CONTENT.y, 3, CONTENT.h);

/// What the Apps page says when the node offers none.
pub const NONE_TEXT: &str = "This node has no apps.";

/// The position shown at the right of the header: the focused row of all, only for a list that
/// scrolls.
pub fn position(v: &AppsView) -> heapless::String<24> {
    if v.rows.len() > ROWS {
        crate::format::fmt!(24, "{}/{}", v.sel + 1, v.rows.len())
    } else {
        heapless::String::new()
    }
}

/// Paints the Apps section's body: the open app, or the list.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    #[cfg(feature = "apps")]
    if card_apps::paint_page(ui, p) {
        return;
    }
    match &ui.apps.open {
        Some(Open::SystemInfo(st)) => sysinfo::paint(p, st, theme::APPS),
        Some(Open::Firmware(_)) => ui.fw_paint_page(p),
        None => paint_list(ui, p),
    }
}

fn paint_list(ui: &Ui, p: &mut Paint<'_, '_>) {
    let v = &ui.apps;
    if v.rows.is_empty() {
        section::paint_message(p, NONE_TEXT, TEXT2);
        return;
    }
    let shown = v.rows.iter().enumerate().skip(v.top).take(ROWS);
    for (n, (i, &row)) in shown.enumerate() {
        let focused = v.sel == i;
        let r = row_rect(n);
        match row {
            Row::Built(app) => paint_built(ui, p, r, app, focused),
            #[cfg(feature = "apps")]
            row => card_apps::paint_row(ui, p, r, row, focused),
        }
    }
    // The rest of the band below the rows.
    let used = row_rect(v.rows.len().min(ROWS)).y;
    let rest = Rect::new(0, used, 320, CONTENT.bottom() as u16 - used);
    p.cell(
        rest,
        |h| {
            h.u8(0xA0);
        },
        |c| c.fill_rect(rest, BG),
    );
    if v.rows.len() > ROWS {
        let (total, top) = (v.rows.len(), v.top);
        p.cell(
            SCROLLBAR,
            |h| {
                h.usize(total).usize(top);
            },
            |c| widgets::scrollbar(c, SCROLLBAR, total, top, ROWS, theme::APPS),
        );
    }
}

fn paint_built(ui: &Ui, p: &mut Paint<'_, '_>, r: Rect, app: BuiltIn, focused: bool) {
    // The update row says where the update stands, at the right.
    let status = match app {
        BuiltIn::Firmware => ui.fw_view().map(update::list_status).unwrap_or_default(),
        BuiltIn::SystemInfo => heapless::String::new(),
    };
    p.cell(
        r,
        |h| {
            h.u8(app as u8).bool(focused).str(&status);
        },
        |c| {
            widgets::row_frame(c, r, focused, theme::APPS);
            let y = r.y as i32;
            let w = if status.is_empty() { 280 } else { 200 };
            widgets::label_at(c, Face::Body, 12, y + 15, w, app.title(), TEXT);
            widgets::label_at(c, Face::Small, 12, y + 31, w, app.blurb(), TEXT2);
            if !status.is_empty() {
                widgets::label_right(c, Face::Body, 292, y, ROW_H as i32, 90, &status, TEXT2);
            }
            widgets::label_right(
                c,
                Face::Body,
                312,
                y,
                ROW_H as i32,
                12,
                ">",
                if focused { theme::APPS } else { TEXT2 },
            );
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_steps_and_clamps() {
        let mut v = AppsView::new();
        assert!(v.probe && v.offered.is_empty() && v.selected().is_none());
        v.step(1);
        assert_eq!(v.sel, 0, "nothing to step to");
        v.set_offered(alloc::vec![BuiltIn::SystemInfo]);
        v.step(5);
        assert_eq!(v.sel, 0);
        v.step(-5);
        assert_eq!(v.selected(), Some(BuiltIn::SystemInfo));
    }

    #[test]
    fn a_long_list_scrolls_with_the_focus_and_shows_where_it_is() {
        let mut v = AppsView::new();
        v.rows = alloc::vec![Row::Built(BuiltIn::SystemInfo); 9];
        assert_eq!(position(&v).as_str(), "1/9");
        for _ in 0..4 {
            v.step(1);
        }
        assert_eq!((v.sel, v.top), (4, 0), "the fifth row is still on the page");
        v.step(1);
        assert_eq!((v.sel, v.top), (5, 1));
        for _ in 0..10 {
            v.step(1);
        }
        assert_eq!((v.sel, v.top), (8, 4), "stops at the last row");
        assert_eq!(position(&v).as_str(), "9/9");
        for _ in 0..10 {
            v.step(-1);
        }
        assert_eq!((v.sel, v.top), (0, 0));
        v.scroll(100);
        assert_eq!(v.top, 4, "a drag cannot scroll past the end");
        v.scroll(-100);
        assert_eq!(v.top, 0);
        // A list that fits shows no position.
        v.rows.truncate(ROWS);
        assert!(position(&v).is_empty());
    }

    #[test]
    fn an_open_app_that_is_no_longer_offered_closes() {
        let mut v = AppsView::new();
        v.set_offered(alloc::vec![BuiltIn::SystemInfo]);
        v.open = Some(Open::new(BuiltIn::SystemInfo));
        v.set_offered(alloc::vec![BuiltIn::SystemInfo]);
        assert!(v.open.is_some(), "still offered");
        v.set_offered(Vec::new());
        assert!(v.open.is_none());
        assert_eq!(v.sel, 0);
    }

    #[test]
    fn rows_are_full_width_and_inside_the_content_band() {
        for i in 0..ROWS {
            let r = row_rect(i);
            assert_eq!((r.x, r.w, r.h), (0, 320, ROW_H));
            assert!(r.bottom() <= CONTENT.bottom());
        }
    }
}
