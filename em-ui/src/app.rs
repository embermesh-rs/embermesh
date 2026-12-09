//! [`Ui`]: the retained COARSE UI the firmware and the simulator drive.
//!
//! The firmware calls [`Ui::sync`] when the node says something changed, [`Ui::input`] for every
//! key, trackball or touch event and [`Ui::tick`] at [`Ui::next_deadline`]; then it renders
//! [`Ui::take_dirty`] through [`crate::StripPlan`] with [`Ui::draw`].
//!
//! Navigation of the COARSE UI:
//! - a boot splash shows from the first frame until the node is ready (at least
//!   [`SPLASH_MIN_MS`], at most [`SPLASH_MAX_MS`]; a key or touch ends it early). Ready means the
//!   node reported its status and the card is not being opened: the boot's card work holds the
//!   shared bus, and Home drawn meanwhile would come up in visible pieces;
//! - Home is a 2 x 3 grid of tiles (Chats, Contacts, Apps / Radio, Storage, Settings) over a
//!   strip of the three newest messages and adverts. The trackball moves in two dimensions over
//!   the tiles and down into the strip; Enter or a click opens; the letters C, O, A, R, S and E
//!   open the tiles. Typing on a strip item starts a quick reply to it; right opens its chat;
//! - each tile opens a full-screen section with a "‹ Home" back target. Trackball left, or
//!   Backspace with nothing to erase, goes one step back; at a section root that is Home;
//! - a chat opens over whatever screen it was opened from and returns there;
//! - on a node that allows it, Settings edits the node name, the radio preset and the TX power:
//!   each change is confirmed on a sheet, then the node applies it as its CLI would, and a change
//!   that waits for a restart offers "Restart now".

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
    NotReadable, PacketInfo, RadioState, Revisions, SendError, SettingsCommand, SettingsError,
    SettingsLimits, SettingsOutcome, StorageCommand, StorageError, StorageJob, StorageState,
    StorageStatus, UiNode,
};
use crate::paint::{self, Cell, Paint};
use crate::screens::chat::{self, Chat, Focus};
use crate::screens::edit::{self, Change, Editor};
use crate::screens::home::{self, QuickReply, StripKind};
use crate::screens::lists::{self, ListState};
use crate::screens::overlay::{self, Action, DialogKind, Sheet, TOAST_MS, Toast};
use crate::screens::passphrase::{self, PassFlow, Stage, Submit};
use crate::screens::radio::{self, RadioView};
use crate::screens::section::{self, Header};
use crate::screens::settings::{self, Editing, Entry, Field, InfoRow};
use crate::screens::splash;
use crate::screens::storage::{self, RowAction, StorageView};
use crate::text::Face;
use crate::theme::{self, BG, DIM, ERROR, HINT, STATUS, SURFACE, TEXT, TEXT2};
use crate::widgets;

/// Idle time before the backlight goes off.
pub const SCREEN_TIMEOUT_MS: u32 = 60_000;
/// How long the PIN stays visible after Enter.
pub const PIN_REVEAL_MS: u32 = 10_000;
/// The boot splash stays at least this long, even when the node is ready at once.
pub const SPLASH_MIN_MS: u32 = 2_000;
/// The boot splash goes after this long, ready or not.
pub const SPLASH_MAX_MS: u32 = 3_000;
/// Width of the battery percentage in the status bar: "100%" in the small face fits (32 px), right
/// of the icon (262..282).
pub const BATT_LABEL_W: i32 = 34;
/// Longest filter text.
const FILTER_MAX: usize = 24;

/// The six sections of the COARSE UI, in tile order: the first letters of their hotkeys spell
/// C-O-A-R-S-E.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    /// Conversations and channels (hotkey C).
    Chats,
    /// Known nodes (hotkey O).
    Contacts,
    /// Apps, a placeholder until the Lua runtime (hotkey A).
    Apps,
    /// Radio settings, adverts and the packet log (hotkey R).
    Radio,
    /// The microSD card store (hotkey S).
    Storage,
    /// Device, radio, Bluetooth and key facts (hotkey E).
    Settings,
}

impl Section {
    /// Every section, in tile order (row by row).
    pub const ALL: [Section; 6] = [
        Section::Chats,
        Section::Contacts,
        Section::Apps,
        Section::Radio,
        Section::Storage,
        Section::Settings,
    ];

    /// Position in the tile grid (0..6, row by row).
    pub fn index(self) -> usize {
        self as usize
    }

    /// Title on the tile and in the header.
    pub fn title(self) -> &'static str {
        match self {
            Section::Chats => "Chats",
            Section::Contacts => "Contacts",
            Section::Apps => "Apps",
            Section::Radio => "Radio",
            Section::Storage => "Storage",
            Section::Settings => "Settings",
        }
    }

    /// The hotkey, lowercase.
    pub fn hotkey(self) -> u8 {
        b"coarse"[self.index()]
    }

    /// Byte position of the hotkey letter in [`Section::title`].
    pub fn hotkey_pos(self) -> usize {
        match self {
            Section::Contacts | Section::Settings => 1,
            _ => 0,
        }
    }

    /// The section whose hotkey is `b` (either case).
    pub fn from_hotkey(b: u8) -> Option<Section> {
        Section::ALL
            .into_iter()
            .find(|s| s.hotkey() == b.to_ascii_lowercase())
    }

    /// Section colour.
    pub fn accent(self) -> Rgb565 {
        match self {
            Section::Chats => theme::CHATS,
            Section::Contacts => theme::CONTACTS,
            Section::Apps => theme::APPS,
            Section::Radio => theme::RADIO,
            Section::Storage => theme::STORAGE,
            Section::Settings => theme::SETTINGS,
        }
    }

    /// Index into the two list states (Chats 0, Contacts 1).
    pub fn list_index(self) -> usize {
        match self {
            Section::Contacts => 1,
            _ => 0,
        }
    }

    fn is_list(self) -> bool {
        matches!(self, Section::Chats | Section::Contacts)
    }
}

/// The screen under any chat, sheet or toast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// The tiles and the traffic strip.
    Home,
    /// A full-screen section.
    Section(Section),
}

/// Where the keyboard focus is on Home.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomeFocus {
    /// Tile `i` (0..6, row by row).
    Tile(usize),
    /// Strip row `k` (0..3, newest first).
    Strip(usize),
}

pub mod touch;

