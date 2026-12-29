//! The shelf over the real queue of requests ([`Jobs`]) and the real approvals; only the card's
//! content, the flash and the WiFi are made up.

use std::string::{String, ToString};
use std::vec;
use std::vec::Vec;

use em_appkit::approval::RECORD;
use em_appkit::package::FileBuf;
use em_appkit::shelf::ReadApp;
use em_ui::model::Broken;
use zeroize::Zeroizing;

use super::*;
use crate::pure::app_jobs::{Folder, Jobs};

const CARD: [u8; 16] = [7; 16];
const OTHER: [u8; 16] = [8; 16];

fn id(s: &str) -> AppId {
    AppId::new(s.as_bytes()).unwrap()
}

/// What an app has saved on the card.
#[derive(Clone, PartialEq)]
enum Saved {
    Good(u32),
    Older(u32),
    Damaged,
}

struct Fake {
    jobs: Jobs,
    card: CardView,
    folders: Vec<(AppId, String, String)>,
    saved: Vec<(AppId, Saved)>,
    /// The card fails every request with this.
    fail: Option<CardErr>,
    /// Then the store closes, and is open again at the next turn.
    loses: bool,
    wifi: bool,
    flash_ok: bool,
    /// Writes the flash was asked to look for.
    raised: u32,
    written: VecDeque<Written>,
    resets: u32,
    started: Vec<StartApp>,
    start_fails: Option<OpenFail>,
    /// The last app is still there.
    busy: bool,
    /// The app in the background.
    kept: Option<AppRun>,
    /// What was asked for it.
    asked: Vec<&'static str>,
    /// Requests that ran.
    ran: Vec<&'static str>,
}

impl Platform for Fake {
    fn card(&self) -> CardView {
        self.card
    }
    fn ask(&mut self, r: Request) -> Result<u32, CardErr> {
        self.jobs.ask(r).map_err(|e| e.0)
    }
    fn cancel(&mut self, ticket: u32) {
        self.jobs.cancel(ticket);
    }
    fn take_done(&mut self) -> Option<Done> {
        self.jobs.take_done()
    }
    fn app_closed(&mut self) {
        self.jobs.app_closed();
    }
    fn app_busy(&self) -> bool {
        self.busy
    }
    fn kept(&self) -> Option<AppRun> {
        self.kept
    }
    fn show(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        assert_eq!(self.kept, Some(run));
        self.asked.push("show");
        Ok(())
    }
    fn close(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        assert_eq!(self.kept, Some(run));
        self.asked.push("close");
        Ok(())
    }
    fn wifi_on(&self) -> bool {
        self.wifi
    }
    fn write_waits(&mut self) {
        self.raised += 1;
    }
    fn take_written(&mut self) -> Option<Written> {
        self.written.pop_front()
    }
    fn resets(&self) -> u32 {
        self.resets
    }
    fn start(&mut self, app: StartApp) -> Result<(), OpenFail> {
        if let Some(e) = self.start_fails {
            return Err(e);
        }
        self.started.push(app);
        Ok(())
    }
}

impl Fake {
    fn files(&self, id: AppId) -> Option<Vec<FileBuf>> {
        let (_, cfg, main) = self.folders.iter().find(|f| f.0 == id)?;
        let file = |name: &str, data: &str| FileBuf {
            name: name.try_into().unwrap(),
            data: data.as_bytes().to_vec(),
        };
        Some(vec![file("APP.CFG", cfg), file("MAIN.LUA", main)])
    }

    /// The storage task: runs the next request. Whether there was one.
    fn run(&mut self) -> bool {
        let Some(r) = self.jobs.next(true) else {
            return false;
        };
        let saved = |id| self.saved.iter().find(|s| s.0 == id).map(|s| s.1.clone());
        let size = |id| match saved(id) {
            None => 0,
            Some(Saved::Good(n) | Saved::Older(n)) => n,
            Some(Saved::Damaged) => 1,
        };
        let table = |n: u32| SecretBytes(Zeroizing::new(vec![1; n as usize]));
        let (name, answer) = match r {
            Request::Scan => {
                let list = |(id, cfg, _): &(AppId, String, String)| {
                    let f = Folder {
                        cfg: Some(cfg.as_bytes()),
                        has_main: true,
                        code_bytes: 10,
                        too_many: false,
                    };
                    Listed::new(*id, f, Perms::FULLSCREEN)
                };
                let apps = self.folders.iter().map(list).collect();
                ("scan", Ok(Answer::Apps(apps, false)))
            }
            Request::Read(id) => {
                let app = self.files(id).map(|files| {
                    Answer::App(ReadApp {
                        files,
                        saved_data: Some(size(id)).filter(|n| *n > 0),
                    })
                });
                ("read", app.ok_or(CardErr::NotFound))
            }
            Request::Load(id) => {
                let l = match saved(id) {
                    None => Loaded::Nothing,
                    Some(Saved::Good(n)) => Loaded::Table {
                        data: table(n),
                        older: false,
                    },
                    Some(Saved::Older(n)) => Loaded::Table {
                        data: table(n),
                        older: true,
                    },
                    Some(Saved::Damaged) => Loaded::Damaged,
                };
                let (store, _) = self.jobs.store().unwrap();
                ("load", Ok(Answer::Loaded(l, store)))
            }
            Request::Size(id) => ("size", Ok(Answer::Size(size(id)))),
            Request::Delete(id) => {
                if self.fail.is_none() {
                    self.saved.retain(|s| s.0 != id);
                }
                ("delete", Ok(Answer::Deleted))
            }
            Request::Asset { .. } | Request::Save(..) => panic!("not asked for by the shelf"),
        };
        self.ran.push(name);
        if self.loses {
            self.jobs.lost();
            self.jobs.closed();
            let epoch = self.jobs.opened(CARD).epoch;
            self.card = CardView::Open {
                epoch,
                card: CARD,
                working: false,
            };
            return true;
        }
        self.jobs.finish(match self.fail {
            Some(e) => Err(e),
            None => answer,
        });
        true
    }
}

