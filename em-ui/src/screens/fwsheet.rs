//! The firmware-update sheets: the decision about a verified image ("Update ready" for a signed,
//! newer one; "Custom firmware" for anything unsigned, foreign-keyed or not newer), the
//! questions the update screens ask (restart, older or same version, discard) and the web-upload
//! address as a QR code ([`QrSheet`]).
//!
//! The decision sheet is the only place where a custom image can be installed, so it is built
//! to resist a careless or hurried press and a spoofed screen:
//!
//! * for [`GUARD_MS`] after it appears every key and touch is ignored;
//! * Discard has the focus when it opens. On a custom image Esc (or Backspace on an empty code)
//!   is Discard; on a signed one Esc and Backspace only close the sheet, deciding nothing (a
//!   signed image has no deadline, and the sheet opens again from the update page, the status
//!   bar and the shade);
//! * a custom image installs only after the first four hex characters of its SHA-256 were typed
//!   in; until they match, both install buttons do nothing, and Enter on anything else never
//!   installs;
//! * the trust level is a fixed phrase in its own row, the version is shown in quotes as the
//!   untrusted text it is, and 128 bits of the hash, the source and every warning are drawn (the
//!   hash and the source on a signed image's sheet too);
//! * a tap outside the sheet does nothing.
//!
//! Layout is shared by painting and hit-testing ([`Decide::layout`]).

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;

use crate::format::fmt;
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::paint::Paint;
use crate::qr::{self, QrBits};
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTACTS, DIM, ERROR, FOCUS, INFO, SURFACE, TEXT, TEXT2};
use crate::update::{
    Decision, PendingImage, Secret, Trust, UpdateSource, Version, Via, WEB_URL_MAX, WebWindow,
};
use crate::widgets::{self, rect};

/// Input is ignored for this long after a decision sheet appears.
pub const GUARD_MS: u32 = 1_500;
/// Characters of the hash the user types.
pub const CODE_LEN: usize = 4;

const PAD: i32 = 6;
const TITLE_H: i32 = 18;
const ROW_H: i32 = 14;
const BTN_H: i32 = 28;
const BTN_GAP: i32 = 2;
const CODE_H: i32 = 24;
const LABEL_W: i32 = 56;
const ASK_W: i32 = 296;
/// Width of the decision sheets.
const SHEET_W: i32 = 312;
const ASK_LH: i32 = 15;

/// The "From" row's text: the way the image came ("URL", "Web", "Bluetooth") and the other
/// end, cleaned and cut ([`clean`]).
pub fn source_text(src: &UpdateSource) -> HString<64> {
    let label: HString<48> = clean(&src.label);
    fmt!(64, "{} {label}", via_word(src.via))
}

/// The word for the way an image came.
pub const fn via_word(v: Via) -> &'static str {
    match v {
        Via::Url => "URL",
        Via::Web => "Web",
        Via::Ble => "Bluetooth",
    }
}

/// `s` as untrusted display text: printable ASCII only, quotes softened, cut at `N` bytes.
pub fn clean<const N: usize>(s: &str) -> HString<N> {
    let mut out = HString::new();
    for ch in s.chars() {
        let c = match ch {
            '"' => '\'',
            ' '..='~' => ch,
            _ => '?',
        };
        if out.push(c).is_err() {
            break;
        }
    }
    out
}

/// `m:ss` for `s` seconds.
pub fn mmss(s: u32) -> HString<12> {
    fmt!(12, "{}:{:02}", s / 60, s % 60)
}

/// Seconds left of a countdown that read `base` seconds when `at_ms` was the time, at `now`.
pub fn left_now(base: Option<u32>, at_ms: u32, now: u32) -> Option<u32> {
    base.map(|b| b.saturating_sub(now.wrapping_sub(at_ms) / 1000))
}

/// What a sheet asks the UI to do after an input event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SheetOut {
    /// Nothing more.
    Stay,
    /// Send this decision to the node.
    Decide(Decision),
    /// The press was refused; say why.
    Reject(&'static str),
    /// A question was answered yes.
    Yes,
    /// A question was answered no.
    No,
    /// The sheet was put away without a decision (a signed image's Esc).
    Dismiss,
}

/// Where a touch landed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// Off the sheet: nothing happens.
    Outside,
    /// On the sheet, on nothing.
    Body,
    /// On slot `i` (see [`Decide::slots`]).
    Slot(usize),
}

/// A focusable part of the decision sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// The field for the hash characters.
    Code,
    /// Boot into the image now.
    RestartNow,
    /// Boot into it at the next restart.
    Later,
    /// Throw it away.
    Discard,
    /// Install, then restart.
    InstallRestart,
    /// Install, restart later.
    InstallLater,
}

