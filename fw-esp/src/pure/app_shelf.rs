//! The apps on the card as the UI sees them, and the way from "open" to a start: em-appkit's
//! [`Shelf`] with the card, the flash and the WiFi around it, all of them behind [`Platform`].
//!
//! [`AppShelf`] belongs to the UI task. It is told of the UI's commands ([`AppShelf::cmd`]) and looks
//! after everything else in [`AppShelf::poll`], which the UI task calls whenever something may have
//! come: an answer of the card, a written approval, another state of the card, or time
//! ([`AppShelf::wait_ms`]). It never waits.
//!
//! What it adds to the rules of [`Shelf`]:
//!
//! - An answer counts only with the ticket of the request it was asked for with; every request that
//!   nobody waits for any more is cancelled.
//! - The files of an app are hashed a piece at a time, [`HASH_PIECE`] bytes in a turn: all of them at
//!   once would hold up the radio's packets, Bluetooth and the screen.
//! - The saved data is loaded before a start, and not before the last app has saved its own. An app that
//!   was allowed when there was none does not start when there is some: the owner is asked again. When the
//!   card cannot say, no app starts.
//! - While an app runs in the background ([`Platform::kept`]) another one can be opened, checked and
//!   allowed. Only when it is about to start does the first one have to close
//!   ([`AppShelf::wants_room`]). What belongs to the one that runs is not touched meanwhile: it cannot
//!   be opened a second time, its approval cannot be withdrawn and its data not be deleted.
//! - Right before a start the approvals and the WiFi are looked at once more.
//! - After a factory reset of the approvals nothing from before goes on.
//! - The list follows the card: it is read again after every opening of the store. Not when reading it
//!   has failed: the failure may be what closed the store, and the message history needs that. Then it is
//!   read when the owner asks for it, or when the card was taken out or is another one.

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use em_appkit::approval::{Approvals, Check, Written};
use em_appkit::cfg::{AppId, Perms};
use em_appkit::package::{Hashing, Package};
use em_appkit::shelf::{
    OldData, OpenFail, ReadApp, ReadFail, Shelf, ShelfIn, ShelfOut, ShelfState,
};
use em_ui::model::{
    AllowedApp, AppCmd, AppCmdErr, AppResult, AppRun, AskInfo, CARD_APPS_MAX, CardApp,
    CardAppState, CardState, Opening,
};

use super::app_back::{Room, room};
use super::app_jobs::{Answer, CardErr, CardId, Done, Listed, Loaded, Request, SecretBytes, Store};

/// How often [`AppShelf::poll`] wants to be called while an approval is being written, ms.
const SAVE_POLL_MS: u32 = 500;
/// The most of an app that is hashed in one [`AppShelf::poll`], bytes.
pub const HASH_PIECE: usize = 8 * 1024;

/// The card, as far as apps are concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardView {
    /// No card in the slot.
    None,
    /// The card is being opened.
    Starting,
    /// It cannot be used, or not yet.
    Unusable,
    /// The store is open.
    Open {
        /// Moves with every opening.
        epoch: u32,
        /// The store.
        card: CardId,
        /// A long job runs: nothing is read for apps.
        working: bool,
    },
}

/// What an app starts with.
#[derive(Debug, PartialEq, Eq)]
pub enum StartData {
    /// What it has saved.
    Table {
        /// The table; empty when it has saved nothing.
        data: Option<SecretBytes>,
        /// Tell the user: "Some saved data was damaged. An older copy may be in use."
        older: bool,
    },
    /// What it has saved cannot be read. It must not save, so that nothing is overwritten.
    Damaged,
}

impl From<Loaded> for StartData {
    fn from(l: Loaded) -> Self {
        match l {
            Loaded::Nothing => Self::Table {
                data: None,
                older: false,
            },
            Loaded::Table { data, older } => Self::Table {
                data: Some(data),
                older,
            },
            Loaded::Damaged => Self::Damaged,
        }
    }
}

/// A checked app that the owner has allowed.
#[derive(Debug)]
pub struct StartApp {
    /// The very files that were checked.
    pub package: Package,
    /// What it may do, from its approval.
    pub perms: Perms,
    /// Its data.
    pub data: StartData,
    /// The store the data came from.
    pub store: Store,
}

