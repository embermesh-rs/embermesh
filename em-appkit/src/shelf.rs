//! From "open this app" to a running app, as a state machine without I/O.
//!
//! ```text
//! Open -> Read -> not allowed: Ask -> Allow -> [DeleteData ->] Save -> Start
//!              -> allowed: Start
//! ```
//!
//! Two rules hold for every order of inputs:
//!
//! - `Allow` counts only while the user is asked, and only for the package held then.
//! - [`ShelfOut::Start`] comes only from [`Check::Allowed`], or after the approval of that same
//!   package was written.
//!
//! # Answers
//!
//! The user can leave, or open another app, while an answer is still to come.
//!
//! - [`ShelfOut::DeleteData`] must be answered also then: until it is, the next app is not read, so
//!   that the answer never counts for another deletion.
//! - The answer to a [`ShelfOut::Read`] that was left should be dropped. For another app it would end
//!   in [`Broken::IdMismatch`] or in the error it brings.
//! - A result of [`ShelfOut::Save`] is always handed to [`Approvals::written`], also when nobody waits
//!   for it any more. It does no harm when the caller has done so already.

use alloc::vec::Vec;

use crate::approval::{Approval, Approvals, Check, Written};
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
    Read(Result<ReadApp, ReadFail>),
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
    /// The time, milliseconds since some moment.
    Tick(u64),
}

/// What to do now.
#[derive(Debug)]
pub enum ShelfOut {
    /// Read this app from the card; answer with [`ShelfIn::Read`].
    Read(AppId),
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
    /// Start this app, with these permissions, which come from its approval.
    Start(Package, Perms),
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
            at: At::None,
            served,
        }
    }

    /// Takes in what happened and says what to do.
    pub fn step(&mut self, i: ShelfIn, a: &mut Approvals) -> ShelfOut {
        let (at, out) = match (i, core::mem::take(&mut self.at)) {
            (ShelfIn::Open(id), At::Deleting(_) | At::Left(_)) => {
                (At::Left(Some(id)), ShelfOut::Nothing)
            }
            (ShelfIn::Open(id), _) => (At::Reading(id), ShelfOut::Read(id)),
            (ShelfIn::Cancel, At::Deleting(_) | At::Left(_)) => (At::Left(None), ShelfOut::Nothing),
            // An approval that is being written stands, because the user gave it.
            (ShelfIn::Cancel, _) => (At::None, ShelfOut::Nothing),
            (ShelfIn::Read(r), At::Reading(id)) => self.read(id, r, a),
            (
                ShelfIn::Allow { delete_data },
                At::Ask {
                    package,
                    check,
                    saved_data,
                },
            ) => allow(package, check, saved_data, delete_data, a),
            (ShelfIn::Deleted(true), At::Deleting(package)) => save(package, a),
            (ShelfIn::Deleted(false), At::Deleting(package)) => {
                fail(package.cfg().id, OpenFail::CardStopped)
            }
            (ShelfIn::Deleted(_), At::Left(Some(id))) => (At::Reading(id), ShelfOut::Read(id)),
            (ShelfIn::Deleted(_), At::Left(None)) => (At::None, ShelfOut::Nothing),
            (ShelfIn::Saved(w), at) => {
                a.written(w);
                saved(w, at, a)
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
                ShelfIn::Read(_) | ShelfIn::Allow { .. } | ShelfIn::Deleted(_) | ShelfIn::Tick(_),
                at,
            ) => (at, ShelfOut::Nothing),
        };
        self.at = at;
        out
    }

    fn read(&self, id: AppId, r: Result<ReadApp, ReadFail>, a: &Approvals) -> (At, ShelfOut) {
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
        match a.check(&package) {
            Check::Allowed(perms) => (At::None, ShelfOut::Start(package, perms)),
            check => {
                let saved_data = app.saved_data;
                let at = At::Ask {
                    package,
                    check,
                    saved_data,
                };
                (at, ShelfOut::Nothing)
            }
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

/// The user has allowed `package` on a page that showed `check` and `saved_data`.
fn allow(
    package: Package,
    check: Check,
    saved_data: Option<u32>,
    delete_data: bool,
    a: &mut Approvals,
) -> (At, ShelfOut) {
    let id = package.cfg().id;
    let now = a.check(&package);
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
    if delete_data && check == Check::New && saved_data.is_some() {
        return (At::Deleting(package), ShelfOut::DeleteData(id));
    }
    save(package, a)
}

fn save(package: Package, a: &mut Approvals) -> (At, ShelfOut) {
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
    let revision = a.revision(slot);
    let at = At::Saving {
        package,
        slot,
        revision,
        since: None,
    };
    (at, ShelfOut::Save { slot, revision })
}

/// A write has ended, and `a` knows of it.
fn saved(w: Written, at: At, a: &Approvals) -> (At, ShelfOut) {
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
                    (At::None, ShelfOut::Start(package, perms))
                }
                _ => fail(package.cfg().id, OpenFail::NotSaved),
            }
        }
        at => (at, ShelfOut::Nothing),
    }
}