impl Slot {
    fn label(self) -> &'static str {
        match self {
            Slot::Code => "",
            Slot::RestartNow => "Restart now",
            Slot::Later => "Later",
            Slot::Discard => "Discard",
            Slot::InstallRestart => "Install & restart",
            Slot::InstallLater => "Install, restart later",
        }
    }
}

/// The decision sheet for one verified image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decide {
    /// The image.
    pub img: PendingImage,
    /// The hash characters typed so far, lowercase.
    pub code: HString<CODE_LEN>,
    /// The focused slot (an index into [`Decide::slots`]).
    pub focus: usize,
    /// When the sheet appeared (the UI's ms clock).
    pub at_ms: u32,
    /// When the countdown was last read from the node.
    pub left_at_ms: u32,
    /// The user typed all four characters and they did not match.
    pub miss: bool,
}

impl Decide {
    /// A sheet for `img`, appearing at `now`, with Discard focused.
    pub fn new(img: PendingImage, now: u32) -> Self {
        let mut d = Decide {
            img,
            code: HString::new(),
            focus: 0,
            at_ms: now,
            left_at_ms: now,
            miss: false,
        };
        d.focus = d
            .slots()
            .iter()
            .position(|&s| s == Slot::Discard)
            .unwrap_or(0);
        d
    }

    /// The focusable parts, top to bottom.
    pub fn slots(&self) -> heapless::Vec<Slot, 4> {
        let mut v = heapless::Vec::new();
        let all: &[Slot] = if self.img.needs_code() {
            &[
                Slot::Code,
                Slot::InstallRestart,
                Slot::InstallLater,
                Slot::Discard,
            ]
        } else {
            &[Slot::RestartNow, Slot::Later, Slot::Discard]
        };
        for &s in all {
            let _ = v.push(s);
        }
        v
    }

    /// The slot with the focus.
    pub fn focused(&self) -> Slot {
        self.slots()
            .get(self.focus)
            .copied()
            .unwrap_or(Slot::Discard)
    }

    /// The typed characters match the first four hex characters of the hash.
    pub fn code_ok(&self) -> bool {
        self.code.len() == CODE_LEN && self.code.as_bytes() == self.want_code()
    }

    fn want_code(&self) -> [u8; CODE_LEN] {
        let h = b"0123456789abcdef";
        let s = &self.img.sha256;
        [
            h[usize::from(s[0] >> 4)],
            h[usize::from(s[0] & 15)],
            h[usize::from(s[1] >> 4)],
            h[usize::from(s[1] & 15)],
        ]
    }

    /// Whether `slot` can act now: the install buttons need the right code.
    pub fn enabled(&self, slot: Slot) -> bool {
        match slot {
            Slot::InstallRestart | Slot::InstallLater => self.code_ok(),
            _ => true,
        }
    }

    /// Takes a new countdown reading (the sheet keeps counting between readings).
    pub fn set_left(&mut self, left: Option<u32>, now: u32) {
        self.img.left_s = left;
        self.left_at_ms = now;
    }

    /// Seconds left now.
    pub fn left(&self, now: u32) -> Option<u32> {
        left_now(self.img.left_s, self.left_at_ms, now)
    }

    fn typed_code(&self) -> [u8; CODE_LEN] {
        let mut c = [0u8; CODE_LEN];
        c.copy_from_slice(self.code.as_bytes());
        c
    }

    fn activate(&mut self) -> SheetOut {
        match self.focused() {
            Slot::Code => SheetOut::Stay,
            Slot::Discard => SheetOut::Decide(Decision::Discard),
            Slot::RestartNow => SheetOut::Decide(Decision::RestartNow),
            Slot::Later => SheetOut::Decide(Decision::Later),
            s @ (Slot::InstallRestart | Slot::InstallLater) => {
                if !self.enabled(s) {
                    return SheetOut::Reject("Type the first 4 characters of the hash first.");
                }
                let hex4 = self.typed_code();
                SheetOut::Decide(if s == Slot::InstallRestart {
                    Decision::InstallRestart { hex4 }
                } else {
                    Decision::InstallLater { hex4 }
                })
            }
        }
    }

