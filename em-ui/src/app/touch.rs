//! Touch input: the gesture state machine and hit-testing.
//!
//! One finger at a time. A gesture starts at `Down`, latches what is under the finger (its
//! [`Target`]) and ends at `Up`. Actions fire on `Up`, never on `Down`; `Down` only moves the
//! keyboard focus (the focus style is the pressed look). No timers: the 600 ms tap limit is
//! checked at `Up`, so touch never schedules a redraw. Hit rectangles come from the same
//! constants and helpers the painting code uses.
//!
//! Gestures:
//! - tap: `Up` within [`TAP_SLOP_PX`] of `Down`, within [`TAP_MAX_MS`], on the same target;
//! - vertical drag on a scrollable surface (lists, Settings pages, the packet log, the System
//!   info page, chat history): the content follows the finger in whole rows, no inertia; a drag is never a tap;
//! - anything else (horizontal movement, a big jump, an overlay appearing or going away under
//!   the finger, a key event) cancels the gesture.
//!
//! Targets of the COARSE UI: the six Home tiles and the strip rows (while a quick reply is typed,
//! only the row it answers, which opens the full chat with the draft); in a section the
//! "‹ Home" back target, the header filter pills and the rows; in a settings editor its buttons,
//! chips, fields and rows ([`crate::screens::editor::Hit`]; a drag scrolls a picker or a list).
//! The stepper buttons repeat while held: the one timer of touch input, run by [`Ui::tick`] at
//! the deadline [`Ui::next_deadline`] offers; a hold that repeated is not also a tap. A touch
//! during the boot splash only ends it.

use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::{ConvId, MsgId, UiNode};
use crate::screens::apps::{self, Open};
use crate::screens::chat::{COMPOSE_HIT, DRAG_ROW_H, Focus, VIEW};
use crate::screens::editor::{Ctx, Hit};
use crate::screens::home;
use crate::screens::lists;
use crate::screens::overlay::{MsgPage, SheetHit, TOAST_GUARD_MS, TOAST_HIT};
use crate::screens::passphrase;
use crate::screens::radio;
use crate::screens::section;
use crate::screens::settings;
use crate::screens::storage;
use crate::screens::sysinfo;
use crate::theme::{BACK_HIT, CONTENT, HEADER_HIT, ROW_H, ROWS};

use super::shade::{self, SWIPE_PX};
use super::{Screen, Section, Ui};

/// A tap ends within this many pixels (Euclidean) of where it began; more is a drag or a cancel.
pub const TAP_SLOP_PX: i32 = 10;
/// A tap ends within this many milliseconds of its `Down`; holding longer cancels it.
pub const TAP_MAX_MS: u32 = 600;
/// A `Down` this soon after a key or trackball event is taken for a palm and ignored.
pub const KEY_LOCKOUT_MS: u32 = 250;
/// A single sample that jumps farther than this many pixels cancels the gesture.
pub const JUMP_MAX_PX: i32 = 60;
/// A `Down` at or below this row is a palm on the bezel and is ignored.
pub const EDGE_BOTTOM_Y: u16 = 238;
/// A `Down` left of this column is ignored.
pub const EDGE_LEFT_X: u16 = 2;
/// A `Down` right of this column is ignored.
pub const EDGE_RIGHT_X: u16 = 317;

