//! The apps of the card in the simulator: scripted folders behind the real state machine of
//! `em_appkit::shelf::Shelf` and the real approvals, so that the screens and the tests meet the same
//! rules as the firmware's. Only the card, the flash and the clock are made up.

use std::collections::VecDeque;
use std::string::String;
use std::vec::Vec;

use em_appkit::approval::{Approvals, Check, Written};
use em_appkit::package::{FileBuf, Package};
use em_appkit::shelf::{OldData, ReadApp, ReadFail, Shelf, ShelfIn, ShelfOut, ShelfState};

use crate::model::*;
use crate::sim::FakeNode;

/// A folder of `APPS` on the scripted card.
#[derive(Clone, Debug)]
pub enum Folder {
    /// The files of the folder.
    Files(Vec<FileBuf>),
    /// A folder that cannot be an app, for the reason given.
    Broken(Broken),
}

/// What the fake node does with apps.
pub struct SimShelf {
    /// The folders, by id.
    pub folders: Vec<(AppId, Folder)>,
    /// The state of the card as the list reports it.
    pub state: CardState,
    /// What the user has allowed.
    pub approvals: Approvals,
    /// The real state machine.
    pub shelf: Shelf,
    /// Bytes each app has saved.
    pub saved: Vec<(AppId, u32)>,
    /// Apps whose size the UI has asked for.
    pub sized: Vec<AppId>,
    /// Does not answer the card, the flash or the deleting until [`SimShelf::release`].
    pub hold: bool,
    /// The card fails a read with this.
    pub read_error: Option<ReadFail>,
    /// The flash fails every write.
    pub fail_save: bool,
    /// The card fails every deletion.
    pub fail_delete: bool,
    /// Answers every command with [`AppCmdErr::Busy`].
    pub busy: bool,
    /// Says this about the opening, whatever the state machine says (for the pages about a failure).
    pub forced: Option<Opening>,
    /// Apps started, oldest first.
    pub started: Vec<(AppId, Perms)>,
    /// The last one of them, until [`SimShelf::take_start`].
    start: Option<(Package, Perms)>,
    /// Commands received, oldest first (also those that were refused).
    pub cmds: Vec<AppCmd>,
    /// Outcomes waiting for the UI.
    pub results: VecDeque<AppResult>,
    /// Moves with everything the UI may read.
    pub rev: u32,
    served_perms: Perms,
    pending: Option<ShelfOut>,
    /// The app that runs in the background.
    kept: Option<AppRun>,
    /// That one is to end.
    closing: bool,
    /// [`AppCmd::Show`] and [`AppCmd::Close`] for it, oldest first, until [`SimShelf::take_asked`].
    asked: VecDeque<AppCmd>,
}

fn text<const N: usize>(s: &str) -> heapless::String<N> {
    let mut n = heapless::String::new();
    for c in s.chars() {
        if n.push(c).is_err() {
            break;
        }
    }
    n
}

/// The id `s`.
///
/// # Panics
///
/// When `s` is no id.
pub fn app_id(s: &str) -> AppId {
    AppId::new(s.as_bytes()).expect("an app id")
}

/// The files of a small app: `APP.CFG` with these values and a `MAIN.LUA` that says `main`.
pub fn app_files(id: &str, name: &str, version: &str, perms: &str, main: &str) -> Vec<FileBuf> {
    // The permissions of `api=2` need it; the others keep what the apps of the card have.
    let new = ["background", "sound", "location"];
    let api = if new.iter().any(|p| perms.contains(p)) {
        2
    } else {
        1
    };
    let mut cfg = std::format!("api={api}\nid={id}\nname={name}\nversion={version}\n");
    if !perms.is_empty() {
        cfg.push_str(&std::format!("permissions={perms}\n"));
    }
    let file = |name: &str, data: &str| FileBuf {
        name: text(name),
        data: data.as_bytes().to_vec(),
    };
    std::vec![file("APP.CFG", &cfg), file("MAIN.LUA", main)]
}

impl Default for SimShelf {
    fn default() -> Self {
        Self::new()
    }
}

impl SimShelf {
    /// A card that is ready and has no apps; the firmware serves the whole screen only.
    pub fn new() -> Self {
        Self {
            folders: Vec::new(),
            state: CardState::Ready { more: false },
            approvals: Approvals::new(),
            shelf: Shelf::serving(Perms::FULLSCREEN),
            saved: Vec::new(),
            sized: Vec::new(),
            hold: false,
            read_error: None,
            fail_save: false,
            fail_delete: false,
            busy: false,
            forced: None,
            started: Vec::new(),
            start: None,
            cmds: Vec::new(),
            results: VecDeque::new(),
            rev: 1,
            served_perms: Perms::FULLSCREEN,
            pending: None,
            kept: None,
            closing: false,
            asked: VecDeque::new(),
        }
    }