    /// One key or trackball event at time `now`.
    pub fn input(&mut self, ev: InputEvent, now: u32) -> SheetOut {
        if now.wrapping_sub(self.at_ms) < GUARD_MS {
            return SheetOut::Stay;
        }
        let custom = self.img.needs_code();
        // Esc is the safe choice: Discard for a custom image (it has a deadline anyway); for a
        // signed one, nothing at all (Later would install it).
        let esc = if custom {
            SheetOut::Decide(Decision::Discard)
        } else {
            SheetOut::Dismiss
        };
        match ev {
            InputEvent::Key(Key::Other(0x1B)) => esc,
            InputEvent::Click | InputEvent::Key(Key::Enter) => self.activate(),
            InputEvent::Ball { dy, dx } => {
                let n = self.slots().len();
                if dy != 0 {
                    self.focus = self
                        .focus
                        .saturating_add_signed(dy.signum().into())
                        .min(n - 1);
                } else if custom && dx != 0 && matches!(self.focus, 1 | 2) {
                    self.focus = if dx > 0 { 2 } else { 1 };
                }
                SheetOut::Stay
            }
            InputEvent::Key(Key::Char(b)) if custom && b.is_ascii_hexdigit() => {
                if self.code.len() == CODE_LEN {
                    self.code.clear();
                }
                let _ = self.code.push(b.to_ascii_lowercase() as char);
                self.miss = self.code.len() == CODE_LEN && !self.code_ok();
                SheetOut::Stay
            }
            InputEvent::Key(Key::Backspace) => {
                if custom && self.code.pop().is_some() {
                    self.miss = false;
                    SheetOut::Stay
                } else {
                    esc
                }
            }
            _ => SheetOut::Stay,
        }
    }

    /// A tap on slot `i` (a touch counts as an activation; the guard applies).
    pub fn tap(&mut self, i: usize, now: u32) -> SheetOut {
        if now.wrapping_sub(self.at_ms) < GUARD_MS || i >= self.slots().len() {
            return SheetOut::Stay;
        }
        self.focus = i;
        self.activate()
    }

    fn rows(&self) -> heapless::Vec<Row, 8> {
        let img = &self.img;
        let mut v = heapless::Vec::new();
        if !img.needs_code() {
            let _ = v.push(Row::Sha);
            let _ = v.push(Row::From);
            return v;
        }
        let _ = v.push(Row::Trust);
        let _ = v.push(Row::Version);
        let _ = v.push(Row::Sha);
        let _ = v.push(Row::From);
        if img.downgrade_from.is_some() {
            let _ = v.push(Row::Downgrade);
        } else if img.same_version {
            let _ = v.push(Row::Same);
        }
        if img.no_key {
            let _ = v.push(Row::NoKey);
        }
        if img.plain_http {
            let _ = v.push(Row::Http);
        } else if img.https_unverified {
            let _ = v.push(Row::Https);
        }
        v
    }

    fn body(&self) -> HString<160> {
        let v: HString<VERSION_LEN> = clean(&self.img.version);
        fmt!(
            160,
            "{v} is verified and signed by the EmberMesh key. Restart now to use it, or choose Later."
        )
    }

    /// The sheet's rectangle, the focusable slots and the first row's top.
    pub fn layout(&self) -> Layout {
        let rows = self.rows();
        let custom = self.img.needs_code();
        // Both sheets are as wide as the hash row needs.
        let w = SHEET_W;
        let body_rows = if custom {
            0
        } else {
            wrap_rows(&self.body(), (w - 16 - 8) as u32, Face::Small)
        };
        let n_btn = 3;
        let mut h = PAD + TITLE_H + 3;
        if custom {
            h += rows.len() as i32 * ROW_H + 3 + CODE_H + 3 + 2 * BTN_H + BTN_GAP;
        } else {
            h += body_rows * ASK_LH + 3 + rows.len() as i32 * ROW_H + 6 + n_btn * (BTN_H + BTN_GAP);
        }
        h += PAD;
        let y = 20 + (220 - h) / 2;
        let sheet = rect((320 - w) / 2, y, w, h);
        let x = sheet.x as i32 + 8;
        let inner = w - 16;
        let mut slots: heapless::Vec<(Slot, Rect), 4> = heapless::Vec::new();
        let mut cy = y + PAD + TITLE_H + 3;
        let rows_top = cy;
        if custom {
            cy += rows.len() as i32 * ROW_H + 3;
            let _ = slots.push((Slot::Code, rect(x, cy, inner, CODE_H)));
            cy += CODE_H + 3;
            let half = (inner - 4) / 2;
            let _ = slots.push((Slot::InstallRestart, rect(x, cy, half, BTN_H)));
            let _ = slots.push((Slot::InstallLater, rect(x + half + 4, cy, half, BTN_H)));
            cy += BTN_H + BTN_GAP;
            let _ = slots.push((Slot::Discard, rect(x, cy, inner, BTN_H)));
        } else {
            let body_top = cy;
            cy += body_rows * ASK_LH + 3 + rows.len() as i32 * ROW_H + 6;
            for s in [Slot::RestartNow, Slot::Later, Slot::Discard] {
                let _ = slots.push((s, rect(x, cy, inner, BTN_H)));
                cy += BTN_H + BTN_GAP;
            }
            return Layout {
                sheet,
                slots,
                rows_top: body_top,
                rows,
            };
        }
        Layout {
            sheet,
            slots,
            rows_top,
            rows,
        }
    }