/// What the shelf needs of the firmware.
pub trait Platform {
    /// The card now.
    fn card(&self) -> CardView;
    /// Asks the storage task.
    ///
    /// # Errors
    ///
    /// Why not. There is no other answer then.
    fn ask(&mut self, r: Request) -> Result<u32, CardErr>;
    /// The answer is not wanted any more. It may still come.
    fn cancel(&mut self, ticket: u32);
    /// The next answer of the storage task.
    fn take_done(&mut self) -> Option<Done>;
    /// The app whose data was loaded last does not run (any more).
    fn app_closed(&mut self);
    /// The last app is still there, or saves what it has changed: no data may be loaded for another.
    fn app_busy(&self) -> bool;
    /// The app that runs in the background, until it has ended. What it has changed last may still be on its
    /// way to the card then: [`Platform::app_busy`] says that.
    fn kept(&self) -> Option<AppRun> {
        None
    }
    /// Brings that app back to the front.
    ///
    /// # Errors
    ///
    /// Why not: [`AppCmdErr::NotFound`] also when it is to end already.
    fn show(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        let _ = run;
        Err(AppCmdErr::NotFound)
    }
    /// Closes that app, because the user wants it.
    ///
    /// # Errors
    ///
    /// Why not.
    fn close(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        let _ = run;
        Err(AppCmdErr::NotFound)
    }
    /// The WiFi has the memory that an app needs.
    fn wifi_on(&self) -> bool;
    /// An approval has to be written: whoever writes the flash should look.
    fn write_waits(&mut self);
    /// The next result of a write.
    fn take_written(&mut self) -> Option<Written>;
    /// Moves when the approvals were forgotten.
    fn resets(&self) -> u32;
    /// Starts the app.
    ///
    /// # Errors
    ///
    /// Why it did not start.
    fn start(&mut self, app: StartApp) -> Result<(), OpenFail>;
}

/// A start that waits for the app's saved data.
#[derive(Debug)]
struct Starting {
    /// `None`: not asked for yet, because the last app is still there.
    ticket: Option<u32>,
    package: Package,
    perms: Perms,
    old: OldData,
}

/// The list of apps.
#[derive(Debug, Default)]
struct List {
    /// It has to be read, once that is possible.
    wanted: bool,
    /// Somebody has looked at it since the start of the node.
    used: bool,
    asked: Option<u32>,
    /// All apps by name, and whether the card has more; `None` while it was not read.
    apps: Option<(Vec<Listed>, bool)>,
    /// Reading it failed. It stays so when the store is opened again.
    failed: bool,
    /// The card in use, or the one that was last.
    card: Option<CardId>,
}

/// A `Revoke` whose write has not ended.
#[derive(Debug)]
struct Revoke {
    id: AppId,
    slot: usize,
    revision: u32,
}

/// The apps on the card, for the UI task (see the module documentation).
#[derive(Debug)]
pub struct AppShelf {
    shelf: Shelf,
    served: Perms,
    rev: u32,
    resets: u32,
    card: CardView,
    list: List,
    /// The storage task's ticket and the shelf's, for the app being read.
    read: Option<(u32, u64)>,
    /// The app that was read is being hashed: the shelf's ticket, and how much it has saved.
    hashing: Option<(u64, Hashing, Option<u32>)>,
    /// The deletion the shelf waits for.
    deletion: Option<u32>,
    starting: Option<Starting>,
    /// Why the app did not open, when the shelf does not know it.
    refused: Option<OpenFail>,
    /// The owner has allowed the app that is being opened: until it starts or fails, that is being
    /// carried out.
    decided: bool,
    user_deletion: Option<(u32, AppId)>,
    size: Option<(u32, AppId)>,
    sizes: Vec<(AppId, u32)>,
    revokes: Vec<Revoke>,
    results: VecDeque<AppResult>,
}

impl AppShelf {
    /// Nothing is read yet. `served` are the permissions this firmware can serve.
    pub fn new(served: Perms) -> Self {
        Self {
            shelf: Shelf::serving(served),
            served,
            rev: 1,
            resets: 0,
            card: CardView::None,
            list: List::default(),
            read: None,
            hashing: None,
            deletion: None,
            starting: None,
            refused: None,
            decided: false,
            user_deletion: None,
            size: None,
            sizes: Vec::new(),
            revokes: Vec::new(),
            results: VecDeque::new(),
        }
    }

    /// The permissions this firmware can serve.
    pub fn served(&self) -> Perms {
        self.served
    }

