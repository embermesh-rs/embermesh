//! Apps on the card: the requests of the UI task, run by the storage task that owns the card
//! ([`super::sd_task`]). The rules (order, tickets, lost cards, where a save may go) are in
//! [`crate::pure::app_jobs`]; this module runs them on em-sdstore.
//!
//! [`ask`] takes a request and gives a ticket; the answer comes from [`take_done`] with that ticket,
//! exactly once, and the UI task is woken for it. While no store is open every request but a save is
//! refused at once.
//!
//! The storage task holds a [`Runner`] while a store is open and calls [`Runner::step`] between its
//! own work. One step is one call of em-sdstore, which reads at most 17 blocks or writes at most 8
//! and what belongs to them, whatever is on the card. When the runner is dropped, everything that
//! waits is answered; so it is on every way out of the store.
//!
//! Large buffers (an app's files, its data, a part of an asset) come from the heap, whose first
//! region is the PSRAM. Their sizes are checked before, and running out of memory is an answer.
//! Neither names nor contents are logged.

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;

use em_appkit::cfg::AppId;
use em_appkit::package::FileBuf;
use em_appkit::shelf::ReadApp;
use em_sdstore::SdError;
use em_sdstore::app_data::{self, DataCursor, DataDelete, DataSave, DataSize, DataSlot};
use em_sdstore::apps::{AppCursor, AppReadErr, AppsCursor, AssetCursor};
use em_ui::app::app_api::ASSET_READ_MAX;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Instant, Timer};
use log::warn;

use super::sd_task::Store;
use crate::pure::app_jobs::{
    self, Answer, CardErr, CardId, Done, Folder, Jobs, Listed, Loaded, Request, SaveTo,
    SecretBytes, Slots,
};

/// How often a halt looks for the last save of an app that is being closed, ms.
const HALT_LOOK_MS: u64 = 5;

/// On the heap, whose first region is the PSRAM, from the first use on. Only tasks use it, never an
/// interrupt.
static JOBS: Mutex<CriticalSectionRawMutex, RefCell<Option<Box<Jobs>>>> =
    Mutex::new(RefCell::new(None));

fn with<T>(f: impl FnOnce(&mut Jobs) -> T) -> T {
    JOBS.lock(|j| f(j.borrow_mut().get_or_insert_with(|| Box::new(Jobs::new()))))
}

// --- the UI task's side ------------------------------------------------------------------------------

/// Asks for something on the card; the ticket of the answer.
///
/// # Errors
///
/// Why the request was not taken. There is no other answer then.
pub fn ask(r: Request) -> Result<u32, CardErr> {
    // A request that comes back is dropped here, outside the critical section.
    let ticket = with(|j| j.ask(r)).map_err(|(e, _request)| e)?;
    super::sd_task::nudge();
    Ok(ticket)
}

/// The answer to this request is not wanted any more. One still comes, as [`CardErr::Cancelled`] or,
/// for a write that has begun, as ever.
pub fn cancel(ticket: u32) {
    drop(with(|j| j.cancel(ticket)));
    super::app_shelf::nudge();
}

/// The node halts: from now on only saves are taken, and the load that one of them may need
/// ([`Jobs::halt`]).
pub(super) fn halt() {
    drop(with(Jobs::halt));
}

/// The next answer.
pub fn take_done() -> Option<Done> {
    with(Jobs::take_done)
}

/// The app whose data was loaded last does not run (any more). Its saves still go to the card, if that
/// is in use.
pub fn app_closed() {
    drop(with(Jobs::app_closed));
    super::app_shelf::nudge();
}

/// Whether the request with this ticket has not begun.
pub fn waits(ticket: u32) -> bool {
    with(|j| j.waits(ticket))
}

/// How often a request has cost the store ([`Jobs::losses`]).
pub fn losses() -> u32 {
    with(|j| j.losses())
}

/// The open store, if there is one, and whether a long job runs on it.
pub fn store() -> Option<(app_jobs::Store, bool)> {
    with(|j| j.store())
}

// --- the storage task's side -------------------------------------------------------------------------

/// The request that runs.
enum Job {
    Scan(AppsCursor, Vec<Listed>),
    Files(AppId, AppCursor),
    /// The files are read; how much the app has saved is looked up.
    FilesSize(Vec<FileBuf>, DataSize),
    Asset(OpenAsset, u32, Vec<u8>, usize),
    Load(AppId, DataCursor),
    /// A save that needs its place first.
    SaveLoad(AppId, SecretBytes, DataCursor),
    Save(AppId, DataSave),
    Size(DataSize),
    Delete(DataDelete),
}