    /// What a touch at (`x`, `y`) lands on.
    pub fn hit(&self, x: u16, y: u16) -> Hit {
        let l = self.layout();
        if !l.sheet.contains(i32::from(x), i32::from(y)) {
            return Hit::Outside;
        }
        l.slots
            .iter()
            .position(|(_, r)| {
                // The touch target is the drawn button grown by its gaps.
                rect(
                    i32::from(r.x) - 2,
                    i32::from(r.y) - 1,
                    i32::from(r.w) + 4,
                    i32::from(r.h) + 2,
                )
                .contains(i32::from(x), i32::from(y))
            })
            .map_or(Hit::Body, Hit::Slot)
    }

    /// Paints the sheet.
    pub fn paint(&self, p: &mut Paint<'_, '_>, now: u32) {
        let l = self.layout();
        let img = &self.img;
        let custom = img.needs_code();
        let accent = if custom { ERROR } else { INFO };
        let title = if custom {
            "Custom firmware"
        } else {
            "Update ready"
        };
        let sheet = l.sheet;
        let body = if custom { HString::new() } else { self.body() };
        let ver: HString<VERSION_LEN> = clean(&img.version);
        let down: HString<VERSION_LEN> = img
            .downgrade_from
            .as_ref()
            .map(|v| clean(v))
            .unwrap_or_default();
        let label: HString<48> = clean(&img.source.label);
        p.cell(
            sheet,
            |h| {
                h.str(title)
                    .str(&ver)
                    .str(&down)
                    .bool(img.same_version)
                    .str(&label)
                    .u8(img.trust as u8)
                    .u8(img.source.via as u8)
                    .bool(img.no_key)
                    .bool(img.https_unverified)
                    .bool(img.plain_http)
                    .bool(custom)
                    .bytes(&img.sha256)
                    .bytes(&img.key_prefix.unwrap_or_default())
                    .bool(img.key_prefix.is_some());
            },
            |c| {
                c.fill_rect(sheet, SURFACE);
                widgets::outline(c, sheet, accent);
                let x = sheet.x as i32 + 8;
                let inner = sheet.w as i32 - 16;
                let ty = sheet.y as i32 + PAD;
                widgets::label(c, Face::BodyBold, x, ty, TITLE_H, inner - 70, title, TEXT);
                let mut y = l.rows_top;
                if !custom {
                    let f = Face::Small.font();
                    let mut n = 0;
                    text::wrap(&f, &body, inner as u32 - 8, &mut |r| {
                        let base = text::baseline_in(&f, y + n * ASK_LH, ASK_LH);
                        text::draw(c, &f, x + 4, base, &body[r], TEXT2);
                        n += 1;
                    });
                    y += n * ASK_LH + 3;
                }
                for row in &l.rows {
                    self.paint_row(c, *row, x, y, inner, &ver, &down, &label);
                    y += ROW_H;
                }
            },
        );
        // The countdown: its own cell, so a tick repaints only it. Only a custom image has one;
        // a signed image waits as long as it takes.
        let left = if custom { self.left(now) } else { None };
        let cd = rect(
            sheet.x as i32 + sheet.w as i32 - 8 - 76,
            sheet.y as i32 + PAD,
            76,
            TITLE_H,
        );
        p.cell(
            cd,
            |h| {
                h.u32(left.unwrap_or(u32::MAX));
            },
            |c| {
                c.fill_rect(cd, SURFACE);
                if let Some(s) = left {
                    let t = fmt!(16, "Auto {}", mmss(s));
                    let col = if s <= 10 { ERROR } else { TEXT2 };
                    widgets::label_right(
                        c,
                        Face::Small,
                        i32::from(cd.x) + 76,
                        i32::from(cd.y),
                        TITLE_H,
                        76,
                        &t,
                        col,
                    );
                }
            },
        );
        for (i, (slot, r)) in l.slots.iter().enumerate() {
            let focused = i == self.focus;
            let (slot, r) = (*slot, *r);
            if slot == Slot::Code {
                let code = self.code.clone();
                let miss = self.miss;
                p.cell(
                    r,
                    |h| {
                        h.str(&code).bool(focused).bool(miss);
                    },
                    |c| paint_code(c, r, &code, focused, miss, self.code_ok()),
                );
                continue;
            }
            let on = self.enabled(slot);
            p.cell(
                r,
                |h| {
                    h.u8(slot as u8).bool(focused).bool(on);
                },
                |c| {
                    let danger = matches!(slot, Slot::InstallRestart | Slot::InstallLater);
                    widgets::button(
                        c,
                        r,
                        slot.label(),
                        focused,
                        on,
                        if danger { ERROR } else { INFO },
                    );
                },
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_row(
        &self,
        c: &mut crate::Canvas<'_>,
        row: Row,
        x: i32,
        y: i32,
        inner: i32,
        ver: &str,
        down: &str,
        label: &str,
    ) {
        let img = &self.img;
        let (name, face, col): (&str, Face, Rgb565) = match row {
            Row::Trust => ("Trust", Face::Small, TEXT),
            Row::Version => ("Version", Face::Small, TEXT),
            Row::Sha => ("SHA-256", Face::Mono, TEXT),
            Row::From => ("From", Face::Small, TEXT),
            _ => ("", Face::Small, CONTACTS),
        };
        let vx = x + LABEL_W;
        match row {
            Row::Trust => {
                let (t, col) = match img.trust {
                    Trust::Signed => (HString::<40>::try_from("EmberMesh key (signed)"), TEXT),
                    Trust::Unsigned => (HString::try_from("UNSIGNED"), ERROR),
                    Trust::ForeignKey => {
                        let k = img.key_prefix.unwrap_or_default();
                        let t = fmt!(
                            40,
                            "FOREIGN KEY {:02x}{:02x}{:02x}{:02x}",
                            k[0],
                            k[1],
                            k[2],
                            k[3]
                        );
                        (Ok(t), ERROR)
                    }
                };
                widgets::label(c, Face::Small, x, y, ROW_H, LABEL_W, name, TEXT2);
                widgets::label(
                    c,
                    Face::BodyBold,
                    vx,
                    y - 1,
                    ROW_H + 2,
                    inner - LABEL_W,
                    t.as_deref().unwrap_or(""),
                    col,
                );
            }
            Row::Version => {
                let t = if img.version.is_empty() {
                    fmt!(40, "unknown")
                } else {
                    fmt!(40, "\"{ver}\"")
                };
                widgets::label(c, Face::Small, x, y, ROW_H, LABEL_W, name, TEXT2);
                widgets::label(c, face, vx, y, ROW_H, inner - LABEL_W, &t, col);
            }
            Row::Sha => {
                let s = &img.sha256;
                let t = fmt!(
                    40,
                    "{:02x}{:02x}{:02x}{:02x} {:02x}{:02x}{:02x}{:02x} {:02x}{:02x}{:02x}{:02x} {:02x}{:02x}{:02x}{:02x}",
                    s[0],
                    s[1],
                    s[2],
                    s[3],
                    s[4],
                    s[5],
                    s[6],
                    s[7],
                    s[8],
                    s[9],
                    s[10],
                    s[11],
                    s[12],
                    s[13],
                    s[14],
                    s[15]
                );
                widgets::label(c, Face::Small, x, y, ROW_H, LABEL_W, name, TEXT2);
                widgets::label(c, face, vx, y, ROW_H, inner - LABEL_W, &t, col);
            }
            Row::From => {
                let t = fmt!(64, "{} {label}", via_word(img.source.via));
                widgets::label(c, Face::Small, x, y, ROW_H, LABEL_W, name, TEXT2);
                widgets::label(c, face, vx, y, ROW_H, inner - LABEL_W, &t, col);
            }
            Row::Downgrade => {
                // A candidate's number makes the line too long: then without the product's name,
                // so that both versions are whole.
                let line = |from: &str| fmt!(80, "DOWNGRADE {from} \u{2192} {ver}");
                let mut t = line(down);
                if text::width(&Face::Small.font(), &t) > inner as u32 {
                    t = line(down.strip_prefix("EmberMesh ").unwrap_or(down));
                }
                widgets::label(c, Face::Small, x, y, ROW_H, inner, &t, ERROR);
            }
            Row::Same => drop(widgets::label(
                c,
                Face::Small,
                x,
                y,
                ROW_H,
                inner,
                "Same version as the running one",
                CONTACTS,
            )),
            Row::NoKey => drop(widgets::label(
                c,
                Face::Small,
                x,
                y,
                ROW_H,
                inner,
                "! No update key: accepts unsigned from anyone",
                CONTACTS,
            )),
            Row::Https => drop(widgets::label(
                c,
                Face::Small,
                x,
                y,
                ROW_H,
                inner,
                "! Server identity not verified (https)",
                CONTACTS,
            )),
            Row::Http => drop(widgets::label(
                c,
                Face::Small,
                x,
                y,
                ROW_H,
                inner,
                "! Not encrypted, server not verified (http)",
                CONTACTS,
            )),
        }
    }
}

const VERSION_LEN: usize = crate::update::VERSION_MAX;

fn paint_code(c: &mut crate::Canvas<'_>, r: Rect, code: &str, focused: bool, miss: bool, ok: bool) {
    c.fill_rect(r, if focused { FOCUS } else { SURFACE });
    let x = i32::from(r.x);
    let y = i32::from(r.y);
    widgets::label(
        c,
        Face::Small,
        x + 2,
        y,
        i32::from(r.h),
        110,
        "First 4 of the hash:",
        TEXT2,
    );
    let bx = x + 116;
    for i in 0..CODE_LEN as i32 {
        let b = rect(bx + i * 22, y + 1, 20, i32::from(r.h) - 2);
        c.fill_rect(b, BG);
        widgets::outline(
            c,
            b,
            if focused {
                INFO
            } else if miss {
                ERROR
            } else {
                FOCUS
            },
        );
        let ch = code.get(i as usize..i as usize + 1).unwrap_or("");
        widgets::label_center(c, Face::Body, b, ch, TEXT);
    }
    let note = if ok {
        ("OK", theme::CHANNELS)
    } else if miss {
        ("No match", ERROR)
    } else {
        ("", DIM)
    };
    widgets::label(
        c,
        Face::Small,
        bx + 4 * 22 + 4,
        y,
        i32::from(r.h),
        i32::from(r.w) - (bx + 4 * 22 + 4 - x) - 2,
        note.0,
        note.1,
    );
}

/// What a decision sheet shows beside its title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Trust,
    Version,
    Sha,
    From,
    Downgrade,
    Same,
    NoKey,
    Https,
    Http,
}

/// Where a decision sheet's parts are.
#[derive(Clone, Debug)]
pub struct Layout {
    /// The sheet.
    pub sheet: Rect,
    /// Its focusable parts.
    pub slots: heapless::Vec<(Slot, Rect), 4>,
    /// Top of the first row (or of the paragraph).
    pub rows_top: i32,
    rows: heapless::Vec<Row, 8>,
}

fn wrap_rows(s: &str, w: u32, face: Face) -> i32 {
    let f = face.font();
    let mut n = 0;
    text::wrap(&f, s, w, &mut |_| n += 1);
    n
}

/// What a question asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskKind {
    /// Restart into the staged image.
    Restart(Version),
    /// Install an image with the running version (this one).
    Same(Version),
    /// Install an image that is not newer.
    Older {
        /// Its version.
        version: Version,
        /// The running version.
        running: Version,
    },
    /// Throw the staged image away.
    DiscardStaged,
    /// Leave the settings form with unsaved changes.
    DiscardChanges,
}

/// A question with two buttons; the safe one has the focus.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    /// What it asks.
    pub kind: AskKind,
    /// The focused button: 0 yes, 1 no.
    pub sel: usize,
}