/// What a gesture acts on, latched at `Down`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// Nothing: the touch is ignored (it may still scroll).
    Inert,
    /// Home tile `i`.
    Tile(usize),
    /// Home strip row `k`.
    StripRow(usize),
    /// The strip row a quick reply answers: opens the full chat with the draft.
    QuickRow,
    /// Filter pill `i` in a list section's header.
    FilterPill(usize),
    /// The list row at this position among the visible items.
    ListRow(usize),
    /// Settings menu entry `i`.
    SettingsRow(usize),
    /// The focusable row `i` of a Settings page.
    InfoEdit(usize),
    /// A touch target of the open settings editor.
    EditHit(Hit),
    /// Radio action row `i`.
    RadioAction(usize),
    /// Row `i` of the Storage screen.
    StorageRow(usize),
    /// Entry `i` of the Files page.
    FileRow(usize),
    /// Row `i` of the Apps list (an index into its rows, not the visible position).
    AppRow(usize),
    /// Something on a page of the apps of the card.
    #[cfg(feature = "apps")]
    Card(super::cards::Hit),
    /// The button of the passphrase page.
    PassButton,
    /// The back target of a section, a page or a chat.
    Back,
    /// A message in the chat history.
    Message(MsgId),
    /// The "N new" pill.
    Pill,
    /// The compose strip.
    Compose,
    /// Sheet button `i`.
    SheetButton(usize),
    /// Outside the open sheet.
    SheetOutside,
    /// Slot `i` of the firmware sheet.
    FwSlot(usize),
    /// Row `i` of the firmware-update page.
    FwRow(usize),
    /// The update link of the System info page.
    FwLink,
    /// The toast.
    Toast,
    /// The status bar: a swipe down from it opens the shade.
    Pull,
    /// The mark of the app that runs in the background: a tap brings it back, and a swipe down opens the
    /// shade, as from the rest of the status bar.
    #[cfg(feature = "apps")]
    AppMark,
    /// Tile `i` of the open shade.
    ShadeTile(usize),
    /// The brightness row of the open shade.
    ShadeSlider,
    /// The firmware row of the open shade.
    ShadeFw,
    /// Below the open shade: a tap closes it.
    ShadeOutside,
}

/// A surface that scrolls under a vertical drag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Surface {
    List,
    Info,
    Packets,
    Chat,
    Menu,
    Editor,
    /// The open System info page.
    App,
    /// The Files page.
    Files,
    /// The Apps list, or the list of approvals, when it is longer than its band.
    #[cfg(feature = "apps")]
    AppList,
    /// A page of the apps of the card that scrolls by lines.
    #[cfg(feature = "apps")]
    AppPage,
}

/// The overlays at the start of a gesture; any change cancels it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Overlays {
    sheet: bool,
    /// The toast's end time, which identifies it.
    toast: Option<u32>,
}

/// The state of the finger that is down.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Gesture {
    target: Target,
    surface: Option<Surface>,
    down_x: i32,
    down_y: i32,
    down_ms: u32,
    x: i32,
    y: i32,
    /// Whole rows already applied to the scroll position.
    applied_rows: i32,
    dragging: bool,
    /// Cancelled or swallowed: nothing happens until the finger lifts.
    dead: bool,
    overlays: Overlays,
    /// The strip item under the finger at Down (strip rows only): the strip can re-sort before Up.
    strip_key: Option<ConvId>,
}

/// Squared distance, widened so wild coordinates cannot overflow.
fn dist2(dx: i32, dy: i32) -> i64 {
    dx as i64 * dx as i64 + dy as i64 * dy as i64
}

impl Ui {
    fn overlays(&self) -> Overlays {
        Overlays {
            sheet: self.sheet.is_some() || self.fw.sheet.is_some(),
            toast: self.toast.as_ref().map(|t| t.until_ms),
        }
    }

    /// Entry point for [`InputEvent::Touch`]. The caller has already settled time and expiry.
    pub(super) fn touch_input(&mut self, x: u16, y: u16, phase: TouchPhase, node: &mut dyn UiNode) {
        if self.splash {
            // A touch ends the splash early; the whole gesture is swallowed.
            if phase == TouchPhase::Down && self.screen_on {
                self.last_input_ms = self.now_ms;
                self.end_splash();
            }
            self.gesture = None;
            return;
        }
        // The whole gesture goes to the page: a lift without its Down does nothing.
        #[cfg(any(test, feature = "apps"))]
        if phase == TouchPhase::Down
            && self.screen_on
            && self.fw.sheet.is_none()
            && self.close_app_page()
        {
            #[cfg(feature = "apps")]
            self.card_page_closed(node);
            self.last_input_ms = self.now_ms;
            self.gesture = None;
            return;
        }
        match phase {
            TouchPhase::Down => self.touch_down(x, y, node),
            TouchPhase::Move => self.touch_move(x, y, node, false),
            TouchPhase::Up => self.touch_move(x, y, node, true),
        }
    }

