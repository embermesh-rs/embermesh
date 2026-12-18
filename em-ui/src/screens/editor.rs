//! The generic settings editors. Each takes the whole content area under a "‹ Page  Title"
//! header and works the same way:
//!
//! - Enter, a click or Save asks to save; Save is greyed while the value is invalid or
//!   unchanged (Enter on an unchanged value just closes);
//! - Backspace with nothing to erase, trackball left, the back target or Cancel leaves it and
//!   changes nothing;
//! - a rule line says what is allowed, in the error colour while the value breaks it; a refusal
//!   from the node replaces it with "Not saved: <the node's words>";
//! - every button and row is a touch target of at least 28 px, from the same rectangles the
//!   painting uses.
//!
//! The editors ([`Ed`]): a numeric stepper ([`NumberEd`]: `[-10] [-] value [+] [+10]`, the
//! coarse buttons only when the range has over 40 steps, special-value chips such as Off or
//! Auto, direct entry by typing, log steps, hold-to-repeat on touch); a picker ([`ChoiceEd`],
//! also the radio presets); a multi-select ([`BitsEd`]); a contact list ([`ListEd`], with a
//! contact picker); the PIN ([`PinEd`]: two masked fields, wiped on exit); text and decimal
//! fields ([`TextEd`]); the four radio fields ([`RadioEd`]); and the factory reset's typed-name
//! gate ([`ResetEd`]).

use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;
use zeroize::Zeroize;

use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{
    ContactKind, ContactSummary, EnumOption, IntSpec, KeyList, KeyPrefix, NODE_NAME_MAX, Name,
    RadioParams, Reason, SettingId, SettingKind, SettingState, SettingValue, TextCharset,
};
use crate::paint::{Fnv, Paint};
use crate::presets::{self, PRESETS};
use crate::screens::lists;
use crate::setting::{self, BANDWIDTHS, FREQ_MAX_KHZ, FREQ_MIN_KHZ, PIN_RULE, Pin};
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTACTS, CONTENT, DIM, ERROR, FOCUS, SURFACE, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// The Save button.
pub const SAVE: Rect = Rect::new(8, 192, 148, 28);
/// The Cancel button.
pub const CANCEL: Rect = Rect::new(164, 192, 148, 28);
/// Height of a picker row (presets, enums).
pub const CHOICE_ROW_H: u16 = 30;
/// Picker rows visible at once.
pub const CHOICE_ROWS: usize = (CONTENT.h / CHOICE_ROW_H) as usize;
/// Height of a check box row.
pub const BITS_ROW_H: u16 = 30;
/// Height of a list editor row (and of a picker row in the contact picker).
pub const LIST_ROW_H: u16 = 28;
/// List rows visible above the buttons (and the mini-sheet's line).
pub const LIST_ROWS: usize = 4;
/// Contact picker rows visible under the filter line.
pub const PICK_ROWS: usize = 5;
/// The filter line of the contact picker.
pub const PICK_FILTER: Rect = Rect::new(0, CONTENT.y, 320, 22);
/// Top of the contact picker's rows.
pub const PICK_TOP: u16 = CONTENT.y + 22;
/// The text field of the text editor.
pub const TEXT_FIELD: Rect = Rect::new(8, CONTENT.y + 26, 304, 28);
/// The two fields of the PIN editor.
pub const PIN_FIELDS: [Rect; 2] = [
    Rect::new(100, CONTENT.y + 8, 212, 28),
    Rect::new(100, CONTENT.y + 44, 212, 28),
];
/// The Show/Hide chip of the PIN editor.
pub const PIN_SHOW: Rect = Rect::new(8, CONTENT.y + 80, 80, 28);
/// The typed-name field of the factory reset.
pub const RESET_FIELD: Rect = Rect::new(8, CONTENT.y + 56, 304, 28);
/// Height of a field row of the custom radio editor.
pub const RADIO_ROW_H: u16 = 28;
/// Top of the custom radio editor's first field row.
pub const RADIO_TOP: u16 = CONTENT.y;
/// Number of field rows of the custom radio editor.
pub const RADIO_FIELDS: usize = 4;
/// Top of the number editor's buttons.
const NUM_Y: u16 = CONTENT.y + 8;
/// Height of the number editor's buttons.
const NUM_H: u16 = 44;
/// Top of the special chips.
const CHIP_Y: u16 = CONTENT.y + 60;
/// Height of a chip.
const CHIP_H: u16 = 28;
/// Height of a line of small text.
const LINE_H: i32 = 18;
/// Longest typed number, in characters.
const ENTRY_MAX: usize = 9;
/// Longest frequency text, in characters (`2500.000`).
const FREQ_TEXT_MAX: usize = 8;

/// The node's name rule, shown under the name field (the node checks it).
pub const NAME_RULE: &str = "Not allowed: [ ] \\ : , ? *";
/// Shown in the name editor when the current name has characters the keyboard cannot type.
pub const NAME_UNTYPEABLE: &str = "Some characters can't be typed; Save drops them.";
/// What the factory reset asks for when the node name cannot be typed.
pub const ERASE_WORD: &str = "ERASE";
/// The multi-select's note when nothing is ticked.
pub const NONE_SELECTED: &str = "None selected: nothing is added automatically.";

/// One input, as the editors see it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum In {
    /// Trackball up.
    Up,
    /// Trackball down.
    Down,
    /// Trackball right.
    Right,
    /// Enter or a click.
    Enter,
    /// Backspace.
    Back,
    /// Tab (shows or hides the PIN).
    Tab,
    /// A printable character.
    Char(u8),
}

/// What an input did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    /// Nothing more: stay open.
    Stay,
    /// Leave, changing nothing.
    Cancel,
    /// Save this value.
    Save(SettingValue),
    /// The typed-name gate passed: erase the node.
    Erase,
}

/// A touch target of an editor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    /// Save.
    Save,
    /// Cancel.
    Cancel,
    /// One step down.
    Minus,
    /// One step up.
    Plus,
    /// A coarse step down.
    CoarseMinus,
    /// A coarse step up.
    CoarsePlus,
    /// Special chip `i`.
    Chip(usize),
    /// The value: starts typing a number.
    Value,
    /// Row `i` (a picker row, a check box, a list entry or a contact).
    Row(usize),
    /// Field `i` (PIN, radio).
    Field(usize),
    /// The "-" of radio field `i`.
    FieldMinus(usize),
    /// The "+" of radio field `i`.
    FieldPlus(usize),
    /// Show or hide the PIN.
    Show,
    /// The mini-sheet's Remove (or Restore).
    Remove,
    /// The mini-sheet's Keep.
    Keep,
}

impl Hit {
    /// True for a button that repeats while held.
    pub fn repeats(self) -> bool {
        matches!(
            self,
            Hit::Minus
                | Hit::Plus
                | Hit::CoarseMinus
                | Hit::CoarsePlus
                | Hit::FieldMinus(_)
                | Hit::FieldPlus(_)
        )
    }
}

/// What the editors read from the rest of the UI.
#[derive(Clone, Copy)]
pub struct Ctx<'a> {
    /// The contacts, for the list editor's names and its picker.
    pub contacts: &'a [ContactSummary],
}

/// An open editor: the setting, its editor, and the node's last refusal.
#[derive(Debug, PartialEq)]
pub struct Editor {
    /// The setting it edits.
    pub id: SettingId,
    /// The editor.
    pub ed: Ed,
    /// "Not saved: <reason>" from the node, until the value changes.
    pub refusal: Option<Reason>,
    /// The page title the back target returns to.
    pub back: &'static str,
}

/// The editors.
#[derive(Debug, PartialEq)]
pub enum Ed {
    /// A number.
    Number(NumberEd),
    /// One of a list (enum options or radio presets).
    Choice(ChoiceEd),
    /// Several bits.
    Bits(BitsEd),
    /// A contact list.
    List(ListEd),
    /// The PIN.
    Pin(PinEd),
    /// Text or a decimal number.
    Text(TextEd),
    /// The four radio fields.
    Radio(RadioEd),
    /// The factory reset's typed-name gate.
    Reset(ResetEd),
}

impl Editor {
    /// The editor for `id` in its state `st` (the pending value if there is one), or `None` for
    /// a kind that has no editor (toggles and actions act on the row).
    pub fn open(
        id: SettingId,
        st: &SettingState,
        back: &'static str,
        ctx: Ctx<'_>,
    ) -> Option<Self> {
        let v = st.pending.as_ref().unwrap_or(&st.value);
        let ed = match (&st.desc.kind, v) {
            (SettingKind::Int(spec), SettingValue::Int(x)) => Ed::Number(NumberEd::new(*spec, *x)),
            (SettingKind::Enum(opts), SettingValue::Int(x)) => {
                Ed::Choice(ChoiceEd::options(opts, *x))
            }
            (SettingKind::Bits(names), SettingValue::Bits(b)) => Ed::Bits(BitsEd::new(names, *b)),
            (SettingKind::List { max }, SettingValue::List(keys)) => {
                Ed::List(ListEd::new(keys, *max, ctx))
            }
            (SettingKind::Pin, _) => Ed::Pin(PinEd::default()),
            (SettingKind::Text { max, charset }, SettingValue::Text(t)) => {
                Ed::Text(TextEd::new(t, *max, *charset))
            }
            (SettingKind::Radio, SettingValue::Radio(r)) => Ed::Choice(ChoiceEd::presets(r)),
            _ => return None,
        };
        Some(Editor {
            id,
            ed,
            refusal: None,
            back,
        })
    }

    /// The custom radio editor at `current`.
    pub fn custom_radio(current: &RadioParams, back: &'static str) -> Self {
        Editor {
            id: SettingId::Radio,
            ed: Ed::Radio(RadioEd::new(current)),
            refusal: None,
            back,
        }
    }