/// The user interface state.
pub struct Ui {
    pub(crate) now_ms: u32,
    clock: Option<(u32, u32)>,
    last_input_ms: u32,
    screen_on: bool,
    splash: bool,
    splash_from: Option<u32>,
    pub(crate) status: Option<NodeStatus>,
    pub(crate) status_at_ms: u32,
    pub(crate) convs: Vec<crate::model::ConvSummary>,
    pub(crate) contacts: Vec<ContactSummary>,
    pub(crate) contacts_at_ms: u32,
    /// Contacts heard within the hour, counted when the list was read.
    pub(crate) contacts_recent: u16,
    /// The wall clock when the contacts were read: heard times are this minus their ages.
    pub(crate) heard_base: Option<u32>,
    pub(crate) channels: Vec<crate::model::ChannelSummary>,
    pub(crate) packets: Vec<PacketInfo>,
    pub(crate) loaded: bool,
    revs: Option<Revisions>,
    pub(crate) screen: Screen,
    pub(crate) home_focus: HomeFocus,
    /// Identity of the focused strip item. The strip re-sorts with the traffic, so the row
    /// index alone must never decide where a reply goes.
    pub(crate) strip_key: Option<ConvId>,
    /// The tile focus returns to when it leaves the strip.
    pub(crate) home_tile: usize,
    pub(crate) quick: Option<QuickReply>,
    pub(crate) lists: [ListState; 2],
    pub(crate) radio: RadioView,
    pub(crate) settings_sel: usize,
    pub(crate) settings_page: Option<Entry>,
    pub(crate) info_rows: Vec<InfoRow>,
    pub(crate) info_top: usize,
    /// The focused editable row of the open page (an index into `info_rows`).
    pub(crate) info_sel: usize,
    /// The open settings editor.
    pub(crate) edit: Option<Editor>,
    /// What the node lets the screen edit (`None`: nothing).
    limits: Option<SettingsLimits>,
    /// A saved change waits for a restart; `Some(true)` when it is a radio change.
    restart_needed: Option<bool>,
    /// The change the node is applying, until its result arrives.
    settings_wait: Option<Change>,
    reveal_until: Option<u32>,
    chat: Option<Chat>,
    sheet: Option<Sheet>,
    pub(crate) toast: Option<Toast>,
    pub(crate) storage: StorageStatus,
    pub(crate) storage_view: Option<StorageView>,
    storage_back: Screen,
    pub(crate) pass: PassFlow,
    dialog_pending: Option<DialogKind>,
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
    /// A UI that has read nothing yet: it shows the boot splash, then loading placeholders until
    /// the first [`Ui::sync`].
    pub fn new() -> Self {
        let mut ui = Ui {
            now_ms: 0,
            clock: None,
            last_input_ms: 0,
            screen_on: true,
            splash: true,
            splash_from: None,
            status: None,
            status_at_ms: 0,
            convs: Vec::new(),
            contacts: Vec::new(),
            contacts_at_ms: 0,
            contacts_recent: 0,
            heard_base: None,
            channels: Vec::new(),
            packets: Vec::new(),
            loaded: false,
            revs: None,
            screen: Screen::Home,
            home_focus: HomeFocus::Tile(0),
            strip_key: None,
            home_tile: 0,
            quick: None,
            lists: Default::default(),
            radio: RadioView::default(),
            settings_sel: 0,
            settings_page: None,
            info_rows: Vec::new(),
            info_top: 0,
            info_sel: 0,
            edit: None,
            limits: None,
            restart_needed: None,
            settings_wait: None,
            reveal_until: None,
            chat: None,
            sheet: None,
            toast: None,
            storage: StorageStatus::default(),
            storage_view: None,
            storage_back: Screen::Home,
            pass: PassFlow::new(),
            dialog_pending: None,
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
        if changed(|r| r.storage) {
            self.reload_storage(node);
        }
        if changed(|r| r.contacts) {
            self.reload_contacts(node);
        }
        if changed(|r| r.channels) {
            self.reload_channels(node);
        }
        if changed(|r| r.packets) {
            self.reload_packets(node);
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
        if self.splash {
            // A key ends the splash early and is swallowed, like the key that wakes the screen.
            self.end_splash();
            self.refresh();
            return;
        }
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

    /// Runs time-based changes: the splash, toast expiry, PIN hiding, the minute clock, the
    /// screen timeout.
    pub fn tick(&mut self, _node: &mut dyn UiNode, now_ms: u32) {
        self.set_now(now_ms);
        self.expire();
        self.refresh();
    }

    /// The next absolute time (ms) at which [`Ui::tick`] has something to do: the end of the
    /// splash, toast end, the minute clock, PIN hide or the screen timeout.
    pub fn next_deadline(&self) -> Option<u32> {
        let now = self.now_ms;
        let mut best: Option<u32> = None;
        let mut offer = |d: u32| {
            if best.is_none_or(|b| d.wrapping_sub(now) < b.wrapping_sub(now)) {
                best = Some(d);
            }
        };
        if self.splash {
            // Before the first call there is no start time; the first call sets it.
            if let Some(from) = self.splash_from {
                if now.wrapping_sub(from) < SPLASH_MIN_MS {
                    offer(from.wrapping_add(SPLASH_MIN_MS));
                } else {
                    offer(from.wrapping_add(SPLASH_MAX_MS));
                }
            }
        }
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

    /// The screen shown under any chat, sheet or toast: Home or a section.
    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// The same as [`Ui::screen`] (the name from before the COARSE UI, kept for logs).
    pub fn tab(&self) -> Screen {
        self.screen
    }

    /// The open section, if any.
    pub fn section(&self) -> Option<Section> {
        match self.screen {
            Screen::Section(s) => Some(s),
            Screen::Home => None,
        }
    }

    /// Where the keyboard focus is on Home.
    pub fn home_focus(&self) -> HomeFocus {
        self.home_focus
    }

    /// The target of the quick reply being typed on Home, if any.
    pub fn quick_reply_target(&self) -> Option<ConvId> {
        self.quick.as_ref().map(|q| q.conv)
    }

    /// True while the boot splash shows.
    pub fn splash_open(&self) -> bool {
        self.splash
    }

    /// The conversation open in the chat view, if any.
    pub fn open_conversation(&self) -> Option<ConvId> {
        self.chat.as_ref().map(|c| c.conv)
    }

    /// True while a sheet is open.
    pub fn sheet_open(&self) -> bool {
        self.sheet.is_some()
    }

    /// True while the Storage section is open.
    pub fn storage_open(&self) -> bool {
        self.storage_view.is_some()
    }

    /// True while the backup passphrase page is up.
    pub fn passphrase_open(&self) -> bool {
        self.pass.active
    }

    /// True while a toast is showing.
    pub fn toast_open(&self) -> bool {
        self.toast.is_some()
    }

    /// Simulator and test hook: ends the boot splash at once.
    #[cfg(any(test, feature = "sim"))]
    pub fn skip_splash(&mut self) {
        self.end_splash();
        self.refresh();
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

    /// The open settings editor, if any.
    pub fn editor(&self) -> Option<&Editor> {
        self.edit.as_ref()
    }

    /// The node status the screen shows, once read.
    pub fn node_status(&self) -> Option<&NodeStatus> {
        self.status.as_ref()
    }

    /// Test hook: the rows of the open Settings page.
    #[cfg(test)]
    pub(crate) fn info_rows_ref(&self) -> &[InfoRow] {
        &self.info_rows
    }

    /// Test hook: the focused row of the open Settings page.
    #[cfg(test)]
    pub(crate) fn info_sel_ref(&self) -> usize {
        self.info_sel
    }

    /// Test hook: the toast.
    #[cfg(test)]
    pub(crate) fn toast_ref(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    /// Test hook: the passphrase flow.
    #[cfg(test)]
    pub(crate) fn pass_ref(&self) -> &PassFlow {
        &self.pass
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

    /// Test hook: the cells of the last refresh.
    #[cfg(test)]
    pub(crate) fn cells_ref(&self) -> &[Cell] {
        &self.cells
    }

    // ---- time ---------------------------------------------------------------------------------

    fn set_now(&mut self, now_ms: u32) {
        if !self.started {
            // The idle timeout and the splash count from the first call, not from boot time zero.
            self.started = true;
            self.last_input_ms = now_ms;
            self.splash_from = Some(now_ms);
        }
        self.now_ms = now_ms;
    }

    /// The wall clock now, unix seconds, when the node has one.
    pub(crate) fn now_unix(&self) -> Option<u32> {
        self.clock
            .map(|(t, at)| t.saturating_add(self.now_ms.wrapping_sub(at) / 1000))
    }

    fn end_splash(&mut self) {
        if self.splash {
            self.splash = false;
            self.force_full = true;
        }
    }

    fn expire(&mut self) {
        let now = self.now_ms;
        if self.splash
            && let Some(from) = self.splash_from
        {
            let shown = now.wrapping_sub(from);
            // The card being opened holds the shared bus in long stretches: Home would come up
            // in pieces, so the splash stays (until SPLASH_MAX_MS at most).
            let card_busy = matches!(
                self.storage.state,
                StorageState::Starting
                    | StorageState::Working {
                        what: StorageJob::Opening,
                        ..
                    }
            );
            let ready = !card_busy
                && self
                    .status
                    .as_ref()
                    .is_some_and(|s| s.radio.state != RadioState::Starting);
            if shown >= SPLASH_MAX_MS || (ready && shown >= SPLASH_MIN_MS) {
                self.end_splash();
            }
        }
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
        let advert = radio::advert_available(&s);
        self.status = Some(s);
        self.limits = node.settings_limits();
        if self.limits.is_none() {
            self.edit = None;
        }
        if !advert {
            self.radio.sel = 1;
        }
        self.rebuild_info();
    }

    /// Re-reads the card state, notes what changed (dialogs, toasts) and takes a passphrase the
    /// node is holding for the user.
    fn reload_storage(&mut self, node: &mut dyn UiNode) {
        let old = core::mem::replace(&mut self.storage, node.storage());
        self.storage_changed(&old);
        if !self.pass.active && node.take_backup_passphrase(&mut self.pass.phrase) {
            if self.pass.phrase.is_empty() {
                self.pass.wipe();
            } else {
                self.begin_pass_page();
            }
        }
        self.clamp_storage_sel();
    }

    fn storage_changed(&mut self, old: &StorageStatus) {
        let (o, n) = (old.state, self.storage.state);
        let backing = |s: StorageState| {
            matches!(
                s,
                StorageState::Working {
                    what: StorageJob::Backup,
                    ..
                }
            )
        };
        if o != n {
            let dialog = match n {
                StorageState::NeedsConsent => Some(DialogKind::FirstUse),
                StorageState::NotReadable(NotReadable::RolledBack) if self.storage.rebuilt => {
                    Some(DialogKind::RebuiltRollback)
                }
                StorageState::NotReadable(NotReadable::RolledBack) => Some(DialogKind::Rollback),
                StorageState::NotReadable(why) => Some(DialogKind::Unreadable(why)),
                StorageState::Lost
                    if matches!(o, StorageState::Ready | StorageState::Working { .. }) =>
                {
                    Some(DialogKind::Lost)
                }
                _ => None,
            };
            // The Storage screen says the same in its own words.
            self.dialog_pending = dialog.filter(|_| self.storage_view.is_none());
            if backing(o) && !backing(n) && !self.pass.active {
                if self.storage.backups != old.backups {
                    self.show_toast(None, "Backup saved", "", false);
                } else {
                    self.show_toast(None, "Backup failed", "Nothing was saved.", true);
                }
            }
        }
    }

    fn clamp_storage_sel(&mut self) {
        if let Some(v) = self.storage_view {
            let n = storage::layout(&self.storage, v.include_identity, v.sel)
                .rows
                .len();
            if let Some(v) = self.storage_view.as_mut() {
                v.sel = v.sel.min(n.saturating_sub(1));
            }
        }
    }

    /// Shows the passphrase page for the words just taken from the node.
    fn begin_pass_page(&mut self) {
        self.sheet = None;
        self.dialog_pending = None;
        self.gesture = None;
        self.pass.start();
    }

    /// Opens a dialog the card state asked for, when nothing else holds the screen.
    fn open_pending_dialog(&mut self) {
        if let Some(kind) = self.dialog_pending
            && self.sheet.is_none()
            && self.chat.is_none()
            && self.storage_view.is_none()
            && self.quick.is_none()
            && !self.pass.active
            && !self.splash
            && self.screen_on
        {
            self.dialog_pending = None;
            self.sheet = Some(Sheet::Dialog {
                kind,
                sel: kind.default_sel(),
            });
        }
    }

    fn reload_convs(&mut self, node: &dyn UiNode) {
        let old_unread = self.open_summary_sig();
        self.convs = collect_all(self.convs.len(), |f| node.for_each_conversation(f));
        if self.open_summary_sig() != old_unread {
            // The open conversation got traffic: re-read its messages (keeps the loaded depth).
            self.reload_chat(node);
        }
        self.rebuild_visible(Section::Chats);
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
        self.heard_base = self.now_unix();
        let recent = self
            .contacts
            .iter()
            .filter(|c| c.last_heard_age_s.is_some_and(|a| a < 3600))
            .count();
        self.contacts_recent = recent.min(u16::MAX as usize) as u16;
        self.rebuild_visible(Section::Contacts);
        self.update_chat_meta();
    }

    fn reload_channels(&mut self, node: &dyn UiNode) {
        self.channels = collect_all(self.channels.len(), |f| node.for_each_channel(f));
        self.rebuild_visible(Section::Chats);
        self.update_chat_meta();
    }

    /// Re-reads the packet log (at most [`radio::PACKET_LOG_MAX`], newest first).
    fn reload_packets(&mut self, node: &dyn UiNode) {
        let max = radio::PACKET_LOG_MAX;
        let mut v: Vec<PacketInfo> = Vec::with_capacity(max);
        node.for_each_packet(max, &mut |p| {
            if v.len() < max {
                v.push(p.clone());
            }
        });
        self.packets = v;
        let top_max = self.packets.len().saturating_sub(radio::PACKET_ROWS);
        self.radio.top = self.radio.top.min(top_max);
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

    /// Recomputes which items of a list section pass its name filter and its kind pill.
    fn rebuild_visible(&mut self, section: Section) {
        let ls = &mut self.lists[section.list_index()];
        let (filter, kind) = (ls.filter.as_str(), ls.kind);
        let mut v: Vec<u16> = Vec::new();
        let mut push = |i: usize, name: &str| {
            if lists::matches(name, filter) {
                v.push(i.min(u16::MAX as usize) as u16);
            }
        };
        match section {
            Section::Chats => {
                for (i, c) in self.convs.iter().enumerate() {
                    if lists::chat_kind_matches(c.id, kind) {
                        push(i, &c.name);
                    }
                }
                // Channels with no conversation yet follow the conversations.
                let n = self.convs.len();
                for (i, ch) in self.channels.iter().enumerate() {
                    let id = ConvId::Channel(ch.idx);
                    if lists::chat_kind_matches(id, kind) && !self.convs.iter().any(|c| c.id == id)
                    {
                        push(n + i, &ch.name);
                    }
                }
            }
            Section::Contacts => {
                for (i, c) in self.contacts.iter().enumerate() {
                    if lists::contact_kind_matches(c.kind, kind) {
                        push(i, &c.name);
                    }
                }
            }
            _ => {}
        }
        ls.visible = v;
        ls.clamp();
    }

    /// Rebuilds the rows of the open Settings page (none while the menu shows).
    fn rebuild_info(&mut self) {
        // Overwrite a PIN that was shown before the rows are replaced.
        settings::wipe_pin(&mut self.info_rows);
        let editing = Editing {
            enabled: self.limits.is_some(),
            restart: self.restart_needed.is_some(),
        };
        self.info_rows = match (&self.status, self.settings_page) {
            (Some(s), Some(page)) => settings::build(page, s, self.reveal_until.is_some(), editing),
            _ => Vec::new(),
        };
        self.info_top = self
            .info_top
            .min(self.info_rows.len().saturating_sub(settings::VISIBLE));
        // Keep the focus on an editable row (the same one when it is still there).
        let on_edit = self
            .info_rows
            .get(self.info_sel)
            .is_some_and(|r| matches!(r.kind, settings::Kind::Edit(_)));
        if !on_edit {
            self.info_sel = settings::first_edit(&self.info_rows).unwrap_or(0);
        }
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
            NodeEvent::Storage => self.reload_storage(node),
            NodeEvent::Settings(r) => self.on_settings(r),
        }
    }

    /// The node finished the change it was applying (an event: only these end the wait).
    fn on_settings(&mut self, r: Result<SettingsOutcome, SettingsError>) {
        let change = self.settings_wait.take();
        self.settings_done(r, change);
    }

    /// Shows the outcome of `change` (`None`: not known which).
    fn settings_done(&mut self, r: Result<SettingsOutcome, SettingsError>, change: Option<Change>) {
        if r.is_ok() {
            self.edit = None;
        }
        match r {
            Ok(SettingsOutcome::Saved) => {
                let what = match change {
                    Some(Change::Name(_)) => "The node has its new name.",
                    _ => "",
                };
                self.show_toast(None, "Saved", what, false);
            }
            Ok(SettingsOutcome::RestartNeeded) => {
                let radio =
                    self.restart_needed == Some(true) || matches!(change, Some(Change::Preset(_)));
                self.restart_needed = Some(radio);
                self.rebuild_info();
                let change = Change::Restart { radio };
                if self.sheet.is_none() && !self.pass.active {
                    self.sheet = Some(Sheet::Confirm {
                        sel: change.default_sel(),
                        change,
                    });
                } else {
                    self.show_toast(None, "Saved", "Applies after a restart.", false);
                }
            }
            Ok(SettingsOutcome::Restarting) => {
                self.show_toast(None, "Restarting", "", false);
            }
            Err(e) => {
                let why = match (e, &change) {
                    (SettingsError::Refused, Some(Change::Name(_))) => edit::NAME_RULE,
                    (SettingsError::Refused, _) => "The node refused the value.",
                    (SettingsError::Busy, _) => "Busy. Try again.",
                    (SettingsError::Unavailable, _) => "Not available now.",
                };
                self.show_toast(None, "Not saved", why, true);
            }
        }
    }

    /// Asks the node to do a confirmed change; a refusal at once shows a toast. While an earlier
    /// change still waits for the node's answer, a new one is refused here ("Busy"), so the
    /// answer that comes is matched with the change it belongs to.
    fn apply_change(&mut self, change: Change, node: &mut dyn UiNode) {
        if self.settings_wait.is_some() {
            self.settings_done(Err(SettingsError::Busy), Some(change));
            return;
        }
        let cmd = match &change {
            Change::Name(n) => SettingsCommand::SetName(n.clone()),
            Change::Preset(i) => match crate::presets::PRESETS.get(*i) {
                Some(p) => SettingsCommand::SetRadio(p.radio),
                None => return,
            },
            Change::TxPower(d) => SettingsCommand::SetTxPower(*d),
            Change::Restart { .. } => SettingsCommand::Restart,
        };
        // The editor stays open until the node answers: a refused value can be corrected.
        match node.settings_command(&cmd) {
            Ok(()) => self.settings_wait = Some(change),
            // Refused at once: no event follows, and the wait (none) stays as it is.
            Err(e) => self.settings_done(Err(e), Some(change)),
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
        if self.sheet.is_some() || self.pass.active {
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
        // While a quick reply is being typed the keys belong to it: a toast that pops up must
        // not turn Enter into "open the toast's chat" or Backspace into "dismiss".
        if self.quick.is_none()
            && let Some(t) = &self.toast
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
        } else if self.pass.active {
            self.pass_input(ev, node);
        } else if self.chat.is_some() {
            self.chat_input(ev, node);
        } else {
            match self.screen {
                Screen::Home => self.home_input(ev, node),
                Screen::Section(Section::Storage) => self.storage_input(ev, node),
                Screen::Section(s) if s.is_list() => self.list_input(s, ev, node),
                Screen::Section(Section::Radio) => self.radio_input(ev),
                Screen::Section(Section::Settings) => self.settings_input(ev, node),
                Screen::Section(_) => self.apps_input(ev),
            }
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
                    Action::UseCard => {
                        self.storage_cmd(node, StorageCommand::UseCard);
                    }
                    Action::AcceptRollback => {
                        self.storage_cmd(node, StorageCommand::AcceptRollback);
                    }
                    Action::OpenStorage => self.open_storage(),
                    Action::DeleteOldData => {
                        self.storage_cmd(node, StorageCommand::DeleteOtherIds);
                    }
                    Action::DeleteBackup => {
                        self.pass.wipe();
                        if self.storage_cmd(node, StorageCommand::DeleteBackup) {
                            self.show_toast(None, "Backup deleted", "", false);
                        }
                    }
                    Action::KeepBackup => {
                        self.pass.wipe();
                        self.show_toast(None, "Backup kept", "No passphrase saved.", true);
                    }
                    Action::Confirm => {
                        if let Sheet::Confirm { change, .. } = sheet {
                            self.apply_change(change, node);
                        }
                    }
                    Action::Close => {}
                }
            }
            InputEvent::Key(Key::Backspace) => self.sheet = None,
            _ => {}
        }
    }

    /// Sends a storage command. Shows a toast and returns false when it is refused; on success
    /// re-reads the card state so the screen follows at once.
    fn storage_cmd(&mut self, node: &mut dyn UiNode, cmd: StorageCommand) -> bool {
        match node.storage_command(cmd) {
            Ok(()) => {
                self.reload_storage(node);
                true
            }
            Err(e) => {
                let why = match e {
                    StorageError::Busy => "Busy. Try again.",
                    StorageError::Unavailable => "Not available now.",
                };
                self.show_toast(None, "Storage", why, true);
                false
            }
        }
    }

    /// Opens the Storage section; its back target returns to the screen it was opened from.
    fn open_storage(&mut self) {
        if self.storage_view.is_none() {
            self.storage_back = match self.screen {
                Screen::Section(Section::Settings) => self.screen,
                _ => Screen::Home,
            };
        }
        self.quick = None;
        self.screen = Screen::Section(Section::Storage);
        self.storage_view = Some(StorageView::default());
        self.dialog_pending = None;
        self.clamp_storage_sel();
    }

    /// Leaves the Storage section for the screen it was opened from.
    fn leave_storage(&mut self) {
        self.storage_view = None;
        self.screen = self.storage_back;
        if self.screen == Screen::Home {
            self.focus_tile(Section::Storage.index());
        }
    }

    /// Name of the screen the Storage back target returns to.
    pub(crate) fn storage_back_label(&self) -> &'static str {
        match self.storage_back {
            Screen::Section(s) => s.title(),
            Screen::Home => "Home",
        }
    }

    /// The back target or key: one step out of the passphrase page, a chat, a page inside a
    /// section, or a section (to Home).
    pub(crate) fn go_back(&mut self) {
        if self.pass.active {
            self.sheet = Some(Sheet::Dialog {
                kind: DialogKind::AbortBackup,
                sel: DialogKind::AbortBackup.default_sel(),
            });
        } else if self.chat.is_some() {
            self.close_chat();
        } else if self.edit.is_some() {
            self.edit = None;
        } else {
            match self.screen {
                Screen::Home => {}
                Screen::Section(Section::Storage) => self.leave_storage(),
                Screen::Section(Section::Settings) if self.settings_page.is_some() => {
                    self.close_settings_page()
                }
                Screen::Section(Section::Radio) if self.radio.packets => self.radio.packets = false,
                Screen::Section(_) => self.go_home(),
            }
        }
    }

    fn pass_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let _ = node;
        match self.pass.stage {
            Stage::Show => match ev {
                InputEvent::Click | InputEvent::Key(Key::Enter) => self.pass.begin_confirm(),
                InputEvent::Key(Key::Backspace) => self.go_back(),
                InputEvent::Ball { dx, .. } if dx < 0 => self.go_back(),
                _ => {}
            },
            Stage::Confirm(_) => match ev {
                InputEvent::Key(Key::Char(b)) => self.pass.type_byte(b),
                InputEvent::Key(Key::Backspace) => {
                    if !self.pass.erase() {
                        self.pass.show_again();
                    }
                }
                InputEvent::Click | InputEvent::Key(Key::Enter) => self.pass_submit(),
                InputEvent::Ball { dx, .. } if dx < 0 => self.pass.show_again(),
                _ => {}
            },
        }
    }

    fn pass_submit(&mut self) {
        if self.pass.submit() == Submit::Done {
            self.pass.wipe();
            self.show_toast(None, "Passphrase confirmed", "", false);
        }
    }

    /// The pass page button: continue from the words, or look at the words again.
    pub(crate) fn pass_button(&mut self) {
        match self.pass.stage {
            Stage::Show => self.pass.begin_confirm(),
            Stage::Confirm(_) => self.pass.show_again(),
        }
    }

    fn storage_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let Some(view) = self.storage_view else {
            return;
        };
        let n = storage::layout(&self.storage, view.include_identity, view.sel)
            .rows
            .len();
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => self.leave_storage(),
            InputEvent::Ball { dy, .. } if dy != 0 => {
                if let Some(v) = self.storage_view.as_mut() {
                    v.sel = v
                        .sel
                        .saturating_add_signed(dy.signum() as isize)
                        .min(n.saturating_sub(1));
                }
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => {
                self.storage_activate(view.sel, node)
            }
            InputEvent::Key(Key::Backspace) => self.leave_storage(),
            _ => {}
        }
    }

    /// Does what row `i` of the Storage screen says.
    pub(crate) fn storage_activate(&mut self, i: usize, node: &mut dyn UiNode) {
        let Some(view) = self.storage_view else {
            return;
        };
        let l = storage::layout(&self.storage, view.include_identity, view.sel);
        let Some(row) = l.rows.get(i) else {
            return;
        };
        match row.action {
            RowAction::UseCard => {
                self.storage_cmd(node, StorageCommand::UseCard);
            }
            RowAction::AcceptRollback => {
                self.storage_cmd(node, StorageCommand::AcceptRollback);
            }
            RowAction::Backup => {
                let cmd = StorageCommand::Backup {
                    include_identity: view.include_identity,
                };
                if self.storage_cmd(node, cmd)
                    && let Some(v) = self.storage_view.as_mut()
                {
                    // The key goes into one backup only; the next one asks again.
                    v.include_identity = false;
                }
            }
            RowAction::ToggleKey => {
                if let Some(v) = self.storage_view.as_mut() {
                    v.include_identity = !v.include_identity;
                }
            }
            RowAction::ToggleOverflow => {
                let on = !self.storage.overflow;
                self.storage_cmd(node, StorageCommand::SetOverflow(on));
            }
            RowAction::DeleteOld => {
                let kind = DialogKind::DeleteOld {
                    count: self.storage.other_ids,
                };
                self.sheet = Some(Sheet::Dialog {
                    kind,
                    sel: kind.default_sel(),
                });
            }
        }
        self.clamp_storage_sel();
    }

    // ---- Home -----------------------------------------------------------------------------------

    fn focus_tile(&mut self, i: usize) {
        self.strip_key = None;
        self.home_tile = i.min(Section::ALL.len() - 1);
        self.home_focus = HomeFocus::Tile(self.home_tile);
    }

    /// Opens a section from Home (or from anywhere a hotkey or a dialog leads).
    pub(crate) fn open_section(&mut self, s: Section) {
        self.quick = None;
        self.focus_tile(s.index());
        match s {
            Section::Storage => {
                self.screen = Screen::Home;
                self.open_storage();
                return;
            }
            Section::Settings => {
                self.settings_page = None;
                self.settings_sel = 0;
                self.rebuild_info();
            }
            Section::Radio => {
                let avail = self.status.as_ref().is_some_and(radio::advert_available);
                self.radio = RadioView {
                    sel: if avail { 0 } else { 1 },
                    ..RadioView::default()
                };
            }
            Section::Chats | Section::Contacts => {
                self.lists[s.list_index()].on_pills = false;
            }
            Section::Apps => {}
        }
        self.screen = Screen::Section(s);
    }

    /// Back to Home from a section, leaving its transient state (filter text, open page) behind;
    /// the focus lands on the section's tile.
    pub(crate) fn go_home(&mut self) {
        if let Screen::Section(s) = self.screen {
            if s.is_list() {
                let ls = &mut self.lists[s.list_index()];
                ls.on_pills = false;
                if !ls.filter.is_empty() {
                    ls.filter.clear();
                    self.rebuild_visible(s);
                }
            }
            if s == Section::Settings && self.settings_page.is_some() {
                self.edit = None;
                self.close_settings_page();
            }
            if s == Section::Storage {
                self.storage_view = None;
            }
            self.radio.packets = false;
            self.focus_tile(s.index());
        }
        self.screen = Screen::Home;
    }

    /// Focuses strip row `k` and remembers which item it is.
    pub(crate) fn set_strip_focus(&mut self, k: usize) {
        self.strip_key = home::strip_items(self).get(k).and_then(home::item_key);
        self.home_focus = HomeFocus::Strip(k);
    }

    fn home_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        if self.quick.is_some() {
            self.quick_input(ev, node);
            return;
        }
        // Whatever re-sorted the strip since the last update, act on the item that is focused. If
        // that item fell off the strip the focus moved to another row: this event was meant for
        // the old one, so it is dropped.
        if self.clamp_home_focus() {
            return;
        }
        let n = home::strip_items(self).len();
        match (self.home_focus, ev) {
            (HomeFocus::Tile(i), InputEvent::Ball { dx, dy }) => {
                let (col, row) = (i % 3, i / 3);
                if dx != 0 {
                    let col = col.saturating_add_signed(dx.signum() as isize).min(2);
                    self.focus_tile(row * 3 + col);
                } else if dy < 0 && row == 1 {
                    self.focus_tile(col);
                } else if dy > 0 && row == 0 {
                    self.focus_tile(3 + col);
                } else if dy > 0 && n > 0 {
                    self.set_strip_focus(0);
                }
            }
            (HomeFocus::Strip(k), InputEvent::Ball { dx, dy }) => {
                if dx > 0 {
                    self.open_strip_item(k, node);
                } else if dy < 0 {
                    if k == 0 {
                        let col = self.home_tile % 3;
                        self.focus_tile(3 + col);
                    } else {
                        self.set_strip_focus(k - 1);
                    }
                } else if dy > 0 && k + 1 < n {
                    self.set_strip_focus(k + 1);
                }
            }
            (HomeFocus::Tile(i), InputEvent::Click | InputEvent::Key(Key::Enter)) => {
                self.open_section(Section::ALL[i.min(5)]);
            }
            (HomeFocus::Strip(k), InputEvent::Click | InputEvent::Key(Key::Enter)) => {
                self.open_strip_item(k, node);
            }
            (HomeFocus::Tile(_), InputEvent::Key(Key::Char(b))) => {
                if let Some(s) = Section::from_hotkey(b) {
                    self.open_section(s);
                }
            }
            (HomeFocus::Strip(k), InputEvent::Key(Key::Char(b))) => {
                self.start_quick(k, b, node);
            }
            (HomeFocus::Strip(_), InputEvent::Key(Key::Backspace)) => {
                let t = self.home_tile;
                self.focus_tile(t);
            }
            _ => {}
        }
    }

    /// Enter, click or right on strip row `k`: its chat, or the details of a node that cannot
    /// chat.
    pub(crate) fn open_strip_item(&mut self, k: usize, node: &mut dyn UiNode) {
        let Some(it) = home::strip_items(self).get(k).cloned() else {
            return;
        };
        match (it.conv, it.contact) {
            (Some(conv), _) => self.open_chat(conv, node),
            (None, Some(p)) => {
                if let Some(c) = self.contacts.iter().find(|c| c.prefix == p) {
                    self.sheet = Some(Sheet::Contact {
                        contact: Box::new(c.clone()),
                    });
                }
            }
            (None, None) => {}
        }
    }

    /// Starts a quick reply to strip row `k` with the first typed byte. The target is copied
    /// now and stays fixed however the strip changes.
    fn start_quick(&mut self, k: usize, b: u8, node: &mut dyn UiNode) {
        if !(0x20..=0x7E).contains(&b) {
            return;
        }
        let Some(it) = home::strip_items(self).get(k).cloned() else {
            return;
        };
        let Some(conv) = it.conv else {
            return;
        };
        let accent = match it.kind {
            StripKind::Channel => theme::CHANNELS,
            _ => theme::CHATS,
        };
        let mut text = String::new();
        text.push(b as char);
        self.quick = Some(QuickReply {
            conv,
            name: it.name,
            accent,
            text,
            max_text: node.max_text_bytes(conv),
        });
    }

    fn quick_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let Some(q) = self.quick.as_mut() else {
            return;
        };
        match ev {
            InputEvent::Key(Key::Char(b)) => {
                if q.text.len() < home::QUICK_CAP && (0x20..=0x7E).contains(&b) {
                    q.text.push(b as char);
                }
            }
            InputEvent::Key(Key::Backspace) => {
                if q.text.pop().is_none() {
                    // Backspace on an empty reply cancels it.
                    self.quick = None;
                }
            }
            InputEvent::Key(Key::Enter) => self.send_quick(node),
            InputEvent::Ball { dx, .. } if dx > 0 => self.quick_to_chat(node),
            _ => {}
        }
    }

    fn send_quick(&mut self, node: &mut dyn UiNode) {
        let Some(q) = self.quick.as_ref() else {
            return;
        };
        if q.text.is_empty() || q.too_long() {
            return;
        }
        let conv = q.conv;
        match node.send_text(conv, &q.text) {
            Ok(_) => {
                self.quick = None;
                // Answering it means it was read.
                node.mark_read(conv);
                // The reply moves its conversation to the top; focus it wherever it lands.
                self.home_focus = HomeFocus::Strip(0);
                self.strip_key = Some(conv);
            }
            Err(e) => self.show_toast(None, "Not sent", send_error_text(e), true),
        }
    }

    /// Opens the quick reply's conversation in the full chat, carrying the draft into compose.
    pub(crate) fn quick_to_chat(&mut self, node: &mut dyn UiNode) {
        let Some(q) = self.quick.take() else {
            return;
        };
        self.open_chat(q.conv, node);
        if let Some(chat) = self.chat.as_mut() {
            chat.cursor = q.text.len();
            chat.compose = q.text;
            chat.focus = Focus::Compose;
        }
    }

    /// Keeps the Home focus on the same strip item when the strip re-sorts. An item that fell
    /// off the strip hands the focus to row 0 (nothing is started); an empty strip, to the tile.
    /// Returns whether the focused item changed that way (the caller must not act on an event
    /// aimed at the old one); following an item to its new row is not a change.
    fn clamp_home_focus(&mut self) -> bool {
        let HomeFocus::Strip(k) = self.home_focus else {
            return false;
        };
        let items = home::strip_items(self);
        if items.is_empty() {
            let t = self.home_tile;
            self.focus_tile(t);
            return true;
        }
        let found = match self.strip_key {
            Some(key) => items.iter().position(|i| home::item_key(i) == Some(key)),
            None => (k < items.len()).then_some(k),
        };
        let row = found.unwrap_or(0);
        self.strip_key = home::item_key(&items[row]);
        self.home_focus = HomeFocus::Strip(row);
        found.is_none()
    }

    // ---- sections -------------------------------------------------------------------------------

    fn apps_input(&mut self, ev: InputEvent) {
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => self.go_home(),
            InputEvent::Key(Key::Backspace) => self.go_home(),
            _ => {}
        }
    }