/// An asset that was found. It is kept for the next request, which mostly reads on in it.
struct OpenAsset {
    id: AppId,
    name: heapless::String<12>,
    at: AssetCursor,
}

/// Why a request ended early.
enum Fail {
    /// Only the request has failed.
    Request(CardErr),
    /// The card has: the store is of no more use.
    Lost,
}

impl From<CardErr> for Fail {
    fn from(e: CardErr) -> Self {
        Self::Request(e)
    }
}

impl From<SdError> for Fail {
    /// A damaged filesystem is an answer here, not the end of the store: an app's folder can be made
    /// to be damaged, and must not stop the message history.
    fn from(e: SdError) -> Self {
        match e {
            SdError::Card => Self::Lost,
            SdError::Full => Self::Request(CardErr::Full),
            SdError::Corrupt => Self::Request(CardErr::Damaged),
            SdError::Fs | SdError::RollbackPending => Self::Request(CardErr::Card),
        }
    }
}

impl From<AppReadErr> for Fail {
    fn from(e: AppReadErr) -> Self {
        Self::Request(match e {
            AppReadErr::Card(e) => return e.into(),
            AppReadErr::NotFound => CardErr::NotFound,
            AppReadErr::TooMany => CardErr::TooMany,
            AppReadErr::TooBig => CardErr::TooBig,
            AppReadErr::NoMemory => CardErr::NoMemory,
            AppReadErr::Changed => CardErr::Card,
        })
    }
}

/// Runs the requests while a store is open.
pub(super) struct Runner {
    /// This opening of the store.
    here: app_jobs::Store,
    job: Option<Job>,
    slots: Slots<DataSlot>,
    asset: Option<OpenAsset>,
}

impl Drop for Runner {
    fn drop(&mut self) {
        // Before the answers say that it is over.
        self.job = None;
        drop(with(Jobs::closed));
        super::app_shelf::nudge();
    }
}

impl Runner {
    /// The store on this card is open.
    pub(super) fn new(card: CardId) -> Self {
        let here = with(|j| j.opened(card));
        super::app_shelf::nudge();
        Self {
            here,
            job: None,
            slots: Slots::default(),
            asset: None,
        }
    }

    /// Whether [`Runner::step`] has something to do. `counted`: the free space is known.
    pub(super) fn has_work(&self, counted: bool) -> bool {
        self.job.is_some() || with(|j| j.has_next(counted))
    }

    /// Whether a write waits for the free space to be known.
    pub(super) fn count_awaited(&self) -> bool {
        with(|j| j.count_awaited())
    }

    /// One bounded step of the request that runs, or of the next one.
    ///
    /// # Errors
    ///
    /// The card has failed, and the request was answered: end the session.
    pub(super) fn step(&mut self, store: &mut Store, counted: bool) -> Result<(), SdError> {
        let r = match self.job.take() {
            Some(_) if with(|j| j.stop_wanted()) => Err(Fail::Request(CardErr::Cancelled)),
            Some(job) => self.go_on(store, job),
            None => match with(|j| j.next(counted)) {
                Some(request) => self
                    .begin(store, request)
                    .and_then(|job| self.go_on(store, job)),
                None => return Ok(()),
            },
        };
        let r = match r {
            Ok(None) => return Ok(()),
            Ok(Some(a)) => {
                with(|j| j.finish(Ok(a)));
                Ok(())
            }
            Err(Fail::Request(e)) => {
                with(|j| j.finish(Err(e)));
                Ok(())
            }
            Err(Fail::Lost) => {
                with(Jobs::lost);
                Err(SdError::Card)
            }
        };
        super::app_shelf::nudge();
        r
    }

    /// A long job of the storage task begins: a write that has begun is carried to its end first, and
    /// everything that does not wait for the job is answered.
    ///
    /// # Errors
    ///
    /// As [`Runner::step`].
    pub(super) async fn begin_work(&mut self, store: &mut Store) -> Result<(), SdError> {
        while matches!(self.job, Some(Job::Save(..) | Job::Delete(_))) {
            self.step(store, true)?;
            embassy_futures::yield_now().await;
        }
        if self.job.take().is_some() {
            with(|j| j.finish(Err(CardErr::Busy)));
        }
        drop(with(|j| j.set_working(true)));
        super::app_shelf::nudge();
        Ok(())
    }

