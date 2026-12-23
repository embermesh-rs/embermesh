//! The page on which the owner confirms a message that an app wants to send.
//!
//! This is the one place where something leaves the device because an app asked for it, so the
//! requirements are these, in this order:
//!
//! - **Exactly what goes out.** The text is shown whole, in the face and width the node's own
//!   chat uses, and the very same bytes are sent ([`draft`] refuses what could look different on
//!   the page than it is: a hidden or direction character, a space the wrapping would swallow,
//!   a character without a picture, more than five lines). Nothing is trimmed or replaced.
//! - **Exactly to whom.** The recipient comes from the node's own tables ([`UiNode::send_target`]),
//!   with 16 bytes of a contact's key in hex, or as many as fit in two lines, and the words that
//!   make a contact and a channel unmistakable. A name that more than one contact or channel
//!   shows says so. The page goes away, sending nothing, when the tables stop saying the same.
//! - **Nothing by accident.** Cancel is lit when the page opens. Input counts only after
//!   [`LIT_MS`] on the lit panel and [`QUIET_MS`] without any input; ignored input restarts the
//!   quiet time, so neither a held or repeated key nor a rhythm learned in a game gets through
//!   (the same rule as the approval, see [`crate::screens::approve::Gate`]). A touch counts only
//!   if it went down and up on the same button, and the first of them after the page was seen.
//!   The page ends itself after [`PROMPT_MS`]. A dark screen is woken by the first input, which
//!   does nothing else, and the quiet time starts anew.
//!
//! The page holds no policy about how often an app may ask: that is the firmware's `SendGate`,
//! which hears how the page ended ([`PromptEnd`]).

use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use embedded_graphics_core::pixelcolor::Rgb565;

use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::model::{
    ChannelKind, ContactKind, ConvId, ConvKind, MsgId, RadioState, SendError, SendTarget, UiNode,
};
use crate::paint::Paint;
use crate::screens::approve::{BTN_H, BTN_Y, Gate, button_rect};
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTACTS, CONTENT, DIM, ERROR, FOCUS, HEADER, HINT, TEXT, TEXT2};
use crate::widgets;

/// The most lines the text may take on the page.
pub const MAX_LINES: usize = 5;
/// How long a page that nobody answers stays up, milliseconds.
pub const PROMPT_MS: u32 = 60_000;
/// How long the result is shown, milliseconds.
pub const RESULT_MS: u32 = 1_200;
/// How long the page waits for the message to leave `Sending`, milliseconds.
pub const WAIT_MS: u32 = 2_000;
/// How long a page that decides must be lit before input counts, milliseconds.
pub const LIT_MS: u32 = crate::screens::approve::LIT_MS;
/// How long there must be no input before input counts, milliseconds.
pub const QUIET_MS: u32 = crate::screens::approve::QUIET_MS;
/// Longest a finger may stay down for a tap, milliseconds.
const TAP_MS: u32 = 1_000;

const X: i32 = 8;
/// Width of the text: the page's own `text::wrap` width.
const TEXT_W: u32 = 304;
/// Left of the values of the rows `To`, `Key` and `Via`.
const VALUE_X: i32 = 48;
const VALUE_W: u32 = 264;

/// Why [`draft`] does not give a draft. An app learns only `"text"`, `"not found"`, `"too big"` or
/// `"off"`; no page shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftErr {
    /// There is no such contact or channel, or the contact cannot chat, or two contacts have the
    /// key prefix.
    NotFound,
    /// The text cannot be shown as it is.
    Text,
    /// The text is over the limit of the conversation, or over five lines.
    TooBig,
    /// The radio cannot send now.
    Off,
}

/// How a page ended, for the firmware's `SendGate` and for the app (`"sent"`, `"failed"`,
/// `"cancelled"`, `"timeout"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptEnd {
    /// The owner confirmed and the message was handed to the radio (or is waiting for it).
    Sent,
    /// The owner confirmed, but nothing went out.
    Failed,
    /// The tables changed under the page (a contact renamed, a key replaced, a name that now has
    /// a twin, a text that no longer fits): nothing was sent, and nobody refused. The firmware
    /// counts it like a refusal, so that an accomplice on the mesh cannot clear the count of
    /// refusals by changing a name at the right time. The app may still be told `"failed"`.
    Changed,
    /// The owner said no.
    Cancelled,
    /// Nobody answered in [`PROMPT_MS`].
    TimedOut,
}

