//! The apps on the card for the T-Deck's UI: [`crate::pure::app_shelf`] with the storage task
//! ([`super::app_card`]), the approvals in the internal flash, and the WiFi.
//!
//! # The approvals
//!
//! Each of the 16 slots is a small file, `/lua_ok0` to `/lua_okf`. They are read at boot ([`load`]).
//! The mesh loop writes them, as it does the firmware's other small files: it takes one that waits
//! ([`take_file`]) and says how the write went ([`file_written`]).
//!
//! They are shared by the UI task and the mesh loop, which run on one thread and never in the middle of
//! each other. What is done with them (hashing a piece of an app, for example) is too long for a
//! critical section, so [`with_approvals`] takes them out of their cell while they are used.
//!
//! # A run of an app
//!
//! [`CardApps`] holds the app that may start until the UI task takes it ([`CardApps::take_start`]), and
//! then its [`Running`]: until the app has ended and its last changes are on the card. Every answer of
//! the storage task goes to the running app first, and to the shelf if it is not its own.
//!
//! An app that the user has left stays there, and [`CardApps`] keeps in a [`Slot`] what the UI asks for it.
//! The screen's part ([`super::app_screen`]) looks at that in every turn. The next app is checked and allowed
//! meanwhile, and waits with its data until that one has ended ([`CardApps::wants_room`]).
//!
//! # A restart
//!
//! Before the node restarts or switches off, whoever wanted that, [`halt`] has the UI task close the app, in
//! front or in the background: it does nothing more, and what it has changed is saved as at any end. The
//! storage task waits for that ([`is_saved`]) as long as the halt gives it.
//!
//! # A factory reset
//!
//! [`forget`] is called on the mesh loop's task, which also writes the files: no write is on its way
//! then. It stops an app that runs, whose last changes are not saved any more, drops everything the owner
//! had allowed, and with it a start that is still to come. The caller erases the flash after that.

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use em_app::MESH;
use em_app::mesh_task::PLATFORM_FILE_MAX;
use em_app::ui_bridge::UI_BRIDGE;
use em_appkit::approval::{Approvals, Check, RECORD, SLOTS, Written};
use em_appkit::cfg::{AppId, Perms};
use em_appkit::shelf::OpenFail;
use em_ui::model::{
    AllowedApp, AppCmd, AppCmdErr, AppResult, AppRun, CardApp, CardState, Opening, SetError,
    SetOutcome, SettingState, SettingValue, StorageState, UiNode as _,
};
use em_ui::update_node::AppPort;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::Instant;
use embermesh::role::MeshEvent;
use embermesh::storage::{Storage, StoreError};
use heapless::Deque;
use log::{info, warn};

use super::app_card;
use super::app_times::{self, What};
use super::sound::{self, NotPlayed};
use super::{app_volume, apps};
use crate::pure::app_back::Slot;
use crate::pure::app_gate::State;
use crate::pure::app_jobs::{CardErr, Done, Request, Store};
use crate::pure::app_run::{Card, Running};
use crate::pure::app_shelf::{AppShelf, CardView, Platform, StartApp};

/// The permissions this firmware can serve. An app that asks for another one needs a newer firmware.
pub const SERVED: Perms = BUILT_IN.with(Perms::LOCATION).with(Perms::BACKGROUND);

/// What the apps built into the bench image get when opened with `lua open`: [`SERVED`] without the
/// position, because that image logs what they print, and without the background, because they have no row
/// in the list of apps from which they could be brought back.
pub const BUILT_IN: Perms = Perms::FULLSCREEN
    .with(Perms::CONTACTS)
    .with(Perms::CHANNELS)
    .with(Perms::MSG_READ)
    .with(Perms::MSG_SEND)
    .with(Perms::SOUND);

/// The files of the approvals, by slot.
const FILES: [&str; SLOTS] = [
    "/lua_ok0", "/lua_ok1", "/lua_ok2", "/lua_ok3", "/lua_ok4", "/lua_ok5", "/lua_ok6", "/lua_ok7",
    "/lua_ok8", "/lua_ok9", "/lua_oka", "/lua_okb", "/lua_okc", "/lua_okd", "/lua_oke", "/lua_okf",
];