    /// Says which app runs in the background now. When none does any more, the app that waited for its
    /// end starts.
    pub fn set_kept(&mut self, run: Option<AppRun>) {
        self.kept = run;
        self.closing = false;
        self.asked.clear();
        self.rev += 1;
        self.settle();
    }

    /// The app in the background is to end, and cannot come back.
    pub fn kept_closes(&mut self) {
        self.closing = self.kept.is_some();
        self.asked.retain(|c| !matches!(c, AppCmd::Show(_)));
    }

    /// Whether another app is about to start and waits for the end of the one in the background.
    pub fn wants_slot(&self) -> bool {
        self.kept.is_some() && matches!(self.pending, Some(ShelfOut::Start(..)))
    }

    /// What the user wants of the app in the background, once.
    pub fn take_asked(&mut self) -> Option<AppCmd> {
        self.asked.pop_front()
    }

    /// Serves these permissions from now on.
    pub fn serve(&mut self, served: Perms) {
        self.shelf = Shelf::serving(served);
        self.served_perms = served;
        self.rev += 1;
    }

    /// Adds (or replaces) an app folder `id`.
    pub fn add(&mut self, id: &str, name: &str, version: &str, perms: &str, main: &str) {
        let files = app_files(id, name, version, perms, main);
        self.put(app_id(id), Folder::Files(files));
    }

    /// Adds a folder that is broken for this reason.
    pub fn add_broken(&mut self, id: &str, why: Broken) {
        self.put(app_id(id), Folder::Broken(why));
    }

    /// Adds (or replaces) the folder of the app `id`.
    pub fn put(&mut self, id: AppId, f: Folder) {
        self.folders.retain(|(i, _)| *i != id);
        self.folders.push((id, f));
        self.rev += 1;
    }

    /// A factory reset of the approvals. The shelf notices at its next step.
    pub fn forget(&mut self) {
        self.approvals.forget();
        self.rev += 1;
    }

    /// Takes a folder away, as a card change does.
    pub fn remove(&mut self, id: &str) {
        let id = app_id(id);
        self.folders.retain(|(i, _)| *i != id);
        self.rev += 1;
    }

    /// Sets the state of the card.
    pub fn set_state(&mut self, s: CardState) {
        self.state = s;
        self.rev += 1;
    }

    /// Sets what an app has saved.
    pub fn save_bytes(&mut self, id: &str, bytes: u32) {
        let id = app_id(id);
        self.saved.retain(|(i, _)| *i != id);
        self.saved.push((id, bytes));
        self.rev += 1;
    }

    /// Allows the app as its folder is now, as a user would, without any page.
    ///
    /// # Panics
    ///
    /// When the folder is not an app that can open, or the list is full.
    pub fn allow(&mut self, id: &str) {
        let id = app_id(id);
        let pkg = self.package(id).expect("an app that opens");
        let cfg = pkg.cfg();
        let a = em_appkit::approval::Approval {
            id,
            name: cfg.name.clone(),
            version: cfg.version.clone(),
            perms: cfg.perms,
            hash: *pkg.hash(),
        };
        self.approvals.put(a).expect("room in the list");
        while let Some(w) = self.approvals.take_write() {
            self.approvals.written(Written {
                slot: w.slot,
                revision: w.revision,
                ok: true,
            });
        }
        self.rev += 1;
    }

    pub(crate) fn package(&self, id: AppId) -> Result<Package, Broken> {
        match self.folders.iter().find(|(i, _)| *i == id) {
            Some((_, Folder::Files(f))) => Package::build(id, f.clone(), self.served_perms),
            Some((_, Folder::Broken(b))) => Err(*b),
            None => Err(Broken::NoCfg),
        }
    }

    /// The app that is to run now, once, with what the owner allowed.
    pub fn take_start(&mut self) -> Option<(Package, Perms)> {
        self.start.take()
    }

    /// Answers what was held back.
    pub fn release(&mut self) {
        let was = core::mem::replace(&mut self.hold, false);
        self.settle();
        self.hold = was;
    }

    fn drive(&mut self, i: ShelfIn) {
        self.step(i);
        self.settle();
    }

