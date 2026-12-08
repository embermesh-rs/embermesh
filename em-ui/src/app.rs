//! [`Ui`]: the retained UI the firmware and the simulator drive.
//!
//! The firmware calls [`Ui::sync`] when the node says something changed, [`Ui::input`] for every
//! key or trackball event and [`Ui::tick`] at [`Ui::next_deadline`]; then it renders
//! [`Ui::take_dirty`] through [`crate::StripPlan`] with [`Ui::draw`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;

use crate::canvas::Canvas;
use crate::dirty::DirtyList;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::model::{
    AdvertKind, ChannelKind, ContactSummary, ConvId, Message, Name, NodeEvent, NodeStatus,
    Revisions, SendError, UiNode,
};
use crate::paint::{self, Cell, Paint};
use crate::screens::chat::{self, Chat, Focus};
use crate::screens::home;
use crate::screens::info::{self, InfoRow};
use crate::screens::lists::{self, ListState};
use crate::screens::overlay::{self, Action, Sheet, TOAST_MS, Toast};
use crate::text::{self, Face};
use crate::theme::{self, BG, DIM, ERROR, HINT, STATUS, SURFACE, TAB_W, TABS, TEXT, TEXT2};
use crate::widgets;

/// Idle time before the backlight goes off.
pub const SCREEN_TIMEOUT_MS: u32 = 60_000;
/// How long the PIN stays visible after Enter.
pub const PIN_REVEAL_MS: u32 = 10_000;
/// Longest filter text.
const FILTER_MAX: usize = 24;

/// The five top-level screens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    /// Node name, radio, shortcuts, advert.
    Home,
    /// Conversations.
    Chats,
    /// Known nodes.
    Contacts,
    /// Channels.
    Channels,
    /// Read-only facts.
    Info,
}

impl Tab {
    pub(crate) const ALL: [Tab; 5] = [
        Tab::Home,
        Tab::Chats,
        Tab::Contacts,
        Tab::Channels,
        Tab::Info,
    ];

    /// Position in the tab strip.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Index into the three list states (Chats, Contacts, Channels).
    pub fn list_index(self) -> usize {
        match self {
            Tab::Contacts => 1,
            Tab::Channels => 2,
            _ => 0,
        }
    }

    /// Section colour.
    pub fn accent(self) -> Rgb565 {
        widgets::accent_of(self.index())
    }

    fn label(self) -> &'static str {
        match self {
            Tab::Home => "Home",
            Tab::Chats => "Chats",
            Tab::Contacts => "Contacts",
            Tab::Channels => "Channels",
            Tab::Info => "Info",
        }
    }

    fn step(self, d: isize) -> Tab {
        Tab::ALL[(self.index() as isize + d).rem_euclid(5) as usize]
    }

    fn is_list(self) -> bool {
        matches!(self, Tab::Chats | Tab::Contacts | Tab::Channels)
    }
}

pub mod touch;

/// The user interface state.
pub struct Ui {
    pub(crate) now_ms: u32,
    clock: Option<(u32, u32)>,
    last_input_ms: u32,
    screen_on: bool,
    pub(crate) status: Option<NodeStatus>,
    pub(crate) status_at_ms: u32,
    pub(crate) convs: Vec<crate::model::ConvSummary>,
    pub(crate) contacts: Vec<ContactSummary>,
    pub(crate) contacts_at_ms: u32,
    pub(crate) channels: Vec<crate::model::ChannelSummary>,
    pub(crate) loaded: bool,
    revs: Option<Revisions>,
    tab: Tab,
    pub(crate) home_sel: usize,
    pub(crate) lists: [ListState; 3],
    pub(crate) info_rows: Vec<InfoRow>,
    pub(crate) info_top: usize,
    reveal_until: Option<u32>,
    chat: Option<Chat>,
    sheet: Option<Sheet>,
    toast: Option<Toast>,
    gesture: Option<touch::Gesture>,
    last_key_ms: Option<u32>,
    cells: Vec<Cell>,
    dirty: DirtyList,
    force_full: bool,
    started: bool,
}

impl Default for Ui {
    fn default() -> Self {
        Self::new()
    }
}

fn send_error_text(e: SendError) -> &'static str {
    match e {
        SendError::NotFound => "Contact not found.",
        SendError::Empty => "Nothing to send.",
        SendError::TooLong => "Message too long.",
        SendError::TableFull => "Node table is full.",
        SendError::TxOff => "Radio TX is off.",
        SendError::Busy => "Busy. Try again.",
    }
}

/// Reads a node list into a vector whose capacity is reserved before the callbacks run, so the
/// closures (which run under the node's lock) only write into reserved space. If the list turns
/// out longer than the reservation, nothing is reallocated under the lock: the extra items are
/// counted, and the read is repeated with enough room.
fn collect_all<T: Clone>(hint: usize, mut run: impl FnMut(&mut dyn FnMut(&T))) -> Vec<T> {
    let mut cap = hint + hint / 4 + 8;
    loop {
        let mut v: Vec<T> = Vec::with_capacity(cap);
        let mut extra = 0usize;
        run(&mut |x: &T| {
            if v.len() < cap {
                v.push(x.clone());
            } else {
                extra += 1;
            }
        });
        if extra == 0 {
            return v;
        }
        cap = cap + extra + cap / 4;
    }
}