impl Ask {
    /// A question with the safe answer focused.
    pub fn new(kind: AskKind) -> Self {
        Ask { kind, sel: 1 }
    }

    fn texts(&self) -> (&'static str, HString<160>, &'static str, &'static str) {
        match &self.kind {
            AskKind::Restart(v) => {
                let v: HString<VERSION_LEN> = clean(v);
                (
                    "Restart now?",
                    fmt!(160, "The device restarts and starts {v}."),
                    "Restart",
                    "Cancel",
                )
            }
            AskKind::Same(v) => {
                let v: HString<VERSION_LEN> = clean(v);
                (
                    "Same version",
                    fmt!(
                        160,
                        "{v} is the same version as the running one. Install it again?"
                    ),
                    "Install",
                    "Cancel",
                )
            }
            AskKind::Older { version, running } => {
                let (a, b): (HString<VERSION_LEN>, HString<VERSION_LEN>) =
                    (clean(version), clean(running));
                (
                    "Older version",
                    fmt!(160, "{a} is older than {b}. Installing may undo fixes."),
                    "Install",
                    "Cancel",
                )
            }
            AskKind::DiscardStaged => (
                "Discard update?",
                fmt!(
                    160,
                    "The staged update is deleted. The running firmware stays. Restart the T-Deck \
                     before another update."
                ),
                "Discard",
                "Cancel",
            ),
            AskKind::DiscardChanges => (
                "Discard changes?",
                fmt!(160, "The settings you typed are not saved."),
                "Discard",
                "Keep editing",
            ),
        }
    }

