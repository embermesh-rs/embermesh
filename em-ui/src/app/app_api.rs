//! Answers what a running app asks the firmware: pages, saved data, files of its folder, what the node
//! says of itself, contacts, channels and messages, the request to send one, and sounds. It knows neither
//! the interpreter nor the card nor any thread: bytes come in, bytes and requests to the caller go out.
//!
//! Everything in a request is the app's, and so untrusted. Whether an operation is allowed comes from
//! [`em_appkit::call::permission`] and the permissions the owner gave ([`AppApi::new`]), and is asked
//! before a byte of the request is read. Nothing the app sends can change either.
//!
//! # The interface
//!
//! The firmware makes one [`AppApi`] and one [`AppUi`] for each run of an app, and calls:
//!
//! | when | call | then |
//! |---|---|---|
//! | the shelf says `Start` and the saved data was loaded | [`AppApi::new`], with the `card_id` of the store it came from | start the app |
//! | the app has made a call, also while a [prompt](#asking-to-send) is up | [`AppApi::serve`], one call in a turn | [`Served::Done`]: answer it now. [`Served::Again`]: leave it open, and serve the same call again at that time. [`Served::Read`]: leave it open, and read that from the card. [`Served::Drop`]: the app has ended; answer nothing |
//! | a call was answered | [`AppApi::take_prompt`] | a draft: [show the prompt](#asking-to-send) |
//! | a call was answered | [`AppApi::take_sound`] | a command for the sound driver. Do not pass on a [`SoundCmd::Play`] of an app that is being closed |
//! | the prompt has ended ([`Ui::prompt_poll`]) | [`AppApi::prompt_ended`] | a code: go on with the app, then give it the events `Redraw` and `Answer` with this code. `None`: the app has ended |
//! | the node has changed | [`AppApi::news`] | `true`: give the app the event `News`. The place kept for it holds one, however many come |
//! | the card has read an asset, or failed | [`AppApi::asset_done`] | an [`Answer`]: answer the open call. `None`: it came too late, drop it |
//! | in every turn | [`AppApi::overdue`] | [`Overdue`]: answer the open call with its `answer`, and cancel the read of its ticket at the card |
//! | in every turn, until [`AppApi::is_over`] | [`AppApi::take_save`] | write the table with the `DataSlot` of the last load or save. If one before it is still at the card, cancel that: it has taken too long |
//! | the card has begun with a save, which may have waited for a backup or the count of the free space | [`AppApi::save_began`] | |
//! | the card has saved, or failed | [`AppApi::save_done`] | |
//! | the card is gone, or its store was opened again but the app's data not loaded | [`AppApi::card_gone`] | |
//! | a store was opened again and the app's data loaded, not damaged | [`AppApi::card_back`] with its `card_id` | save with the new `DataSlot` only. After another card nothing is saved |
//! | a picture of the app was accepted | [`AppUi::clear`] | |
//! | the app has ended or was killed, however that was | [`AppApi::end`] and [`Ui::prompt_drop`], at once | forget its open call with any [`Served::Again`] or [`Served::Read`]: a dead call is never answered. Go on with `take_save` and `save_done` until [`AppApi::is_over`], then ask [`AppApi::changes_lost`] and drop this. **Start no app before that**: it could load data that is about to be replaced |
//! | before sleeping | [`AppApi::next_due`] | wake up then |
//! | the user leaves the app, or comes back | [`AppApi::set_background`] | see [below](#in-the-background) |
//! | the device is about to restart | [`AppApi::save_now`] | go on with `take_save` and `save_done`, for as long as the restart can wait |
//!
//! The input and the painting of pages are between the firmware and [`AppUi`].
//!
//! # Asking to send
//!
//! `send.ask` sends nothing. The app is told that its request was taken, and the owner is asked on a
//! page of the device, the prompt ([`crate::screens::sendpage`]). From [`AppApi::take_prompt`] to
//! [`AppApi::prompt_ended`] the firmware:
//!
//! 1. holds the app back: no event and no timer that is due gets to it. For a finger it saw go down the
//!    lift is put with the events that wait, and its page forgets it ([`AppUi::let_go`]). It may still be running, and its calls are served;
//! 2. opens the page with [`Ui::prompt_open`], throws away the input that waits, and calls
//!    [`Ui::prompt_seen`] once the page is painted on the lit panel, also after it was woken;
//! 3. gives every input to [`Ui::prompt_input`], and none to the app or [`AppUi`];
//! 4. answers `gfx.present` as on a dark screen, with 0 pixels after 20 ms, and paints no page of the
//!    app;
//! 5. calls [`Ui::prompt_poll`] in every turn, and at [`Ui::prompt_deadline`].
//!
//! | what happens meanwhile | what the firmware does |
//! |---|---|
//! | the app ends by itself or by an error, takes too long, or the trackball is held | [`AppApi::end`], [`Ui::prompt_drop`]. Nothing is sent |
//! | WiFi is wanted, or the device has to ask something itself | closes the app, so the same |
//! | the card is taken out | nothing: sending needs no card |
//! | one of these after the owner pressed Send | the same, and the message goes out: the owner confirmed it |
//!
//! [`Ui::prompt_open`]: super::Ui::prompt_open
//! [`Ui::prompt_seen`]: super::Ui::prompt_seen
//! [`Ui::prompt_input`]: super::Ui::prompt_input
//! [`Ui::prompt_poll`]: super::Ui::prompt_poll
//! [`Ui::prompt_deadline`]: super::Ui::prompt_deadline
//! [`Ui::prompt_drop`]: super::Ui::prompt_drop
//!
//! # In the background
//!
//! An app that the owner allowed [`Perms::BACKGROUND`] goes on when the user leaves it. Whoever holds the
//! app says so with [`AppApi::set_background`]: first of all when the user leaves, and last of all when
//! they come back, once the firmware's page is on the panel. In between:
//!
//! - `send.ask` and `sound.play` are `"busy"`. That comes right after the question whether the app may do
//!   it at all, so it tells nothing about chats, and does not count as a request to send.
//! - `ui.page`, `ui.dialog` and `ui.value` work on [`AppUi`], which nobody sees until the user is back.
//! - Everything else works, `messages.on` too. `assets.read` counts [`BACK_ASSET_FACTOR`] times as much.
//! - `store` is saved at most every [`BACK_SAVE_MS`], however often it changes: an app that writes all day
//!   would wear out the card. It is also saved when the user leaves and comes back, and at the end.
//!
//! # Answers that come late
//!
//! A read and a save carry a [`Ticket`] that the answer must bring back. A ticket is good once, for one
//! run: after the end of the app, after a time-out, or when the app has asked for something else since,
//! the answer changes nothing.
//!
//! # Saving
//!
//! `store` works on a table in memory. It is saved as a whole when it has not changed for
//! [`SAVE_QUIET_MS`](em_appkit::kv::SAVE_QUIET_MS) or has waited for
//! [`SAVE_LATEST_MS`](em_appkit::kv::SAVE_LATEST_MS), and once more at the end of the app. There is
//! never more than one save under way; what changes during one goes into the next. After a save that
//! failed the next one waits for [`SAVE_RETRY_MS`]; at the end there is one try. One without an answer
//! [`SAVE_WAIT_MS`] after the card has begun with it has failed. Until then it waits, however long the card
//! does something else.
//!
//! - An app that is closed, stopped or fails loses nothing: the table is the firmware's, not the app's.
//! - When the device loses its power or restarts, what the app changed since the last finished save is
//!   lost: at most the last 10 seconds and the time of one save, for an app that rests in between the
//!   last 2 seconds. In the background it can be the last 5 minutes. The card then has the table as it was
//!   at that save, whole.
//! - Without the card, `store` goes on in memory and `store.saved()` is false. Another card is no card:
//!   it may hold data of the same app, which this table must not replace.
//! - Damaged data is never overwritten: every function of `store` is `"failed"` for the whole run. When
//!   the data could not be loaded it is `"no card"`.
//!
//! # How long it takes
//!
//! `serve` runs on the main thread. One call does at most this:
//!
//! | operation | work |
//! |---|---|
//! | `ui.page`, `ui.dialog` | reads 8 KiB, measures 30 labels of 200 characters, takes memory for 200 rows. The screen is painted anew after it |
//! | `store.set` | moves the table (64 KiB) once. When the table needs more memory it is copied and the old one wiped too; that happens at most 16 times in a run |
//! | `store.get`, `store.keys` | passes 256 entries, copies 9 KiB |
//! | `assets.read` | checks a name; [`AppApi::asset_done`] copies 16 KiB |
//! | `contacts.list` | passes all contacts twice, copies 32 |
//! | `messages.list` | passes the whole history, 1,000 messages, copies 8 |
//! | `messages.since` | looks up 32 messages, copies 8 |
//! | `send.ask` | passes all contacts twice, checks a text of 160 bytes; reads 8 KiB when it is refused |
//! | `sound.play` | reads up to 32 notes. The driver then takes memory and sets up its hardware |
//! | others | a few KiB at most |
//!
//! So these have a limited rate:
//!
//! - `store.set` moves much memory for a small request. An app may move [`SET_KIB_PER_S`] KiB in a
//!   second, and [`SET_BURST_MS`] ms of that at once.
//! - `ui.page` and `ui.dialog` together: one in [`PAGE_COST_MS`] ms, and [`PAGE_BURST_MS`] ms of that at
//!   once. One that is refused counts too.
//!
//! - `assets.read` takes time at the card, which has the messages to write too: [`asset_cost_ms`] for each,
//!   and [`ASSET_BURST_MS`] ms of that at once. One that names no possible file never gets to the card, and
//!   is free.
//!
//! - `contacts.list`, `channels.list`, `messages.list`, `messages.since` and `send.ask` together: one in
//!   [`LIST_COST_MS`] ms, and [`LIST_BURST_MS`] ms of that at once. One that is refused counts too.
//!
//! - `sound.play`: one in [`PLAY_COST_MS`] ms, and [`PLAY_BURST_MS`] ms of that at once. One that is refused
//!   counts too. Each one that plays makes the driver take its buffer and set up the hardware anew, and
//!   more than ten beginnings in a second are no melody: that is one sequence. `sound.stop` is free: it only
//!   takes something away, and any number of them between two turns of the driver are one.
//!
//! Beyond that `serve` says [`Served::Again`], for at most [`SET_WAIT_MAX_MS`], [`PAGE_COST_MS`],
//! [`ASSET_WAIT_MAX_MS`], [`LIST_COST_MS`] and [`PLAY_COST_MS`] ms.
//! The app does not notice; it waits, and the wait is to count as its own time. In the background an
//! `assets.read` counts [`BACK_ASSET_FACTOR`] times as much and waits as much longer. That is the device's
//! doing: `rest` in [`Served::Again`] says so, and that wait is a rest, not the app's own time.
//! [`AppApi::take_save`] copies the table, at most once in 2 seconds.

