//! The Storage section of the COARSE UI: card state, guidance, and the actions the state allows.
//!
//! One function, [`layout`], turns the card state into text blocks, action rows and a progress
//! bar. Painting and hit-testing both read it, so a touch target is always the rectangle that is
//! drawn.

use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::IntoStorage;
use heapless::String as HString;

use crate::app::Ui;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{NotReadable, StorageJob, StorageState, StorageStatus};
use crate::paint::Paint;
use crate::screens::overlay::DialogKind;
use crate::screens::settings;
use crate::text::{self, Face};
use crate::theme::{self, BG, CHANNELS, CONTACTS, CONTENT, DIM, ERROR, FOCUS, TEXT, TEXT2};
use crate::tz::Tz;
use crate::widgets::{self, rect};

/// Height of an action row: also its touch target (the full screen width).
pub const ROW_H: u16 = 30;
/// Width of wrapped text.
const WRAP_W: u32 = 304;
/// Height of the heading line.
const HEAD_H: u16 = 20;
/// Height of the progress bar.
const BAR_H: u16 = 12;

/// What an action row does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
    /// Start using the card.
    UseCard,
    /// Use a card that is older than expected.
    AcceptRollback,
    /// Look at the files of the card.
    Browse,
    /// Write a backup.
    Backup,
    /// Flip "Include node key".
    ToggleKey,
    /// Flip "Keep extra contacts on the card".
    ToggleOverflow,
    /// Ask to delete the folders of other identities.
    DeleteOld,
}

/// An action row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// What it does.
    pub action: RowAction,
    /// Drawn and touch rectangle.
    pub rect: Rect,
    /// Label.
    pub label: HString<32>,
    /// `Some` for a toggle.
    pub checked: Option<bool>,
}

/// A block of text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Where it goes.
    pub rect: Rect,
    /// Face.
    pub face: Face,
    /// Colour.
    pub color: Rgb565,
    /// The text, wrapped when drawn.
    pub text: HString<192>,
}

/// Everything the screen shows for one card state.
#[derive(Debug, Default)]
pub struct Layout {
    /// Text blocks.
    pub blocks: Vec<Block>,
    /// Action rows, in focus order.
    pub rows: Vec<Row>,
    /// Progress bar and its percentage.
    pub bar: Option<(Rect, u8)>,
}

/// Screen-local state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageView {
    /// Focused row.
    pub sel: usize,
    /// "Include node key" is on.
    pub include_identity: bool,
}

fn line_h(face: Face) -> u16 {
    face.font().line_height() as u16 + 1
}

fn lines(face: Face, s: &str) -> u16 {
    let f = face.font();
    let mut n = 0u16;
    text::wrap(&f, s, WRAP_W, &mut |_| n += 1);
    n.max(1)
}

fn block(l: &mut Layout, y: &mut u16, face: Face, color: Rgb565, s: HString<192>) {
    let h = if face == Face::BodyBold {
        HEAD_H
    } else {
        lines(face, &s) * line_h(face)
    };
    l.blocks.push(Block {
        rect: Rect::new(8, *y, WRAP_W as u16, h),
        face,
        color,
        text: s,
    });
    *y += h;
}

fn row(l: &mut Layout, y: &mut u16, action: RowAction, label: HString<32>, checked: Option<bool>) {
    l.rows.push(Row {
        action,
        rect: Rect::new(0, *y, 320, ROW_H),
        label,
        checked,
    });
    *y += ROW_H;
}

fn job_text(j: StorageJob) -> &'static str {
    match j {
        StorageJob::Opening => "Opening the card",
        StorageJob::Backup => "Writing the backup",
        StorageJob::DeleteOld => "Deleting old data",
    }
}

/// Builds the screen for a card state, scrolled so that row `sel` (with the text under it) is on
/// screen when the content is taller than the screen. A row or text block that does not fit is left out (a row keeps its
/// place in the list, with an empty rectangle that no touch hits and nothing draws).
pub fn layout(st: &StorageStatus, include_identity: bool, sel: usize, tz: Tz) -> Layout {
    let (mut l, end) = build(st, include_identity, tz);
    let limit = CONTENT.bottom() as u16;
    if end > limit {
        let max = end - limit;
        // The focused row and the text that explains it (the blocks up to the next row).
        let need = l.rows.get(sel).map_or(0, |r| {
            let next = l.rows.get(sel + 1).map_or(u16::MAX, |n| n.rect.y);
            let from = r.rect.bottom() as u16;
            let tail = l
                .blocks
                .iter()
                .filter(|b| b.rect.y >= from && b.rect.y < next)
                .map(|b| b.rect.bottom() as u16)
                .max()
                .unwrap_or(from);
            tail.saturating_sub(limit)
        });
        let shift = need.min(max);
        let top = CONTENT.y;
        l.blocks.retain_mut(|b| {
            b.rect.y = b.rect.y.saturating_sub(shift);
            b.rect.y >= top && b.rect.bottom() as u16 <= limit
        });
        for r in &mut l.rows {
            r.rect.y = r.rect.y.saturating_sub(shift);
            if r.rect.y < top || r.rect.bottom() as u16 > limit {
                r.rect = Rect::new(0, 0, 0, 0);
            }
        }
    }
    l
}