/// A message that may be shown to the owner: made only by [`draft`]. `Debug` hides the text.
#[derive(Clone, PartialEq)]
pub struct SendDraft {
    /// Whom it goes to, as the node's tables say now.
    pub to: SendTarget,
    /// What goes out, byte for byte.
    pub text: heapless::String<160>,
    /// Another contact or channel shows the same name.
    twin: bool,
    /// Keeps the constructor in this module.
    _sealed: (),
}

impl core::fmt::Debug for SendDraft {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SendDraft")
            .field("to", &self.to.conv)
            .field("bytes", &self.text.len())
            .finish_non_exhaustive()
    }
}

impl SendDraft {
    /// Whether another contact or channel has the same name as the recipient.
    pub fn has_twin(&self) -> bool {
        self.twin
    }

    /// Whether the node's tables still say what the page shows. This draws the name of every contact
    /// and channel, so not in every turn.
    pub fn still_true(&self, node: &dyn UiNode) -> bool {
        node.send_target(self.to.conv).as_ref() == Some(&self.to)
            && has_twin(node, &self.to) == self.twin
    }
}

// ---- the draft ---------------------------------------------------------------------------------------

/// Whether `text` can be shown exactly as it is, and why not if it cannot.
fn check_text(text: &[u8]) -> Result<&str, DraftErr> {
    let s = core::str::from_utf8(text).map_err(|_| DraftErr::Text)?;
    let (Some(first), Some(last)) = (s.chars().next(), s.chars().next_back()) else {
        return Err(DraftErr::Text);
    };
    if matches!(first, ' ' | '\n') || matches!(last, ' ' | '\n') {
        return Err(DraftErr::Text);
    }
    let font = Face::Body.font();
    let mut prev = '\0';
    for c in s.chars() {
        let bad = match c {
            '\n' => prev == ' ',
            ' ' => prev == ' ' || prev == '\n',
            // The space that is none, the other spaces, controls and what draws nothing.
            _ => {
                c == '\u{a0}'
                    || c.is_control()
                    || c.is_whitespace()
                    || text::is_hidden(c)
                    || font.glyph(c).is_none()
            }
        };
        if bad {
            return Err(DraftErr::Text);
        }
        prev = c;
    }
    Ok(s)
}

/// The lines the page breaks `s` into.
fn wrap_lines(s: &str) -> Vec<Range<usize>> {
    let mut v = Vec::new();
    text::wrap(&Face::Body.font(), s, TEXT_W, &mut |r| v.push(r));
    v
}

/// What the page shows of a name that came from the mesh.
fn shown(name: &str) -> String {
    let s = text::plain(name.as_bytes());
    if s.trim().is_empty() {
        String::from("(no name)")
    } else {
        s
    }
}

/// A name as the page draws it, for comparing: what [`shown`] makes of it, with every run of
/// spaces of any kind one space, no space at the ends, every character that has no picture one
/// and the same box, letters of any case alike, and cut with `...` where the row cuts it. Two names
/// that look the same on the page are the same here.
fn drawn(name: &str) -> String {
    let font = Face::Body.font();
    let mut s = String::new();
    let mut gap = false;
    for c in shown(name).chars() {
        if c.is_whitespace() {
            gap = !s.is_empty();
            continue;
        }
        if gap {
            s.push(' ');
            gap = false;
        }
        if font.glyph(c).is_none() {
            s.push('\u{fffd}');
        } else {
            s.extend(c.to_lowercase());
        }
    }
    let (end, cut) = text::fit_ellipsis(&font, &s, VALUE_W);
    s.truncate(end);
    if cut {
        s.push_str("...");
    }
    s
}

/// Whether another contact or channel shows the same name as `to`.
fn has_twin(node: &dyn UiNode, to: &SendTarget) -> bool {
    let mine = drawn(&to.name);
    let mut twin = false;
    node.for_each_contact(&mut |c| {
        if ConvId::Dm(c.prefix) != to.conv && drawn(&c.name) == mine {
            twin = true;
        }
    });
    node.for_each_channel(&mut |c| {
        if ConvId::Channel(c.idx) != to.conv && drawn(&c.name) == mine {
            twin = true;
        }
    });
    twin
}