use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering};

use em_appkit::call::{self, Status};
use em_appkit::cfg::{AppId, Perms};
use em_appkit::kv::{Kv, KvErr, TABLE_MAX};
use em_appkit::send_gate::{GateErr, SendGate};
use em_appkit::value::{BadValue, REQUEST_MAX, Reader, TooBig, Value, Writer};
use zeroize::Zeroizing;

use crate::app::app_page::Shown;
use crate::model::{AppRun, BatterySource, ConvId, NodeStatus, RadioState, UiNode};
use crate::screens::appui::{AppUi, Refused};
use crate::screens::sendpage::{DraftErr, PromptEnd, SendDraft, draft};

mod location;
mod mesh;
mod sound;
#[cfg(test)]
mod tests;

pub use mesh::{CONTACTS_MAX, MESSAGES_MAX};
#[cfg(any(test, feature = "sim"))]
pub(crate) use mesh::{chat_id, parse_chat};
pub use sound::{
    BadNotes, NOTE_HZ, NOTE_MS, NOTES_MAX, NOTES_TOTAL_MS, Note, Notes, SoundCmd, check_notes,
};

/// The most bytes of an asset in one answer, and as many as an app gets that names no number.
pub const ASSET_READ_MAX: u16 = 16_384;
/// The card has this long to read an asset, ms. Then the app gets `"busy"`.
pub const ASSET_WAIT_MS: u64 = 2_000;
/// After a save that failed the next one waits this long, ms.
pub const SAVE_RETRY_MS: u64 = 10_000;
/// The card has this long to save, ms. Then the save has failed, and its answer is one too late.
pub const SAVE_WAIT_MS: u64 = 30_000;
/// In the background the table is saved at most this often, ms.
pub const BACK_SAVE_MS: u64 = 5 * 60 * 1000;
/// In the background an `assets.read` counts so many times as much.
pub const BACK_ASSET_FACTOR: u64 = 10;
/// How often [`AppApi::next_due`] looks whether a save is due, while something is not saved, ms.
const SAVE_LOOK_MS: u64 = 250;

