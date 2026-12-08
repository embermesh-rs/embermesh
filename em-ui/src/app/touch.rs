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
//! - vertical drag on a scrollable surface (lists, Info, chat history): the content follows the
//!   finger in whole rows, no inertia; a drag is never a tap;
//! - anything else (horizontal movement, a big jump, an overlay appearing or going away under
//!   the finger, a key event) cancels the gesture.

use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::{MsgId, UiNode};
use crate::screens::chat::{BACK_HIT, COMPOSE_HIT, DRAG_ROW_H, Focus, VIEW};
use crate::screens::home::{self, ADVERT_HIT};
use crate::screens::info;
use crate::screens::lists;
use crate::screens::overlay::{Sheet, SheetHit, TOAST_GUARD_MS, TOAST_HIT, TOAST_MS};
use crate::theme::{CONTENT, ROW_H, ROWS, TAB_W, TABS_HIT};

use super::{Tab, Ui};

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
    /// Tab `i` of the strip.
    Tab(usize),
    /// Home item 0 (Chats) or 1 (Contacts).
    HomeRow(usize),
    /// The Home "Send advert" button.
    Advert,
    /// The list row at this position among the visible items.
    ListRow(usize),
    /// The Info PIN row.
    InfoPin,
    /// The chat back arrow.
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
    /// The toast.
    Toast,
}

/// A surface that scrolls under a vertical drag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Surface {
    List,
    Info,
    Chat,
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
}

/// Squared distance, widened so wild coordinates cannot overflow.
fn dist2(dx: i32, dy: i32) -> i64 {
    dx as i64 * dx as i64 + dy as i64 * dy as i64
}

impl Ui {
    fn overlays(&self) -> Overlays {
        Overlays {
            sheet: self.sheet.is_some(),
            toast: self.toast.as_ref().map(|t| t.until_ms),
        }
    }

    /// Entry point for [`InputEvent::Touch`]. The caller has already settled time and expiry.
    pub(super) fn touch_input(&mut self, x: u16, y: u16, phase: TouchPhase, node: &mut dyn UiNode) {
        match phase {
            TouchPhase::Down => self.touch_down(x, y, node),
            TouchPhase::Move => self.touch_move(x, y, node, false),
            TouchPhase::Up => self.touch_move(x, y, node, true),
        }
    }

    fn touch_down(&mut self, x: u16, y: u16, node: &mut dyn UiNode) {
        // A second Down while one is active replaces the gesture (also when it is rejected).
        self.gesture = None;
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
                    let shown = t.until_ms.wrapping_sub(TOAST_MS);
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
            Target::HomeRow(i) => self.home_sel = i,
            Target::Advert => self.home_sel = home::ITEMS - 1,
            Target::ListRow(pos) => self.lists[self.tab.list_index()].sel = pos,
            Target::SheetButton(i) => {
                if let Some(s) = self.sheet.as_mut() {
                    s.set_sel(i);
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
        });
    }