    fn changed(&mut self) {
        self.rev = self.rev.wrapping_add(1);
    }

    /// When to call [`AppShelf::poll`] at the latest, ms; `None`: only when something has come.
    pub fn wait_ms(&self) -> Option<u32> {
        if self.is_hashing() {
            return Some(0);
        }
        matches!(self.shelf.state(), ShelfState::Saving(_)).then_some(SAVE_POLL_MS)
    }

    /// Whether an app that the owner has opened and allowed waits for the end of the one in the
    /// background, which is to be closed now. [`AppShelf::poll`] goes on when that is over.
    pub fn wants_room(&self, p: &dyn Platform) -> bool {
        let waits = self.starting.as_ref().is_some_and(|s| s.ticket.is_none());
        waits && room(p.kept(), p.app_busy()) == Room::CloseFirst
    }

    /// Whether the owner's approval still lets the app `id` run in the background. It cannot be withdrawn
    /// while the app does, but a factory reset forgets all.
    pub fn may_stay(id: AppId, a: &Approvals) -> bool {
        a.iter()
            .any(|x| x.id == id && x.perms.has(Perms::BACKGROUND))
    }

    /// An app is being hashed: every [`AppShelf::poll`] does a piece of it.
    pub fn is_hashing(&self) -> bool {
        self.hashing.is_some()
    }

    // ---- what comes ----------------------------------------------------------------------------------

    /// Takes in all that has come since the last call. `now_ms` is a clock that never goes back.
    pub fn poll(&mut self, now_ms: u64, a: &mut Approvals, p: &mut dyn Platform) {
        self.follow_reset(a, p);
        self.follow_card(p.card());
        // Before the answers: at most a piece in a turn.
        self.hash(a, p);
        while let Some(w) = p.take_written() {
            self.written(w, a, p);
        }
        while let Some((ticket, result)) = p.take_done() {
            self.answered(ticket, result, a, p);
        }
        self.load(p);
        if matches!(self.shelf.state(), ShelfState::Saving(_)) {
            self.drive(ShelfIn::Tick(now_ms), a, p);
        }
        self.scan(p);
    }

    /// The approvals were forgotten: nothing from before goes on.
    fn follow_reset(&mut self, a: &mut Approvals, p: &mut dyn Platform) {
        let resets = p.resets();
        if self.resets == resets {
            return;
        }
        self.resets = resets;
        self.revokes.clear();
        self.leave(a, p);
    }

    fn follow_card(&mut self, now: CardView) {
        if self.card == now {
            return;
        }
        let epoch = |c| match c {
            CardView::Open { epoch, .. } => Some(epoch),
            _ => None,
        };
        // A card that is taken out while it is in use counts as lost, not as gone: another one shows.
        let other = matches!(now, CardView::Open { card, .. } if self.list.card.replace(card) != Some(card));
        if now == CardView::None || other {
            self.list.failed = false;
        }
        if epoch(self.card) != epoch(now) {
            // Another card, or the same one after it was away: anything may have changed.
            self.list.apps = None;
            self.list.wanted = self.list.used && !self.list.failed;
            self.sizes.clear();
        }
        self.card = now;
        self.changed();
    }

    /// Reads the list if it is wanted and can be read.
    fn scan(&mut self, p: &mut dyn Platform) {
        let ready = matches!(self.card, CardView::Open { working: false, .. });
        if !self.list.wanted || !ready || self.list.asked.is_some() {
            return;
        }
        // Refused: tried again with the next poll. The storage task's next answer brings one.
        if let Ok(ticket) = p.ask(Request::Scan) {
            self.list.asked = Some(ticket);
            self.list.wanted = false;
        }
    }

    fn listed(&mut self, result: Result<(Vec<Listed>, bool), CardErr>) {
        self.list.asked = None;
        match result {
            Ok((mut apps, more)) => {
                sort(&mut apps);
                self.list.apps = Some((apps, more));
                self.list.failed = false;
            }
            // Read again when the card is back or the long job is over.
            Err(CardErr::NoCard | CardErr::Busy | CardErr::Cancelled | CardErr::QueueFull) => {
                self.list.wanted = true;
            }
            Err(_) => {
                self.list.apps = None;
                self.list.failed = true;
                self.list.wanted = false;
            }
        }
    }