    /// The factory reset's typed-name screen for a node called `name`.
    pub fn factory_reset(name: &str) -> Self {
        Editor {
            id: SettingId::FactoryReset,
            ed: Ed::Reset(ResetEd::new(name)),
            refusal: None,
            back: "Danger zone",
        }
    }

    /// The header title.
    pub fn title(&self) -> &'static str {
        match &self.ed {
            Ed::Radio(_) => "Custom radio",
            Ed::Reset(_) => "Factory reset",
            _ => setting::title(self.id),
        }
    }

    /// Text at the right of the header (the list editor's count).
    pub fn header_right(&self) -> HString<24> {
        match &self.ed {
            Ed::List(l) if l.pick.is_none() => fmt!(24, "{} of {}", l.kept(), l.max),
            _ => HString::new(),
        }
    }

    /// True while erasing: nothing may leave the screen.
    pub fn locked(&self) -> bool {
        matches!(&self.ed, Ed::Reset(r) if r.erasing)
    }

    /// The brightness to preview while this editor is open (only the brightness editor, and only
    /// a valid value).
    pub fn preview(&self) -> Option<u8> {
        match (&self.ed, self.id) {
            // While a typed value is not (yet) valid, the last valid one stays lit: no flicker.
            (Ed::Number(n), SettingId::Brightness) => n
                .current()
                .filter(|v| n.spec.accepts(*v))
                .or(Some(n.value).filter(|v| n.spec.accepts(*v)))
                .and_then(|v| u8::try_from(v).ok()),
            _ => None,
        }
    }

    /// Handles a key or trackball input.
    pub fn input(&mut self, i: In, ctx: Ctx<'_>) -> Out {
        let before = self.sig();
        let out = match &mut self.ed {
            Ed::Number(e) => e.input(i),
            Ed::Choice(e) => e.input(i),
            Ed::Bits(e) => e.input(i),
            Ed::List(e) => e.input(i, ctx),
            Ed::Pin(e) => e.input(i),
            Ed::Text(e) => e.input(i),
            Ed::Radio(e) => e.input(i),
            Ed::Reset(e) => e.input(i),
        };
        self.after(before);
        out
    }

    /// Handles a tap (or one repeat of a held button) on `h`.
    pub fn tap(&mut self, h: Hit, ctx: Ctx<'_>) -> Out {
        let before = self.sig();
        let out = match (&mut self.ed, h) {
            (Ed::Reset(r), _) if r.erasing => Out::Stay,
            (_, Hit::Cancel) => Out::Cancel,
            (Ed::Number(e), h) => e.tap(h),
            (Ed::Choice(e), Hit::Row(i)) => {
                e.sel = i;
                e.input(In::Enter)
            }
            (Ed::Bits(e), h) => e.tap(h),
            (Ed::List(e), h) => e.tap(h, ctx),
            (Ed::Pin(e), h) => e.tap(h),
            (Ed::Text(e), Hit::Save) => e.input(In::Enter),
            (Ed::Radio(e), h) => e.tap(h),
            (Ed::Reset(e), Hit::Save) => e.input(In::Enter),
            _ => Out::Stay,
        };
        self.after(before);
        out
    }

    /// A change of the value clears the node's refusal: it was about the old one.
    fn after(&mut self, before: u32) {
        if self.sig() != before {
            self.refusal = None;
        }
    }

    /// A hash of the value being edited.
    fn sig(&self) -> u32 {
        let mut h = Fnv::default();
        match &self.ed {
            Ed::Number(e) => {
                h.i32(e.value).str(e.entry.as_deref().unwrap_or("~"));
            }
            Ed::Choice(e) => {
                h.usize(e.sel);
            }
            Ed::Bits(e) => {
                h.u8(e.bits);
            }
            Ed::List(e) => {
                for en in &e.entries {
                    h.bytes(&en.key).bool(en.removed);
                }
            }
            Ed::Pin(e) => {
                h.usize(e.fields[0].len()).usize(e.fields[1].len());
            }
            Ed::Text(e) => {
                h.str(&e.text);
            }
            Ed::Radio(e) => {
                h.str(&e.freq).u32(e.bw).u8(e.sf).u8(e.cr);
            }
            Ed::Reset(e) => {
                h.str(&e.typed);
            }
        }
        h.finish()
    }

    /// The touch target at (`x`, `y`).
    pub fn hit(&self, x: u16, y: u16, ctx: Ctx<'_>) -> Option<Hit> {
        let (xi, yi) = (x as i32, y as i32);
        let on = |r: Rect| r.contains(xi, yi);
        let buttons = || {
            if on(SAVE) {
                Some(Hit::Save)
            } else if on(CANCEL) {
                Some(Hit::Cancel)
            } else {
                None
            }
        };
        match &self.ed {
            Ed::Number(e) => e.hit(xi, yi).or_else(buttons),
            Ed::Choice(e) => e.row_at(y).map(Hit::Row),
            Ed::Bits(e) => (0..e.names.len())
                .find(|&i| bits_row(i).contains(xi, yi))
                .map(Hit::Row)
                .or_else(buttons),
            Ed::List(e) => e.hit(xi, yi, ctx).or_else(|| {
                if e.pick.is_none() && e.mini.is_none() {
                    buttons()
                } else {
                    None
                }
            }),
            Ed::Pin(e) => {
                let _ = e;
                if on(PIN_FIELDS[0]) {
                    Some(Hit::Field(0))
                } else if on(PIN_FIELDS[1]) {
                    Some(Hit::Field(1))
                } else if on(PIN_SHOW) {
                    Some(Hit::Show)
                } else {
                    buttons()
                }
            }
            Ed::Text(_) => buttons(),
            Ed::Radio(_) => (0..RADIO_FIELDS)
                .find_map(|i| {
                    let r = radio_row(i);
                    if !r.contains(xi, yi) {
                        return None;
                    }
                    Some(if i == 0 {
                        Hit::Field(0)
                    } else if radio_minus(i).contains(xi, yi) {
                        Hit::FieldMinus(i)
                    } else if radio_plus(i).contains(xi, yi) {
                        Hit::FieldPlus(i)
                    } else {
                        Hit::Field(i)
                    })
                })
                .or_else(buttons),
            Ed::Reset(r) if r.erasing => None,
            Ed::Reset(_) => buttons(),
        }
    }

    /// Scrolls a scrolling editor by `d` rows (a drag); false when the editor does not scroll.
    pub fn scroll(&mut self, d: isize, ctx: Ctx<'_>) -> bool {
        match &mut self.ed {
            Ed::Choice(e) => {
                e.scroll(d);
                true
            }
            Ed::List(e) => {
                e.scroll(d, ctx);
                true
            }
            _ => false,
        }
    }

    /// Row height of a scrolling editor, for drags.
    pub fn scroll_row_h(&self) -> Option<u16> {
        match &self.ed {
            Ed::Choice(_) => Some(CHOICE_ROW_H),
            Ed::List(_) => Some(LIST_ROW_H),
            _ => None,
        }
    }

    /// The hint bar text.
    pub fn hint(&self) -> &'static str {
        match &self.ed {
            Ed::Number(e) if e.entry.is_some() => "Type the value   Enter save   Bksp erase",
            Ed::Number(_) => "Up/Down change   Type a number   Enter save",
            Ed::Choice(_) => "Up/Down move   A-Z jump   Enter choose",
            Ed::Bits(e) if e.sel >= e.names.len() => "Enter save   Up: the choices   Bksp cancel",
            Ed::Bits(_) => "Enter tick   Down to Save   Bksp cancel",
            Ed::List(e) if e.pick.is_some() => "Type to filter   Enter pick   Bksp back",
            Ed::List(e) if e.mini.is_some() => "Enter keep   Bksp keep",
            Ed::List(e) if e.sel > e.entries.len() => "Enter save   Up: the list   Bksp cancel",
            Ed::List(_) => "Enter add/restore   Bksp remove   Down: Save",
            Ed::Pin(_) => "Digits   Tab show   Enter next, save   Bksp erase",
            Ed::Text(_) => "Type   Enter save   Bksp on empty: cancel",
            Ed::Radio(_) => "Up/Down field  +/- change  Enter save  Bksp back",
            Ed::Reset(r) if r.erasing => "Erasing. Do not turn the node off.",
            Ed::Reset(_) => "Type the name   Enter erase   Bksp on empty: cancel",
        }
    }
}

// ---- numeric stepper ------------------------------------------------------------------------------

/// The numeric stepper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NumberEd {
    /// The range, step and specials.
    pub spec: IntSpec,
    /// The value shown (when not typing).
    pub value: i32,
    /// The value it opened with.
    pub orig: i32,
    /// Digits being typed, if any.
    pub entry: Option<HString<12>>,
}

/// The rectangles of the number editor: coarse minus, minus, value, plus, coarse plus.
fn num_rects(coarse: bool) -> [Option<Rect>; 5] {
    if coarse {
        [
            Some(Rect::new(8, NUM_Y, 48, NUM_H)),
            Some(Rect::new(60, NUM_Y, 48, NUM_H)),
            Some(Rect::new(112, NUM_Y, 96, NUM_H)),
            Some(Rect::new(212, NUM_Y, 48, NUM_H)),
            Some(Rect::new(264, NUM_Y, 48, NUM_H)),
        ]
    } else {
        [
            None,
            Some(Rect::new(8, NUM_Y, 64, NUM_H)),
            Some(Rect::new(76, NUM_Y, 168, NUM_H)),
            Some(Rect::new(248, NUM_Y, 64, NUM_H)),
            None,
        ]
    }
}

/// The rectangle of special chip `i` of `spec`.
fn chip_rect(spec: &IntSpec, i: usize) -> Option<Rect> {
    let f = Face::Body.font();
    let mut x = 8i32;
    for (k, &(_, l)) in spec.special.iter().enumerate() {
        let w = (text::width(&f, l) as i32 + 24).max(56);
        if k == i {
            return (x + w <= 312).then(|| rect(x, CHIP_Y as i32, w, CHIP_H as i32));
        }
        x += w + 8;
    }
    None
}