struct Bench {
    s: AppShelf,
    a: Approvals,
    p: Fake,
    now: u64,
}

fn cfg(id: &str, name: &str, version: &str) -> String {
    std::format!("api=1\nid={id}\nname={name}\nversion={version}\n")
}

impl Bench {
    /// A card with Snake and Dice, before anything was read.
    fn new() -> Self {
        let mut p = Fake {
            jobs: Jobs::new(),
            card: CardView::None,
            folders: Vec::new(),
            saved: Vec::new(),
            fail: None,
            loses: false,
            wifi: false,
            flash_ok: true,
            raised: 0,
            written: VecDeque::new(),
            resets: 0,
            started: Vec::new(),
            start_fails: None,
            busy: false,
            kept: None,
            asked: Vec::new(),
            ran: Vec::new(),
        };
        for (i, name) in [("SNAKE", "snake"), ("DICE", "Dice")] {
            p.folders
                .push((id(i), cfg(i, name, "1"), "-- 1".to_string()));
        }
        let mut b = Self {
            s: AppShelf::new(Perms::FULLSCREEN),
            a: Approvals::new(),
            p,
            now: 1000,
        };
        b.insert(1, CARD);
        b
    }

    /// The same, with the list read.
    fn listed() -> Self {
        let mut b = Self::new();
        b.cmd(AppCmd::Rescan).unwrap();
        b.settle();
        b
    }

    /// And Dice allowed, as in an earlier run of the node.
    fn allowed() -> Self {
        let mut b = Self::listed();
        b.open("DICE");
        b.allow(false);
        b.settle();
        assert_eq!(b.p.started.len(), 1);
        b.p.started.clear();
        b.restart_shelf();
        b
    }

    /// The node starts again: the approvals come from the flash.
    fn restart_shelf(&mut self) {
        let records: Vec<[u8; RECORD]> = (0..16).map(|i| self.a.encode(i)).collect();
        self.a = Approvals::load(&mut |i, buf| {
            buf[..RECORD].copy_from_slice(&records[i]);
            RECORD
        });
        self.s = AppShelf::new(Perms::FULLSCREEN);
        self.cmd(AppCmd::Rescan).unwrap();
        self.settle();
    }

    fn insert(&mut self, epoch: u32, card: [u8; 16]) {
        self.p.jobs.opened(card);
        self.p.card = CardView::Open {
            epoch,
            card,
            working: false,
        };
    }

    fn eject(&mut self) {
        self.p.jobs.closed();
        self.p.card = CardView::None;
    }

    fn cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr> {
        self.s.cmd(c, &mut self.a, &mut self.p)
    }

    fn poll(&mut self) {
        self.now += 10;
        self.s.poll(self.now, &mut self.a, &mut self.p);
    }

    /// The mesh loop: writes one approval. Whether there was one.
    fn write(&mut self) -> bool {
        let Some(w) = self.a.take_write() else {
            return false;
        };
        self.p.written.push_back(Written {
            slot: w.slot,
            revision: w.revision,
            ok: self.p.flash_ok,
        });
        true
    }

    /// Everybody does what there is to do.
    fn settle(&mut self) {
        for _ in 0..50 {
            self.poll();
            let ran = self.p.run() | self.s.is_hashing();
            if !(self.write() | ran) {
                return;
            }
        }
        panic!("it never comes to rest");
    }

    fn open(&mut self, app: &str) {
        self.cmd(AppCmd::Open(id(app))).unwrap();
        self.settle();
    }

    fn allow(&mut self, delete_data: bool) {
        self.cmd(AppCmd::Allow { delete_data }).unwrap();
    }

    fn apps(&self) -> Vec<(String, CardAppState)> {
        let mut v = Vec::new();
        self.s
            .for_each_app(&self.a, &mut |x| v.push((x.id.to_string(), x.state)));
        v
    }

    fn state_of(&self, app: &str) -> CardAppState {
        self.apps().iter().find(|x| x.0 == app).unwrap().1
    }

    fn allowed_apps(&self) -> Vec<AllowedApp> {
        let mut v = Vec::new();
        self.s.for_each_allowed(&self.a, &mut |x| v.push(x.clone()));
        v
    }

    fn ask(&self) -> AskInfo {
        match self.s.opening() {
            Opening::Ask(i) => i,
            o => panic!("not asked: {o:?}"),
        }
    }

    fn table(&self) -> Option<usize> {
        match &self.p.started.last().unwrap().data {
            StartData::Table { data, .. } => data.as_ref().map(|d| d.0.len()),
            StartData::Damaged => panic!("damaged"),
        }
    }