    /// The long job is over.
    pub(super) fn end_work(&mut self) {
        drop(with(|j| j.set_working(false)));
        super::app_shelf::nudge();
    }

    /// The node halts: ends the write that runs and the saves that wait, and waits for those of an app that the
    /// UI task closes meanwhile ([`super::app_shelf::halt`]), until `deadline`. A save cut off there leaves what
    /// was saved before.
    pub(super) async fn halt(mut self, store: &mut Store, deadline: Instant) {
        // The long job that may have been under way is over. What waited and is of no use now is dropped
        // already ([`halt`]).
        drop(with(|j| j.set_working(false)));
        if self.job.is_some() {
            if with(|j| j.halt_goes_on()) {
                if !self.halt_step(store, deadline).await {
                    return;
                }
            } else {
                // Nobody is left to use what is read.
                self.job = None;
                with(|j| j.finish(Err(CardErr::NoCard)));
            }
        }
        loop {
            // First: when it is so, the last save has been asked for and answered.
            let saved = super::app_shelf::is_saved();
            while self.has_work(true) {
                if !self.halt_step(store, deadline).await {
                    return;
                }
            }
            if saved {
                return;
            }
            // The UI task closes the app, and asks for what its last save needs.
            super::app_shelf::nudge();
            if Instant::now() >= deadline {
                warn!("sd: an app was not closed in time for the halt");
                return;
            }
            Timer::after_millis(HALT_LOOK_MS).await;
        }
    }

    /// Runs one request to its end; whether that worked out in time.
    async fn halt_step(&mut self, store: &mut Store, deadline: Instant) -> bool {
        loop {
            if Instant::now() >= deadline {
                warn!("sd: an app's data was not saved in time for the halt");
                return false;
            }
            if self.step(store, true).is_err() {
                return false;
            }
            embassy_futures::yield_now().await;
            if self.job.is_none() {
                return true;
            }
        }
    }

    fn begin(&mut self, store: &mut Store, r: Request) -> Result<Job, Fail> {
        Ok(match r {
            Request::Scan => Job::Scan(store.apps_begin(), Vec::new()),
            Request::Read(id) => Job::Files(id, store.app_begin(*id.padded())?),
            Request::Asset {
                id,
                name,
                offset,
                len,
            } => {
                let len = usize::from(len.min(ASSET_READ_MAX));
                let mut out = Vec::new();
                out.try_reserve_exact(len).map_err(|_| CardErr::NoMemory)?;
                out.resize(len, 0);
                let kept = self.asset.take().filter(|a| a.id == id && a.name == name);
                let asset = match kept {
                    Some(a) => a,
                    None => OpenAsset {
                        at: store.asset_begin(*id.padded(), name.as_bytes())?,
                        id,
                        name,
                    },
                };
                Job::Asset(asset, offset, out, 0)
            }
            Request::Load(id) => Job::Load(id, store.app_data_load(*id.padded())),
            Request::Save(id, data) => {
                if data.0.len() > app_data::MAX {
                    return Err(CardErr::TooBig.into());
                }
                match self.slots.save(id) {
                    SaveTo::Slot(slot) => Job::Save(id, store.app_data_save(slot, data.0)?),
                    SaveTo::LoadFirst => Job::SaveLoad(id, data, store.app_data_load(*id.padded())),
                    SaveTo::Nowhere(e) => return Err(e.into()),
                }
            }
            Request::Size(id) => Job::Size(store.app_data_size(*id.padded())),
            Request::Delete(id) => {
                self.slots.deleting(id);
                Job::Delete(store.app_data_delete(*id.padded())?)
            }
        })
    }

    /// The request goes on with the next step.
    fn later(&mut self, job: Job) -> Option<Answer> {
        self.job = Some(job);
        None
    }

