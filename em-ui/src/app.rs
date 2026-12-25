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
//! - Settings is a scrolling menu of pages built from the node's settings
//!   ([`UiNode::setting`]): every setting the node offers has a row, an editor
//!   ([`crate::screens::editor`]) or a toggle, and the confirm sheet its class asks for. The node
//!   checks and applies each change as its CLI would; a refusal shows the node's own words, and a
//!   change that waits for a restart offers "Restart now" (or "Later", which leaves the menu's
//!   "Restart to apply" row). The screen timeout and the brightness come from the node's display
//!   preferences ([`UiNode::display_prefs`]).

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
    AdvertKind, BatterySource, ChannelKind, ConfirmClass, ContactSummary, ConvId, DisplayPrefs,
    IntSpec, Message, MsgId, Name, NodeEvent, NodeStatus, NotReadable, PacketInfo, RadioState,
    Reason, Revisions, SendError, SetError, SetOutcome, SettingId, SettingKind, SettingState,
    SettingValue, SettingsCommand, SettingsError, SettingsLimits, SettingsOutcome, StorageCommand,
    StorageError, StorageJob, StorageState, StorageStatus, UiNode,
};
use crate::paint::{self, Cell, Paint};
use crate::screens::apps::{self, Open};
use crate::screens::chat::{self, Chat, Focus};
use crate::screens::edit::{self, Change};
use crate::screens::editor::{self, Ctx, Ed, Editor, Hit, In, Out};
use crate::screens::home::{self, QuickReply, StripKind};
use crate::screens::lists::{self, ListState};
use crate::screens::overlay::{self, Action, AskKind, DialogKind, MsgPage, Sheet, TOAST_MS, Toast};
use crate::screens::passphrase::{self, PassFlow, Stage, Submit};
use crate::screens::radio::{self, RadioView};
use crate::screens::section::{self, Header};
use crate::screens::settings::{self, Entry, InfoRow, Kind, Page, PageCtx};
use crate::screens::splash;
use crate::screens::storage::{self, RowAction, StorageView};
use crate::screens::sysinfo;
use crate::screens::update;
use crate::text::Face;
use crate::theme::{self, BG, DIM, ERROR, HINT, STATUS, SURFACE, TEXT, TEXT2};
use crate::tz::Tz;
use crate::widgets;

/// Idle time before the backlight goes off, until the node's display preferences say otherwise.
pub const SCREEN_TIMEOUT_MS: u32 = 60_000;
/// Shortest and longest screen timeout the UI applies, whatever the preferences say.
pub const SCREEN_TIMEOUT_RANGE_MS: (u32, u32) = (5_000, 300_000);
/// How long "Saved" stays in the hint bar.
pub const SAVED_FLASH_MS: u32 = 1_500;

/// The Esc byte: an attached keyboard's back key (the T-Deck's own keyboard does not send it).
pub(crate) const ESC: u8 = 0x1B;

/// How long a refusal stays in the hint bar.
pub const REFUSED_FLASH_MS: u32 = 4_000;
/// A held stepper button starts repeating after this long.
pub const HOLD_DELAY_MS: u32 = 500;
/// Then it repeats this often (8 per second).
pub const HOLD_EVERY_MS: u32 = 125;
/// After this long held, each repeat is five steps.
pub const HOLD_FAST_MS: u32 = 2_000;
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
    /// The apps the node offers (hotkey A).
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

#[cfg(feature = "apps")]
pub mod app_api;
#[cfg(any(test, feature = "apps"))]
pub mod app_page;
#[cfg(feature = "apps")]
pub mod back;
#[cfg(feature = "apps")]
pub mod back_rules;
#[cfg(feature = "apps")]
pub(crate) mod cards;
mod files;
pub mod fw;
#[cfg(feature = "apps")]
mod prompt;
pub mod shade;
#[cfg(any(test, feature = "shot"))]
mod shot;
pub mod touch;

/// Text typed in a chat that was closed before it was sent.
struct Draft {
    conv: ConvId,
    /// [`ChannelSummary::tag`](crate::model::ChannelSummary::tag) of a channel.
    tag: Option<u32>,
    text: String,
}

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
    /// The time zone every time on the screen is shown in (from the settings the node offers).
    pub(crate) tz: Tz,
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
    /// The Apps section: what the node offers and the open app.
    pub(crate) apps: apps::AppsView,
    /// The focused menu entry (an index into `menu`).
    pub(crate) settings_sel: usize,
    /// The first visible menu entry.
    pub(crate) menu_top: usize,
    /// The menu entries for this node.
    pub(crate) menu: Vec<Entry>,
    pub(crate) settings_page: Option<Page>,
    pub(crate) info_rows: Vec<InfoRow>,
    pub(crate) info_top: usize,
    /// The focused row of the open page (an index into `info_rows`).
    pub(crate) info_sel: usize,
    /// The open settings editor.
    pub(crate) edit: Option<Editor>,
    /// Every setting the node offers, as last read.
    pub(crate) settings_states: settings::States,
    /// [`UiNode::settings_rev`] when the settings were read.
    settings_rev: Option<u32>,
    /// Read the settings again at the next sync.
    settings_dirty: bool,
    /// The node has no generic settings: the name, radio, TX power and restart go through
    /// [`UiNode::settings_command`].
    legacy: bool,
    /// Legacy nodes: a saved change waits for a restart; `Some(true)` for a radio change.
    legacy_restart: Option<bool>,
    /// Saved settings wait for a restart.
    restart_pending: bool,
    /// How many settings show a pending value.
    pending_count: u8,
    /// The setting whose change the node is applying, until its result arrives.
    settings_wait: Option<SettingId>,
    /// List changes still to send, one per call (the find allow list).
    list_queue: Vec<(bool, crate::model::KeyPrefix)>,
    /// The node's display preferences.
    display: DisplayPrefs,
    /// The brightness preview last sent to the node.
    preview_sent: Option<u8>,
    /// A held stepper button.
    hold: Option<Hold>,
    /// A short message in the hint bar: text, error, until.
    flash: Option<(heapless::String<80>, bool, u32)>,
    reveal_until: Option<u32>,
    chat: Option<Chat>,
    /// What was typed and not sent in the chat that was closed last.
    draft: Option<Draft>,
    sheet: Option<Sheet>,
    /// The quick settings shade, while it is open.
    shade: Option<shade::Shade>,
    pub(crate) toast: Option<Toast>,
    /// The firmware-update state: the node's view and the sheet over the screen.
    pub(crate) fw: fw::Fw,
    pub(crate) storage: StorageStatus,
    pub(crate) storage_view: Option<StorageView>,
    /// The Files page over the Storage section, while it is open.
    pub(crate) files: Option<crate::screens::files::Files>,
    storage_back: Screen,
    pub(crate) pass: PassFlow,
    /// The user deleted the backup that is being written: how it ends is no news.
    backup_deleted: bool,
    /// The backup that is being written is complete, whatever happens to the card after that.
    backup_saved: bool,
    /// The page about an app that ended, while it is up.
    #[cfg(any(test, feature = "apps"))]
    app_page: Option<app_page::AppPage>,
    /// See [`back_rules::Sight::changes`].
    #[cfg(feature = "apps")]
    changes: u32,
    /// The page that asks the owner to confirm a message an app wants to send.
    #[cfg(feature = "apps")]
    prompt: Option<alloc::boxed::Box<crate::screens::sendpage::Prompt>>,
    /// The app that has the screen, while one does: nobody sees the rest of the UI.
    #[cfg(any(test, feature = "apps"))]
    app: Option<app_page::Running>,
    #[cfg(any(test, feature = "apps"))]
    after_app: app_page::AfterApp,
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
        SendError::NoPath => "No path known.",
        SendError::Expired => "Too old. Use Send as new.",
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

/// Whether the card is busy with a backup.
fn backing(s: StorageState) -> bool {
    matches!(
        s,
        StorageState::Working {
            what: StorageJob::Backup,
            ..
        }
    )
}

fn deadline_passed(now: u32, d: u32) -> bool {
    (now.wrapping_sub(d) as i32) >= 0
}

/// A stepper button held down on the touchscreen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hold {
    /// The button.
    pub(crate) hit: Hit,
    /// When the finger went down.
    pub(crate) down_ms: u32,
    /// When it repeats next.
    pub(crate) next_ms: u32,
    /// Repeats so far (a hold that repeated is not also a tap).
    pub(crate) fired: u32,
}

/// The settings a node without the generic settings lets the screen edit: the name, the radio,
/// the TX power in the board's range, and restart.
fn legacy_states(s: &NodeStatus, lim: SettingsLimits) -> settings::States {
    let mk = |id: SettingId, kind: Option<SettingKind>, value: SettingValue| {
        let mut desc = id.base_desc();
        if let Some(k) = kind {
            desc.kind = k;
        }
        (
            id,
            SettingState {
                desc,
                value,
                pending: None,
            },
        )
    };
    let tx = SettingKind::Int(IntSpec {
        min: i32::from(lim.tx_min_dbm),
        max: i32::from(lim.tx_max_dbm.max(lim.tx_min_dbm)),
        step: 1,
        coarse: 0,
        unit: "dBm",
        special: &[],
        log_steps: &[],
    });
    alloc::vec![
        mk(SettingId::Name, None, SettingValue::Text(s.name.clone())),
        mk(
            SettingId::Radio,
            None,
            SettingValue::Radio(edit::params_of(s))
        ),
        mk(
            SettingId::TxPower,
            Some(tx),
            SettingValue::Int(i32::from(s.radio.tx_dbm))
        ),
        mk(SettingId::Restart, None, SettingValue::Action),
    ]
}