    fn touch_down(&mut self, x: u16, y: u16, node: &mut dyn UiNode) {
        // A second Down while one is active replaces the gesture (also when it is rejected).
        self.gesture = None;
        self.hold = None;
        if y >= EDGE_BOTTOM_Y || !(EDGE_LEFT_X..=EDGE_RIGHT_X).contains(&x) {
            return;
        }
        let now = self.now_ms;
        if self
            .last_key_ms
            .is_some_and(|k| now.wrapping_sub(k) < KEY_LOCKOUT_MS)
        {
            return;
        }
        let (xi, yi) = (x as i32, y as i32);
        let mut dead = false;
        if !self.screen_on {
            // The first touch after the timeout only wakes the screen, and so does its whole gesture.
            self.wake(node);
            dead = true;
        } else {
            self.last_input_ms = now;
            if let Some(t) = &self.toast {
                if TOAST_HIT.contains(xi, yi) {
                    // A touch right after the toast popped up was meant for what was under it.
                    let shown = t.shown_ms;
                    dead = now.wrapping_sub(shown) < TOAST_GUARD_MS;
                } else {
                    // A touch elsewhere dismisses the toast and goes on to act.
                    self.toast = None;
                }
            }
        }
        let target = if dead { Target::Inert } else { self.hit(x, y) };
        let surface = if dead || target == Target::Toast {
            None
        } else {
            self.surface_at(x, y)
        };
        // Pressed look: the keyboard focus follows the finger down.
        match target {
            Target::Tile(i) => self.focus_tile(i),
            Target::StripRow(k) => self.set_strip_focus(k),
            Target::ListRow(pos) => {
                if let Some(s) = self.section() {
                    let ls = &mut self.lists[s.list_index()];
                    ls.sel = pos;
                    ls.on_pills = false;
                }
            }
            Target::SettingsRow(i) => self.settings_sel = i,
            Target::InfoEdit(i) => self.info_sel = i,
            Target::EditHit(h) if h.repeats() => {
                self.hold = Some(super::Hold {
                    hit: h,
                    down_ms: now,
                    next_ms: now.wrapping_add(super::HOLD_DELAY_MS),
                    fired: 0,
                });
            }
            Target::RadioAction(i) => self.radio.sel = i,
            Target::SheetButton(i) => {
                if let Some(s) = self.sheet.as_mut() {
                    s.set_sel(i);
                }
            }
            Target::StorageRow(i) => {
                if let Some(v) = self.storage_view.as_mut() {
                    v.sel = i;
                }
            }
            Target::FileRow(i) => {
                if let Some(f) = self.files.as_mut() {
                    f.sel = i;
                }
            }
            Target::AppRow(i) => self.apps.sel = i,
            Target::FwSlot(i) => self.fw_sheet_press(i),
            Target::FwRow(i) => self.fw_row_press(i),
            Target::ShadeTile(i) => {
                if let Some(s) = self.shade.as_mut() {
                    s.focus = shade::Focus::Tile(i);
                }
            }
            Target::ShadeSlider => self.shade_set_x(xi),
            Target::ShadeFw => {
                if let Some(s) = self.shade.as_mut() {
                    s.focus = shade::Focus::Fw;
                }
            }
            _ => {}
        }
        self.gesture = Some(Gesture {
            target,
            surface,
            down_x: xi,
            down_y: yi,
            down_ms: now,
            x: xi,
            y: yi,
            applied_rows: 0,
            dragging: false,
            dead,
            overlays: self.overlays(),
            strip_key: if let Target::StripRow(_) = target {
                self.strip_key
            } else {
                None
            },
        });
    }