    fn settle(&mut self) {
        while !self.hold && !self.wants_slot() {
            let Some(out) = self.pending.take() else {
                break;
            };
            match out {
                ShelfOut::Read { id, ticket } => {
                    let result = self.read(id);
                    self.step(ShelfIn::Read { ticket, result });
                }
                ShelfOut::Save { .. } => {
                    let Some(w) = self.approvals.take_write() else {
                        break;
                    };
                    let ok = !self.fail_save;
                    let done = Written {
                        slot: w.slot,
                        revision: w.revision,
                        ok,
                    };
                    self.step(ShelfIn::Saved(done));
                }
                ShelfOut::DeleteData(id) => {
                    let ok = !self.fail_delete;
                    if ok {
                        self.saved.retain(|(i, _)| *i != id);
                    }
                    self.step(ShelfIn::Deleted(ok));
                }
                ShelfOut::Start(pkg, perms, old) => {
                    let id = pkg.cfg().id;
                    if let OldData::NoneExpected { ticket } = old {
                        // Look before the app runs: the card may be another one by now.
                        let found = self.saved.iter().any(|(i, _)| *i == id);
                        self.step(ShelfIn::DataChecked { id, ticket, found });
                        if found {
                            continue;
                        }
                    }
                    self.started.push((id, perms));
                    self.start = Some((pkg, perms));
                    break;
                }
                ShelfOut::Nothing => break,
            }
        }
    }

    fn step(&mut self, i: ShelfIn) {
        let out = self.shelf.step(i, &mut self.approvals);
        self.rev += 1;
        if !matches!(out, ShelfOut::Nothing) {
            self.pending = Some(out);
        }
    }

    fn read(&self, id: AppId) -> Result<ReadApp, ReadFail> {
        if let Some(e) = self.read_error {
            return Err(e);
        }
        match self.folders.iter().find(|(i, _)| *i == id) {
            Some((_, Folder::Files(files))) => Ok(ReadApp {
                files: files.clone(),
                saved_data: self.saved.iter().find(|(i, _)| *i == id).map(|s| s.1),
            }),
            Some((_, Folder::Broken(b))) => Err(ReadFail::Broken(*b)),
            None => Err(ReadFail::CardStopped),
        }
    }

    /// The time for the state machine's write limit, in milliseconds.
    pub fn tick(&mut self, now_ms: u64) {
        self.drive(ShelfIn::Tick(now_ms));
    }

    // ---- what the node says ----------------------------------------------------------------------

    /// [`UiNode::card_apps`].
    pub fn card_apps(&self) -> (u32, CardState) {
        let state = match self.state {
            CardState::Ready { more } => CardState::Ready {
                more: more || self.folders.len() > CARD_APPS_MAX,
            },
            s => s,
        };
        (self.rev, state)
    }

    /// [`UiNode::for_each_card_app`]: by name, as the firmware gives them.
    pub fn card_list(&self) -> Vec<CardApp> {
        let mut v: Vec<CardApp> = self
            .folders
            .iter()
            .map(|(id, _)| match self.package(*id) {
                Ok(p) => CardApp {
                    id: text(id.as_str()),
                    name: p.cfg().name.clone(),
                    version: p.cfg().version.clone(),
                    state: match self.approvals.check(&p) {
                        Check::Allowed(_) => CardAppState::Allowed,
                        Check::New => CardAppState::New,
                        Check::Changed { .. } => CardAppState::Changed,
                    },
                },
                Err(b) => CardApp {
                    id: text(id.as_str()),
                    name: heapless::String::new(),
                    version: heapless::String::new(),
                    state: CardAppState::Broken(b),
                },
            })
            .collect();
        v.sort_by(|a, b| {
            let key = |c: &CardApp| {
                String::from(if c.name.is_empty() {
                    c.id.as_str()
                } else {
                    c.name.as_str()
                })
                .to_lowercase()
            };
            key(a).cmp(&key(b))
        });
        v.truncate(CARD_APPS_MAX);
        v
    }

    /// [`UiNode::for_each_allowed_app`].
    pub fn allowed_list(&self) -> Vec<AllowedApp> {
        self.approvals
            .iter()
            .map(|a| {
                let mut fingerprint = [0u8; 8];
                fingerprint.copy_from_slice(&a.hash[..8]);
                AllowedApp {
                    id: text(a.id.as_str()),
                    name: a.name.clone(),
                    version: a.version.clone(),
                    perms: a.perms,
                    fingerprint,
                    on_card: self.folders.iter().any(|(i, _)| *i == a.id),
                    data_bytes: self.sized.contains(&a.id).then(|| {
                        self.saved
                            .iter()
                            .find(|(i, _)| *i == a.id)
                            .map_or(0, |s| s.1)
                    }),
                }
            })
            .collect()
    }

