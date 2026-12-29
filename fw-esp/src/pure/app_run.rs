//! One run of an app, as the UI task sees it besides the screen: the call the app waits in, and its
//! saved data on a card that comes and goes. em-ui's [`AppApi`] decides what an app gets; this brings
//! it together with the queue of the storage task ([`super::app_jobs`]).
//!
//! The UI task makes one [`Running`] when an app starts and keeps it until [`Running::is_over`], which
//! is after the app's end: the last changes are saved then. No app may start before that.
//!
//! - One call is open at a time. It is served at most once in a turn ([`Running::serve`]), and stays
//!   open while the app asks too fast or an asset is read.
//! - After every opening of the store the app's data is loaded again before anything is saved
//!   ([`Running::keep`]): the place to save to is good for one opening only. What was loaded is not
//!   used, the table in memory goes on. When the load fails or finds damaged data, nothing is saved
//!   while that store is open.
//! - Without a card the app goes on; its changes wait in memory.
//! - While the card fails in a request of an app, the message history cannot be written. After
//!   [`LOSSES_MAX`] such failures in a run the app gets nothing more from the card, and nothing is saved.
//!   A success in between changes nothing about that: the app would go on to the same bad place.
//! - An app that the user has left goes on being served and saved here, by the rules of
//!   [`super::app_back`]. While one is kept, [`Running::is_over`] is as far away as in front, so no other
//!   app starts.
//! - Every answer of the storage task is known by its ticket ([`Running::answer`]). One that nobody
//!   waits for any more changes nothing.

extern crate alloc;

use alloc::vec::Vec;

use em_appkit::cfg::{AppId, Perms};
use em_lua::host::Reply;
use em_ui::app::app_api::{self, AppApi, AssetErr, AssetRead, DataState, Served, SoundCmd, Ticket};
use em_ui::app::app_page::Shown;
use em_ui::model::{AppRun, UiNode};
use em_ui::screens::appui::AppUi;
use em_ui::screens::sendpage::{PromptEnd, SendDraft};

use super::app_jobs::{Answer, CardErr, CardId, Done, Loaded, Request, SecretBytes, Store};

/// So often a run may cost the store ([`Jobs::losses`](super::app_jobs::Jobs::losses)).
pub const LOSSES_MAX: u32 = 2;

/// The storage task, as a running app needs it.
pub trait Card {
    /// Asks for something; the ticket of the answer.
    ///
    /// # Errors
    ///
    /// Why not. There is no other answer then.
    fn ask(&mut self, r: Request) -> Result<u32, CardErr>;
    /// The answer is not wanted any more. It may still come.
    fn cancel(&mut self, ticket: u32);
    /// The open store, and whether a long job runs on it.
    fn store(&self) -> Option<(Store, bool)>;
    /// The request with this ticket has not begun.
    fn waits(&self, ticket: u32) -> bool;
    /// How often a request about apps has cost the store. Wraps.
    fn losses(&self) -> u32;
    /// The app whose data was loaded last is gone, with its last save.
    fn app_closed(&mut self);
}

/// The app's saved data, as it was found at the start.
#[derive(Debug)]
pub struct Saved {
    /// What was found.
    pub data: DataState,
    /// The store it came from.
    pub store: Store,
}

/// The call the app waits in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    /// There is none.
    None,
    /// To be served at this time.
    At(u64),
    /// The same, and only the background is why it waits.
    Rest(u64),
    /// An asset is being read for it.
    Asset,
}

/// An asset that the storage task reads.
struct Asset {
    card: u32,
    api: Ticket,
    /// The storage task has answered.
    got: Option<Result<Vec<u8>, AssetErr>>,
}

impl core::fmt::Debug for Asset {
    /// Without the bytes.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let bytes = self.got.as_ref().map(|r| r.as_ref().map(Vec::len));
        f.debug_struct("Asset")
            .field("card", &self.card)
            .field("bytes", &bytes)
            .finish_non_exhaustive()
    }
}

/// Where the app's data can be saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    /// Never: there was no data to go on from, or the card has failed too often.
    Never,
    /// In the store with this number.
    In(u32),
    /// Nowhere now.
    Gone,
    /// The data is being loaded again: the ticket, and the store's number.
    Loading { ticket: u32, epoch: u32 },
    /// Not in the store with this number: the load failed, or the data there is damaged.
    Not(u32),
}