/// Makes the draft of `text` to `conv`, or says why there is none. The text is looked at before
/// the chat is looked up, so that the answer does not tell an app whether a chat exists.
///
/// # Errors
///
/// See [`DraftErr`].
pub fn draft(node: &dyn UiNode, conv: ConvId, text: &[u8]) -> Result<SendDraft, DraftErr> {
    let s = check_text(text)?;
    // Everything that does not need the chat is looked at first, so that "too big" and "off" tell
    // an app nothing about which chats exist.
    if node.status().radio.state != RadioState::Ok {
        return Err(DraftErr::Off);
    }
    if s.len() > node.max_text_bytes(conv).min(160) || wrap_lines(s).len() > MAX_LINES {
        return Err(DraftErr::TooBig);
    }
    let to = node.send_target(conv).ok_or(DraftErr::NotFound)?;
    // Only a contact that chats, or a channel: a room server passes a post on to its members.
    if matches!(to.kind, ConvKind::Dm(k) if k != ContactKind::Companion) || to.conv != conv {
        return Err(DraftErr::NotFound);
    }
    let text = heapless::String::try_from(s).map_err(|_| DraftErr::TooBig)?;
    let twin = has_twin(node, &to);
    Ok(SendDraft {
        to,
        text,
        twin,
        _sealed: (),
    })
}

// ---- the page ----------------------------------------------------------------------------------------

/// Where the page is.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    /// The owner is asked.
    Asking,
    /// The message was queued; the page waits for it to leave `Sending`.
    Waiting { id: MsgId, since: u32 },
    /// The result, until `until`.
    Result {
        text: String,
        end: PromptEnd,
        until: u32,
    },
    /// Over: [`Prompt::poll`] hands the end out once.
    Done(PromptEnd),
}

/// A finger that went down on a button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Finger {
    button: usize,
    since: u32,
}

/// The page, with everything it shows laid out once.
#[derive(Clone, Debug)]
pub struct Prompt {
    title: String,
    draft: SendDraft,
    /// The revisions of the contacts and the channels at the last look at them.
    tables: Option<(u32, u32)>,
    name: String,
    /// Lines of the key in hex, or none for a channel.
    key: Vec<String>,
    via: Vec<String>,
    lines: Vec<String>,
    phase: Phase,
    gate: Gate,
    /// The page was painted on the lit panel since it opened or woke.
    seen: bool,
    /// Whether the buttons were painted as ready.
    shown_ready: bool,
    opened: u32,
    sel: usize,
    finger: Option<Finger>,
}

/// The title: the app's name, quoted, then what it wants.
fn title_for(app: &str) -> String {
    const WANTS: &str = " wants to send";
    let font = Face::BodyBold.font();
    let name = text::plain(app.as_bytes()).replace('"', "'");
    let room = 304u32.saturating_sub(text::width(&font, WANTS) + text::width(&font, "\"\""));
    let (end, cut) = text::fit_ellipsis(&font, &name, room);
    let mut t = String::from("\"");
    t.push_str(&name[..end]);
    if cut {
        t.push_str("...");
    }
    t.push('"');
    t.push_str(WANTS);
    t
}

/// The key as lines of groups of two bytes: all 16 bytes if they fit in two lines, else as many as
/// do, then `...`.
fn key_lines(bind: &[u8; 32]) -> Vec<String> {
    let font = Face::Mono.font();
    let groups: Vec<String> = bind[..16]
        .chunks(2)
        .map(|pair| {
            pair.iter()
                .flat_map(|b| [b >> 4, b & 15])
                .map(|n| char::from_digit(u32::from(n), 16).unwrap_or('0'))
                .collect()
        })
        .collect();
    let mut lines: Vec<String> = alloc::vec![String::new()];
    let mut shown = 0;
    for (i, g) in groups.iter().enumerate() {
        let more = i + 1 < groups.len();
        let mut placed = false;
        loop {
            let cur = lines.last().map(String::as_str).unwrap_or("");
            let cand = if cur.is_empty() {
                g.clone()
            } else {
                alloc::format!("{cur} {g}")
            };
            // Room is kept for the dots, unless this is the last group.
            let probe = if more {
                alloc::format!("{cand} ...")
            } else {
                cand.clone()
            };
            if text::width(&font, &probe) <= VALUE_W {
                if let Some(l) = lines.last_mut() {
                    *l = cand;
                }
                placed = true;
                break;
            }
            if lines.len() == 2 {
                break;
            }
            lines.push(String::new());
        }
        if !placed {
            break;
        }
        shown += 1;
    }
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    if shown < groups.len()
        && let Some(l) = lines.last_mut()
    {
        l.push_str(" ...");
    }
    lines
}

