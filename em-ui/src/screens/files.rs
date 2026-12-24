//! The "Files" page behind Storage > "Browse files": a read-only list of one folder of the card.
//!
//! The page asks the node for one folder at a time ([`StorageCommand::ListFolder`]) and shows what
//! comes back: folders first, then files, as the node sorted them. Selecting a folder opens it,
//! selecting a file does nothing, Back goes up one folder and from the root to Storage. Nothing on
//! this page changes the card.
//!
//! Names come from the card and are untrusted: they are cut down to printable ASCII when they
//! arrive ([`clean_name`]) and nothing else is ever drawn. The rows are 36 px high like every list
//! in the UI, five fit, and a longer list scrolls with the focus and shows its position.
//!
//! [`StorageCommand::ListFolder`]: crate::model::StorageCommand::ListFolder

use heapless::String as HString;

use crate::app::Ui;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{FileKind, FileRow, FolderError, FolderId, FolderList, FolderRows};
use crate::paint::Paint;
use crate::screens::apps::{SCROLLBAR, row_rect};
use crate::screens::section;
use crate::text::{self, Face};
use crate::theme::{self, BG, DIM, ERROR, ROW_H, ROWS, TEXT, TEXT2};
use crate::widgets;

/// Folders below the root that can be opened; one more is "Too deep to show".
pub const MAX_DEPTH: usize = 8;
/// Entries of a folder that are kept and shown.
pub const MAX_ROWS: usize = 200;

/// How long the node may take to answer a request, ms. The first list of a large card waits for
/// the free-space count, which takes about 10 s and longer while the display is busy, so the wait
/// is generous. A card session that restarted never answers the request it had; after this the
/// page offers to ask again.
pub const ANSWER_MS: u32 = 30_000;
/// What the page says when the list did not come.
pub const STALLED: &str = "Could not read this folder. Press Enter to try again.";

/// The title of the root folder.
pub const ROOT_TITLE: &str = "SD card";
/// What the page says while it waits for the node.
pub const READING: &str = "Reading...";
/// What the page says about a folder without entries.
pub const EMPTY: &str = "This folder is empty.";
/// The last line of a list that was cut.
pub const CUT: &str = "Not all entries are shown.";
/// What the page says when the list was cut and nothing of it is left to show.
pub const CUT_EMPTY: &str = "This folder could not be shown in full.";
/// What the page says about a folder whose structure is damaged.
pub const DAMAGED: &str = "This folder is damaged.";
/// What the page says when the card stopped answering.
pub const NO_ANSWER: &str = "The card did not answer.";
/// The word on a folder that cannot be opened because it lies too deep.
pub const TOO_DEEP: &str = "Too deep to show";

/// A folder name from the card with the mark that says it is not the device's: `/NAME`.
fn marked(name: &str) -> HString<16> {
    fmt!(16, "/{name}")
}

/// A folder name from the card as printable ASCII: every other character is `?`.
pub fn clean_name(s: &str) -> HString<12> {
    let mut out = HString::new();
    for c in s.chars() {
        let c = if c.is_ascii_graphic() || c == ' ' {
            c
        } else {
            '?'
        };
        if out.push(c).is_err() {
            break;
        }
    }
    out
}

/// A folder on the way down from the root.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Level {
    id: FolderId,
    name: HString<12>,
}

/// What the page has for the folder it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    /// Asked, no answer yet.
    Reading,
    /// The entries.
    Rows(FolderRows),
    /// Why there are none.
    Failed(FolderError),
    /// The node refused the request or did not answer in [`ANSWER_MS`]: Enter asks again.
    Stalled,
}

/// The Files page: where it is and what it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Files {
    path: heapless::Vec<Level, MAX_DEPTH>,
    body: Body,
    /// The focused entry.
    pub sel: usize,
    /// The first row shown (an entry, or the note under the last one).
    pub top: usize,
    /// The folder just left by going up: the focus goes back to it.
    came_from: Option<FolderId>,
    /// The list of the folder shown still has to be asked for ([`Ui`] does it at its next step,
    /// because going back has no node at hand).
    pub ask: bool,
    /// When the request that is not answered yet was sent.
    pub asked_ms: Option<u32>,
}

impl Default for Files {
    fn default() -> Self {
        Self::new()
    }
}

impl Files {
    /// The page at the root, waiting for its list.
    pub fn new() -> Self {
        Files {
            path: heapless::Vec::new(),
            body: Body::Reading,
            sel: 0,
            top: 0,
            came_from: None,
            ask: false,
            asked_ms: None,
        }
    }

    /// The folder shown.
    pub fn current(&self) -> FolderId {
        self.path.last().map_or(FolderId(None), |l| l.id)
    }

    /// The header title: the folder's name marked as a card name (`/APPS`, so that it cannot pass
    /// for a title of the device), or "SD card" at the root.
    pub fn title(&self) -> HString<16> {
        match self.path.last() {
            Some(l) => marked(&l.name),
            None => fmt!(16, "{ROOT_TITLE}"),
        }
    }