/// The open call: its operation, and the two parts of the mailbox.
pub struct Mail<'a> {
    /// The operation.
    pub op: u16,
    /// What the app sent.
    pub request: &'a [u8],
    /// The room for the reply.
    pub reply: &'a mut [u8],
}

impl core::fmt::Debug for Mail<'_> {
    /// Without what the app sent.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Mail")
            .field("op", &self.op)
            .field("request", &self.request.len())
            .field("reply", &self.reply.len())
            .finish()
    }
}

/// A run of an app (see the module documentation).
#[derive(Debug)]
pub struct Running {
    id: AppId,
    api: AppApi,
    /// The card the app came from, if it came from one.
    card: Option<CardId>,
    /// [`Card::losses`] at the start.
    losses: u32,
    place: Place,
    open: Open,
    asset: Option<Asset>,
    /// The save at the card.
    save: Option<(u32, Ticket)>,
}

fn asset_err(e: CardErr) -> AssetErr {
    match e {
        CardErr::NotFound => AssetErr::NotFound,
        CardErr::TooBig => AssetErr::TooBig,
        CardErr::NoCard => AssetErr::NoCard,
        CardErr::Busy | CardErr::QueueFull | CardErr::Cancelled => AssetErr::Busy,
        CardErr::TooMany
        | CardErr::NoMemory
        | CardErr::Full
        | CardErr::Damaged
        | CardErr::NotLoaded
        | CardErr::Card => AssetErr::Failed,
    }
}

impl Running {
    /// The app starts. `perms` come from the owner's approval. `saved` is `None` for an app that is
    /// not from a card: it cannot save anything. `losses` is what [`Card::losses`] says now.
    pub fn new(id: AppId, perms: Perms, saved: Option<Saved>, losses: u32) -> Self {
        let (data, card, place) = match saved {
            None => (DataState::NoCard, None, Place::Never),
            Some(Saved { data, store }) => {
                let place = match data {
                    DataState::Ready(_) => Place::In(store.epoch),
                    DataState::Damaged | DataState::NoCard => Place::Never,
                };
                (data, Some(store.card), place)
            }
        };
        Self {
            id,
            api: AppApi::new(id, perms, data, card.unwrap_or_default()),
            card,
            losses,
            place,
            open: Open::None,
            asset: None,
            save: None,
        }
    }

    /// The card has failed too often in this run.
    fn gave_up(&self, card: &dyn Card) -> bool {
        card.losses().wrapping_sub(self.losses) >= LOSSES_MAX
    }

    // ---- in the background -----------------------------------------------------------------------

    /// Which run this is, as the UI knows it.
    pub fn run(&self) -> AppRun {
        self.shown().run
    }

    /// What the UI, the keys and the trackball go by ([`AppApi::shown`]).
    pub fn shown(&self) -> Shown {
        self.api.shown()
    }

    /// The user leaves the app, or is back. Whether it is so now: `false` when it has to stay in front
    /// ([`AppApi::set_background`]). Then [`Running::take_sound`] has the end of what it plays.
    #[must_use = "the app may have to stay in front"]
    pub fn set_background(&mut self, on: bool) -> bool {
        self.api.set_background(on)
    }

    /// Whether the user has left the app.
    pub fn in_background(&self) -> bool {
        self.api.in_background()
    }

    /// The device is about to restart: what is unsaved is saved with the next [`Running::keep`].
    pub fn save_now(&mut self) {
        self.api.save_now();
    }

    /// Whether everything the app has changed is on the card, or there is none to wait for.
    pub fn is_saved(&self) -> bool {
        self.api.is_saved()
    }

    // ---- calls -----------------------------------------------------------------------------------

    /// The app has made a call: the next [`Running::serve`] is for it.
    pub fn called(&mut self) {
        self.open = Open::At(0);
    }

    /// Whether the open call is put off only because the app is in the background. That is a rest, not the
    /// app's own time.
    pub fn rests(&self) -> bool {
        matches!(self.open, Open::Rest(_))
    }

    /// Whether [`Running::serve`] has something to do for the open call.
    pub fn due(&self, now_ms: u64) -> bool {
        match self.open {
            Open::None => false,
            Open::At(at) | Open::Rest(at) => now_ms >= at,
            Open::Asset => {
                self.asset.as_ref().is_some_and(|a| a.got.is_some())
                    || self.api.next_due(now_ms).is_some_and(|at| now_ms >= at)
            }
        }
    }