    fn touch_move(&mut self, x: u16, y: u16, node: &mut dyn UiNode, up: bool) {
        if !self.screen_on {
            // The screen timed out under a held finger: nothing left to do.
            self.gesture = None;
            return;
        }
        let Some(mut g) = self.gesture.take() else {
            self.hold = None;
            return;
        };
        if !up {
            self.last_input_ms = self.now_ms;
        }
        if (x as i32, y as i32) != (g.x, g.y) || !up {
            self.advance(&mut g, x as i32, y as i32, node);
        }
        if g.dead || g.dragging {
            self.hold = None;
        }
        // Lifting the finger off the brightness row saves the level it shows.
        if up && !g.dead && g.target == Target::ShadeSlider {
            self.shade_commit(node);
            return;
        }
        if !up {
            self.gesture = Some(g);
            return;
        }
        // A held button that repeated has done its work: the lift is not also a tap.
        if self.hold.take().is_some_and(|h| h.fired > 0) {
            return;
        }
        if g.dead || g.dragging || g.overlays != self.overlays() {
            return;
        }
        if self.now_ms.wrapping_sub(g.down_ms) > TAP_MAX_MS {
            return;
        }
        // Up must still be on what Down latched.
        if self.hit(g.x as u16, g.y as u16) != g.target {
            return;
        }
        // A strip row is the same item only if its identity matches: the strip may have
        // re-sorted under the finger.
        if let Target::StripRow(k) = g.target
            && home::strip_items(self).get(k).and_then(home::item_key) != g.strip_key
        {
            return;
        }
        self.tap(g.target, node);
    }

    /// Folds one sample into the gesture: cancel, start a drag, or scroll.
    fn advance(&mut self, g: &mut Gesture, x: i32, y: i32, node: &mut dyn UiNode) {
        if g.dead {
            return;
        }
        if g.overlays != self.overlays() || dist2(x - g.x, y - g.y) > (JUMP_MAX_PX as i64).pow(2) {
            g.dead = true;
            return;
        }
        g.x = x;
        g.y = y;
        let (dx, dy) = (x - g.down_x, y - g.down_y);
        if self.shade_swipe(g, dx, dy) {
            return;
        }
        if !g.dragging {
            if dist2(dx, dy) <= (TAP_SLOP_PX as i64).pow(2) {
                return;
            }
            // Past the slop the touch is no longer a tap. Horizontal movement, or any movement
            // on a surface that cannot scroll, cancels the gesture.
            if dx.abs() > dy.abs() || g.surface.is_none() {
                g.dead = true;
                return;
            }
            g.dragging = true;
        }
        self.drag(g, dy, node);
    }

    /// Swipes of the shade: down from the status bar opens it, up closes it, and a finger on the
    /// brightness row sets the level. Returns whether the sample is dealt with.
    #[inline(never)]
    fn shade_swipe(&mut self, g: &mut Gesture, dx: i32, dy: i32) -> bool {
        // The mark lies in the status bar: a finger that moves from it does what it does from there.
        #[cfg(feature = "apps")]
        if g.target == Target::AppMark && dist2(dx, dy) > i64::from(TAP_SLOP_PX).pow(2) {
            g.target = Target::Pull;
        }
        match g.target {
            Target::Pull => {
                if dy >= SWIPE_PX && dy > dx.abs() {
                    self.open_shade();
                    g.dead = true;
                } else if dx.abs() > SWIPE_PX {
                    g.dead = true;
                }
                true
            }
            Target::ShadeSlider => {
                self.shade_set_x(g.x);
                true
            }
            _ if self.shade.is_some() && -dy > dx.abs() && -dy > TAP_SLOP_PX => {
                // Going up: a swipe once it is long enough, never a tap before that.
                if -dy >= SWIPE_PX {
                    self.close_shade();
                    g.dead = true;
                } else {
                    g.dragging = true;
                }
                true
            }
            _ => false,
        }
    }