fn deadline_passed(now: u32, d: u32) -> bool {
    (now.wrapping_sub(d) as i32) >= 0
}

impl Ui {
    /// A UI that has read nothing yet: it shows loading placeholders until the first [`Ui::sync`].
    pub fn new() -> Self {
        let mut ui = Ui {
            now_ms: 0,
            clock: None,
            last_input_ms: 0,
            screen_on: true,
            status: None,
            status_at_ms: 0,
            convs: Vec::new(),
            contacts: Vec::new(),
            contacts_at_ms: 0,
            channels: Vec::new(),
            loaded: false,
            revs: None,
            tab: Tab::Home,
            home_sel: 0,
            lists: Default::default(),
            info_rows: Vec::new(),
            info_top: 0,
            reveal_until: None,
            chat: None,
            sheet: None,
            toast: None,
            gesture: None,
            last_key_ms: None,
            cells: Vec::new(),
            dirty: DirtyList::full(),
            force_full: true,
            started: false,
        };
        ui.refresh();
        ui
    }

    // ---- public API -------------------------------------------------------------------------

    /// Re-reads the areas whose revision moved, drains node events and marks dirty rectangles.
    pub fn sync(&mut self, node: &mut dyn UiNode, now_ms: u32) {
        self.set_now(now_ms);
        // Settle the idle timeout first, so a message arriving after it is not read on a dark screen.
        self.expire();
        let revs = node.revisions();
        let old = self.revs;
        let changed = |f: fn(&Revisions) -> u32| old.is_none_or(|o| f(&o) != f(&revs));
        if changed(|r| r.status) {
            self.reload_status(node);
        }
        if changed(|r| r.convs) {
            self.reload_convs(node);
        }
        if changed(|r| r.contacts) {
            self.reload_contacts(node);
        }
        if changed(|r| r.channels) {
            self.reload_channels(node);
        }
        // Message history is re-read only when the open conversation itself changed (its summary
        // in `reload_convs`, or a NewMessage / Delivery event for it): the messages revision is
        // global, so other conversations' traffic must not reload the open one.
        self.revs = Some(revs);
        self.loaded = true;
        while let Some(ev) = node.take_event() {
            self.on_event(node, ev);
        }
        self.expire();
        self.refresh();
    }

    /// Handles one key, trackball, click or touch event.
    pub fn input(&mut self, ev: InputEvent, node: &mut dyn UiNode, now_ms: u32) {
        self.set_now(now_ms);
        self.expire();
        if let InputEvent::Touch { x, y, phase } = ev {
            self.touch_input(x, y, phase, node);
            self.refresh();
            return;
        }
        // A key or trackball event cancels a gesture and starts the palm lockout.
        self.last_key_ms = Some(now_ms);
        self.gesture = None;
        if !self.screen_on {
            self.wake(node);
            self.refresh();
            return;
        }
        self.last_input_ms = now_ms;
        self.dispatch(ev, node);
        self.refresh();
    }

    /// Turns the screen back on after the idle timeout; the waking input is otherwise swallowed.
    fn wake(&mut self, node: &mut dyn UiNode) {
        self.screen_on = true;
        self.last_input_ms = self.now_ms;
        self.force_full = true;
        // Messages that arrived while dark stay unread; the reader is looking now.
        if let Some(chat) = self.chat.as_mut()
            && chat.pinned()
            && chat.new_count > 0
        {
            chat.new_count = 0;
            node.mark_read(chat.conv);
        }
    }

    /// Runs time-based changes: toast expiry, PIN hiding, the minute clock, the screen timeout.
    pub fn tick(&mut self, _node: &mut dyn UiNode, now_ms: u32) {
        self.set_now(now_ms);
        self.expire();
        self.refresh();
    }

    /// The next absolute time (ms) at which [`Ui::tick`] has something to do: toast end, the
    /// minute clock, PIN hide or the screen timeout.
    pub fn next_deadline(&self) -> Option<u32> {
        let now = self.now_ms;
        let mut best: Option<u32> = None;
        let mut offer = |d: u32| {
            if best.is_none_or(|b| d.wrapping_sub(now) < b.wrapping_sub(now)) {
                best = Some(d);
            }
        };
        if let Some(t) = &self.toast {
            offer(t.until_ms);
        }
        if let Some(r) = self.reveal_until {
            offer(r);
        }
        if self.screen_on {
            offer(self.last_input_ms.wrapping_add(SCREEN_TIMEOUT_MS));
            if let Some((unix, at)) = self.clock {
                let t = unix as u64 * 1000 + now.wrapping_sub(at) as u64;
                let next = (t / 60_000 + 1) * 60_000;
                offer(now.wrapping_add((next - t) as u32));
            }
        }
        best
    }