/// What the `Via` row says.
fn via_lines(to: &SendTarget) -> Vec<String> {
    let s = match (to.kind, to.conv) {
        (ConvKind::Channel(k), ConvId::Channel(i)) => {
            let kind = match k {
                ChannelKind::Public => "Public",
                ChannelKind::Hashtag => "Hashtag",
                ChannelKind::Private => "Private",
            };
            alloc::format!("{kind} channel {i}. Everyone on it can read this.")
        }
        _ => String::from("Direct message"),
    };
    let font = Face::Small.font();
    let mut v = Vec::new();
    text::wrap(&font, &s, VALUE_W, &mut |r| v.push(String::from(&s[r])));
    v
}

fn fail_text(e: SendError) -> &'static str {
    match e {
        SendError::Busy => "Not sent. The radio is busy.",
        _ => "Not sent. Try again later.",
    }
}

impl Prompt {
    /// The page for `d`, which `app` wants to send; opened at `now`.
    pub fn new(app: &str, d: SendDraft, now: u32) -> Self {
        let lines = wrap_lines(&d.text)
            .into_iter()
            .map(|r| String::from(&d.text[r]))
            .collect();
        let key = match d.to.conv {
            ConvId::Dm(_) => key_lines(&d.to.bind),
            ConvId::Channel(_) => Vec::new(),
        };
        Self {
            title: title_for(app),
            name: shown(&d.to.name),
            key,
            via: via_lines(&d.to),
            lines,
            draft: d,
            tables: None,
            phase: Phase::Asking,
            gate: Gate::new(now),
            seen: false,
            shown_ready: false,
            opened: now,
            sel: 0,
            finger: None,
        }
    }

    /// The draft the page is about.
    pub fn draft(&self) -> &SendDraft {
        &self.draft
    }

    /// The title in the bar.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The recipient's name as the page shows it.
    pub fn recipient(&self) -> &str {
        &self.name
    }

    /// The lines of the key in hex (none for a channel).
    pub fn key_text(&self) -> &[String] {
        &self.key
    }

    /// The lines of the `Via` row.
    pub fn via(&self) -> &[String] {
        &self.via
    }

    /// The lines of the message, as the page breaks them.
    pub fn text_lines(&self) -> &[String] {
        &self.lines
    }

    /// The line that replaces the buttons while the page waits or shows the result.
    pub fn status_text(&self) -> Option<&str> {
        match &self.phase {
            Phase::Result { text, .. } => Some(text),
            Phase::Waiting { .. } => Some("Sending..."),
            _ => None,
        }
    }

    /// The lit button: 0 is Cancel, 1 is Send.
    pub fn sel(&self) -> usize {
        self.sel
    }

    /// Whether the owner is still asked.
    pub fn asking(&self) -> bool {
        self.phase == Phase::Asking
    }

    /// The page was painted on the lit panel at `now`: from here the page counts as lit.
    pub fn seen(&mut self, now: u32) {
        if !self.seen {
            self.seen = true;
            self.gate.relight(now);
        }
    }

    /// Whether [`Prompt::seen`] was called since the page opened or woke.
    pub fn was_seen(&self) -> bool {
        self.seen
    }

    /// The screen went dark: the page counts as new when it is seen again, whatever lights the
    /// screen, and Cancel is lit again.
    pub fn dark(&mut self) {
        self.seen = false;
        self.finger = None;
        self.sel = 0;
    }

    /// The screen was dark and is lit again at `now`: the page counts as new, once it is seen.
    pub fn woke(&mut self, now: u32) {
        self.seen = false;
        self.finger = None;
        self.gate.note(now);
    }

    /// Whether input counts at `now`.
    pub fn ready(&self, now: u32) -> bool {
        self.seen && self.gate.ready(now)
    }

    /// Input came at an unknown time before `now`, so it cannot count: the quiet time starts anew.
    pub fn ignore(&mut self, now: u32) {
        self.finger = None;
        self.gate.note(now);
    }

