//! From "open this app" to a running app, as a state machine without I/O.
//!
//! ```text
//! Open -> Read -> not allowed: Ask -> Allow -> [DeleteData ->] Save -> Start
//!              -> allowed: Start
//! ```
//!
//! These rules hold for every order of inputs:
//!
//! - `Allow` counts only while the user is asked, and only for the package held then.
//! - [`ShelfOut::Start`] comes only from [`Check::Allowed`], or after the approval of that same
//!   package was written.
//! - Saved data the user wants deleted is gone before the approval and the start.
//! - An app that was allowed when no saved data was found, or when that was deleted, starts with
//!   [`OldData::NoneExpected`], until a start has shown that there is none: the card may be another
//!   one by now, with data of another author's app. This holds for new and for changed apps.
//! - After [`Approvals::forget`] (a factory reset) nothing from before goes on. The shelf notices it at
//!   its next step, so there is no input for it; [`Shelf::state`] is out of date until then, and any
//!   step, also [`ShelfIn::Cancel`], brings it up to date. What the caller has to do then is said at
//!   [`Approvals::forget`].
//!
//! # Answers
//!
//! The user can leave, or open another app, while an answer is still to come.
//!
//! - [`ShelfOut::DeleteData`] must be answered also then: until it is, the next app is not read, so
//!   that the answer never counts for another deletion.
//! - The answer to a [`ShelfOut::Read`] counts only with the ticket of the last one.
//! - A result of [`ShelfOut::Save`] is always handed to [`Approvals::written`], also when nobody waits
//!   for it any more. It does no harm when the caller has done so already.

use alloc::vec::Vec;

use crate::approval::{Approval, Approvals, Check, MayFind, Written};
use crate::cfg::{AppId, Broken, Perms};
use crate::package::{FileBuf, Package};

/// How long the flash has to write an approval, milliseconds. A later success leaves the approval
/// in place, because the user gave it, but the app does not start by itself any more.
pub const SAVE_MS: u64 = 5000;

/// An app as the card gave it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReadApp {
    /// `APP.CFG` and the `.LUA` files.
    pub files: Vec<FileBuf>,
    /// The size of what an app with this id has saved, also when that is damaged; `None` when it has
    /// saved nothing. When the card cannot say, reading has failed.
    pub saved_data: Option<u32>,
}

/// What a started app may find of saved data.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OldData {
    /// Whatever is there: the user knows of it, or the app was allowed already.
    Accepted,
    /// Nothing. Look for saved data before the app runs, and answer with [`ShelfIn::DataChecked`]. If
    /// there is any, also damaged, do not run the app. If the card cannot say, run it without a
    /// store or not at all, and do not answer.
    NoneExpected {
        /// To be handed back with the answer. A shelf never gives the same one twice.
        ticket: u64,
    },
}

/// Why an app could not be read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadFail {
    /// The card gave an answer, and the app is not one to open.
    Broken(Broken),
    /// The card is gone, failed, or was changed meanwhile.
    CardStopped,
    /// A backup is being written.
    Busy,
    /// There is no memory for the files.
    NoMemory,
}

/// Why an app did not open.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenFail {
    /// The app is not one to open.
    Broken(Broken),
    /// The card stopped answering, also while saved data was being deleted.
    CardStopped,
    /// A backup is being written.
    Busy,
    /// There is not enough memory.
    NoMemory,
    /// The WiFi has the memory.
    WifiOn,
    /// [`SLOTS`](crate::approval::SLOTS) apps are allowed already.
    ListFull,
    /// The approval could not be saved.
    NotSaved,
}

/// What happened.
#[derive(Debug)]
pub enum ShelfIn {
    /// The user opens an app.
    Open(AppId),
    /// The answer to [`ShelfOut::Read`].
    Read {
        /// The ticket of that [`ShelfOut::Read`]. With any other one nothing happens.
        ticket: u64,
        /// What the card gave.
        result: Result<ReadApp, ReadFail>,
    },
    /// Like [`ShelfIn::Read`], from a caller that has made the package itself, to hash it in pieces
    /// ([`Package::begin`]) with the permissions this shelf serves.
    Checked {
        /// As in [`ShelfIn::Read`].
        ticket: u64,
        /// The app, and [`ReadApp::saved_data`].
        app: (Package, Option<u32>),
    },
    /// The user allows the app that is asked about.
    Allow {
        /// Delete what an earlier app with this id has saved. It counts only where the page offers
        /// it: for [`Check::New`] with [`ReadApp::saved_data`].
        delete_data: bool,
    },
    /// The user leaves, or the UI needs the screen.
    Cancel,
    /// The answer to [`ShelfOut::DeleteData`]: whether nothing is left.
    Deleted(bool),
    /// The answer to [`ShelfOut::Save`]. It counts only with the same slot and revision.
    Saved(Written),
    /// The answer to a [`ShelfOut::Start`] with [`OldData::NoneExpected`]. It counts once, and only
    /// while the approval that start came from holds and the app was not started again.
    DataChecked {
        /// The app.
        id: AppId,
        /// The ticket of [`OldData::NoneExpected`].
        ticket: u64,
        /// There is saved data, so the app was not run. Its approval ends (a slot has to be written,
        /// see [`Approvals::take_write`]), and unless something else is being opened, the app is
        /// read and asked about again.
        found: bool,
    },
    /// The time, milliseconds since some moment.
    Tick(u64),
}

/// What to do now.
#[derive(Debug)]
pub enum ShelfOut {
    /// Read this app from the card; answer with [`ShelfIn::Read`].
    Read {
        /// The app.
        id: AppId,
        /// To be handed back with the answer. A shelf never gives the same one twice.
        ticket: u64,
    },
    /// Delete what this app has saved; answer with [`ShelfIn::Deleted`]. Nothing was allowed yet: a
    /// failure ends the opening.
    DeleteData(AppId),
    /// Write this slot of the approvals ([`Approvals::take_write`]); answer with
    /// [`ShelfIn::Saved`].
    Save {
        /// The slot.
        slot: usize,
        /// Its revision that has to be written.
        revision: u32,
    },
    /// Start this app, with these permissions, which come from its approval. After
    /// [`Approvals::forget`], drop a start from before, or close its app.
    Start(Package, Perms, OldData),
    /// Nothing.
    Nothing,
}

/// Where the opening is, for the pages about it.
#[derive(Clone, Copy, Debug)]
pub enum ShelfState<'a> {
    /// Nothing is being opened.
    None,
    /// The card is being read.
    Reading(AppId),
    /// The user is asked.
    Ask {
        /// The app.
        package: &'a Package,
        /// [`Check::New`] or [`Check::Changed`].
        check: &'a Check,
        /// [`ReadApp::saved_data`].
        saved_data: Option<u32>,
    },
    /// The user has allowed the app: saved data is being deleted or the approval written.
    Saving(AppId),
    /// The app did not open. Stays until the next [`ShelfIn::Open`] or [`ShelfIn::Cancel`].
    Failed(AppId, OpenFail),
}