impl NumberEd {
    /// A stepper at `v`.
    pub fn new(spec: IntSpec, v: i32) -> Self {
        NumberEd {
            spec,
            value: v,
            orig: v,
            entry: None,
        }
    }

    /// The coarse buttons show when the range has more than 40 steps (and is linear).
    pub fn coarse_shown(&self) -> bool {
        self.spec.coarse > 0 && self.spec.log_steps.is_empty() && setting::steps(&self.spec) > 40
    }

    /// The value as it stands: the typed one while typing (`None` while it is not a number).
    pub fn current(&self) -> Option<i32> {
        match &self.entry {
            Some(t) => t.parse::<i32>().ok(),
            None => Some(self.value),
        }
    }

    /// The value would be accepted (in range or special).
    pub fn valid(&self) -> bool {
        self.current().is_some_and(|v| self.spec.accepts(v))
    }

    /// The value differs from the one it opened with.
    pub fn changed(&self) -> bool {
        self.current() != Some(self.orig)
    }

    /// Ends typing: the typed value is kept if it is a number.
    fn commit(&mut self) {
        if let Some(v) = self.entry.take().and_then(|t| t.parse::<i32>().ok()) {
            self.value = v;
        }
    }

    /// Steps by `d` (positive: up).
    pub fn step(&mut self, d: i32) {
        self.commit();
        self.value = setting::step_from(&self.spec, self.value, d);
    }

    fn coarse_steps(&self) -> i32 {
        (self.spec.coarse / self.spec.step.max(1)).max(1)
    }

    fn save(&mut self) -> Out {
        if !self.changed() {
            return Out::Cancel;
        }
        if !self.valid() {
            return Out::Stay;
        }
        self.commit();
        Out::Save(SettingValue::Int(self.value))
    }

    fn input(&mut self, i: In) -> Out {
        match i {
            In::Up => self.step(1),
            In::Down => self.step(-1),
            In::Enter => return self.save(),
            In::Back => match self.entry.as_mut() {
                Some(t) => {
                    t.pop();
                    if t.is_empty() {
                        self.entry = None;
                    }
                }
                None => return Out::Cancel,
            },
            In::Char(b) if b.is_ascii_digit() => {
                let t = self.entry.get_or_insert_with(HString::new);
                if t.len() < ENTRY_MAX {
                    let _ = t.push(b as char);
                }
            }
            // A minus starts a negative number where one is allowed; otherwise it steps down.
            In::Char(b'-') if self.entry.is_none() && self.negatives() => {
                let mut t = HString::new();
                let _ = t.push('-');
                self.entry = Some(t);
            }
            In::Char(b'-') if self.entry.is_none() => self.step(-1),
            In::Char(b'+' | b'=') => self.step(1),
            _ => {}
        }
        Out::Stay
    }

    fn negatives(&self) -> bool {
        self.spec.min < 0 || self.spec.special.iter().any(|&(v, _)| v < 0)
    }

    fn tap(&mut self, h: Hit) -> Out {
        match h {
            Hit::Minus => self.step(-1),
            Hit::Plus => self.step(1),
            Hit::CoarseMinus => self.step(-self.coarse_steps()),
            Hit::CoarsePlus => self.step(self.coarse_steps()),
            Hit::Chip(i) => {
                if let Some(&(v, _)) = self.spec.special.get(i) {
                    self.entry = None;
                    self.value = v;
                }
            }
            Hit::Value => self.entry = Some(HString::new()),
            Hit::Save => return self.save(),
            _ => {}
        }
        Out::Stay
    }

    fn hit(&self, x: i32, y: i32) -> Option<Hit> {
        let r = num_rects(self.coarse_shown());
        let hits = [
            Hit::CoarseMinus,
            Hit::Minus,
            Hit::Value,
            Hit::Plus,
            Hit::CoarsePlus,
        ];
        if let Some(i) = (0..5).find(|&i| r[i].is_some_and(|r| r.contains(x, y))) {
            return Some(hits[i]);
        }
        (0..self.spec.special.len())
            .find(|&i| chip_rect(&self.spec, i).is_some_and(|r| r.contains(x, y)))
            .map(Hit::Chip)
    }
}

// ---- picker -----------------------------------------------------------------------------------------

/// Where a picker's choices come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choices {
    /// An enum setting's options.
    Options(&'static [EnumOption]),
    /// The radio presets.
    Presets(RadioParams),
}

/// A picker: one of a list, with the current one bulleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceEd {
    /// The choices.
    pub choices: Choices,
    /// Highlighted row.
    pub sel: usize,
    /// First visible row.
    pub top: usize,
    /// The value it opened with (options).
    pub orig: i32,
}

impl ChoiceEd {
    /// A picker over `opts` at `v`.
    pub fn options(opts: &'static [EnumOption], v: i32) -> Self {
        let sel = opts.iter().position(|o| o.value == v).unwrap_or(0);
        let mut e = ChoiceEd {
            choices: Choices::Options(opts),
            sel,
            top: 0,
            orig: v,
        };
        e.center();
        e
    }

    /// The preset list with the current settings' first preset highlighted (else the first).
    pub fn presets(current: &RadioParams) -> Self {
        let mut e = ChoiceEd {
            choices: Choices::Presets(*current),
            sel: presets::find(current).unwrap_or(0),
            top: 0,
            orig: 0,
        };
        e.center();
        e
    }

    fn center(&mut self) {
        self.top = self
            .sel
            .saturating_sub(CHOICE_ROWS / 2)
            .min(self.len().saturating_sub(CHOICE_ROWS));
    }

    /// Number of choices.
    pub fn len(&self) -> usize {
        match self.choices {
            Choices::Options(o) => o.len(),
            Choices::Presets(_) => PRESETS.len(),
        }
    }

    /// True with no choices.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Label and description of choice `i`.
    pub fn item(&self, i: usize) -> (&'static str, HString<64>) {
        match self.choices {
            Choices::Options(o) => o.get(i).map_or(("", HString::new()), |o| {
                // Char by char: a description longer than the buffer is cut, never dropped.
                let mut d = HString::new();
                for ch in o.desc.chars() {
                    if d.push(ch).is_err() {
                        break;
                    }
                }
                (o.label, d)
            }),
            Choices::Presets(_) => PRESETS.get(i).map_or(("", HString::new()), |p| {
                (
                    p.name,
                    fmt!(
                        64,
                        "{} MHz \u{b7} SF{} \u{b7} BW {} \u{b7} CR {}",
                        format::mhz(p.radio.freq_khz),
                        p.radio.sf,
                        format::bw_khz(p.radio.bw_hz),
                        p.radio.cr
                    ),
                )
            }),
        }
    }

    /// Choice `i` is the value in effect.
    pub fn is_current(&self, i: usize) -> bool {
        match self.choices {
            Choices::Options(o) => o.get(i).is_some_and(|o| o.value == self.orig),
            Choices::Presets(r) => PRESETS.get(i).is_some_and(|p| p.radio == r),
        }
    }

    fn keep_visible(&mut self) {
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + CHOICE_ROWS {
            self.top = self.sel + 1 - CHOICE_ROWS;
        }
    }

    /// Scrolls by `d` rows, keeping the highlight on screen.
    pub fn scroll(&mut self, d: isize) {
        let n = self.len();
        self.top = self
            .top
            .saturating_add_signed(d)
            .min(n.saturating_sub(CHOICE_ROWS));
        let last = (self.top + CHOICE_ROWS).min(n).saturating_sub(1);
        self.sel = self.sel.clamp(self.top, last);
    }

    /// The row at screen row `y`.
    pub fn row_at(&self, y: u16) -> Option<usize> {
        if !CONTENT.contains(10, y as i32) {
            return None;
        }
        let i = self.top + ((y - CONTENT.y) / CHOICE_ROW_H) as usize;
        (i < self.len()).then_some(i)
    }

    fn input(&mut self, i: In) -> Out {
        let n = self.len();
        match i {
            In::Up => {
                self.sel = self.sel.saturating_sub(1);
                self.keep_visible();
            }
            In::Down => {
                self.sel = (self.sel + 1).min(n.saturating_sub(1));
                self.keep_visible();
            }
            In::Enter | In::Right => {
                if self.is_current(self.sel) {
                    return Out::Cancel;
                }
                return match self.choices {
                    Choices::Options(o) => o
                        .get(self.sel)
                        .map_or(Out::Stay, |o| Out::Save(SettingValue::Int(o.value))),
                    Choices::Presets(_) => PRESETS
                        .get(self.sel)
                        .map_or(Out::Stay, |p| Out::Save(SettingValue::Radio(p.radio))),
                };
            }
            In::Back => return Out::Cancel,
            In::Char(b' ') => {
                self.sel = if self.sel + 1 >= n {
                    0
                } else {
                    (self.sel + CHOICE_ROWS).min(n - 1)
                };
                self.keep_visible();
            }
            In::Char(b) => {
                if let Some(k) = (1..=n).map(|k| (self.sel + k) % n).find(|&k| {
                    self.item(k)
                        .0
                        .as_bytes()
                        .first()
                        .is_some_and(|f| f.eq_ignore_ascii_case(&b))
                }) {
                    self.sel = k;
                    self.keep_visible();
                }
            }
            In::Tab => {}
        }
        Out::Stay
    }
}

// ---- multi-select ---------------------------------------------------------------------------------

/// The multi-select: one check box per named bit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BitsEd {
    /// `(mask, label)` of each box.
    pub names: &'static [(u8, &'static str)],
    /// The bits ticked.
    pub bits: u8,
    /// The bits it opened with.
    pub orig: u8,
    /// Focused row; `names.len()` is Save.
    pub sel: usize,
}

/// Check box row `i`.
pub fn bits_row(i: usize) -> Rect {
    Rect::new(0, CONTENT.y + i as u16 * BITS_ROW_H, 320, BITS_ROW_H)
}

