//! The Apps section of the COARSE UI: the list of apps the node offers, and the app that is
//! open.
//!
//! The app model is small on purpose. An app is a variant of the closed enum [`AppId`] with its
//! own state in [`Open`], its own painting and its own input, in a module of its own (today
//! only [`sysinfo`]); nothing is dynamic, so no trait objects. The node decides what it offers:
//! [`offered`] asks it, and an app the node cannot serve has no row. A new app adds a variant of
//! [`AppId`] and of [`Open`], a row in [`offered`] and its module.
//!
//! The list rows are 36 px high like every list in the UI. Five rows fit ([`ROWS`]); a longer
//! list will need scrolling, which [`AppId::ALL`] is checked against below.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::app::Ui;
use crate::geom::Rect;
use crate::model::UiNode;
use crate::paint::Paint;
use crate::screens::section;
use crate::screens::sysinfo;
use crate::screens::update;
use crate::text::Face;
use crate::theme::{self, BG, CONTENT, ROW_H, ROWS, TEXT, TEXT2};
use crate::widgets;

/// An app of the Apps section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppId {
    /// Facts about the device: firmware, memory, reset reason, uptime, card.
    SystemInfo,
    /// Check for a firmware update, upload one over Wi-Fi or Bluetooth, and its settings.
    Firmware,
}

impl AppId {
    /// Every app the firmware can have, in list order.
    pub const ALL: [AppId; 2] = [AppId::SystemInfo, AppId::Firmware];

    /// The name in the list and in the header.
    pub fn title(self) -> &'static str {
        match self {
            AppId::SystemInfo => "System info",
            AppId::Firmware => "Firmware update",
        }
    }

    /// One line under the name in the list.
    pub fn blurb(self) -> &'static str {
        match self {
            AppId::SystemInfo => "Firmware, memory, uptime, card",
            AppId::Firmware => "Check, web upload, settings",
        }
    }
}

// The list has no scrolling yet: every app must fit its rows.
const _: () = assert!(AppId::ALL.len() <= ROWS);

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
    pub fn id(&self) -> AppId {
        match self {
            Open::SystemInfo(_) => AppId::SystemInfo,
            Open::Firmware(_) => AppId::Firmware,
        }
    }

    /// A fresh state for `id`.
    pub fn new(id: AppId) -> Open {
        match id {
            AppId::SystemInfo => Open::SystemInfo(sysinfo::State::new()),
            AppId::Firmware => Open::Firmware(Box::new(update::State::new())),
        }
    }
}

/// The state of the Apps section.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppsView {
    /// The apps the node offers, in list order.
    pub offered: Vec<AppId>,
    /// The focused list row.
    pub sel: usize,
    /// The open app, if any.
    pub open: Option<Open>,
    /// Ask the node again what it offers at the next chance (set when the section opens).
    pub probe: bool,
}

impl AppsView {
    /// A view with nothing offered yet and a probe waiting.
    pub fn new() -> Self {
        AppsView {
            probe: true,
            ..Self::default()
        }
    }

    /// Moves the focus by `d` rows, stopping at both ends.
    pub fn step(&mut self, d: isize) {
        self.sel = self
            .sel
            .saturating_add_signed(d)
            .min(self.offered.len().saturating_sub(1));
    }

    /// The focused app.
    pub fn selected(&self) -> Option<AppId> {
        self.offered.get(self.sel).copied()
    }

    /// Sets what the node offers; closes an open app that is no longer offered.
    pub fn set_offered(&mut self, offered: Vec<AppId>) {
        self.offered = offered;
        self.sel = self.sel.min(self.offered.len().saturating_sub(1));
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
pub fn offered(node: &dyn UiNode) -> Vec<AppId> {
    let mut v = Vec::new();
    if node.system_info().is_some() {
        v.push(AppId::SystemInfo);
    }
    if node.update_view().is_some() {
        v.push(AppId::Firmware);
    }
    v
}

/// The drawn rectangle of list row `i`: also its touch target (the full width).
pub fn row_rect(i: usize) -> Rect {
    Rect::new(0, CONTENT.y + i as u16 * ROW_H, 320, ROW_H)
}

/// What the Apps page says when the node offers none.
pub const NONE_TEXT: &str = "This node has no apps.";

/// Paints the Apps section's body: the open app, or the list.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    match &ui.apps.open {
        Some(Open::SystemInfo(st)) => sysinfo::paint(p, st, theme::APPS),
        Some(Open::Firmware(_)) => ui.fw_paint_page(p),
        None => paint_list(ui, p),
    }
}

fn paint_list(ui: &Ui, p: &mut Paint<'_, '_>) {
    let v = &ui.apps;
    if v.offered.is_empty() {
        section::paint_message(p, NONE_TEXT, TEXT2);
        return;
    }
    for (i, &app) in v.offered.iter().enumerate().take(ROWS) {
        let focused = v.sel == i;
        let r = row_rect(i);
        // The update row says where the update stands, at the right.
        let status = match app {
            AppId::Firmware => ui.fw_view().map(update::list_status).unwrap_or_default(),
            AppId::SystemInfo => heapless::String::new(),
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
    // The rest of the band below the rows.
    let used = row_rect(v.offered.len().min(ROWS)).y;
    let rest = Rect::new(0, used, 320, CONTENT.bottom() as u16 - used);
    p.cell(
        rest,
        |h| {
            h.u8(0xA0);
        },
        |c| c.fill_rect(rest, BG),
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
        v.set_offered(alloc::vec![AppId::SystemInfo]);
        v.step(5);
        assert_eq!(v.sel, 0);
        v.step(-5);
        assert_eq!(v.selected(), Some(AppId::SystemInfo));
    }

    #[test]
    fn an_open_app_that_is_no_longer_offered_closes() {
        let mut v = AppsView::new();
        v.set_offered(alloc::vec![AppId::SystemInfo]);
        v.open = Some(Open::new(AppId::SystemInfo));
        v.set_offered(alloc::vec![AppId::SystemInfo]);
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
