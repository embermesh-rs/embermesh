//! Requests about the apps on the card, between the UI task that asks and the storage task that
//! owns the card: their order, their tickets, and what becomes of them when the card goes away.
//!
//! These rules hold whatever happens:
//!
//! - Every request that [`Jobs::ask`] takes gets exactly one answer, with its ticket: also when it is
//!   cancelled, when the card is lost and when the node halts. One that is not taken is answered by
//!   the error.
//! - One request runs at a time. They run in the order they came, except that a read does not wait
//!   for a write that waits for the free space to be counted, unless both are about the saved data of
//!   the same app.
//! - A save goes only to the card that the app's data was loaded from ([`Loaded`]). It waits for that
//!   card, also while the store is closed, until the app is closed.
//! - A write that has begun is carried to its end, so that it leaves nothing half done.
//!
//! [`Slots`] decides whether a save has a place to go, for one open store.
//!
//! Requests and answers can hold large buffers that are wiped when they are dropped. The queue is
//! used in a critical section, so its methods never drop one: they hand it back.

extern crate alloc;

use alloc::vec::Vec;

use em_appkit::cfg::{AppId, Broken, Cfg, Perms, parse};
use em_appkit::package::{CODE_MAX, HEAP_MIN};
use em_appkit::shelf::{OpenFail, ReadApp, ReadFail};
use heapless::Deque;
use zeroize::Zeroizing;

/// Requests that can wait.
pub const WAITING: usize = 4;
/// Requests that can be waiting, running, or answered and not taken yet.
pub const OPEN: usize = 8;

/// The id of a store on a card.
pub type CardId = [u8; 16];

/// One opening of a store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Store {
    /// Moves with every opening.
    pub epoch: u32,
    /// The store.
    pub card: CardId,
}

/// What to do on the card.
#[derive(Debug)]
pub enum Request {
    /// List the apps.
    Scan,
    /// Read an app's files, and how much it has saved.
    Read(AppId),
    /// Read a part of an asset.
    Asset {
        /// The app.
        id: AppId,
        /// The asset's name, uppercase.
        name: heapless::String<12>,
        /// Where to begin.
        offset: u32,
        /// How much to read, at most [`ASSET_READ_MAX`](em_ui::app::app_api::ASSET_READ_MAX).
        len: u16,
    },
    /// Load what an app has saved, for its start. Its saves go to this card from then on.
    Load(AppId),
    /// Save this as all of an app's data.
    Save(AppId, SecretBytes),
    /// How much an app has saved.
    Size(AppId),
    /// Delete what an app has saved.
    Delete(AppId),
}

/// An app's data: wiped when dropped, and never printed.
#[derive(PartialEq, Eq)]
pub struct SecretBytes(pub Zeroizing<Vec<u8>>);

impl core::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "<{} bytes>", self.0.len())
    }
}

/// What an app has saved.
#[derive(Debug, PartialEq, Eq)]
pub enum Loaded {
    /// Nothing.
    Nothing,
    /// This.
    Table {
        /// The table.
        data: SecretBytes,
        /// Some saved data was damaged, and this may be an older copy.
        older: bool,
    },
    /// Something that cannot be read. It is never overwritten.
    Damaged,
}

/// An app in the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// Its folder.
    pub id: AppId,
    /// Its description, or why it cannot be opened.
    pub cfg: Result<Cfg, Broken>,
}

/// What a request gave.
#[derive(PartialEq, Eq)]
pub enum Answer {
    /// The apps on the card, in no order, and whether the card has more.
    Apps(Vec<Listed>, bool),
    /// An app's files.
    App(ReadApp),
    /// A part of an asset; shorter than asked for only at the asset's end.
    Asset(Vec<u8>),
    /// What an app has saved, and in which store.
    Loaded(Loaded, Store),
    /// The data is on the card.
    Saved,
    /// Bytes an app has saved.
    Size(u32),
    /// Nothing is left.
    Deleted,
}

impl core::fmt::Debug for Answer {
    /// Of what is on the card only how much it is.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Apps(apps, more) => write!(f, "Apps(<{}>, {more})", apps.len()),
            Self::App(app) => f.debug_tuple("App").field(app).finish(),
            Self::Asset(bytes) => write!(f, "Asset(<{} bytes>)", bytes.len()),
            Self::Loaded(l, store) => f.debug_tuple("Loaded").field(l).field(store).finish(),
            Self::Saved => f.write_str("Saved"),
            Self::Size(n) => write!(f, "Size({n})"),
            Self::Deleted => f.write_str("Deleted"),
        }
    }
}

/// Why a request gave nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardErr {
    /// There is no card in use, or it went away.
    NoCard,
    /// A long job runs, such as a backup.
    Busy,
    /// Too many requests are waiting.
    QueueFull,
    /// The one who asked does not want it any more.
    Cancelled,
    /// There is no such app or asset.
    NotFound,
    /// The app's folder has too many files.
    TooMany,
    /// The app's code or the asset is too large.
    TooBig,
    /// There is no memory.
    NoMemory,
    /// The card is full.
    Full,
    /// What the app has saved cannot be read, so it is not overwritten.
    Damaged,
    /// No data was loaded for this app, so there is nowhere to save.
    NotLoaded,
    /// The card or its filesystem failed.
    Card,
}