impl BitsEd {
    /// A multi-select at `bits`.
    pub fn new(names: &'static [(u8, &'static str)], bits: u8) -> Self {
        BitsEd {
            names,
            bits,
            orig: bits,
            sel: 0,
        }
    }

    fn toggle(&mut self, i: usize) {
        if let Some(&(m, _)) = self.names.get(i) {
            self.bits ^= m;
        }
    }

    fn save(&self) -> Out {
        if self.bits == self.orig {
            Out::Cancel
        } else {
            Out::Save(SettingValue::Bits(self.bits))
        }
    }

    fn input(&mut self, i: In) -> Out {
        let n = self.names.len();
        match i {
            In::Up => self.sel = self.sel.saturating_sub(1),
            In::Down => self.sel = (self.sel + 1).min(n),
            In::Enter | In::Char(b' ') if self.sel < n => self.toggle(self.sel),
            In::Enter => return self.save(),
            In::Back => return Out::Cancel,
            _ => {}
        }
        Out::Stay
    }

    fn tap(&mut self, h: Hit) -> Out {
        match h {
            Hit::Row(i) => {
                self.sel = i;
                self.toggle(i);
            }
            Hit::Save => return self.save(),
            _ => {}
        }
        Out::Stay
    }
}

// ---- contact list ---------------------------------------------------------------------------------

/// One entry of the list editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListEntry {
    /// Key prefix.
    pub key: KeyPrefix,
    /// The contact's name, or "Unknown".
    pub name: Name,
    /// Marked for removal (Save drops it).
    pub removed: bool,
}

/// The contact picker of the list editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    /// The name filter.
    pub filter: HString<24>,
    /// Highlighted contact (position among the filtered ones).
    pub sel: usize,
    /// First visible contact.
    pub top: usize,
}

/// The list editor: "+ Add contact..." then the entries; changes are staged until Save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListEd {
    /// The entries.
    pub entries: Vec<ListEntry>,
    /// The keys it opened with.
    pub orig: KeyList,
    /// Most entries.
    pub max: u8,
    /// Focused row: 0 is Add, then the entries, then Save.
    pub sel: usize,
    /// First visible row.
    pub top: usize,
    /// The contact picker, when open.
    pub pick: Option<Pick>,
    /// The Remove/Keep mini-sheet of a tapped entry.
    pub mini: Option<usize>,
}

/// The list editor's row `i` on screen (and the picker's, below its filter line).
fn list_row(i: usize, pick: bool) -> Rect {
    let top = if pick { PICK_TOP } else { CONTENT.y };
    Rect::new(0, top + i as u16 * LIST_ROW_H, 317, LIST_ROW_H)
}

/// A key prefix as the list shows it: the first three bytes, lowercase hex.
pub fn short_key(k: &KeyPrefix) -> HString<8> {
    fmt!(8, "{:02x}{:02x}{:02x}", k[0], k[1], k[2])
}

fn kind_word(k: ContactKind) -> &'static str {
    match k {
        ContactKind::Companion => "Chat",
        ContactKind::Repeater => "Repeater",
        ContactKind::Room => "Room",
        ContactKind::Sensor => "Sensor",
        ContactKind::Unknown => "",
    }
}

impl ListEd {
    /// A list editor holding `keys` (names from `ctx`).
    pub fn new(keys: &KeyList, max: u8, ctx: Ctx<'_>) -> Self {
        let entries = keys
            .iter()
            .map(|k| ListEntry {
                key: *k,
                name: ctx
                    .contacts
                    .iter()
                    .find(|c| &c.key_prefix8 == k)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| {
                        let mut n = Name::new();
                        let _ = n.push_str("Unknown");
                        n
                    }),
                removed: false,
            })
            .collect();
        ListEd {
            entries,
            orig: keys.clone(),
            max,
            sel: 0,
            top: 0,
            pick: None,
            mini: None,
        }
    }

    /// Entries that Save keeps.
    pub fn kept(&self) -> usize {
        self.entries.iter().filter(|e| !e.removed).count()
    }

    /// True when no more can be added.
    pub fn full(&self) -> bool {
        self.kept() >= usize::from(self.max)
    }

    /// The keys Save writes.
    pub fn keys(&self) -> KeyList {
        let mut k = KeyList::new();
        for e in self.entries.iter().filter(|e| !e.removed) {
            let _ = k.push(e.key);
        }
        k
    }

    fn rows(&self) -> usize {
        1 + self.entries.len()
    }

    /// The contacts the picker offers (indices into `ctx.contacts`), filtered by name.
    pub fn candidates(&self, ctx: Ctx<'_>) -> Vec<usize> {
        let filter = self.pick.as_ref().map_or("", |p| p.filter.as_str());
        ctx.contacts
            .iter()
            .enumerate()
            .filter(|(_, c)| lists::matches(&c.name, filter))
            .map(|(i, _)| i)
            .collect()
    }

    /// The contact is already in the list (and not marked removed): it cannot be picked again.
    pub fn listed(&self, k: &KeyPrefix) -> bool {
        self.entries.iter().any(|e| &e.key == k && !e.removed)
    }

    fn keep_visible(&mut self) {
        let rows = self.sel.min(self.rows().saturating_sub(1));
        if rows < self.top {
            self.top = rows;
        } else if rows >= self.top + LIST_ROWS {
            self.top = rows + 1 - LIST_ROWS;
        }
    }

    /// Scrolls the list (or the picker) by `d` rows.
    pub fn scroll(&mut self, d: isize, ctx: Ctx<'_>) {
        if self.pick.is_some() {
            let n = self.candidates(ctx).len();
            if let Some(p) = self.pick.as_mut() {
                p.top = p
                    .top
                    .saturating_add_signed(d)
                    .min(n.saturating_sub(PICK_ROWS));
                p.sel = p
                    .sel
                    .clamp(p.top, (p.top + PICK_ROWS).min(n).saturating_sub(1));
            }
            return;
        }
        self.top = self
            .top
            .saturating_add_signed(d)
            .min(self.rows().saturating_sub(LIST_ROWS));
        if self.sel < self.rows() {
            self.sel = self
                .sel
                .clamp(self.top, (self.top + LIST_ROWS).min(self.rows()) - 1);
        }
    }

    fn save(&self) -> Out {
        let k = self.keys();
        if k == self.orig {
            Out::Cancel
        } else {
            Out::Save(SettingValue::List(k))
        }
    }

    fn add(&mut self, key: KeyPrefix, name: &Name) {
        if self.listed(&key) || self.full() {
            return;
        }
        if let Some(e) = self.entries.iter_mut().find(|e| e.key == key) {
            e.removed = false;
        } else {
            self.entries.push(ListEntry {
                key,
                name: name.clone(),
                removed: false,
            });
        }
        self.sel = self.rows() - 1;
        self.keep_visible();
    }

    /// Enter on the focused row: Add opens the picker, an entry toggles its removal mark (Enter
    /// restores), Save saves.
    fn activate(&mut self) -> Out {
        let n = self.entries.len();
        match self.sel {
            0 if !self.full() => {
                self.pick = Some(Pick {
                    filter: HString::new(),
                    sel: 0,
                    top: 0,
                });
            }
            0 => {}
            i if i <= n => {
                if self.entries[i - 1].removed && !self.full() {
                    self.entries[i - 1].removed = false;
                }
            }
            _ => return self.save(),
        }
        Out::Stay
    }

    fn input(&mut self, i: In, ctx: Ctx<'_>) -> Out {
        if self.mini.is_some() {
            // Keys close the touch mini-sheet without removing.
            if matches!(i, In::Enter | In::Back) {
                self.mini = None;
            }
            return Out::Stay;
        }
        if let Some(p) = self.pick.as_mut() {
            let cands = {
                let filter = p.filter.clone();
                ctx.contacts
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| lists::matches(&c.name, &filter))
                    .map(|(i, _)| i)
                    .collect::<Vec<_>>()
            };
            let p = self.pick.as_mut().expect("the picker is open");
            match i {
                In::Up => p.sel = p.sel.saturating_sub(1),
                In::Down => p.sel = (p.sel + 1).min(cands.len().saturating_sub(1)),
                In::Back => {
                    if p.filter.pop().is_none() {
                        self.pick = None;
                    } else {
                        p.sel = 0;
                        p.top = 0;
                    }
                    return Out::Stay;
                }
                In::Char(b) if (0x20..0x7F).contains(&b) => {
                    let _ = p.filter.push(b as char);
                    p.sel = 0;
                    p.top = 0;
                    return Out::Stay;
                }
                In::Enter | In::Right => {
                    let pick = cands.get(p.sel).and_then(|&i| ctx.contacts.get(i));
                    if let Some(c) = pick
                        && !self.listed(&c.key_prefix8)
                    {
                        let (k, n) = (c.key_prefix8, c.name.clone());
                        self.pick = None;
                        self.add(k, &n);
                    }
                    return Out::Stay;
                }
                _ => {}
            }
            if p.sel < p.top {
                p.top = p.sel;
            } else if p.sel >= p.top + PICK_ROWS {
                p.top = p.sel + 1 - PICK_ROWS;
            }
            return Out::Stay;
        }
        let n = self.entries.len();
        match i {
            In::Up => self.sel = self.sel.saturating_sub(1),
            In::Down => self.sel = (self.sel + 1).min(n + 1),
            In::Enter | In::Right => return self.activate(),
            In::Back => match self.sel {
                i if (1..=n).contains(&i) && !self.entries[i - 1].removed => {
                    self.entries[i - 1].removed = true;
                }
                i if (1..=n).contains(&i) => {}
                _ => return Out::Cancel,
            },
            _ => {}
        }
        self.keep_visible();
        Out::Stay
    }

    fn tap(&mut self, h: Hit, ctx: Ctx<'_>) -> Out {
        match h {
            Hit::Remove => {
                if let Some(i) = self.mini.take()
                    && let Some(e) = self.entries.get_mut(i)
                {
                    if e.removed {
                        if self.kept() < usize::from(self.max) {
                            self.entries[i].removed = false;
                        }
                    } else {
                        e.removed = true;
                    }
                }
            }
            Hit::Keep => self.mini = None,
            Hit::Row(i) if self.pick.is_some() => {
                if let Some(p) = self.pick.as_mut() {
                    p.sel = i;
                }
                return self.input(In::Enter, ctx);
            }
            Hit::Row(0) => {
                self.sel = 0;
                return self.activate();
            }
            Hit::Row(i) if i <= self.entries.len() => {
                self.sel = i;
                self.mini = Some(i - 1);
            }
            Hit::Save => return self.save(),
            _ => {}
        }
        Out::Stay
    }

    fn hit(&self, x: i32, y: i32, ctx: Ctx<'_>) -> Option<Hit> {
        if self.mini.is_some() {
            return if SAVE.contains(x, y) {
                Some(Hit::Remove)
            } else if CANCEL.contains(x, y) {
                Some(Hit::Keep)
            } else {
                None
            };
        }
        if let Some(p) = &self.pick {
            let n = self.candidates(ctx).len();
            return (0..PICK_ROWS)
                .find(|&r| list_row(r, true).contains(x, y))
                .map(|r| p.top + r)
                .filter(|&i| i < n)
                .map(Hit::Row);
        }
        (0..LIST_ROWS)
            .find(|&r| list_row(r, false).contains(x, y))
            .map(|r| self.top + r)
            .filter(|&i| i < self.rows())
            .map(Hit::Row)
    }
}