    fn written(&mut self, w: Written, a: &mut Approvals, p: &mut dyn Platform) {
        if let Some(i) = self.revokes.iter().position(|r| r.slot == w.slot) {
            let r = &self.revokes[i];
            if w.revision == r.revision {
                self.results
                    .push_back(AppResult::Revoked { id: r.id, write: w });
                self.revokes.remove(i);
            } else if w.revision.wrapping_sub(r.revision) < u32::MAX / 2 {
                // The owner has allowed an app there since: that write says it all.
                self.revokes.remove(i);
            }
        }
        self.drive(ShelfIn::Saved(w), a, p);
        self.changed();
    }

    fn answered(
        &mut self,
        ticket: u32,
        result: Result<Answer, CardErr>,
        a: &mut Approvals,
        p: &mut dyn Platform,
    ) {
        if self.list.asked == Some(ticket) {
            self.listed(match result {
                Ok(Answer::Apps(apps, more)) => Ok((apps, more)),
                Ok(_) => Err(CardErr::Card),
                Err(e) => Err(e),
            });
        } else if let Some((_, shelf)) = self.read.take_if(|r| r.0 == ticket) {
            let result = match result {
                Ok(Answer::App(app)) => self.check(shelf, app),
                Ok(_) => Err(CardErr::Card.read_fail()),
                Err(e) => Err(e.read_fail()),
            };
            if let Err(e) = result {
                let (ticket, result) = (shelf, Err(e));
                self.drive(ShelfIn::Read { ticket, result }, a, p);
            }
        } else if self.deletion.take_if(|t| *t == ticket).is_some() {
            self.sizes.clear();
            self.drive(ShelfIn::Deleted(result == Ok(Answer::Deleted)), a, p);
        } else if let Some(s) = self.starting.take_if(|s| s.ticket == Some(ticket)) {
            self.loaded(s, result, a, p);
        } else if let Some((_, id)) = self.user_deletion.take_if(|d| d.0 == ticket) {
            self.sizes.retain(|s| s.0 != id);
            let ok = result == Ok(Answer::Deleted);
            self.results.push_back(AppResult::DataDeleted { id, ok });
        } else if let Some((_, id)) = self.size.take_if(|s| s.0 == ticket) {
            if let Ok(Answer::Size(n)) = result {
                self.sizes.retain(|s| s.0 != id);
                self.sizes.push((id, n));
            }
        } else {
            // Cancelled.
            return;
        }
        self.changed();
    }

    // ---- opening -------------------------------------------------------------------------------------

    /// Checks an app that was read, and has it hashed.
    fn check(&mut self, ticket: u64, app: ReadApp) -> Result<(), ReadFail> {
        let ShelfState::Reading(id) = self.shelf.state() else {
            // The shelf waits for nothing, so this is not asked for.
            return Ok(());
        };
        let h = Package::begin(id, app.files, self.served).map_err(ReadFail::Broken)?;
        self.hashing = Some((ticket, h, app.saved_data));
        Ok(())
    }

    /// Hashes a piece of the app that was read. The shelf gets it when it is done.
    fn hash(&mut self, a: &mut Approvals, p: &mut dyn Platform) {
        let Some((_, h, _)) = &mut self.hashing else {
            return;
        };
        if h.step(HASH_PIECE) {
            return;
        }
        if let Some((ticket, h, saved_data)) = self.hashing.take() {
            let app = (h.finish(), saved_data);
            self.drive(ShelfIn::Checked { ticket, app }, a, p);
        }
    }

    /// Asks for the saved data of the app that is to start, once the last one is gone.
    fn load(&mut self, p: &mut dyn Platform) {
        let Some(s) = self.starting.as_mut().filter(|s| s.ticket.is_none()) else {
            return;
        };
        if room(p.kept(), p.app_busy()) != Room::Free {
            return;
        }
        match p.ask(Request::Load(s.package.cfg().id)) {
            Ok(ticket) => s.ticket = Some(ticket),
            Err(e) => {
                self.starting = None;
                self.refuse(e.open_fail());
            }
        }
    }