    /// The header's back label: the folder above (marked), "SD card" above a first-level folder,
    /// or "Storage" at the root.
    pub fn back_label(&self) -> HString<16> {
        match self.path.len() {
            0 => fmt!(16, "Storage"),
            1 => fmt!(16, "{ROOT_TITLE}"),
            n => marked(&self.path[n - 2].name),
        }
    }

    /// Whether this is the root.
    pub fn at_root(&self) -> bool {
        self.path.is_empty()
    }

    /// What the page has for this folder.
    pub fn body(&self) -> &Body {
        &self.body
    }

    /// Goes into a folder of the list and waits for its entries. `false` (and nothing changes)
    /// when that would be deeper than [`MAX_DEPTH`].
    pub fn enter(&mut self, id: FolderId, name: &str) -> bool {
        let level = Level {
            id,
            name: clean_name(name),
        };
        if self.path.push(level).is_err() {
            return false;
        }
        self.body = Body::Reading;
        self.sel = 0;
        self.top = 0;
        self.came_from = None;
        self.ask = true;
        self.asked_ms = None;
        true
    }

    /// Goes up one folder and waits for its entries; the focus will return to the folder left.
    /// `false` at the root.
    pub fn up(&mut self) -> bool {
        let Some(left) = self.path.pop() else {
            return false;
        };
        self.came_from = Some(left.id);
        self.body = Body::Reading;
        self.sel = 0;
        self.top = 0;
        self.ask = true;
        self.asked_ms = None;
        true
    }

    /// Takes the node's answer. A list for another folder than this one is dropped (`false`).
    pub fn accept(&mut self, list: FolderList) -> bool {
        if list.folder != self.current() {
            return false;
        }
        self.asked_ms = None;
        self.body = match list.result {
            Err(e) => Body::Failed(e),
            Ok(mut r) => {
                if r.rows.len() > MAX_ROWS {
                    r.rows.truncate(MAX_ROWS);
                    r.more = true;
                }
                for row in &mut r.rows {
                    row.name = clean_name(&row.name);
                }
                Body::Rows(r)
            }
        };
        self.sel = self
            .came_from
            .take()
            .and_then(|f| {
                self.entries()
                    .iter()
                    .position(|r| r.kind == FileKind::Folder(f))
            })
            .unwrap_or(0);
        self.top = 0;
        self.follow();
        true
    }

    /// The entries, none while reading or after a failure.
    pub fn entries(&self) -> &[FileRow] {
        match &self.body {
            Body::Rows(r) => &r.rows,
            _ => &[],
        }
    }

    /// The list was cut at [`MAX_ROWS`] (or the node said there are more).
    pub fn more(&self) -> bool {
        matches!(&self.body, Body::Rows(r) if r.more)
    }

    /// Rows to draw: the entries and, when the list was cut, the note after them.
    pub fn lines(&self) -> usize {
        self.entries().len() + usize::from(self.more())
    }

    /// The focused entry.
    pub fn selected(&self) -> Option<&FileRow> {
        self.entries().get(self.sel)
    }

    /// Moves the focus by `d` entries and stops at both ends.
    pub fn step(&mut self, d: isize) {
        let n = self.entries().len();
        self.sel = self.sel.saturating_add_signed(d).min(n.saturating_sub(1));
        self.follow();
    }

    /// Scrolls by `d` rows without moving the focus, as a drag does.
    pub fn scroll(&mut self, d: isize) {
        self.top = self
            .top
            .saturating_add_signed(d)
            .min(self.lines().saturating_sub(ROWS));
    }

    /// Keeps the focus on the page; on the last entry the note below it is shown as well.
    fn follow(&mut self) {
        let n = self.entries().len();
        self.sel = self.sel.min(n.saturating_sub(1));
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + ROWS {
            self.top = self.sel + 1 - ROWS;
        }
        if n > 0 && self.sel + 1 == n {
            self.top = self.top.max(self.lines().saturating_sub(ROWS));
        }
        self.top = self.top.min(self.lines().saturating_sub(ROWS));
    }

    /// The position at the right of the header: "3/12" (and "3/200+" for a cut list).
    pub fn position(&self) -> HString<16> {
        let n = self.entries().len();
        if n == 0 {
            HString::new()
        } else if self.more() {
            fmt!(16, "{}/{}+", self.sel + 1, n)
        } else {
            fmt!(16, "{}/{}", self.sel + 1, n)
        }
    }

    /// Gives up waiting: the page offers to ask again.
    pub fn stall(&mut self) {
        self.body = Body::Stalled;
        self.asked_ms = None;
        self.sel = 0;
        self.top = 0;
    }

    /// Asks again after a stall (Enter or a tap). `false` when nothing was stalled.
    pub fn retry(&mut self) -> bool {
        if self.body != Body::Stalled {
            return false;
        }
        self.body = Body::Reading;
        self.ask = true;
        true
    }