    fn geometry(&self) -> (Rect, i32, [Rect; 2]) {
        let (_, body, _, _) = self.texts();
        let n = wrap_rows(&body, (ASK_W - 24) as u32, Face::Small);
        let h = PAD + TITLE_H + 3 + n * ASK_LH + 6 + 2 * (BTN_H + BTN_GAP) + PAD;
        let y = 20 + (220 - h) / 2;
        let sheet = rect((320 - ASK_W) / 2, y, ASK_W, h);
        let bx = sheet.x as i32 + 12;
        let by = y + PAD + TITLE_H + 3 + n * ASK_LH + 6;
        let w = ASK_W - 24;
        (
            sheet,
            n,
            [
                rect(bx, by, w, BTN_H),
                rect(bx, by + BTN_H + BTN_GAP, w, BTN_H),
            ],
        )
    }

    /// One key or trackball event.
    pub fn input(&mut self, ev: InputEvent) -> SheetOut {
        match ev {
            InputEvent::Ball { dy, .. } if dy != 0 => {
                self.sel = self.sel.saturating_add_signed(dy.signum().into()).min(1);
                SheetOut::Stay
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => {
                if self.sel == 0 {
                    SheetOut::Yes
                } else {
                    SheetOut::No
                }
            }
            InputEvent::Key(Key::Backspace | Key::Other(0x1B)) => SheetOut::No,
            _ => SheetOut::Stay,
        }
    }

    /// What a touch lands on: button `i`, the body or outside.
    pub fn hit(&self, x: u16, y: u16) -> Hit {
        let (sheet, _, btn) = self.geometry();
        let (xi, yi) = (i32::from(x), i32::from(y));
        if !sheet.contains(xi, yi) {
            return Hit::Outside;
        }
        btn.iter()
            .position(|r| {
                rect(
                    i32::from(r.x),
                    i32::from(r.y) - 1,
                    i32::from(r.w),
                    i32::from(r.h) + 2,
                )
                .contains(xi, yi)
            })
            .map_or(Hit::Body, Hit::Slot)
    }

    /// Paints the question.
    pub fn paint(&self, p: &mut Paint<'_, '_>) {
        let (title, body, yes, no) = self.texts();
        let (sheet, _, btn) = self.geometry();
        let sel = self.sel;
        p.cell(
            sheet,
            |h| {
                h.str(title).str(&body).usize(sel);
            },
            |c| {
                c.fill_rect(sheet, SURFACE);
                widgets::outline(c, sheet, INFO);
                let x = sheet.x as i32 + 12;
                widgets::label(
                    c,
                    Face::BodyBold,
                    x,
                    sheet.y as i32 + PAD,
                    TITLE_H,
                    ASK_W - 24,
                    title,
                    TEXT,
                );
                let f = Face::Small.font();
                let top = sheet.y as i32 + PAD + TITLE_H + 3;
                let mut n = 0;
                text::wrap(&f, &body, (ASK_W - 24) as u32, &mut |r| {
                    let base = text::baseline_in(&f, top + n * ASK_LH, ASK_LH);
                    text::draw(c, &f, x, base, &body[r], TEXT2);
                    n += 1;
                });
                for (i, (r, label)) in btn.iter().zip([yes, no]).enumerate() {
                    widgets::button(c, *r, label, i == sel, true, INFO);
                }
            },
        );
    }
}

/// The web-upload address as a QR code, over the whole screen, with the address and the code
/// as text under it when they fit. Enter, Esc, Backspace or a tap closes it. It holds the
/// address (with the window's code) only while it is up; both are wiped when it closes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrSheet {
    /// The address it shows.
    pub url: Secret<WEB_URL_MAX>,
    code: Secret<16>,
    /// `None` when the address does not fit a QR code.
    bits: Option<QrBits>,
}