    fn edit(&mut self, app: &str, main: &str) {
        let f = self.p.folders.iter_mut().find(|f| f.0 == id(app)).unwrap();
        f.2 = main.to_string();
    }
}

// ---- the list ----

#[test]
fn the_list_is_read_once_asked_for_and_sorted_by_name() {
    let mut b = Bench::new();
    b.settle();
    assert!(b.p.ran.is_empty(), "nobody has looked yet");
    b.cmd(AppCmd::Rescan).unwrap();
    let (rev, state) = b.s.card_apps();
    assert_eq!(state, CardState::Reading);
    b.settle();
    assert_eq!(b.s.card_apps().1, CardState::Ready { more: false });
    assert_ne!(b.s.card_apps().0, rev);
    assert_eq!(
        b.apps(),
        [
            ("DICE".to_string(), CardAppState::New),
            ("SNAKE".to_string(), CardAppState::New)
        ]
    );
    // While it is read again the old one stays.
    b.cmd(AppCmd::Rescan).unwrap();
    b.poll();
    assert_eq!(b.s.card_apps().1, CardState::Ready { more: false });
    let (rev, _) = b.s.card_apps();
    b.settle();
    b.poll();
    let after = b.s.card_apps().0;
    assert_ne!(after, rev);
    b.poll();
    assert_eq!(b.s.card_apps().0, after, "at rest the counter rests");
}

#[test]
fn the_list_follows_the_card() {
    let mut b = Bench::listed();
    b.eject();
    b.poll();
    assert_eq!(b.s.card_apps().1, CardState::NoCard);
    assert!(b.apps().is_empty());
    assert_eq!(b.cmd(AppCmd::Open(id("DICE"))), Err(AppCmdErr::NotFound));
    b.p.card = CardView::Starting;
    b.poll();
    assert_eq!(b.s.card_apps().1, CardState::Reading);
    b.p.card = CardView::Unusable;
    b.poll();
    assert_eq!(b.s.card_apps().1, CardState::Unreadable);
    b.p.folders.pop();
    b.insert(2, OTHER);
    b.poll();
    assert_eq!(b.s.card_apps().1, CardState::Reading, "not the old card's");
    b.settle();
    assert_eq!(b.apps().len(), 1);
}

#[test]
fn a_list_that_was_cut_off_is_read_again() {
    let mut b = Bench::new();
    b.cmd(AppCmd::Rescan).unwrap();
    b.eject();
    b.settle();
    b.insert(2, CARD);
    b.settle();
    assert_eq!(b.apps().len(), 2);

    let mut b = Bench::new();
    let busy = |working| CardView::Open {
        epoch: 1,
        card: CARD,
        working,
    };
    b.p.jobs.set_working(true);
    b.p.card = busy(true);
    b.cmd(AppCmd::Rescan).unwrap();
    b.settle();
    assert_eq!(b.s.card_apps().1, CardState::Reading);
    b.p.jobs.set_working(false);
    b.p.card = busy(false);
    b.settle();
    assert_eq!(b.apps().len(), 2);
}

#[test]
fn a_folder_that_cannot_be_read_is_not_read_for_ever() {
    let mut b = Bench::new();
    b.p.fail = Some(CardErr::Card);
    b.cmd(AppCmd::Rescan).unwrap();
    b.settle();
    assert_eq!(b.s.card_apps().1, CardState::Unreadable);
    assert_eq!(b.p.ran, ["scan"]);
    b.p.fail = None;
    b.cmd(AppCmd::Rescan).unwrap();
    b.settle();
    assert_eq!(b.apps().len(), 2);
}

#[test]
fn a_list_whose_reading_costs_the_store_is_read_when_asked_for() {
    let mut b = Bench::new();
    b.p.loses = true;
    b.cmd(AppCmd::Rescan).unwrap();
    // It comes to rest although every failure brings a new opening.
    b.settle();
    assert_eq!(b.s.card_apps().1, CardState::Unreadable);
    assert_eq!(b.p.ran, ["scan"]);
    // Nor do later openings, or a lost card, have it read.
    b.p.jobs.closed();
    for epoch in 10..13 {
        for view in [CardView::Unusable, CardView::Starting] {
            b.p.card = view;
            b.settle();
        }
        b.insert(epoch, CARD);
        b.settle();
    }
    assert_eq!(b.p.ran, ["scan"]);
    assert_eq!(b.s.card_apps().1, CardState::Unreadable);
    // The owner looks again: once each time.
    b.cmd(AppCmd::Rescan).unwrap();
    assert_eq!(b.s.card_apps().1, CardState::Reading);
    b.settle();
    assert_eq!(b.p.ran, ["scan"; 2]);
    // The slot was seen empty, or another card is in it.
    for (n, view, card) in [(3, CardView::None, CARD), (4, CardView::Unusable, OTHER)] {
        b.p.loses = false;
        b.p.jobs.closed();
        b.p.card = view;
        b.poll();
        b.insert(20 + n, card);
        b.settle();
        assert_eq!(b.p.ran.len(), n as usize);
        assert_eq!(b.apps().len(), 2);
        b.p.loses = true;
        b.insert(30 + n, card);
        b.settle();
        b.p.ran.pop();
    }
}