    /// [`UiNode::opening`].
    pub fn opening(&self) -> Opening {
        if let Some(o) = &self.forced {
            return o.clone();
        }
        match self.shelf.state() {
            ShelfState::None => Opening::None,
            ShelfState::Reading(_) => Opening::Reading,
            ShelfState::Ask {
                package,
                check,
                saved_data,
            } => {
                let cfg = package.cfg();
                let (state, before) = match check {
                    Check::Changed { version, perms } => {
                        (CardAppState::Changed, Some((version.clone(), *perms)))
                    }
                    _ => (CardAppState::New, None),
                };
                let mut fingerprint = [0u8; 8];
                fingerprint.copy_from_slice(&package.hash()[..8]);
                Opening::Ask(AskInfo {
                    app: CardApp {
                        id: text(cfg.id.as_str()),
                        name: cfg.name.clone(),
                        version: cfg.version.clone(),
                        state,
                    },
                    perms: cfg.perms,
                    fingerprint,
                    before,
                    saved_data,
                })
            }
            ShelfState::Saving(_) => Opening::Saving,
            ShelfState::Failed(_, why) => Opening::Failed(why),
        }
    }

    /// [`UiNode::app_cmd`].
    pub fn cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr> {
        self.cmds.push(c);
        if self.busy {
            return Err(AppCmdErr::Busy);
        }
        let kept = self.kept.map(|k| k.id);
        match c {
            AppCmd::Open(id) | AppCmd::Revoke(id) | AppCmd::DeleteData(id) if kept == Some(id) => {
                return Err(AppCmdErr::Busy);
            }
            AppCmd::Show(run) | AppCmd::Close(run) => {
                if self.kept != Some(run) || (self.closing && matches!(c, AppCmd::Show(_))) {
                    return Err(AppCmdErr::NotFound);
                }
                self.asked.push_back(c);
            }
            AppCmd::Rescan => self.rev += 1,
            AppCmd::Open(id) => {
                if !self.folders.iter().any(|(i, _)| *i == id) {
                    return Err(AppCmdErr::NotFound);
                }
                self.drive(ShelfIn::Open(id));
            }
            AppCmd::Allow { delete_data } => {
                if !matches!(self.shelf.state(), ShelfState::Ask { .. }) {
                    return Err(AppCmdErr::NotFound);
                }
                self.drive(ShelfIn::Allow { delete_data });
            }
            AppCmd::Cancel => self.drive(ShelfIn::Cancel),
            AppCmd::Revoke(id) => {
                let slot = self.approvals.remove(&id).ok_or(AppCmdErr::NotFound)?;
                let w = self.approvals.take_write().ok_or(AppCmdErr::NotFound)?;
                debug_assert_eq!(w.slot, slot);
                let done = Written {
                    slot: w.slot,
                    revision: w.revision,
                    ok: !self.fail_save,
                };
                self.approvals.written(done);
                self.results
                    .push_back(AppResult::Revoked { id, write: done });
                self.rev += 1;
            }
            AppCmd::DeleteData(id) => {
                let ok = !self.fail_delete;
                if ok {
                    self.saved.retain(|(i, _)| *i != id);
                }
                self.results.push_back(AppResult::DataDeleted { id, ok });
                self.rev += 1;
            }
            AppCmd::DataSize(id) => {
                if !self.sized.contains(&id) {
                    self.sized.push(id);
                }
                self.rev += 1;
            }
        }
        Ok(())
    }
}

/// A node with a card that holds a few apps, for the pages and the tests: Snake is new, Chat Helper
/// asks for more than the screen, Dice is allowed. The firmware serves all permissions.
pub fn sample_node() -> FakeNode {
    let mut n = FakeNode::sample();
    n.shelf_on = true;
    n.shelf.serve(
        Perms::FULLSCREEN
            .with(Perms::CONTACTS)
            .with(Perms::CHANNELS)
            .with(Perms::MSG_READ)
            .with(Perms::MSG_SEND),
    );
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen", "-- game");
    n.shelf.add(
        "CHAT",
        "Chat Helper",
        "0.3",
        "contacts,messages.read,messages.send",
        "-- chat",
    );
    n.shelf.add("DICE", "Dice", "2.0", "", "-- dice");
    n.shelf.allow("DICE");
    n
}

/// Moves the focus of the Apps list to the card app `id`.
///
/// # Panics
///
/// When there is no such row.
pub fn focus_app(ui: &mut crate::app::Ui, n: &mut FakeNode, id: &str, now: u32) {
    use crate::screens::apps::RowKey;
    let want = RowKey::Card(text(id));
    for dy in [1, -1] {
        for _ in 0..80 {
            if ui.apps.key(ui.apps.sel).as_ref() == Some(&want) {
                return;
            }
            let was = ui.apps.sel;
            crate::sim::ball(ui, n, 0, dy, now);
            if ui.apps.sel == was {
                break;
            }
        }
    }
    if ui.apps.key(ui.apps.sel).as_ref() == Some(&want) {
        return;
    }
    panic!("no row for {id}");
}

/// A UI on the Apps list, past the splash and the card's first read.
pub fn on_apps(n: &mut FakeNode, now: u32) -> crate::app::Ui {
    let mut ui = crate::sim::booted(n);
    crate::sim::key(&mut ui, n, b'a', now);
    ui
}