#[derive(Default)]
struct Shared {
    /// `None` before [`load`], and while [`with_approvals`] runs.
    approvals: Option<Approvals>,
    /// [`forget`] came while the approvals were in use.
    forget: bool,
    /// Moves with every [`forget`].
    resets: u32,
    /// The slot and revision in the mesh loop's hands.
    taken: Option<(usize, u32)>,
    /// Results for the UI task. There is one for each write, and a slot is written again only after
    /// another change by the UI task, which takes these first.
    written: Deque<Written, { 2 * SLOTS }>,
}

/// On the heap, whose first region is the PSRAM, from the first use on. Only tasks use it, never an
/// interrupt.
static SHARED: Mutex<CriticalSectionRawMutex, RefCell<Option<Box<Shared>>>> =
    Mutex::new(RefCell::new(None));

fn shared<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    SHARED.lock(|s| f(s.borrow_mut().get_or_insert_default()))
}

/// Something came that the UI task has to look at.
static WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Has the UI task look after the apps on the card.
pub(super) fn nudge() {
    WAKE.signal(());
}

/// A backup did not begin, because an app's save before it failed. The UI has to say so.
static BACKUP_FAILED: AtomicBool = AtomicBool::new(false);

/// Has the UI say that a backup has failed that it has not seen begin.
pub(super) fn backup_failed() {
    BACKUP_FAILED.store(true, Ordering::Release);
    nudge();
}

/// Completes when there is something for [`CardApps::poll`].
pub(super) async fn wake() {
    WAKE.wait().await;
}

/// Runs `f` on the approvals, outside a critical section. `None` before [`load`].
fn with_approvals<T>(f: impl FnOnce(&mut Approvals) -> T) -> Option<T> {
    let mut a = shared(|s| s.approvals.take())?;
    let r = f(&mut a);
    shared(|s| {
        if core::mem::take(&mut s.forget) {
            a.forget();
        }
        s.approvals = Some(a);
    });
    Some(r)
}

// --- the flash -------------------------------------------------------------------------------------------

/// Reads the approvals at boot. A file that is missing or not exactly right is an empty slot.
pub async fn load<S: Storage>(s: &mut S) {
    // One byte more than a record each, so that a longer file shows.
    let mut files: Vec<([u8; RECORD + 1], usize)> = Vec::new();
    if files.try_reserve_exact(SLOTS).is_err() {
        warn!("apps: no memory to read the approvals; no app is allowed");
    } else {
        for path in FILES {
            let mut buf = [0; RECORD + 1];
            let len = match read(s, path, &mut buf).await {
                Ok(n) => n,
                Err(StoreError::NotFound) => 0,
                Err(e) => {
                    warn!("apps: an approval is unreadable: {e}");
                    0
                }
            };
            files.push((buf, len));
        }
    }
    let a = Approvals::load(&mut |i, buf| {
        let Some((file, len)) = files.get(i) else {
            return 0;
        };
        *buf = *file;
        *len
    });
    info!("apps: {} allowed", a.iter().count());
    shared(|s| s.approvals = Some(a));
}