#[derive(Debug, Default)]
enum At {
    #[default]
    None,
    /// For the answer with [`Shelf::ticket`].
    Reading(AppId),
    Ask {
        package: Package,
        check: Check,
        saved_data: Option<u32>,
    },
    /// Allowed by the user, but not by the approvals yet: the old data goes first.
    Deleting(Package),
    /// The user left while data was being deleted. The app to read when that has ended.
    Left(Option<AppId>),
    Saving {
        package: Package,
        slot: usize,
        revision: u32,
        /// The first [`ShelfIn::Tick`] since the write was asked for.
        since: Option<u64>,
    },
    Failed(AppId, OpenFail),
}

/// The state machine. It holds the package from reading to starting.
#[derive(Debug, Default)]
pub struct Shelf {
    at: At,
    served: Perms,
    /// The one given out last.
    ticket: u64,
    /// [`Approvals::resets`] at the last step.
    resets: u32,
}

impl Shelf {
    /// Nothing is being opened. This serves no permission, so an app that asks for one is
    /// [`Broken::NeedsNewer`]; see [`Shelf::serving`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Like [`Shelf::new`], for a firmware that can serve these permissions, as in
    /// [`Package::build`].
    pub fn serving(served: Perms) -> Self {
        Self {
            served,
            ..Self::default()
        }
    }

    /// Takes in what happened and says what to do.
    pub fn step(&mut self, i: ShelfIn, a: &mut Approvals) -> ShelfOut {
        let mut at = core::mem::take(&mut self.at);
        if self.resets != a.resets() {
            self.resets = a.resets();
            // Only the answer to a deletion is still waited for.
            at = match at {
                At::Deleting(_) | At::Left(_) => At::Left(None),
                _ => At::None,
            };
        }
        let (at, out) = match (i, at) {
            (ShelfIn::Open(id), At::Deleting(_) | At::Left(_)) => {
                (At::Left(Some(id)), ShelfOut::Nothing)
            }
            (ShelfIn::Open(id), _) => self.ask_card(id),
            (ShelfIn::Cancel, At::Deleting(_) | At::Left(_)) => (At::Left(None), ShelfOut::Nothing),
            // An approval that is being written stands, because the user gave it.
            (ShelfIn::Cancel, _) => (At::None, ShelfOut::Nothing),
            (ShelfIn::Read { ticket, result }, At::Reading(id)) if ticket == self.ticket => {
                self.read(id, result, a)
            }
            (ShelfIn::Checked { ticket, app }, At::Reading(id))
                if ticket == self.ticket
                    && app.0.cfg().id == id
                    && self.served.has(app.0.cfg().perms) =>
            {
                self.checked(app.0, app.1, a)
            }
            (
                ShelfIn::Allow { delete_data },
                At::Ask {
                    package,
                    check,
                    saved_data,
                },
            ) => self.allow(package, check, saved_data, delete_data, a),
            (ShelfIn::Deleted(true), At::Deleting(package)) => save(package, MayFind::Nothing, a),
            (ShelfIn::Deleted(false), At::Deleting(package)) => {
                fail(package.cfg().id, OpenFail::CardStopped)
            }
            (ShelfIn::Deleted(_), At::Left(Some(id))) => self.ask_card(id),
            (ShelfIn::Deleted(_), At::Left(None)) => (At::None, ShelfOut::Nothing),
            (ShelfIn::Saved(w), at) => {
                a.written(w);
                self.saved(w, at, a)
            }
            (ShelfIn::DataChecked { id, ticket, .. }, at)
                if a.may_find(&id) != MayFind::NothingAt(ticket) =>
            {
                (at, ShelfOut::Nothing)
            }
            (
                ShelfIn::DataChecked {
                    id, found: false, ..
                },
                at,
            ) => {
                a.set_may_find(&id, MayFind::Anything);
                (at, ShelfOut::Nothing)
            }
            (ShelfIn::DataChecked { id, .. }, at) => {
                // Else the app would start as an allowed one the next time, and find the data.
                a.remove(&id);
                match at {
                    At::None => self.ask_card(id),
                    at => (at, ShelfOut::Nothing),
                }
            }
            (
                ShelfIn::Tick(now),
                At::Saving {
                    package,
                    slot,
                    revision,
                    since,
                },
            ) => {
                let since = since.unwrap_or(now);
                if now.saturating_sub(since) >= SAVE_MS {
                    fail(package.cfg().id, OpenFail::NotSaved)
                } else {
                    let since = Some(since);
                    let at = At::Saving {
                        package,
                        slot,
                        revision,
                        since,
                    };
                    (at, ShelfOut::Nothing)
                }
            }
            // It does not belong here: a late answer, or a key pressed twice.
            (
                ShelfIn::Read { .. }
                | ShelfIn::Checked { .. }
                | ShelfIn::Allow { .. }
                | ShelfIn::Deleted(_)
                | ShelfIn::Tick(_),
                at,
            ) => (at, ShelfOut::Nothing),
        };
        self.at = at;
        out
    }

    fn ask_card(&mut self, id: AppId) -> (At, ShelfOut) {
        let ticket = self.next_ticket();
        (At::Reading(id), ShelfOut::Read { id, ticket })
    }

    fn next_ticket(&mut self) -> u64 {
        self.ticket = self.ticket.wrapping_add(1);
        self.ticket
    }

    /// Starts an app that `a` allows with these permissions.
    fn start(&mut self, package: Package, perms: Perms, a: &mut Approvals) -> (At, ShelfOut) {
        let id = package.cfg().id;
        let old_data = if a.may_find(&id) == MayFind::Anything {
            OldData::Accepted
        } else {
            let ticket = self.next_ticket();
            a.set_may_find(&id, MayFind::NothingAt(ticket));
            OldData::NoneExpected { ticket }
        };
        (At::None, ShelfOut::Start(package, perms, old_data))
    }

    fn read(
        &mut self,
        id: AppId,
        r: Result<ReadApp, ReadFail>,
        a: &mut Approvals,
    ) -> (At, ShelfOut) {
        let app = match r {
            Ok(app) => app,
            Err(ReadFail::Broken(b)) => return fail(id, OpenFail::Broken(b)),
            Err(ReadFail::CardStopped) => return fail(id, OpenFail::CardStopped),
            Err(ReadFail::Busy) => return fail(id, OpenFail::Busy),
            Err(ReadFail::NoMemory) => return fail(id, OpenFail::NoMemory),
        };
        let package = match Package::build(id, app.files, self.served) {
            Ok(p) => p,
            Err(b) => return fail(id, OpenFail::Broken(b)),
        };
        self.checked(package, app.saved_data, a)
    }

