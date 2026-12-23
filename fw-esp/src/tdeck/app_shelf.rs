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
//! each other. Checking an app hashes up to 256 KiB, far too long for a critical section, so
//! [`with_approvals`] takes them out of their cell while they are used.
//!
//! # A factory reset
//!
//! [`forget`] is called on the mesh loop's task, which also writes the files: no write is on its way
//! then. It closes an app that runs, drops everything the owner had allowed, and with it a start that is
//! still to come. The caller erases the flash after that.

extern crate alloc;

use alloc::vec::Vec;
use core::cell::RefCell;

use em_app::MESH;
use em_app::mesh_task::PLATFORM_FILE_MAX;
use em_app::ui_bridge::UI_BRIDGE;
use em_appkit::approval::{Approvals, RECORD, SLOTS, Written};
use em_appkit::cfg::Perms;
use em_appkit::shelf::OpenFail;
use em_ui::model::{
    AllowedApp, AppCmd, AppCmdErr, AppResult, CardApp, CardState, Opening, StorageState,
    UiNode as _,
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
use super::apps;
use crate::pure::app_gate::State;
use crate::pure::app_jobs::{CardErr, Done, Request};
use crate::pure::app_shelf::{AppShelf, CardView, Platform, StartApp};

/// The permissions this firmware can serve. An app that asks for another one needs a newer firmware.
pub const SERVED: Perms = Perms::FULLSCREEN;

/// The files of the approvals, by slot.
const FILES: [&str; SLOTS] = [
    "/lua_ok0", "/lua_ok1", "/lua_ok2", "/lua_ok3", "/lua_ok4", "/lua_ok5", "/lua_ok6", "/lua_ok7",
    "/lua_ok8", "/lua_ok9", "/lua_oka", "/lua_okb", "/lua_okc", "/lua_okd", "/lua_oke", "/lua_okf",
];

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

static SHARED: Mutex<CriticalSectionRawMutex, RefCell<Shared>> = Mutex::new(RefCell::new(Shared {
    approvals: None,
    forget: false,
    resets: 0,
    taken: None,
    written: Deque::new(),
}));

fn shared<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    SHARED.lock(|s| f(&mut s.borrow_mut()))
}

/// Something came that the UI task has to look at.
static WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Has the UI task look after the apps on the card.
pub(super) fn nudge() {
    WAKE.signal(());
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

async fn read<S: Storage>(s: &mut S, path: &str, buf: &mut [u8]) -> Result<usize, StoreError> {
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
    apps::hold();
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

// --- starting an app -------------------------------------------------------------------------------------

/// NOT CONNECTED YET. Everything before this is done: the files are the ones that were checked, the
/// owner has allowed them with these permissions, the app's saved data is loaded, and the WiFi does not
/// have the memory. What is missing is running the app and serving its calls: this drops it.
///
/// Whoever connects it opens the app here. It may call [`app_card::ask`] with [`Request::Save`] and
/// [`Request::Asset`] while the app runs, and calls [`app_card::app_closed`] when it has ended.
///
/// # Errors
///
/// Why the app did not start.
fn start(app: StartApp) -> Result<(), OpenFail> {
    info!("apps: an app from the card is ready to start; that is not connected yet");
    drop(app);
    app_card::app_closed();
    Ok(())
}

// --- the UI ----------------------------------------------------------------------------------------------

struct Tdeck;

impl Platform for Tdeck {
    fn card(&self) -> CardView {
        if let Some((epoch, working)) = app_card::store() {
            return CardView::Open { epoch, working };
        }
        match UI_BRIDGE.handle().storage().state {
            StorageState::NoCard => CardView::None,
            // The store opens a moment after `Ready`.
            StorageState::Starting | StorageState::Ready | StorageState::Working { .. } => {
                CardView::Starting
            }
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
        app_card::take_done()
    }

    fn app_closed(&mut self) {
        app_card::app_closed();
    }

    fn wifi_on(&self) -> bool {
        apps::memory().0 == State::Wifi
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

    fn start(&mut self, app: StartApp) -> Result<(), OpenFail> {
        start(app)
    }
}

/// The apps on the card, for the UI task's node.
#[derive(Debug)]
pub struct CardApps(AppShelf);

impl Default for CardApps {
    fn default() -> Self {
        Self(AppShelf::new(SERVED))
    }
}

impl CardApps {
    /// Takes in what has come. Call it before the UI reads the node, whenever [`wake`] completes, and
    /// after [`CardApps::wait_ms`].
    pub(super) fn poll(&mut self) {
        let now = Instant::now().as_millis();
        with_approvals(|a| self.0.poll(now, a, &mut Tdeck));
    }

    /// When to call [`CardApps::poll`] at the latest, ms.
    pub(super) fn wait_ms(&self) -> Option<u32> {
        self.0.wait_ms()
    }
}

impl AppPort for CardApps {
    fn card_apps(&self) -> Option<(u32, CardState)> {
        Some(self.0.card_apps())
    }

    fn for_each_card_app(&self, f: &mut dyn FnMut(&CardApp)) {
        with_approvals(|a| self.0.for_each_app(a, f));
    }

    fn for_each_allowed_app(&self, f: &mut dyn FnMut(&AllowedApp)) {
        with_approvals(|a| self.0.for_each_allowed(a, f));
    }

    fn opening(&self) -> Opening {
        self.0.opening()
    }

    fn app_cmd(&mut self, c: AppCmd) -> Result<(), AppCmdErr> {
        with_approvals(|a| self.0.cmd(c, a, &mut Tdeck)).unwrap_or(Err(AppCmdErr::Busy))
    }

    fn take_app_result(&mut self) -> Option<AppResult> {
        self.0.take_result()
    }
}