/// KiB an app may move in a second with `store.set`: one in a millisecond, which is how it is counted.
pub const SET_KIB_PER_S: u64 = 1000;
/// So much time's worth of that may be used at once, ms.
pub const SET_BURST_MS: u64 = 256;
/// What a `store.set` counts at least, bytes.
const SET_COST_MIN: usize = 4096;
/// What a `ui.page` or `ui.dialog` counts, ms.
pub const PAGE_COST_MS: u64 = 100;
/// So much of that may be used at once, ms.
pub const PAGE_BURST_MS: u64 = 300;
/// What a `contacts.list`, `channels.list`, `messages.list`, `messages.since` or `send.ask` counts, ms.
pub const LIST_COST_MS: u64 = 50;
/// So much of that may be used at once, ms.
pub const LIST_BURST_MS: u64 = 200;
/// What a `sound.play` counts, ms.
pub const PLAY_COST_MS: u64 = 100;
/// So much of that may be used at once, ms.
pub const PLAY_BURST_MS: u64 = 300;
/// What an `assets.read` counts at least, ms.
const ASSET_COST_MIN_MS: u64 = 20;
/// So much of that may be used at once, ms.
pub const ASSET_BURST_MS: u64 = 60;
/// The longest an `assets.read` is put off, ms: what the largest one costs. In the background it is
/// [`BACK_ASSET_FACTOR`] times that.
pub const ASSET_WAIT_MAX_MS: u64 = asset_cost_ms(ASSET_READ_MAX);
/// The longest a `store.set` is put off, ms: what the most expensive one costs.
pub const SET_WAIT_MAX_MS: u64 = set_cost_ms(TABLE_MAX, REQUEST_MAX);

/// What a `store.set` costs the app, ms: the table may move as a whole.
const fn set_cost_ms(table: usize, request: usize) -> u64 {
    (SET_COST_MIN + table + request).div_ceil(1024) as u64
}

/// What an `assets.read` of `len` bytes counts, ms: 2 more for each KiB.
pub const fn asset_cost_ms(len: u16) -> u64 {
    ASSET_COST_MIN_MS + (len as u64).div_ceil(512)
}

/// How much time an app may take, of the main thread or the card, with one kind of call.
#[derive(Debug, Default)]
struct Share {
    /// Until when what was used is paid for.
    paid_ms: u64,
}

impl Share {
    /// Takes `cost` ms, at most `burst` ms ahead of the clock. When that is too much nothing is taken,
    /// and this is when to ask again: after at most `cost` ms.
    fn take(&mut self, cost: u64, burst: u64, now_ms: u64) -> Option<u64> {
        let paid = self.paid_ms.max(now_ms).saturating_add(cost);
        let ahead = now_ms.saturating_add(burst.max(cost));
        if paid > ahead {
            return Some(now_ms.saturating_add(paid - ahead));
        }
        self.paid_ms = paid;
        None
    }
}

/// The runs so far, so that a ticket of one means nothing in another.
static RUNS: AtomicU32 = AtomicU32::new(0);

/// Names one read or one save of one run. The answer to it must bring it back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ticket {
    run: u32,
    number: u32,
}

/// The answer to the app's open call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// How it went.
    pub status: Status,
    /// So many bytes of the reply count.
    pub len: usize,
}

impl Answer {
    const fn without_reply(status: Status) -> Self {
        Self { status, len: 0 }
    }
}

/// What to do about a call.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Served {
    /// Answer it now.
    Done(Answer),
    /// Read this from the card first. The call stays open until [`AppApi::asset_done`] or
    /// [`AppApi::overdue`] gives the answer.
    Read(AssetRead),
    /// The app asks too fast. Serve the same call again when it is `at_ms`.
    Again {
        /// The time.
        at_ms: u64,
        /// The app waits so long because it is in the background: not its own time.
        rest: bool,
    },
    /// The app has ended: forget the call, and answer nothing.
    Drop,
}

/// A read the app does not wait for any more.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use = "the card still reads for nobody"]
pub struct Overdue {
    /// For the open call.
    pub answer: Answer,
    /// The read to cancel at the card.
    pub cancel: Ticket,
}

/// A part of a file in the app's folder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AssetRead {
    /// For [`AppApi::asset_done`].
    pub ticket: Ticket,
    /// The app, whose folder it is.
    pub app: AppId,
    /// The file: uppercase, and never `APP.CFG` or a source.
    pub name: heapless::String<12>,
    /// From here on; may be past the end.
    pub offset: u32,
    /// At most so many bytes, 1 to [`ASSET_READ_MAX`].
    pub len: u16,
}

/// Why an asset could not be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AssetErr {
    /// There is no such file.
    NotFound,
    /// The file is larger than an asset may be.
    TooBig,
    /// There is no card.
    NoCard,
    /// The card does something else that cannot wait.
    Busy,
    /// The card failed.
    Failed,
}