impl CardErr {
    /// Why an app could not be read.
    pub fn read_fail(self) -> ReadFail {
        match self {
            Self::Busy | Self::QueueFull => ReadFail::Busy,
            Self::TooMany => ReadFail::Broken(Broken::TooManyFiles),
            Self::TooBig => ReadFail::Broken(Broken::TooBigCode),
            Self::NoMemory => ReadFail::NoMemory,
            Self::NoCard
            | Self::Cancelled
            | Self::NotFound
            | Self::Full
            | Self::Damaged
            | Self::NotLoaded
            | Self::Card => ReadFail::CardStopped,
        }
    }

    /// Why an app did not open, when its saved data could not be loaded.
    pub fn open_fail(self) -> OpenFail {
        match self.read_fail() {
            ReadFail::Busy => OpenFail::Busy,
            ReadFail::NoMemory => OpenFail::NoMemory,
            ReadFail::Broken(_) | ReadFail::CardStopped => OpenFail::CardStopped,
        }
    }
}

/// An app's folder, as the card's walk gives it.
#[derive(Clone, Copy, Debug)]
pub struct Folder<'a> {
    /// `APP.CFG`, if it has one of a possible size.
    pub cfg: Option<&'a [u8]>,
    /// It has a `MAIN.LUA`.
    pub has_main: bool,
    /// Bytes in `APP.CFG` and the sources.
    pub code_bytes: u32,
    /// It has more files than allowed; the other fields are not complete.
    pub too_many: bool,
}

impl Listed {
    /// What the list says about the folder of `id`. Reading the app decides again, from its files.
    pub fn new(id: AppId, f: Folder<'_>, served: Perms) -> Self {
        Self {
            id,
            cfg: check_folder(id, f, served),
        }
    }
}

fn check_folder(id: AppId, f: Folder<'_>, served: Perms) -> Result<Cfg, Broken> {
    if f.too_many {
        return Err(Broken::TooManyFiles);
    }
    let text = f.cfg.ok_or(Broken::NoCfg)?;
    let cfg = parse(text, &id, served)?;
    if !f.has_main {
        return Err(Broken::NoMain);
    }
    let code = f.code_bytes as usize;
    if code > CODE_MAX {
        return Err(Broken::TooBigCode);
    }
    // A little less than what the sources take: the names are not counted here.
    if code.saturating_sub(text.len()) + HEAP_MIN > usize::from(cfg.memory_kib) * 1024 {
        return Err(Broken::CodeOverMemory);
    }
    Ok(cfg)
}

/// What a request is about, without its buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Scan,
    Read(AppId),
    Asset,
    Load(AppId),
    Save(AppId),
    Size(AppId),
    Delete(AppId),
}

impl Kind {
    fn of(r: &Request) -> Self {
        match r {
            Request::Scan => Self::Scan,
            Request::Read(id) => Self::Read(*id),
            Request::Asset { .. } => Self::Asset,
            Request::Load(id) => Self::Load(*id),
            Request::Save(id, _) => Self::Save(*id),
            Request::Size(id) => Self::Size(*id),
            Request::Delete(id) => Self::Delete(*id),
        }
    }

    fn writes(self) -> bool {
        matches!(self, Self::Save(_) | Self::Delete(_))
    }

    /// Whether it is done all the same when the node halts. `bound`: the app whose data was loaded last.
    fn outlasts_halt(self, bound: Option<Bound>) -> bool {
        match self {
            Self::Save(_) | Self::Delete(_) => true,
            // Not that of an app that is about to start.
            Self::Load(id) => bound.is_some_and(|b| b.id == id && b.app_open),
            Self::Scan | Self::Read(_) | Self::Asset | Self::Size(_) => false,
        }
    }

    /// The app whose saved data it reads or writes.
    fn data_of(self) -> Option<AppId> {
        match self {
            Self::Scan | Self::Asset => None,
            Self::Read(id)
            | Self::Load(id)
            | Self::Save(id)
            | Self::Size(id)
            | Self::Delete(id) => Some(id),
        }
    }
}

#[derive(Debug)]
struct Waiting {
    ticket: u32,
    request: Request,
}

#[derive(Clone, Copy, Debug)]
struct Running {
    ticket: u32,
    kind: Kind,
    cancelled: bool,
}

/// The app whose data was loaded last, and the card it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bound {
    id: AppId,
    card: CardId,
    /// The app is still there to save.
    app_open: bool,
}

/// The requests (see the module documentation).
#[derive(Debug)]
pub struct Jobs {
    /// The card in use; `None` while the store is closed.
    card: Option<CardId>,
    /// Counts the openings.
    epoch: u32,
    /// A long job runs.
    working: bool,
    /// The node halts.
    halting: bool,
    last_ticket: u32,
    waiting: heapless::Vec<Waiting, WAITING>,
    running: Option<Running>,
    done: Deque<Done, OPEN>,
    bound: Option<Bound>,
    /// Counts the requests that cost the store.
    losses: u32,
}

/// An answer with its request's ticket.
pub type Done = (u32, Result<Answer, CardErr>);
/// Requests that are over, for the caller to drop outside its critical section.
pub type Dropped = heapless::Vec<Request, WAITING>;

impl Default for Jobs {
    fn default() -> Self {
        Self::new()
    }
}