// ---- PIN --------------------------------------------------------------------------------------------

/// The PIN editor: the new PIN and its repeat, as bullets unless shown. The digits are wiped when
/// the editor closes.
#[derive(Debug, Default, PartialEq)]
pub struct PinEd {
    /// The new PIN and its repeat.
    pub fields: [Pin; 2],
    /// The focused field.
    pub field: usize,
    /// Digits shown instead of bullets.
    pub show: bool,
}

impl PinEd {
    /// The PIN Save would send: both fields equal and following the rule.
    pub fn value(&self) -> Option<u32> {
        (self.fields[0] == self.fields[1])
            .then(|| self.fields[0].value())
            .flatten()
    }

    /// Why Save is greyed, if it is.
    pub fn problem(&self) -> Option<&'static str> {
        let (a, b) = (&self.fields[0], &self.fields[1]);
        if a.is_empty() {
            None
        } else if a.value().is_none() && (a.len() == Pin::MAX || self.field == 1) {
            Some(PIN_RULE)
        } else if !b.is_empty() && a != b && b.len() >= a.len() {
            Some("The PINs do not match.")
        } else {
            None
        }
    }

    fn save(&self) -> Out {
        match self.value() {
            Some(v) => Out::Save(SettingValue::Pin(v)),
            None => Out::Stay,
        }
    }

    fn input(&mut self, i: In) -> Out {
        match i {
            In::Up => self.field = 0,
            In::Down => self.field = 1,
            In::Tab => self.show = !self.show,
            In::Char(b) if b.is_ascii_digit() => {
                self.fields[self.field].push(b);
            }
            In::Enter if self.field == 0 => self.field = 1,
            In::Enter => return self.save(),
            // Backspace on an empty repeat goes back to the PIN; on an empty PIN it leaves.
            In::Back if !self.fields[self.field].pop() => {
                if self.field == 1 {
                    self.field = 0;
                } else {
                    return Out::Cancel;
                }
            }
            _ => {}
        }
        Out::Stay
    }

    fn tap(&mut self, h: Hit) -> Out {
        match h {
            Hit::Field(i) => self.field = i.min(1),
            Hit::Show => self.show = !self.show,
            Hit::Save => return self.save(),
            _ => {}
        }
        Out::Stay
    }

    /// Wipes both fields.
    pub fn wipe(&mut self) {
        self.fields[0].wipe();
        self.fields[1].wipe();
    }
}

// ---- text -------------------------------------------------------------------------------------------

/// A text or decimal field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEd {
    /// The text.
    pub text: Name,
    /// The text it opened with.
    pub orig: Name,
    /// Most bytes.
    pub max: u8,
    /// What may be typed.
    pub charset: TextCharset,
    /// The text it opened with had characters the keyboard cannot type (dropped here).
    pub untypeable: bool,
}

/// A byte the text editors can type (printable ASCII).
fn typeable(b: u8) -> bool {
    (0x20..=0x7E).contains(&b)
}

/// Whether `name` has characters the editors cannot type.
pub fn has_untypeable(name: &str) -> bool {
    !name.bytes().all(typeable)
}

impl TextEd {
    /// A field holding `current` (without the characters the keyboard cannot type).
    pub fn new(current: &str, max: u8, charset: TextCharset) -> Self {
        let max = max.min(NODE_NAME_MAX as u8);
        let mut text = Name::new();
        for b in current.bytes() {
            if text.len() < usize::from(max) && typeable(b) {
                let _ = text.push(b as char);
            }
        }
        let mut orig = Name::new();
        let _ = orig.push_str(current);
        TextEd {
            text,
            orig,
            max,
            charset,
            untypeable: has_untypeable(current),
        }
    }

    /// Types one byte. Returns whether it was taken.
    pub fn type_byte(&mut self, b: u8) -> bool {
        if self.text.len() >= usize::from(self.max) || !typeable(b) {
            return false;
        }
        let ok = match self.charset {
            TextCharset::Name => true,
            TextCharset::Decimal => {
                b.is_ascii_digit()
                    || (b == b'-' && self.text.is_empty())
                    || (b == b'.' && !self.text.contains('.'))
            }
        };
        ok && self.text.push(b as char).is_ok()
    }

    fn input(&mut self, i: In) -> Out {
        match i {
            In::Char(b) => {
                self.type_byte(b);
            }
            In::Back => {
                if self.text.pop().is_none() {
                    return Out::Cancel;
                }
            }
            In::Enter => {
                if self.text.is_empty() {
                    return Out::Stay;
                }
                if self.text == self.orig {
                    return Out::Cancel;
                }
                return Out::Save(SettingValue::Text(self.text.clone()));
            }
            _ => {}
        }
        Out::Stay
    }

    /// Save is possible: not empty and changed.
    pub fn changed(&self) -> bool {
        !self.text.is_empty() && self.text != self.orig
    }
}

// ---- custom radio ---------------------------------------------------------------------------------

/// The custom radio editor: frequency typed in MHz, bandwidth, SF and CR stepped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RadioEd {
    /// Frequency text, MHz.
    pub freq: HString<12>,
    /// Bandwidth, Hz.
    pub bw: u32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate denominator (5..=8).
    pub cr: u8,
    /// The settings it opened with.
    pub orig: RadioParams,
    /// Focused field (0 frequency, 1 bandwidth, 2 SF, 3 CR).
    pub field: usize,
    /// The frequency text is still the one it opened with: typing replaces it.
    pub fresh: bool,
}

/// Field row `i` of the custom radio editor (also its touch target).
pub fn radio_row(i: usize) -> Rect {
    Rect::new(0, RADIO_TOP + i as u16 * RADIO_ROW_H, 320, RADIO_ROW_H)
}

fn radio_minus(i: usize) -> Rect {
    let r = radio_row(i);
    Rect::new(132, r.y, 44, r.h)
}

fn radio_plus(i: usize) -> Rect {
    let r = radio_row(i);
    Rect::new(268, r.y, 44, r.h)
}

impl RadioEd {
    /// The editor at `r`.
    pub fn new(r: &RadioParams) -> Self {
        RadioEd {
            freq: fmt!(12, "{}", format::mhz(r.freq_khz)),
            bw: r.bw_hz,
            sf: r.sf.clamp(5, 12),
            cr: r.cr.clamp(5, 8),
            orig: *r,
            field: 0,
            fresh: true,
        }
    }

    /// The frequency typed, kHz, when it is a number in range.
    pub fn freq_khz(&self) -> Option<u32> {
        setting::parse_decimal(&self.freq, 3)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| (FREQ_MIN_KHZ..=FREQ_MAX_KHZ).contains(v))
    }

    /// The settings as typed, when the frequency is valid.
    pub fn params(&self) -> Option<RadioParams> {
        Some(RadioParams {
            freq_khz: self.freq_khz()?,
            bw_hz: self.bw,
            sf: self.sf,
            cr: self.cr,
        })
    }

    /// Save is possible: all valid and different from the settings in effect.
    pub fn can_save(&self) -> bool {
        self.params().is_some_and(|p| p != self.orig)
    }

    fn change(&mut self, field: usize, d: i32) {
        match field {
            1 => {
                let i = BANDWIDTHS
                    .iter()
                    .position(|&b| b >= self.bw)
                    .unwrap_or(BANDWIDTHS.len() - 1);
                let on = BANDWIDTHS.get(i) == Some(&self.bw);
                let j = if d > 0 {
                    if on { i + 1 } else { i }
                } else {
                    i.saturating_sub(1)
                };
                self.bw = BANDWIDTHS[j.min(BANDWIDTHS.len() - 1)];
            }
            2 => self.sf = (self.sf as i32 + d).clamp(5, 12) as u8,
            3 => self.cr = (self.cr as i32 + d).clamp(5, 8) as u8,
            _ => {}
        }
    }

    fn save(&self) -> Out {
        match self.params() {
            Some(p) if p != self.orig => Out::Save(SettingValue::Radio(p)),
            Some(_) => Out::Cancel,
            None => Out::Stay,
        }
    }

    fn input(&mut self, i: In) -> Out {
        match i {
            In::Up => self.field = self.field.saturating_sub(1),
            In::Down => self.field = (self.field + 1).min(RADIO_FIELDS - 1),
            In::Enter => return self.save(),
            In::Char(b) if self.field == 0 && (b.is_ascii_digit() || b == b'.') => {
                if self.fresh {
                    self.freq.clear();
                    self.fresh = false;
                }
                if self.freq.len() < FREQ_TEXT_MAX && !(b == b'.' && self.freq.contains('.')) {
                    let _ = self.freq.push(b as char);
                }
            }
            In::Back if self.field == 0 => {
                self.fresh = false;
                if self.freq.pop().is_none() {
                    return Out::Cancel;
                }
            }
            In::Back => return Out::Cancel,
            In::Char(b'+' | b'=' | b' ') | In::Right => self.change(self.field, 1),
            In::Char(b'-') => self.change(self.field, -1),
            _ => {}
        }
        Out::Stay
    }

    fn tap(&mut self, h: Hit) -> Out {
        match h {
            Hit::Field(i) => self.field = i.min(RADIO_FIELDS - 1),
            Hit::FieldMinus(i) => {
                self.field = i;
                self.change(i, -1);
            }
            Hit::FieldPlus(i) => {
                self.field = i;
                self.change(i, 1);
            }
            Hit::Save => return self.save(),
            _ => {}
        }
        Out::Stay
    }
}