    /// When the page needs the loop's attention next, if the loop has nothing else to do.
    pub fn deadline(&self, now: u32) -> Option<u32> {
        let sooner = |a: u32, b: u32| {
            if a.wrapping_sub(now) <= b.wrapping_sub(now) {
                a
            } else {
                b
            }
        };
        match &self.phase {
            Phase::Asking => {
                let end = self.opened.wrapping_add(PROMPT_MS);
                if self.seen && !self.gate.ready(now) {
                    Some(sooner(end, self.gate.open_at()))
                } else {
                    Some(end)
                }
            }
            Phase::Waiting { since, .. } => Some(since.wrapping_add(WAIT_MS)),
            Phase::Result { until, .. } => Some(*until),
            Phase::Done(_) => Some(now),
        }
    }

    /// One input that is not a touch. Returns whether the page needs repainting.
    pub fn input(&mut self, ev: InputEvent, node: &mut dyn UiNode, now: u32) -> bool {
        if self.phase != Phase::Asking {
            return false;
        }
        match ev {
            InputEvent::Touch { x, y, phase } => self.touch(x, y, phase, node, now),
            InputEvent::Key(_) | InputEvent::Ball { .. } | InputEvent::Click => {
                let ready = self.ready(now);
                self.gate.note(now);
                if !ready {
                    return false;
                }
                match ev {
                    InputEvent::Ball { dx, .. } if dx != 0 => {
                        let was = self.sel;
                        self.sel = usize::from(dx > 0);
                        was != self.sel
                    }
                    InputEvent::Key(Key::Enter) | InputEvent::Click => {
                        self.press(self.sel, node, now);
                        true
                    }
                    InputEvent::Key(Key::Backspace) => {
                        self.press(0, node, now);
                        true
                    }
                    _ => false,
                }
            }
        }
    }

    fn touch(
        &mut self,
        x: u16,
        y: u16,
        phase: TouchPhase,
        node: &mut dyn UiNode,
        now: u32,
    ) -> bool {
        let on = |i: usize| contains(button_rect(i), x, y);
        let hit = (0..2).find(|&i| on(i));
        match phase {
            TouchPhase::Down => {
                let ready = self.ready(now);
                self.gate.note(now);
                self.finger = match hit {
                    Some(button) if ready => Some(Finger { button, since: now }),
                    _ => None,
                };
                false
            }
            TouchPhase::Move => {
                self.gate.note(now);
                if self.finger.is_some_and(|f| hit != Some(f.button)) {
                    self.finger = None;
                }
                false
            }
            TouchPhase::Up => {
                self.gate.note(now);
                let f = self.finger.take();
                match (f, hit) {
                    (Some(f), Some(b)) if f.button == b && now.wrapping_sub(f.since) <= TAP_MS => {
                        self.sel = b;
                        self.press(b, node, now);
                        true
                    }
                    _ => false,
                }
            }
        }
    }

    /// The owner pressed a button.
    fn press(&mut self, button: usize, node: &mut dyn UiNode, now: u32) {
        if button == 0 {
            self.phase = Phase::Done(PromptEnd::Cancelled);
            return;
        }
        self.send(node, now);
    }

    /// Sends what the owner confirmed, if it is still what the owner saw.
    fn send(&mut self, node: &mut dyn UiNode, now: u32) {
        // Whatever the revisions say.
        if !self.draft.still_true(node) {
            self.result(
                "Not sent. The contact list changed.",
                PromptEnd::Changed,
                now,
            );
            return;
        }
        if self.draft.text.len() > node.max_text_bytes(self.draft.to.conv) {
            self.result(
                "Not sent. The text no longer fits.",
                PromptEnd::Changed,
                now,
            );
            return;
        }
        match node.send_bound(&self.draft.to, &self.draft.text) {
            Ok(id) => self.phase = Phase::Waiting { id, since: now },
            Err(e) => self.result(fail_text(e), PromptEnd::Failed, now),
        }
    }

    /// Whether the tables may have changed since they last said what the page shows, and do not say that
    /// any more. The contacts and channels have revisions for that.
    fn tables_changed(&mut self, node: &dyn UiNode) -> bool {
        let r = node.revisions();
        let now = Some((r.contacts, r.channels));
        if self.tables == now {
            return false;
        }
        self.tables = now;
        !self.draft.still_true(node)
    }