impl Jobs {
    /// The store is closed.
    pub const fn new() -> Self {
        Self {
            card: None,
            epoch: 0,
            working: false,
            halting: false,
            last_ticket: 0,
            waiting: heapless::Vec::new(),
            running: None,
            done: Deque::new(),
            bound: None,
            losses: 0,
        }
    }

    // ---- the one who asks ------------------------------------------------------------------------

    /// Takes a request; its ticket.
    ///
    /// # Errors
    ///
    /// Why it is not taken, and the request. There is no other answer then.
    pub fn ask(&mut self, r: Request) -> Result<u32, (CardErr, Request)> {
        let kind = Kind::of(&r);
        let refused = match kind {
            Kind::Save(id) => (!self.may_save(id)).then_some(CardErr::NotLoaded),
            _ if self.card.is_none() => Some(CardErr::NoCard),
            // One that waits already is still done.
            Kind::Delete(_) if self.halting => Some(CardErr::Busy),
            _ if self.halting && !self.halt_keeps(kind) => Some(CardErr::Busy),
            _ if self.working => Some(CardErr::Busy),
            _ => None,
        };
        if let Some(e) = refused {
            return Err((e, r));
        }
        let open = self.waiting.len() + usize::from(self.running.is_some()) + self.done.len();
        if open >= OPEN {
            return Err((CardErr::QueueFull, r));
        }
        let ticket = self.last_ticket.wrapping_add(1);
        match self.waiting.push(Waiting { ticket, request: r }) {
            Ok(()) => {
                self.last_ticket = ticket;
                Ok(ticket)
            }
            Err(w) => Err((CardErr::QueueFull, w.request)),
        }
    }

    fn may_save(&self, id: AppId) -> bool {
        self.bound.is_some_and(|b| b.id == id && b.app_open)
    }

    /// The answer is not wanted any more: it becomes [`CardErr::Cancelled`], unless the request is a
    /// write that has begun, which goes on and is answered as ever.
    pub fn cancel(&mut self, ticket: u32) -> Option<Request> {
        if let Some(r) = self.running.as_mut().filter(|r| r.ticket == ticket) {
            r.cancelled = true;
            return None;
        }
        let i = self.waiting.iter().position(|w| w.ticket == ticket)?;
        Some(self.give_up(i, CardErr::Cancelled))
    }

    /// The next answer.
    pub fn take_done(&mut self) -> Option<Done> {
        self.done.pop_front()
    }

    /// Whether the request with this ticket has not begun: something else at the card comes first.
    pub fn waits(&self, ticket: u32) -> bool {
        self.waiting.iter().any(|w| w.ticket == ticket)
    }

    /// How often a request has found the card failing, so that the store was closed for it: the message
    /// history could not be written until it was open again. Wraps.
    pub fn losses(&self) -> u32 {
        self.losses
    }

    /// The app that data was loaded for is closed, or did not start. Its saves still go to the card if
    /// that is in use, but do not wait for it to come back.
    pub fn app_closed(&mut self) -> Dropped {
        if let Some(b) = &mut self.bound {
            b.app_open = false;
        }
        let bound = self.bound;
        let here = self.card;
        self.give_up_all(CardErr::NoCard, |k| {
            matches!(k, Kind::Save(_)) && bound.is_none_or(|b| here != Some(b.card))
        })
    }

    // ---- the storage task --------------------------------------------------------------------------

    /// The store on this card is open.
    pub fn opened(&mut self, card: CardId) -> Store {
        self.card = Some(card);
        self.epoch = self.epoch.wrapping_add(1);
        self.working = false;
        Store {
            epoch: self.epoch,
            card,
        }
    }

    /// The open store, and whether a long job runs on it.
    pub fn store(&self) -> Option<(Store, bool)> {
        let epoch = self.epoch;
        self.card.map(|card| (Store { epoch, card }, self.working))
    }

    /// The store is closed. What waits is answered, except the saves of an app that is still open.
    pub fn closed(&mut self) -> Dropped {
        self.card = None;
        self.working = false;
        if let Some(r) = self.running.take() {
            self.answer(r.ticket, Err(CardErr::NoCard));
        }
        let keep = self.bound.is_some_and(|b| b.app_open);
        self.give_up_all(CardErr::NoCard, |k| !(keep && matches!(k, Kind::Save(_))))
    }

    /// A long job begins or ends. Nothing but a save waits for it.
    pub fn set_working(&mut self, on: bool) -> Dropped {
        self.working = on;
        if !on {
            return Dropped::new();
        }
        self.give_up_all(CardErr::Busy, |k| !matches!(k, Kind::Save(_)))
    }

    /// The node halts, and does not come back from that: nothing new is begun any more. What waits is answered,
    /// except the writes, and the load of the app that runs or is being closed: its last save needs the place
    /// that gives. From now on only such a load and saves are taken.
    pub fn halt(&mut self) -> Dropped {
        self.halting = true;
        let bound = self.bound;
        self.give_up_all(CardErr::Busy, |k| !k.outlasts_halt(bound))
    }

    /// Whether the request that runs is carried to its end in a halt.
    pub fn halt_goes_on(&self) -> bool {
        self.running.is_some_and(|r| self.halt_keeps(r.kind))
    }

    fn halt_keeps(&self, k: Kind) -> bool {
        k.outlasts_halt(self.bound)
    }