/// The older settings command for a change, on a node without the generic settings.
fn legacy_command(id: SettingId, v: &SettingValue) -> Option<SettingsCommand> {
    Some(match (id, v) {
        (SettingId::Name, SettingValue::Text(n)) => SettingsCommand::SetName(n.clone()),
        (SettingId::Radio, SettingValue::Radio(r)) => SettingsCommand::SetRadio(*r),
        (SettingId::TxPower, SettingValue::Int(d)) => {
            SettingsCommand::SetTxPower((*d).clamp(i8::MIN as i32, i8::MAX as i32) as i8)
        }
        (SettingId::Restart, SettingValue::Action) => SettingsCommand::Restart,
        _ => return None,
    })
}

/// An older settings result in the generic terms.
fn legacy_result(
    id: SettingId,
    r: Result<SettingsOutcome, SettingsError>,
) -> Result<SetOutcome, SetError> {
    match r {
        Ok(SettingsOutcome::Saved) => Ok(SetOutcome::Applied),
        Ok(SettingsOutcome::RestartNeeded) => Ok(SetOutcome::RestartPending),
        Ok(SettingsOutcome::Restarting) => Ok(SetOutcome::Restarting),
        Err(SettingsError::Busy) => Err(SetError::Busy),
        Err(SettingsError::Unavailable) => Err(SetError::Unavailable),
        Err(SettingsError::Refused) => Err(SetError::Refused(Reason::from_str_lossy(
            if id == SettingId::Name {
                editor::NAME_RULE
            } else {
                "The node refused the value."
            },
        ))),
    }
}

/// The words of a failed change.
fn set_error_reason(e: &SetError) -> Reason {
    match e {
        SetError::Busy => Reason::from_str_lossy("Busy. Try again."),
        SetError::Unavailable => Reason::from_str_lossy("Not available now."),
        SetError::Invalid(r) | SetError::Refused(r) => *r,
    }
}

/// Where a tap on the mark of an app in the background is one on it: from the left edge to here, the
/// name included.
#[cfg(feature = "apps")]
const APP_MARK_END: u16 = 128;

