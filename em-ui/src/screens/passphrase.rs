//! The one-time backup passphrase page and its confirmation.
//!
//! The words are shown once in large type. The user then types words 3 and 7 to prove they were
//! written down. The words and the typed input live in fixed buffers that are overwritten when
//! the page is left; the painting cells never hash them (a hash of a word would be a copy of
//! it), they carry a per-flow counter instead.

use embedded_graphics_core::pixelcolor::Rgb565;
use zeroize::Zeroize;

use crate::app::Ui;
use crate::format::fmt;
use crate::geom::Rect;
use crate::model::Passphrase;
use crate::paint::Paint;
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTENT, ERROR, HEADER, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// Words in a passphrase.
pub const WORDS: usize = 8;
/// The words the user types, 0 based: the 3rd and the 7th.
pub const CONFIRM: [usize; 2] = [2, 6];
/// Longest word (BIP39 English).
pub const WORD_MAX: usize = 8;

/// The button under the words and under the input: 28 px tall, so also its touch target.
pub const BUTTON: Rect = Rect::new(60, 192, 200, 28);
/// The typed-word field.
pub const INPUT: Rect = Rect::new(60, 82, 200, 36);

/// Where the user is in the flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The words are on screen.
    Show,
    /// Typing confirmation word `n` (0 or 1 of [`CONFIRM`]).
    Confirm(u8),
}

/// What submitting a typed word did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submit {
    /// Nothing typed.
    Empty,
    /// Not the word asked for.
    Wrong,
    /// Right; the next word is asked.
    Next,
    /// Both words were right.
    Done,
}

/// The flow state. It lives inside the UI for good and is reused: leaving the page overwrites
/// the buffers in place ([`PassFlow::wipe`]).
pub struct PassFlow {
    /// The page is up.
    pub active: bool,
    /// The words.
    pub phrase: Passphrase,
    /// Where the user is.
    pub stage: Stage,
    input: zeroize::Zeroizing<[u8; WORD_MAX]>,
    in_len: u8,
    /// The last word typed was wrong.
    pub wrong: bool,
    flow_id: u8,
    edits: u16,
}

impl Default for PassFlow {
    fn default() -> Self {
        Self::new()
    }
}

impl PassFlow {
    /// An idle flow.
    pub fn new() -> Self {
        PassFlow {
            active: false,
            phrase: Passphrase::new(),
            stage: Stage::Show,
            input: zeroize::Zeroizing::new([0; WORD_MAX]),
            in_len: 0,
            wrong: false,
            flow_id: 0,
            edits: 0,
        }
    }

    /// Starts the page for the words already in [`PassFlow::phrase`].
    pub fn start(&mut self) {
        self.clear_input();
        self.stage = Stage::Show;
        self.wrong = false;
        self.flow_id = self.flow_id.wrapping_add(1);
        self.active = true;
    }

    /// Overwrites the words and the input and ends the page.
    pub fn wipe(&mut self) {
        self.phrase.clear();
        self.clear_input();
        self.stage = Stage::Show;
        self.wrong = false;
        self.active = false;
    }

    fn clear_input(&mut self) {
        self.input.zeroize();
        self.in_len = 0;
        self.edits = self.edits.wrapping_add(1);
    }

    /// The typed letters.
    pub fn typed(&self) -> &[u8] {
        &self.input[..self.in_len as usize]
    }

    /// Adds a typed letter (lowercased); anything but a letter is ignored.
    pub fn type_byte(&mut self, b: u8) {
        if !b.is_ascii_alphabetic() || self.in_len as usize >= WORD_MAX {
            return;
        }
        self.input[self.in_len as usize] = b.to_ascii_lowercase();
        self.in_len += 1;
        self.wrong = false;
        self.edits = self.edits.wrapping_add(1);
    }

    /// Erases the last typed letter. False when there was none.
    pub fn erase(&mut self) -> bool {
        if self.in_len == 0 {
            return false;
        }
        self.in_len -= 1;
        self.input[self.in_len as usize] = 0;
        self.wrong = false;
        self.edits = self.edits.wrapping_add(1);
        true
    }

    /// Checks the typed word against the one asked for.
    pub fn submit(&mut self) -> Submit {
        let Stage::Confirm(n) = self.stage else {
            return Submit::Empty;
        };
        if self.in_len == 0 {
            return Submit::Empty;
        }
        let want = CONFIRM
            .get(n as usize)
            .and_then(|&i| self.phrase.word(i))
            .unwrap_or(&[]);
        let ok = !want.is_empty() && want == self.typed();
        self.clear_input();
        if !ok {
            self.wrong = true;
            return Submit::Wrong;
        }
        if n as usize + 1 < CONFIRM.len() {
            self.stage = Stage::Confirm(n + 1);
            Submit::Next
        } else {
            Submit::Done
        }
    }

    /// Moves from the words to asking for the first confirmation word.
    pub fn begin_confirm(&mut self) {
        self.clear_input();
        self.wrong = false;
        self.stage = Stage::Confirm(0);
    }

    /// Back from the confirmation to the words.
    pub fn show_again(&mut self) {
        self.clear_input();
        self.wrong = false;
        self.stage = Stage::Show;
    }

    /// Test hook: the words and the input are all zero bytes.
    #[cfg(test)]
    pub(crate) fn is_wiped(&self) -> bool {
        self.phrase.is_wiped() && self.in_len == 0 && self.input.iter().all(|&b| b == 0)
    }

    /// Test hook: type a whole word.
    #[cfg(test)]
    pub(crate) fn typed_str(&self) -> &[u8] {
        self.typed()
    }
}