impl AssetErr {
    const fn status(self) -> Status {
        match self {
            Self::NotFound => Status::NotFound,
            Self::TooBig => Status::TooBig,
            Self::NoCard => Status::NoCard,
            Self::Busy => Status::Busy,
            Self::Failed => Status::Failed,
        }
    }
}

/// A table to be saved, in place of the app's whole table on the card.
#[derive(PartialEq, Eq)]
pub struct Save {
    /// For [`AppApi::save_done`].
    pub ticket: Ticket,
    /// The table. It is wiped when dropped.
    pub table: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for Save {
    /// Without the content, which may be private.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Save")
            .field("ticket", &self.ticket)
            .field("bytes", &self.table.len())
            .finish_non_exhaustive()
    }
}

/// What was found of an app's saved data when it was opened.
#[derive(Debug)]
pub enum DataState {
    /// This table; an empty one when the app has saved nothing.
    Ready(Kv),
    /// Something that cannot be used. It stays as it is.
    Damaged,
    /// The card could not say.
    NoCard,
}

impl DataState {
    /// What the card gave: the table as it was saved, or `None` when nothing is saved.
    pub fn loaded(table: Option<Zeroizing<Vec<u8>>>) -> Self {
        match table {
            None => Self::Ready(Kv::new()),
            Some(t) => Kv::parse(t).map_or(Self::Damaged, Self::Ready),
        }
    }
}

/// An asset the app waits for.
#[derive(Clone, Copy, Debug)]
struct OpenRead {
    ticket: Ticket,
    max: u16,
    until_ms: u64,
}

/// A save the card works on.
#[derive(Clone, Copy, Debug)]
struct OpenSave {
    ticket: Ticket,
    /// Of the table that it saves.
    revision: u32,
    /// By [`AppApi::save_now`].
    wanted: bool,
    /// When it has failed; `None` while the card has not begun.
    until_ms: Option<u64>,
}

/// Where the saving of the table is.
#[derive(Debug, Default)]
struct Saving {
    /// The save under way.
    open: Option<OpenSave>,
    /// None starts before this time.
    not_before: u64,
    /// The card does not take any now.
    no_card: bool,
    /// The one try after the end of the app was made.
    tried_last: bool,
    /// When the last one worked.
    last_ms: Option<u64>,
    /// What is unsaved is saved from this time on, whatever else there is to wait for.
    now: Option<u64>,
}

impl Saving {
    /// A save has failed; `wanted` by [`AppApi::save_now`], it still is.
    fn failed(&mut self, wanted: bool, now_ms: u64) {
        self.not_before = now_ms.saturating_add(SAVE_RETRY_MS);
        if wanted {
            self.now.get_or_insert(self.not_before);
        }
    }

    /// Nobody waits for the save under way any more. One that [`AppApi::save_now`] wanted is wanted still.
    fn forget(&mut self) {
        if self.open.take().is_some_and(|open| open.wanted) {
            self.now.get_or_insert(0);
        }
    }
}

/// The firmware's side of one run of an app. See the [module documentation](self).
#[derive(Debug)]
pub struct AppApi {
    app: AppId,
    perms: Perms,
    data: DataState,
    /// The card the app and its data came from.
    card: [u8; 16],
    /// Tickets given out.
    tickets: u32,
    read: Option<OpenRead>,
    saving: Saving,
    sets: Share,
    pages: Share,
    assets: Share,
    lists: Share,
    plays: Share,
    /// What the driver was not given yet. The newest takes the place of one before it.
    sound: Option<SoundCmd>,
    /// The app has a function for new messages, and this was the newest one's id when it was last
    /// called, or set.
    news: Option<u32>,
    gate: SendGate,
    /// A request to send is open. There is one at a time.
    asking: bool,
    /// The message it is about, until the page about it is shown.
    draft: Option<SendDraft>,
    /// What the rest of the device goes by.
    shown: Shown,
    /// The user has left the app.
    background: bool,
    ended: bool,
}

/// `N` arguments, none of them an array or a map.
fn args<const N: usize>(request: &[u8]) -> Result<[Value<'_>; N], No> {
    let mut r = Reader::new(request);
    if r.value()? != Value::Array(N as u16) {
        return Err(BAD);
    }
    let mut out = [Value::Nil; N];
    for v in &mut out {
        *v = r.value()?;
        if matches!(v, Value::Array(_) | Value::Map(_)) {
            return Err(BAD);
        }
    }
    r.finish()?;
    Ok(out)
}

/// The name of an asset as the card has it: `[A-Z0-9][A-Z0-9_-]{0,7}`, alone or with `.` and 1 to 3
/// more of these. `None` when no asset can have the name, which holds for `APP.CFG` and `*.LUA` too:
/// the sources are not the app's data.
fn asset_name(name: &[u8]) -> Option<heapless::String<12>> {
    let mut upper = heapless::String::new();
    upper.push_str(core::str::from_utf8(name).ok()?).ok()?;
    upper.make_ascii_uppercase();
    let (base, ext) = match upper.split_once('.') {
        Some((base, ext)) => (base, Some(ext)),
        None => (upper.as_str(), None),
    };
    AppId::new(base.as_bytes())?;
    if let Some(ext) = ext {
        let good = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-');
        if !(1..=3).contains(&ext.len()) || !ext.bytes().all(good) || ext == "LUA" {
            return None;
        }
    }
    (upper != "APP.CFG").then_some(upper)
}