/// Draws the name in the status bar with the mark of an app in the background beside it: letters in a
/// frame, not a colour alone.
#[cfg(feature = "apps")]
fn draw_app_mark(c: &mut Canvas<'_>, name: &str) {
    widgets::label(c, Face::BodyBold, 8, 0, 20, 84, name, TEXT);
    let r = Rect::new(97, 3, 30, 14);
    widgets::outline(c, r, theme::APPS);
    widgets::label_center(c, Face::Small, r, back::MARK, TEXT);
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
            apps: apps::AppsView::new(),
            settings_sel: 0,
            menu_top: 0,
            menu: Vec::new(),
            settings_page: None,
            info_rows: Vec::new(),
            info_top: 0,
            info_sel: 0,
            edit: None,
            tz: Tz::UTC,
            settings_states: Vec::new(),
            settings_rev: None,
            settings_dirty: false,
            legacy: true,
            legacy_restart: None,
            restart_pending: false,
            pending_count: 0,
            settings_wait: None,
            list_queue: Vec::new(),
            display: DisplayPrefs::default(),
            preview_sent: None,
            hold: None,
            flash: None,
            reveal_until: None,
            chat: None,
            draft: None,
            sheet: None,
            shade: None,
            toast: None,
            fw: fw::Fw::default(),
            storage: StorageStatus::default(),
            storage_view: None,
            files: None,
            storage_back: Screen::Home,
            pass: PassFlow::new(),
            backup_deleted: false,
            backup_saved: false,
            #[cfg(any(test, feature = "apps"))]
            app_page: None,
            #[cfg(feature = "apps")]
            changes: 0,
            #[cfg(feature = "apps")]
            prompt: None,
            #[cfg(any(test, feature = "apps"))]
            app: None,
            #[cfg(any(test, feature = "apps"))]
            after_app: app_page::AfterApp::default(),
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
        self.files_service(node);
        if changed(|r| r.contacts) {
            self.reload_contacts(node);
        }
        if changed(|r| r.channels) {
            self.reload_channels(node);
        }
        if changed(|r| r.packets) {
            self.reload_packets(node);
        }
        // Settings: the outcome of a change first (it may close an editor), then the values.
        while let Some(r) = node.take_setting_result() {
            self.setting_result(node, r.id, r.result);
        }
        if changed(|r| r.status)
            || self.settings_dirty
            || self.settings_rev != Some(node.settings_rev())
        {
            self.reload_settings(node);
        }
        // Message history is re-read only when the open conversation itself changed (its summary
        // in `reload_convs`, or a NewMessage / Delivery event for it): the messages revision is
        // global, so other conversations' traffic must not reload the open one.
        self.revs = Some(revs);
        self.loaded = true;
        while let Some(ev) = node.take_event() {
            self.on_event(node, ev);
        }
        if self.settings_dirty {
            self.reload_settings(node);
        }
        self.fw_sync(node);
        self.expire();
        self.sync_preview(node);
        self.service_apps(node);
        #[cfg(any(test, feature = "apps"))]
        self.read_uncovered(node);
        self.refresh();
    }

    /// Handles one key, trackball, click or touch event.
    pub fn input(&mut self, ev: InputEvent, node: &mut dyn UiNode, now_ms: u32) {
        self.input_event(ev, node, now_ms);
        // A key or a tap on the Files page may have asked for a list (Back, Enter): it goes out
        // now, not at the next `sync`, which comes only when the node signals a change.
        if self.files.is_some() {
            self.files_service(node);
            self.refresh();
        }
    }

    fn input_event(&mut self, ev: InputEvent, node: &mut dyn UiNode, now_ms: u32) {
        self.set_now(now_ms);
        self.expire();
        #[cfg(any(test, feature = "apps"))]
        if self.ignores_after_app(ev) {
            self.refresh();
            return;
        }
        #[cfg(feature = "apps")]
        if self.card_gate_blocks(ev) {
            self.refresh();
            return;
        }
        if let InputEvent::Touch { x, y, phase } = ev {
            self.touch_input(x, y, phase, node);
            if self.settings_dirty {
                self.reload_settings(node);
            }
            self.sync_preview(node);
            self.service_apps(node);
            #[cfg(any(test, feature = "apps"))]
            self.read_uncovered(node);
            self.refresh();
            return;
        }
        // A key or trackball event cancels a gesture and starts the palm lockout.
        self.last_key_ms = Some(now_ms);
        self.gesture = None;
        if !self.screen_on {
            self.wake(node);
            self.service_apps(node);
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
        if self.settings_dirty {
            self.reload_settings(node);
        }
        self.sync_preview(node);
        self.service_apps(node);
        #[cfg(any(test, feature = "apps"))]
        self.read_uncovered(node);
        self.refresh();
    }

    /// Turns the screen back on after the idle timeout; the waking input is otherwise swallowed.
    fn wake(&mut self, node: &mut dyn UiNode) {
        self.screen_on = true;
        self.last_input_ms = self.now_ms;
        self.force_full = true;
        #[cfg(feature = "apps")]
        self.card_relight();
        // Messages that arrived while dark stay unread; the reader is looking now.
        if self.chat_covered() {
            return;
        }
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
    pub fn tick(&mut self, node: &mut dyn UiNode, now_ms: u32) {
        self.set_now(now_ms);
        self.expire();
        self.run_hold();
        self.sync_preview(node);
        self.service_apps(node);
        #[cfg(any(test, feature = "apps"))]
        self.read_uncovered(node);
        self.files_service(node);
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
        if let Some(t) = &self.toast
            && !self.app_covers()
        {
            offer(t.until_ms);
        }
        #[cfg(any(test, feature = "apps"))]
        if let Some(d) = self.app_notice_deadline() {
            offer(d);
        }
        if let Some(d) = self.fw_deadline() {
            offer(d);
        }
        if let Some(d) = self.files.as_ref().and_then(|f| f.answer_deadline()) {
            offer(d);
        }
        if let Some(r) = self.reveal_until {
            offer(r);
        }
        if let Some((_, _, until)) = &self.flash {
            offer(*until);
        }
        if let Some(h) = &self.hold {
            offer(h.next_ms);
        }
        if self.apps_visible()
            && let Some(Open::SystemInfo(st)) = &self.apps.open
            && let Some(d) = st.deadline()
        {
            offer(d);
        }
        #[cfg(feature = "apps")]
        if let Some(d) = self.card_deadline() {
            offer(d);
        }
        if self.screen_on {
            offer(self.last_input_ms.wrapping_add(self.screen_timeout_ms()));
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

    /// The app whose page is open in the Apps section (it stays open while another section is
    /// shown), if any.
    pub fn app_open(&self) -> Option<crate::screens::apps::BuiltIn> {
        self.apps.open.as_ref().map(Open::id)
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

    /// The open Settings page, if any.
    pub fn settings_page(&self) -> Option<Page> {
        self.settings_page
    }

    /// Test hook: the open settings editor, mutably.
    #[cfg(test)]
    pub(crate) fn editor_mut(&mut self) -> Option<&mut Editor> {
        self.edit.as_mut()
    }

    /// Test hook: the hint bar's message, if one shows.
    #[cfg(test)]
    pub(crate) fn flash_ref(&self) -> Option<(&str, bool)> {
        self.flash.as_ref().map(|f| (f.0.as_str(), f.1))
    }

    /// Test hook: the hint bar text.
    #[cfg(test)]
    pub(crate) fn hint_for_test(&self) -> heapless::String<80> {
        self.hint_text()
    }

    /// Test hook: the hold-repeat state.
    #[cfg(test)]
    pub(crate) fn hold_ref(&self) -> Option<Hold> {
        self.hold
    }

    /// The node status the screen shows, once read.
    pub fn node_status(&self) -> Option<&NodeStatus> {
        self.status.as_ref()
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
        // One that comes while an app has the screen waits until the app is gone.
        if self
            .toast
            .as_ref()
            .is_some_and(|t| deadline_passed(now, t.until_ms))
            && !self.app_covers()
        {
            self.toast = None;
        }
        if self.reveal_until.is_some_and(|r| deadline_passed(now, r)) {
            self.reveal_until = None;
            self.rebuild_info();
        }
        if self
            .flash
            .as_ref()
            .is_some_and(|f| deadline_passed(now, f.2))
        {
            self.flash = None;
        }
        // A held button keeps the screen awake, and so does a decision that would otherwise
        // run out unseen (two minutes at most).
        if self.hold.is_some() || self.fw_holds_screen() {
            self.last_input_ms = now;
        }
        if self.screen_on
            && deadline_passed(
                now,
                self.last_input_ms.wrapping_add(self.screen_timeout_ms()),
            )
        {
            self.screen_on = false;
            self.hold = None;
            self.shade = None;
            // Whatever lights the screen again (a key, a message, the update), a page that asks
            // to confirm something starts its quiet time anew.
            #[cfg(feature = "apps")]
            if let Some(p) = self.prompt.as_mut() {
                p.dark();
            }
            #[cfg(feature = "apps")]
            {
                self.app_hold_over();
                self.press_changes();
            }
            // A brightness preview ends with the screen: the editor closes unsaved, as Cancel
            // does, and the next preview sync goes back to the saved brightness.
            if self
                .edit
                .as_ref()
                .is_some_and(|e| e.id == SettingId::Brightness)
            {
                self.edit = None;
            }
        }
    }

    /// An app has the screen: nothing of the UI is seen.
    fn app_covers(&self) -> bool {
        #[cfg(any(test, feature = "apps"))]
        let covers = self.app.is_some();
        #[cfg(not(any(test, feature = "apps")))]
        let covers = false;
        covers
    }

    /// An app, or the page about its end, lies over the open chat: its messages are not read.
    fn chat_covered(&self) -> bool {
        #[cfg(any(test, feature = "apps"))]
        let covered = self.app.is_some() || self.app_page.is_some();
        #[cfg(not(any(test, feature = "apps")))]
        let covered = false;
        covered
    }

    // ---- reading the node ---------------------------------------------------------------------

    fn reload_status(&mut self, node: &dyn UiNode) {
        let s = node.status();
        self.clock = s.clock.map(|t| (t, self.now_ms));
        self.status_at_ms = self.now_ms;
        let advert = radio::advert_available(&s);
        self.status = Some(s);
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
        let full = self.storage.full;
        // A notice about the card that is no longer true goes.
        self.dialog_pending.take_if(|k| match k {
            DialogKind::ChannelReplaced => false,
            DialogKind::Unreadable(NotReadable::Full) => !full && (old.full || o != n),
            _ => o != n,
        });
        // Only a higher count is a new file.
        self.backup_saved |= backing(o) && self.storage.backups > old.backups;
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
                StorageState::NotWritable => Some(DialogKind::NotWritable),
                _ => None,
            };
            if let Some(k) = dialog {
                self.notify_card(k);
            }
            if backing(o) && !backing(n) {
                let saved = core::mem::take(&mut self.backup_saved);
                if core::mem::take(&mut self.backup_deleted) {
                    // "Backup deleted" was shown when the user chose it.
                } else if !saved {
                    if self.pass.active {
                        // The words are of a file that is gone. The user may be writing them down
                        // while the screen is dark.
                        self.pass.wipe();
                        self.sheet = None;
                        self.light_up();
                    }
                    let why = if self.storage.backup_full {
                        "Card full. Nothing was saved."
                    } else {
                        "Nothing was saved."
                    };
                    self.show_toast(None, "Backup failed", why, true);
                } else if !self.pass.active {
                    self.show_toast(None, "Backup saved", "", false);
                }
            }
        }
        // Said once, when the card gets full: it stays full until there is room again.
        if full && !old.full {
            self.notify_card(DialogKind::Unreadable(NotReadable::Full));
        }
    }

    /// Has a dialog about the card open next. The Storage screen says the same in its own words.
    fn notify_card(&mut self, kind: DialogKind) {
        if self.storage_view.is_none() {
            self.notify(kind);
        }
    }

    /// Has a dialog open next, unless a more serious one waits.
    fn notify(&mut self, kind: DialogKind) {
        if self.dialog_pending.is_none_or(|k| k.rank() <= kind.rank()) {
            self.dialog_pending = Some(kind);
        }
    }

    fn clamp_storage_sel(&mut self) {
        if let Some(v) = self.storage_view {
            let n = storage::layout(&self.storage, v.include_identity, v.sel, self.tz)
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
            && !self.app_covers()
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
        self.drop_replaced();
        self.update_chat_meta();
    }

    /// [`ChannelSummary::tag`](crate::model::ChannelSummary::tag) of the channel `conv` goes to.
    fn conv_tag(&self, conv: ConvId) -> Option<u32> {
        let ConvId::Channel(i) = conv else {
            return None;
        };
        self.channels.iter().find(|c| c.idx == i).map(|c| c.tag)
    }

    /// Whether the slot of `conv` holds another channel than the one with `tag`. A slot that is
    /// empty takes no text, so it does not count.
    fn replaced(&self, conv: ConvId, tag: Option<u32>) -> bool {
        self.conv_tag(conv).is_some_and(|t| tag != Some(t))
    }

    /// Ends what the user was writing to a channel whose slot holds another one now: it must not
    /// go there. The dialog takes the keys, so that nothing still being typed acts elsewhere.
    fn drop_replaced(&mut self) {
        let chat = self.chat.as_ref().map(|c| (c.conv, c.tag));
        let quick = self.quick.as_ref().map(|q| (q.conv, q.tag));
        let draft = self.draft.as_ref().map(|d| (d.conv, d.tag));
        if draft.is_some_and(|(c, t)| self.replaced(c, t)) {
            self.draft = None;
        }
        if chat.is_some_and(|(c, t)| self.replaced(c, t)) {
            self.chat = None;
            if matches!(self.sheet, Some(Sheet::Message { .. } | Sheet::Ask { .. })) {
                self.sheet = None;
            }
        } else if quick.is_some_and(|(c, t)| self.replaced(c, t)) {
            self.quick = None;
        } else {
            return;
        }
        self.gesture = None;
        self.notify(DialogKind::ChannelReplaced);
    }

    /// Before a text goes out: the channels may have changed since the last [`Ui::sync`].
    fn check_channels(&mut self, node: &dyn UiNode) {
        let read = self.revs.map(|r| r.channels);
        if read.is_some_and(|r| r != node.revisions().channels) {
            self.reload_channels(node);
        }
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

    /// Rebuilds the menu and the rows of the open Settings page (none while the menu shows).
    fn rebuild_info(&mut self) {
        // Overwrite a PIN that was shown before the rows are replaced.
        settings::wipe_pin(&mut self.info_rows);
        let old = self.menu.get(self.settings_sel).copied();
        let built = self.status.as_ref().map(|status| {
            let cx = PageCtx {
                status,
                states: &self.settings_states,
                reveal: self.reveal_until.is_some(),
                restart_pending: self.restart_pending,
            };
            let menu = settings::menu(&cx, self.pending_count);
            let rows = match self.settings_page {
                Some(p) => settings::build(p, &cx),
                None => Vec::new(),
            };
            (menu, rows)
        });
        let Some((menu, rows)) = built else {
            self.info_rows = Vec::new();
            self.menu = Vec::new();
            return;
        };
        self.menu = menu;
        self.info_rows = rows;
        // Keep the focus on the same entry when the restart row comes or goes.
        if let Some(i) = old.and_then(|o| {
            self.menu
                .iter()
                .position(|e| *e == o || matches!((e, o), (Entry::Restart(_), Entry::Restart(_))))
        }) {
            self.settings_sel = i;
        }
        self.settings_sel = self.settings_sel.min(self.menu.len().saturating_sub(1));
        self.menu_keep_visible();
        let Some(page) = self.settings_page else {
            return;
        };
        let area = settings::rows_area(page);
        let on_focus = self
            .info_rows
            .get(self.info_sel)
            .is_some_and(|r| r.kind.focusable());
        if !on_focus {
            self.info_sel = settings::first_focus(&self.info_rows).unwrap_or(0);
        }
        let max = settings::max_top(&self.info_rows, area);
        self.info_top = self.info_top.min(max);
        if self
            .info_rows
            .get(self.info_sel)
            .is_some_and(|r| r.kind.focusable())
        {
            self.info_top = settings::top_for(&self.info_rows, self.info_top, self.info_sel, area);
        }
    }

    fn menu_keep_visible(&mut self) {
        let max = self.menu.len().saturating_sub(settings::MENU_ROWS);
        if self.settings_sel < self.menu_top {
            self.menu_top = self.settings_sel;
        } else if self.settings_sel >= self.menu_top + settings::MENU_ROWS {
            self.menu_top = self.settings_sel + 1 - settings::MENU_ROWS;
        }
        self.menu_top = self.menu_top.min(max);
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
            NodeEvent::Detail { id } => self.refresh_message_sheet(node, id),
            NodeEvent::Delivery { id, .. } => {
                self.refresh_message_sheet(node, id);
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
            NodeEvent::Settings(r) => self.on_legacy_settings(node, r),
        }
    }

    /// A node without the generic settings finished the change it was applying.
    fn on_legacy_settings(
        &mut self,
        node: &mut dyn UiNode,
        r: Result<SettingsOutcome, SettingsError>,
    ) {
        if !self.legacy {
            return;
        }
        let Some(id) = self.settings_wait else {
            return;
        };
        self.setting_result(node, id, legacy_result(id, r));
    }

    fn on_new_message(&mut self, node: &mut dyn UiNode, conv: ConvId, id: crate::model::MsgId) {
        // Wake on message: only while no phone app is connected (it shows the message itself).
        if !self.screen_on
            && self.display.wake_on_message
            && self.status.as_ref().is_some_and(|s| !s.ble.connected)
            && node.message(id).is_some_and(|m| !m.outgoing)
        {
            self.light_up();
        }
        if self.chat.as_ref().is_some_and(|c| c.conv == conv) {
            self.reload_chat(node);
            // A message of our own (sent from the phone app) is not "new" to the reader.
            let own = node.message(id).is_some_and(|m| m.outgoing);
            let covered = self.chat_covered();
            if let Some(chat) = self.chat.as_mut() {
                if chat.pinned() && self.screen_on && !covered {
                    node.mark_read(conv);
                } else if !own {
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
            shown_ms: self.now_ms,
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
        // A firmware sheet takes every key: nothing under it may act.
        if self.fw.sheet.is_some() {
            self.fw_sheet_input(ev, node);
            return;
        }
        #[cfg(any(test, feature = "apps"))]
        if self.close_app_page() {
            #[cfg(feature = "apps")]
            self.card_page_closed(node);
            return;
        }
        // While a quick reply is being typed the keys belong to it: a toast that pops up must
        // not turn Enter into "open the toast's chat" or Backspace into "dismiss". The same goes
        // for text in the open chat: there a key only dismisses the toast, and then acts.
        if self.quick.is_none()
            && self.shade.is_none()
            && let Some(t) = &self.toast
            && let Some(conv) = t.conv
        {
            match ev {
                InputEvent::Key(_) if self.drafting() => self.toast = None,
                InputEvent::Click if self.drafting() => {}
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
        if matches!(ev, InputEvent::Key(Key::Char(b'q' | b'Q'))) && self.shade_key_ok() {
            self.open_shade();
        } else if self.sheet.is_some() {
            self.sheet_input(ev, node);
        } else if self.shade.is_some() {
            self.shade_input(ev, node);
        } else if self.pass.active {
            self.pass_input(ev, node);
        } else if self.chat.is_some() {
            self.chat_input(ev, node);
        } else if ev == InputEvent::Key(Key::Other(ESC)) && self.esc_goes_back() {
            self.go_back();
        } else {
            match self.screen {
                Screen::Home => self.home_input(ev, node),
                Screen::Section(Section::Storage) => self.storage_input(ev, node),
                Screen::Section(s) if s.is_list() => self.list_input(s, ev, node),
                Screen::Section(Section::Radio) => self.radio_input(ev),
                Screen::Section(Section::Settings) => self.settings_input(ev, node),
                Screen::Section(_) => self.apps_input(ev, node),
            }
        }
    }

    /// Opens the sheet of message `msg` on `page`, with what the node says about its path or
    /// repeats.
    pub(crate) fn open_message_sheet(&mut self, msg: Message, page: MsgPage, node: &dyn UiNode) {
        let detail = node.message_detail(msg.id).map(Box::new);
        self.sheet = Some(Sheet::Message {
            msg: Box::new(msg),
            sel: 0,
            tz: self.tz,
            page,
            detail,
        });
    }

    /// An open message sheet of `id` takes the message and its detail as they are now.
    fn refresh_message_sheet(&mut self, node: &dyn UiNode, id: MsgId) {
        if let Some(Sheet::Message {
            msg, detail, sel, ..
        }) = self.sheet.as_mut()
            && msg.id == id
        {
            if let Some(m) = node.message(id) {
                **msg = m;
            }
            *detail = node.message_detail(id).map(Box::new);
            let s = *sel;
            if let Some(sh) = self.sheet.as_mut() {
                sh.set_sel(s);
            }
        }
    }

    /// Resends an own message as it was.
    fn do_resend(&mut self, node: &mut dyn UiNode, msg: &Message) {
        match node.resend(msg.id) {
            Ok(()) => {
                self.reload_chat(node);
                self.show_toast(None, "Sent again", "", false);
            }
            Err(e) => self.show_toast(None, "Resend failed", send_error_text(e), true),
        }
    }

    /// Sends the text of an own message as a new message.
    fn do_send_new(&mut self, node: &mut dyn UiNode, msg: &Message) {
        self.check_channels(node);
        if self.chat.is_none() {
            return;
        }
        match node.send_text(msg.conv, &msg.text) {
            Ok(_) => self.reload_chat(node),
            Err(e) => self.show_toast(None, "Send failed", send_error_text(e), true),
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
                let sheet_action = sheet.chosen();
                match sheet_action {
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
                    Action::MsgPage => {
                        if let Sheet::Message { msg, page, .. } = sheet {
                            let next = match page {
                                MsgPage::Info => MsgPage::Detail,
                                MsgPage::Detail => MsgPage::Info,
                            };
                            self.open_message_sheet(*msg, next, node);
                        }
                    }
                    Action::Keep => self.sheet = Some(sheet),
                    Action::Resend | Action::SendNew | Action::Trace => {
                        if let Sheet::Message { msg, detail, .. } = sheet {
                            let kind = match sheet_action {
                                Action::Resend => AskKind::Resend,
                                Action::SendNew => AskKind::SendNew,
                                _ => AskKind::Trace,
                            };
                            let who = overlay::asks_who(kind, &msg);
                            if kind == AskKind::Trace
                                || who
                                || overlay::needs_ask(&msg, detail.as_deref())
                            {
                                let to = who.then(|| {
                                    self.reload_convs(node);
                                    self.conv_name(msg.conv)
                                });
                                self.sheet = Some(Sheet::Ask {
                                    kind,
                                    msg,
                                    // Cancel is highlighted: a stray Enter sends nothing.
                                    sel: 1,
                                    to,
                                });
                            } else if kind == AskKind::Resend {
                                self.do_resend(node, &msg);
                            } else {
                                self.do_send_new(node, &msg);
                            }
                        }
                    }
                    Action::AskYes => {
                        if let Sheet::Ask { kind, msg, .. } = sheet {
                            match kind {
                                AskKind::Resend => self.do_resend(node, &msg),
                                AskKind::SendNew => self.do_send_new(node, &msg),
                                AskKind::Trace => {
                                    let id = msg.id;
                                    match node.trace(id) {
                                        Ok(()) => {
                                            self.open_message_sheet(*msg, MsgPage::Detail, node)
                                        }
                                        Err(e) => self.show_toast(
                                            None,
                                            "Trace failed",
                                            send_error_text(e),
                                            true,
                                        ),
                                    }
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
                        self.backup_deleted = backing(self.storage.state);
                        if self.storage_cmd(node, StorageCommand::DeleteBackup) {
                            self.show_toast(None, "Backup deleted", "", false);
                        } else {
                            self.backup_deleted = false;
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
                    #[cfg(feature = "apps")]
                    Action::Card(i) => {
                        if let Sheet::Card { dialog, .. } = sheet {
                            self.card_dialog_do(*dialog, i);
                        }
                    }
                    Action::Close => {
                        // Cancelling a question goes back to the message it was about.
                        if let Sheet::Ask { kind, msg, .. } = sheet {
                            let page = if kind == AskKind::Trace {
                                MsgPage::Detail
                            } else {
                                MsgPage::Info
                            };
                            self.open_message_sheet(*msg, page, node);
                        }
                    }
                }
            }
            InputEvent::Key(Key::Backspace) => match self.sheet.take() {
                // One step back: the second page returns to the first, a question to its message.
                Some(Sheet::Message {
                    msg,
                    page: MsgPage::Detail,
                    ..
                }) => self.open_message_sheet(*msg, MsgPage::Info, node),
                Some(Sheet::Ask { kind, msg, .. }) => {
                    let page = if kind == AskKind::Trace {
                        MsgPage::Detail
                    } else {
                        MsgPage::Info
                    };
                    self.open_message_sheet(*msg, page, node);
                }
                _ => {}
            },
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
        self.files = None;
        self.dialog_pending = None;
        self.clamp_storage_sel();
    }

    /// Leaves the Storage section for the screen it was opened from.
    fn leave_storage(&mut self) {
        self.storage_view = None;
        self.files = None;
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

    /// Whether Esc is the back key on this screen: on every section and page, but not on Home
    /// (nowhere to go) nor in an open app, which reads Esc itself (the Firmware app).
    fn esc_goes_back(&self) -> bool {
        match self.screen {
            Screen::Home => false,
            Screen::Section(Section::Apps) => self.apps.open.is_none(),
            Screen::Section(_) => true,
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
        } else if self.edit.as_ref().is_some_and(Editor::locked) {
            // Erasing: nothing leaves the screen.
        } else if self.edit.is_some() {
            self.close_editor();
        } else {
            match self.screen {
                Screen::Home => {}
                Screen::Section(Section::Storage) if self.files.is_some() => self.files_back(),
                Screen::Section(Section::Storage) => self.leave_storage(),
                Screen::Section(Section::Settings) if self.settings_page.is_some() => {
                    self.close_settings_page()
                }
                Screen::Section(Section::Radio) if self.radio.packets => self.radio.packets = false,
                #[cfg(feature = "apps")]
                Screen::Section(Section::Apps) if self.card_page_active() => self.card_back(),
                Screen::Section(Section::Apps)
                    if matches!(self.apps.open, Some(Open::Firmware(_))) =>
                {
                    self.fw_back()
                }
                Screen::Section(Section::Apps) if self.apps.open.is_some() => self.apps.open = None,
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
        if self.files.is_some() {
            self.files_input(ev, node);
            return;
        }
        let Some(view) = self.storage_view else {
            return;
        };
        let n = storage::layout(&self.storage, view.include_identity, view.sel, self.tz)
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
        let l = storage::layout(&self.storage, view.include_identity, view.sel, self.tz);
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
            RowAction::Browse => self.files_open_root(node),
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
                self.close_editor();
                self.settings_page = None;
                self.settings_sel = 0;
                self.menu_top = 0;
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
            Section::Apps => {
                self.apps.sel = 0;
                self.apps.top = 0;
                self.apps.open = None;
                self.apps.probe = true;
            }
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
            if s == Section::Settings {
                self.close_editor();
                self.reveal_until = None;
                self.settings_page = None;
                self.rebuild_info();
            }
            if s == Section::Storage {
                self.storage_view = None;
                self.files = None;
            }
            if s == Section::Apps {
                self.apps.open = None;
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
            tag: self.conv_tag(conv),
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
        self.check_channels(node);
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
        // A text kept for this chat stays kept: the reply takes the field.
        let draft = self.draft.take();
        self.open_chat(q.conv, node);
        self.draft = draft;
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

    /// One key or trackball event in the Apps section: the open app's own input, or the list's.
    fn apps_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        #[cfg(feature = "apps")]
        if self.card_input(ev, node) {
            return;
        }
        if matches!(self.apps.open, Some(Open::Firmware(_))) {
            self.fw_page_input(ev, node);
            return;
        }
        if let Some(Open::SystemInfo(_)) = &self.apps.open
            && matches!(ev, InputEvent::Key(Key::Char(b'f' | b'F')))
            && self.fw.view.is_some()
        {
            self.open_firmware();
            return;
        }
        if let Some(Open::SystemInfo(st)) = self.apps.open.as_mut() {
            match st.input(ev) {
                sysinfo::Out::Stay => {}
                sysinfo::Out::Back => self.apps.open = None,
                // Read again at the end of this event.
                sysinfo::Out::Refresh => st.at_ms = None,
            }
            return;
        }
        match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => self.go_home(),
            InputEvent::Key(Key::Backspace) => self.go_home(),
            InputEvent::Ball { dy, .. } if dy != 0 => self.apps.step(dy.signum() as isize),
            InputEvent::Ball { dx, .. } if dx > 0 => self.open_app_row(self.apps.sel),
            InputEvent::Click | InputEvent::Key(Key::Enter) => self.open_app_row(self.apps.sel),
            _ => {}
        }
    }

    /// Opens the app in list row `i`, if there is one. It reads the node at the end of the event.
    pub(crate) fn open_app_row(&mut self, i: usize) {
        if let Some(apps::Row::Built(id)) = self.apps.row(i) {
            self.apps.sel = i;
            self.apps.open = Some(Open::new(id));
            self.fw_follow();
        }
    }

    /// True while an app's page is what the user sees: the Apps section is the screen, with no
    /// chat or passphrase page over it, and the display is on.
    fn apps_visible(&self) -> bool {
        self.screen_on
            && !self.splash
            && self.screen == Screen::Section(Section::Apps)
            && self.chat.is_none()
            && !self.pass.active
    }

    /// The Apps section's reads of the node, at the end of an event: what it offers (once the
    /// section opened), and the open app's page when it is due. Never from a draw.
    fn service_apps(&mut self, node: &mut dyn UiNode) {
        if self.loaded && core::mem::take(&mut self.apps.probe) {
            self.apps.set_offered(apps::offered(node));
            #[cfg(feature = "apps")]
            {
                self.apps.card.rescan = true;
            }
        }
        #[cfg(feature = "apps")]
        {
            if self.loaded {
                self.card_service(node);
            }
            self.back_notice();
        }
        if !self.apps_visible() {
            return;
        }
        let now = self.now_ms;
        let Some(Open::SystemInfo(st)) = &self.apps.open else {
            return;
        };
        if !st.due(now) {
            return;
        }
        let Some(info) = node.system_info() else {
            // The node stopped offering it: back to the list, and ask again what it offers.
            self.apps.open = None;
            self.apps.probe = true;
            return;
        };
        let card = node.storage();
        let (fw, build, up) = match &self.status {
            Some(s) => (
                s.firmware,
                s.build,
                s.uptime_s
                    .saturating_add(now.wrapping_sub(self.status_at_ms) / 1000),
            ),
            None => ("", "", 0),
        };
        let mut rows = sysinfo::build_rows(&info, &card, up, fw, build);
        if let Some(v) = &self.fw.view {
            sysinfo::add_update_link(&mut rows, &update::list_status(v));
        }
        if let Some(Open::SystemInfo(st)) = self.apps.open.as_mut() {
            st.apply(rows, now);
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

    // ---- settings -------------------------------------------------------------------------------

    /// The screen timeout in ms, from the display preferences (kept within 5 to 300 s).
    pub fn screen_timeout_ms(&self) -> u32 {
        self.display
            .screen_off_ms()
            .clamp(SCREEN_TIMEOUT_RANGE_MS.0, SCREEN_TIMEOUT_RANGE_MS.1)
    }

    /// The display preferences the UI applies, as last read from the node.
    pub fn display_prefs(&self) -> DisplayPrefs {
        self.display
    }

    /// Turns the screen on for a message (wake on message); unlike a key, it marks nothing read.
    fn light_up(&mut self) {
        self.screen_on = true;
        self.last_input_ms = self.now_ms;
        self.force_full = true;
        #[cfg(feature = "apps")]
        self.card_relight();
    }

    /// Tells the node the brightness to preview while the brightness editor is open, and ends
    /// the preview when it closes.
    fn sync_preview(&mut self, node: &mut dyn UiNode) {
        let want = self
            .edit
            .as_ref()
            .and_then(Editor::preview)
            .or_else(|| self.shade_preview());
        if want != self.preview_sent {
            node.preview_brightness(want);
            self.preview_sent = want;
        }
    }

    /// Repeats a held stepper button: after [`HOLD_DELAY_MS`], every [`HOLD_EVERY_MS`], five
    /// steps at a time once held for [`HOLD_FAST_MS`].
    fn run_hold(&mut self) {
        let now = self.now_ms;
        for _ in 0..64 {
            let Some(mut h) = self.hold else {
                return;
            };
            if !deadline_passed(now, h.next_ms) {
                return;
            }
            let Some(ed) = self.edit.as_mut() else {
                self.hold = None;
                return;
            };
            let n = if now.wrapping_sub(h.down_ms) >= HOLD_FAST_MS {
                5
            } else {
                1
            };
            let ctx = Ctx {
                contacts: &self.contacts,
            };
            for _ in 0..n {
                let _ = ed.tap(h.hit, ctx);
            }
            h.fired += 1;
            h.next_ms = h.next_ms.wrapping_add(HOLD_EVERY_MS);
            self.hold = Some(h);
            self.last_input_ms = now;
        }
    }

    /// Re-reads every setting the node offers (or, from a node without the generic settings,
    /// the name, radio and TX power it lets the screen edit), the restart state and the display
    /// preferences.
    fn reload_settings(&mut self, node: &dyn UiNode) {
        self.settings_dirty = false;
        let mut v: settings::States = Vec::with_capacity(self.settings_states.len().max(8));
        for &id in SettingId::ALL {
            if let Some(st) = node.setting(id) {
                v.push((id, st));
            }
        }
        // The volume of apps does not come from the node's own settings, and says nothing of them. Beside
        // a node without the generic ones it is left out on purpose, with its page: such a node has no
        // apps.
        self.legacy = v.iter().all(|(id, _)| *id == SettingId::AppVolume);
        if self.legacy {
            if let (Some(lim), Some(st)) = (node.settings_limits(), self.status.as_ref()) {
                v = legacy_states(st, lim);
            }
            self.restart_pending = self.legacy_restart.is_some();
        } else {
            self.restart_pending = node.restart_pending();
        }
        self.pending_count = v
            .iter()
            .filter(|(_, st)| st.pending.is_some())
            .count()
            .min(99) as u8;
        self.settings_states = v;
        self.apply_tz();
        self.display = node.display_prefs();
        self.settings_rev = Some(node.settings_rev());
        // An editor whose setting went away (the node stopped offering it) closes.
        if let Some(id) = self.edit.as_ref().map(|e| e.id)
            && settings::state(&self.settings_states, id).is_none()
            && id != SettingId::FactoryReset
        {
            self.close_editor();
        }
        self.rebuild_info();
    }

    /// Reads the time zone off the settings: the named zone (the manual offset when the node
    /// offers no zone setting) and the manual offset. A change redraws the screen, and the open
    /// chat is laid out again in the new zone and an open message sheet follows it.
    fn apply_tz(&mut self) {
        let int = |id: SettingId| match settings::state(&self.settings_states, id) {
            Some(SettingState {
                value: SettingValue::Int(x),
                ..
            }) => Some(*x),
            _ => None,
        };
        let zone = int(SettingId::TimeZoneName)
            .and_then(|z| u8::try_from(z).ok())
            .unwrap_or(crate::tz::MANUAL);
        let tz = Tz::new(zone, int(SettingId::TimeZone).unwrap_or(0));
        if tz == self.tz {
            return;
        }
        self.tz = tz;
        self.force_full = true;
        // The open chat follows at the next refresh.
        if let Some(Sheet::Message { tz: t, .. }) = self.sheet.as_mut() {
            *t = tz;
        }
    }

    /// The status bar clock: `HH:MM` in the time zone, `--:--` while the node has no clock.
    pub(crate) fn clock_text(&self) -> heapless::String<8> {
        match self.now_unix() {
            Some(t) => format::hhmm(t, self.tz),
            None => fmt!(8, "--:--"),
        }
    }

    /// The time zone the screen shows times in.
    pub fn tz(&self) -> Tz {
        self.tz
    }

    /// A radio change waits for the restart (the restart sheet says the node does not transmit).
    fn radio_pending(&self) -> bool {
        self.legacy_restart == Some(true)
            || settings::state(&self.settings_states, SettingId::Radio)
                .is_some_and(|s| s.pending.is_some())
    }

    /// Leaves the editor; a PIN being typed is wiped.
    pub(crate) fn close_editor(&mut self) {
        if let Some(Editor { ed: Ed::Pin(p), .. }) = self.edit.as_mut() {
            p.wipe();
        }
        self.edit = None;
        self.hold = None;
    }

    /// A short message in the hint bar.
    fn flash_msg(&mut self, text: &str, error: bool, ms: u32) {
        let mut t = heapless::String::<80>::new();
        for ch in text.chars() {
            if t.push(ch).is_err() {
                break;
            }
        }
        self.flash = Some((t, error, self.now_ms.wrapping_add(ms)));
    }

    /// Asks the node whether it would take `v` (no side effect).
    fn check(&self, node: &dyn UiNode, id: SettingId, v: &SettingValue) -> Result<(), SetError> {
        if self.legacy {
            match settings::state(&self.settings_states, id) {
                Some(st) => st.desc.check(v),
                None => Err(SetError::Unavailable),
            }
        } else {
            node.setting_check(id, v)
        }
    }

    /// A value from an editor or a flipped toggle: checked by the node, confirmed on a sheet when
    /// its class asks for one, then sent.
    fn propose(&mut self, node: &mut dyn UiNode, id: SettingId, value: SettingValue) {
        if let Err(e) = self.check(node, id, &value) {
            self.show_refusal(id, &e);
            return;
        }
        let class = settings::state(&self.settings_states, id)
            .map_or(ConfirmClass::None, |s| s.desc.confirm);
        // The node name keeps its "Save name?" sheet.
        let class = match (id, class) {
            (SettingId::Name, ConfirmClass::None) => ConfirmClass::Save,
            (_, c) => c,
        };
        if class == ConfirmClass::None {
            self.submit(node, id, value);
        } else {
            let change = Change::Set {
                id,
                value,
                confirm: class,
            };
            self.sheet = Some(Sheet::Confirm {
                sel: change.default_sel(),
                change,
            });
        }
    }

    /// Shows why a change was not made: in the editor of that setting, else in the hint bar. A picker has
    /// no line for it, so there it is in the hint bar too.
    fn show_refusal(&mut self, id: SettingId, e: &SetError) {
        let why = set_error_reason(e);
        if let Some(ed) = self.edit.as_mut().filter(|ed| ed.id == id) {
            if let Ed::Reset(r) = &mut ed.ed {
                r.erasing = false;
            }
            ed.refusal = Some(why);
            if !matches!(ed.ed, Ed::Choice(_)) {
                return;
            }
        }
        let t = fmt!(80, "Not saved: {}", why.as_str());
        self.flash_msg(&t, true, REFUSED_FLASH_MS);
    }

    /// Sends a change to the node. While an earlier change still waits for the node's answer, a
    /// new one is refused here ("Busy"), so each answer is matched with its change. A list is
    /// sent one entry at a time.
    fn submit(&mut self, node: &mut dyn UiNode, id: SettingId, value: SettingValue) {
        if self.settings_wait.is_some() {
            self.show_refusal(id, &SetError::Busy);
            return;
        }
        if let SettingValue::List(new) = &value {
            let old = match settings::state(&self.settings_states, id).map(|s| &s.value) {
                Some(SettingValue::List(k)) => k.clone(),
                _ => crate::model::KeyList::new(),
            };
            self.list_queue.clear();
            for k in old.iter().filter(|k| !new.contains(k)) {
                self.list_queue.push((false, *k));
            }
            for k in new.iter().filter(|k| !old.contains(k)) {
                self.list_queue.push((true, *k));
            }
            self.send_list_op(node, id);
            return;
        }
        let r = if self.legacy {
            match legacy_command(id, &value) {
                Some(cmd) => node
                    .settings_command(&cmd)
                    .map_err(|e| legacy_result(id, Err(e)).unwrap_err()),
                None => Err(SetError::Unavailable),
            }
        } else {
            node.setting_set(id, &value)
        };
        match r {
            Ok(()) => self.settings_wait = Some(id),
            Err(e) => self.show_refusal(id, &e),
        }
    }

    /// Sends the next queued list change; with none left, the list is done.
    fn send_list_op(&mut self, node: &mut dyn UiNode, id: SettingId) {
        if self.list_queue.is_empty() {
            self.settings_wait = None;
            self.setting_done(id, Ok(SetOutcome::Applied));
            return;
        }
        let (add, key) = self.list_queue.remove(0);
        let r = if add {
            node.setting_list_add(id, key)
        } else {
            node.setting_list_remove(id, key)
        };
        match r {
            Ok(()) => self.settings_wait = Some(id),
            Err(e) => {
                self.list_queue.clear();
                self.settings_dirty = true;
                self.show_refusal(id, &e);
            }
        }
    }

    /// The node answered a change of `id`.
    fn setting_result(
        &mut self,
        node: &mut dyn UiNode,
        id: SettingId,
        r: Result<SetOutcome, SetError>,
    ) {
        if self.settings_wait == Some(id) {
            self.settings_wait = None;
        }
        if r.is_ok() && !self.list_queue.is_empty() {
            self.send_list_op(node, id);
            return;
        }
        if r.is_err() {
            self.list_queue.clear();
        }
        self.setting_done(id, r);
    }

    /// Shows the outcome of a change of `id`.
    fn setting_done(&mut self, id: SettingId, r: Result<SetOutcome, SetError>) {
        self.settings_dirty = true;
        let editing = self.edit.as_ref().is_some_and(|e| e.id == id);
        match r {
            Ok(SetOutcome::Applied) => {
                if editing {
                    self.close_editor();
                }
                let what = if id == SettingId::Name {
                    "Saved. The node has its new name."
                } else {
                    "Saved"
                };
                self.flash_msg(what, false, SAVED_FLASH_MS);
            }
            Ok(SetOutcome::RestartPending) => {
                if editing {
                    self.close_editor();
                }
                let radio = id == SettingId::Radio;
                if self.legacy {
                    self.legacy_restart = Some(self.legacy_restart == Some(true) || radio);
                }
                self.restart_pending = true;
                let change = Change::Restart {
                    radio: radio || self.radio_pending(),
                };
                if self.sheet.is_none() && !self.pass.active {
                    self.sheet = Some(Sheet::Confirm {
                        sel: change.default_sel(),
                        change,
                    });
                } else {
                    self.flash_msg("Saved. Applies after a restart.", false, SAVED_FLASH_MS);
                }
            }
            Ok(SetOutcome::Restarting) => {
                if !(editing && id == SettingId::FactoryReset) {
                    self.close_editor();
                }
                self.show_toast(None, "Restarting", "", false);
            }
            Ok(SetOutcome::PoweringOff) => {
                self.close_editor();
                self.show_toast(None, "Powering off", "", false);
            }
            Err(e) => self.show_refusal(id, &e),
        }
    }

    /// Does a confirmed change.
    fn apply_change(&mut self, change: Change, node: &mut dyn UiNode) {
        match change {
            Change::Set { id, value, .. } => self.submit(node, id, value),
            Change::Action {
                id: SettingId::FactoryReset,
                ..
            } => {
                let name = self.status.as_ref().map_or("", |s| s.name.as_str());
                self.edit = Some(Editor::factory_reset(name));
            }
            Change::Action { id, .. } => self.submit(node, id, SettingValue::Action),
            Change::Restart { .. } => self.submit(node, SettingId::Restart, SettingValue::Action),
            Change::BleOff => self.submit(node, SettingId::Bluetooth, SettingValue::Bool(false)),
            Change::Advert => {
                node.send_advert(AdvertKind::Flood);
                self.close_shade();
            }
        }
    }

    /// Opens Settings menu entry `i`: a page, the Storage section, or the restart question.
    pub(crate) fn settings_open(&mut self, i: usize) {
        let Some(&e) = self.menu.get(i) else {
            return;
        };
        self.settings_sel = i;
        match e {
            Entry::Restart(_) => self.ask_restart(),
            Entry::Page(Page::Storage) => self.open_storage(),
            Entry::Page(p) => self.open_page(p),
        }
    }

    fn ask_restart(&mut self) {
        let change = Change::Restart {
            radio: self.radio_pending(),
        };
        self.sheet = Some(Sheet::Confirm {
            sel: change.default_sel(),
            change,
        });
    }

    /// Opens a Settings page with the focus on its first focusable row.
    pub(crate) fn open_page(&mut self, p: Page) {
        self.settings_page = Some(p);
        self.info_top = 0;
        self.info_sel = usize::MAX;
        self.rebuild_info();
    }

    /// Settings, Bluetooth, with the PIN row focused (from the update page's Bluetooth upload
    /// row, when the PIN must change first).
    pub(crate) fn open_ble_pin(&mut self) {
        self.open_section(Section::Settings);
        self.open_page(Page::Bluetooth);
        if let Some(i) = self
            .info_rows
            .iter()
            .position(|r| r.kind == Kind::Setting(SettingId::BlePin))
        {
            self.info_sel = i;
            self.rebuild_info();
        }
    }

    /// Back from a Settings page: to the page it was opened from, or the menu. A shown PIN is
    /// hidden and wiped.
    fn close_settings_page(&mut self) {
        self.close_editor();
        self.reveal_until = None;
        let from = self.settings_page.take();
        match from.and_then(Page::parent) {
            Some(parent) => {
                self.open_page(parent);
                if let Some(i) = self
                    .info_rows
                    .iter()
                    .position(|r| from.is_some_and(|f| r.kind == Kind::Link(f)))
                {
                    self.info_sel = i;
                    self.rebuild_info();
                }
            }
            None => {
                self.info_top = 0;
                self.rebuild_info();
            }
        }
    }

    /// Shows the PIN for [`PIN_REVEAL_MS`] (Bluetooth page only).
    pub(crate) fn reveal_pin(&mut self) {
        if self.settings_page == Some(Page::Bluetooth)
            && self.status.as_ref().is_some_and(settings::has_pin)
        {
            self.reveal_until = Some(self.now_ms.wrapping_add(PIN_REVEAL_MS));
            self.rebuild_info();
        }
    }

    /// Enter on the open page: the focused row's editor, toggle, action or link.
    pub(crate) fn page_enter(&mut self, node: &mut dyn UiNode) {
        let Some(row) = self.info_rows.get(self.info_sel).cloned() else {
            return;
        };
        if !row.kind.focusable() {
            return;
        }
        if let Some(why) = row.disabled {
            self.flash_msg(why, true, REFUSED_FLASH_MS);
            return;
        }
        let back = self.settings_page.map_or("Settings", Page::title);
        match row.kind {
            Kind::Setting(id) => self.activate_setting(node, id, back),
            Kind::CustomRadio => {
                let current = match settings::state(&self.settings_states, SettingId::Radio)
                    .map(|s| s.pending.as_ref().unwrap_or(&s.value))
                {
                    Some(SettingValue::Radio(r)) => *r,
                    _ => match self.status.as_ref() {
                        Some(s) => edit::params_of(s),
                        None => return,
                    },
                };
                self.edit = Some(Editor::custom_radio(&current, back));
            }
            Kind::Link(Page::Storage) => self.open_storage(),
            Kind::Link(p) => self.open_page(p),
            Kind::ShowPin => self.reveal_pin(),
            Kind::RestartApply => self.ask_restart(),
            _ => {}
        }
    }

    fn activate_setting(&mut self, node: &mut dyn UiNode, id: SettingId, back: &'static str) {
        let Some(st) = settings::state(&self.settings_states, id).cloned() else {
            return;
        };
        let shown = st.pending.clone().unwrap_or_else(|| st.value.clone());
        match (st.desc.kind, shown) {
            (SettingKind::Toggle, SettingValue::Bool(b)) => {
                self.propose(node, id, SettingValue::Bool(!b));
            }
            (SettingKind::Action, _) => match st.desc.confirm {
                ConfirmClass::None => self.submit(node, id, SettingValue::Action),
                confirm => {
                    let change = Change::Action { id, confirm };
                    self.sheet = Some(Sheet::Confirm {
                        sel: change.default_sel(),
                        change,
                    });
                }
            },
            _ => {
                let ctx = Ctx {
                    contacts: &self.contacts,
                };
                self.edit = Editor::open(id, &st, back, ctx);
            }
        }
    }

    /// Up/Down on the open page: to the next focusable row that way, else scroll.
    fn page_step(&mut self, d: isize) {
        let Some(page) = self.settings_page else {
            return;
        };
        let area = settings::rows_area(page);
        let max = settings::max_top(&self.info_rows, area);
        let on_focus = self
            .info_rows
            .get(self.info_sel)
            .is_some_and(|r| r.kind.focusable());
        match settings::next_focus(&self.info_rows, self.info_sel, d).filter(|_| on_focus) {
            Some(i) => {
                self.info_sel = i;
                self.info_top = settings::top_for(&self.info_rows, self.info_top, i, area);
            }
            None => self.info_top = self.info_top.saturating_add_signed(d).min(max),
        }
    }

    /// One key or trackball event for the open editor.
    fn editor_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        let Some(ed) = self.edit.as_mut() else {
            return;
        };
        if ed.locked() {
            return;
        }
        let i = match ev {
            InputEvent::Ball { dx, .. } if dx < 0 => {
                self.close_editor();
                return;
            }
            InputEvent::Ball { dx, .. } if dx > 0 => In::Right,
            InputEvent::Ball { dy, .. } if dy < 0 => In::Up,
            InputEvent::Ball { dy, .. } if dy > 0 => In::Down,
            InputEvent::Click | InputEvent::Key(Key::Enter) => In::Enter,
            InputEvent::Key(Key::Backspace) => In::Back,
            InputEvent::Key(Key::Other(0x09)) => In::Tab,
            InputEvent::Key(Key::Char(b)) => In::Char(b),
            _ => return,
        };
        let ctx = Ctx {
            contacts: &self.contacts,
        };
        let out = ed.input(i, ctx);
        self.editor_out(out, node);
    }

    /// A tap on an editor's touch target.
    pub(crate) fn editor_tap(&mut self, h: Hit, node: &mut dyn UiNode) {
        let Some(ed) = self.edit.as_mut() else {
            return;
        };
        let ctx = Ctx {
            contacts: &self.contacts,
        };
        let out = ed.tap(h, ctx);
        self.editor_out(out, node);
    }

    fn editor_out(&mut self, out: Out, node: &mut dyn UiNode) {
        match out {
            Out::Stay => {}
            Out::Cancel => self.close_editor(),
            Out::Save(v) => {
                if let Some(id) = self.edit.as_ref().map(|e| e.id) {
                    self.propose(node, id, v);
                }
            }
            Out::Erase => {
                if let Some(Editor {
                    ed: Ed::Reset(r), ..
                }) = self.edit.as_mut()
                {
                    r.erasing = true;
                }
                self.submit(node, SettingId::FactoryReset, SettingValue::Action);
            }
        }
    }

    fn settings_input(&mut self, ev: InputEvent, node: &mut dyn UiNode) {
        if self.edit.is_some() {
            self.editor_input(ev, node);
            return;
        }
        if let Some(page) = self.settings_page {
            let area = settings::rows_area(page);
            let max = settings::max_top(&self.info_rows, area);
            // Right opens a row, but never flips a toggle or runs an action.
            let on_focus = self.info_rows.get(self.info_sel).is_some_and(|r| {
                r.kind.focusable()
                    && r.toggle.is_none()
                    && !matches!(
                        r.kind,
                        Kind::Setting(id) if settings::state(&self.settings_states, id)
                            .is_some_and(|s| s.desc.kind == SettingKind::Action)
                    )
            });
            match ev {
                InputEvent::Ball { dx, .. } if dx < 0 => self.close_settings_page(),
                InputEvent::Key(Key::Backspace) => self.close_settings_page(),
                InputEvent::Ball { dx, .. } if dx > 0 && on_focus => self.page_enter(node),
                InputEvent::Ball { dy, .. } if dy != 0 => self.page_step(dy.signum() as isize),
                InputEvent::Click | InputEvent::Key(Key::Enter) => self.page_enter(node),
                InputEvent::Key(Key::Char(b' ')) => {
                    let shown = settings::layout(&self.info_rows, self.info_top, area).len();
                    self.info_top = (self.info_top + shown.max(1)).min(max);
                    // The focus follows onto the new screen.
                    if let Some(&(i, _)) = settings::layout(&self.info_rows, self.info_top, area)
                        .iter()
                        .find(|&&(i, _)| self.info_rows[i].kind.focusable())
                    {
                        self.info_sel = i;
                    }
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
                    .min(self.menu.len().saturating_sub(1));
                self.menu_keep_visible();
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
        self.close_chat();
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
        chat.tag = self.conv_tag(conv);
        chat.set_today(self.today());
        chat.set_messages(v);
        chat.scroll_to_first_unread(unread);
        // The text comes back, the focus stays on the messages: a second Enter must not send it.
        if let Some(d) = self.draft.take_if(|d| d.conv == conv) {
            chat.cursor = d.text.len();
            chat.compose = d.text;
        }
        self.quick = None;
        self.chat = Some(chat);
        self.update_chat_meta();
        if unread > 0 {
            node.mark_read(conv);
        }
    }

    /// Closes the open chat, if there is one. Text that was not sent is kept until the chat is
    /// opened again, or another one closes with text.
    fn close_chat(&mut self) {
        if let Some(c) = self.chat.take()
            && !c.compose.is_empty()
        {
            self.draft = Some(Draft {
                conv: c.conv,
                tag: c.tag,
                text: c.compose,
            });
        }
    }

    /// Whether the open chat's text field holds text: a notice must not take the user from it.
    pub(crate) fn drafting(&self) -> bool {
        self.chat.as_ref().is_some_and(|c| !c.compose.is_empty())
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
                        let m = m.clone();
                        self.open_message_sheet(m, MsgPage::Info, node);
                    }
                }
                // With text in the field it is meant for that.
                InputEvent::Key(Key::Backspace) if !chat.compose.is_empty() => {
                    chat.focus = Focus::Compose;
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
        self.check_channels(node);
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
        let tz = self.tz;
        self.now_unix().map(|t| format::day_of(t, tz))
    }

    fn refresh(&mut self) {
        // The day dividers follow the clock: set, lost, or a new day (the minute tick passes
        // midnight).
        let today = self.today();
        let tz = self.tz;
        if let Some(chat) = self.chat.as_mut() {
            chat.set_tz(tz);
            chat.set_today(today);
        }
        self.fw_pump();
        self.fw_follow();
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
        // The firmware's own page, over the app that asked.
        #[cfg(feature = "apps")]
        if let Some(prompt) = &self.prompt {
            prompt.paint(p, self.now_ms);
            return;
        }
        #[cfg(any(test, feature = "apps"))]
        if let Some(app) = &self.app {
            app.paint(p);
            return;
        }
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
        // Over whatever was open when the app started, except the words of a backup.
        #[cfg(any(test, feature = "apps"))]
        if let Some(page) = self.app_page.as_ref().filter(|_| !self.pass.active) {
            page.paint(p);
        }
        self.paint_shade(p);
        if let Some(s) = &self.sheet {
            overlay::paint_sheet(p, s);
        }
        if let Some(s) = &self.fw.sheet {
            s.paint(p, self.now_ms);
        } else if let Some(t) = &self.toast {
            overlay::paint_toast(p, t);
        }
    }

    fn paint_section(&self, p: &mut Paint<'_, '_>, s: Section) {
        let mut right: heapless::String<24> = heapless::String::new();
        #[cfg(feature = "apps")]
        let card_header = crate::screens::card_apps::header(self);
        #[cfg(feature = "apps")]
        let card_title = card_header
            .as_ref()
            .map(|h| h.1.clone())
            .unwrap_or_default();
        let (back, title) = match s {
            #[cfg(feature = "apps")]
            Section::Apps if card_header.is_some() => {
                right = card_header.map(|h| h.2).unwrap_or_default();
                ("Apps", card_title.as_str())
            }
            Section::Settings => match (&self.edit, self.settings_page) {
                (Some(ed), _) => {
                    right = ed.header_right();
                    (if ed.locked() { "" } else { ed.back }, ed.title())
                }
                (None, Some(p)) => (p.parent().map_or("Settings", Page::title), p.title()),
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
            Section::Apps => match &self.apps.open {
                Some(Open::Firmware(st)) if st.form.is_some() => ("Firmware", "Update settings"),
                Some(o) => ("Apps", o.id().title()),
                None => {
                    right = apps::position(&self.apps);
                    ("Home", s.title())
                }
            },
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
            Section::Apps => apps::paint(self, p),
            Section::Radio if self.radio.packets => radio::paint_packets(self, p),
            Section::Radio => radio::paint(self, p),
            Section::Storage => storage::paint(self, p),
            Section::Settings => match (&self.edit, self.settings_page) {
                (Some(ed), _) => editor::paint(
                    p,
                    ed,
                    Ctx {
                        contacts: &self.contacts,
                    },
                ),
                (None, Some(page)) => settings::paint_page(self, p, page),
                (None, None) => settings::paint_menu(self, p),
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
        // While an update runs the name gives up its right end to the "FW" mark. The "APP" mark of an app
        // in the background stands before that one: the Apps list says that an update runs, too.
        let mark = self.fw_mark();
        #[cfg(feature = "apps")]
        let app = self.apps.card.kept.is_some();
        p.cell(
            r,
            |h| {
                h.str(name).str(&mark);
                #[cfg(feature = "apps")]
                h.bool(app);
            },
            |c| {
                c.fill_rect(r, SURFACE);
                #[cfg(feature = "apps")]
                if app {
                    draw_app_mark(c, name);
                    return;
                }
                let name_w = if mark.is_empty() { 112 } else { 68 };
                widgets::label(c, Face::BodyBold, 8, 0, 20, name_w, name, TEXT);
                if !mark.is_empty() {
                    let col = if mark.ends_with('!') {
                        theme::CONTACTS
                    } else {
                        theme::INFO
                    };
                    widgets::label_right(c, Face::Small, 126, 0, 20, 48, &mark, col);
                }
            },
        );
        let clock = self.clock_text();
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
                    Some(b) => h
                        .u8(1)
                        .u8(b.percent)
                        .u8(b.charging.map_or(2, |c| c as u8))
                        .u8(b.source as u8),
                    None => h.u8(0),
                };
            },
            |c| {
                c.fill_rect(r, SURFACE);
                match batt {
                    Some(b) => {
                        // On USB the reading is not a charge: a full icon in the charging colour
                        // and "USB". Just after USB went away: an empty icon and no figure yet.
                        let (percent, fill, text, colour) = match b.source {
                            BatterySource::External => {
                                (100, theme::CHANNELS, fmt!(8, "USB"), TEXT2)
                            }
                            BatterySource::Settling => (0, TEXT, fmt!(8, "--"), DIM),
                            BatterySource::Cell => {
                                let fill = if b.charging == Some(true) {
                                    theme::CHANNELS
                                } else if b.percent <= 15 {
                                    ERROR
                                } else {
                                    TEXT
                                };
                                (b.percent, fill, fmt!(8, "{}%", b.percent), TEXT2)
                            }
                        };
                        widgets::battery_icon(c, 262, 5, percent, fill);
                        widgets::label_right(
                            c,
                            Face::Small,
                            318,
                            0,
                            20,
                            BATT_LABEL_W,
                            &text,
                            colour,
                        );
                    }
                    None => {
                        widgets::label_right(c, Face::Small, 318, 0, 20, BATT_LABEL_W, "--", DIM)
                    }
                }
            },
        );
    }

    fn hint_text(&self) -> heapless::String<80> {
        if let Some((t, _, _)) = &self.flash
            && self.sheet.is_none()
        {
            return t.clone();
        }
        let s = self.hint_base();
        let mut out = heapless::String::new();
        let _ = out.push_str(&s);
        out
    }

    fn hint_base(&self) -> heapless::String<64> {
        if let Some(s) = &self.fw.sheet {
            return fmt!(64, "{}", s.hint());
        }
        if self.sheet.is_some() {
            return fmt!(64, "Up/Down move   Enter choose   Bksp cancel");
        }
        if self.shade.is_some() {
            return fmt!(64, "Q or Bksp: close the shade");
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
                (None, Some(_)) => match self.info_rows.get(self.info_sel) {
                    Some(r) if !r.kind.focusable() => fmt!(64, "Up/Down: scroll   Bksp: back"),
                    Some(r) if r.disabled.is_some() => {
                        fmt!(64, "Greyed: see why below   Up/Down: move")
                    }
                    Some(r) if r.toggle.is_some() => {
                        fmt!(64, "Enter: switch   Up/Down: move   Bksp: back")
                    }
                    Some(_) if self.settings_page == Some(Page::Danger) => {
                        fmt!(64, "Enter: choose   Up/Down: move   Bksp: back")
                    }
                    Some(r) if matches!(r.kind, Kind::Link(_)) => {
                        fmt!(64, "Enter: open   Up/Down: move   Bksp: back")
                    }
                    Some(r) if r.kind == Kind::ShowPin => {
                        fmt!(64, "Enter: show PIN   Up/Down: move   Bksp: back")
                    }
                    Some(_) => fmt!(64, "Enter: change   Up/Down: move   Bksp: back"),
                    None => fmt!(64, "Bksp: back"),
                },
                (None, None) => fmt!(64, "Enter open   S storage   Bksp home"),
            },
            #[cfg(feature = "apps")]
            Screen::Section(Section::Apps) if crate::screens::card_apps::hint(self).is_some() => {
                fmt!(
                    64,
                    "{}",
                    crate::screens::card_apps::hint(self).unwrap_or("")
                )
            }
            Screen::Section(Section::Apps) => match &self.apps.open {
                Some(Open::SystemInfo(_)) if self.fw.view.is_some() => {
                    fmt!(64, "Up/Down scroll  Enter reload  F firmware  Bksp back")
                }
                Some(Open::SystemInfo(_)) => {
                    fmt!(64, "Up/Down scroll  Space page  Enter reload  Bksp back")
                }
                Some(Open::Firmware(_)) => fmt!(64, "{}", self.fw_hint()),
                None if self.apps.focused().is_none() => fmt!(64, "Bksp home"),
                #[cfg(feature = "apps")]
                None => fmt!(64, "{}", crate::screens::card_apps::list_hint(self)),
                #[cfg(not(feature = "apps"))]
                None => fmt!(64, "Enter open   Up/Down move   Bksp home"),
            },
            Screen::Section(_) => fmt!(64, "Bksp home"),
        }
    }

    fn paint_hint(&self, p: &mut Paint<'_, '_>) {
        let hint = self.hint_text();
        let flash = self
            .flash
            .as_ref()
            .filter(|_| self.sheet.is_none())
            .map(|f| if f.1 { ERROR } else { theme::CHANNELS });
        let accent = flash.or(match self.screen {
            Screen::Section(s)
                if s.is_list()
                    && !self.lists[s.list_index()].filter.is_empty()
                    && self.sheet.is_none() =>
            {
                Some(s.accent())
            }
            _ => None,
        });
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