    /// Goes on with the open call. The reply, when there is one; until then the same call stays open.
    pub fn serve(
        &mut self,
        mail: Mail<'_>,
        node: &dyn UiNode,
        ui: &mut AppUi,
        card: &mut dyn Card,
        now_ms: u64,
    ) -> Option<Reply> {
        let Mail {
            op,
            request,
            reply: out,
        } = mail;
        let done = match self.open {
            Open::At(at) | Open::Rest(at) if now_ms >= at => {
                match self.api.serve(op, request, out, node, ui, now_ms) {
                    Served::Done(a) => Some(a),
                    Served::Again { at_ms, rest } => {
                        self.open = if rest {
                            Open::Rest(at_ms)
                        } else {
                            Open::At(at_ms)
                        };
                        None
                    }
                    Served::Read(r) => self.read(r, out, card),
                    Served::Drop => {
                        self.open = Open::None;
                        None
                    }
                }
            }
            Open::Asset => self.asset_answer(out, card, now_ms),
            Open::None | Open::At(_) | Open::Rest(_) => None,
        }?;
        self.open = Open::None;
        Some(Reply {
            status: done.status.code(),
            len: done.len,
        })
    }

    /// The message the owner is to be asked about, once, after the call that asked was answered.
    pub fn take_prompt(&mut self) -> Option<SendDraft> {
        self.api.take_prompt()
    }

    /// The page about that message has ended: the code the app gets. `None` when the app has ended.
    pub fn prompt_ended(&mut self, end: PromptEnd, now_ms: u64) -> Option<u8> {
        self.api.prompt_ended(end, now_ms)
    }

    /// What the sound driver is to do for the app, once, after its call was answered. From an app that is
    /// `closing` nothing is played any more, and what it asked for is forgotten.
    pub fn take_sound(&mut self, closing: bool) -> Option<SoundCmd> {
        self.api
            .take_sound()
            .filter(|c| !closing || *c == SoundCmd::Stop)
    }

    /// Whether the app is to be told about new messages. For each change of the node.
    pub fn news(&mut self, node: &dyn UiNode) -> bool {
        self.api.news(node)
    }

    /// Has the storage task read an asset; the answer if it does not.
    fn read(
        &mut self,
        r: AssetRead,
        out: &mut [u8],
        card: &mut dyn Card,
    ) -> Option<app_api::Answer> {
        // As with its data: another card is no card.
        let other = |here: &(Store, bool)| self.card.is_some_and(|c| c != here.0.card);
        let asked = if self.gave_up(card) {
            Err(CardErr::Card)
        } else if card.store().as_ref().is_some_and(other) {
            Err(CardErr::NoCard)
        } else {
            card.ask(Request::Asset {
                id: r.app,
                name: r.name,
                offset: r.offset,
                len: r.len,
            })
        };
        match asked {
            Ok(ticket) => {
                self.asset = Some(Asset {
                    card: ticket,
                    api: r.ticket,
                    got: None,
                });
                self.open = Open::Asset;
                None
            }
            Err(e) => self.api.asset_done(r.ticket, Err(asset_err(e)), out),
        }
    }

    /// The answer to a call that waits for an asset, if there is one by now.
    fn asset_answer(
        &mut self,
        out: &mut [u8],
        card: &mut dyn Card,
        now_ms: u64,
    ) -> Option<app_api::Answer> {
        if let Some(a) = self.asset.take_if(|a| a.got.is_some()) {
            let got = a.got.unwrap_or(Err(AssetErr::Failed));
            let bytes = got.as_deref().map_err(|e| *e);
            if let Some(answer) = self.api.asset_done(a.api, bytes, out) {
                return Some(answer);
            }
        }
        let late = self.api.overdue(now_ms)?;
        self.stop_reading(card);
        Some(late.answer)
    }

    fn stop_reading(&mut self, card: &mut dyn Card) {
        if let Some(a) = self.asset.take().filter(|a| a.got.is_none()) {
            card.cancel(a.card);
        }
    }

    // ---- the saved data ----------------------------------------------------------------------------