/// The whole screen from the top, and where it ends.
fn build(st: &StorageStatus, include_identity: bool, tz: Tz) -> (Layout, u16) {
    let mut l = Layout::default();
    let mut y = CONTENT.y + 2;
    let y = &mut y;
    let head = |l: &mut Layout, y: &mut u16, s: &str, c: Rgb565| {
        block(l, y, Face::BodyBold, c, fmt!(192, "{s}"));
    };
    let para = |l: &mut Layout, y: &mut u16, s: &str, c: Rgb565| {
        block(l, y, Face::Small, c, fmt!(192, "{s}"));
    };
    match st.state {
        StorageState::NoCard => {
            head(&mut l, y, "No card", TEXT);
            para(
                &mut l,
                y,
                "Insert a FAT32 microSD card. Switch the node off before you insert it.",
                TEXT2,
            );
        }
        StorageState::Starting => {
            head(&mut l, y, "Reading the card", TEXT);
            para(&mut l, y, "This takes a moment.", TEXT2);
        }
        StorageState::NeedsConsent => {
            head(&mut l, y, "New card", TEXT);
            // The warning is the dialog's text, so both say the same thing.
            para(&mut l, y, DialogKind::FirstUse.body(), TEXT2);
            *y += 2;
            row(
                &mut l,
                y,
                RowAction::UseCard,
                fmt!(32, "Use this card"),
                None,
            );
        }
        StorageState::Ready => {
            head(&mut l, y, "Card ready", CHANNELS);
            para(
                &mut l,
                y,
                &fmt!(
                    192,
                    "{} of {} MB free, {} messages",
                    st.free_mb,
                    st.total_mb,
                    st.messages
                ),
                TEXT2,
            );
            let backup = match st.last_backup {
                Some(t) => fmt!(
                    192,
                    "Last backup {}, {} on card",
                    format::date_time(t, tz),
                    st.backups
                ),
                None if st.backups > 0 => fmt!(192, "{} backups on card", st.backups),
                None => fmt!(192, "No backup yet"),
            };
            para(&mut l, y, &backup, TEXT2);
            if st.damaged {
                para(&mut l, y, "Some data damaged", CONTACTS);
            }
            if st.full {
                para(
                    &mut l,
                    y,
                    "Card full. New messages may not be saved.",
                    CONTACTS,
                );
            } else if st.warn {
                para(
                    &mut l,
                    y,
                    "Over 80% full. When little is free, the oldest messages go.",
                    CONTACTS,
                );
            }
            *y += 2;
            row(&mut l, y, RowAction::Backup, fmt!(32, "Back up now"), None);
            row(&mut l, y, RowAction::Browse, fmt!(32, "Browse files"), None);
            row(
                &mut l,
                y,
                RowAction::ToggleKey,
                fmt!(32, "Include node key"),
                Some(include_identity),
            );
            if include_identity {
                para(
                    &mut l,
                    y,
                    "Holds this node's private key. Guard it.",
                    CONTACTS,
                );
            }
            row(
                &mut l,
                y,
                RowAction::ToggleOverflow,
                fmt!(32, "Keep extra contacts on the card"),
                Some(st.overflow),
            );
            para(
                &mut l,
                y,
                "Contacts that do not fit stay on the card.",
                TEXT2,
            );
            para(
                &mut l,
                y,
                "Ignores 'overwrite oldest' when the table is full.",
                CONTACTS,
            );
            para(
                &mut l,
                y,
                "A card-only contact returns on its next advert.",
                CONTACTS,
            );
            if st.other_ids > 0 {
                row(
                    &mut l,
                    y,
                    RowAction::DeleteOld,
                    fmt!(
                        32,
                        "Delete {} old folder{}",
                        st.other_ids,
                        if st.other_ids == 1 { "" } else { "s" }
                    ),
                    None,
                );
            }
        }
        StorageState::Lost => {
            head(&mut l, y, "Card lost", ERROR);
            para(&mut l, y, DialogKind::Lost.body(), TEXT2);
        }
        // No actions: a backup and a deletion write to the card too.
        StorageState::NotWritable => {
            head(&mut l, y, "Card not writable", ERROR);
            para(&mut l, y, DialogKind::NotWritable.body(), TEXT);
            para(
                &mut l,
                y,
                "What is on the card can still be read. A backup can't be made.",
                TEXT2,
            );
        }
        StorageState::NotReadable(NotReadable::RolledBack) => {
            head(&mut l, y, "Older card", CONTACTS);
            let kind = if st.rebuilt {
                DialogKind::RebuiltRollback
            } else {
                DialogKind::Rollback
            };
            para(&mut l, y, kind.body(), TEXT);
            para(
                &mut l,
                y,
                "Newer messages may be missing, for example if an old copy was put back.",
                TEXT2,
            );
            *y += 2;
            row(
                &mut l,
                y,
                RowAction::AcceptRollback,
                fmt!(32, "Use anyway"),
                None,
            );
        }
        StorageState::NotReadable(why) => {
            head(&mut l, y, DialogKind::Unreadable(why).title(), ERROR);
            para(&mut l, y, DialogKind::Unreadable(why).body(), TEXT2);
        }
        StorageState::Working { what, pct } => {
            head(&mut l, y, job_text(what), TEXT);
            *y += 2;
            l.bar = Some((Rect::new(8, *y, 304, BAR_H), pct.min(100)));
            *y += BAR_H + 6;
            if what == StorageJob::Backup {
                para(&mut l, y, "Keep the card in until it is done.", TEXT2);
            }
        }
    }
    let end = *y;
    (l, end)
}