// ---- factory reset ----------------------------------------------------------------------------------

/// The factory reset's second step: type the node name (exactly, case and all) to erase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetEd {
    /// What must be typed: the node name, or [`ERASE_WORD`] when the name cannot be typed.
    pub target: Name,
    /// The name could not be typed, so [`ERASE_WORD`] is asked for.
    pub fallback: bool,
    /// What was typed.
    pub typed: Name,
    /// The erase is under way: nothing can leave the screen.
    pub erasing: bool,
}

impl ResetEd {
    /// The gate for a node called `name`.
    pub fn new(name: &str) -> Self {
        let fallback = name.is_empty() || has_untypeable(name);
        let mut target = Name::new();
        let _ = target.push_str(if fallback { ERASE_WORD } else { name });
        ResetEd {
            target,
            fallback,
            typed: Name::new(),
            erasing: false,
        }
    }

    /// The typed text matches exactly.
    pub fn matches(&self) -> bool {
        self.typed == self.target
    }

    fn input(&mut self, i: In) -> Out {
        if self.erasing {
            return Out::Stay;
        }
        match i {
            In::Char(b) if typeable(b) => {
                let _ = self.typed.push(b as char);
            }
            In::Back => {
                if self.typed.pop().is_none() {
                    return Out::Cancel;
                }
            }
            In::Enter if self.matches() => return Out::Erase,
            _ => {}
        }
        Out::Stay
    }
}

// ---- painting ---------------------------------------------------------------------------------------

fn bg_cell(p: &mut Paint<'_, '_>, code: u8) {
    let r = CONTENT;
    p.cell(
        r,
        |h| {
            h.u8(0xE0).u8(code);
        },
        |c| c.fill_rect(r, BG),
    );
}

/// A line of small text at `y` (one cell).
fn line(p: &mut Paint<'_, '_>, y: i32, s: &str, color: Rgb565) {
    let r = rect(0, y, 320, LINE_H);
    p.cell(
        r,
        |h| {
            h.str(s).u16(color_key(color));
        },
        |c| {
            c.fill_rect(r, BG);
            widgets::label(c, Face::Small, 8, y, LINE_H, 304, s, color);
        },
    );
}

fn color_key(c: Rgb565) -> u16 {
    embedded_graphics_core::prelude::IntoStorage::into_storage(c)
}

/// Save (enabled or greyed) and Cancel.
fn buttons(p: &mut Paint<'_, '_>, save: &str, enabled: bool, accent: Rgb565) {
    p.cell(
        SAVE,
        |h| {
            h.str(save).bool(enabled).u16(color_key(accent));
        },
        |c| widgets::button(c, SAVE, save, enabled, enabled, accent),
    );
    p.cell(
        CANCEL,
        |h| {
            h.u8(1);
        },
        |c| widgets::button(c, CANCEL, "Cancel", false, true, theme::HOME),
    );
}

/// The "Not saved: ..." line, when the node refused.
fn refusal_text(r: &Reason) -> HString<80> {
    fmt!(80, "Not saved: {}", r.as_str())
}

/// Paints the open editor (the header is the section's).
pub fn paint(p: &mut Paint<'_, '_>, e: &Editor, ctx: Ctx<'_>) {
    match &e.ed {
        Ed::Number(n) => paint_number(p, e, n),
        Ed::Choice(ch) => paint_choice(p, ch),
        Ed::Bits(b) => paint_bits(p, e, b),
        Ed::List(l) => paint_list(p, e, l, ctx),
        Ed::Pin(pe) => paint_pin(p, e, pe),
        Ed::Text(t) => paint_text(p, e, t),
        Ed::Radio(r) => paint_radio(p, e, r),
        Ed::Reset(r) => paint_reset(p, r),
    }
}

fn paint_number(p: &mut Paint<'_, '_>, e: &Editor, n: &NumberEd) {
    bg_cell(p, 1);
    let coarse = n.coarse_shown();
    let rs = num_rects(coarse);
    let cur = n.current();
    let at_min = cur.is_some_and(|v| setting::step_from(&n.spec, v, -1) == v);
    let at_max = cur.is_some_and(|v| setting::step_from(&n.spec, v, 1) == v);
    let cs = n.coarse_steps();
    let labels: [HString<8>; 5] = [
        fmt!(8, "-{}", n.spec.coarse),
        fmt!(8, "-"),
        HString::new(),
        fmt!(8, "+"),
        fmt!(8, "+{}", n.spec.coarse),
    ];
    let enabled = [!at_min, !at_min, true, !at_max, !at_max];
    for i in [0, 1, 3, 4] {
        if let Some(r) = rs[i] {
            let (l, en) = (&labels[i], enabled[i]);
            p.cell(
                r,
                |h| {
                    h.str(l).bool(en).i32(cs);
                },
                |c| widgets::button(c, r, l, false, en, theme::HOME),
            );
        }
    }
    if let Some(r) = rs[2] {
        let typing = n.entry.is_some();
        let text: HString<32> = match &n.entry {
            Some(t) if n.spec.unit.is_empty() => fmt!(32, "{t}_"),
            Some(t) => fmt!(32, "{t}_ {}", n.spec.unit),
            None => fmt!(32, "{}", setting::format_int(e.id, &n.spec, n.value)),
        };
        let bad = !n.valid();
        p.cell(
            r,
            |h| {
                h.str(&text).bool(typing).bool(bad);
            },
            |c| {
                c.fill_rect(r, BG);
                if typing {
                    c.fill_rect(r, SURFACE);
                    widgets::outline(c, r, theme::HOME);
                }
                let f = Face::LargeBold;
                let fits = text::width(&f.font(), &text) <= r.w as u32 - 8;
                let face = if fits { f } else { Face::BodyBold };
                widgets::label_center(c, face, r, &text, if bad { ERROR } else { TEXT });
            },
        );
    }
    for (i, &(v, l)) in n.spec.special.iter().enumerate() {
        if let Some(r) = chip_rect(&n.spec, i) {
            let on = n.entry.is_none() && n.value == v;
            p.cell(
                r,
                |h| {
                    h.str(l).bool(on);
                },
                |c| widgets::chip(c, r, l, on, false, theme::HOME),
            );
        }
    }
    let y = (CHIP_Y + CHIP_H + 6) as i32;
    let mut rule = setting::rule(e.id, &n.spec);
    if e.id == SettingId::TxPower {
        let _ = rule.push_str(" (this board)");
    }
    line(p, y, &rule, if n.valid() { TEXT2 } else { ERROR });
    match &e.refusal {
        Some(r) => line(p, y + LINE_H, &refusal_text(r), ERROR),
        None => {
            let note = match e.id {
                SettingId::Brightness => "The screen shows it now; Cancel goes back.",
                SettingId::TxPower => "Applies after a restart.",
                SettingId::FloodRetryWait | SettingId::BatteryAlert => "",
                _ if !n.spec.special.is_empty() => "Type 0 or tap a chip for the named value.",
                _ => "",
            };
            line(p, y + LINE_H, note, TEXT2);
        }
    }
    buttons(p, "Save", n.valid() && n.changed(), theme::HOME);
}

fn paint_choice(p: &mut Paint<'_, '_>, ch: &ChoiceEd) {
    for i in 0..CHOICE_ROWS {
        let idx = ch.top + i;
        let r = Rect::new(0, CONTENT.y + i as u16 * CHOICE_ROW_H, 317, CHOICE_ROW_H);
        if idx >= ch.len() {
            p.cell(
                r,
                |h| {
                    h.u8(0xE1);
                },
                |c| c.fill_rect(r, BG),
            );
            continue;
        }
        let (label, desc) = ch.item(idx);
        let focused = idx == ch.sel;
        let current = ch.is_current(idx);
        p.cell(
            r,
            |h| {
                h.str(label).str(&desc).bool(focused).bool(current);
            },
            |c| {
                widgets::row_frame(c, r, focused, theme::HOME);
                let y = r.y as i32;
                if current {
                    widgets::label(c, Face::Small, 8, y, 18, 12, "\u{2022}", theme::HOME);
                }
                let col = if current { theme::HOME } else { TEXT };
                widgets::label(c, Face::Body, 20, y + 1, 16, 290, label, col);
                widgets::label(
                    c,
                    Face::Small,
                    20,
                    y + 16,
                    13,
                    290,
                    &desc,
                    if focused { TEXT } else { TEXT2 },
                );
            },
        );
    }
    let sb = Rect::new(317, CONTENT.y, 3, CONTENT.h);
    let (n, t) = (ch.len(), ch.top);
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(t);
        },
        |c| widgets::scrollbar(c, sb, n, t, CHOICE_ROWS, theme::SETTINGS),
    );
}