#[test]
fn what_costs_the_store_is_not_tried_again_by_itself() {
    // The app's files.
    let mut b = Bench::allowed();
    b.p.ran.clear();
    b.p.loses = true;
    b.cmd(AppCmd::Open(id("DICE"))).unwrap();
    b.settle();
    // The store is open again, so the list was read once, and that failed too.
    assert_eq!(b.p.ran, ["read", "scan"]);
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::CardStopped));
    assert!(b.p.started.is_empty());

    // Its data.
    let mut b = Bench::allowed();
    b.p.ran.clear();
    b.cmd(AppCmd::Open(id("DICE"))).unwrap();
    while b.p.ran != ["read"] {
        b.poll();
        b.p.run();
    }
    b.p.loses = true;
    b.settle();
    assert_eq!(b.p.ran, ["read", "load", "scan"]);
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::CardStopped));
    assert!(b.p.started.is_empty());

    // What the owner asks for on a page.
    let mut b = Bench::allowed();
    b.p.ran.clear();
    b.p.loses = true;
    b.cmd(AppCmd::DeleteData(id("DICE"))).unwrap();
    b.settle();
    assert_eq!(b.p.ran, ["delete", "scan"]);
    b.cmd(AppCmd::DataSize(id("DICE"))).unwrap();
    b.settle();
    assert_eq!(b.p.ran, ["delete", "scan", "size"]);
}

#[test]
fn the_owner_may_leave_while_the_last_app_saves() {
    let mut b = Bench::listed();
    b.p.busy = true;
    b.open("DICE");
    b.allow(false);
    b.settle();
    // It is allowed, and the choice is saved.
    assert_eq!(b.s.opening(), Opening::Reading);
    b.cmd(AppCmd::Cancel).unwrap();
    b.p.busy = false;
    b.settle();
    assert_eq!(b.s.opening(), Opening::None);
    assert!(b.p.started.is_empty());
    assert_eq!(b.state_of("DICE"), CardAppState::Allowed);
}

#[test]
fn more_apps_than_the_list_shows() {
    let mut b = Bench::new();
    b.p.folders.clear();
    for i in 0..40 {
        let name = std::format!("A{i:02}");
        b.p.folders
            .push((id(&name), "bad".to_string(), String::new()));
    }
    b.cmd(AppCmd::Rescan).unwrap();
    b.settle();
    assert_eq!(b.s.card_apps().1, CardState::Ready { more: true });
    let apps = b.apps();
    assert_eq!(apps.len(), CARD_APPS_MAX);
    assert_eq!(
        apps[31],
        ("A31".to_string(), CardAppState::Broken(Broken::BadCfg))
    );
}

// ---- opening ----

#[test]
fn a_new_app_starts_after_the_approval_is_written() {
    let mut b = Bench::listed();
    b.cmd(AppCmd::Open(id("DICE"))).unwrap();
    assert_eq!(b.s.opening(), Opening::Reading);
    b.settle();
    let ask = b.ask();
    assert_eq!((ask.app.state, ask.saved_data), (CardAppState::New, None));
    assert_eq!(b.cmd(AppCmd::Allow { delete_data: false }), Ok(()));
    assert_eq!(b.s.opening(), Opening::Saving);
    assert!(b.s.wait_ms().is_some());
    assert_eq!(b.p.raised, 1);
    assert_eq!(
        b.cmd(AppCmd::Allow { delete_data: false }),
        Err(AppCmdErr::NotFound),
        "only once"
    );
    b.poll();
    assert!(b.p.started.is_empty(), "not before it is written");
    b.write();
    b.poll();
    assert_eq!(b.s.opening(), Opening::Saving, "its data is looked at");
    assert!(b.p.started.is_empty());
    b.settle();
    assert_eq!(b.p.started.len(), 1);
    assert_eq!(b.table(), None);
    assert_eq!(b.s.opening(), Opening::None);
    assert_eq!(b.state_of("DICE"), CardAppState::Allowed);
    assert_eq!(b.s.wait_ms(), None);
}

#[test]
fn an_allowed_app_starts_with_its_data() {
    for (saved, len, old) in [(Saved::Good(5), 5, false), (Saved::Older(4), 4, true)] {
        let mut b = Bench::allowed();
        b.p.saved.push((id("DICE"), saved));
        b.open("DICE");
        assert_eq!(b.table(), Some(len));
        let StartData::Table { older, .. } = b.p.started[0].data else {
            panic!()
        };
        assert_eq!(older, old);
        assert_eq!(b.p.raised, 1, "nothing new to write");
    }
    let mut b = Bench::allowed();
    b.p.saved.push((id("DICE"), Saved::Damaged));
    b.open("DICE");
    assert_eq!(b.p.started[0].data, StartData::Damaged);
}

#[test]
fn a_changed_app_shows_as_changed_while_it_is_asked_about() {
    let mut b = Bench::allowed();
    b.edit("DICE", "-- 2");
    assert_eq!(b.state_of("DICE"), CardAppState::Allowed, "same version");
    b.open("DICE");
    assert_eq!(b.ask().app.state, CardAppState::Changed);
    assert_eq!(b.state_of("DICE"), CardAppState::Changed);
    // Neither a new list nor a lost card changes the question.
    b.cmd(AppCmd::Rescan).unwrap();
    b.settle();
    assert_eq!(b.state_of("DICE"), CardAppState::Changed);
    b.eject();
    b.settle();
    assert_eq!(b.apps(), [("DICE".to_string(), CardAppState::Changed)]);
    assert!(matches!(b.s.opening(), Opening::Ask(_)));
    // But without the card it cannot start.
    b.allow(false);
    b.settle();
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::CardStopped));
    assert!(b.p.started.is_empty());
}