/// Pixels a module at most.
const QR_MAX_SCALE: u16 = 6;
/// Height of the address line, the code line and the hint line under the code.
const QR_ADDR_H: i32 = 16;
const QR_CODE_H: i32 = 20;
const QR_HINT_H: i32 = 14;
/// Margin above the code and between the parts.
const QR_TOP: i32 = 3;

impl QrSheet {
    /// The sheet for `w`'s address.
    pub fn new(w: &WebWindow) -> Self {
        QrSheet {
            url: w.url.clone(),
            code: Secret::from_str_lossy(w.code()),
            bits: QrBits::encode(w.url.as_str()),
        }
    }

    /// The encoded address, when it fits a QR code.
    pub fn bits(&self) -> Option<&QrBits> {
        self.bits.as_ref()
    }

    /// Pixels a module and the code's square (quiet zone included), centred at the top.
    pub fn qr_rect(&self) -> Option<(u16, Rect)> {
        let bits = self.bits.as_ref()?;
        let room = 240 - QR_TOP - QR_ADDR_H - QR_CODE_H - QR_HINT_H - 2;
        let scale = bits.scale_for(room as u16, QR_MAX_SCALE);
        if scale == 0 {
            return None;
        }
        let side = i32::from(bits.side(scale));
        Some((scale, rect((320 - side) / 2, QR_TOP, side, side)))
    }