/// Every screen of the apps of the card as a picture (RGB565), built by driving the UI like a user
/// would. The names start with `shelf-`.
pub fn captures() -> Vec<(&'static str, Vec<u8>)> {
    use crate::app::app_page::{AppEnd, EndCause};
    use crate::sim::{ball, key};
    let mut out: Vec<(&'static str, Vec<u8>)> = Vec::new();
    let render_full = crate::sim::render_full;
    let t = 2000;
    let enter = 13;

    // The list: top, with every state of a row.
    let mut n = sample_node();
    n.shelf.add("PLAIN", "Plain", "1", "", "");
    n.shelf.allow("PLAIN");
    n.shelf.add("PLAIN2", "Plain", "2", "", "");
    n.shelf.add_broken("OLDONE", Broken::NoMain);
    n.shelf
        .add("LONG", "Weather Station Dash Pro", "3.4", "fullscreen", "");
    let mut ui = on_apps(&mut n, t);
    out.push(("shelf-list", render_full(&ui)));
    for _ in 0..8 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("shelf-list-scrolled", render_full(&ui)));

    // Changed apps and the sheets that explain.
    let mut n = sample_node();
    n.shelf.allow("SNAKE");
    n.shelf.add("SNAKE", "Snake", "1.3", "fullscreen", "-- new");
    for (id, b) in [
        ("BADCFG", Broken::BadCfg),
        ("MANY", Broken::TooManyFiles),
        ("MEMORY", Broken::CodeOverMemory),
        ("BIGCODE", Broken::TooBigCode),
        ("BIGMEM", Broken::TooBigMemory),
        ("NEWER", Broken::NeedsNewer),
        ("NOCFG", Broken::NoCfg),
        ("NOMAIN", Broken::NoMain),
        ("MISMATCH", Broken::IdMismatch),
    ] {
        n.shelf.add_broken(id, b);
    }
    let mut ui = on_apps(&mut n, t);
    for _ in 0..10 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("shelf-list-broken", render_full(&ui)));
    for (name, id) in [
        ("shelf-explain-toomany", "MANY"),
        ("shelf-explain-codemem", "MEMORY"),
        ("shelf-explain-newer", "NEWER"),
    ] {
        let mut u = on_apps(&mut n, t);
        focus_app(&mut u, &mut n, id, t);
        key(&mut u, &mut n, enter, t);
        out.push((name, render_full(&u)));
    }

    // The states of the card.
    for (name, state) in [
        ("shelf-state-reading", CardState::Reading),
        ("shelf-state-nocard", CardState::NoCard),
        ("shelf-state-unreadable", CardState::Unreadable),
    ] {
        let mut n = sample_node();
        n.shelf.set_state(state);
        out.push((name, render_full(&on_apps(&mut n, t))));
    }
    let mut n = sample_node();
    n.shelf.folders.clear();
    out.push(("shelf-state-empty", render_full(&on_apps(&mut n, t))));
    let mut n = sample_node();
    for i in 0..32 {
        n.shelf.add_broken(&std::format!("B{i:02}"), Broken::BadCfg);
    }
    n.shelf.set_state(CardState::Ready { more: true });
    let mut ui = on_apps(&mut n, t);
    for _ in 0..40 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("shelf-state-more", render_full(&ui)));

    // WiFi on.
    let mut n = sample_node();
    n.update = Some(crate::update::UpdateView::idle("0.9.2"));
    n.set_update(|v| {
        v.wifi = crate::update::WifiView::Station {
            ip: [192, 168, 1, 50],
        }
    });
    let mut ui = on_apps(&mut n, t);
    out.push(("shelf-wifi-list", render_full(&ui)));
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-wifi-sheet", render_full(&ui)));

    // Checking, the two pages, the locked look, and a changed app.
    let mut n = sample_node();
    n.shelf.hold = true;
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-checking", render_full(&ui)));
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-new-1", render_full(&ui)));
    ball(&mut ui, &mut n, 1, 0, t + 10);
    key(&mut ui, &mut n, enter, t + 20);
    ui.tick(&mut n, t + 200);
    out.push(("shelf-ask-new-2-locked", render_full(&ui)));
    ui.tick(&mut n, t + 3000);
    out.push(("shelf-ask-new-2", render_full(&ui)));

    let mut n = sample_node();
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "CHAT", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-five-perms", render_full(&ui)));
    ball(&mut ui, &mut n, 1, 0, t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-five-perms-more", render_full(&ui)));

    // An app that asks for all eight permissions: the first page as far as it scrolls, the second
    // page, and Details of the same app once it is allowed.
    let eight =
        "fullscreen,contacts,channels,messages.read,messages.send,background,sound,location";
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf.add("EIGHT", "Everything", "1.0", eight, "-- all");
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "EIGHT", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-eight-perms", render_full(&ui)));
    ball(&mut ui, &mut n, 1, 0, t);
    for name in ["shelf-ask-eight-perms-more", "shelf-ask-eight-perms-more2"] {
        key(&mut ui, &mut n, enter, t);
        out.push((name, render_full(&ui)));
    }
    key(&mut ui, &mut n, enter, t);
    ui.tick(&mut n, t + 3000);
    out.push(("shelf-ask-eight-perms-warn", render_full(&ui)));
    if let crate::screens::card_apps::Page::Ask(a) = &mut ui.apps.card.page {
        a.scroll(200, t);
    }
    out.push(("shelf-ask-eight-perms-warn-scrolled", render_full(&ui)));
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf.add("EIGHT", "Everything", "1.0", eight, "-- all");
    n.shelf.allow("EIGHT");
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "EIGHT", t);
    key(&mut ui, &mut n, b'd', t);
    ui.sync(&mut n, t);
    out.push(("shelf-details-eight-perms", render_full(&ui)));
    for _ in 0..12 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("shelf-details-eight-perms-scrolled", render_full(&ui)));

    let mut n = sample_node();
    n.shelf.add("SNAKE", "Snake", "1.2", "", "-- first");
    n.shelf.allow("SNAKE");
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen,contacts", "-- changed");
    n.shelf.save_bytes("SNAKE", 12_288);
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-changed-same-version", render_full(&ui)));
    let mut n = sample_node();
    n.shelf
        .add("SNAKE", "Snake", "1.1", "fullscreen", "-- first");
    n.shelf.allow("SNAKE");
    n.shelf.add(
        "SNAKE",
        "Snake",
        "1.2",
        "fullscreen,messages.read",
        "-- changed",
    );
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-changed-new-perm", render_full(&ui)));
    let mut n = sample_node();
    n.shelf
        .add("SNAKE", "Snake", "1.1", "fullscreen", "-- first");
    n.shelf.allow("SNAKE");
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen", "-- changed");
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-changed-same-perms", render_full(&ui)));

    let mut n = sample_node();
    n.shelf
        .add("SNAKE", "Snake", "1.1", "fullscreen,contacts", "-- first");
    n.shelf.allow("SNAKE");
    n.shelf.add(
        "SNAKE",
        "Snake",
        "1.2",
        "fullscreen,contacts,channels,messages.read,messages.send",
        "-- changed",
    );
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    ball(&mut ui, &mut n, 1, 0, t);
    out.push(("shelf-ask-changed-adds-messages", render_full(&ui)));
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-ask-changed-adds-messages-more", render_full(&ui)));

    // Older saved data: the question, and the page after it.
    let mut n = sample_node();
    n.shelf.save_bytes("SNAKE", 12_288);
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    ball(&mut ui, &mut n, 1, 0, t + 10);
    key(&mut ui, &mut n, enter, t + 20);
    ui.tick(&mut n, t + 3000);
    out.push(("shelf-ask-saved-data", render_full(&ui)));
    key(&mut ui, &mut n, enter, t + 4000);
    ui.tick(&mut n, t + 7000);
    out.push(("shelf-ask-saved-data-warn", render_full(&ui)));

    // Saved data turned up after Allow: the pages again, with the question.
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    ball(&mut ui, &mut n, 1, 0, t + 10);
    key(&mut ui, &mut n, enter, t + 20);
    ball(&mut ui, &mut n, 1, 0, t + 3000);
    n.shelf.save_bytes("SNAKE", 12_288);
    key(&mut ui, &mut n, enter, t + 4000);
    ui.tick(&mut n, t + 4100);
    out.push(("shelf-ask-data-turned-up", render_full(&ui)));

    // The page about an app that did not open, the full list sheet, and an app that ended.
    let mut n = sample_node();
    n.shelf.forced = Some(Opening::Failed(OpenFail::CardStopped));
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-notopened", render_full(&ui)));
    let mut n = sample_node();
    n.shelf.forced = Some(Opening::Failed(OpenFail::ListFull));
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-list-full", render_full(&ui)));
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, t);
    ui.app_started("Snake", shown("SNAKE", Perms::FULLSCREEN), t);
    out.push(("shelf-opening", render_full(&ui)));
    for (name, c) in [
        ("shelf-ended-toolong", EndCause::TooLong),
        ("shelf-ended-wifi", EndCause::WifiOn),
    ] {
        let mut n = sample_node();
        let mut ui = on_apps(&mut n, t);
        ui.app_started("Snake", shown("SNAKE", Perms::NONE), t);
        ui.app_ended(app_run("SNAKE"), AppEnd::Cause(c), t);
        out.push((name, render_full(&ui)));
    }

    // Details, Allowed apps, and the confirmations.
    let mut n = sample_node();
    n.shelf.save_bytes("DICE", 12_288);
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "DICE", t);
    key(&mut ui, &mut n, b'd', t);
    ui.sync(&mut n, t);
    out.push(("shelf-details-allowed", render_full(&ui)));
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-stop-sheet", render_full(&ui)));
    key(&mut ui, &mut n, 8, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-delete-sheet", render_full(&ui)));
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "CHAT", t);
    key(&mut ui, &mut n, b'd', t);
    out.push(("shelf-details-new", render_full(&ui)));
    let mut n = sample_node();
    n.shelf.add(
        "SNAKE",
        "Snake",
        "1.1",
        "fullscreen,contacts,messages.read",
        "-- first",
    );
    n.shelf.allow("SNAKE");
    n.shelf
        .add("SNAKE", "Snake", "1.2", "fullscreen", "-- changed");
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "SNAKE", t);
    key(&mut ui, &mut n, b'd', t);
    for _ in 0..3 {
        ball(&mut ui, &mut n, 0, 1, t);
    }
    out.push(("shelf-details-changed", render_full(&ui)));
    let mut n = sample_node();
    n.shelf.allow("SNAKE");
    n.shelf.remove("SNAKE");
    let mut ui = on_apps(&mut n, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-allowed", render_full(&ui)));
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, enter, t);
    out.push(("shelf-details-not-on-card", render_full(&ui)));
    let mut n = sample_node();
    n.shelf.allow("SNAKE");
    let mut ui = on_apps(&mut n, t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, enter, t);
    n.shelf.approvals.forget();
    n.shelf.rev += 1;
    ui.sync(&mut n, t + 10);
    out.push(("shelf-allowed-empty", render_full(&ui)));
    let mut n = sample_node();
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "DICE", t);
    key(&mut ui, &mut n, b'd', t);
    ball(&mut ui, &mut n, 0, 1, t);
    key(&mut ui, &mut n, enter, t);
    ball(&mut ui, &mut n, 0, -1, t);
    key(&mut ui, &mut n, enter, t);
    ui.tick(&mut n, t + 100);
    out.push(("shelf-toast-revoked", render_full(&ui)));
    back_captures(&mut out);
    out
}