    /// Hands `i` to the shelf and does what it says, until there is something to wait for.
    fn drive(&mut self, i: ShelfIn, a: &mut Approvals, p: &mut dyn Platform) {
        let mut next = Some(i);
        while let Some(i) = next.take() {
            match self.shelf.step(i, a) {
                ShelfOut::Read { id, ticket } => match p.ask(Request::Read(id)) {
                    Ok(t) => self.read = Some((t, ticket)),
                    Err(e) => {
                        let result = Err(e.read_fail());
                        next = Some(ShelfIn::Read { ticket, result });
                    }
                },
                ShelfOut::DeleteData(id) => match p.ask(Request::Delete(id)) {
                    Ok(t) => self.deletion = Some(t),
                    Err(_) => next = Some(ShelfIn::Deleted(false)),
                },
                ShelfOut::Save { .. } => p.write_waits(),
                ShelfOut::Start(package, perms, old) => {
                    self.learn(&package);
                    self.starting = Some(Starting {
                        ticket: None,
                        package,
                        perms,
                        old,
                    });
                    self.load(p);
                }
                ShelfOut::Nothing => {}
            }
        }
        let at_work = matches!(
            self.shelf.state(),
            ShelfState::Reading(_) | ShelfState::Saving(_)
        );
        self.decided &= at_work || self.starting.is_some();
        self.changed();
    }

    /// The saved data of an app that is to start.
    fn loaded(
        &mut self,
        s: Starting,
        result: Result<Answer, CardErr>,
        a: &mut Approvals,
        p: &mut dyn Platform,
    ) {
        let id = s.package.cfg().id;
        let (data, store) = match result {
            Ok(Answer::Loaded(l, store)) => (l.into(), store),
            other => {
                // Whether there is old data is not known, so the shelf gets no answer either.
                p.app_closed();
                self.refuse(other.err().unwrap_or(CardErr::Card).open_fail());
                return;
            }
        };
        if let OldData::NoneExpected { ticket } = s.old {
            let found = !matches!(data, StartData::Table { data: None, .. });
            if found {
                // The files go before the app is read again: there may be no room for both.
                p.app_closed();
                drop((s, data));
                self.drive(ShelfIn::DataChecked { id, ticket, found }, a, p);
                p.write_waits();
                return;
            }
            self.drive(ShelfIn::DataChecked { id, ticket, found }, a, p);
        }
        let allowed = a.check(&s.package) == Check::Allowed(s.perms);
        let started = if p.wifi_on() {
            Err(OpenFail::WifiOn)
        } else if !allowed {
            Err(OpenFail::NotSaved)
        } else {
            p.start(StartApp {
                package: s.package,
                perms: s.perms,
                data,
                store,
            })
        };
        self.decided = false;
        if let Err(e) = started {
            p.app_closed();
            self.refuse(e);
        }
    }

    fn refuse(&mut self, e: OpenFail) {
        self.refused = Some(e);
        self.decided = false;
        self.changed();
    }

    /// Drops what is being opened. A deletion goes on and is waited for.
    fn leave(&mut self, a: &mut Approvals, p: &mut dyn Platform) {
        if let Some((ticket, _)) = self.read.take() {
            p.cancel(ticket);
        }
        self.hashing = None;
        if let Some(ticket) = self.starting.take().and_then(|s| s.ticket) {
            p.cancel(ticket);
            p.app_closed();
        }
        self.refused = None;
        self.decided = false;
        self.drive(ShelfIn::Cancel, a, p);
    }

    /// The list describes an app by what was read last.
    fn learn(&mut self, package: &Package) {
        if let Some((apps, _)) = &mut self.list.apps
            && let Some(l) = apps.iter_mut().find(|l| l.id == package.cfg().id)
        {
            l.cfg = Ok(package.cfg().clone());
            sort(apps);
        }
    }

    // ---- commands ------------------------------------------------------------------------------------