fn paint_bits(p: &mut Paint<'_, '_>, e: &Editor, b: &BitsEd) {
    bg_cell(p, 3);
    for (i, &(m, l)) in b.names.iter().enumerate() {
        let r = bits_row(i);
        let on = b.bits & m != 0;
        let focused = b.sel == i;
        p.cell(
            r,
            |h| {
                h.str(l).bool(on).bool(focused);
            },
            |c| {
                widgets::row_frame(c, r, focused, theme::HOME);
                widgets::checkbox(c, 12, r.y as i32 + 9, on, theme::HOME);
                widgets::label(c, Face::Body, 34, r.y as i32, r.h as i32, 270, l, TEXT);
            },
        );
    }
    let y = (CONTENT.y + b.names.len() as u16 * BITS_ROW_H + 4) as i32;
    match &e.refusal {
        Some(r) => line(p, y, &refusal_text(r), ERROR),
        None if b.bits == 0 => line(p, y, NONE_SELECTED, CONTACTS),
        None => line(p, y, "", TEXT2),
    }
    let on_save = b.sel >= b.names.len();
    let changed = b.bits != b.orig;
    p.cell(
        SAVE,
        |h| {
            h.bool(changed).bool(on_save);
        },
        |c| widgets::button(c, SAVE, "Save", on_save || changed, changed, theme::HOME),
    );
    p.cell(
        CANCEL,
        |h| {
            h.u8(1);
        },
        |c| widgets::button(c, CANCEL, "Cancel", false, true, theme::HOME),
    );
}

fn paint_list(p: &mut Paint<'_, '_>, e: &Editor, l: &ListEd, ctx: Ctx<'_>) {
    bg_cell(p, 4);
    if let Some(pk) = &l.pick {
        let cands = l.candidates(ctx);
        let f = if pk.filter.is_empty() {
            fmt!(40, "Pick a contact. Type to filter.")
        } else {
            fmt!(40, "Filter: {}_", pk.filter)
        };
        let n = cands.len();
        p.cell(
            PICK_FILTER,
            |h| {
                h.str(&f).usize(n);
            },
            |c| {
                c.fill_rect(PICK_FILTER, SURFACE);
                let y = PICK_FILTER.y as i32;
                widgets::label(c, Face::Small, 8, y, 22, 220, &f, TEXT2);
                let cnt = fmt!(16, "{n} found");
                widgets::label_right(c, Face::Small, 312, y, 22, 80, &cnt, TEXT2);
            },
        );
        for r_i in 0..PICK_ROWS {
            let r = list_row(r_i, true);
            let idx = pk.top + r_i;
            let Some(contact) = cands.get(idx).and_then(|&i| ctx.contacts.get(i)) else {
                p.cell(
                    r,
                    |h| {
                        h.u8(0xE2);
                    },
                    |c| c.fill_rect(r, BG),
                );
                continue;
            };
            let focused = idx == pk.sel;
            let listed = l.listed(&contact.key_prefix8);
            let key = short_key(&contact.key_prefix8);
            let kind = kind_word(contact.kind);
            p.cell(
                r,
                |h| {
                    h.str(&contact.name)
                        .str(&key)
                        .str(kind)
                        .bool(focused)
                        .bool(listed);
                },
                |c| {
                    widgets::row_frame(c, r, focused, theme::HOME);
                    let y = r.y as i32;
                    let col = if listed { DIM } else { TEXT };
                    widgets::label(c, Face::Body, 12, y, r.h as i32, 170, &contact.name, col);
                    let right = if listed {
                        fmt!(24, "In the list")
                    } else {
                        fmt!(24, "{kind}")
                    };
                    widgets::label_right(c, Face::Small, 250, y, r.h as i32, 64, &right, TEXT2);
                    widgets::label(c, Face::Mono, 256, y, r.h as i32, 56, &key, TEXT2);
                },
            );
        }
        return;
    }
    for r_i in 0..LIST_ROWS {
        let r = list_row(r_i, false);
        let idx = l.top + r_i;
        let focused = idx == l.sel && l.mini.is_none();
        if idx == 0 {
            let full = l.full();
            let s = if full {
                fmt!(24, "List full ({})", l.max)
            } else {
                fmt!(24, "+ Add contact...")
            };
            p.cell(
                r,
                |h| {
                    h.str(&s).bool(focused);
                },
                |c| {
                    widgets::row_frame(c, r, focused, theme::HOME);
                    let col = if full { DIM } else { theme::HOME };
                    widgets::label(c, Face::Body, 12, r.y as i32, r.h as i32, 290, &s, col);
                },
            );
            continue;
        }
        let Some(en) = l.entries.get(idx - 1) else {
            p.cell(
                r,
                |h| {
                    h.u8(0xE3);
                },
                |c| c.fill_rect(r, BG),
            );
            continue;
        };
        let key = short_key(&en.key);
        let marked = l.mini == Some(idx - 1);
        p.cell(
            r,
            |h| {
                h.str(&en.name)
                    .str(&key)
                    .bool(en.removed)
                    .bool(focused || marked);
            },
            |c| {
                widgets::row_frame(c, r, focused || marked, theme::HOME);
                let y = r.y as i32;
                let col = if en.removed { DIM } else { TEXT };
                let end = widgets::label(c, Face::Body, 12, y, r.h as i32, 180, &en.name, col);
                widgets::label(c, Face::Mono, end + 8, y, r.h as i32, 60, &key, TEXT2);
                if en.removed {
                    c.fill_rect(rect(12, y + r.h as i32 / 2, end - 12, 1), DIM);
                    widgets::label_right(c, Face::Small, 312, y, r.h as i32, 70, "Removed", ERROR);
                }
            },
        );
    }
    let sb = Rect::new(317, CONTENT.y, 3, LIST_ROW_H * LIST_ROWS as u16);
    let (n, t) = (l.rows(), l.top);
    p.cell(
        sb,
        |h| {
            h.usize(n).usize(t);
        },
        |c| widgets::scrollbar(c, sb, n, t, LIST_ROWS, theme::SETTINGS),
    );
    let y = (CONTENT.y + LIST_ROW_H * LIST_ROWS as u16 + 6) as i32;
    if let Some(i) = l.mini {
        let what = l.entries.get(i).map_or(Name::new(), |e| e.name.clone());
        let restore = l.entries.get(i).is_some_and(|e| e.removed);
        let s = fmt!(
            48,
            "{}: {}?",
            if restore { "Restore" } else { "Remove" },
            what
        );
        line(p, y, &s, TEXT);
        let lbl = if restore { "Restore" } else { "Remove" };
        p.cell(
            SAVE,
            |h| {
                h.str(lbl).u8(2);
            },
            |c| widgets::button(c, SAVE, lbl, false, true, ERROR),
        );
        p.cell(
            CANCEL,
            |h| {
                h.u8(2);
            },
            |c| widgets::button(c, CANCEL, "Keep", true, true, theme::HOME),
        );
        return;
    }
    match &e.refusal {
        Some(r) => line(p, y, &refusal_text(r), ERROR),
        None => line(p, y, "", TEXT2),
    }
    let changed = l.keys() != l.orig;
    let on_save = l.sel > l.entries.len();
    p.cell(
        SAVE,
        |h| {
            h.bool(changed).bool(on_save);
        },
        |c| widgets::button(c, SAVE, "Save", on_save || changed, changed, theme::HOME),
    );
    p.cell(
        CANCEL,
        |h| {
            h.u8(1);
        },
        |c| widgets::button(c, CANCEL, "Cancel", false, true, theme::HOME),
    );
}

fn paint_pin(p: &mut Paint<'_, '_>, e: &Editor, pe: &PinEd) {
    bg_cell(p, 5);
    for (i, (label, r)) in [("New PIN", PIN_FIELDS[0]), ("Repeat", PIN_FIELDS[1])]
        .into_iter()
        .enumerate()
    {
        let focused = pe.field == i;
        // The cell hash holds the digit count and the visibility, never the digits: the screen
        // only changes when they do, and nothing derived from the PIN outlives the frame.
        let len = pe.fields[i].len();
        let show = pe.show;
        let lr = Rect::new(0, r.y, r.x, r.h);
        p.cell(
            lr,
            |h| {
                h.str(label);
            },
            |c| {
                c.fill_rect(lr, BG);
                widgets::label(c, Face::Body, 8, lr.y as i32, lr.h as i32, 88, label, TEXT2);
            },
        );
        let field = &pe.fields[i];
        p.cell(
            r,
            |h| {
                h.usize(len).bool(show).bool(focused);
                if show {
                    // A shown PIN must repaint when a digit changes in place.
                    h.u32(field_sig(field));
                }
            },
            |c| {
                c.fill_rect(r, SURFACE);
                widgets::outline(c, r, if focused { theme::HOME } else { FOCUS });
                // Built in a byte buffer that is wiped once drawn.
                let mut raw = [0u8; 32];
                let mut n = 0;
                for &d in field.as_bytes() {
                    let mut tmp = [0u8; 4];
                    let s: &str = if show {
                        (d as char).encode_utf8(&mut tmp)
                    } else {
                        "\u{2022}"
                    };
                    for &b in s.as_bytes().iter().chain(b" ") {
                        if n < raw.len() {
                            raw[n] = b;
                            n += 1;
                        }
                    }
                    tmp.zeroize();
                }
                let x0 = r.x as i32 + 10;
                let face = if show { Face::Mono } else { Face::Body };
                let end = {
                    let s = core::str::from_utf8(&raw[..n]).unwrap_or("");
                    widgets::label(c, face, x0, r.y as i32, r.h as i32, 190, s, TEXT)
                };
                raw.zeroize();
                if focused {
                    c.fill_rect(rect(end + 1, r.y as i32 + 6, 1, 16), TEXT);
                }
            },
        );
    }
    let show = pe.show;
    p.cell(
        PIN_SHOW,
        |h| {
            h.bool(show);
        },
        |c| {
            widgets::chip(
                c,
                PIN_SHOW,
                if show { "Hide" } else { "Show" },
                show,
                false,
                theme::HOME,
            )
        },
    );
    let y = (PIN_SHOW.bottom() + 6) as i32;
    match (&e.refusal, pe.problem()) {
        (Some(r), _) => line(p, y, &refusal_text(r), ERROR),
        (None, Some(why)) => line(p, y, why, ERROR),
        (None, None) => line(p, y, PIN_RULE, TEXT2),
    }
    line(
        p,
        y + LINE_H,
        "A paired phone may need to pair again.",
        TEXT2,
    );
    buttons(p, "Save", pe.value().is_some(), theme::HOME);
}