#[test]
fn data_that_turns_up_is_asked_about() {
    for saved in [Saved::Good(9), Saved::Damaged] {
        let mut b = Bench::listed();
        b.open("DICE");
        assert_eq!(b.ask().saved_data, None);
        // Another card, on which such an app has saved something.
        b.p.saved.push((id("DICE"), saved));
        b.allow(false);
        // The write, the look at its data, and reading it again.
        for _ in 0..3 {
            b.poll();
            assert!(
                matches!(b.s.opening(), Opening::Saving),
                "the owner's decision is still in hand"
            );
            b.p.run();
            b.write();
        }
        b.settle();
        assert!(b.p.started.is_empty());
        assert!(b.ask().saved_data.is_some());
        assert!(b.allowed_apps().is_empty(), "the approval ended");
        b.allow(true);
        b.settle();
        assert_eq!(b.p.started.len(), 1);
        assert_eq!(b.table(), None);
        assert!(b.p.saved.is_empty());
    }
}

#[test]
fn old_data_goes_before_the_approval_or_nothing_is_allowed() {
    let mut b = Bench::listed();
    b.p.saved.push((id("DICE"), Saved::Good(9)));
    b.open("DICE");
    b.p.fail = Some(CardErr::Card);
    b.allow(true);
    b.settle();
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::CardStopped));
    assert!(b.allowed_apps().is_empty() && b.p.started.is_empty());
    b.p.fail = None;
    b.open("DICE");
    b.eject();
    b.allow(true);
    b.settle();
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::CardStopped));
}

#[test]
fn leaving_during_a_deletion_waits_for_its_answer() {
    let mut b = Bench::listed();
    b.p.saved.push((id("DICE"), Saved::Good(9)));
    b.open("DICE");
    b.p.ran.clear();
    b.allow(true);
    b.cmd(AppCmd::Cancel).unwrap();
    assert_eq!(b.s.opening(), Opening::None);
    b.cmd(AppCmd::Open(id("SNAKE"))).unwrap();
    b.poll();
    assert!(b.p.run());
    assert_eq!(b.p.ran, ["delete"]);
    b.settle();
    assert_eq!(b.p.ran, ["delete", "read"]);
    assert_eq!(b.ask().app.id, "SNAKE");
    assert!(b.p.started.is_empty());
}

#[test]
fn a_late_answer_starts_nothing() {
    // While the app is read, and while its data is.
    for steps in 0..2 {
        let mut b = Bench::allowed();
        b.cmd(AppCmd::Open(id("DICE"))).unwrap();
        for _ in 0..steps {
            b.p.run();
            b.poll();
        }
        assert_eq!(b.s.opening(), Opening::Reading);
        // The card has the answer already.
        b.p.run();
        b.cmd(AppCmd::Cancel).unwrap();
        assert_eq!(b.s.opening(), Opening::None);
        b.settle();
        assert!(b.p.started.is_empty(), "after {steps}");
        assert_eq!(b.s.opening(), Opening::None);
        b.open("DICE");
        assert_eq!(b.p.started.len(), 1);
    }
}

#[test]
fn what_the_card_cannot_say_starts_nothing() {
    for (fail, why) in [
        (CardErr::Card, OpenFail::CardStopped),
        (CardErr::NoMemory, OpenFail::NoMemory),
        (CardErr::Busy, OpenFail::Busy),
    ] {
        let mut b = Bench::allowed();
        b.cmd(AppCmd::Open(id("DICE"))).unwrap();
        b.p.run();
        b.poll();
        b.p.fail = Some(fail);
        b.settle();
        assert_eq!(b.s.opening(), Opening::Failed(why));
        assert!(b.p.started.is_empty());
        b.cmd(AppCmd::Cancel).unwrap();
        assert_eq!(b.s.opening(), Opening::None);
        assert_eq!(b.allowed_apps().len(), 1, "it stays allowed");

        // While the files are read.
        b.cmd(AppCmd::Open(id("DICE"))).unwrap();
        b.settle();
        assert_eq!(b.s.opening(), Opening::Failed(why));
    }
}

#[test]
fn the_card_goes_while_an_app_is_opened() {
    for steps in 0..2 {
        let mut b = Bench::allowed();
        b.cmd(AppCmd::Open(id("DICE"))).unwrap();
        for _ in 0..steps {
            b.p.run();
            b.poll();
        }
        b.eject();
        b.settle();
        assert_eq!(b.s.opening(), Opening::Failed(OpenFail::CardStopped));
        assert!(b.p.started.is_empty());
    }
}