    /// One key or trackball event: Enter, Esc, Backspace or a click closes it.
    pub fn input(&mut self, ev: InputEvent) -> SheetOut {
        match ev {
            InputEvent::Click | InputEvent::Key(Key::Enter | Key::Backspace | Key::Other(0x1B)) => {
                SheetOut::No
            }
            _ => SheetOut::Stay,
        }
    }

    /// Paints it over the whole screen.
    pub fn paint(&self, p: &mut Paint<'_, '_>) {
        let qr = self.qr_rect();
        p.cell(
            Rect::SCREEN,
            |h| {
                h.str(self.url.as_str()).bool(self.bits.is_some());
            },
            |c| {
                c.fill_rect(Rect::SCREEN, BG);
                let mut y = QR_TOP;
                match (&self.bits, qr) {
                    (Some(bits), Some((scale, r))) => {
                        qr::paint(c, bits, r.x, r.y, scale);
                        y += r.h as i32 + 2;
                    }
                    _ => {
                        let r = rect(8, 60, 304, 40);
                        widgets::paragraph_center(
                            c,
                            Face::Body,
                            r,
                            "The address is too long for a QR code.",
                            TEXT2,
                        );
                        y = 110;
                    }
                }
                let line = rect(0, y, 320, QR_ADDR_H);
                // The address to type, without the code (that is the next line, larger), and only
                // when it fits on one line: a cut address would mislead.
                let addr = self.url.as_str().split('#').next().unwrap_or_default();
                if text::width(&Face::Body.font(), addr) <= 312 {
                    widgets::label_center(c, Face::Body, line, addr, TEXT);
                }
                y += QR_ADDR_H;
                if !self.code.is_empty() {
                    let t = fmt!(32, "Code {}", self.code.as_str());
                    if text::width(&Face::LargeBold.font(), &t) <= 312 {
                        widgets::label_center(
                            c,
                            Face::LargeBold,
                            rect(0, y, 320, QR_CODE_H),
                            &t,
                            TEXT,
                        );
                    }
                }
                y += QR_CODE_H;
                widgets::label_center(
                    c,
                    Face::Small,
                    rect(0, y, 320, QR_HINT_H),
                    "Enter, Esc or Bksp to close",
                    DIM,
                );
            },
        );
    }
}

/// The sheet over the screen, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FwSheet {
    /// The decision about a verified image.
    Decide(alloc::boxed::Box<Decide>),
    /// A question.
    Ask(Ask),
    /// The web-upload address as a QR code.
    Qr(alloc::boxed::Box<QrSheet>),
}

impl FwSheet {
    /// A touch at (`x`, `y`).
    pub fn hit(&self, x: u16, y: u16) -> Hit {
        match self {
            FwSheet::Decide(d) => d.hit(x, y),
            FwSheet::Ask(a) => a.hit(x, y),
            // A tap anywhere closes the code.
            FwSheet::Qr(_) => Hit::Slot(0),
        }
    }

    /// Moves the focus to slot `i` (a touch going down).
    pub fn set_focus(&mut self, i: usize) {
        match self {
            FwSheet::Decide(d) => {
                if i < d.slots().len() {
                    d.focus = i;
                }
            }
            FwSheet::Ask(a) => a.sel = i.min(1),
            FwSheet::Qr(_) => {}
        }
    }

    /// Paints it.
    pub fn paint(&self, p: &mut Paint<'_, '_>, now: u32) {
        match self {
            FwSheet::Decide(d) => d.paint(p, now),
            FwSheet::Ask(a) => a.paint(p),
            FwSheet::Qr(q) => q.paint(p),
        }
    }

    /// The rectangle it covers.
    pub fn rect(&self) -> Rect {
        match self {
            FwSheet::Decide(d) => d.layout().sheet,
            FwSheet::Ask(a) => a.geometry().0,
            FwSheet::Qr(_) => Rect::SCREEN,
        }
    }

    /// The hint line for the bottom bar.
    pub fn hint(&self) -> &'static str {
        match self {
            FwSheet::Decide(d) if d.img.needs_code() => {
                "Type hash chars  Up/Down move  Esc discard"
            }
            FwSheet::Decide(_) => "Up/Down move   Enter choose   Esc close",
            FwSheet::Ask(_) => "Up/Down move   Enter choose   Bksp cancel",
            FwSheet::Qr(_) => "Enter, Esc or Bksp close",
        }
    }
}

/// The labels of a sheet's buttons, for tests.
#[cfg(test)]
pub fn slot_labels(d: &Decide) -> alloc::vec::Vec<&'static str> {
    d.slots().iter().map(|s| s.label()).collect()
}