/// `node.info()`: what the status line of the device shows, and the radio's settings. The public key,
/// the PIN, the position, the unread messages and the last node heard are in the same `s`, and none
/// of them is for apps.
fn write_node(w: &mut Writer<'_>, s: &NodeStatus) -> Result<(), TooBig> {
    let int = |v: u32| Value::Int(v.into());
    let battery = s.battery.as_ref();
    let percent = battery.filter(|b| b.source == BatterySource::Cell);
    let r = &s.radio;
    let state = match r.state {
        RadioState::Starting => "starting",
        RadioState::Ok => "ok",
        RadioState::TxOff => "tx off",
        RadioState::Fault => "fault",
    };
    let node = [
        ("name", Value::Str(s.name.as_bytes())),
        (
            "battery",
            percent.map_or(Value::Nil, |b| int(b.percent.into())),
        ),
        (
            "battery_mv",
            battery.map_or(Value::Nil, |b| int(b.mv.into())),
        ),
        (
            "charging",
            battery
                .and_then(|b| b.charging)
                .map_or(Value::Nil, Value::Bool),
        ),
        ("time", s.clock.map_or(Value::Nil, int)),
        ("uptime", int(s.uptime_s)),
        // Its entries come right after it.
        ("radio", Value::Map(6)),
    ];
    let radio = [
        ("state", Value::Str(state.as_bytes())),
        ("freq_khz", int(r.freq_khz)),
        ("bw_hz", int(r.bw_hz)),
        ("sf", int(r.sf.into())),
        ("cr", int(r.cr.into())),
        ("tx_dbm", Value::Int(r.tx_dbm.into())),
    ];
    w.value(Value::Map(node.len() as u8))?;
    for (key, value) in node.into_iter().chain(radio) {
        w.key(key.as_bytes())?;
        w.value(value)?;
    }
    Ok(())
}

/// Why an operation gives no reply.
struct No(Status);

impl From<Status> for No {
    fn from(s: Status) -> Self {
        Self(s)
    }
}

impl From<BadValue> for No {
    fn from(_: BadValue) -> Self {
        Self(Status::BadArgument)
    }
}

impl From<TooBig> for No {
    fn from(_: TooBig) -> Self {
        Self(Status::TooBig)
    }
}

impl From<Refused> for No {
    fn from(r: Refused) -> Self {
        Self(r.status())
    }
}

impl From<GateErr> for No {
    fn from(e: GateErr) -> Self {
        Self(match e {
            GateErr::Wait => Status::Wait,
            GateErr::Off => Status::Off,
        })
    }
}

impl From<DraftErr> for No {
    fn from(e: DraftErr) -> Self {
        Self(match e {
            DraftErr::NotFound => Status::NotFound,
            DraftErr::Text => Status::Text,
            DraftErr::TooBig => Status::TooBig,
            DraftErr::Off => Status::Off,
        })
    }
}

impl From<KvErr> for No {
    fn from(e: KvErr) -> Self {
        Self(match e {
            KvErr::BadKey => Status::BadArgument,
            KvErr::TooBig => Status::TooBig,
            KvErr::Full => Status::Full,
        })
    }
}

/// The arguments are not those of the operation.
const BAD: No = No(Status::BadArgument);

/// What an operation comes to, before it is a [`Served`]: a reply was written, or not yet.
enum Did {
    Reply,
    Read(AssetRead),
    Again(u64),
    /// The same, for being in the background.
    Rest(u64),
}

impl AppApi {
    /// For a run of `app` that may do what is in `perms`, which must come from the owner's approval.
    /// `card` is the `card_id` of the store that `data` came from.
    pub fn new(app: AppId, perms: Perms, data: DataState, card: [u8; 16]) -> Self {
        let number = RUNS.fetch_add(1, Ordering::Relaxed);
        Self {
            app,
            perms,
            data,
            card,
            shown: Shown::new(AppRun { id: app, number }, perms),
            tickets: 0,
            read: None,
            saving: Saving::default(),
            sets: Share::default(),
            pages: Share::default(),
            assets: Share::default(),
            lists: Share::default(),
            plays: Share::default(),
            sound: None,
            news: None,
            gate: SendGate::new(),
            asking: false,
            draft: None,
            background: false,
            ended: false,
        }
    }

    /// The number of this run: no other has it.
    pub fn run(&self) -> u32 {
        self.shown.run.number
    }

    /// What the UI, the keys and the trackball go by: which run this is, and whether it may take the whole
    /// screen or go on in the background. Nothing else on the device decides that.
    pub fn shown(&self) -> Shown {
        self.shown
    }

    /// The user leaves the app, or is back (see the [module documentation](self#in-the-background)).
    /// Returns whether it is so now. An app without [`Perms::BACKGROUND`] cannot be left, and neither can
    /// one with a request to send that is open: it stays in front, and nothing has changed.
    ///
    /// Leaving puts [`SoundCmd::Stop`] in place of what waits for [`AppApi::take_sound`], and nothing else
    /// comes from there until the user is back.
    #[must_use = "the app may have to stay in front"]
    pub fn set_background(&mut self, on: bool) -> bool {
        if self.ended || (on && (self.asking || !self.shown.background)) {
            return false;
        }
        if self.background != on {
            self.background = on;
            if on && self.perms.has(Perms::SOUND) {
                self.sound = Some(SoundCmd::Stop);
            }
            self.save_now();
        }
        true
    }

    /// Whether the user has left the app.
    pub fn in_background(&self) -> bool {
        self.background
    }

    /// Whether a request to send is open, from `send.ask` to [`AppApi::prompt_ended`].
    pub fn is_asking(&self) -> bool {
        self.asking
    }

    /// Does the operation `op` the app asks for. `reply` gets the bytes of the answer. `now_ms` is
    /// the clock all functions here take; it never goes back, and its lower 32 bits are the clock that
    /// `ui` gets with the input.
    pub fn serve(
        &mut self,
        op: u16,
        request: &[u8],
        reply: &mut [u8],
        node: &dyn UiNode,
        ui: &mut AppUi,
        now_ms: u64,
    ) -> Served {
        // The app waits for one call at a time: who asks again has given up the last one.
        self.read = None;
        if self.ended {
            return Served::Drop;
        }
        let mut w = Writer::new(reply);
        match self.dispatch(op, request, &mut w, node, ui, now_ms) {
            Ok(Did::Reply) => Served::Done(Answer {
                status: Status::Ok,
                len: w.written().len(),
            }),
            Ok(Did::Read(read)) => Served::Read(read),
            Ok(Did::Again(at_ms)) => Served::Again { at_ms, rest: false },
            Ok(Did::Rest(at_ms)) => Served::Again { at_ms, rest: true },
            Err(No(status)) => Served::Done(Answer::without_reply(status)),
        }
    }