#[test]
fn an_approval_that_is_not_written_opens_nothing() {
    let mut b = Bench::listed();
    b.p.flash_ok = false;
    b.open("DICE");
    b.allow(false);
    b.settle();
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::NotSaved));
    assert!(b.allowed_apps().is_empty());

    // No result at all.
    let mut b = Bench::listed();
    b.open("DICE");
    b.allow(false);
    b.poll();
    b.now += 4_900;
    b.poll();
    assert_eq!(b.s.opening(), Opening::Saving);
    b.now += 100;
    b.poll();
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::NotSaved));
    // A late one keeps the approval, but starts nothing.
    b.settle();
    assert_eq!(b.allowed_apps().len(), 1);
    assert!(b.p.started.is_empty());
}

#[test]
fn no_app_opens_while_the_wifi_is_on() {
    let wifi = Opening::Failed(OpenFail::WifiOn);
    let mut b = Bench::allowed();
    b.p.ran.clear();
    b.p.wifi = true;
    b.open("DICE");
    assert_eq!(b.s.opening(), wifi);
    assert!(b.p.ran.is_empty());
    b.p.wifi = false;
    b.open("SNAKE");
    b.p.wifi = true;
    b.allow(false);
    assert_eq!(b.s.opening(), wifi);
    assert_eq!(b.allowed_apps().len(), 1, "nothing was allowed");
    b.p.wifi = false;
    // It comes on at the last moment.
    b.cmd(AppCmd::Open(id("DICE"))).unwrap();
    b.p.run();
    b.poll();
    b.p.wifi = true;
    b.settle();
    assert_eq!(b.s.opening(), wifi);
    assert!(b.p.started.is_empty());
}

#[test]
fn a_start_that_fails_says_why() {
    let mut b = Bench::allowed();
    b.p.start_fails = Some(OpenFail::NoMemory);
    b.open("DICE");
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::NoMemory));
    let none = SecretBytes(Zeroizing::new(Vec::new()));
    let r = b.p.jobs.ask(Request::Save(id("DICE"), none));
    assert_eq!(r.unwrap_err().0, CardErr::NotLoaded, "nothing can save");
}

// ---- approvals ----

#[test]
fn a_revoked_app_is_reported_when_it_is_written() {
    for ok in [true, false] {
        let mut b = Bench::allowed();
        b.p.flash_ok = ok;
        b.cmd(AppCmd::Revoke(id("DICE"))).unwrap();
        assert!(b.allowed_apps().is_empty(), "at once");
        b.poll();
        assert_eq!(b.s.take_result(), None, "not before the write");
        b.settle();
        let Some(AppResult::Revoked { id: i, write }) = b.s.take_result() else {
            panic!("no result");
        };
        assert_eq!((i, write.ok), (id("DICE"), ok));
        assert_eq!(b.s.take_result(), None);
        // After a failure it can be tried again, after a success there is nothing.
        let again = b.cmd(AppCmd::Revoke(id("DICE")));
        assert_eq!(again.is_ok(), !ok);
    }
    let mut b = Bench::listed();
    assert_eq!(b.cmd(AppCmd::Revoke(id("DICE"))), Err(AppCmdErr::NotFound));
}

#[test]
fn a_revoke_during_a_write_waits_for_its_own() {
    let mut b = Bench::listed();
    b.open("DICE");
    b.allow(false);
    // The approval is being written when it is taken back.
    b.write();
    b.cmd(AppCmd::Revoke(id("DICE"))).unwrap();
    b.poll();
    assert_eq!(b.s.take_result(), None, "that was the approval's write");
    b.settle();
    assert!(matches!(
        b.s.take_result(),
        Some(AppResult::Revoked { write, .. }) if write.ok
    ));
    assert!(b.p.started.is_empty());
}

#[test]
fn an_app_revoked_while_its_data_is_read_does_not_start() {
    let mut b = Bench::allowed();
    b.cmd(AppCmd::Open(id("DICE"))).unwrap();
    b.p.run();
    // The answer, and the hashing.
    b.poll();
    b.poll();
    assert!(!b.s.is_hashing());
    b.cmd(AppCmd::Revoke(id("DICE"))).unwrap();
    b.settle();
    assert!(b.p.started.is_empty());
    assert_eq!(b.s.opening(), Opening::None);
}

#[test]
fn after_a_factory_reset_nothing_from_before_goes_on() {
    // At every point of the way from "open" to a start.
    for steps in 0..8 {
        let mut b = Bench::listed();
        b.open("DICE");
        b.allow(false);
        for i in 0..steps {
            match i % 3 {
                0 => drop(b.write()),
                1 => b.poll(),
                _ => drop(b.p.run()),
            }
        }
        if !b.p.started.is_empty() {
            assert!(steps >= 5, "written, polled, loaded, polled");
            continue;
        }
        b.a.forget();
        b.p.resets += 1;
        b.settle();
        assert!(b.p.started.is_empty(), "after {steps} steps");
        assert!(b.allowed_apps().is_empty());
        assert_eq!(b.s.opening(), Opening::None);
        assert!(!b.write(), "nothing is written");
        // And it works again.
        b.open("DICE");
        b.allow(false);
        b.settle();
        assert_eq!(b.p.started.len(), 1);
    }
}

#[test]
fn a_factory_reset_drops_the_question_and_the_revokes() {
    let mut b = Bench::allowed();
    b.cmd(AppCmd::Revoke(id("DICE"))).unwrap();
    b.open("SNAKE");
    b.s.take_result();
    b.cmd(AppCmd::Cancel).unwrap();
    b.open("SNAKE");
    b.a.forget();
    b.p.resets += 1;
    // The command comes before the next poll.
    assert_eq!(
        b.cmd(AppCmd::Allow { delete_data: false }),
        Err(AppCmdErr::NotFound)
    );
    b.settle();
    assert!(b.allowed_apps().is_empty() && b.p.started.is_empty());
    assert_eq!(b.s.take_result(), None);
}