    /// The app that was asked for is read and hashed.
    fn checked(
        &mut self,
        package: Package,
        saved_data: Option<u32>,
        a: &mut Approvals,
    ) -> (At, ShelfOut) {
        match a.check(&package) {
            Check::Allowed(perms) => self.start(package, perms, a),
            check => {
                let at = At::Ask {
                    package,
                    check,
                    saved_data,
                };
                (at, ShelfOut::Nothing)
            }
        }
    }

    /// The user has allowed `package` on a page that showed `check` and `saved_data`.
    fn allow(
        &mut self,
        package: Package,
        check: Check,
        saved_data: Option<u32>,
        delete_data: bool,
        a: &mut Approvals,
    ) -> (At, ShelfOut) {
        let id = package.cfg().id;
        let delete = delete_data && check == Check::New && saved_data.is_some();
        let may_find = match saved_data {
            Some(_) if !delete => MayFind::Anything,
            _ => MayFind::Nothing,
        };
        let now = a.check(&package);
        if let Check::Allowed(perms) = now
            && !delete
        {
            // A failed write has brought back the approval of these very bytes.
            a.set_may_find(&id, may_find);
            return self.start(package, perms, a);
        }
        if now != check {
            // An approval of this id came or went meanwhile. What the page said, and whether it offered to
            // delete the data, is not true any more: the user has to see it as it is.
            let at = At::Ask {
                package,
                check: now,
                saved_data,
            };
            return (at, ShelfOut::Nothing);
        }
        if !a.has_room(&id) {
            // Before anything is deleted.
            return fail(id, OpenFail::ListFull);
        }
        if delete {
            return (At::Deleting(package), ShelfOut::DeleteData(id));
        }
        save(package, may_find, a)
    }

    /// A write has ended, and `a` knows of it.
    fn saved(&mut self, w: Written, at: At, a: &mut Approvals) -> (At, ShelfOut) {
        match at {
            At::Saving {
                package,
                slot,
                revision,
                ..
            } if (slot, revision) == (w.slot, w.revision) => {
                // The approvals decide, not the answer alone: the app may have been removed meanwhile.
                match a.check(&package) {
                    Check::Allowed(perms) if w.ok && a.is_written(slot, revision) => {
                        self.start(package, perms, a)
                    }
                    _ => fail(package.cfg().id, OpenFail::NotSaved),
                }
            }
            at => (at, ShelfOut::Nothing),
        }
    }

    /// Where it is.
    pub fn state(&self) -> ShelfState<'_> {
        match &self.at {
            At::None | At::Left(None) => ShelfState::None,
            At::Reading(id) | At::Left(Some(id)) => ShelfState::Reading(*id),
            At::Ask {
                package,
                check,
                saved_data,
            } => ShelfState::Ask {
                package,
                check,
                saved_data: *saved_data,
            },
            At::Deleting(package) | At::Saving { package, .. } => {
                ShelfState::Saving(package.cfg().id)
            }
            At::Failed(id, why) => ShelfState::Failed(*id, *why),
        }
    }
}

fn fail(id: AppId, why: OpenFail) -> (At, ShelfOut) {
    (At::Failed(id, why), ShelfOut::Nothing)
}

fn save(package: Package, may_find: MayFind, a: &mut Approvals) -> (At, ShelfOut) {
    let cfg = package.cfg();
    let approval = Approval {
        id: cfg.id,
        name: cfg.name.clone(),
        version: cfg.version.clone(),
        perms: cfg.perms,
        hash: *package.hash(),
    };
    let Ok(slot) = a.put(approval) else {
        return fail(cfg.id, OpenFail::ListFull);
    };
    a.set_may_find(&cfg.id, may_find);
    let revision = a.revision(slot);
    let at = At::Saving {
        package,
        slot,
        revision,
        since: None,
    };
    (at, ShelfOut::Save { slot, revision })
}

#[cfg(test)]
mod tests {
    use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
    use alloc::{format, vec};
    use std::collections::HashSet;
    use std::hash::{DefaultHasher, Hash, Hasher};

    use super::*;
    use crate::approval::{SLOTS, Write};

    const SERVED: Perms = Perms::FULLSCREEN;

    fn id(s: &str) -> AppId {
        AppId::new(s.as_bytes()).expect("an id")
    }

    fn files(app: &str, main: &str) -> Vec<FileBuf> {
        let cfg = format!("api=1\nid={app}\nname=App\nversion=1\npermissions=fullscreen\n");
        let file = |name: &str, data: &str| FileBuf {
            name: name.try_into().expect("short"),
            data: data.as_bytes().to_vec(),
        };
        vec![file("APP.CFG", &cfg), file("MAIN.LUA", main)]
    }

    fn hash(app: &str, main: &str) -> [u8; 32] {
        crate::package::hash_files(&files(app, main))
    }

    fn app(app: &str, main: &str, saved_data: Option<u32>) -> Result<ReadApp, ReadFail> {
        let files = files(app, main);
        Ok(ReadApp { files, saved_data })
    }

    impl Shelf {
        /// The card answers what was asked last.
        fn card(&mut self, result: Result<ReadApp, ReadFail>, a: &mut Approvals) -> ShelfOut {
            let ticket = self.ticket;
            self.step(ShelfIn::Read { ticket, result }, a)
        }
    }

    fn result(w: &Write, ok: bool) -> ShelfIn {
        ShelfIn::Saved(Written {
            slot: w.slot,
            revision: w.revision,
            ok,
        })
    }

    const KEEP: ShelfIn = ShelfIn::Allow { delete_data: false };
    const DELETE: ShelfIn = ShelfIn::Allow { delete_data: true };

    /// The shelf when the user is asked about app A.
    fn asked(a: &mut Approvals, main: &str, saved_data: Option<u32>) -> Shelf {
        let mut s = Shelf::serving(SERVED);
        let out = s.step(ShelfIn::Open(id("A")), a);
        assert!(matches!(out, ShelfOut::Read { id: app, .. } if app == id("A")));
        assert!(matches!(s.state(), ShelfState::Reading(app) if app == id("A")));
        let out = s.card(app("A", main, saved_data), a);
        assert!(matches!(out, ShelfOut::Nothing));
        assert!(matches!(s.state(), ShelfState::Ask { .. }));
        s
    }

    fn failed(s: &Shelf) -> Option<OpenFail> {
        match s.state() {
            ShelfState::Failed(_, why) => Some(why),
            _ => None,
        }
    }