/// A run of the app `id` of [`back_node`].
pub fn app_run(id: &str) -> AppRun {
    AppRun {
        id: app_id(id),
        number: 7,
    }
}

/// How the UI gets the first run of an app with these permissions.
pub(crate) fn shown(id: &str, perms: Perms) -> crate::app::app_page::Shown {
    crate::app::app_page::Shown::new(app_run(id), perms)
}

/// A node whose card has the app TRACK, "Tracker", which may run in the background, and Dice, both
/// allowed.
pub fn back_node() -> FakeNode {
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf
        .add("TRACK", "Tracker", "1.0", "background,location", "-- t");
    n.shelf.allow("TRACK");
    n
}

/// The user has left Tracker at `now` and is on the Apps list.
pub fn left_app(n: &mut FakeNode, now: u32) -> crate::app::Ui {
    let mut ui = on_apps(n, now);
    let perms = Perms::BACKGROUND.with(Perms::LOCATION);
    ui.app_started("Tracker", shown("TRACK", perms), now);
    n.shelf.set_kept(Some(app_run("TRACK")));
    ui.app_left(now);
    ui.sync(n, now);
    ui.seen_after_app(now);
    ui
}

/// The pictures of an app that may run in the background: held, left, found again, and closed.
fn back_captures(out: &mut Vec<(&'static str, Vec<u8>)>) {
    use crate::app::app_page::{AppEnd, EndCause, Shown};
    use crate::sim::{ball, key, render_full};
    let (t, later, enter) = (2000, 8000, 13);
    let perms = Perms::BACKGROUND.with(Perms::FULLSCREEN);

    // In front: the notice, and the trackball held, with the permission and without.
    let mut n = back_node();
    let mut ui = on_apps(&mut n, t);
    ui.app_started("Tracker", shown("TRACK", perms), t);
    out.push(("shelf-back-opening", render_full(&ui)));
    ui.app_held(true, later);
    out.push(("shelf-back-hold-leaves", render_full(&ui)));
    ui.app_started("Weather Station Dash Pro", Shown::plain(), t);
    ui.app_held(true, later);
    out.push(("shelf-back-hold-closes", render_full(&ui)));

    // Left: the toast, the list, the details and Home.
    let mut ui = left_app(&mut n, t);
    out.push(("shelf-back-left", render_full(&ui)));
    ui.tick(&mut n, later);
    out.push(("shelf-back-list", render_full(&ui)));
    key(&mut ui, &mut n, b'd', later);
    ui.sync(&mut n, later);
    out.push(("shelf-back-details", render_full(&ui)));
    ball(&mut ui, &mut n, 0, 1, later);
    for _ in 0..12 {
        ball(&mut ui, &mut n, 0, 1, later);
    }
    out.push(("shelf-back-details-end", render_full(&ui)));
    key(&mut ui, &mut n, 8, later);
    key(&mut ui, &mut n, 8, later);
    out.push(("shelf-back-home", render_full(&ui)));

    // Another app.
    let mut ui = left_app(&mut n, t);
    ui.tick(&mut n, later);
    focus_app(&mut ui, &mut n, "DICE", later);
    key(&mut ui, &mut n, enter, later);
    out.push(("shelf-back-replace", render_full(&ui)));

    // The card is out.
    let mut m = back_node();
    let mut ui = left_app(&mut m, t);
    m.shelf.set_state(CardState::NoCard);
    ui.sync(&mut m, later);
    out.push(("shelf-back-no-card", render_full(&ui)));

    // Back in front.
    let mut ui = on_apps(&mut n, t);
    ui.app_started("Tracker", shown("TRACK", perms), t);
    ui.app_left(t);
    ui.app_returned(app_run("TRACK"), later);
    out.push(("shelf-back-returning", render_full(&ui)));

    // A node name of 20 characters beside the mark.
    let mut m = back_node();
    m.status.name = "Weather Station West".try_into().unwrap_or_default();
    m.touch_status();
    let mut ui = left_app(&mut m, t);
    ui.tick(&mut m, later);
    out.push(("shelf-back-long-node-name", render_full(&ui)));

    // The app's own page, with the box that leaves it. Bksp leaves it too.
    ui.app_returned(app_run("TRACK"), later);
    let mut pic = render_full(&ui);
    let mut page = crate::screens::appui::AppUi::new("Weather Station Dash Pro", false);
    page.set_leaves(true);
    {
        use em_appkit::value::{Value, Writer};
        let mut room = [0; 128];
        let mut w = Writer::new(&mut room);
        // Page 1 without a `back`, and one label on it.
        for v in [
            Value::Array(3),
            Value::Int(1),
            Value::Bool(false),
            Value::Array(1),
            Value::Map(2),
        ] {
            w.value(v).expect("room for a page");
        }
        for (key, text) in [("kind", "label"), ("text", "Recording your way.")] {
            w.key(key.as_bytes()).expect("room");
            w.value(Value::Str(text.as_bytes())).expect("room");
        }
        page.set_page(w.written()).expect("a page");
    }
    let mut c = crate::canvas::Canvas::new(crate::geom::Rect::SCREEN, &mut pic);
    page.paint(&mut crate::paint::Paint::Draw(&mut c));
    out.push(("shelf-back-app-bar", pic));

    // Over, for each kind of reason, and the row that says why.
    for (name, end) in [
        ("shelf-back-closed", AppEnd::User),
        ("shelf-back-error", AppEnd::Error("not shown")),
        ("shelf-back-toolong", AppEnd::Cause(EndCause::TooLong)),
        ("shelf-back-wifi", AppEnd::Cause(EndCause::WifiOn)),
    ] {
        let mut ui = left_app(&mut n, t);
        ui.tick(&mut n, later);
        ui.app_ended(app_run("TRACK"), end, later);
        out.push((name, render_full(&ui)));
        if end == AppEnd::Cause(EndCause::TooLong) {
            ui.tick(&mut n, later + 9000);
            out.push(("shelf-back-trace", render_full(&ui)));
        }
    }

    // The last page of the approval with all lines it can have: the warnings do not fit.
    let mut n = sample_node();
    n.shelf.serve(Perms::ALL);
    n.shelf.add(
        "TRACK",
        "Weather Station Dash Pro",
        "1.0",
        "background",
        "-- t",
    );
    n.shelf.save_bytes("TRACK", 4096);
    let mut ui = on_apps(&mut n, t);
    focus_app(&mut ui, &mut n, "TRACK", t);
    key(&mut ui, &mut n, enter, t);
    ball(&mut ui, &mut n, 1, 0, t);
    key(&mut ui, &mut n, enter, t);
    ui.tick(&mut n, t + 3000);
    key(&mut ui, &mut n, enter, t + 3000);
    ui.tick(&mut n, t + 6000);
    out.push(("shelf-back-ask", render_full(&ui)));
    ball(&mut ui, &mut n, 1, 0, t + 6000);
    key(&mut ui, &mut n, enter, t + 7000);
    ui.tick(&mut n, t + 10_000);
    out.push(("shelf-back-ask-more", render_full(&ui)));
}