    /// Chooses filter pill `kind` of a list section.
    pub(crate) fn set_list_kind(&mut self, s: Section, kind: usize) {
        let n = lists::kinds(s).len();
        let ls = &mut self.lists[s.list_index()];
        let kind = kind.min(n - 1);
        if ls.kind != kind {
            ls.kind = kind;
            ls.sel = 0;
            ls.top = 0;
            self.rebuild_visible(s);
        }
    }

    fn list_input(&mut self, s: Section, ev: InputEvent, node: &mut dyn UiNode) {
        let li = s.list_index();
        let on_pills = self.lists[li].on_pills;
        let kind = self.lists[li].kind;
        match ev {
            InputEvent::Ball { dx, dy } => {
                if on_pills {
                    if dx < 0 && kind == 0 {
                        self.go_home();
                    } else if dx != 0 {
                        self.set_list_kind(s, kind.saturating_add_signed(dx.signum() as isize));
                    } else if dy > 0 {
                        self.lists[li].on_pills = false;
                    }
                } else if dx < 0 {
                    self.go_home();
                } else if dx > 0 {
                    self.activate_list(s, node);
                } else if dy < 0 && self.lists[li].sel == 0 {
                    self.lists[li].on_pills = true;
                } else if dy != 0 {
                    self.lists[li].step(dy.signum() as isize);
                }
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => {
                if on_pills {
                    self.lists[li].on_pills = false;
                } else {
                    self.activate_list(s, node);
                }
            }
            InputEvent::Key(Key::Backspace) => {
                if self.lists[li].filter.pop().is_some() {
                    self.lists[li].sel = 0;
                    self.lists[li].top = 0;
                    self.rebuild_visible(s);
                } else {
                    self.go_home();
                }
            }
            InputEvent::Key(Key::Char(b',')) => {
                self.set_list_kind(s, kind.saturating_sub(1));
            }
            InputEvent::Key(Key::Char(b'.')) => self.set_list_kind(s, kind + 1),
            InputEvent::Key(Key::Char(b)) => {
                let ls = &mut self.lists[li];
                ls.on_pills = false;
                if b == b' ' && ls.filter.is_empty() {
                    ls.page_down();
                } else if ls.filter.len() < FILTER_MAX {
                    ls.filter.push(b as char);
                    ls.sel = 0;
                    ls.top = 0;
                    self.rebuild_visible(s);
                }
            }
            InputEvent::Key(Key::Other(_)) | InputEvent::Touch { .. } => {}
        }
    }

    /// Opens the selected item of a list section.
    pub(crate) fn activate_list(&mut self, s: Section, node: &mut dyn UiNode) {
        let Some(di) = self.lists[s.list_index()].selected() else {
            return;
        };
        match s {
            Section::Chats => {
                if let Some(c) = self.convs.get(di) {
                    let id = c.id;
                    self.open_chat(id, node);
                } else if let Some(ch) = self.channels.get(di - self.convs.len()) {
                    let id = ConvId::Channel(ch.idx);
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

    fn open_advert_sheet(&mut self) {
        if self.status.as_ref().is_some_and(radio::advert_available) {
            self.sheet = Some(Sheet::Advert { sel: 0 });
        }
    }

    /// Does what Radio action row `i` says (0 Send advert, 1 Packet log).
    pub(crate) fn radio_activate(&mut self, i: usize) {
        self.radio.sel = i;
        match i {
            0 => self.open_advert_sheet(),
            _ => {
                self.radio.packets = true;
                self.radio.top = 0;
            }
        }
    }

    fn radio_input(&mut self, ev: InputEvent) {
        if self.radio.packets {
            let max = self.packets.len().saturating_sub(radio::PACKET_ROWS);
            match ev {
                InputEvent::Ball { dx, .. } if dx < 0 => self.radio.packets = false,
                InputEvent::Key(Key::Backspace) => self.radio.packets = false,
                InputEvent::Ball { dy, .. } if dy != 0 => {
                    self.radio.top = self
                        .radio
                        .top
                        .saturating_add_signed(dy.signum() as isize)
                        .min(max);
                }
                InputEvent::Key(Key::Char(b' ')) => {
                    self.radio.top = (self.radio.top + radio::PACKET_ROWS).min(max);
                }
                _ => {}
            }
            return;
        }
        let first = if self.status.as_ref().is_some_and(radio::advert_available) {
            0
        } else {
            1
        };
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => self.go_home(),
            InputEvent::Key(Key::Backspace) => self.go_home(),
            InputEvent::Ball { dx, .. } if dx > 0 => self.radio_activate(self.radio.sel),
            InputEvent::Ball { dy, .. } if dy != 0 => {
                self.radio.sel = self
                    .radio
                    .sel
                    .saturating_add_signed(dy.signum() as isize)
                    .clamp(first, radio::ACTIONS - 1);
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => self.radio_activate(self.radio.sel),
            InputEvent::Key(Key::Char(b)) => match b.to_ascii_lowercase() {
                b'a' => self.open_advert_sheet(),
                b'p' => self.radio_activate(1),
                _ => {}
            },
            _ => {}
        }
    }

    /// Opens Settings menu entry `i`: a page, or the Storage section.
    pub(crate) fn settings_open(&mut self, i: usize) {
        let Some(&e) = Entry::ALL.get(i) else {
            return;
        };
        self.settings_sel = i;
        if e == Entry::Storage {
            self.open_storage();
            return;
        }
        self.settings_page = Some(e);
        self.info_top = 0;
        self.info_sel = 0;
        self.rebuild_info();
    }

    /// Back from a Settings page to the menu; a shown PIN is hidden and wiped.
    fn close_settings_page(&mut self) {
        self.edit = None;
        self.reveal_until = None;
        self.settings_page = None;
        self.info_top = 0;
        self.rebuild_info();
    }

    /// Shows the PIN for [`PIN_REVEAL_MS`] (Bluetooth page only).
    pub(crate) fn reveal_pin(&mut self) {
        if self.settings_page == Some(Entry::Bluetooth)
            && self.status.as_ref().is_some_and(settings::has_pin)
        {
            self.reveal_until = Some(self.now_ms.wrapping_add(PIN_REVEAL_MS));
            self.rebuild_info();
        }
    }

    /// Opens the editor of `field` (or, for Restart, its question).
    pub(crate) fn open_editor(&mut self, field: Field) {
        let (Some(s), Some(lim)) = (self.status.as_ref(), self.limits) else {
            return;
        };
        self.edit = match field {
            Field::Name => Some(Editor::name(&s.name)),
            Field::Preset => Some(Editor::preset(&edit::params_of(s))),
            Field::TxPower => Some(Editor::tx_power(s.radio.tx_dbm, lim)),
            Field::Restart => {
                let change = Change::Restart {
                    radio: self.restart_needed == Some(true),
                };
                self.sheet = Some(Sheet::Confirm {
                    sel: change.default_sel(),
                    change,
                });
                None
            }
        };
    }

    /// Enter on the open editor: the confirmation sheet, or leaving it when nothing changed.
    pub(crate) fn editor_save(&mut self) {
        let (Some(ed), Some(s)) = (self.edit.as_ref(), self.status.as_ref()) else {
            return;
        };
        match ed.change(s) {
            Some(change) => {
                self.sheet = Some(Sheet::Confirm {
                    sel: change.default_sel(),
                    change,
                });
            }
            // An empty name stays open; an unchanged value just closes.
            None if matches!(ed, Editor::Name { text } if text.is_empty()) => {}
            None => self.edit = None,
        }
    }

    fn editor_input(&mut self, ev: InputEvent) {
        let Some(ed) = self.edit.as_mut() else {
            return;
        };
        match (ev, &*ed) {
            (InputEvent::Ball { dx, .. }, _) if dx < 0 => self.edit = None,
            (InputEvent::Key(Key::Enter) | InputEvent::Click, _) => self.editor_save(),
            (InputEvent::Ball { dx, .. }, Editor::Preset { .. }) if dx > 0 => self.editor_save(),
            (InputEvent::Ball { dy, .. }, Editor::Preset { .. }) if dy != 0 => {
                ed.step(dy.signum() as isize);
            }
            // Up is more power.
            (InputEvent::Ball { dy, .. }, Editor::TxPower { .. }) if dy != 0 => {
                ed.step(-dy.signum() as isize);
            }
            (InputEvent::Key(Key::Char(b'+')), Editor::TxPower { .. }) => ed.step(1),
            (InputEvent::Key(Key::Char(b'-')), Editor::TxPower { .. }) => ed.step(-1),
            (InputEvent::Key(Key::Char(b' ')), Editor::Preset { .. }) => ed.page(),
            (InputEvent::Key(Key::Char(b)), Editor::Preset { .. }) => ed.jump(b),
            (InputEvent::Key(Key::Char(b)), Editor::Name { .. }) => {
                ed.type_byte(b);
            }
            (InputEvent::Key(Key::Backspace), Editor::Name { .. }) => {
                if !ed.erase() {
                    self.edit = None;
                }
            }
            (InputEvent::Key(Key::Backspace), _) => self.edit = None,
            _ => {}
        }
    }

    /// A tap on an editor button.
    pub(crate) fn editor_button(&mut self, b: edit::Button) {
        match b {
            edit::Button::Save => self.editor_save(),
            edit::Button::Cancel => self.edit = None,
            edit::Button::Minus | edit::Button::Plus => {
                if let Some(ed) = self.edit.as_mut() {
                    ed.step(if b == edit::Button::Plus { 1 } else { -1 });
                }
            }
        }
    }

    /// A tap on preset `i`: highlights it and asks to confirm it.
    pub(crate) fn editor_pick(&mut self, i: usize) {
        if let Some(Editor::Preset { sel, .. }) = self.edit.as_mut() {
            *sel = i;
            self.editor_save();
        }
    }

    /// Enter on the open page: edits the focused row, or shows the PIN.
    pub(crate) fn page_enter(&mut self) {
        match self.info_rows.get(self.info_sel).map(|r| r.kind) {
            Some(settings::Kind::Edit(f)) => self.open_editor(f),
            _ => self.reveal_pin(),
        }
    }

    /// Up/Down on the open page: to the next editable row that way, else scroll.
    fn page_step(&mut self, d: isize) {
        let max = self.info_rows.len().saturating_sub(settings::VISIBLE);
        let on_edit = self
            .info_rows
            .get(self.info_sel)
            .is_some_and(|r| matches!(r.kind, settings::Kind::Edit(_)));
        match settings::next_edit(&self.info_rows, self.info_sel, d).filter(|_| on_edit) {
            Some(i) => {
                self.info_sel = i;
                if i < self.info_top {
                    self.info_top = i;
                } else if i >= self.info_top + settings::VISIBLE {
                    self.info_top = (i + 1 - settings::VISIBLE).min(max);
                }
            }
            None => self.info_top = self.info_top.saturating_add_signed(d).min(max),
        }
    }

    fn settings_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let _ = node;
        if self.edit.is_some() {
            self.editor_input(ev);
            return;
        }
        if self.settings_page.is_some() {
            let max = self.info_rows.len().saturating_sub(settings::VISIBLE);
            let on_edit = self
                .info_rows
                .get(self.info_sel)
                .is_some_and(|r| matches!(r.kind, settings::Kind::Edit(_)));
            match ev {
                InputEvent::Ball { dx, .. } if dx < 0 => self.close_settings_page(),
                InputEvent::Key(Key::Backspace) => self.close_settings_page(),
                InputEvent::Ball { dx, .. } if dx > 0 && on_edit => self.page_enter(),
                InputEvent::Ball { dy, .. } if dy != 0 => self.page_step(dy.signum() as isize),
                InputEvent::Click | InputEvent::Key(Key::Enter) => self.page_enter(),
                InputEvent::Key(Key::Char(b' ')) => {
                    self.info_top = (self.info_top + settings::VISIBLE).min(max);
                }
                _ => {}
            }
            return;
        }
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => self.go_home(),
            InputEvent::Key(Key::Backspace) => self.go_home(),
            InputEvent::Ball { dx, .. } if dx > 0 => self.settings_open(self.settings_sel),
            InputEvent::Ball { dy, .. } if dy != 0 => {
                self.settings_sel = self
                    .settings_sel
                    .saturating_add_signed(dy.signum() as isize)
                    .min(Entry::ALL.len() - 1);
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => {
                self.settings_open(self.settings_sel)
            }
            InputEvent::Key(Key::Char(b)) if b.eq_ignore_ascii_case(&b's') => self.open_storage(),
            _ => {}
        }
    }

    // ---- chat -----------------------------------------------------------------------------------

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
        chat.set_today(self.today());
        chat.set_messages(v);
        chat.scroll_to_first_unread(unread);
        self.quick = None;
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

    /// Today's day number while the node's clock is valid (the day dividers of a chat).
    fn today(&self) -> Option<u32> {
        self.now_unix().map(format::day_of)
    }

    fn refresh(&mut self) {
        // The day dividers follow the clock: set, lost, or a new day (the minute tick passes
        // midnight).
        let today = self.today();
        if let Some(chat) = self.chat.as_mut() {
            chat.set_today(today);
        }
        self.clamp_home_focus();
        self.open_pending_dialog();
        let mut new = Vec::with_capacity(self.cells.len() + 4);
        self.paint(&mut Paint::Collect(&mut new));
        paint::diff(&self.cells, &new, &mut self.dirty);
        self.cells = new;
        if core::mem::take(&mut self.force_full) {
            self.dirty = DirtyList::full();
        }
    }

    fn paint(&self, p: &mut Paint<'_, '_>) {
        if self.splash {
            splash::paint(p, self.status.as_ref());
            return;
        }
        p.cell(
            Rect::SCREEN,
            |h| {
                h.u8(0);
            },
            |c| c.fill_rect(Rect::SCREEN, BG),
        );
        self.paint_status_bar(p);
        if self.pass.active {
            passphrase::paint(self, p);
        } else if let Some(chat) = &self.chat {
            chat::paint(p, chat);
        } else {
            match self.screen {
                Screen::Home => home::paint(self, p),
                Screen::Section(s) => self.paint_section(p, s),
            }
        }
        if self.chat.is_none() {
            self.paint_hint(p);
        }
        if let Some(s) = &self.sheet {
            overlay::paint_sheet(p, s);
        }
        if let Some(t) = &self.toast {
            overlay::paint_toast(p, t);
        }
    }

    fn paint_section(&self, p: &mut Paint<'_, '_>, s: Section) {
        let mut right: heapless::String<24> = heapless::String::new();
        let (back, title) = match s {
            Section::Settings => match (&self.edit, self.settings_page) {
                (Some(ed), _) => (ed.back(), ed.title()),
                (None, Some(e)) => ("Settings", e.title()),
                (None, None) => ("Home", s.title()),
            },
            Section::Radio if self.radio.packets => {
                right = fmt!(24, "{} packets", self.packets.len());
                ("Radio", "Packet log")
            }
            Section::Radio => {
                if let Some(st) = &self.status {
                    right = fmt!(24, "{}", st.radio.preset.as_deref().unwrap_or(""));
                }
                ("Home", s.title())
            }
            _ => ("Home", s.title()),
        };
        let pills = s.is_list().then(|| {
            let ls = &self.lists[s.list_index()];
            (lists::kinds(s), ls.kind, ls.on_pills)
        });
        if s != Section::Storage {
            section::paint_header(
                p,
                &Header {
                    back,
                    title,
                    accent: s.accent(),
                    right: &right,
                    pills,
                },
            );
        }
        match s {
            Section::Chats | Section::Contacts => lists::paint(self, p, s),
            Section::Apps => section::paint_apps(p),
            Section::Radio if self.radio.packets => radio::paint_packets(self, p),
            Section::Radio => radio::paint(self, p),
            Section::Storage => storage::paint(self, p),
            Section::Settings => match (&self.edit, &self.status, self.settings_page) {
                (Some(ed), Some(st), _) => edit::paint(p, ed, st),
                (_, _, Some(_)) => settings::paint_page(self, p),
                (_, _, None) => settings::paint_menu(self, p, self.settings_sel),
            },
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
                    Some(RadioState::Ok) => (4, TEXT2),
                    Some(RadioState::TxOff) => (4, theme::CONTACTS),
                    Some(RadioState::Fault) => (1, ERROR),
                    Some(RadioState::Starting) => (1, DIM),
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
                        widgets::battery_icon(c, 262, 5, b.percent, fill);
                        let t = fmt!(8, "{}%", b.percent);
                        widgets::label_right(c, Face::Small, 318, 0, 20, BATT_LABEL_W, &t, TEXT2);
                    }
                    None => {
                        widgets::label_right(c, Face::Small, 318, 0, 20, BATT_LABEL_W, "--", DIM)
                    }
                }
            },
        );
    }

    fn hint_text(&self) -> heapless::String<64> {
        if self.sheet.is_some() {
            return fmt!(64, "Up/Down move   Enter choose   Bksp cancel");
        }
        if self.pass.active {
            return match self.pass.stage {
                Stage::Show => fmt!(64, "Enter: I wrote it down   Bksp: cancel"),
                Stage::Confirm(_) => fmt!(64, "Type the word   Enter: check   Bksp: erase"),
            };
        }
        match self.screen {
            Screen::Home => {
                if self.quick.is_some() {
                    return fmt!(
                        64,
                        "Enter send   \u{2192} full chat   Bksp on empty: cancel"
                    );
                }
                match self.home_focus {
                    HomeFocus::Tile(_) => {
                        fmt!(64, "Enter open   C O A R S E   \u{2193} recent")
                    }
                    HomeFocus::Strip(k) => {
                        let replyable = home::strip_items(self)
                            .get(k)
                            .is_some_and(|i| i.conv.is_some());
                        if replyable {
                            fmt!(64, "Type to reply   \u{2192} open chat   \u{2191} tiles")
                        } else {
                            fmt!(64, "Enter details   \u{2191} tiles   Bksp tiles")
                        }
                    }
                }
            }
            Screen::Section(Section::Storage) => {
                fmt!(64, "Up/Down move   Enter choose   Bksp back")
            }
            Screen::Section(s) if s.is_list() => {
                let ls = &self.lists[s.list_index()];
                if ls.on_pills {
                    fmt!(64, "\u{2190} \u{2192} filter   \u{2193} list   Enter done")
                } else if ls.filter.is_empty() {
                    fmt!(64, "Enter open   Type to filter   , . kind   Bksp home")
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
            Screen::Section(Section::Radio) if self.radio.packets => {
                fmt!(64, "Up/Down scroll   Space page   Bksp back")
            }
            Screen::Section(Section::Radio) => {
                fmt!(64, "Enter choose   A advert   P packets   Bksp home")
            }
            Screen::Section(Section::Settings) => match (&self.edit, self.settings_page) {
                (Some(ed), _) => fmt!(64, "{}", ed.hint()),
                (None, Some(Entry::Bluetooth)) => {
                    fmt!(64, "Enter: PIN   Up/Down: scroll   Bksp: back")
                }
                (None, Some(_)) if settings::first_edit(&self.info_rows).is_some() => {
                    fmt!(64, "Enter: change   Up/Down: move   Bksp: back")
                }
                (None, Some(_)) => fmt!(64, "Up/Down: scroll   Bksp: back"),
                (None, None) => fmt!(64, "Enter open   S storage   Bksp home"),
            },
            Screen::Section(_) => fmt!(64, "Bksp home"),
        }
    }

    fn paint_hint(&self, p: &mut Paint<'_, '_>) {
        let hint = self.hint_text();
        let accent = match self.screen {
            Screen::Section(s)
                if s.is_list()
                    && !self.lists[s.list_index()].filter.is_empty()
                    && self.sheet.is_none() =>
            {
                Some(s.accent())
            }
            _ => None,
        };
        p.cell(
            HINT,
            |h| {
                h.str(&hint).bool(accent.is_some());
            },
            |c| {
                c.fill_rect(HINT, SURFACE);
                widgets::label(
                    c,
                    Face::Small,
                    8,
                    HINT.y as i32,
                    HINT.h as i32,
                    304,
                    &hint,
                    accent.unwrap_or(TEXT2),
                );
            },
        );
    }
}