    fn dispatch(
        &mut self,
        op: u16,
        request: &[u8],
        w: &mut Writer<'_>,
        node: &dyn UiNode,
        ui: &mut AppUi,
        now_ms: u64,
    ) -> Result<Did, No> {
        let needs = call::permission(op).ok_or(Status::Unsupported)?;
        if !self.perms.has(needs) {
            return Err(Status::Denied.into());
        }
        if request.len() > REQUEST_MAX {
            return Err(Status::TooBig.into());
        }
        match op {
            // Before anything is read, so that a request that is refused costs the same.
            call::UI_PAGE | call::UI_DIALOG
                if let Some(at) = self.pages.take(PAGE_COST_MS, PAGE_BURST_MS, now_ms) =>
            {
                return Ok(Did::Again(at));
            }
            call::CONTACTS_LIST
            | call::CHANNELS_LIST
            | call::MESSAGES_LIST
            | call::MESSAGES_SINCE
            | call::SEND_ASK
                if let Some(at) = self.lists.take(LIST_COST_MS, LIST_BURST_MS, now_ms) =>
            {
                return Ok(Did::Again(at));
            }
            call::SOUND_PLAY
                if let Some(at) = self.plays.take(PLAY_COST_MS, PLAY_BURST_MS, now_ms) =>
            {
                return Ok(Did::Again(at));
            }
            // Nobody is there to ask, and an app that is out of sight makes no noise.
            call::SEND_ASK | call::SOUND_PLAY if self.background => {
                return Err(Status::Busy.into());
            }
            call::UI_PAGE => {
                ui.set_page(request)?;
                w.value(Value::Bool(true))?;
            }
            call::UI_DIALOG => {
                // The clock of the UI, which wraps.
                ui.set_dialog(request, now_ms as u32)?;
                w.value(Value::Bool(true))?;
            }
            call::UI_VALUE => {
                let [Value::Str(id)] = args(request)? else {
                    return Err(BAD);
                };
                let text = ui.value(id).ok_or(Status::NotFound)?;
                w.value(Value::Str(text.as_bytes()))?;
            }
            call::STORE_GET => {
                let [Value::Str(key)] = args(request)? else {
                    return Err(BAD);
                };
                let value = self.table()?.get(key);
                w.value(value.map_or(Value::Nil, Value::Str))?;
            }
            call::STORE_SET => {
                let (key, value) = match args(request)? {
                    [Value::Str(key), Value::Str(value)] => (key, Some(value)),
                    [Value::Str(key), Value::Nil] => (key, None),
                    _ => return Err(BAD),
                };
                let cost = set_cost_ms(self.table()?.encoded().len(), request.len());
                if let Some(at) = self.sets.take(cost, SET_BURST_MS, now_ms) {
                    return Ok(Did::Again(at));
                }
                self.table()?.set(key, value, now_ms)?;
                w.value(Value::Bool(true))?;
            }
            call::STORE_KEYS => {
                let [] = args(request)?;
                let list = w.begin_array()?;
                let (mut count, mut written) = (0, Ok(()));
                self.table()?.keys(&mut |key| {
                    if written.is_ok() {
                        written = w.value(Value::Str(key));
                        count += 1;
                    }
                });
                written?;
                w.end_array(list, count);
            }
            call::STORE_SAVED => {
                let [] = args(request)?;
                let saved = self.table()?.is_saved();
                w.value(Value::Bool(saved))?;
            }
            call::ASSETS_READ => return self.asset(request, now_ms),
            call::NODE_INFO => {
                let [] = args(request)?;
                write_node(w, &node.status())?;
            }
            call::CONTACTS_LIST => {
                let from = match args(request)? {
                    [Value::Nil] => None,
                    [Value::Str(id)] => match mesh::parse_chat(id) {
                        Some(ConvId::Dm(prefix)) => Some(prefix),
                        _ => return Err(BAD),
                    },
                    _ => return Err(BAD),
                };
                mesh::contacts(w, node, from)?;
            }
            call::CHANNELS_LIST => {
                let [] = args(request)?;
                mesh::channels(w, node)?;
            }
            call::MESSAGES_LIST => {
                let (chat, before) = match args(request)? {
                    [Value::Str(chat), Value::Nil] => (chat, None),
                    [Value::Str(chat), Value::Int(id)] => (chat, Some(id)),
                    _ => return Err(BAD),
                };
                let chat = mesh::parse_chat(chat).ok_or(BAD)?;
                mesh::messages(w, node, chat, before)?;
            }
            call::MESSAGES_SINCE => {
                let id = match args(request)? {
                    [Value::Nil] => None,
                    [Value::Int(id)] => Some(id),
                    _ => return Err(BAD),
                };
                mesh::since(w, node, id)?;
            }
            call::MESSAGES_ON => {
                let [Value::Bool(on)] = args(request)? else {
                    return Err(BAD);
                };
                // Another function in place of the last one misses nothing.
                self.news = on.then(|| self.news.unwrap_or_else(|| mesh::newest(node)));
                w.value(Value::Bool(true))?;
            }
            call::SEND_ASK => {
                self.ask(request, node, now_ms)?;
                w.value(Value::Bool(true))?;
            }
            call::LOCATION_GET => {
                let [] = args(request)?;
                location::write(w, &node.status(), now_ms)?;
            }
            // Whether the user hears it is not said: the volume may be off.
            call::SOUND_PLAY => {
                self.sound = Some(SoundCmd::Play(sound::notes(request)?));
                w.value(Value::Bool(true))?;
            }
            call::SOUND_STOP => {
                let [] = args(request)?;
                // In the background nothing plays.
                if !self.background {
                    self.sound = Some(SoundCmd::Stop);
                }
                w.value(Value::Bool(true))?;
            }
            _ => return Err(Status::Unsupported.into()),
        }
        Ok(Did::Reply)
    }