// ---- saved data ----

#[test]
fn sizes_and_deletions() {
    let mut b = Bench::allowed();
    b.p.saved.push((id("DICE"), Saved::Good(9)));
    assert_eq!(b.allowed_apps()[0].data_bytes, None);
    b.cmd(AppCmd::DataSize(id("DICE"))).unwrap();
    b.settle();
    assert_eq!(b.allowed_apps()[0].data_bytes, Some(9));
    b.cmd(AppCmd::DeleteData(id("DICE"))).unwrap();
    assert_eq!(
        b.cmd(AppCmd::DeleteData(id("DICE"))),
        Err(AppCmdErr::Busy),
        "one at a time"
    );
    b.settle();
    let done = |ok| Some(AppResult::DataDeleted { id: id("DICE"), ok });
    assert_eq!(b.s.take_result(), done(true));
    assert_eq!(b.allowed_apps()[0].data_bytes, None, "to be asked again");
    b.cmd(AppCmd::DataSize(id("DICE"))).unwrap();
    b.settle();
    assert_eq!(b.allowed_apps()[0].data_bytes, Some(0));

    b.cmd(AppCmd::DeleteData(id("DICE"))).unwrap();
    b.eject();
    b.settle();
    assert_eq!(b.s.take_result(), done(false), "also when the card goes");
    b.cmd(AppCmd::DeleteData(id("DICE"))).unwrap();
    assert_eq!(b.s.take_result(), done(false), "or is not there");
    let app = &b.allowed_apps()[0];
    assert_eq!((app.on_card, app.data_bytes), (false, None));
}

#[test]
fn a_size_nobody_wants_any_more_is_not_shown_for_another_app() {
    let mut b = Bench::allowed();
    b.p.saved.push((id("DICE"), Saved::Good(9)));
    b.cmd(AppCmd::DataSize(id("DICE"))).unwrap();
    b.cmd(AppCmd::DataSize(id("SNAKE"))).unwrap();
    b.settle();
    assert_eq!(b.allowed_apps()[0].data_bytes, None);
}

#[test]
fn a_busy_card_refuses() {
    let mut b = Bench::allowed();
    b.p.jobs.set_working(true);
    assert_eq!(b.cmd(AppCmd::DeleteData(id("DICE"))), Err(AppCmdErr::Busy));
    assert_eq!(b.cmd(AppCmd::DataSize(id("DICE"))), Err(AppCmdErr::Busy));
    b.open("DICE");
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::Busy));
}

/// How many turns the hashing of an app with this much code takes, from the turn it was read in.
fn hash_turns(b: &mut Bench) -> usize {
    let mut n = 0;
    while b.s.is_hashing() {
        assert_eq!(b.s.wait_ms(), Some(0), "nothing else wakes the UI task");
        assert!(matches!(b.s.opening(), Opening::Reading | Opening::Saving));
        b.poll();
        n += 1;
    }
    n
}

/// Dice with 100 KiB of code, read and not hashed yet.
fn long_dice() -> Bench {
    let mut b = Bench::listed();
    b.edit("DICE", &"-".repeat(100 * 1024));
    b.cmd(AppCmd::Open(id("DICE"))).unwrap();
    b.poll();
    assert!(b.p.run());
    b.poll();
    assert!(b.s.is_hashing());
    b
}

#[test]
fn an_app_is_hashed_in_pieces() {
    let mut b = long_dice();
    assert_eq!(hash_turns(&mut b), (100 * 1024) / HASH_PIECE + 1);
    b.settle();
    let print = b.ask().fingerprint;
    let files = b.p.files(id("DICE")).unwrap();
    let whole = Package::build(id("DICE"), files, Perms::FULLSCREEN).unwrap();
    assert_eq!(print[..], whole.hash()[..8]);
    b.allow(false);
    b.settle();
    assert_eq!(b.p.started.len(), 1);
}

#[test]
fn hashing_stops_when_the_opening_does() {
    let mut b = long_dice();
    b.poll();
    b.cmd(AppCmd::Cancel).unwrap();
    assert!(!b.s.is_hashing());
    b.settle();
    assert_eq!(b.s.opening(), Opening::None);
    // Another app instead.
    let mut b = long_dice();
    b.open("SNAKE");
    assert_eq!(b.ask().app.id.as_str(), "SNAKE");
    // The approvals are forgotten.
    let mut b = long_dice();
    b.a.forget();
    b.p.resets += 1;
    b.settle();
    assert_eq!(b.s.opening(), Opening::None);
    assert!(!b.s.is_hashing() && b.p.started.is_empty());
    // The card goes: everything that was read is in memory.
    let mut b = long_dice();
    b.eject();
    b.settle();
    assert_eq!(b.ask().app.id.as_str(), "DICE");
}