    /// An answer of the storage task. It comes back when it is not for this app.
    pub fn answer(&mut self, done: Done, now_ms: u64) -> Option<Done> {
        let (ticket, result) = done;
        if let Some(a) = self.asset.as_mut().filter(|a| a.card == ticket) {
            a.got = Some(match result {
                Ok(Answer::Asset(bytes)) => Ok(bytes),
                Ok(_) => Err(AssetErr::Failed),
                Err(e) => Err(asset_err(e)),
            });
        } else if let Some((_, api)) = self.save.take_if(|s| s.0 == ticket) {
            self.api
                .save_done(api, matches!(result, Ok(Answer::Saved)), now_ms);
        } else if let Place::Loading { ticket: t, epoch } = self.place
            && t == ticket
        {
            self.place = match result {
                Ok(Answer::Loaded(Loaded::Nothing | Loaded::Table { .. }, store)) => {
                    self.api.card_back(store.card);
                    Place::In(store.epoch)
                }
                Ok(Answer::Loaded(Loaded::Damaged, store)) => Place::Not(store.epoch),
                // The store is closed or busy: tried again when it is not.
                Err(CardErr::NoCard | CardErr::Busy | CardErr::Cancelled | CardErr::QueueFull) => {
                    Place::Gone
                }
                Ok(_) | Err(_) => Place::Not(epoch),
            };
        } else {
            return Some((ticket, result));
        }
        None
    }

    /// Saves what is to be saved, and follows the card. To be called in every turn, also after the
    /// app's end until [`Running::is_over`].
    pub fn keep(&mut self, card: &mut dyn Card, now_ms: u64) {
        self.follow_store(card);
        if let Some((ticket, save)) = self.save
            && !card.waits(ticket)
        {
            self.api.save_began(save, now_ms);
        }
        if let Some(s) = self.api.take_save(now_ms) {
            // It has taken too long.
            self.stop_saving(card);
            match card.ask(Request::Save(self.id, SecretBytes(s.table))) {
                Ok(ticket) => self.save = Some((ticket, s.ticket)),
                Err(_) => self.api.save_done(s.ticket, false, now_ms),
            }
        }
    }

    fn stop_saving(&mut self, card: &mut dyn Card) {
        if let Some((ticket, _)) = self.save.take() {
            card.cancel(ticket);
        }
    }

    fn follow_store(&mut self, card: &mut dyn Card) {
        if self.place != Place::Never && self.gave_up(card) {
            self.api.card_gone();
            self.stop_saving(card);
            if let Place::Loading { ticket, .. } = self.place {
                card.cancel(ticket);
            }
            self.place = Place::Never;
        }
        let now = card.store();
        let epoch = now.map(|(s, _)| s.epoch);
        match self.place {
            Place::Never | Place::Loading { .. } => return,
            Place::In(e) | Place::Not(e) if Some(e) == epoch => return,
            Place::In(_) => {
                self.api.card_gone();
                // It was for a place that is no more.
                self.stop_saving(card);
            }
            Place::Not(_) | Place::Gone => {}
        }
        self.place = Place::Gone;
        // Refused: tried again in the next turn.
        if let Some((store, false)) = now
            && let Ok(ticket) = card.ask(Request::Load(self.id))
        {
            let epoch = store.epoch;
            self.place = Place::Loading { ticket, epoch };
        }
    }

    // ---- the end ---------------------------------------------------------------------------------

    /// The app has ended, however that was. Its call is over, and the last changes are saved from now
    /// on, with [`Running::keep`].
    pub fn end(&mut self, card: &mut dyn Card) {
        self.api.end();
        self.open = Open::None;
        self.stop_reading(card);
    }

    /// Whether nothing is left to do after the end. Then call [`Running::finish`].
    pub fn is_over(&self) -> bool {
        // A card that is coming back may still take the last changes.
        self.api.is_over() && !matches!(self.place, Place::Loading { .. })
    }

    /// Whether the app is over and what it changed last is not on the card. The user is to be told.
    pub fn changes_lost(&self) -> bool {
        self.is_over() && self.api.changes_lost()
    }

    /// Lets go of everything, also of a save that has not ended: another app may start.
    pub fn finish(mut self, card: &mut dyn Card) {
        self.stop_reading(card);
        self.stop_saving(card);
        if let Place::Loading { ticket, .. } = self.place {
            card.cancel(ticket);
        }
        card.app_closed();
    }

    /// Whether a save is at the card.
    pub fn is_saving(&self) -> bool {
        self.save.is_some()
    }

    /// When to call [`Running::serve`] and [`Running::keep`] at the latest, if nothing comes.
    pub fn next_due(&self, now_ms: u64) -> Option<u64> {
        let call = match self.open {
            Open::At(at) | Open::Rest(at) => Some(at),
            Open::None | Open::Asset => None,
        };
        call.into_iter().chain(self.api.next_due(now_ms)).min()
    }
}

#[cfg(test)]
mod tests;