    /// Takes the rectangles that need repainting.
    pub fn take_dirty(&mut self) -> DirtyList {
        core::mem::take(&mut self.dirty)
    }

    /// Draws what intersects `canvas.area()` from cached state. Pure: never touches the node.
    pub fn draw(&self, canvas: &mut Canvas<'_>) {
        self.paint(&mut Paint::Draw(canvas));
    }

    /// False once the idle timeout has passed: the backlight should be off.
    pub fn screen_on(&self) -> bool {
        self.screen_on
    }

    /// The selected top-level screen.
    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// The conversation open in the chat view, if any.
    pub fn open_conversation(&self) -> Option<ConvId> {
        self.chat.as_ref().map(|c| c.conv)
    }

    /// True while a sheet is open.
    pub fn sheet_open(&self) -> bool {
        self.sheet.is_some()
    }

    /// True while a toast is showing.
    pub fn toast_open(&self) -> bool {
        self.toast.is_some()
    }

    /// Test hook: the open chat.
    #[cfg(test)]
    pub(crate) fn chat_ref(&self) -> Option<&Chat> {
        self.chat.as_ref()
    }

    /// Test hook: the open chat, mutably.
    #[cfg(test)]
    pub(crate) fn chat_mut(&mut self) -> Option<&mut Chat> {
        self.chat.as_mut()
    }

    /// Test hook: the open sheet.
    #[cfg(test)]
    pub(crate) fn sheet_ref(&self) -> Option<&Sheet> {
        self.sheet.as_ref()
    }

    /// Test hook: messages loaded in the open chat and its scroll offset.
    #[cfg(test)]
    pub(crate) fn chat_state(&self) -> Option<(usize, usize)> {
        self.chat.as_ref().map(|c| (c.msgs.len(), c.scroll))
    }

    // ---- time ---------------------------------------------------------------------------------

    fn set_now(&mut self, now_ms: u32) {
        if !self.started {
            // The idle timeout counts from the first call, not from boot time zero.
            self.started = true;
            self.last_input_ms = now_ms;
        }
        self.now_ms = now_ms;
    }

    /// The wall clock now, unix seconds, when the node has one.
    pub(crate) fn now_unix(&self) -> Option<u32> {
        self.clock
            .map(|(t, at)| t.saturating_add(self.now_ms.wrapping_sub(at) / 1000))
    }

    fn expire(&mut self) {
        let now = self.now_ms;
        if self
            .toast
            .as_ref()
            .is_some_and(|t| deadline_passed(now, t.until_ms))
        {
            self.toast = None;
        }
        if self.reveal_until.is_some_and(|r| deadline_passed(now, r)) {
            self.reveal_until = None;
            self.rebuild_info();
        }
        if self.screen_on
            && deadline_passed(now, self.last_input_ms.wrapping_add(SCREEN_TIMEOUT_MS))
        {
            self.screen_on = false;
        }
    }

    // ---- reading the node ---------------------------------------------------------------------

    fn reload_status(&mut self, node: &dyn UiNode) {
        let s = node.status();
        self.clock = s.clock.map(|t| (t, self.now_ms));
        self.status_at_ms = self.now_ms;
        let advert = home::advert_available(&s);
        self.status = Some(s);
        if !advert {
            self.home_sel = self.home_sel.min(1);
        }
        self.rebuild_info();
    }

    fn reload_convs(&mut self, node: &dyn UiNode) {
        let old_unread = self.open_summary_sig();
        self.convs = collect_all(self.convs.len(), |f| node.for_each_conversation(f));
        if self.open_summary_sig() != old_unread {
            // The open conversation got traffic: re-read its messages (keeps the loaded depth).
            self.reload_chat(node);
        }
        self.rebuild_visible(Tab::Chats);
        self.update_chat_meta();
    }

    fn reload_contacts(&mut self, node: &dyn UiNode) {
        let hint = self.contacts.len().max(
            self.status
                .as_ref()
                .map_or(0, |s| s.contacts_known as usize),
        );
        self.contacts = collect_all(hint, |f| node.for_each_contact(f));
        self.contacts_at_ms = self.now_ms;
        self.rebuild_visible(Tab::Contacts);
        self.update_chat_meta();
    }

    fn reload_channels(&mut self, node: &dyn UiNode) {
        self.channels = collect_all(self.channels.len(), |f| node.for_each_channel(f));
        self.rebuild_visible(Tab::Channels);
        self.update_chat_meta();
    }

    /// Identity of the open conversation's summary line, to notice traffic in it.
    fn open_summary_sig(&self) -> Option<(u32, heapless::String<48>)> {
        let conv = self.chat.as_ref()?.conv;
        let c = self.convs.iter().find(|c| c.id == conv)?;
        Some((c.last_time, c.preview.clone()))
    }