#[cfg(test)]
mod tests {
    use alloc::collections::{BTreeSet, VecDeque};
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

    fn read(app: &str, main: &str, saved_data: Option<u32>) -> ShelfIn {
        let files = files(app, main);
        ShelfIn::Read(Ok(ReadApp { files, saved_data }))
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
        assert!(matches!(out, ShelfOut::Read(app) if app == id("A")));
        assert!(matches!(s.state(), ShelfState::Reading(app) if app == id("A")));
        let out = s.step(read("A", main, saved_data), a);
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
        let ShelfOut::Start(p, perms) = s.step(result(&w, true), &mut a) else {
            panic!("the app has to start");
        };
        assert_eq!((*p.hash(), perms), (hash("A", ""), Perms::FULLSCREEN));
        assert!(matches!(s.state(), ShelfState::None));

        s.step(ShelfIn::Open(id("A")), &mut a);
        let out = s.step(read("A", "", Some(5)), &mut a);
        assert!(matches!(out, ShelfOut::Start(..)));
        s.step(ShelfIn::Open(id("A")), &mut a);
        let out = s.step(read("A", "x", None), &mut a);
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
        assert!(matches!(out, ShelfOut::Read(app) if app == id("B")));
        s.step(read("B", "", Some(1)), &mut a);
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
            assert_eq!(failed(&s), Some(OpenFail::NotSaved));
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
            let app = format!("X{i}");
            s.step(ShelfIn::Open(id(&app)), &mut a);
            s.step(read(&app, "", None), &mut a);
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
            s.step(ShelfIn::Read(Err(fail)), &mut a);
            s.step(ShelfIn::Tick(1 << 40), &mut a);
            assert_eq!(failed(&s), Some(want));
            s.step(ShelfIn::Cancel, &mut a);
            assert!(matches!(s.state(), ShelfState::None));
        }
        // The files of another app, and a permission that is not served.
        let (mut a, mut s) = (Approvals::new(), Shelf::serving(SERVED));
        s.step(ShelfIn::Open(id("B")), &mut a);
        s.step(read("A", "", None), &mut a);
        assert_eq!(failed(&s), Some(OpenFail::Broken(Broken::IdMismatch)));
        let mut s = Shelf::new();
        s.step(ShelfIn::Open(id("A")), &mut a);
        s.step(read("A", "", None), &mut a);
        assert_eq!(failed(&s), Some(OpenFail::Broken(Broken::NeedsNewer)));
    }

    // ---- all orders of events ----------------------------------------------------------------

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Event {
        Open(&'static str),
        /// The card gives this app with this `MAIN.LUA`, asked for or not.
        Read(&'static str, &'static str),
        ReadFails,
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
    }

    const EVENTS: [Event; 17] = [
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
    ];

    /// The shelf with a card and a flash around it, and what must hold in the end.
    #[derive(Debug)]
    struct World {
        shelf: Shelf,
        approvals: Approvals,
        /// The apps with saved data on the card.
        data: BTreeSet<[u8; 8]>,
        deletions: VecDeque<AppId>,
        writes: VecDeque<Write>,
        now: u64,
        /// The packages the user has allowed and not removed since.
        allowed: BTreeSet<([u8; 8], [u8; 32])>,
        /// The apps whose data the user wants gone before they start.
        unwanted: BTreeSet<[u8; 8]>,
    }

    #[derive(Default, Debug)]
    struct Starts {
        known: usize,
        asked: usize,
        after_deletion: usize,
    }

    impl World {
        /// `approved`: version 1 of A is allowed from the start.
        fn new(approved: bool) -> Self {
            let mut w = Self {
                shelf: Shelf::serving(SERVED),
                approvals: Approvals::new(),
                data: [*id("A").padded(), *id("B").padded()].into(),
                deletions: VecDeque::new(),
                writes: VecDeque::new(),
                now: 0,
                allowed: BTreeSet::new(),
                unwanted: BTreeSet::new(),
            };
            if approved {
                for e in [
                    Event::Open("A"),
                    Event::Read("A", "1"),
                    Event::Allow(false),
                    Event::Take,
                    Event::Written(true),
                ] {
                    w.event(e, &mut Starts::default());
                }
            }
            w
        }

        fn event(&mut self, e: Event, starts: &mut Starts) {
            let input = match e {
                Event::Open(app) => ShelfIn::Open(id(app)),
                Event::Read(app, main) => {
                    let data = self.data.contains(id(app).padded());
                    read(app, main, data.then_some(1))
                }
                Event::ReadFails => ShelfIn::Read(Err(ReadFail::CardStopped)),
                Event::Allow(delete_data) => {
                    if let ShelfState::Ask {
                        package,
                        check,
                        saved_data,
                    } = self.shelf.state()
                    {
                        let app = *package.cfg().id.padded();
                        self.allowed.insert((app, *package.hash()));
                        if delete_data && *check == Check::New && saved_data.is_some() {
                            self.unwanted.insert(app);
                        } else {
                            // The user has decided anew.
                            self.unwanted.remove(&app);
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
                    self.writes.extend(self.approvals.take_write());
                    return;
                }
                Event::Written(ok) => match self.writes.pop_front() {
                    Some(w) => result(&w, ok),
                    None => return,
                },
                Event::Tick => {
                    self.now += SAVE_MS;
                    ShelfIn::Tick(self.now)
                }
                Event::Revoke(app) => {
                    // A removal that is only repeated ends no approval.
                    let was_allowed = self.approvals.iter().any(|a| a.id == id(app));
                    if self.approvals.remove(&id(app)).is_some() && was_allowed {
                        self.allowed.retain(|a| a.0 != *id(app).padded());
                    }
                    return;
                }
            };
            let before = match self.shelf.state() {
                ShelfState::Reading(_) => &mut starts.known,
                _ => &mut starts.asked,
            };
            match self.shelf.step(input, &mut self.approvals) {
                ShelfOut::DeleteData(app) => self.deletions.push_back(app),
                ShelfOut::Start(p, perms) => {
                    let app = *p.cfg().id.padded();
                    assert!(self.allowed.contains(&(app, *p.hash())), "never allowed");
                    assert_eq!(self.approvals.check(&p), Check::Allowed(perms));
                    assert_eq!(perms, p.cfg().perms);
                    assert!(!self.unwanted.contains(&app), "it could read old data");
                    *before += 1;
                    if !self.data.contains(&app) {
                        starts.after_deletion += 1;
                    }
                }
                ShelfOut::Save { slot, .. } => {
                    let record = self.approvals.encode(slot);
                    let kept = self.unwanted.iter().any(|app| record[8..16] == app[..]);
                    assert!(!kept, "allowed before its old data is gone");
                }
                ShelfOut::Read(_) | ShelfOut::Nothing => {}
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
    fn all_orders(approved: bool, depth: usize) -> Starts {
        let mut starts = Starts::default();
        let mut seen = HashSet::new();
        let mut paths = vec![vec![]];
        for _ in 0..depth {
            let mut longer = vec![];
            for path in &paths {
                for e in EVENTS {
                    let mut w = World::new(approved);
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

    #[test]
    fn no_order_of_events_starts_what_is_not_allowed() {
        for approved in [false, true] {
            let starts = all_orders(approved, DEPTH);
            assert!(starts.known > 0 && starts.asked > 0 && starts.after_deletion > 0);
        }
    }
}