    /// A command of the UI.
    ///
    /// # Errors
    ///
    /// Why it is refused. Nothing changes then.
    pub fn cmd(
        &mut self,
        c: AppCmd,
        a: &mut Approvals,
        p: &mut dyn Platform,
    ) -> Result<(), AppCmdErr> {
        self.follow_reset(a, p);
        self.follow_card(p.card());
        let kept = p.kept();
        match c {
            AppCmd::Open(id) | AppCmd::Revoke(id) | AppCmd::DeleteData(id)
                if kept.is_some_and(|k| k.id == id) =>
            {
                return Err(AppCmdErr::Busy);
            }
            AppCmd::Show(run) | AppCmd::Close(run) if kept != Some(run) => {
                return Err(AppCmdErr::NotFound);
            }
            AppCmd::Show(run) => p.show(run)?,
            AppCmd::Close(run) => p.close(run)?,
            AppCmd::Rescan => {
                self.list.used = true;
                self.list.wanted = true;
                self.list.failed = false;
                self.scan(p);
                self.changed();
            }
            AppCmd::Open(id) => {
                if !self.is_listed(&id) {
                    return Err(AppCmdErr::NotFound);
                }
                self.leave(a, p);
                if p.wifi_on() {
                    self.refuse(OpenFail::WifiOn);
                } else {
                    self.drive(ShelfIn::Open(id), a, p);
                }
            }
            AppCmd::Allow { delete_data } => {
                if !matches!(self.shelf.state(), ShelfState::Ask { .. }) {
                    return Err(AppCmdErr::NotFound);
                }
                if p.wifi_on() {
                    self.leave(a, p);
                    self.refuse(OpenFail::WifiOn);
                } else {
                    self.decided = true;
                    self.drive(ShelfIn::Allow { delete_data }, a, p);
                }
            }
            AppCmd::Cancel => self.leave(a, p),
            AppCmd::Revoke(id) => self.revoke(id, a, p)?,
            AppCmd::DeleteData(id) => {
                if self.user_deletion.is_some() {
                    return Err(AppCmdErr::Busy);
                }
                match p.ask(Request::Delete(id)) {
                    Ok(ticket) => self.user_deletion = Some((ticket, id)),
                    Err(CardErr::Busy | CardErr::QueueFull) => return Err(AppCmdErr::Busy),
                    Err(_) => {
                        let ok = false;
                        self.results.push_back(AppResult::DataDeleted { id, ok });
                        self.changed();
                    }
                }
            }
            AppCmd::DataSize(id) => {
                // Only the page that is open wants one.
                if let Some((ticket, _)) = self.size.take() {
                    p.cancel(ticket);
                }
                match p.ask(Request::Size(id)) {
                    Ok(ticket) => self.size = Some((ticket, id)),
                    Err(CardErr::Busy | CardErr::QueueFull) => return Err(AppCmdErr::Busy),
                    // It stays unknown.
                    Err(_) => {}
                }
            }
        }
        Ok(())
    }

    fn revoke(
        &mut self,
        id: AppId,
        a: &mut Approvals,
        p: &mut dyn Platform,
    ) -> Result<(), AppCmdErr> {
        let slot = a.remove(&id).ok_or(AppCmdErr::NotFound)?;
        if self
            .starting
            .as_ref()
            .is_some_and(|s| s.package.cfg().id == id)
        {
            self.leave(a, p);
        }
        self.revokes.retain(|r| r.slot != slot);
        self.revokes.push(Revoke {
            id,
            slot,
            revision: a.revision(slot),
        });
        p.write_waits();
        self.changed();
        Ok(())
    }

    /// The next outcome of a command.
    pub fn take_result(&mut self) -> Option<AppResult> {
        self.results.pop_front()
    }

    // ---- what the UI reads ---------------------------------------------------------------------------

    fn is_listed(&self, id: &AppId) -> bool {
        self.list
            .apps
            .as_ref()
            .is_some_and(|(apps, _)| apps.iter().any(|l| l.id == *id))
    }

    /// The counter of all changes, and the state of the list.
    pub fn card_apps(&self) -> (u32, CardState) {
        let state = match (self.card, &self.list.apps) {
            (CardView::None, _) => CardState::NoCard,
            (CardView::Starting, _) => CardState::Reading,
            (CardView::Unusable, _) => CardState::Unreadable,
            (CardView::Open { .. }, Some((apps, more))) => CardState::Ready {
                more: *more || apps.len() > CARD_APPS_MAX,
            },
            (CardView::Open { .. }, None) if self.list.failed => CardState::Unreadable,
            (CardView::Open { .. }, None) => CardState::Reading,
        };
        (self.rev, state)
    }

    /// The apps on the card, by name, at most [`CARD_APPS_MAX`].
    ///
    /// The app the owner is asked about is always among them, as it was read: its files may differ
    /// from the approval where its description does not, and the card may be gone by now, which
    /// changes nothing about the question.
    pub fn for_each_app(&self, a: &Approvals, f: &mut dyn FnMut(&CardApp)) {
        let asked = match self.shelf.state() {
            ShelfState::Ask { package, check, .. } => Some(asked_app(package, check)),
            _ => None,
        };
        let apps = self.list.apps.iter().flat_map(|(apps, _)| apps);
        let mut shown = false;
        for l in apps.take(CARD_APPS_MAX) {
            match &asked {
                Some(app) if app.id == l.id.as_str() => {
                    shown = true;
                    f(app);
                }
                _ => f(&listed_app(l, a)),
            }
        }
        if let Some(app) = asked.filter(|_| !shown) {
            f(&app);
        }
    }