#[test]
fn a_start_waits_until_the_last_app_has_saved() {
    let mut b = Bench::allowed();
    b.p.busy = true;
    b.open("DICE");
    assert!(b.p.started.is_empty());
    assert_eq!(b.s.opening(), Opening::Reading);
    assert_ne!(b.p.ran.last(), Some(&"load"));
    b.p.busy = false;
    b.settle();
    assert_eq!(b.p.started.len(), 1);
    b.p.started.clear();
    // Or the owner does not want to wait.
    b.p.busy = true;
    b.open("DICE");
    b.cmd(AppCmd::Cancel).unwrap();
    b.p.busy = false;
    b.settle();
    assert_eq!(b.s.opening(), Opening::None);
    // Or there is no card any more.
    b.p.busy = true;
    b.open("DICE");
    b.eject();
    b.p.busy = false;
    b.settle();
    assert_eq!(b.s.opening(), Opening::Failed(OpenFail::CardStopped));
    assert!(b.p.started.is_empty());
}

fn dice_run(number: u32) -> AppRun {
    let id = id("DICE");
    AppRun { id, number }
}

#[test]
fn the_app_in_the_background_closes_only_when_another_is_about_to_start() {
    let mut b = Bench::allowed();
    // As the firmware does: kept, and so there.
    b.p.kept = Some(dice_run(3));
    b.p.busy = true;
    b.open("SNAKE");
    // Read and asked about, with the first one running.
    assert!(!b.s.wants_room(&b.p));
    b.allow(false);
    b.settle();
    assert!(b.s.wants_room(&b.p));
    assert_ne!(b.p.ran.last(), Some(&"load"), "no data before the end");
    // It has ended and still saves: nobody is to be closed, and nothing is loaded.
    b.p.kept = None;
    b.settle();
    assert!(!b.s.wants_room(&b.p) && b.p.started.is_empty());
    b.p.busy = false;
    b.settle();
    assert_eq!(b.p.started.len(), 1);
}

#[test]
fn an_app_that_is_not_opened_in_the_end_leaves_the_kept_one_alone() {
    let mut b = Bench::allowed();
    b.p.kept = Some(dice_run(3));
    b.p.busy = true;
    // The owner says no.
    b.open("SNAKE");
    b.cmd(AppCmd::Cancel).unwrap();
    b.settle();
    assert!(!b.s.wants_room(&b.p));
    // Or changes their mind while it waits.
    b.open("SNAKE");
    b.allow(false);
    b.settle();
    assert!(b.s.wants_room(&b.p));
    b.cmd(AppCmd::Cancel).unwrap();
    assert!(!b.s.wants_room(&b.p));
    b.settle();
    assert!(b.p.started.is_empty());
    assert_eq!(b.p.kept, Some(dice_run(3)));
}

#[test]
fn what_belongs_to_the_app_in_the_background_is_not_touched() {
    let mut b = Bench::allowed();
    b.p.saved.push((id("DICE"), Saved::Good(5)));
    b.p.kept = Some(dice_run(3));
    let ran = b.p.ran.len();
    // Other code on the card changes nothing about that.
    b.p.folders[1].2 = "-- 2".to_string();
    for c in [
        AppCmd::Open(id("DICE")),
        AppCmd::Revoke(id("DICE")),
        AppCmd::DeleteData(id("DICE")),
    ] {
        assert_eq!(b.cmd(c), Err(AppCmdErr::Busy), "{c:?}");
    }
    b.settle();
    assert_eq!(b.p.ran.len(), ran, "nothing was read or deleted");
    assert_eq!(b.allowed_apps().len(), 1);
    // Another app's can be.
    assert_eq!(b.cmd(AppCmd::DeleteData(id("SNAKE"))), Ok(()));
    b.settle();
    b.p.kept = None;
    assert_eq!(b.cmd(AppCmd::Revoke(id("DICE"))), Ok(()));
}

#[test]
fn show_and_close_are_for_one_run() {
    let mut b = Bench::allowed();
    for c in [AppCmd::Show(dice_run(3)), AppCmd::Close(dice_run(3))] {
        assert_eq!(b.cmd(c), Err(AppCmdErr::NotFound), "none runs");
    }
    b.p.kept = Some(dice_run(3));
    let other = AppRun {
        id: id("SNAKE"),
        number: 3,
    };
    for run in [dice_run(2), dice_run(4), other] {
        for c in [AppCmd::Show(run), AppCmd::Close(run)] {
            assert_eq!(b.cmd(c), Err(AppCmdErr::NotFound), "{c:?}");
        }
    }
    assert!(b.p.asked.is_empty());
    assert_eq!(b.cmd(AppCmd::Show(dice_run(3))), Ok(()));
    assert_eq!(b.cmd(AppCmd::Close(dice_run(3))), Ok(()));
    assert_eq!(b.p.asked, ["show", "close"]);
}

#[test]
fn an_app_stays_in_the_background_only_with_its_approval() {
    let mut b = Bench::allowed();
    assert!(!AppShelf::may_stay(id("DICE"), &b.a), "not for that");
    let mut x = b.a.iter().next().unwrap().clone();
    x.perms = Perms::BACKGROUND;
    b.a.put(x).unwrap();
    assert!(AppShelf::may_stay(id("DICE"), &b.a));
    assert!(!AppShelf::may_stay(id("SNAKE"), &b.a));
    b.a.forget();
    assert!(!AppShelf::may_stay(id("DICE"), &b.a));
}