    fn result(&mut self, text: &str, end: PromptEnd, now: u32) {
        self.phase = Phase::Result {
            text: String::from(text),
            end,
            until: now.wrapping_add(RESULT_MS),
        };
    }

    /// Moves the page on with time and with the node. Returns how the page ended, once.
    /// `changed` tells whether it needs repainting.
    pub fn poll(&mut self, node: &dyn UiNode, now: u32, changed: &mut bool) -> Option<PromptEnd> {
        match self.phase.clone() {
            Phase::Asking => {
                if now.wrapping_sub(self.opened) >= PROMPT_MS {
                    self.phase = Phase::Done(PromptEnd::TimedOut);
                } else if self.tables_changed(node) {
                    self.result(
                        "Not sent. The contact list changed.",
                        PromptEnd::Changed,
                        now,
                    );
                    *changed = true;
                } else if self.ready(now) != self.shown_ready {
                    *changed = true;
                }
                self.take_done()
            }
            Phase::Waiting { id, since } => {
                let delivery = node.message(id).map(|m| m.delivery);
                match delivery {
                    Some(Some(crate::model::Delivery::Sending)) => {
                        if now.wrapping_sub(since) >= WAIT_MS {
                            self.result("Waiting to be sent.", PromptEnd::Sent, now);
                            *changed = true;
                        }
                    }
                    Some(Some(crate::model::Delivery::Failed)) | None | Some(None) => {
                        self.result("Not sent. Try again later.", PromptEnd::Failed, now);
                        *changed = true;
                    }
                    Some(Some(_)) => {
                        let t = alloc::format!("Sent to {}.", self.name);
                        self.result(&t, PromptEnd::Sent, now);
                        *changed = true;
                    }
                }
                None
            }
            Phase::Result { end, until, .. } => {
                if now.wrapping_sub(until) < u32::MAX / 2 {
                    self.phase = Phase::Done(end);
                }
                self.take_done()
            }
            Phase::Done(_) => self.take_done(),
        }
    }

    fn take_done(&mut self) -> Option<PromptEnd> {
        match self.phase {
            Phase::Done(end) => Some(end),
            _ => None,
        }
    }

    /// The painted state of the buttons, for the repaint check.
    pub fn mark_painted(&mut self, now: u32) {
        self.shown_ready = self.ready(now);
    }
}

fn contains(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h
}

// ---- painting ----------------------------------------------------------------------------------------

/// The top of the text of the message, and the height it takes, for a draft with these rows.
fn rows_height(p: &Prompt) -> i32 {
    let h = |f: Face| i32::from(f.font().line_height());
    let mut y = h(Face::Body);
    if p.draft.twin {
        y += h(Face::Small);
    }
    y += h(Face::Mono) * p.key.len() as i32;
    y += h(Face::Small) * p.via.len() as i32;
    y + 3
}

/// The height all of the page needs above the buttons, for the tests.
pub fn needed_height(p: &Prompt) -> i32 {
    rows_height(p) + i32::from(Face::Body.font().line_height()) * p.lines.len() as i32
}

/// The room above the buttons.
pub const ROOM: i32 = BTN_Y as i32 - CONTENT.y as i32;