    /// Scrolls to follow a drag of `dy` pixels (positive = down = earlier content), snapped to rows.
    fn drag(&mut self, g: &mut Gesture, dy: i32, node: &mut dyn UiNode) {
        let row_h = match g.surface {
            Some(Surface::List) => ROW_H as i32,
            Some(Surface::Info) => settings::DRAG_ROW_H as i32,
            Some(Surface::Menu) => settings::MENU_ROW_H as i32,
            Some(Surface::Packets) => radio::PACKET_ROW_H as i32,
            Some(Surface::Files) => ROW_H as i32,
            Some(Surface::Chat) => DRAG_ROW_H,
            Some(Surface::App) => sysinfo::DRAG_ROW_H as i32,
            #[cfg(feature = "apps")]
            Some(Surface::AppList) => ROW_H as i32,
            #[cfg(feature = "apps")]
            Some(Surface::AppPage) => 15,
            Some(Surface::Editor) => match self.edit.as_ref().and_then(|e| e.scroll_row_h()) {
                Some(h) => h as i32,
                None => return,
            },
            None => return,
        };
        let rows = dy / row_h;
        let delta = rows - g.applied_rows;
        if delta == 0 {
            return;
        }
        g.applied_rows = rows;
        match g.surface {
            Some(Surface::List) => {
                if let Some(s) = self.section() {
                    self.lists[s.list_index()].scroll_top(-delta as isize);
                }
            }
            Some(Surface::Packets) => {
                let max = self.packets.len().saturating_sub(radio::PACKET_ROWS);
                self.radio.top = self
                    .radio
                    .top
                    .saturating_add_signed(-delta as isize)
                    .min(max);
            }
            Some(Surface::Info) => {
                if let Some(page) = self.settings_page {
                    let max = settings::max_top(&self.info_rows, settings::rows_area(page));
                    self.info_top = self
                        .info_top
                        .saturating_add_signed(-delta as isize)
                        .min(max);
                }
            }
            Some(Surface::Menu) => {
                let max = self.menu.len().saturating_sub(settings::MENU_ROWS);
                self.menu_top = self
                    .menu_top
                    .saturating_add_signed(-delta as isize)
                    .min(max);
            }
            Some(Surface::App) => match self.apps.open.as_mut() {
                Some(Open::SystemInfo(st)) => st.scroll(-delta as isize),
                Some(Open::Firmware(_)) => self.fw_scroll(-delta as isize),
                None => {}
            },
            #[cfg(feature = "apps")]
            Some(Surface::AppList) => self.card_drag_list(-delta as isize),
            #[cfg(feature = "apps")]
            Some(Surface::AppPage) => self.card_drag_page(-delta * 15),
            Some(Surface::Files) => {
                if let Some(f) = self.files.as_mut() {
                    f.scroll(-delta as isize);
                }
            }
            Some(Surface::Chat) => self.drag_chat(delta, node),
            Some(Surface::Editor) => {
                if let Some(ed) = self.edit.as_mut() {
                    let ctx = Ctx {
                        contacts: &self.contacts,
                    };
                    ed.scroll(-delta as isize, ctx);
                }
            }
            None => {}
        }
    }