    /// A step of `job`. `None`: there is more to do.
    fn go_on(&mut self, store: &mut Store, job: Job) -> Result<Option<Answer>, Fail> {
        Ok(match job {
            Job::Scan(mut c, mut apps) => {
                // The memory first: the walk hands an app over only once.
                apps.try_reserve(1).map_err(|_| CardErr::NoMemory)?;
                let more = store.apps_step(&mut c, &mut |d| {
                    let len = d.folder.iter().position(|&b| b == 0).unwrap_or(8);
                    if let Some(id) = AppId::new(&d.folder[..len]) {
                        let folder = Folder {
                            cfg: d.cfg.as_deref(),
                            has_main: d.has_main,
                            code_bytes: d.code_bytes,
                            too_many: d.too_many,
                        };
                        apps.push(Listed::new(id, folder, super::app_shelf::SERVED));
                    }
                })?;
                if more {
                    self.later(Job::Scan(c, apps))
                } else {
                    Some(Answer::Apps(apps, c.more()))
                }
            }
            Job::Files(id, mut c) => {
                if store.app_step(&mut c)? {
                    return Ok(self.later(Job::Files(id, c)));
                }
                let files = file_bufs(c)?;
                self.later(Job::FilesSize(files, store.app_data_size(*id.padded())))
            }
            Job::FilesSize(files, mut c) => match store.app_data_size_step(&mut c)? {
                None => self.later(Job::FilesSize(files, c)),
                Some(n) => Some(Answer::App(ReadApp {
                    files,
                    saved_data: (n > 0).then_some(n),
                })),
            },
            Job::Asset(mut a, offset, mut out, got) => {
                let from = offset.saturating_add(got as u32);
                match store.asset_step(&mut a.at, from, &mut out[got..])? {
                    None => self.later(Job::Asset(a, offset, out, got)),
                    Some(n) if n > 0 && got + n < out.len() => {
                        self.later(Job::Asset(a, offset, out, got + n))
                    }
                    Some(n) => {
                        self.asset = Some(a);
                        out.truncate(got + n);
                        Some(Answer::Asset(out))
                    }
                }
            }
            Job::Load(id, mut c) => match self.load_step(store, id, &mut c)? {
                None => self.later(Job::Load(id, c)),
                Some(app_data::Loaded::None(slot)) => {
                    self.slots.found(id, slot);
                    Some(Answer::Loaded(Loaded::Nothing, self.here))
                }
                Some(app_data::Loaded::Data { table, older, slot }) => {
                    self.slots.found(id, slot);
                    let data = SecretBytes(table);
                    Some(Answer::Loaded(Loaded::Table { data, older }, self.here))
                }
                Some(app_data::Loaded::Damaged) => Some(Answer::Loaded(Loaded::Damaged, self.here)),
            },
            Job::SaveLoad(id, data, mut c) => match self.load_step(store, id, &mut c)? {
                None => self.later(Job::SaveLoad(id, data, c)),
                Some(app_data::Loaded::None(slot) | app_data::Loaded::Data { slot, .. }) => {
                    self.later(Job::Save(id, store.app_data_save(slot, data.0)?))
                }
                Some(app_data::Loaded::Damaged) => return Err(CardErr::Damaged.into()),
            },
            Job::Save(id, mut s) => match store.app_data_save_step(&mut s)? {
                None => self.later(Job::Save(id, s)),
                Some(next) => {
                    self.slots.found(id, next);
                    Some(Answer::Saved)
                }
            },
            Job::Size(mut c) => match store.app_data_size_step(&mut c)? {
                None => self.later(Job::Size(c)),
                Some(n) => Some(Answer::Size(n)),
            },
            Job::Delete(mut d) => {
                if store.app_data_delete_step(&mut d)? {
                    self.later(Job::Delete(d))
                } else {
                    Some(Answer::Deleted)
                }
            }
        })
    }

    /// A step of a load. One that fails or finds damaged data leaves no place to save to.
    fn load_step(
        &mut self,
        store: &mut Store,
        id: AppId,
        c: &mut DataCursor,
    ) -> Result<Option<app_data::Loaded>, Fail> {
        match store.app_data_load_step(c) {
            Ok(Some(app_data::Loaded::Damaged)) => {
                self.slots.failed(id, CardErr::Damaged);
                Ok(Some(app_data::Loaded::Damaged))
            }
            Ok(l) => Ok(l),
            Err(e) => {
                self.slots.failed(id, CardErr::Card);
                Err(e.into())
            }
        }
    }
}

/// The files that were read, as the rules for apps take them.
fn file_bufs(c: AppCursor) -> Result<Vec<FileBuf>, Fail> {
    let read = Store::app_finish(c);
    let mut files = Vec::new();
    files
        .try_reserve_exact(read.len())
        .map_err(|_| CardErr::NoMemory)?;
    for (name, data) in read {
        let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        let name = core::str::from_utf8(&name[..len])
            .ok()
            .and_then(|n| heapless::String::try_from(n).ok())
            .ok_or(CardErr::Card)?;
        files.push(FileBuf { name, data });
    }
    Ok(files)
}