/// Reads as much of a small file as `buf` has room for.
pub(super) async fn read<S: Storage>(
    s: &mut S,
    path: &str,
    buf: &mut [u8],
) -> Result<usize, StoreError> {
    let mut got = 0;
    while got < buf.len() {
        match s.read(path, got as u32, &mut buf[got..]).await? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}

/// The mesh loop takes the next approval that has to be written (see
/// `MeshHooks::take_platform_file`).
pub fn take_file(buf: &mut [u8; PLATFORM_FILE_MAX]) -> Option<(&'static str, usize)> {
    let w = with_approvals(Approvals::take_write)??;
    let path = FILES.get(w.slot)?;
    buf[..RECORD].copy_from_slice(&w.record);
    shared(|s| s.taken = Some((w.slot, w.revision)));
    Some((path, RECORD))
}

/// The mesh loop's write result.
pub fn file_written(ok: bool) {
    shared(|s| {
        if let Some((slot, revision)) = s.taken.take() {
            // Full only if the UI task has stood still for 32 writes.
            let _ = s.written.push_back(Written { slot, revision, ok });
        }
    });
    nudge();
    // Another slot may wait.
    MESH.raise(MeshEvent::TIMER);
}

/// A factory reset: nothing is allowed any more, and nothing from before is written or started. Call it
/// on the mesh loop's task, before the flash is erased.
pub fn forget() {
    apps::stop();
    shared(|s| {
        s.resets = s.resets.wrapping_add(1);
        s.written.clear();
        match &mut s.approvals {
            Some(a) => a.forget(),
            None => s.forget = true,
        }
    });
    nudge();
}

// --- a restart --------------------------------------------------------------------------------------------

/// An app runs, or what it has changed last is not on the card yet.
static UNSAVED: AtomicBool = AtomicBool::new(false);

/// The node is about to restart or to switch off. Never cleared: there is no way back from that.
static HALTING: AtomicBool = AtomicBool::new(false);

/// The node is about to restart or to switch off: the app that runs does nothing more, and the UI task closes
/// it and has its last changes saved. No app opens any more. Call it on the mesh loop's task.
pub fn halt() {
    // First: an app that opens gets a new stop flag, and would not hear of the stop.
    HALTING.store(true, Ordering::Release);
    app_card::halt();
    apps::stop();
    nudge();
}

/// Whether [`halt`] was called: no app may start.
pub(super) fn is_halting() -> bool {
    HALTING.load(Ordering::Acquire)
}

/// Whether no app runs any more, and what the last one has changed is on the card or cannot get there.
pub(super) fn is_saved() -> bool {
    !UNSAVED.load(Ordering::Acquire)
}

// --- the UI ----------------------------------------------------------------------------------------------

/// The storage task.
pub(super) struct Tasks;

impl Card for Tasks {
    fn ask(&mut self, r: Request) -> Result<u32, CardErr> {
        app_card::ask(r)
    }

    fn cancel(&mut self, ticket: u32) {
        app_card::cancel(ticket);
    }

    fn store(&self) -> Option<(Store, bool)> {
        app_card::store()
    }

    fn waits(&self, ticket: u32) -> bool {
        app_card::waits(ticket)
    }

    fn losses(&self) -> u32 {
        app_card::losses()
    }

    fn app_closed(&mut self) {
        app_card::app_closed();
    }
}

/// The firmware around the shelf, for one call of it.
struct Tdeck<'a> {
    run: &'a mut Option<Running>,
    start: &'a mut Option<StartApp>,
    back: &'a mut Slot,
}

impl Platform for Tdeck<'_> {
    fn card(&self) -> CardView {
        if let Some((store, working)) = app_card::store() {
            return CardView::Open {
                epoch: store.epoch,
                card: store.card,
                working,
            };
        }
        match UI_BRIDGE.handle().storage().state {
            StorageState::NoCard => CardView::None,
            // The store opens a moment after `Ready`, and again after a failed write.
            StorageState::Starting
            | StorageState::Ready
            | StorageState::NotWritable
            | StorageState::Working { .. } => CardView::Starting,
            StorageState::NeedsConsent | StorageState::Lost | StorageState::NotReadable(_) => {
                CardView::Unusable
            }
        }
    }

    fn ask(&mut self, r: Request) -> Result<u32, CardErr> {
        app_card::ask(r)
    }

    fn cancel(&mut self, ticket: u32) {
        app_card::cancel(ticket);
    }

    fn take_done(&mut self) -> Option<Done> {
        loop {
            let done = app_card::take_done()?;
            let Some(run) = self.run.as_mut() else {
                return Some(done);
            };
            if let Some(done) = run.answer(done, now_ms()) {
                return Some(done);
            }
        }
    }

    fn app_closed(&mut self) {
        app_card::app_closed();
    }

    fn app_busy(&self) -> bool {
        self.run.is_some() || self.start.is_some()
    }

    fn kept(&self) -> Option<AppRun> {
        self.back.run()
    }

    fn show(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        self.back.show(run)?;
        apps::nudge();
        Ok(())
    }

    fn close(&mut self, run: AppRun) -> Result<(), AppCmdErr> {
        self.back.close(run)?;
        apps::nudge();
        Ok(())
    }

    fn wifi_on(&self) -> bool {
        apps::state() == State::Wifi
    }

    fn write_waits(&mut self) {
        MESH.raise(MeshEvent::TIMER);
    }

    fn take_written(&mut self) -> Option<Written> {
        shared(|s| s.written.pop_front())
    }

    fn resets(&self) -> u32 {
        shared(|s| s.resets)
    }

    /// The UI task opens it in its next turn. What can fail there has its own page.
    fn start(&mut self, app: StartApp) -> Result<(), OpenFail> {
        *self.start = Some(app);
        apps::nudge();
        Ok(())
    }
}

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// The apps on the card, for the UI task's node.
#[derive(Debug)]
pub struct CardApps {
    shelf: AppShelf,
    /// The app that is to start.
    start: Option<StartApp>,
    /// The app that runs, or still saves what it has changed.
    run: Option<Running>,
    /// That app, while it is in the background.
    back: Slot,
    /// An app has ended, and its last changes are not on the card: the UI has to say so.
    changes_lost: bool,
    /// [`Shared::resets`] as of the last look.
    resets: u32,
    /// Since when an app is being hashed.
    hashing: Option<Instant>,
    /// Since when a save is at the card.
    saving: Option<Instant>,
}