    /// When the wait for the node's answer ends, if the page is waiting.
    pub fn answer_deadline(&self) -> Option<u32> {
        match self.body {
            Body::Reading => self.asked_ms.map(|t| t.wrapping_add(ANSWER_MS)),
            _ => None,
        }
    }

    /// The entry under (`x`, `y`) of the screen. On a stalled page any touch on the band counts
    /// as entry 0, which then asks again.
    pub fn entry_at(&self, x: u16, y: u16) -> Option<usize> {
        if self.body == Body::Stalled {
            return crate::theme::CONTENT
                .contains(i32::from(x), i32::from(y))
                .then_some(0);
        }
        (0..ROWS)
            .find(|&n| row_rect(n).contains(i32::from(x), i32::from(y)))
            .map(|n| self.top + n)
            .filter(|&i| i < self.entries().len())
    }
}

/// The right end of an entry's row: "Folder" or the size, with "hidden" in front when it is.
pub fn detail(row: &FileRow) -> HString<24> {
    let what = match row.kind {
        FileKind::Folder(_) => fmt!(16, "Folder"),
        FileKind::File { bytes } => format::bytes(u64::from(bytes)),
    };
    if row.hidden {
        fmt!(24, "hidden, {what}")
    } else {
        fmt!(24, "{what}")
    }
}

/// The word that fills the page when there are no rows.
fn message(f: &Files) -> Option<(&'static str, bool)> {
    match &f.body {
        Body::Reading => Some((READING, false)),
        Body::Stalled => Some((STALLED, true)),
        Body::Failed(FolderError::Damaged) => Some((DAMAGED, true)),
        Body::Failed(FolderError::Card) => Some((NO_ANSWER, true)),
        Body::Rows(r) if r.rows.is_empty() && r.more => Some((CUT_EMPTY, false)),
        Body::Rows(r) if r.rows.is_empty() => Some((EMPTY, false)),
        Body::Rows(_) => None,
    }
}

/// Paints the page: header, then the rows or the word that stands for them.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    let Some(f) = ui.files.as_ref() else {
        return;
    };
    section::paint_header(
        p,
        &section::Header {
            back: &f.back_label(),
            title: &f.title(),
            accent: theme::STORAGE,
            right: &f.position(),
            pills: None,
        },
    );
    if let Some((text, bad)) = message(f) {
        section::paint_message(p, text, if bad { ERROR } else { TEXT2 });
        return;
    }
    let total = f.lines();
    for n in 0..ROWS {
        let i = f.top + n;
        let r = row_rect(n);
        match f.entries().get(i) {
            Some(row) => paint_entry(p, r, row, f.sel == i),
            None if i < total => paint_note(p, r),
            None => paint_blank(p, r),
        }
    }
    if total > ROWS {
        let top = f.top;
        p.cell(
            SCROLLBAR,
            |h| {
                h.usize(total).usize(top);
            },
            |c| widgets::scrollbar(c, SCROLLBAR, total, top, ROWS, theme::STORAGE),
        );
    }
}

fn paint_blank(p: &mut Paint<'_, '_>, r: Rect) {
    p.cell(
        r,
        |h| {
            h.u8(0xF0);
        },
        |c| c.fill_rect(r, BG),
    );
}

fn paint_note(p: &mut Paint<'_, '_>, r: Rect) {
    p.cell(
        r,
        |h| {
            h.u8(0xF1);
        },
        |c| {
            c.fill_rect(r, BG);
            widgets::label_center(c, Face::Small, r, CUT, TEXT2);
        },
    );
}

fn paint_entry(p: &mut Paint<'_, '_>, r: Rect, row: &FileRow, focused: bool) {
    let detail = detail(row);
    let is_folder = matches!(row.kind, FileKind::Folder(_));
    p.cell(
        r,
        |h| {
            h.str(&row.name)
                .str(&detail)
                .bool(focused)
                .bool(row.hidden)
                .bool(is_folder);
        },
        |c| {
            widgets::row_frame(c, r, focused, theme::STORAGE);
            let y = i32::from(r.y);
            let (name_col, side_col) = if row.hidden {
                (DIM, DIM)
            } else {
                (TEXT, TEXT2)
            };
            let right = if is_folder { 292 } else { 312 };
            let side_w = (text::width(&Face::Small.font(), &detail) as i32).min(130);
            widgets::label_right(
                c,
                Face::Small,
                right,
                y,
                ROW_H as i32,
                130,
                &detail,
                side_col,
            );
            widgets::label(
                c,
                Face::Body,
                12,
                y,
                ROW_H as i32,
                (right - side_w - 20).max(40),
                &row.name,
                name_col,
            );
            if is_folder {
                widgets::label_right(
                    c,
                    Face::Body,
                    312,
                    y,
                    ROW_H as i32,
                    12,
                    ">",
                    if focused { theme::STORAGE } else { TEXT2 },
                );
            }
        },
    );
}