    /// The apps the owner has allowed.
    pub fn for_each_allowed(&self, a: &Approvals, f: &mut dyn FnMut(&AllowedApp)) {
        for x in a.iter() {
            f(&AllowedApp {
                id: id_text(&x.id),
                name: x.name.clone(),
                version: x.version.clone(),
                perms: x.perms,
                fingerprint: fingerprint(&x.hash),
                on_card: self.is_listed(&x.id),
                data_bytes: self.sizes.iter().find(|s| s.0 == x.id).map(|s| s.1),
            });
        }
    }

    /// Where the opening of an app is.
    pub fn opening(&self) -> Opening {
        if let Some(why) = self.refused {
            return Opening::Failed(why);
        }
        let at_work = if self.decided {
            Opening::Saving
        } else {
            Opening::Reading
        };
        if let Some(s) = &self.starting {
            // While the last app still saves, nothing is being done for this one, and the owner may leave.
            return if s.ticket.is_none() {
                Opening::Reading
            } else {
                at_work
            };
        }
        match self.shelf.state() {
            ShelfState::None => Opening::None,
            ShelfState::Reading(_) => at_work,
            ShelfState::Ask {
                package,
                check,
                saved_data,
            } => Opening::Ask(AskInfo {
                app: asked_app(package, check),
                perms: package.cfg().perms,
                fingerprint: fingerprint(package.hash()),
                before: match check {
                    Check::Changed { version, perms } => Some((version.clone(), *perms)),
                    Check::New | Check::Allowed(_) => None,
                },
                saved_data,
            }),
            ShelfState::Saving(_) => Opening::Saving,
            ShelfState::Failed(_, why) => Opening::Failed(why),
        }
    }
}

/// By name, and then by id. The UI shows the first [`CARD_APPS_MAX`] in this order. An insertion sort:
/// the list is short, and the standard library's sort costs about 2 KiB of flash more.
fn sort(apps: &mut [Listed]) {
    let after = |x: &Listed, y: &Listed| {
        key(x)
            .cmp(key(y))
            .then_with(|| x.id.as_str().cmp(y.id.as_str()))
            .is_gt()
    };
    for i in 1..apps.len() {
        for j in (1..=i).rev() {
            if !after(&apps[j - 1], &apps[j]) {
                break;
            }
            apps.swap(j - 1, j);
        }
    }
}

/// What the list is sorted by.
fn key(l: &Listed) -> impl Iterator<Item = u8> + '_ {
    let name = l.cfg.as_ref().map_or(l.id.as_str(), |c| c.name.as_str());
    name.bytes().map(|b| b.to_ascii_lowercase())
}

fn id_text(id: &AppId) -> heapless::String<8> {
    // An id has at most 8 bytes.
    heapless::String::try_from(id.as_str()).unwrap_or_default()
}

/// The part of a hash that a page shows.
fn fingerprint(hash: &[u8; 32]) -> [u8; 8] {
    core::array::from_fn(|i| hash[i])
}

fn asked_app(package: &Package, check: &Check) -> CardApp {
    let cfg = package.cfg();
    CardApp {
        id: id_text(&cfg.id),
        name: cfg.name.clone(),
        version: cfg.version.clone(),
        state: match check {
            Check::Changed { .. } => CardAppState::Changed,
            Check::New | Check::Allowed(_) => CardAppState::New,
        },
    }
}

fn listed_app(l: &Listed, a: &Approvals) -> CardApp {
    let id = id_text(&l.id);
    match &l.cfg {
        Err(b) => CardApp {
            id,
            name: heapless::String::new(),
            version: heapless::String::new(),
            state: CardAppState::Broken(*b),
        },
        Ok(cfg) => CardApp {
            id,
            name: cfg.name.clone(),
            version: cfg.version.clone(),
            state: match a.iter().find(|x| x.id == l.id) {
                None => CardAppState::New,
                Some(x) if x.version == cfg.version && x.perms == cfg.perms => {
                    CardAppState::Allowed
                }
                Some(_) => CardAppState::Changed,
            },
        },
    }
}

#[cfg(test)]
mod tests;