/// A hash of a shown PIN's digits (it decides only whether the cell repaints; the digits are
/// never stored outside the field).
fn field_sig(p: &Pin) -> u32 {
    let mut h = Fnv::default();
    h.bytes(p.as_bytes());
    h.finish()
}

fn paint_text(p: &mut Paint<'_, '_>, e: &Editor, t: &TextEd) {
    bg_cell(p, 6);
    let y = CONTENT.y as i32;
    let caption = setting::title(e.id);
    line(p, y + 6, caption, TEXT2);
    let f = TEXT_FIELD;
    let counter = fmt!(12, "{}/{}", t.text.len(), t.max);
    p.cell(
        f,
        |h| {
            h.str(&t.text);
        },
        |c| {
            c.fill_rect(f, SURFACE);
            widgets::outline(c, f, theme::HOME);
            let small = Face::Small.font();
            let body = Face::Body.font();
            let cw = text::width(&small, &counter) as i32;
            let fy = f.y as i32;
            let fh = f.h as i32;
            text::draw(
                c,
                &small,
                f.right() as i32 - 8 - cw,
                text::baseline_in(&small, fy, fh),
                &counter,
                TEXT2,
            );
            let x0 = f.x as i32 + 8;
            let w = text::width(&body, &t.text) as i32;
            text::draw(
                c,
                &body,
                x0,
                text::baseline_in(&body, fy, fh),
                &t.text,
                TEXT,
            );
            c.fill_rect(rect(x0 + w + 1, fy + 6, 1, 16), TEXT);
        },
    );
    let mut ly = f.bottom() as i32 + 6;
    let decimal = t.charset == TextCharset::Decimal;
    let bad_decimal = decimal && !t.text.is_empty() && setting::parse_decimal(&t.text, 7).is_none();
    let rule = match (e.id, decimal) {
        (SettingId::FixedLat, _) => "Degrees, -90 to 90. North is positive.",
        (SettingId::FixedLon, _) => "Degrees, -180 to 180. East is positive.",
        (_, true) => "A decimal number.",
        _ => NAME_RULE,
    };
    line(p, ly, rule, if bad_decimal { ERROR } else { TEXT2 });
    ly += LINE_H;
    let note = match e.id {
        SettingId::Name => "Up to 31 characters. Adverts carry it.",
        SettingId::BleName => "Up to 31 characters. Applies after a restart.",
        _ => "",
    };
    line(p, ly, note, TEXT2);
    ly += LINE_H;
    if t.untypeable {
        line(p, ly, NAME_UNTYPEABLE, CONTACTS);
        ly += LINE_H;
    }
    if let Some(r) = &e.refusal {
        line(p, ly, &refusal_text(r), ERROR);
    }
    buttons(p, "Save", t.changed() && !bad_decimal, theme::HOME);
}

fn paint_radio(p: &mut Paint<'_, '_>, e: &Editor, re: &RadioEd) {
    bg_cell(p, 7);
    let labels = ["Frequency", "Bandwidth", "Spreading", "Coding rate"];
    for (i, &label) in labels.iter().enumerate() {
        let r = radio_row(i);
        let focused = re.field == i;
        let value: HString<24> = match i {
            0 => fmt!(24, "{}", re.freq),
            1 => fmt!(24, "{} kHz", format::bw_khz(re.bw)),
            2 => fmt!(24, "SF{}", re.sf),
            _ => fmt!(24, "4/{}", re.cr),
        };
        let bad = i == 0 && re.freq_khz().is_none();
        let at_lo = match i {
            1 => re.bw <= BANDWIDTHS[0],
            2 => re.sf <= 5,
            3 => re.cr <= 5,
            _ => false,
        };
        let at_hi = match i {
            1 => re.bw >= BANDWIDTHS[BANDWIDTHS.len() - 1],
            2 => re.sf >= 12,
            3 => re.cr >= 8,
            _ => false,
        };
        p.cell(
            r,
            |h| {
                h.str(&value)
                    .bool(focused)
                    .bool(bad)
                    .bool(at_lo)
                    .bool(at_hi);
            },
            |c| {
                widgets::row_frame(c, r, focused, theme::HOME);
                let y = r.y as i32;
                let hh = r.h as i32;
                widgets::label(c, Face::Body, 10, y, hh, 118, label, TEXT2);
                if i == 0 {
                    let fr = Rect::new(132, r.y + 2, 180, r.h - 4);
                    c.fill_rect(fr, SURFACE);
                    widgets::outline(c, fr, if focused { theme::HOME } else { FOCUS });
                    let end = widgets::label(
                        c,
                        Face::Body,
                        140,
                        y,
                        hh,
                        120,
                        &value,
                        if bad { ERROR } else { TEXT },
                    );
                    if focused {
                        c.fill_rect(rect(end + 1, y + 6, 1, 16), TEXT);
                    }
                    widgets::label_right(c, Face::Small, 306, y, hh, 40, "MHz", TEXT2);
                } else {
                    let m = radio_minus(i);
                    let pl = radio_plus(i);
                    let inner = |r: Rect| Rect::new(r.x, r.y + 2, r.w, r.h - 4);
                    widgets::button(c, inner(m), "-", false, !at_lo, theme::HOME);
                    widgets::button(c, inner(pl), "+", false, !at_hi, theme::HOME);
                    let mid = Rect::new(m.right() as u16, r.y, pl.x - m.right() as u16, r.h);
                    widgets::label_center(c, Face::Body, mid, &value, TEXT);
                }
            },
        );
    }
    let y = (RADIO_TOP + RADIO_FIELDS as u16 * RADIO_ROW_H) as i32;
    let summary = match re.params() {
        Some(pr) => {
            let name = presets::label(&pr);
            match name {
                Some(n) => fmt!(64, "Same as the preset {n}"),
                None => fmt!(64, "{}", crate::screens::edit::radio_line(&pr)),
            }
        }
        None => fmt!(64, "Frequency must be 150 to 2500 MHz"),
    };
    line(
        p,
        y,
        &summary,
        if re.params().is_some() { TEXT2 } else { ERROR },
    );
    match &e.refusal {
        Some(r) => line(p, y + LINE_H, &refusal_text(r), ERROR),
        None if re.params().is_some_and(|pr| presets::find(&pr).is_none()) => line(
            p,
            y + LINE_H,
            "These settings may not be legal in your region.",
            CONTACTS,
        ),
        None => line(p, y + LINE_H, "", TEXT2),
    }
    buttons(p, "Save", re.can_save(), theme::HOME);
}

fn paint_reset(p: &mut Paint<'_, '_>, r: &ResetEd) {
    bg_cell(p, 8);
    if r.erasing {
        let c0 = CONTENT;
        p.cell(
            c0,
            |h| {
                h.u8(0xEE);
            },
            |c| {
                c.fill_rect(c0, BG);
                let top = Rect::new(0, c0.y + 50, 320, 30);
                widgets::label_center(c, Face::LargeBold, top, "Erasing...", ERROR);
                let sub = Rect::new(0, c0.y + 84, 320, 20);
                widgets::label_center(c, Face::Small, sub, "Do not turn the node off.", TEXT2);
                let sub2 = Rect::new(0, c0.y + 102, 320, 20);
                widgets::label_center(c, Face::Small, sub2, "It restarts when done.", TEXT2);
            },
        );
        return;
    }
    let y = CONTENT.y as i32;
    let ask = if r.fallback {
        "Type ERASE to erase everything:"
    } else {
        "Type the node name to erase everything:"
    };
    line(p, y + 4, ask, TEXT);
    let nr = rect(8, y + 26, 304, 22);
    let target = r.target.clone();
    p.cell(
        nr,
        |h| {
            h.str(&target);
        },
        |c| {
            c.fill_rect(nr, BG);
            widgets::label(
                c,
                Face::Mono,
                12,
                nr.y as i32,
                nr.h as i32,
                296,
                &target,
                theme::CONTACTS,
            );
        },
    );
    let f = RESET_FIELD;
    let typed = r.typed.clone();
    let ok = r.matches();
    p.cell(
        f,
        |h| {
            h.str(&typed).bool(ok);
        },
        |c| {
            c.fill_rect(f, SURFACE);
            widgets::outline(c, f, if ok { ERROR } else { theme::HOME });
            let end = widgets::label(
                c,
                Face::Mono,
                f.x as i32 + 8,
                f.y as i32,
                f.h as i32,
                280,
                &typed,
                TEXT,
            );
            c.fill_rect(rect(end + 1, f.y as i32 + 6, 1, 16), TEXT);
        },
    );
    let ly = f.bottom() as i32 + 6;
    line(
        p,
        ly,
        if r.fallback {
            "The name has characters the keyboard cannot type."
        } else {
            "Exactly as shown: capitals count."
        },
        TEXT2,
    );
    line(p, ly + LINE_H, "This cannot be undone.", ERROR);
    p.cell(
        SAVE,
        |h| {
            h.bool(ok).u8(3);
        },
        |c| widgets::button(c, SAVE, "Erase", ok, ok, ERROR),
    );
    p.cell(
        CANCEL,
        |h| {
            h.u8(1);
        },
        |c| widgets::button(c, CANCEL, "Cancel", false, true, theme::HOME),
    );
}