    /// Scrolls the chat history by `delta` rows (positive = older), like the trackball does.
    /// The keyboard focus is left alone on purpose: dragging the history must not take the
    /// caret away from a compose field the user is typing in.
    fn drag_chat(&mut self, delta: i32, node: &mut dyn UiNode) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        for _ in 0..delta.unsigned_abs() {
            if delta > 0 {
                if chat.scroll >= chat.max_scroll() && !chat.exhausted {
                    Self::load_older(chat, node);
                }
                chat.scroll_by(1);
            } else {
                let was_back = !chat.pinned();
                chat.scroll_by(-1);
                if was_back && chat.pinned() {
                    chat.new_count = 0;
                    node.mark_read(chat.conv);
                }
            }
        }
    }

    /// Performs the action of a completed tap.
    fn tap(&mut self, target: Target, node: &mut dyn UiNode) {
        match target {
            Target::Inert => {}
            Target::Tile(i) => {
                if let Some(&s) = Section::ALL.get(i) {
                    self.open_section(s);
                }
            }
            Target::StripRow(k) => {
                self.set_strip_focus(k);
                self.open_strip_item(k, node);
            }
            Target::QuickRow => self.quick_to_chat(node),
            Target::FilterPill(i) => {
                if let Some(s) = self.section() {
                    self.set_list_kind(s, i);
                }
            }
            Target::ListRow(pos) => {
                if let Some(s) = self.section() {
                    self.lists[s.list_index()].sel = pos;
                    self.activate_list(s, node);
                }
            }
            Target::SettingsRow(i) => self.settings_open(i),
            Target::InfoEdit(i) => {
                self.info_sel = i;
                self.page_enter(node);
            }
            Target::EditHit(h) => self.editor_tap(h, node),
            Target::RadioAction(i) => self.radio_activate(i),
            Target::StorageRow(i) => self.storage_activate(i, node),
            Target::FileRow(i) => {
                if let Some(f) = self.files.as_mut() {
                    f.sel = i;
                }
                self.files_activate(node);
            }
            Target::AppRow(i) => {
                #[cfg(feature = "apps")]
                if self.card_tap_row(i) {
                    return;
                }
                self.open_app_row(i)
            }
            #[cfg(feature = "apps")]
            Target::Card(h) => self.card_tap(h),
            Target::FwSlot(i) => self.fw_sheet_tap(i, node),
            Target::FwRow(i) => self.fw_row_tap(i, node),
            Target::FwLink => self.open_firmware(),
            Target::PassButton => self.pass_button(),
            Target::Back => self.go_back(),
            Target::Message(id) => {
                if let Some(chat) = self.chat.as_mut()
                    && let Some(m) = chat.msgs.iter().find(|m| m.id == id)
                {
                    let msg = m.clone();
                    chat.focus = Focus::Messages;
                    self.open_message_sheet(msg, MsgPage::Info, node);
                }
            }
            Target::Pill => {
                if let Some(chat) = self.chat.as_mut() {
                    chat.scroll = 0;
                    chat.new_count = 0;
                    node.mark_read(chat.conv);
                }
            }
            Target::Compose => {
                if let Some(chat) = self.chat.as_mut() {
                    chat.focus = Focus::Compose;
                }
            }
            Target::SheetButton(i) => {
                if let Some(s) = self.sheet.as_mut() {
                    s.set_sel(i);
                }
                self.sheet_input(InputEvent::Key(Key::Enter), node);
            }
            Target::SheetOutside => self.sheet = None,
            Target::ShadeTile(i) => self.shade_activate(i, node),
            Target::ShadeOutside => self.close_shade(),
            Target::ShadeFw => self.shade_fw(),
            Target::Pull | Target::ShadeSlider => {}
            #[cfg(feature = "apps")]
            Target::AppMark => self.back_show(),
            Target::Toast => {
                // With text in the open chat the tap only dismisses it.
                if let Some(t) = self.toast.take()
                    && let Some(conv) = t.conv
                    && !self.drafting()
                {
                    self.open_chat(conv, node);
                }
            }
        }
    }

    /// What a touch at (`x`, `y`) would act on right now.
    fn hit(&self, x: u16, y: u16) -> Target {
        let (xi, yi) = (x as i32, y as i32);
        // A firmware sheet is modal: only its buttons act, a tap anywhere else does nothing, and
        // no toast sits over it.
        if let Some(s) = &self.fw.sheet {
            return match s.hit(x, y) {
                crate::screens::fwsheet::Hit::Slot(i) => Target::FwSlot(i),
                _ => Target::Inert,
            };
        }
        // While a quick reply is typed the toast must not take the user away from it.
        if self.toast.is_some() && self.quick.is_none() && TOAST_HIT.contains(xi, yi) {
            return Target::Toast;
        }
        if let Some(sheet) = &self.sheet {
            return match sheet.hit(x, y) {
                SheetHit::Outside => Target::SheetOutside,
                SheetHit::Body => Target::Inert,
                SheetHit::Button(i) => Target::SheetButton(i),
            };
        }
        if self.shade.is_some() {
            let slider = self.shade_range().is_some();
            return shade::hit(
                self.shade_items().len(),
                slider,
                self.fw_shade_row().is_some(),
                x,
                y,
            );
        }
        if y < HEADER_HIT.y && !self.pass.active && self.edit.is_none() {
            #[cfg(feature = "apps")]
            if self.apps.card.kept.is_some() && x < super::APP_MARK_END {
                return Target::AppMark;
            }
            return Target::Pull;
        }
        if self.pass.active {
            if BACK_HIT.contains(xi, yi) {
                return Target::Back;
            }
            if passphrase::BUTTON.contains(xi, yi) {
                return Target::PassButton;
            }
            return Target::Inert;
        }
        if let Some(chat) = &self.chat {
            if BACK_HIT.contains(xi, yi) {
                return Target::Back;
            }
            if COMPOSE_HIT.contains(xi, yi) {
                return Target::Compose;
            }
            if VIEW.contains(xi, yi) {
                if chat.pill_hit(x, y) {
                    return Target::Pill;
                }
                if let Some(m) = chat.message_at(y).and_then(|i| chat.msgs.get(i)) {
                    return Target::Message(m.id);
                }
            }
            return Target::Inert;
        }
        let s = match self.screen {
            Screen::Home => return self.home_hit(xi, yi),
            Screen::Section(s) => s,
        };
        if BACK_HIT.contains(xi, yi) {
            return Target::Back;
        }
        match s {
            Section::Storage => {
                if let Some(f) = &self.files {
                    return f.entry_at(x, y).map_or(Target::Inert, Target::FileRow);
                }
                if let Some(view) = &self.storage_view {
                    let l =
                        storage::layout(&self.storage, view.include_identity, view.sel, self.tz);
                    return storage::row_at(&l, x, y).map_or(Target::Inert, Target::StorageRow);
                }
            }
            Section::Chats | Section::Contacts => {
                let labels = lists::kinds(s);
                if let Some(i) = (0..labels.len())
                    .find(|&i| section::pill_hit(labels, i).is_some_and(|r| r.contains(xi, yi)))
                {
                    return Target::FilterPill(i);
                }
                if self.loaded {
                    let ls = &self.lists[s.list_index()];
                    if let Some(pos) = (0..ROWS)
                        .find(|&r| lists::row_hit(r).contains(xi, yi))
                        .and_then(|r| ls.pos_at_row(r))
                    {
                        return Target::ListRow(pos);
                    }
                }
            }
            Section::Radio => {
                if !self.radio.packets
                    && let Some(st) = &self.status
                {
                    let first = if radio::advert_available(st) { 0 } else { 1 };
                    if let Some(i) =
                        (first..radio::ACTIONS).find(|&i| radio::action_rect(i).contains(xi, yi))
                    {
                        return Target::RadioAction(i);
                    }
                }
            }
            Section::Settings if self.edit.is_some() => {
                if let Some(ed) = &self.edit {
                    let ctx = Ctx {
                        contacts: &self.contacts,
                    };
                    if let Some(h) = ed.hit(x, y, ctx) {
                        return Target::EditHit(h);
                    }
                }
            }
            Section::Settings => match self.settings_page {
                None if self.status.is_some() => {
                    if let Some(i) = (0..settings::MENU_ROWS)
                        .find(|&i| settings::menu_row(i).contains(xi, yi))
                        .map(|i| self.menu_top + i)
                        .filter(|&i| i < self.menu.len())
                    {
                        return Target::SettingsRow(i);
                    }
                }
                Some(page) => {
                    let area = settings::rows_area(page);
                    if let Some(i) = settings::row_at(&self.info_rows, self.info_top, area, x, y) {
                        return Target::InfoEdit(i);
                    }
                }
                _ => {}
            },
            #[cfg(feature = "apps")]
            Section::Apps
                if self.apps.open.is_none()
                    && (self.card_page_active() || self.card_hit(x, y).is_some()) =>
            {
                if let Some(h) = self.card_hit(x, y) {
                    return Target::Card(h);
                }
            }
            Section::Apps if self.apps.open.is_none() => {
                let top = self.apps.top;
                let shown = self.apps.rows.len().saturating_sub(top);
                if let Some(i) = (0..shown.min(crate::theme::ROWS))
                    .find(|&i| apps::row_rect(i).contains(xi, yi))
                    .map(|i| top + i)
                    .filter(|&i| self.apps.row(i).is_some_and(apps::Row::focusable))
                {
                    return Target::AppRow(i);
                }
            }
            Section::Apps => {
                if let Some(Open::SystemInfo(st)) = &self.apps.open {
                    if sysinfo::link_at(&st.rows, st.top, x, y) {
                        return Target::FwLink;
                    }
                } else if let Some(i) = self.fw_row_at(x, y) {
                    return Target::FwRow(i);
                }
            }
        }
        Target::Inert
    }

    /// What a touch on Home hits.
    fn home_hit(&self, xi: i32, yi: i32) -> Target {
        if self.quick.is_some() {
            return if home::strip_row_rect(0).contains(xi, yi) {
                Target::QuickRow
            } else {
                Target::Inert
            };
        }
        if let Some(i) = (0..Section::ALL.len()).find(|&i| home::tile_rect(i).contains(xi, yi)) {
            return Target::Tile(i);
        }
        let n = home::strip_items(self).len();
        (0..n)
            .find(|&k| home::strip_row_rect(k).contains(xi, yi))
            .map_or(Target::Inert, Target::StripRow)
    }

    /// Drops a touch that began on an entry of the Files page: what is drawn there changed.
    pub(super) fn cancel_file_touch(&mut self) {
        if self
            .gesture
            .as_ref()
            .is_some_and(|g| matches!(g.target, Target::FileRow(_)))
        {
            self.gesture = None;
        }
    }

    /// What a drag on the Apps list, or a page over it, scrolls.
    fn apps_surface(&self) -> Option<Surface> {
        #[cfg(feature = "apps")]
        {
            use crate::screens::card_apps::Page;
            let long = |n: usize| (n > crate::theme::ROWS).then_some(Surface::AppList);
            match &self.apps.card.page {
                Page::None => long(self.apps.rows.len()),
                Page::Allowed(_) => long(self.apps.card.allowed.len()),
                Page::Details(_) => Some(Surface::AppPage),
                Page::Ask(a) => a.scrolls().then_some(Surface::AppPage),
                Page::Checking { .. } => None,
            }
        }
        #[cfg(not(feature = "apps"))]
        {
            None
        }
    }

    /// The surface a drag starting at (`x`, `y`) would scroll, if any.
    fn surface_at(&self, x: u16, y: u16) -> Option<Surface> {
        let (xi, yi) = (x as i32, y as i32);
        if self.sheet.is_some() || self.fw.sheet.is_some() || self.pass.active {
            return None;
        }
        if self.chat.is_some() {
            return VIEW.contains(xi, yi).then_some(Surface::Chat);
        }
        if !CONTENT.contains(xi, yi) {
            return None;
        }
        match self.screen {
            Screen::Section(Section::Chats | Section::Contacts) => {
                self.loaded.then_some(Surface::List)
            }
            Screen::Section(Section::Settings) => match &self.edit {
                Some(e) => e.scroll_row_h().map(|_| Surface::Editor),
                None if self.settings_page.is_some() => Some(Surface::Info),
                None => Some(Surface::Menu),
            },
            Screen::Section(Section::Radio) => self.radio.packets.then_some(Surface::Packets),
            Screen::Section(Section::Storage) => self
                .files
                .as_ref()
                .is_some_and(|f| f.lines() > crate::theme::ROWS)
                .then_some(Surface::Files),
            Screen::Section(Section::Apps) => {
                if self.apps.open.is_some() {
                    Some(Surface::App)
                } else {
                    self.apps_surface()
                }
            }
            _ => None,
        }
    }
}