    fn touch_move(&mut self, x: u16, y: u16, node: &mut dyn UiNode, up: bool) {
        if !self.screen_on {
            // The screen timed out under a held finger: nothing left to do.
            self.gesture = None;
            return;
        }
        let Some(mut g) = self.gesture.take() else {
            return;
        };
        if !up {
            self.last_input_ms = self.now_ms;
        }
        if (x as i32, y as i32) != (g.x, g.y) || !up {
            self.advance(&mut g, x as i32, y as i32, node);
        }
        if !up {
            self.gesture = Some(g);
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

    /// Scrolls to follow a drag of `dy` pixels (positive = down = earlier content), snapped to rows.
    fn drag(&mut self, g: &mut Gesture, dy: i32, node: &mut dyn UiNode) {
        let row_h = match g.surface {
            Some(Surface::List) => ROW_H as i32,
            Some(Surface::Info) => info::ROW_H as i32,
            Some(Surface::Chat) => DRAG_ROW_H,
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
                self.lists[self.tab.list_index()].scroll_top(-delta as isize);
            }
            Some(Surface::Info) => {
                let max = self.info_rows.len().saturating_sub(info::VISIBLE);
                self.info_top = self
                    .info_top
                    .saturating_add_signed(-delta as isize)
                    .min(max);
            }
            Some(Surface::Chat) => self.drag_chat(delta, node),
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
            Target::Tab(i) => {
                if let Some(&t) = Tab::ALL.get(i) {
                    self.set_tab(t);
                }
            }
            Target::HomeRow(i) => {
                self.home_sel = i;
                self.activate(node);
            }
            Target::Advert => {
                self.home_sel = home::ITEMS - 1;
                self.activate(node);
            }
            Target::ListRow(pos) => {
                self.lists[self.tab.list_index()].sel = pos;
                self.activate(node);
            }
            Target::InfoPin => self.activate(node),
            Target::Back => self.close_chat(),
            Target::Message(id) => {
                if let Some(chat) = self.chat.as_mut()
                    && let Some(m) = chat.msgs.iter().find(|m| m.id == id)
                {
                    let msg = alloc::boxed::Box::new(m.clone());
                    chat.focus = Focus::Messages;
                    self.sheet = Some(Sheet::Message { msg, sel: 0 });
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
            Target::Toast => {
                if let Some(t) = self.toast.take()
                    && let Some(conv) = t.conv
                {
                    self.open_chat(conv, node);
                }
            }
        }
    }

    /// What a touch at (`x`, `y`) would act on right now.
    fn hit(&self, x: u16, y: u16) -> Target {
        let (xi, yi) = (x as i32, y as i32);
        if self.toast.is_some() && TOAST_HIT.contains(xi, yi) {
            return Target::Toast;
        }
        if let Some(sheet) = &self.sheet {
            return match sheet.hit(x, y) {
                SheetHit::Outside => Target::SheetOutside,
                SheetHit::Body => Target::Inert,
                SheetHit::Button(i) => Target::SheetButton(i),
            };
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
        if TABS_HIT.contains(xi, yi) {
            let i = (x / TAB_W) as usize;
            return if i < Tab::ALL.len() {
                Target::Tab(i)
            } else {
                Target::Inert
            };
        }
        match self.tab {
            Tab::Home => {
                if self.status.is_some() {
                    if let Some(i) =
                        (0..home::ITEMS - 1).find(|&i| home::item_rect(i).contains(xi, yi))
                    {
                        return Target::HomeRow(i);
                    }
                    if self.status.as_ref().is_some_and(home::advert_available)
                        && ADVERT_HIT.contains(xi, yi)
                    {
                        return Target::Advert;
                    }
                }
            }
            Tab::Info => {
                if info::pin_row_hit(&self.info_rows, self.info_top, x, y) {
                    return Target::InfoPin;
                }
            }
            t => {
                if self.loaded {
                    let ls = &self.lists[t.list_index()];
                    if let Some(pos) = (0..ROWS)
                        .find(|&r| lists::row_hit(r).contains(xi, yi))
                        .and_then(|r| ls.pos_at_row(r))
                    {
                        return Target::ListRow(pos);
                    }
                }
            }
        }
        Target::Inert
    }

    /// The surface a drag starting at (`x`, `y`) would scroll, if any.
    fn surface_at(&self, x: u16, y: u16) -> Option<Surface> {
        let (xi, yi) = (x as i32, y as i32);
        if self.sheet.is_some() {
            return None;
        }
        if self.chat.is_some() {
            return VIEW.contains(xi, yi).then_some(Surface::Chat);
        }
        if !CONTENT.contains(xi, yi) {
            return None;
        }
        match self.tab {
            Tab::Home => None,
            Tab::Info => Some(Surface::Info),
            _ => self.loaded.then_some(Surface::List),
        }
    }
}