    #[test]
    fn a_new_app_is_asked_about_saved_and_started_and_then_starts_at_once() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        let ShelfOut::Save { slot, revision } = s.step(KEEP, &mut a) else {
            panic!("the approval has to be saved");
        };
        assert!(matches!(s.state(), ShelfState::Saving(_)));
        let w = a.take_write().expect("the approval");
        assert_eq!((w.slot, w.revision), (slot, revision));
        let ShelfOut::Start(p, perms, OldData::NoneExpected { .. }) =
            s.step(result(&w, true), &mut a)
        else {
            panic!("the app has to start");
        };
        assert_eq!((*p.hash(), perms), (hash("A", ""), Perms::FULLSCREEN));
        assert!(matches!(s.state(), ShelfState::None));

        s.step(ShelfIn::Open(id("A")), &mut a);
        let out = s.card(app("A", "", Some(5)), &mut a);
        assert!(matches!(out, ShelfOut::Start(..)));
        s.step(ShelfIn::Open(id("A")), &mut a);
        let out = s.card(app("A", "x", None), &mut a);
        assert!(matches!(out, ShelfOut::Nothing));
        let ShelfState::Ask { check, .. } = s.state() else {
            panic!("a changed app is asked about");
        };
        assert!(matches!(check, Check::Changed { .. }));
    }

    #[test]
    fn old_data_goes_before_the_approval_and_the_start() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", Some(1));
        let out = s.step(DELETE, &mut a);
        assert!(matches!(out, ShelfOut::DeleteData(app) if app == id("A")));
        assert_eq!(a.iter().count(), 0, "nothing is allowed yet");
        assert!(matches!(
            s.step(ShelfIn::Deleted(true), &mut a),
            ShelfOut::Save { .. }
        ));

        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", Some(1));
        s.step(DELETE, &mut a);
        s.step(ShelfIn::Deleted(false), &mut a);
        assert_eq!(failed(&s), Some(OpenFail::CardStopped));
        assert_eq!(a.iter().count(), 0);
        assert_eq!(a.take_write(), None);
    }

    #[test]
    fn data_is_deleted_only_where_the_page_offers_it() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        assert!(matches!(s.step(DELETE, &mut a), ShelfOut::Save { .. }));
        // A changed app keeps its data.
        let mut s = asked(&mut a, "x", Some(1));
        assert!(matches!(s.step(DELETE, &mut a), ShelfOut::Save { .. }));
        // As does a new one when the user says so.
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", Some(1));
        assert!(matches!(s.step(KEEP, &mut a), ShelfOut::Save { .. }));
    }

    #[test]
    fn a_late_answer_does_not_count_for_the_next_deletion() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", Some(1));
        s.step(DELETE, &mut a);
        s.step(ShelfIn::Cancel, &mut a);
        assert!(matches!(s.state(), ShelfState::None));
        let out = s.step(ShelfIn::Open(id("B")), &mut a);
        assert!(matches!(out, ShelfOut::Nothing), "first the answer");
        assert!(matches!(s.state(), ShelfState::Reading(app) if app == id("B")));
        let out = s.step(ShelfIn::Deleted(true), &mut a);
        assert!(matches!(out, ShelfOut::Read { id: app, .. } if app == id("B")));
        s.card(app("B", "", Some(1)), &mut a);
        let out = s.step(DELETE, &mut a);
        assert!(matches!(out, ShelfOut::DeleteData(app) if app == id("B")));
        assert_eq!(a.iter().count(), 0, "A was not allowed in the end");
    }

    #[test]
    fn a_page_that_is_not_true_any_more_is_shown_again() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "old", None);
        s.step(KEEP, &mut a);
        let w = a.take_write().expect("a write");
        s.step(result(&w, true), &mut a);
        let mut s = asked(&mut a, "new", Some(1));
        a.remove(&id("A")).expect("was there");
        // The page did not offer to delete the data, as it does for a new app.
        assert!(matches!(s.step(KEEP, &mut a), ShelfOut::Nothing));
        assert!(matches!(
            s.state(),
            ShelfState::Ask {
                check: Check::New,
                saved_data: Some(1),
                ..
            }
        ));
        assert!(matches!(s.step(DELETE, &mut a), ShelfOut::DeleteData(_)));
    }

    #[test]
    fn an_approval_that_was_not_saved_starts_nothing() {
        let mut a = Approvals::new();
        // The caller may tell the approvals first.
        for first in [false, true] {
            let mut s = asked(&mut a, "", None);
            s.step(KEEP, &mut a);
            let w = a.take_write().expect("a write");
            let r = Written {
                slot: w.slot,
                revision: w.revision,
                ok: false,
            };
            if first {
                a.written(r);
            }
            assert!(matches!(
                s.step(ShelfIn::Saved(r), &mut a),
                ShelfOut::Nothing
            ));
            assert_eq!(failed(&s), Some(OpenFail::NotSaved));
            assert_eq!(a.iter().count(), 0);
        }
    }

    #[test]
    fn a_result_counts_only_for_a_write_that_was_taken_and_still_holds() {
        // Nobody took it.
        for ok in [true, false] {
            let mut a = Approvals::new();
            let mut s = asked(&mut a, "", None);
            let ShelfOut::Save { slot, revision } = s.step(KEEP, &mut a) else {
                panic!("the approval has to be saved");
            };
            let out = s.step(ShelfIn::Saved(Written { slot, revision, ok }), &mut a);
            assert!(matches!(out, ShelfOut::Nothing));
            assert_eq!(failed(&s), Some(OpenFail::NotSaved));
        }

        // The user stopped allowing it, or the node was reset, while it was written.
        for reset in [false, true] {
            let mut a = Approvals::new();
            let mut s = asked(&mut a, "", None);
            s.step(KEEP, &mut a);
            let w = a.take_write().expect("a write");
            if reset {
                a.forget();
            } else {
                a.remove(&id("A")).expect("was there");
            }
            assert!(matches!(
                s.step(result(&w, true), &mut a),
                ShelfOut::Nothing
            ));
            let want = (!reset).then_some(OpenFail::NotSaved);
            assert_eq!(failed(&s), want);
            assert_eq!(a.iter().count(), 0);
        }
    }

    #[test]
    fn a_slow_write_starts_nothing_but_the_approval_stands() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        s.step(ShelfIn::Tick(0), &mut a);
        s.step(KEEP, &mut a);
        let w = a.take_write().expect("a write");
        let start = 1_000_000;
        s.step(ShelfIn::Tick(start), &mut a);
        s.step(ShelfIn::Tick(start + SAVE_MS - 1), &mut a);
        assert!(matches!(s.state(), ShelfState::Saving(_)));
        s.step(ShelfIn::Tick(start + SAVE_MS), &mut a);
        assert_eq!(failed(&s), Some(OpenFail::NotSaved));
        assert!(matches!(
            s.step(result(&w, true), &mut a),
            ShelfOut::Nothing
        ));
        assert!(a.is_written(w.slot, w.revision));
        assert_eq!(a.iter().count(), 1);
    }

    #[test]
    fn a_full_list_is_noticed_before_data_is_deleted() {
        let mut a = Approvals::new();
        for i in 0..SLOTS {
            let mut s = Shelf::serving(SERVED);
            let name = format!("X{i}");
            s.step(ShelfIn::Open(id(&name)), &mut a);
            s.card(app(&name, "", None), &mut a);
            assert!(matches!(s.step(KEEP, &mut a), ShelfOut::Save { .. }));
        }
        for choice in [DELETE, KEEP] {
            let mut s = asked(&mut a, "", Some(1));
            assert!(matches!(s.step(choice, &mut a), ShelfOut::Nothing));
            assert_eq!(failed(&s), Some(OpenFail::ListFull));
        }
    }

    #[test]
    fn every_failure_of_reading_is_shown_until_the_user_goes_on() {
        let broken = |b| (ReadFail::Broken(b), OpenFail::Broken(b));
        for (fail, want) in [
            broken(Broken::TooManyFiles),
            (ReadFail::CardStopped, OpenFail::CardStopped),
            (ReadFail::Busy, OpenFail::Busy),
            (ReadFail::NoMemory, OpenFail::NoMemory),
        ] {
            let (mut a, mut s) = (Approvals::new(), Shelf::serving(SERVED));
            s.step(ShelfIn::Open(id("A")), &mut a);
            s.card(Err(fail), &mut a);
            s.step(ShelfIn::Tick(1 << 40), &mut a);
            assert_eq!(failed(&s), Some(want));
            s.step(ShelfIn::Cancel, &mut a);
            assert!(matches!(s.state(), ShelfState::None));
        }
        // The files of another app, and a permission that is not served.
        let (mut a, mut s) = (Approvals::new(), Shelf::serving(SERVED));
        s.step(ShelfIn::Open(id("B")), &mut a);
        s.card(app("A", "", None), &mut a);
        assert_eq!(failed(&s), Some(OpenFail::Broken(Broken::IdMismatch)));
        let mut s = Shelf::new();
        s.step(ShelfIn::Open(id("A")), &mut a);
        s.card(app("A", "", None), &mut a);
        assert_eq!(failed(&s), Some(OpenFail::Broken(Broken::NeedsNewer)));
    }

    #[test]
    fn a_package_made_by_the_caller_counts_like_one_made_here() {
        let package =
            |name, served| Package::build(id(name), files(name, ""), served).expect("a good app");
        let mut a = Approvals::new();
        let mut s = Shelf::serving(SERVED);
        s.step(ShelfIn::Open(id("A")), &mut a);
        let ticket = s.ticket;
        // An answer to an earlier read, and another app: both are dropped.
        for (ticket, name) in [(ticket.wrapping_sub(1), "A"), (ticket, "B")] {
            let app = (package(name, SERVED), None);
            s.step(ShelfIn::Checked { ticket, app }, &mut a);
            assert!(matches!(s.state(), ShelfState::Reading(_)), "{name}");
        }
        let app = (package("A", SERVED), Some(7));
        let out = s.step(ShelfIn::Checked { ticket, app }, &mut a);
        assert!(matches!(out, ShelfOut::Nothing), "it is not allowed yet");
        let ShelfState::Ask {
            check: Check::New,
            saved_data: Some(7),
            ..
        } = s.state()
        else {
            panic!("a new app is asked about");
        };
        // A permission that this shelf does not serve.
        let mut s = Shelf::new();
        s.step(ShelfIn::Open(id("A")), &mut a);
        let ticket = s.ticket;
        let app = (package("A", SERVED), None);
        s.step(ShelfIn::Checked { ticket, app }, &mut a);
        assert!(matches!(s.state(), ShelfState::Reading(_)));
    }

    /// Allows the app that is asked about and saves the approval.
    fn allowed(s: &mut Shelf, i: ShelfIn, a: &mut Approvals) -> ShelfOut {
        allowed_with(s, i, true, a)
    }

    /// The same with this end of the write.
    fn allowed_with(s: &mut Shelf, i: ShelfIn, ok: bool, a: &mut Approvals) -> ShelfOut {
        assert!(matches!(s.step(i, a), ShelfOut::Save { .. }));
        let w = a.take_write().expect("a write");
        s.step(result(&w, ok), a)
    }

    /// The answer to a start of app A that expects no data.
    fn checked(start: &ShelfOut, found: bool) -> ShelfIn {
        let ShelfOut::Start(_, _, OldData::NoneExpected { ticket }) = *start else {
            panic!("a start that expects no data: {start:?}");
        };
        ShelfIn::DataChecked {
            id: id("A"),
            ticket,
            found,
        }
    }

    /// Opens an app that is allowed.
    fn opened(s: &mut Shelf, main: &str, saved_data: Option<u32>, a: &mut Approvals) -> ShelfOut {
        s.step(ShelfIn::Open(id("A")), a);
        s.card(app("A", main, saved_data), a)
    }

    #[test]
    fn a_late_answer_of_the_card_does_not_count() {
        let (mut a, mut s) = (Approvals::new(), Shelf::serving(SERVED));
        let ShelfOut::Read { ticket: old, .. } = s.step(ShelfIn::Open(id("A")), &mut a) else {
            panic!("the card has to be read");
        };
        s.step(ShelfIn::Cancel, &mut a);
        let ShelfOut::Read { ticket, .. } = s.step(ShelfIn::Open(id("A")), &mut a) else {
            panic!("the card has to be read");
        };
        assert_ne!(ticket, old);
        for ticket in [old, ticket + 1] {
            for result in [app("A", "", None), Err(ReadFail::Busy)] {
                s.step(ShelfIn::Read { ticket, result }, &mut a);
                assert!(matches!(s.state(), ShelfState::Reading(_)));
            }
        }
        s.card(app("A", "", Some(1)), &mut a);
        let ShelfState::Ask { saved_data, .. } = s.state() else {
            panic!("the user has to be asked");
        };
        assert_eq!(saved_data, Some(1));
    }

    #[test]
    fn data_that_was_not_expected_is_asked_about() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        let out = allowed(&mut s, KEEP, &mut a);
        // Another card is in the slot.
        let out = s.step(checked(&out, true), &mut a);
        assert!(matches!(out, ShelfOut::Read { id: app, .. } if app == id("A")));
        assert_eq!(a.iter().count(), 0, "not allowed for later either");
        let w = a.take_write().expect("the approval has to go");
        s.step(result(&w, true), &mut a);
        s.card(app("A", "", Some(1)), &mut a);
        let ask = ShelfState::Ask {
            package: &Package::build(id("A"), files("A", ""), SERVED).expect("good"),
            check: &Check::New,
            saved_data: Some(1),
        };
        assert_eq!(format!("{:?}", s.state()), format!("{ask:?}"));
        let out = allowed(&mut s, KEEP, &mut a);
        assert!(matches!(out, ShelfOut::Start(.., OldData::Accepted)));
    }

    #[test]
    fn an_app_that_never_ran_still_expects_no_data() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        s.step(KEEP, &mut a);
        s.step(ShelfIn::Cancel, &mut a);
        let start = opened(&mut s, "", Some(1), &mut a);
        s.step(checked(&start, false), &mut a);
        let out = opened(&mut s, "", Some(1), &mut a);
        assert!(matches!(out, ShelfOut::Start(.., OldData::Accepted)));
    }

    #[test]
    fn an_answer_counts_once_and_only_for_the_last_start() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        let first = allowed(&mut s, KEEP, &mut a);
        let second = opened(&mut s, "", None, &mut a);
        for found in [false, true] {
            s.step(checked(&first, found), &mut a);
            assert_eq!(a.iter().count(), 1);
        }
        let third = opened(&mut s, "", None, &mut a);
        let out = s.step(checked(&second, true), &mut a);
        assert!(matches!(out, ShelfOut::Nothing));
        s.step(checked(&third, false), &mut a);
        let out = s.step(checked(&third, true), &mut a);
        assert!(matches!(out, ShelfOut::Nothing));
        assert_eq!(a.iter().count(), 1);

        // Neither for a newer approval of the same bytes ...
        for found in [false, true] {
            a.remove(&id("A")).expect("was there");
            let mut s = asked(&mut a, "", None);
            let old = allowed(&mut s, KEEP, &mut a);
            a.remove(&id("A")).expect("was there");
            opened(&mut s, "", None, &mut a);
            s.step(KEEP, &mut a);
            s.step(ShelfIn::Cancel, &mut a);
            let out = s.step(checked(&old, found), &mut a);
            assert!(matches!(out, ShelfOut::Nothing));
            assert_eq!(a.iter().count(), 1);
            let out = opened(&mut s, "", None, &mut a);
            assert!(matches!(
                out,
                ShelfOut::Start(.., OldData::NoneExpected { .. })
            ));
        }
        // ... nor after a reset.
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        let old = allowed(&mut s, KEEP, &mut a);
        a.forget();
        let out = s.step(checked(&old, true), &mut a);
        assert!(matches!(out, ShelfOut::Nothing));
        assert!(matches!(s.state(), ShelfState::None));
    }

    #[test]
    fn a_restored_approval_still_expects_no_data() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "1", None);
        let first = allowed(&mut s, KEEP, &mut a);
        // Version 2 may read what is there, but it is not saved.
        opened(&mut s, "2", Some(1), &mut a);
        let out = allowed_with(&mut s, KEEP, false, &mut a);
        assert!(matches!(out, ShelfOut::Nothing));
        let again = opened(&mut s, "1", Some(1), &mut a);
        let out = s.step(checked(&first, false), &mut a);
        assert!(matches!(out, ShelfOut::Nothing));
        let out = s.step(checked(&again, true), &mut a);
        assert!(matches!(out, ShelfOut::Read { .. }));
        assert_eq!(a.iter().count(), 0);
    }

    #[test]
    fn a_changed_app_without_data_expects_none() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "1", None);
        let start = allowed(&mut s, KEEP, &mut a);
        s.step(checked(&start, false), &mut a);
        opened(&mut s, "2", None, &mut a);
        let start = allowed(&mut s, KEEP, &mut a);
        let out = s.step(checked(&start, true), &mut a);
        assert!(matches!(out, ShelfOut::Read { .. }));
        // With data the user was told.
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "1", None);
        allowed(&mut s, KEEP, &mut a);
        opened(&mut s, "2", Some(1), &mut a);
        let out = allowed(&mut s, KEEP, &mut a);
        assert!(matches!(out, ShelfOut::Start(.., OldData::Accepted)));
    }

    #[test]
    fn unexpected_data_does_not_disturb_another_opening() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "", None);
        let start = allowed(&mut s, KEEP, &mut a);
        s.step(ShelfIn::Open(id("B")), &mut a);
        assert!(matches!(
            s.step(checked(&start, true), &mut a),
            ShelfOut::Nothing
        ));
        assert!(matches!(s.state(), ShelfState::Reading(app) if app == id("B")));
        assert_eq!(a.iter().count(), 0);
    }

    #[test]
    fn an_approval_that_came_back_starts_the_app() {
        let mut a = Approvals::new();
        let mut s = asked(&mut a, "1", None);
        let start = allowed(&mut s, KEEP, &mut a);
        s.step(checked(&start, false), &mut a);
        // Version 2 is being written when the user goes back to version 1.
        let mut s = asked(&mut a, "2", Some(1));
        s.step(KEEP, &mut a);
        let w = a.take_write().expect("a write");
        s.step(ShelfIn::Open(id("A")), &mut a);
        s.card(app("A", "1", Some(1)), &mut a);
        s.step(result(&w, false), &mut a);
        let ShelfOut::Start(p, _, OldData::Accepted) = s.step(KEEP, &mut a) else {
            panic!("version 1 is allowed");
        };
        assert_eq!(*p.hash(), hash("A", "1"));
        assert_eq!(a.take_write(), None);
    }

    #[test]
    fn after_a_reset_nothing_from_before_goes_on() {
        for steps in 0..4 {
            let (mut a, mut s) = (Approvals::new(), Shelf::serving(SERVED));
            if steps > 0 {
                s.step(ShelfIn::Open(id("A")), &mut a);
            }
            if steps > 1 {
                s.card(app("A", "", Some(1)), &mut a);
            }
            if steps > 2 {
                s.step(DELETE, &mut a);
            }
            a.forget();
            let out = match steps {
                1 => s.card(app("A", "", None), &mut a),
                2 => s.step(KEEP, &mut a),
                _ => s.step(ShelfIn::Deleted(true), &mut a),
            };
            assert!(matches!(out, ShelfOut::Nothing), "{steps}");
            assert!(matches!(s.state(), ShelfState::None), "{steps}");
            assert_eq!(a.iter().count(), 0, "{steps}");
            assert_eq!(a.take_write(), None, "{steps}");
            let out = s.step(ShelfIn::Open(id("A")), &mut a);
            assert!(matches!(out, ShelfOut::Read { .. }), "{steps}");
        }
    }

    // ---- all orders of events ----------------------------------------------------------------

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Event {
        Open(&'static str),
        /// The card gives this app with this `MAIN.LUA`, asked for or not.
        Read(&'static str, &'static str),
        ReadFails,
        /// An answer to the question before the last one: no saved data.
        LateRead,
        Allow(bool),
        Cancel,
        /// The oldest deletion ends. Without one, an answer nobody waits for.
        Delete(bool),
        /// The next write is taken.
        Take,
        /// The oldest write that was taken ends.
        Written(bool),
        Tick,
        /// The user stops allowing this app.
        Revoke(&'static str),
        /// The other card is put in.
        Swap,
        /// The oldest look for data that nobody expects ends.
        Checked,
        /// Its answer comes once more.
        CheckedAgain,
        /// A factory reset.
        Forget,
    }

    const EVENTS: [Event; 22] = [
        Event::Open("A"),
        Event::Open("B"),
        Event::Read("A", "1"),
        Event::Read("A", "2"),
        Event::Read("B", "1"),
        Event::ReadFails,
        Event::Allow(true),
        Event::Allow(false),
        Event::Cancel,
        Event::Delete(true),
        Event::Delete(false),
        Event::Take,
        Event::Written(true),
        Event::Written(false),
        Event::Tick,
        Event::Revoke("A"),
        Event::Revoke("B"),
        Event::LateRead,
        Event::Swap,
        Event::Checked,
        Event::CheckedAgain,
        Event::Forget,
    ];

    /// Version 1 of A is allowed, and may read its data.
    const APPROVED: &[Event] = &[
        Event::Open("A"),
        Event::Read("A", "1"),
        Event::Allow(false),
        Event::Take,
        Event::Written(true),
    ];
    /// Version 1 of A was allowed and started on a card without data. Nobody has looked yet.
    const STARTED: &[Event] = &[
        Event::Swap,
        Event::Open("A"),
        Event::Read("A", "1"),
        Event::Allow(false),
        Event::Take,
        Event::Written(true),
    ];
    /// After that, on the card with data, version 2 is allowed and being written.
    const REPLACED: &[Event] = &[
        Event::Swap,
        Event::Open("A"),
        Event::Read("A", "1"),
        Event::Allow(false),
        Event::Take,
        Event::Written(true),
        Event::Swap,
        Event::Open("A"),
        Event::Read("A", "2"),
        Event::Allow(false),
        Event::Take,
    ];

    type Packed = ([u8; 8], [u8; 32]);

    /// A start for which data has to be looked for.
    #[derive(Clone, Copy, Debug)]
    struct Look {
        app: Packed,
        ticket: u64,
        found: bool,
    }

    /// The shelf with a card and a flash around it, and what must hold in the end.
    #[derive(Debug)]
    struct World {
        shelf: Shelf,
        approvals: Approvals,
        /// The apps with saved data, on the card in the slot and on the other one.
        data: BTreeSet<[u8; 8]>,
        other: BTreeSet<[u8; 8]>,
        /// The starts for which data has to be looked for, and whether there was any.
        checks: VecDeque<Look>,
        /// The answer that came last.
        answered: Option<Look>,
        /// The last start of each package since the user allowed it, until that is answered.
        started: BTreeMap<Packed, u64>,
        /// The tickets given out last.
        tickets: [u64; 2],
        deletions: VecDeque<AppId>,
        writes: VecDeque<Write>,
        now: u64,
        /// The packages the user has allowed and not removed since.
        allowed: BTreeSet<Packed>,
        /// The apps whose data the user wants gone before they start.
        unwanted: BTreeSet<[u8; 8]>,
        /// The packages the user has allowed when there was no data, until a start has shown it.
        without: BTreeSet<Packed>,
        /// Since the reset nothing has reached the shelf: its page is an old one.
        reset: bool,
    }

    #[derive(Default, Debug)]
    struct Starts {
        known: usize,
        asked: usize,
        without_data: usize,
        /// Not run, because there was data.
        stopped: usize,
    }

    impl World {
        /// After these events.
        fn new(first: &[Event]) -> Self {
            let mut w = Self {
                shelf: Shelf::serving(SERVED),
                approvals: Approvals::new(),
                data: [*id("A").padded(), *id("B").padded()].into(),
                other: BTreeSet::new(),
                checks: VecDeque::new(),
                answered: None,
                started: BTreeMap::new(),
                tickets: [0; 2],
                deletions: VecDeque::new(),
                writes: VecDeque::new(),
                now: 0,
                allowed: BTreeSet::new(),
                unwanted: BTreeSet::new(),
                without: BTreeSet::new(),
                reset: false,
            };
            for &e in first {
                w.event(e, &mut Starts::default());
            }
            w
        }

        /// The approval of an app has ended.
        fn end(&mut self, app: [u8; 8]) {
            self.allowed.retain(|a| a.0 != app);
            self.without.retain(|a| a.0 != app);
            self.started.retain(|a, _| a.0 != app);
        }

        fn event(&mut self, e: Event, starts: &mut Starts) {
            // Whether the shelf must not take the event for anything.
            let mut ignored = e == Event::LateRead && self.tickets[0] != self.tickets[1];
            let input = match e {
                Event::Open(app) => ShelfIn::Open(id(app)),
                Event::Read(name, main) => {
                    let data = self.data.contains(id(name).padded());
                    ShelfIn::Read {
                        ticket: self.tickets[1],
                        result: app(name, main, data.then_some(1)),
                    }
                }
                Event::ReadFails => ShelfIn::Read {
                    ticket: self.tickets[1],
                    result: Err(ReadFail::CardStopped),
                },
                Event::LateRead => ShelfIn::Read {
                    ticket: self.tickets[0],
                    result: app("A", "1", None),
                },
                Event::Allow(delete_data) => {
                    if let ShelfState::Ask {
                        package,
                        check,
                        saved_data,
                    } = self.shelf.state()
                        && !self.reset
                    {
                        let app = *package.cfg().id.padded();
                        let packed = (app, *package.hash());
                        self.allowed.insert(packed);
                        self.started.remove(&packed);
                        let delete = delete_data && *check == Check::New && saved_data.is_some();
                        // The user decides anew each time.
                        if delete {
                            self.unwanted.insert(app);
                        } else {
                            self.unwanted.remove(&app);
                        }
                        if delete || saved_data.is_none() {
                            self.without.insert(packed);
                        } else {
                            self.without.remove(&packed);
                        }
                    }
                    ShelfIn::Allow { delete_data }
                }
                Event::Cancel => ShelfIn::Cancel,
                Event::Delete(ok) => {
                    if let Some(app) = self.deletions.pop_front()
                        && ok
                    {
                        self.data.remove(app.padded());
                        self.unwanted.remove(app.padded());
                    }
                    ShelfIn::Deleted(ok)
                }
                Event::Take => {
                    if let Some(w) = self.approvals.take_write() {
                        let app: [u8; 8] = w.record[8..16].try_into().expect("8 bytes");
                        let hash: [u8; 32] = w.record[52..84].try_into().expect("32 bytes");
                        let empty = w.record[5] == 0;
                        assert!(empty || self.allowed.contains(&(app, hash)), "saved");
                        self.writes.push_back(w);
                    }
                    return;
                }
                Event::Written(ok) => match self.writes.pop_front() {
                    Some(w) => result(&w, ok),
                    None => return,
                },
                Event::Swap => {
                    core::mem::swap(&mut self.data, &mut self.other);
                    return;
                }
                Event::Checked | Event::CheckedAgain => {
                    if e == Event::Checked {
                        let Some(look) = self.checks.pop_front() else {
                            return;
                        };
                        self.answered = Some(look);
                    }
                    let Some(Look { app, ticket, found }) = self.answered else {
                        return;
                    };
                    let holds = self
                        .approvals
                        .iter()
                        .any(|a| (*a.id.padded(), a.hash) == app);
                    if holds && self.started.get(&app) == Some(&ticket) {
                        self.started.remove(&app);
                        if found {
                            self.end(app.0);
                        } else {
                            self.without.remove(&app);
                        }
                    } else {
                        ignored = true;
                    }
                    let id = AppId::new(app.0.split(|&b| b == 0).next().unwrap_or_default());
                    ShelfIn::DataChecked {
                        id: id.expect("an id"),
                        ticket,
                        found,
                    }
                }
                Event::Forget => {
                    self.approvals.forget();
                    self.allowed.clear();
                    self.unwanted.clear();
                    self.without.clear();
                    self.started.clear();
                    self.reset = true;
                    return;
                }
                Event::Tick => {
                    self.now += SAVE_MS;
                    ShelfIn::Tick(self.now)
                }
                Event::Revoke(app) => {
                    // A removal that is only repeated ends no approval.
                    let was_allowed = self.approvals.iter().any(|a| a.id == id(app));
                    if self.approvals.remove(&id(app)).is_some() && was_allowed {
                        self.end(*id(app).padded());
                    }
                    return;
                }
            };
            let before = match self.shelf.state() {
                ShelfState::Reading(_) => &mut starts.known,
                _ => &mut starts.asked,
            };
            self.reset = false;
            let old = ignored.then(|| format!("{:?}", self.shelf.state()));
            let old_approvals = ignored.then(|| format!("{:?}", self.approvals));
            let out = self.shelf.step(input, &mut self.approvals);
            if ignored {
                // A reset can have closed the page.
                let closed = matches!(self.shelf.state(), ShelfState::None);
                assert!(matches!(out, ShelfOut::Nothing));
                assert!(closed || old == Some(format!("{:?}", self.shelf.state())));
                assert_eq!(old_approvals, Some(format!("{:?}", self.approvals)));
            }
            match out {
                ShelfOut::DeleteData(app) => self.deletions.push_back(app),
                ShelfOut::Start(p, perms, old) => {
                    let app = *p.cfg().id.padded();
                    assert!(self.allowed.contains(&(app, *p.hash())), "never allowed");
                    assert_eq!(self.approvals.check(&p), Check::Allowed(perms));
                    assert_eq!(perms, p.cfg().perms);
                    assert!(!self.unwanted.contains(&app), "it could read old data");
                    let found = self.data.contains(&app);
                    let app = (app, *p.hash());
                    if let OldData::NoneExpected { ticket } = old {
                        assert!(ticket > self.tickets[1], "never twice");
                        self.started.insert(app, ticket);
                        self.checks.push_back(Look { app, ticket, found });
                        if found {
                            starts.stopped += 1;
                            return;
                        }
                    }
                    assert!(!found || !self.without.contains(&app), "unexpected data");
                    *before += 1;
                    if !found {
                        starts.without_data += 1;
                    }
                }
                ShelfOut::Save { slot, .. } => {
                    let record = self.approvals.encode(slot);
                    let kept = self.unwanted.iter().any(|app| record[8..16] == app[..]);
                    assert!(!kept, "allowed before its old data is gone");
                }
                ShelfOut::Read { ticket, .. } => {
                    assert!(ticket > self.tickets[1], "never twice");
                    self.tickets = [self.tickets[1], ticket];
                }
                ShelfOut::Nothing => {}
            }
            // Where the user has not said yes, there is no approval.
            for a in self.approvals.iter() {
                assert!(self.allowed.contains(&(*a.id.padded(), a.hash)));
            }
        }
    }

    const DEPTH: usize = 8;

    /// Goes through all orders of [`EVENTS`] up to `depth` long. Two orders that lead to the same
    /// state have the same future, so only one of them is followed.
    fn all_orders(first: &[Event], depth: usize) -> Starts {
        let mut starts = Starts::default();
        let mut seen = HashSet::new();
        let mut paths = vec![vec![]];
        for _ in 0..depth {
            let mut longer = vec![];
            for path in &paths {
                for e in EVENTS {
                    let mut w = World::new(first);
                    for &e in path {
                        w.event(e, &mut Starts::default());
                    }
                    w.event(e, &mut starts);
                    let mut h = DefaultHasher::new();
                    format!("{w:?}").hash(&mut h);
                    if seen.insert(h.finish()) {
                        let mut path: Vec<Event> = path.clone();
                        path.push(e);
                        longer.push(path);
                    }
                }
            }
            paths = longer;
        }
        std::println!("{} states, {starts:?}", seen.len());
        starts
    }

    fn check_all_orders(first: &[Event], depth: usize) {
        let starts = all_orders(first, depth);
        assert!(starts.known > 0 && starts.asked > 0, "{starts:?}");
        assert!(starts.without_data > 0 && starts.stopped > 0, "{starts:?}");
    }

    #[test]
    fn no_order_of_events_starts_what_is_not_allowed() {
        check_all_orders(&[], DEPTH);
    }

    #[test]
    fn nor_when_an_app_is_allowed_already() {
        // The approval took five events already.
        check_all_orders(APPROVED, DEPTH - 1);
    }

    #[test]
    fn nor_when_nobody_has_looked_for_data_yet() {
        check_all_orders(STARTED, DEPTH - 1);
    }

    #[test]
    fn nor_while_a_newer_version_replaces_an_app() {
        check_all_orders(REPLACED, DEPTH - 2);
    }
}