    /// The next request to run; answer it with [`Jobs::finish`]. `counted`: the free space is known,
    /// so a write does not disturb the count.
    pub fn next(&mut self, counted: bool) -> Option<Request> {
        if self.running.is_some() {
            return None;
        }
        let i = self.next_index(counted)?;
        let w = self.waiting.remove(i);
        self.running = Some(Running {
            ticket: w.ticket,
            kind: Kind::of(&w.request),
            cancelled: false,
        });
        Some(w.request)
    }

    fn next_index(&self, counted: bool) -> Option<usize> {
        let kinds = || self.waiting.iter().map(|w| Kind::of(&w.request));
        kinds().enumerate().position(|(i, k)| {
            self.may_run(k, counted)
                // An earlier request for the same data that has to wait, a write, comes first.
                && !kinds()
                    .take(i)
                    .any(|before| before.data_of().is_some() && before.data_of() == k.data_of())
        })
    }

    fn may_run(&self, k: Kind, counted: bool) -> bool {
        let Some(card) = self.card else {
            return false;
        };
        match k {
            Kind::Save(id) => {
                counted && !self.working && self.bound.is_some_and(|b| b.id == id && b.card == card)
            }
            Kind::Delete(_) => counted && !self.working,
            _ => !self.working,
        }
    }

    /// Whether [`Jobs::next`] has a request.
    pub fn has_next(&self, counted: bool) -> bool {
        self.running.is_none() && self.next_index(counted).is_some()
    }

    /// Whether only the count of the free space holds up a write.
    pub fn count_awaited(&self) -> bool {
        self.waiting
            .iter()
            .map(|w| Kind::of(&w.request))
            .any(|k| k.writes() && self.may_run(k, true))
    }

    /// The request that runs should stop: nobody wants its answer, and it changes nothing.
    pub fn stop_wanted(&self) -> bool {
        self.running
            .is_some_and(|r| r.cancelled && !r.kind.writes())
    }

    /// Answers the request that runs.
    pub fn finish(&mut self, result: Result<Answer, CardErr>) {
        let Some(r) = self.running.take() else {
            return;
        };
        if let (Kind::Load(id), false) = (r.kind, r.cancelled) {
            let good = matches!(
                result,
                Ok(Answer::Loaded(Loaded::Nothing | Loaded::Table { .. }, _))
            );
            // One app at a time: whatever was loaded before is over.
            self.bound = self.card.filter(|_| good).map(|card| Bound {
                id,
                card,
                app_open: true,
            });
        }
        self.answer(r.ticket, result);
    }

    /// The card has failed in the request that runs, and the store closes: answers it.
    pub fn lost(&mut self) {
        self.losses = self.losses.wrapping_add(1);
        self.finish(Err(CardErr::Card));
    }

    fn answer(&mut self, ticket: u32, result: Result<Answer, CardErr>) {
        // There is always room: `ask` counts every open request, and an answer replaces one.
        let pushed = self.done.push_back((ticket, result));
        debug_assert!(pushed.is_ok());
    }

    fn give_up(&mut self, i: usize, e: CardErr) -> Request {
        let w = self.waiting.remove(i);
        self.answer(w.ticket, Err(e));
        w.request
    }

    fn give_up_all(&mut self, e: CardErr, which: impl Fn(Kind) -> bool) -> Dropped {
        let mut out = Dropped::new();
        while let Some(i) = self
            .waiting
            .iter()
            .position(|w| which(Kind::of(&w.request)))
        {
            let r = self.give_up(i, e);
            // As large as `waiting`.
            let _ = out.push(r);
        }
        out
    }
}

/// How a save begins.
#[derive(Debug, PartialEq, Eq)]
pub enum SaveTo<S> {
    /// Here.
    Slot(S),
    /// The app's data has to be loaded first, for the place that gives.
    LoadFirst,
    /// Nowhere: a load has failed, or said that the data is damaged.
    Nowhere(CardErr),
}

#[derive(Debug)]
enum Place<S> {
    Slot(S),
    Nowhere(CardErr),
}

/// Where the next save of an app's data goes, for one open store: make a new one with every opening,
/// because a place is good only for the store it came from. It knows one app, the one used last.
#[derive(Debug)]
pub struct Slots<S> {
    place: Option<(AppId, Place<S>)>,
}

impl<S> Default for Slots<S> {
    fn default() -> Self {
        Self { place: None }
    }
}

impl<S> Slots<S> {
    /// A load or a save has ended well and gave this place.
    pub fn found(&mut self, id: AppId, slot: S) {
        self.place = Some((id, Place::Slot(slot)));
    }

    /// A load has failed, or the data is damaged ([`CardErr::Damaged`]): nothing is saved until the
    /// data was deleted, or a later load works.
    pub fn failed(&mut self, id: AppId, e: CardErr) {
        self.place = Some((id, Place::Nowhere(e)));
    }

    /// The app's data is about to be deleted: no place from before is good any more.
    pub fn deleting(&mut self, id: AppId) {
        self.place.take_if(|(i, _)| *i == id);
    }