impl Default for CardApps {
    fn default() -> Self {
        Self {
            shelf: AppShelf::new(SERVED),
            start: None,
            run: None,
            back: Slot::default(),
            changes_lost: false,
            resets: 0,
            hashing: None,
            saving: None,
        }
    }
}

impl CardApps {
    /// Takes in what has come. Call it before the UI reads the node, whenever [`wake`] completes, and
    /// after [`CardApps::wait_ms`]; also in every turn while an app runs.
    pub(super) fn poll(&mut self) {
        let resets = shared(|s| s.resets);
        if self.resets != resets {
            self.resets = resets;
            // Nothing from before is started or saved.
            if self.start.take().is_some() {
                app_card::app_closed();
            }
            if let Some(run) = self.run.take() {
                run.finish(&mut Tasks);
            }
            UNSAVED.store(false, Ordering::Release);
        }
        self.poll_shelf();
        let Some(run) = self.run.as_mut() else {
            return;
        };
        run.keep(&mut Tasks, now_ms());
        measure(&mut self.saving, run.is_saving(), What::Save);
        if let Some(run) = self.run.take_if(|r| r.is_over()) {
            self.changes_lost |= run.changes_lost();
            run.finish(&mut Tasks);
            UNSAVED.store(false, Ordering::Release);
            info!("apps: the app is done with the card");
            // Another one may wait for that.
            self.poll_shelf();
        }
    }

    fn poll_shelf(&mut self) {
        let (hashed, began) = (self.shelf.is_hashing(), Instant::now());
        self.with_shelf(|shelf, a, p| shelf.poll(now_ms(), a, p));
        if hashed {
            app_times::note(What::HashPiece, began);
        }
        measure(&mut self.hashing, self.shelf.is_hashing(), What::Hash);
    }