/// The rectangle of word `i` in the grid: two columns of four.
fn word_rect(i: usize) -> Rect {
    let (col, row) = (i / 4, i % 4);
    Rect::new(8 + col as u16 * 156, 68 + row as u16 * 30, 152, 30)
}

fn accent() -> Rgb565 {
    theme::INFO
}

/// Paints the page.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    let f = &ui.pass;
    let id = f.flow_id;
    let confirm = matches!(f.stage, Stage::Confirm(_));
    p.cell(
        HEADER,
        |h| {
            h.u8(id).bool(confirm);
        },
        |c| {
            c.fill_rect(HEADER, theme::SURFACE);
            let font = Face::Body.font();
            let base = text::baseline_in(&font, HEADER.y as i32, HEADER.h as i32);
            text::draw(c, &font, 8, base, "\u{2190}", accent());
            widgets::label(
                c,
                Face::BodyBold,
                28,
                HEADER.y as i32,
                HEADER.h as i32,
                280,
                "Backup passphrase",
                TEXT,
            );
        },
    );
    match f.stage {
        Stage::Show => {
            let r = Rect::new(8, CONTENT.y + 2, 304, 20);
            p.cell(
                r,
                |h| {
                    h.u8(id);
                },
                |c| {
                    c.fill_rect(r, BG);
                    widgets::label(
                        c,
                        Face::Small,
                        8,
                        r.y as i32,
                        r.h as i32,
                        304,
                        "Write all 8 words down. They are shown only once.",
                        theme::CONTACTS,
                    );
                },
            );
            for i in 0..WORDS {
                let r = word_rect(i);
                // No word text in the hash: only which cell of which flow this is.
                p.cell(
                    r,
                    |h| {
                        h.u8(id).usize(i);
                    },
                    |c| {
                        c.fill_rect(r, BG);
                        let num = fmt!(4, "{}", i + 1);
                        widgets::label(
                            c,
                            Face::Small,
                            r.x as i32 + 2,
                            r.y as i32,
                            r.h as i32,
                            14,
                            &num,
                            TEXT2,
                        );
                        if let Some(w) = ui.pass.phrase.word(i)
                            && let Ok(s) = core::str::from_utf8(w)
                        {
                            widgets::label(
                                c,
                                Face::LargeBold,
                                r.x as i32 + 20,
                                r.y as i32,
                                r.h as i32,
                                130,
                                s,
                                TEXT,
                            );
                        }
                    },
                );
            }
            paint_button(p, "I wrote it down", id, 0);
        }
        Stage::Confirm(n) => {
            let word_no = CONFIRM.get(n as usize).map_or(0, |i| i + 1);
            let r = Rect::new(8, CONTENT.y + 6, 304, 26);
            p.cell(
                r,
                |h| {
                    h.u8(id).u8(n);
                },
                |c| {
                    c.fill_rect(r, BG);
                    let t = fmt!(40, "Type word {word_no} of the passphrase");
                    widgets::label_center(c, Face::Body, r, &t, TEXT);
                },
            );
            p.cell(
                INPUT,
                |h| {
                    h.u8(id).u8(n).u16(f.edits).u8(f.in_len).bool(f.wrong);
                },
                |c| {
                    c.fill_rect(INPUT, theme::SURFACE);
                    widgets::outline(c, INPUT, if f.wrong { ERROR } else { accent() });
                    let font = Face::LargeBold.font();
                    let base = text::baseline_in(&font, INPUT.y as i32, INPUT.h as i32);
                    // Typed letters, then a caret.
                    if let Ok(s) = core::str::from_utf8(f.typed()) {
                        let end = text::draw(c, &font, INPUT.x as i32 + 10, base, s, TEXT);
                        c.fill_rect(
                            rect(end + 2, INPUT.y as i32 + 8, 2, INPUT.h as i32 - 16),
                            accent(),
                        );
                    }
                },
            );
            let r = Rect::new(8, 126, 304, 22);
            p.cell(
                r,
                |h| {
                    h.u8(id).bool(f.wrong).u8(n);
                },
                |c| {
                    c.fill_rect(r, BG);
                    if f.wrong {
                        widgets::label_center(
                            c,
                            Face::Body,
                            r,
                            "Not the same word. Try again.",
                            ERROR,
                        );
                    } else {
                        widgets::label_center(
                            c,
                            Face::Small,
                            r,
                            "Lowercase letters, then Enter.",
                            TEXT2,
                        );
                    }
                },
            );
            let r = Rect::new(8, 154, 304, 20);
            p.cell(
                r,
                |h| {
                    h.u8(id).u8(n);
                },
                |c| {
                    c.fill_rect(r, BG);
                    let t = fmt!(40, "Word {} of {}", n + 1, CONFIRM.len());
                    widgets::label_center(c, Face::Small, r, &t, TEXT2);
                },
            );
            paint_button(p, "Show the words again", id, 1);
        }
    }
}

fn paint_button(p: &mut Paint<'_, '_>, label: &'static str, id: u8, kind: u8) {
    p.cell(
        BUTTON,
        |h| {
            h.u8(id).u8(kind).str(label);
        },
        |c| {
            c.fill_rect(BUTTON, BG);
            // Kept inside the cell so it never overdraws the hint bar.
            widgets::button(c, BUTTON, label, kind == 0, true, accent());
        },
    );
}

// Neither the words nor the typed letters may reach logs through `{:?}`.
impl core::fmt::Debug for PassFlow {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PassFlow")
            .field("active", &self.active)
            .field("stage", &self.stage)
            .field("wrong", &self.wrong)
            .field("typed", &format_args!("<{} letters>", self.in_len))
            .field("phrase", &self.phrase)
            .finish()
    }
}