    /// Begins a save. A place is handed out once: until [`Slots::found`] is called with the next one,
    /// as after a save that failed, the data is loaded first.
    pub fn save(&mut self, id: AppId) -> SaveTo<S> {
        match self.place.take_if(|(i, _)| *i == id) {
            None => SaveTo::LoadFirst,
            Some((_, Place::Slot(s))) => SaveTo::Slot(s),
            Some((_, Place::Nowhere(e))) => {
                self.failed(id, e);
                SaveTo::Nowhere(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    const A: CardId = [1; 16];
    const B: CardId = [2; 16];
    const STORE: Store = Store { epoch: 1, card: A };

    fn nothing() -> Result<Answer, CardErr> {
        Ok(Answer::Loaded(Loaded::Nothing, STORE))
    }

    fn id(s: &str) -> AppId {
        AppId::new(s.as_bytes()).unwrap()
    }

    fn save(app: &str, n: u8) -> Request {
        Request::Save(id(app), SecretBytes(Zeroizing::new(vec![n])))
    }

    fn open() -> Jobs {
        let mut j = Jobs::new();
        j.opened(A);
        j
    }

    /// An open store, and an app whose data was loaded from it.
    fn loaded(app: &str) -> Jobs {
        let mut j = open();
        load(&mut j, app);
        j
    }

    fn load(j: &mut Jobs, app: &str) {
        let t = j.ask(Request::Load(id(app))).unwrap();
        assert!(matches!(j.next(false), Some(Request::Load(_))));
        j.finish(nothing());
        assert_eq!(j.take_done().unwrap().0, t);
    }

    fn errors(j: &mut Jobs) -> Vec<(u32, CardErr)> {
        core::iter::from_fn(|| j.take_done())
            .map(|(t, r)| (t, r.unwrap_err()))
            .collect()
    }

    #[test]
    fn every_opening_of_a_store_has_its_number() {
        let mut j = Jobs::new();
        assert_eq!(j.store(), None);
        let first = j.opened(A);
        assert_eq!(j.store(), Some((first, false)));
        j.set_working(true);
        assert_eq!(j.store(), Some((first, true)));
        j.closed();
        assert_eq!(j.store(), None);
        let second = j.opened(A);
        assert!(second.card == A && second.epoch != first.epoch);
        assert_eq!(j.store(), Some((second, false)));
    }

    #[test]
    fn a_request_that_costs_the_store_is_counted() {
        let mut j = open();
        let t = j.ask(Request::Scan).unwrap();
        assert!(j.waits(t) && !j.waits(t + 1));
        j.next(true).unwrap();
        assert!(!j.waits(t), "it has begun");
        // Also when nobody wants the answer any more.
        j.cancel(t);
        j.lost();
        j.closed();
        assert_eq!(errors(&mut j), [(t, CardErr::Card)]);
        assert_eq!(j.losses(), 1);
        // Any other failure costs nothing, nor does a card that is taken out.
        j.opened(A);
        j.ask(Request::Scan).unwrap();
        j.next(true).unwrap();
        j.finish(Err(CardErr::Card));
        j.closed();
        assert_eq!(j.losses(), 1);
    }

    #[test]
    fn debug_output_has_only_lengths() {
        let name = heapless::String::try_from("HUSH.TXT").unwrap();
        let listed = Listed {
            id: id("SECRET"),
            cfg: Err(Broken::NoCfg),
        };
        let file = em_appkit::package::FileBuf {
            name,
            data: vec![104; 5],
        };
        let app = ReadApp {
            files: vec![file],
            saved_data: Some(3),
        };
        let table = Loaded::Table {
            data: SecretBytes(Zeroizing::new(vec![104; 5])),
            older: false,
        };
        for a in [
            Answer::Apps(vec![listed], false),
            Answer::App(app),
            Answer::Asset(vec![104; 5]),
            Answer::Loaded(table, Store { epoch: 1, card: A }),
        ] {
            let shown = std::format!("{a:?}");
            assert!(
                shown.contains("<5 bytes>") || shown.contains("<1>"),
                "{shown}"
            );
            for no in ["104", "HUSH", "SECRET"] {
                assert!(!shown.contains(no), "{shown}");
            }
        }
    }

    #[test]
    fn requests_run_one_at_a_time_in_order() {
        let mut j = open();
        let a = j.ask(Request::Scan).unwrap();
        let b = j.ask(Request::Size(id("DICE"))).unwrap();
        assert!(matches!(j.next(true), Some(Request::Scan)));
        assert!(j.next(true).is_none(), "one runs");
        assert!(!j.has_next(true));
        j.finish(Ok(Answer::Apps(Vec::new(), false)));
        assert!(matches!(j.next(true), Some(Request::Size(_))));
        j.finish(Ok(Answer::Size(7)));
        assert_eq!(
            j.take_done(),
            Some((a, Ok(Answer::Apps(Vec::new(), false))))
        );
        assert_eq!(j.take_done(), Some((b, Ok(Answer::Size(7)))));
        assert_eq!(j.take_done(), None);
        j.finish(Ok(Answer::Saved));
        assert_eq!(j.take_done(), None, "nothing ran");
    }

    #[test]
    fn nothing_is_taken_without_a_store() {
        let mut j = Jobs::new();
        for r in [
            Request::Scan,
            Request::Read(id("A")),
            Request::Load(id("A")),
            Request::Size(id("A")),
            Request::Delete(id("A")),
        ] {
            assert_eq!(j.ask(r).unwrap_err().0, CardErr::NoCard);
        }
        assert_eq!(j.ask(save("A", 1)).unwrap_err().0, CardErr::NotLoaded);
        assert!(!j.has_next(true) && !j.count_awaited());
    }

    #[test]
    fn a_full_queue_refuses_and_answers_nobody_takes_count_too() {
        let mut j = open();
        for _ in 0..WAITING {
            j.ask(Request::Scan).unwrap();
        }
        assert_eq!(j.ask(Request::Scan).unwrap_err().0, CardErr::QueueFull);
        assert_eq!(j.closed().len(), WAITING);
        j.opened(A);
        for _ in 0..WAITING {
            j.ask(Request::Scan).unwrap();
        }
        j.closed();
        j.opened(A);
        assert_eq!(j.ask(Request::Scan).unwrap_err().0, CardErr::QueueFull);
        assert_eq!(errors(&mut j).len(), OPEN);
        assert!(j.ask(Request::Scan).is_ok());
    }

    #[test]
    fn writes_wait_for_the_count_and_reads_pass_them() {
        let mut j = loaded("DICE");
        j.ask(save("DICE", 1)).unwrap();
        assert!(j.count_awaited());
        assert!(!j.has_next(false));
        j.ask(Request::Size(id("DICE"))).unwrap();
        assert!(!j.has_next(false), "the size after the save, not before");
        j.ask(Request::Scan).unwrap();
        assert!(matches!(j.next(false), Some(Request::Scan)));
        j.finish(Err(CardErr::Card));
        assert!(!j.has_next(false));
        assert!(matches!(j.next(true), Some(Request::Save(..))));
        assert!(!j.count_awaited());
        j.finish(Ok(Answer::Saved));
        assert!(matches!(j.next(false), Some(Request::Size(_))));
    }

    #[test]
    fn a_deletion_waits_for_the_count_too() {
        let mut j = open();
        j.ask(Request::Scan).unwrap();
        j.ask(Request::Delete(id("A"))).unwrap();
        j.ask(Request::Load(id("A"))).unwrap();
        assert!(j.count_awaited(), "also behind a read");
        assert!(matches!(j.next(false), Some(Request::Scan)));
        j.finish(Err(CardErr::Card));
        assert!(j.next(false).is_none(), "nor a load before the deletion");
        assert!(matches!(j.next(true), Some(Request::Delete(_))));
    }

    #[test]
    fn a_cancelled_request_is_answered_once() {
        let mut j = open();
        let a = j.ask(Request::Read(id("A"))).unwrap();
        let b = j.ask(Request::Read(id("B"))).unwrap();
        assert!(matches!(j.cancel(b), Some(Request::Read(_))));
        assert_eq!(j.take_done(), Some((b, Err(CardErr::Cancelled))));
        assert!(j.cancel(b).is_none());
        j.next(true).unwrap();
        assert!(!j.stop_wanted());
        assert!(j.cancel(a).is_none());
        assert!(j.stop_wanted());
        j.finish(Err(CardErr::Cancelled));
        assert_eq!(j.take_done(), Some((a, Err(CardErr::Cancelled))));
        assert!(j.cancel(a).is_none() && j.cancel(99).is_none());
        assert_eq!(j.take_done(), None);
    }

    #[test]
    fn a_write_that_has_begun_ends_also_when_cancelled() {
        let mut j = open();
        let t = j.ask(Request::Delete(id("A"))).unwrap();
        j.next(true).unwrap();
        j.cancel(t);
        assert!(!j.stop_wanted());
        j.finish(Ok(Answer::Deleted));
        assert_eq!(j.take_done(), Some((t, Ok(Answer::Deleted))));
    }

    #[test]
    fn a_lost_card_answers_everything_but_saves() {
        let mut j = loaded("DICE");
        let running = j.ask(Request::Read(id("A"))).unwrap();
        j.next(true).unwrap();
        let s = j.ask(save("DICE", 3)).unwrap();
        let del = j.ask(Request::Delete(id("B"))).unwrap();
        let dropped = j.closed();
        assert!(matches!(dropped.as_slice(), [Request::Delete(_)]));
        assert_eq!(
            errors(&mut j),
            [(running, CardErr::NoCard), (del, CardErr::NoCard)]
        );
        // The storage task may still answer what it ran: there is no second answer.
        j.finish(Err(CardErr::Card));
        assert_eq!(j.take_done(), None);

        // Another card gets nothing.
        j.opened(B);
        assert!(!j.has_next(true) && !j.count_awaited());
        assert!(j.closed().is_empty());
        j.opened(A);
        assert!(matches!(j.next(true), Some(Request::Save(..))));
        j.finish(Ok(Answer::Saved));
        assert_eq!(j.take_done(), Some((s, Ok(Answer::Saved))));
    }

    #[test]
    fn a_save_can_be_asked_for_while_the_card_is_away() {
        let mut j = loaded("DICE");
        j.closed();
        assert!(j.ask(save("DICE", 1)).is_ok());
        assert_eq!(j.ask(save("CHAT", 1)).unwrap_err().0, CardErr::NotLoaded);
        j.opened(A);
        assert!(j.has_next(true));
    }

    #[test]
    fn saves_of_a_closed_app_do_not_wait_for_a_card() {
        let mut j = loaded("DICE");
        let t = j.ask(save("DICE", 1)).unwrap();
        assert!(j.app_closed().is_empty(), "the card is there");
        assert!(j.has_next(true));
        assert_eq!(j.ask(save("DICE", 2)).unwrap_err().0, CardErr::NotLoaded);
        assert_eq!(j.closed().len(), 1);
        assert_eq!(errors(&mut j), [(t, CardErr::NoCard)]);

        let mut j = loaded("DICE");
        j.closed();
        let t = j.ask(save("DICE", 1)).unwrap();
        assert_eq!(j.app_closed().len(), 1, "it is not");
        assert_eq!(errors(&mut j), [(t, CardErr::NoCard)]);

        let mut j = loaded("DICE");
        j.closed();
        j.opened(B);
        j.ask(save("DICE", 1)).unwrap();
        assert_eq!(j.app_closed().len(), 1, "another one is");
    }

    #[test]
    fn a_load_that_gave_nothing_to_go_on_from_allows_no_save() {
        for bad in [
            Ok(Answer::Loaded(Loaded::Damaged, STORE)),
            Err(CardErr::Card),
            Err(CardErr::NoMemory),
        ] {
            let mut j = loaded("DICE");
            j.ask(Request::Load(id("DICE"))).unwrap();
            j.next(true).unwrap();
            j.finish(bad);
            assert_eq!(j.ask(save("DICE", 1)).unwrap_err().0, CardErr::NotLoaded);
        }
    }

    #[test]
    fn a_long_job_refuses_all_but_saves() {
        let mut j = loaded("DICE");
        let r = j.ask(Request::Read(id("A"))).unwrap();
        let d = j.ask(Request::Delete(id("A"))).unwrap();
        let s = j.ask(save("DICE", 1)).unwrap();
        assert_eq!(j.set_working(true).len(), 2);
        assert_eq!(errors(&mut j), [(r, CardErr::Busy), (d, CardErr::Busy)]);
        assert_eq!(j.ask(Request::Scan).unwrap_err().0, CardErr::Busy);
        assert!(!j.has_next(true) && j.ask(save("DICE", 2)).is_ok());
        assert!(j.set_working(false).is_empty());
        j.next(true).unwrap();
        j.finish(Ok(Answer::Saved));
        assert_eq!(j.take_done().unwrap().0, s);
        // A job that ends with the card.
        j.set_working(true);
        j.closed();
        j.opened(A);
        assert!(j.ask(Request::Scan).is_ok());
    }

    #[test]
    fn a_halt_keeps_the_writes_and_the_load_of_the_app_that_runs() {
        let mut j = loaded("DICE");
        let load = j.ask(Request::Load(id("DICE"))).unwrap();
        let read = j.ask(Request::Read(id("A"))).unwrap();
        let other = j.ask(Request::Load(id("A"))).unwrap();
        let s = j.ask(save("DICE", 1)).unwrap();
        assert_eq!(j.halt().len(), 2);
        assert_eq!(
            errors(&mut j),
            [(read, CardErr::Busy), (other, CardErr::Busy)]
        );
        for r in [
            Request::Scan,
            Request::Read(id("DICE")),
            Request::Size(id("DICE")),
            Request::Load(id("A")),
            Request::Delete(id("DICE")),
        ] {
            assert_eq!(j.ask(r).unwrap_err().0, CardErr::Busy);
        }
        // The load first: the save needs what it finds.
        assert!(matches!(j.next(true), Some(Request::Load(_))));
        assert!(j.halt_goes_on());
        j.finish(Ok(Answer::Loaded(Loaded::Nothing, STORE)));
        assert!(matches!(j.next(true), Some(Request::Save(..))));
        assert!(j.halt_goes_on());
        j.finish(Ok(Answer::Saved));
        let done = [j.take_done().unwrap().0, j.take_done().unwrap().0];
        assert_eq!(done, [load, s]);
        // Another opening changes nothing about it.
        j.closed();
        j.opened(A);
        assert_eq!(j.ask(Request::Scan).unwrap_err().0, CardErr::Busy);
        // The app is closed: loading its data now would be for a new start.
        j.app_closed();
        let again = j.ask(Request::Load(id("DICE")));
        assert_eq!(again.unwrap_err().0, CardErr::Busy);
    }

    #[test]
    fn a_halt_ends_what_nobody_needs_any_more() {
        for (r, goes_on) in [
            (Request::Scan, false),
            (Request::Read(id("DICE")), false),
            (Request::Size(id("DICE")), false),
            (Request::Load(id("A")), false),
            (Request::Load(id("DICE")), true),
            (Request::Delete(id("A")), true),
        ] {
            let mut j = loaded("DICE");
            assert!(!j.halt_goes_on(), "nothing runs");
            j.ask(r).unwrap();
            let kind = Kind::of(&j.next(true).unwrap());
            assert!(j.halt().is_empty());
            assert_eq!(j.halt_goes_on(), goes_on, "{kind:?}");
        }
    }

    /// Every ticket is answered exactly once, whatever comes in whatever order.
    #[test]
    fn every_request_gets_exactly_one_answer() {
        for seed in 1..=400u32 {
            let mut x = seed;
            let mut rnd = |n: u32| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x % n
            };
            let mut j = Jobs::new();
            let mut asked: Vec<u32> = Vec::new();
            let mut answered: Vec<u32> = Vec::new();
            for _ in 0..300 {
                let app = id(["A", "B"][rnd(2) as usize]);
                match rnd(14) {
                    0..=4 => {
                        let r = match rnd(6) {
                            0 => Request::Scan,
                            1 => Request::Read(app),
                            2 => Request::Load(app),
                            3 => Request::Size(app),
                            4 => Request::Delete(app),
                            _ => save(app.as_str(), 1),
                        };
                        if let Ok(t) = j.ask(r) {
                            asked.push(t);
                        }
                    }
                    5 => {
                        if let Some(t) = asked.last() {
                            j.cancel(*t);
                        }
                    }
                    6 => {
                        j.closed();
                    }
                    7 => {
                        j.opened(if rnd(2) == 0 { A } else { B });
                    }
                    8 => {
                        j.set_working(rnd(3) == 0);
                    }
                    9 => {
                        j.app_closed();
                    }
                    10 | 11 => {
                        let had = j.has_next(true);
                        assert_eq!(j.next(true).is_some(), had);
                    }
                    12 => j.finish(nothing()),
                    _ => answered.extend(j.take_done().map(|d| d.0)),
                }
            }
            j.closed();
            j.app_closed();
            answered.extend(core::iter::from_fn(|| j.take_done()).map(|d| d.0));
            answered.sort_unstable();
            assert_eq!(answered, asked, "seed {seed}");
        }
    }

    #[test]
    fn a_save_needs_a_place_from_a_load_that_worked() {
        let mut s: Slots<u32> = Slots::default();
        let (a, b) = (id("A"), id("B"));
        assert_eq!(s.save(a), SaveTo::LoadFirst);
        s.found(a, 7);
        assert_eq!(s.save(b), SaveTo::LoadFirst, "not another app's");
        assert_eq!(s.save(a), SaveTo::Slot(7));
        assert_eq!(s.save(a), SaveTo::LoadFirst, "once: that save may fail");
        s.found(a, 8);
        s.deleting(b);
        assert_eq!(s.save(a), SaveTo::Slot(8));
        s.found(a, 9);
        s.deleting(a);
        assert_eq!(s.save(a), SaveTo::LoadFirst, "not across a deletion");
        for e in [CardErr::Damaged, CardErr::Card] {
            s.failed(a, e);
            assert_eq!(s.save(a), SaveTo::Nowhere(e));
            assert_eq!(s.save(a), SaveTo::Nowhere(e), "and it stays so");
        }
        s.deleting(a);
        assert_eq!(s.save(a), SaveTo::LoadFirst, "deleted: a new beginning");
    }

    fn folder(cfg: &[u8]) -> Folder<'_> {
        Folder {
            cfg: Some(cfg),
            has_main: true,
            code_bytes: cfg.len() as u32 + 100,
            too_many: false,
        }
    }

    #[test]
    fn the_list_says_what_is_wrong_with_a_folder() {
        let text = b"api=1\nid=DICE\nname=Dice\nversion=1\npermissions=fullscreen\n";
        let good = folder(text);
        let list = |f| Listed::new(id("DICE"), f, Perms::FULLSCREEN).cfg;
        assert_eq!(list(good).unwrap().name, "Dice");
        let bad = |f| list(f).unwrap_err();
        assert_eq!(
            bad(Folder {
                cfg: None,
                too_many: true,
                ..good
            }),
            Broken::TooManyFiles
        );
        assert_eq!(bad(Folder { cfg: None, ..good }), Broken::NoCfg);
        assert_eq!(bad(folder(b"what")), Broken::BadCfg);
        assert_eq!(
            bad(Folder {
                has_main: false,
                ..good
            }),
            Broken::NoMain
        );
        let sized = |code_bytes| Folder { code_bytes, ..good };
        assert_eq!(bad(sized(u32::MAX)), Broken::TooBigCode);
        assert_eq!(bad(sized(CODE_MAX as u32)), Broken::CodeOverMemory);
        let fits = (256 * 1024 - HEAP_MIN + text.len()) as u32;
        assert!(list(sized(fits)).is_ok());
        assert_eq!(bad(sized(fits + 1)), Broken::CodeOverMemory);
        assert_eq!(
            Listed::new(id("DICE"), good, Perms::NONE).cfg,
            Err(Broken::NeedsNewer)
        );
        assert_eq!(
            Listed::new(id("CHAT"), good, Perms::FULLSCREEN).cfg,
            Err(Broken::IdMismatch)
        );
    }

    #[test]
    fn errors_become_what_the_user_reads() {
        assert_eq!(CardErr::Busy.read_fail(), ReadFail::Busy);
        assert_eq!(
            CardErr::TooMany.read_fail(),
            ReadFail::Broken(Broken::TooManyFiles)
        );
        assert_eq!(
            CardErr::TooBig.read_fail(),
            ReadFail::Broken(Broken::TooBigCode)
        );
        assert_eq!(CardErr::NotFound.read_fail(), ReadFail::CardStopped);
        assert_eq!(CardErr::NoMemory.open_fail(), OpenFail::NoMemory);
        assert_eq!(CardErr::QueueFull.open_fail(), OpenFail::Busy);
        assert_eq!(CardErr::Card.open_fail(), OpenFail::CardStopped);
    }

    #[test]
    fn saved_data_is_never_printed() {
        let r = Request::Save(id("A"), SecretBytes(Zeroizing::new(vec![77, 78])));
        let s = std::format!("{r:?}");
        assert!(s.contains("<2 bytes>") && !s.contains("77"), "{s}");
    }
}