    /// Runs `f` with the approvals and the firmware. `None` before [`load`].
    fn with_shelf<T>(
        &mut self,
        f: impl FnOnce(&mut AppShelf, &mut Approvals, &mut Tdeck<'_>) -> T,
    ) -> Option<T> {
        let Self {
            shelf,
            start,
            run,
            back,
            ..
        } = self;
        with_approvals(|a| f(shelf, a, &mut Tdeck { run, start, back }))
    }

    /// When to call [`CardApps::poll`] at the latest, ms.
    pub(super) fn wait_ms(&self) -> Option<u32> {
        let now = now_ms();
        let run = self.run.as_ref().and_then(|r| r.next_due(now));
        let run = run.map(|at| u32::try_from(at.saturating_sub(now)).unwrap_or(u32::MAX));
        self.shelf.wait_ms().into_iter().chain(run).min()
    }

    /// The app that is to start now, if the owner still allows it. Then call [`CardApps::began`], or
    /// [`CardApps::not_begun`].
    pub(super) fn take_start(&mut self) -> Option<StartApp> {
        let app = self.start.take()?;
        if is_halting() {
            info!("apps: no app opens any more before the restart");
            self.not_begun();
            return None;
        }
        let allowed = with_approvals(|a| a.check(&app.package) == Check::Allowed(app.perms));
        if allowed != Some(true) {
            info!("apps: the app that was to open is not allowed any more");
            self.not_begun();
            return None;
        }
        Some(app)
    }

    /// The app runs.
    pub(super) fn began(&mut self, run: Running) {
        self.run = Some(run);
        UNSAVED.store(true, Ordering::Release);
    }

    /// The app that was to start does not run.
    pub(super) fn not_begun(&mut self) {
        app_card::app_closed();
        nudge();
    }

    /// The app that runs. `None` after a factory reset.
    pub(super) fn running(&mut self) -> Option<&mut Running> {
        self.run.as_mut()
    }

    /// The app in the background, for what the UI asks of it. The one who ends the app or brings it back clears
    /// this.
    pub(super) fn back(&mut self) -> &mut Slot {
        &mut self.back
    }

    /// Whether the app in the background is to close, because another one is about to start.
    pub(super) fn wants_room(&mut self) -> bool {
        self.with_shelf(|shelf, _, p| shelf.wants_room(p))
            .unwrap_or(false)
    }

    /// Whether the owner still allows the app `id` to run in the background.
    pub(super) fn may_stay(id: AppId) -> bool {
        with_approvals(|a| AppShelf::may_stay(id, a)).unwrap_or(true)
    }

    /// The app has ended: its last changes are saved, with [`CardApps::poll`].
    pub(super) fn ended(&mut self) {
        if let Some(run) = &mut self.run {
            run.end(&mut Tasks);
        }
        self.poll();
    }
}

/// Follows something that goes on over several turns, for its time.
fn measure(since: &mut Option<Instant>, going_on: bool, what: What) {
    if going_on {
        since.get_or_insert_with(Instant::now);
    } else if let Some(at) = since.take() {
        app_times::note(what, at);
    }
}

impl AppPort for CardApps {
    fn card_apps(&self) -> Option<(u32, CardState)> {
        Some(self.shelf.card_apps())
    }

    fn for_each_card_app(&self, f: &mut dyn FnMut(&CardApp)) {
        with_approvals(|a| self.shelf.for_each_app(a, f));
    }

    fn for_each_allowed_app(&self, f: &mut dyn FnMut(&AllowedApp)) {
        with_approvals(|a| self.shelf.for_each_allowed(a, f));
    }

    fn opening(&self) -> Opening {
        self.shelf.opening()
    }

    fn app_cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr> {
        if c == AppCmd::Cancel && self.start.take().is_some() {
            // The shelf is done with it, but it has not begun.
            self.not_begun();
        }
        self.with_shelf(|shelf, a, p| shelf.cmd(c, a, p))
            .unwrap_or(Err(AppCmdErr::Busy))
    }

    fn take_app_result(&mut self) -> Option<AppResult> {
        if BACKUP_FAILED.swap(false, Ordering::AcqRel) {
            return Some(AppResult::BackupFailed);
        }
        if core::mem::take(&mut self.changes_lost) {
            return Some(AppResult::ChangesLost);
        }
        if let Some(why) = sound::take_no_sample() {
            return Some(match why {
                NotPlayed::NoMemory => AppResult::NoSample,
                NotPlayed::Hardware => AppResult::SampleFailed,
            });
        }
        self.shelf.take_result()
    }

    fn volume(&self) -> Option<SettingState> {
        app_volume::setting()
    }

    fn set_volume(&mut self, value: &SettingValue) -> Result<(), SetError> {
        app_volume::set(value)
    }

    fn take_volume_result(&mut self) -> Option<Result<SetOutcome, SetError>> {
        app_volume::take_result()
    }

    fn volume_rev(&self) -> u32 {
        app_volume::rev()
    }
}