/// Index of the row under (`x`, `y`).
pub fn row_at(l: &Layout, x: u16, y: u16) -> Option<usize> {
    l.rows
        .iter()
        .position(|r| r.rect.contains(x as i32, y as i32))
}

fn draw_wrapped(c: &mut crate::canvas::Canvas<'_>, b: &Block) {
    let f = b.face.font();
    let lh = line_h(b.face) as i32;
    let mut i = 0;
    text::wrap(&f, &b.text, WRAP_W, &mut |r| {
        let base = text::baseline_in(&f, b.rect.y as i32 + i * lh, lh);
        text::draw(c, &f, b.rect.x as i32, base, &b.text[r], b.color);
        i += 1;
    });
}

/// Paints the Storage screen.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    let Some(view) = ui.storage_view.as_ref() else {
        return;
    };
    if ui.files.is_some() {
        crate::screens::files::paint(ui, p);
        return;
    }
    let st = &ui.storage;
    let state = settings::storage_state_word(st);
    crate::screens::section::paint_header(
        p,
        &crate::screens::section::Header {
            back: ui.storage_back_label(),
            title: "Storage",
            accent: theme::STORAGE,
            right: state,
            pills: None,
        },
    );
    let l = layout(st, view.include_identity, view.sel, ui.tz);
    for b in &l.blocks {
        p.cell(
            b.rect,
            |h| {
                h.str(&b.text).u16(b.color.into_storage());
            },
            |c| {
                c.fill_rect(b.rect, BG);
                if b.face == Face::BodyBold {
                    widgets::label(
                        c,
                        b.face,
                        b.rect.x as i32,
                        b.rect.y as i32,
                        b.rect.h as i32,
                        WRAP_W as i32,
                        &b.text,
                        b.color,
                    );
                } else {
                    draw_wrapped(c, b);
                }
            },
        );
    }
    if let Some((r, pct)) = l.bar {
        let label = fmt!(8, "{pct}%");
        // The percentage sits right of the heading's baseline band, above the bar.
        let lr = Rect::new(r.x + r.w - 60, r.y - 20, 60, 18);
        p.cell(
            r,
            |h| {
                h.u8(pct);
            },
            |c| {
                c.fill_rect(r, BG);
                widgets::outline(c, r, FOCUS);
                let w = (r.w as i32 - 2) * pct as i32 / 100;
                if w > 0 {
                    c.fill_rect(
                        rect(r.x as i32 + 1, r.y as i32 + 1, w, r.h as i32 - 2),
                        theme::INFO,
                    );
                }
            },
        );
        p.cell(
            lr,
            |h| {
                h.str(&label);
            },
            |c| {
                c.fill_rect(lr, BG);
                widgets::label_right(
                    c,
                    Face::Body,
                    312,
                    lr.y as i32,
                    lr.h as i32,
                    60,
                    &label,
                    TEXT2,
                );
            },
        );
    }
    for (i, r) in l.rows.iter().enumerate().filter(|(_, r)| r.rect.w > 0) {
        let focused = view.sel == i;
        p.cell(
            r.rect,
            |h| {
                h.u8(r.action as u8)
                    .str(&r.label)
                    .bool(focused)
                    .u8(r.checked.map_or(2, |b| b as u8));
            },
            |c| {
                widgets::row_frame(c, r.rect, focused, theme::STORAGE);
                let y = r.rect.y as i32;
                let col = if r.action == RowAction::DeleteOld {
                    ERROR
                } else {
                    TEXT
                };
                widgets::label(c, Face::Body, 12, y, ROW_H as i32, 250, &r.label, col);
                match r.checked {
                    Some(on) => {
                        let bx = rect(290, y + 8, 14, 14);
                        c.fill_rect(bx, BG);
                        widgets::outline(c, bx, if on { CONTACTS } else { DIM });
                        if on {
                            c.fill_rect(rect(293, y + 11, 8, 8), CONTACTS);
                        }
                    }
                    None => widgets::label_right(
                        c,
                        Face::Body,
                        312,
                        y,
                        ROW_H as i32,
                        12,
                        ">",
                        if focused { theme::STORAGE } else { TEXT2 },
                    ),
                }
            },
        );
    }
}