    fn reload_chat(&mut self, node: &dyn UiNode) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        // Keep the loaded depth so scrolled-back history is not dropped. `want` is also the most
        // the node can hand over, so the closure never grows the vector under the node's lock.
        let want = chat.msgs.len().clamp(chat::PAGE, chat::MAX_LOADED);
        let mut v = Vec::with_capacity(want);
        let got = node.messages(chat.conv, None, want, &mut |m| v.push(m.clone()));
        chat.exhausted = got < want;
        chat.set_messages(v);
        chat.max_text = node.max_text_bytes(chat.conv);
    }

    fn rebuild_visible(&mut self, tab: Tab) {
        let ls = &mut self.lists[tab.list_index()];
        let filter = ls.filter.as_str();
        let mut v: Vec<u16> = Vec::new();
        let mut push = |i: usize, name: &str| {
            if lists::matches(name, filter) {
                v.push(i.min(u16::MAX as usize) as u16);
            }
        };
        match tab {
            Tab::Chats => self
                .convs
                .iter()
                .enumerate()
                .for_each(|(i, c)| push(i, &c.name)),
            Tab::Contacts => self
                .contacts
                .iter()
                .enumerate()
                .for_each(|(i, c)| push(i, &c.name)),
            Tab::Channels => self
                .channels
                .iter()
                .enumerate()
                .for_each(|(i, c)| push(i, &c.name)),
            _ => {}
        }
        ls.visible = v;
        ls.clamp();
    }

    fn rebuild_info(&mut self) {
        // Overwrite a PIN that was shown before the rows are replaced.
        info::wipe_pin(&mut self.info_rows);
        if let Some(s) = &self.status {
            self.info_rows = info::build(s, self.reveal_until.is_some());
        }
        self.info_top = self
            .info_top
            .min(self.info_rows.len().saturating_sub(info::VISIBLE));
    }

    /// Route / kind text in the chat header.
    fn update_chat_meta(&mut self) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        let label = match chat.conv {
            ConvId::Dm(p) => self
                .contacts
                .iter()
                .find(|c| c.prefix == p)
                .map(|c| match c.path {
                    crate::model::PathInfo::Direct => fmt!(24, "Direct"),
                    crate::model::PathInfo::Hops(1) => fmt!(24, "1 hop"),
                    crate::model::PathInfo::Hops(n) => fmt!(24, "{n} hops"),
                    crate::model::PathInfo::Unknown => fmt!(24, "No path"),
                }),
            ConvId::Channel(i) => self
                .channels
                .iter()
                .find(|c| c.idx == i)
                .map(|c| match c.kind {
                    ChannelKind::Public => fmt!(24, "Public"),
                    ChannelKind::Hashtag => fmt!(24, "Hashtag"),
                    ChannelKind::Private => fmt!(24, "Private"),
                }),
        };
        chat.route = label.unwrap_or_default();
    }

    // ---- events ---------------------------------------------------------------------------------

    fn on_event(&mut self, node: &mut dyn UiNode, ev: NodeEvent) {
        match ev {
            NodeEvent::NewMessage { conv, id } => self.on_new_message(node, conv, id),
            NodeEvent::Delivery { id, .. } => {
                if self
                    .chat
                    .as_ref()
                    .is_some_and(|c| c.msgs.iter().any(|m| m.id == id))
                {
                    self.reload_chat(node);
                }
            }
            NodeEvent::AdvertDone(Ok(())) => self.show_toast(None, "Advert sent", "", false),
            NodeEvent::AdvertDone(Err(e)) => {
                let why = match e {
                    SendError::TxOff => "Radio TX is off.",
                    _ => "Radio busy. Try again.",
                };
                self.show_toast(None, "Advert failed", why, true);
            }
            NodeEvent::BleChanged => self.reload_status(node),
        }
    }

    fn on_new_message(&mut self, node: &mut dyn UiNode, conv: ConvId, id: crate::model::MsgId) {
        if self.chat.as_ref().is_some_and(|c| c.conv == conv) {
            self.reload_chat(node);
            if let Some(chat) = self.chat.as_mut() {
                if chat.pinned() && self.screen_on {
                    node.mark_read(conv);
                } else {
                    chat.new_count = chat.new_count.saturating_add(1);
                }
            }
            return;
        }
        if self.sheet.is_some() {
            return;
        }
        let Some(m) = node.message(id) else {
            return;
        };
        if m.outgoing {
            return;
        }
        let conv_name = self.conv_name(conv);
        let (title, text) = match conv {
            ConvId::Dm(_) => (
                if m.sender.is_empty() {
                    conv_name
                } else {
                    m.sender.clone()
                },
                fmt!(48, "{}", m.text),
            ),
            ConvId::Channel(_) => (
                conv_name,
                if m.sender.is_empty() {
                    fmt!(48, "{}", m.text)
                } else {
                    fmt!(48, "{}: {}", m.sender, m.text)
                },
            ),
        };
        self.show_toast(Some(conv), title.as_str(), text.as_str(), false);
    }

    fn show_toast(&mut self, conv: Option<ConvId>, title: &str, text: &str, error: bool) {
        let mut t = Name::new();
        for ch in title.chars() {
            if t.push(ch).is_err() {
                break;
            }
        }
        let mut body = heapless::String::<48>::new();
        for ch in text.chars() {
            if body.push(ch).is_err() {
                break;
            }
        }
        self.toast = Some(Toast {
            conv,
            title: t,
            text: body,
            error,
            until_ms: self.now_ms.wrapping_add(TOAST_MS),
        });
    }

    fn conv_name(&self, conv: ConvId) -> Name {
        let found = match conv {
            ConvId::Dm(p) => self
                .convs
                .iter()
                .find(|c| c.id == conv)
                .map(|c| c.name.clone())
                .or_else(|| {
                    self.contacts
                        .iter()
                        .find(|c| c.prefix == p)
                        .map(|c| c.name.clone())
                }),
            ConvId::Channel(i) => self
                .convs
                .iter()
                .find(|c| c.id == conv)
                .map(|c| c.name.clone())
                .or_else(|| {
                    self.channels
                        .iter()
                        .find(|c| c.idx == i)
                        .map(|c| c.name.clone())
                }),
        };
        found.unwrap_or_else(chat::fallback_title)
    }

    // ---- input ----------------------------------------------------------------------------------

    fn dispatch(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        if let Some(t) = &self.toast
            && let Some(conv) = t.conv
        {
            match ev {
                InputEvent::Key(Key::Enter) | InputEvent::Click => {
                    self.toast = None;
                    self.open_chat(conv, node);
                    return;
                }
                InputEvent::Key(Key::Backspace) => {
                    self.toast = None;
                    return;
                }
                InputEvent::Key(_) => self.toast = None,
                InputEvent::Ball { .. } | InputEvent::Touch { .. } => {}
            }
        }
        if self.sheet.is_some() {
            self.sheet_input(ev, node);
        } else if self.chat.is_some() {
            self.chat_input(ev, node);
        } else {
            self.tab_input(ev, node);
        }
    }

    fn sheet_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        match ev {
            InputEvent::Ball { dy, .. } if dy != 0 => {
                if let Some(s) = self.sheet.as_mut() {
                    s.step(dy.signum() as isize);
                }
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => {
                let Some(sheet) = self.sheet.take() else {
                    return;
                };
                match sheet.chosen() {
                    Action::ZeroHop => node.send_advert(AdvertKind::ZeroHop),
                    Action::Flood => node.send_advert(AdvertKind::Flood),
                    Action::Retry => {
                        if let Sheet::Message { msg, .. } = &sheet {
                            match node.retry(msg.id) {
                                Ok(()) => self.reload_chat(node),
                                Err(e) => {
                                    self.show_toast(None, "Retry failed", send_error_text(e), true)
                                }
                            }
                        }
                    }
                    Action::Close => {}
                }
            }
            InputEvent::Key(Key::Backspace) => self.sheet = None,
            _ => {}
        }
    }

    fn set_tab(&mut self, tab: Tab) {
        if tab == self.tab {
            return;
        }
        if self.tab.is_list() && !self.lists[self.tab.list_index()].filter.is_empty() {
            let old = self.tab;
            self.lists[old.list_index()].filter.clear();
            self.rebuild_visible(old);
        }
        self.tab = tab;
    }

    fn tab_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        match ev {
            InputEvent::Ball { dx, dy } => {
                if dx != 0 {
                    self.set_tab(self.tab.step(dx.signum() as isize));
                } else if dy != 0 {
                    self.move_vertical(dy.signum() as isize);
                }
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => self.activate(node),
            InputEvent::Key(Key::Backspace) => {
                if self.tab.is_list() {
                    let li = self.tab.list_index();
                    if self.lists[li].filter.pop().is_some() {
                        let t = self.tab;
                        self.lists[li].sel = 0;
                        self.lists[li].top = 0;
                        self.rebuild_visible(t);
                        return;
                    }
                }
                if self.tab != Tab::Home {
                    self.set_tab(Tab::Home);
                }
            }
            InputEvent::Key(Key::Char(b)) => self.char_input(b),
            InputEvent::Key(Key::Other(_)) | InputEvent::Touch { .. } => {}
        }
    }

    fn char_input(&mut self, b: u8) {
        match b {
            b',' => return self.set_tab(self.tab.step(-1)),
            b'.' => return self.set_tab(self.tab.step(1)),
            _ => {}
        }
        match self.tab {
            Tab::Home => match b.to_ascii_lowercase() {
                b'c' => self.set_tab(Tab::Chats),
                b'o' => self.set_tab(Tab::Contacts),
                b'h' => self.set_tab(Tab::Channels),
                b'i' => self.set_tab(Tab::Info),
                b'a' => self.open_advert_sheet(),
                _ => {}
            },
            Tab::Info => {
                if b == b' ' {
                    let max = self.info_rows.len().saturating_sub(info::VISIBLE);
                    self.info_top = (self.info_top + info::VISIBLE).min(max);
                }
            }
            t => {
                let li = t.list_index();
                if b == b' ' && self.lists[li].filter.is_empty() {
                    self.lists[li].page_down();
                } else if self.lists[li].filter.len() < FILTER_MAX {
                    self.lists[li].filter.push(b as char);
                    self.lists[li].sel = 0;
                    self.lists[li].top = 0;
                    self.rebuild_visible(t);
                }
            }
        }
    }

    fn open_advert_sheet(&mut self) {
        if self.status.as_ref().is_some_and(home::advert_available) {
            self.sheet = Some(Sheet::Advert { sel: 0 });
        }
    }

    fn move_vertical(&mut self, d: isize) {
        match self.tab {
            Tab::Home => {
                let max = if self.status.as_ref().is_some_and(home::advert_available) {
                    home::ITEMS - 1
                } else {
                    1
                };
                self.home_sel = self.home_sel.saturating_add_signed(d).min(max);
            }
            Tab::Info => {
                let max = self.info_rows.len().saturating_sub(info::VISIBLE);
                self.info_top = self.info_top.saturating_add_signed(d).min(max);
            }
            t => self.lists[t.list_index()].step(d),
        }
    }

    fn activate(&mut self, node: &mut dyn UiNode) {
        match self.tab {
            Tab::Home => match self.home_sel {
                0 => self.set_tab(Tab::Chats),
                1 => self.set_tab(Tab::Contacts),
                _ => self.open_advert_sheet(),
            },
            Tab::Info => {
                if self.status.as_ref().is_some_and(info::has_pin) {
                    self.reveal_until = Some(self.now_ms.wrapping_add(PIN_REVEAL_MS));
                    self.rebuild_info();
                }
            }
            t => {
                let Some(di) = self.lists[t.list_index()].selected() else {
                    return;
                };
                match t {
                    Tab::Chats => {
                        if let Some(c) = self.convs.get(di) {
                            let id = c.id;
                            self.open_chat(id, node);
                        }
                    }
                    Tab::Channels => {
                        if let Some(c) = self.channels.get(di) {
                            let id = ConvId::Channel(c.idx);
                            self.open_chat(id, node);
                        }
                    }
                    _ => {
                        if let Some(c) = self.contacts.get(di) {
                            if c.can_chat {
                                let id = ConvId::Dm(c.prefix);
                                self.open_chat(id, node);
                            } else {
                                self.sheet = Some(Sheet::Contact {
                                    contact: Box::new(c.clone()),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    fn open_chat(&mut self, conv: ConvId, node: &mut dyn UiNode) {
        let accent = match conv {
            ConvId::Dm(_) => theme::CHATS,
            ConvId::Channel(_) => theme::CHANNELS,
        };
        let unread = self
            .convs
            .iter()
            .find(|c| c.id == conv)
            .map_or(0, |c| c.unread as usize);
        let mut chat = Chat::new(
            conv,
            self.conv_name(conv),
            accent,
            node.max_text_bytes(conv),
        );
        let mut v = Vec::new();
        let got = node.messages(conv, None, chat::PAGE, &mut |m| v.push(m.clone()));
        chat.exhausted = got < chat::PAGE;
        chat.set_messages(v);
        chat.scroll_to_first_unread(unread);
        self.chat = Some(chat);
        self.update_chat_meta();
        if unread > 0 {
            node.mark_read(conv);
        }
    }

    fn close_chat(&mut self) {
        self.chat = None;
    }

    fn chat_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        match chat.focus {
            Focus::Messages => match ev {
                InputEvent::Ball { dx, dy } => {
                    if dx < 0 {
                        self.close_chat();
                    } else if dy < 0 {
                        if chat.scroll >= chat.max_scroll() && !chat.exhausted {
                            Self::load_older(chat, node);
                        }
                        chat.scroll_by(1);
                    } else if dy > 0 {
                        if chat.pinned() {
                            chat.focus = Focus::Compose;
                        } else {
                            chat.scroll_by(-1);
                            if chat.pinned() {
                                chat.new_count = 0;
                                node.mark_read(chat.conv);
                            }
                        }
                    }
                }
                InputEvent::Click | InputEvent::Key(Key::Enter) => {
                    if let Some(m) = chat.selected() {
                        self.sheet = Some(Sheet::Message {
                            msg: Box::new(m.clone()),
                            sel: 0,
                        });
                    }
                }
                InputEvent::Key(Key::Backspace) => self.close_chat(),
                InputEvent::Key(Key::Char(b)) => {
                    chat.focus = Focus::Compose;
                    chat.insert(b);
                }
                InputEvent::Key(Key::Other(_)) | InputEvent::Touch { .. } => {}
            },
            Focus::Compose => match ev {
                InputEvent::Ball { dx, dy } => {
                    if dx != 0 {
                        chat.move_cursor(dx.signum());
                    } else if dy < 0 {
                        chat.focus = Focus::Messages;
                    }
                }
                InputEvent::Click => {}
                InputEvent::Key(Key::Enter) => self.send(node),
                InputEvent::Key(Key::Backspace) => {
                    if !chat.erase() {
                        self.close_chat();
                    }
                }
                InputEvent::Key(Key::Char(b)) => {
                    chat.insert(b);
                }
                InputEvent::Key(Key::Other(_)) | InputEvent::Touch { .. } => {}
            },
        }
    }

    fn load_older(chat: &mut Chat, node: &dyn UiNode) {
        let Some(oldest) = chat.msgs.first().map(|m| m.id) else {
            chat.exhausted = true;
            return;
        };
        let mut v: Vec<Message> = Vec::new();
        node.messages(chat.conv, Some(oldest), chat::PAGE, &mut |m| {
            v.push(m.clone())
        });
        chat.prepend(v, chat::PAGE);
    }

    fn send(&mut self, node: &mut dyn UiNode) {
        let Some(chat) = self.chat.as_mut() else {
            return;
        };
        if chat.compose.is_empty() || chat.too_long() {
            return;
        }
        let text: String = chat.compose.clone();
        match node.send_text(chat.conv, &text) {
            Ok(_) => {
                chat.compose.clear();
                chat.cursor = 0;
                chat.scroll = 0;
                chat.new_count = 0;
                self.reload_chat(node);
            }
            Err(e) => self.show_toast(None, "Not sent", send_error_text(e), true),
        }
    }

    // ---- painting -------------------------------------------------------------------------------

    fn refresh(&mut self) {
        let mut new = Vec::with_capacity(self.cells.len() + 4);
        self.paint(&mut Paint::Collect(&mut new));
        paint::diff(&self.cells, &new, &mut self.dirty);
        self.cells = new;
        if core::mem::take(&mut self.force_full) {
            self.dirty = DirtyList::full();
        }
    }

    fn paint(&self, p: &mut Paint<'_, '_>) {
        p.cell(
            Rect::SCREEN,
            |h| {
                h.u8(0);
            },
            |c| c.fill_rect(Rect::SCREEN, BG),
        );
        self.paint_status_bar(p);
        if let Some(chat) = &self.chat {
            chat::paint(p, chat);
        } else {
            self.paint_tabs(p);
            match self.tab {
                Tab::Home => home::paint(self, p),
                Tab::Info => info::paint(self, p),
                t => lists::paint(self, p, t),
            }
            self.paint_hint(p);
        }
        if let Some(s) = &self.sheet {
            overlay::paint_sheet(p, s);
        }
        if let Some(t) = &self.toast {
            overlay::paint_toast(p, t);
        }
    }

    fn paint_status_bar(&self, p: &mut Paint<'_, '_>) {
        p.cell(
            STATUS,
            |h| {
                h.u8(0);
            },
            |c| c.fill_rect(STATUS, SURFACE),
        );
        let s = self.status.as_ref();
        let name = s.map(|s| s.name.as_str()).unwrap_or("");
        let r = Rect::new(0, 0, 128, 20);
        p.cell(
            r,
            |h| {
                h.str(name);
            },
            |c| {
                c.fill_rect(r, SURFACE);
                widgets::label(c, Face::BodyBold, 8, 0, 20, 112, name, TEXT);
            },
        );
        let clock = match self.now_unix() {
            Some(t) => format::hhmm(t),
            None => fmt!(8, "--:--"),
        };
        let r = Rect::new(132, 0, 56, 20);
        p.cell(
            r,
            |h| {
                h.str(&clock);
            },
            |c| {
                c.fill_rect(r, SURFACE);
                widgets::label_center(
                    c,
                    Face::Body,
                    r,
                    &clock,
                    if self.now_unix().is_some() { TEXT } else { DIM },
                );
            },
        );
        let ble = s.map(|s| s.ble);
        let ble_state = ble.map_or(0u8, |b| {
            if !b.enabled {
                1
            } else if b.connected {
                3
            } else {
                2
            }
        });
        let r = Rect::new(196, 0, 36, 20);
        p.cell(
            r,
            |h| {
                h.u8(ble_state);
            },
            |c| {
                c.fill_rect(r, SURFACE);
                let col = match ble_state {
                    3 => theme::HOME,
                    2 => TEXT2,
                    _ => DIM,
                };
                widgets::label(c, Face::Small, 200, 0, 20, 32, "BLE", col);
                if ble_state == 1 {
                    // Strike through when Bluetooth is off.
                    c.fill_rect(Rect::new(200, 10, 22, 1), DIM);
                }
            },
        );
        let radio = s.map(|s| s.radio.state);
        let r = Rect::new(236, 0, 22, 20);
        p.cell(
            r,
            |h| {
                h.u8(radio.map_or(9, |s| s as u8));
            },
            |c| {
                c.fill_rect(r, SURFACE);
                let (lit, col) = match radio {
                    Some(crate::model::RadioState::Ok) => (4, TEXT2),
                    Some(crate::model::RadioState::TxOff) => (4, theme::CONTACTS),
                    Some(crate::model::RadioState::Fault) => (1, ERROR),
                    Some(crate::model::RadioState::Starting) => (1, DIM),
                    None => (0, DIM),
                };
                widgets::signal_bars(c, 240, 4, lit, col);
            },
        );
        let batt = s.and_then(|s| s.battery);
        let r = Rect::new(262, 0, 58, 20);
        p.cell(
            r,
            |h| {
                match batt {
                    Some(b) => h.u8(1).u8(b.percent).u8(b.charging.map_or(2, |c| c as u8)),
                    None => h.u8(0),
                };
            },
            |c| {
                c.fill_rect(r, SURFACE);
                match batt {
                    Some(b) => {
                        let fill = if b.charging == Some(true) {
                            theme::CHANNELS
                        } else if b.percent <= 15 {
                            ERROR
                        } else {
                            TEXT
                        };
                        widgets::battery_icon(c, 264, 5, b.percent, fill);
                        let t = fmt!(8, "{}%", b.percent);
                        widgets::label_right(c, Face::Small, 316, 0, 20, 30, &t, TEXT2);
                    }
                    None => widgets::label_right(c, Face::Small, 316, 0, 20, 30, "--", DIM),
                }
            },
        );
    }

    fn paint_tabs(&self, p: &mut Paint<'_, '_>) {
        let chats_badge = self.status.as_ref().map_or(0, |s| s.unread_total);
        let channels_badge: u16 = self
            .channels
            .iter()
            .fold(0u16, |a, c| a.saturating_add(c.unread));
        for tab in Tab::ALL {
            let i = tab.index();
            let active = tab == self.tab;
            let badge = match tab {
                Tab::Chats => chats_badge,
                Tab::Channels => channels_badge,
                _ => 0,
            };
            let r = Rect::new(i as u16 * TAB_W, TABS.y, TAB_W, TABS.h);
            p.cell(
                r,
                |h| {
                    h.bool(active).u16(badge);
                },
                |c| {
                    let accent = tab.accent();
                    c.fill_rect(r, BG);
                    let f = Face::Small.font();
                    let lw = text::width(&f, tab.label()) as i32;
                    let bw = if badge > 0 {
                        widgets::tab_badge_width(badge) + 1
                    } else {
                        0
                    };
                    let total = lw + bw;
                    let x = (r.x as i32 + (TAB_W as i32 - total) / 2).max(r.x as i32 + 1);
                    let base = text::baseline_in(&f, r.y as i32, r.h as i32 - 2);
                    text::draw(
                        c,
                        &f,
                        x,
                        base,
                        tab.label(),
                        if active { TEXT } else { TEXT2 },
                    );
                    if badge > 0 {
                        widgets::tab_badge(c, x + total, r.y as i32, r.h as i32 - 2, badge, accent);
                    }
                    if active {
                        c.fill_rect(Rect::new(r.x, r.y + r.h - 2, r.w, 2), accent);
                    }
                },
            );
        }
    }

    fn hint_text(&self) -> heapless::String<64> {
        if self.sheet.is_some() {
            return fmt!(64, "Up/Down move   Enter choose   Bksp cancel");
        }
        match self.tab {
            Tab::Home => fmt!(64, "A advert  C chats  O contacts  \u{2190} \u{2192} tabs"),
            Tab::Info => fmt!(64, "Enter: show PIN   Up/Down: scroll   Bksp: home"),
            t => {
                let ls = &self.lists[t.list_index()];
                if ls.filter.is_empty() {
                    fmt!(
                        64,
                        "Enter open   Type to filter   Bksp home   \u{2190} \u{2192} tabs"
                    )
                } else {
                    let n = ls.len();
                    fmt!(
                        64,
                        "Filter: {}_    {} {}",
                        ls.filter,
                        n,
                        if n == 1 { "match" } else { "matches" }
                    )
                }
            }
        }
    }

    fn paint_hint(&self, p: &mut Paint<'_, '_>) {
        let hint = self.hint_text();
        let filtering = self.tab.is_list()
            && !self.lists[self.tab.list_index()].filter.is_empty()
            && self.sheet.is_none();
        p.cell(
            HINT,
            |h| {
                h.str(&hint);
            },
            |c| {
                c.fill_rect(HINT, SURFACE);
                let col = if filtering { self.tab.accent() } else { TEXT2 };
                widgets::label(
                    c,
                    Face::Small,
                    8,
                    HINT.y as i32,
                    HINT.h as i32,
                    304,
                    &hint,
                    col,
                );
            },
        );
    }
}