    fn table(&mut self) -> Result<&mut Kv, No> {
        match &mut self.data {
            DataState::Ready(kv) => Ok(kv),
            DataState::Damaged => Err(Status::Failed.into()),
            DataState::NoCard => Err(Status::NoCard.into()),
        }
    }

    fn ticket(&mut self) -> Ticket {
        self.tickets = self.tickets.wrapping_add(1);
        Ticket {
            run: self.run(),
            number: self.tickets,
        }
    }

    // ---- messages --------------------------------------------------------------------------------

    /// Whether there are messages the app is to be told of: it has a function for them, and the last
    /// `true` was for older ones. Any number of messages gives one `true`. Messages sent from here
    /// count too.
    pub fn news(&mut self, node: &dyn UiNode) -> bool {
        let Some(told) = &mut self.news else {
            return false;
        };
        let newest = mesh::newest(node);
        core::mem::replace(told, newest) < newest
    }

    /// `send.ask`: makes the draft that [`AppApi::take_prompt`] gives.
    fn ask(&mut self, request: &[u8], node: &dyn UiNode, now_ms: u64) -> Result<(), No> {
        let [Value::Str(chat), Value::Str(text)] = args(request)? else {
            return Err(BAD);
        };
        let chat = mesh::parse_chat(chat).ok_or(BAD)?;
        if self.asking {
            return Err(Status::Busy.into());
        }
        // The clock of the UI, which wraps.
        let now = now_ms as u32;
        self.gate.ask(now)?;
        let made = draft(node, chat, text);
        if made == Err(DraftErr::NotFound) {
            self.gate.missed(now);
        }
        self.draft = Some(made?);
        self.asking = true;
        Ok(())
    }

    /// The message the owner is to be asked about, once, after the call that asked for it was answered.
    /// Show it with [`Ui::prompt_open`](super::Ui::prompt_open).
    pub fn take_prompt(&mut self) -> Option<SendDraft> {
        self.draft.take()
    }

    /// The page about the message has ended. What the app is told, as the `code` of the runtime's event
    /// `Answer`; `None` when the app has ended before.
    pub fn prompt_ended(&mut self, end: PromptEnd, now_ms: u64) -> Option<u8> {
        if !core::mem::take(&mut self.asking) {
            return None;
        }
        self.draft = None;
        // A message that then fails was confirmed all the same. A page that ended because the tables
        // changed was not: it counts like a refusal, with the wait that follows one.
        let sent = matches!(end, PromptEnd::Sent | PromptEnd::Failed);
        self.gate.ended(sent, now_ms as u32);
        Some(match end {
            PromptEnd::Sent => 0,
            PromptEnd::Failed | PromptEnd::Changed => 1,
            PromptEnd::Cancelled => 2,
            PromptEnd::TimedOut => 3,
        })
    }

    // ---- sound -----------------------------------------------------------------------------------

    /// What the sound driver is to do, once, after the call that asked for it was answered. Only the
    /// last of several is left, and none after the end of the app.
    pub fn take_sound(&mut self) -> Option<SoundCmd> {
        self.sound.take()
    }

    // ---- assets ----------------------------------------------------------------------------------

    fn asset(&mut self, request: &[u8], now_ms: u64) -> Result<Did, No> {
        let [Value::Str(name), offset, len] = args(request)? else {
            return Err(BAD);
        };
        let offset = match offset {
            Value::Nil => 0,
            // No file is that long, so the end is as good.
            Value::Int(i) if i >= 0 => u32::try_from(i).unwrap_or(u32::MAX),
            _ => return Err(BAD),
        };
        let len = match len {
            Value::Nil => ASSET_READ_MAX,
            Value::Int(i) => u16::try_from(i)
                .ok()
                .filter(|n| (1..=ASSET_READ_MAX).contains(n))
                .ok_or(BAD)?,
            _ => return Err(BAD),
        };
        let name = asset_name(name).ok_or(Status::NotFound)?;
        let factor = if self.background {
            BACK_ASSET_FACTOR
        } else {
            1
        };
        let cost = asset_cost_ms(len) * factor;
        if let Some(at) = self.assets.take(cost, ASSET_BURST_MS, now_ms) {
            return Ok(if self.background {
                Did::Rest(at)
            } else {
                Did::Again(at)
            });
        }
        let ticket = self.ticket();
        self.read = Some(OpenRead {
            ticket,
            max: len,
            until_ms: now_ms.saturating_add(ASSET_WAIT_MS),
        });
        Ok(Did::Read(AssetRead {
            ticket,
            app: self.app,
            name,
            offset,
            len,
        }))
    }

    /// The card has read an asset: its bytes (none at the end of the file), of which no more count than
    /// were asked for, or why not. The answer for the call that is open; `None` when nobody waits
    /// for this any more, and then `reply` is as it was.
    pub fn asset_done(
        &mut self,
        ticket: Ticket,
        result: Result<&[u8], AssetErr>,
        reply: &mut [u8],
    ) -> Option<Answer> {
        let open = self.read.take_if(|open| open.ticket == ticket)?;
        let bytes = match result {
            Ok(bytes) => &bytes[..bytes.len().min(open.max.into())],
            Err(e) => return Some(Answer::without_reply(e.status())),
        };
        let mut w = Writer::new(reply);
        Some(match w.value(Value::Str(bytes)) {
            Ok(()) => Answer {
                status: Status::Ok,
                len: w.written().len(),
            },
            Err(TooBig) => Answer::without_reply(Status::TooBig),
        })
    }

    /// When a call has waited for the card for [`ASSET_WAIT_MS`]: its answer, and the read that is of no
    /// use any more.
    pub fn overdue(&mut self, now_ms: u64) -> Option<Overdue> {
        let open = self.read.take_if(|open| now_ms >= open.until_ms)?;
        Some(Overdue {
            answer: Answer::without_reply(Status::Busy),
            cancel: open.ticket,
        })
    }

    // ---- saving ----------------------------------------------------------------------------------