impl Prompt {
    /// Paints the page, under the status bar.
    pub fn paint(&self, p: &mut Paint<'_, '_>, now: u32) {
        let ready = self.ready(now);
        let wait = self.phase != Phase::Asking;
        p.cell(
            HEADER,
            |h| {
                h.str(&self.title);
            },
            |c| {
                c.fill_rect(HEADER, theme::SURFACE);
                let (y, h) = (i32::from(HEADER.y), i32::from(HEADER.h));
                widgets::label(c, Face::BodyBold, X, y, h, 304, &self.title, TEXT);
            },
        );
        let area = Rect::new(0, CONTENT.y, 320, BTN_Y - CONTENT.y);
        p.cell(
            area,
            |h| {
                h.str(&self.name)
                    .str(&self.draft.text)
                    .bool(self.draft.twin)
                    .bytes(&self.draft.to.bind)
                    .u8(match self.draft.to.conv {
                        ConvId::Dm(_) => 0,
                        ConvId::Channel(i) => 1 + i,
                    });
            },
            |c| self.paint_rows(c, area),
        );
        let status = match &self.phase {
            Phase::Result { text, .. } => Some(text.as_str()),
            Phase::Waiting { .. } => Some("Sending..."),
            Phase::Done(_) => Some(""),
            Phase::Asking => None,
        };
        let bar = Rect::new(0, BTN_Y - 2, 320, 2 + BTN_H + 2);
        if let Some(text) = status {
            p.cell(
                bar,
                |h| {
                    h.str(text).u8(1);
                },
                |c| {
                    c.fill_rect(bar, BG);
                    let r = Rect::new(8, BTN_Y, 304, BTN_H);
                    let bad = matches!(
                        &self.phase,
                        Phase::Result {
                            end: PromptEnd::Failed | PromptEnd::Changed,
                            ..
                        }
                    );
                    c.fill_rect(r, theme::SURFACE);
                    widgets::label_center(c, Face::Body, r, text, if bad { ERROR } else { TEXT });
                },
            );
        } else {
            for (i, label) in ["Cancel", "Send"].iter().enumerate() {
                let r = button_rect(i);
                let lit = self.sel == i;
                p.cell(
                    r,
                    |h| {
                        h.str(label).bool(lit).bool(ready);
                    },
                    |c| {
                        // Until input counts, the buttons look asleep.
                        if ready {
                            widgets::button(c, r, label, lit, true, theme::APPS);
                        } else {
                            // The lit one stays marked, so that the owner sees what was chosen.
                            c.fill_rect(r, if lit { FOCUS } else { theme::SURFACE });
                            widgets::outline(c, r, FOCUS);
                            widgets::label_center(c, Face::Body, r, label, DIM);
                        }
                    },
                );
            }
            p.cell(
                bar,
                |h| {
                    h.u8(0xA4);
                },
                |c| {
                    c.fill_rect(Rect::new(0, bar.y, 320, 2), BG);
                    c.fill_rect(Rect::new(156, BTN_Y, 8, BTN_H), BG);
                    c.fill_rect(Rect::new(0, BTN_Y, 8, BTN_H), BG);
                    c.fill_rect(Rect::new(312, BTN_Y, 8, BTN_H), BG);
                    c.fill_rect(Rect::new(0, BTN_Y + BTN_H, 320, 2), BG);
                },
            );
        }
        let hint = if wait {
            ""
        } else {
            "Left/Right choose   Enter act   Bksp cancel"
        };
        p.cell(
            HINT,
            |h| {
                h.str(hint);
            },
            |c| {
                c.fill_rect(HINT, theme::SURFACE);
                let (y, h) = (i32::from(HINT.y), i32::from(HINT.h));
                widgets::label(c, Face::Small, X, y, h, 304, hint, TEXT2);
            },
        );
    }

    fn paint_rows(&self, c: &mut crate::canvas::Canvas<'_>, area: Rect) {
        c.fill_rect(area, BG);
        let lh = |f: Face| i32::from(f.font().line_height());
        let mut y = i32::from(area.y);
        let row = |c: &mut crate::canvas::Canvas<'_>,
                   y: i32,
                   label: &str,
                   face: Face,
                   s: &str,
                   color: Rgb565| {
            widgets::label(c, Face::Small, X, y, lh(face), 40, label, TEXT2);
            widgets::label(c, face, VALUE_X, y, lh(face), VALUE_W as i32, s, color);
        };
        row(c, y, "To", Face::Body, &self.name, TEXT);
        y += lh(Face::Body);
        if self.draft.twin {
            widgets::label(
                c,
                Face::Small,
                VALUE_X,
                y,
                lh(Face::Small),
                VALUE_W as i32,
                "Another contact or channel has this name.",
                CONTACTS,
            );
            y += lh(Face::Small);
        }
        for (i, k) in self.key.iter().enumerate() {
            let label = if i == 0 { "Key" } else { "" };
            row(c, y, label, Face::Mono, k, TEXT);
            y += lh(Face::Mono);
        }
        for (i, v) in self.via.iter().enumerate() {
            let label = if i == 0 { "Via" } else { "" };
            row(c, y, label, Face::Small, v, TEXT2);
            y += lh(Face::Small);
        }
        c.fill_rect(Rect::new(0, y as u16 + 1, 320, 1), FOCUS);
        y += 3;
        for l in &self.lines {
            widgets::label(c, Face::Body, X, y, lh(Face::Body), TEXT_W as i32, l, TEXT);
            y += lh(Face::Body);
        }
    }
}