    /// What is unsaved is saved with the next [`AppApi::take_save`], however short ago the last save was
    /// or failed: for a restart that comes. A card that is gone, or a save under way, still comes first. When
    /// the card fails, it stays wanted, and is tried again after [`SAVE_RETRY_MS`]. So one call is enough;
    /// another one does not wait for that.
    pub fn save_now(&mut self) {
        self.saving.now = Some(0);
    }

    /// When the table may be saved, by how the last saves went and how often that may be. Whether it has
    /// rested is another matter.
    fn save_from(&self) -> u64 {
        let s = &self.saving;
        let last = s.last_ms.filter(|_| self.background);
        let pause = last.map_or(0, |at| at.saturating_add(BACK_SAVE_MS));
        s.not_before.max(pause)
    }

    /// The table, when it is to be saved now. The next one comes only after [`AppApi::save_done`] for
    /// this one, after [`AppApi::card_gone`], or [`SAVE_WAIT_MS`] after [`AppApi::save_began`]: cancel this
    /// one then, if it is still at the card.
    pub fn take_save(&mut self, now_ms: u64) -> Option<Save> {
        let late = |open: &OpenSave| open.until_ms.is_some_and(|at| now_ms >= at);
        if let Some(open) = self.saving.open.filter(late) {
            self.save_done(open.ticket, false, now_ms);
        }
        let from = self.save_from();
        let DataState::Ready(kv) = &self.data else {
            return None;
        };
        let s = &mut self.saving;
        // With nothing to save there is nothing to hurry for.
        s.now.take_if(|_| kv.is_saved());
        let hurry = s.now.is_some_and(|at| now_ms >= at);
        let due = if self.ended {
            !kv.is_saved() && !s.tried_last
        } else {
            hurry || (kv.save_due(now_ms) && now_ms >= from)
        };
        if !due || s.no_card || s.open.is_some() {
            return None;
        }
        s.tried_last = self.ended;
        let wanted = s.now.take().is_some();
        let revision = kv.revision();
        let mut table = Zeroizing::new(Vec::new());
        if table.try_reserve_exact(kv.encoded().len()).is_err() {
            // As when the card fails.
            s.failed(wanted, now_ms);
            return None;
        }
        table.extend_from_slice(kv.encoded());
        let ticket = self.ticket();
        self.saving.open = Some(OpenSave {
            ticket,
            revision,
            wanted,
            until_ms: None,
        });
        Some(Save { ticket, table })
    }

    /// The card has begun with the save with this ticket: it has [`SAVE_WAIT_MS`] from the first call on.
    pub fn save_began(&mut self, ticket: Ticket, now_ms: u64) {
        if let Some(open) = self.saving.open.as_mut().filter(|o| o.ticket == ticket) {
            open.until_ms
                .get_or_insert(now_ms.saturating_add(SAVE_WAIT_MS));
        }
    }

    /// The save with this ticket has ended: `ok` when the table is on the card. An answer to any other
    /// one than the save under way changes nothing.
    pub fn save_done(&mut self, ticket: Ticket, ok: bool, now_ms: u64) {
        let Some(open) = self.saving.open.take_if(|open| open.ticket == ticket) else {
            return;
        };
        match &mut self.data {
            DataState::Ready(kv) if ok => {
                kv.saved(open.revision);
                self.saving.last_ms = Some(now_ms);
            }
            _ => self.saving.failed(open.wanted, now_ms),
        }
    }

    /// Nothing can be saved from now on: the card is gone, or the app's data could not be loaded again.
    /// An answer to the save that was under way does not count any more.
    pub fn card_gone(&mut self) {
        self.saving.no_card = true;
        self.saving.forget();
    }

    /// A store was opened, and the app's data loaded: the one with this `card_id`. When it is that of
    /// [`AppApi::new`], the table in memory goes on, and takes the place of what is there. Any other card
    /// is as good as none: what the app has saved there is not this table. A save that has failed before
    /// still puts off the next one: it may be the save that closes the store.
    pub fn card_back(&mut self, card: [u8; 16]) {
        self.saving.no_card = card != self.card;
        // It was for the store as it was open before.
        self.saving.forget();
    }

    /// The app has ended. No call of it is open any more, and nothing here answers one from now on. What
    /// is not saved is saved now.
    pub fn end(&mut self) {
        self.ended = true;
        self.read = None;
        self.news = None;
        self.asking = false;
        self.draft = None;
        self.background = false;
        self.sound = None;
    }

    /// Whether nothing waits to be saved, or nothing can be saved now: for a restart, after
    /// [`AppApi::save_now`].
    pub fn is_saved(&self) -> bool {
        let s = &self.saving;
        s.no_card || (s.open.is_none() && !self.is_unsaved())
    }

    fn is_unsaved(&self) -> bool {
        match &self.data {
            DataState::Ready(kv) => !kv.is_saved(),
            DataState::Damaged | DataState::NoCard => false,
        }
    }

    /// Whether nothing is left to do after the end of the app.
    pub fn is_over(&self) -> bool {
        let s = &self.saving;
        self.ended && s.open.is_none() && (!self.is_unsaved() || s.no_card || s.tried_last)
    }

    /// Whether the app is [over](AppApi::is_over) and its last changes are not on the card. The user is to
    /// be told.
    pub fn changes_lost(&self) -> bool {
        self.is_over() && self.is_unsaved()
    }

    /// When to call [`AppApi::overdue`] and [`AppApi::take_save`] again at the latest; `None` when
    /// nothing is going on.
    pub fn next_due(&self, now_ms: u64) -> Option<u64> {
        let s = &self.saving;
        let read = self.read.map(|open| open.until_ms);
        let look = now_ms.saturating_add(SAVE_LOOK_MS);
        // One that waits at the card: whether that has begun.
        let saving = s.open.map(|open| open.until_ms.unwrap_or(look));
        let save =
            (self.is_unsaved() && s.open.is_none() && !s.no_card && !s.tried_last).then(|| match s
                .now
            {
                _ if self.ended => now_ms,
                Some(at) => at.max(now_ms),
                None => self.save_from().max(look),
            });
        read.into_iter().chain(saving).chain(save).min()
    }
}
