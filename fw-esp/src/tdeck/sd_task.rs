//! The T-Deck's microSD card store: the task that owns the card (em-sdstore over
//! [`SdPort`](crate::chip::shared_spi::SdPort)) and talks to the UI bridge through
//! `em_app::ui_bridge::SD`.
//!
//! What it does:
//!
//! - **Start**: probes the card (em-sdstore's driver on the shared bus) and opens this identity's
//!   folder without creating it. A card without one asks the user first (`NeedsConsent`); the
//!   folder is created only after `UseCard`. Once open it hands the card's contacts snapshot to
//!   the bridge (the contact overflow), preloads the newest journal records into the chat history
//!   (once per boot) and reports `Ready`. Both reads go in steps of 8 blocks with a yield between
//!   them, so the UI and the mesh loop keep running while a large card is read.
//! - **Free space**: after an open the card's FAT is counted in steps of a few blocks, before
//!   anything is written that may allocate clusters or change a directory (that would start the
//!   count over). Journal records whose slots are already in the open segment's file change
//!   neither, so they are written between the steps; the manifest is committed after the count
//!   (a reopen finds the records past the last commit).
//! - **Pacing**: work nobody waits for (the count, the snapshots, the preallocation of journal
//!   segments) sleeps after each step for about as long as the step took, and longer while the
//!   display draws (`pure::sd_policy::step_pause_us`), so the UI stays at its normal frame time
//!   and the threads below the main executor get to run; so do the reads of a reopening, during
//!   which an app may run. The count hurries, with shorter pauses, while a command, or a record that
//!   needs new clusters, waits for its end; the save of an app does not hurry it, because the app
//!   would stand still meanwhile. Work the user waits for goes on with only a yield between steps:
//!   the reads of the first start, a backup, the deletion of old folders, the halt.
//! - **Journal**: takes the bridge's records 8 at a time and appends them, when 8 wait, when the
//!   oldest has waited 2 s, or when the UI has been idle 300 ms. Each record leaves the task's
//!   buffer as soon as its slot is written: after a card error the store is reopened, and the
//!   reopen recovers slots written past the last commit, so a record already on the card must not
//!   be appended again. The manifest is committed every 5 min while records come in, and before a
//!   halt.
//! - **Snapshots**: writes the contacts and channels snapshots the bridge produces, a bounded
//!   unit at a time.
//! - **Commands** from the UI: use the card, accept an older card (rollback), back up (with the
//!   node key only when asked), delete the backup whose passphrase was not saved, delete the
//!   folders of other identities, list a folder.
//! - **Folder lists** for the UI (read-only): one bounded step a pass, after the journal and the other
//!   writes, with the pauses of the work nobody waits for. A newer request replaces the running one. A
//!   damaged folder is reported and does not end the session: it says nothing about the store.
//! - **Backups**: a fresh 8-word passphrase goes to the UI (never logged, except in the
//!   `sd-bench` bench build), the export (JSON Lines) is encrypted with em-age's writer and
//!   written to `BACKUPS/BACKUPnn.AGE` in pieces; a failed backup is deleted.
//! - **Rollback counters**: the highest committed manifest counter of each card is kept in
//!   `/sd_ctr` in the internal flash (`pure::sd_policy`), written by the mesh loop
//!   ([`take_counters`]) at most every 10 min and only with counters already committed on the
//!   card. A card older than its entry is held read-only until the user accepts it; so is a card
//!   whose manifests had to be rebuilt while the node has an entry for it (shown as an older card
//!   with `rebuilt` set: its age cannot be checked). The entry moves only after the user accepts.
//! - **Damage**: committed data that fails to authenticate (seen at the open, in the history
//!   preload, the contacts snapshot or a backup) sets `StorageStatus::damaged`; a backup skips it
//!   with a `damaged` line and goes on.
//! - **Halt**: an orderly reboot or power-off asks the bridge for a last snapshot (the mesh loop's
//!   last exchange), then [`prepare_halt`] tells this task, which stops any backup (its file is
//!   deleted), appends every waiting record, commits, and writes the last contacts and channels
//!   snapshots within [`HALT_HOLD_MS`]; the mesh loop waits until it reports done
//!   ([`halt_done`]). Every busy loop here checks for the halt between steps.
//! - **Lost card**: a card error drops the store; the card is probed again every 2 s and, when it
//!   answers, opened again in full (with the rollback check). Records wait in the bridge
//!   meanwhile (up to 256).
//! - **Failing writes**: after a failed write the store is opened again, but nothing is written
//!   until a pause is over that grows with each failure (`pure::sd_policy::WriteRetry`). The card
//!   can be read meanwhile, records wait as for a lost card, and the state is `NotWritable` until a
//!   write works. During a pause a block is read every 5 s: a card that was put in again does not
//!   answer. That, or another card, ends the pauses; a card that answers with an error, or is still
//!   busy, does not. The saves of apps have their own limit, and one that waits goes before the
//!   next try.
//!
//! - **Full card**: the oldest piece of the history makes room for a write that does not fit
//!   (`SdStore::with_room`), once the free space is counted. Without an old piece the session goes
//!   on: records are written while the open segment has slots and wait then, a snapshot is skipped
//!   until there is room, and `StorageStatus::full` tells the user.
//!
//! Every store call is blocking and bounded (a command and a few blocks, or one unit of
//! background work); the task yields or sleeps between them, and the radio's interrupt executor
//! preempts it.
//! A block write also waits out the card's programming time inside the call (see em-sdstore's
//! `sdspi` module: usually under a millisecond, at most 500 ms on a failing card).
//! Keys come from the role through the mesh task ([`serve_keys`]) and are never logged; a key
//! request that times out is withdrawn and the hand-over buffers are wiped.

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::convert::Infallible;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(all(feature = "sd-bench", not(feature = "ui-stress")))]
compile_error!(
    "`sd-bench` logs every backup passphrase: it exists only inside the `ui-stress` bench image"
);

use em_age::{AgeWriter, CHUNK_SIZE, DEFAULT_WRITE_LOG_N};
use em_app::ui_bridge::{HISTORY_CAP, SD, Snapshot, UI_BRIDGE, folder_list};
use em_app::{CryptoHwRng, MESH};
use em_sdstore::browse::{BrowseCursor, Folder};
use em_sdstore::{
    BackupFile, CardError, Export, ExportMeta, LogRecord, OpenError, OpenReport, RecordKind,
    Retention, RoomSearch, SdCard, SdError, SdStore, SnapKind,
};
use em_ui::model::{
    FolderId, NotReadable, StorageCommand, StorageJob, StorageState, StorageStatus, UiNode as _,
};
use embassy_futures::select::select;
#[cfg(not(feature = "lua-apps"))]
use embassy_futures::select::select3;
#[cfg(feature = "lua-apps")]
use embassy_futures::select::select4;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embermesh::role::MeshEvent;
use embermesh::storage::{Storage, StoreError};
use embermesh::ui_tap::UiRole;
use log::{error, info, warn};
use meshcore::rng::Rng as _;
use zeroize::{Zeroize, Zeroizing};

use crate::chip::rng::EspEntropy;
use crate::chip::shared_spi::SdPort;
use crate::pure::sd_policy::{self, CtrTable, FILE_MAX, FullCard, HistoryLoad, Write, WriteRetry};

type Card = SdCard<SdPort>;
pub(super) type Store = SdStore<Card, SdRng>;

/// How often a lost card is probed again.
const LOST_PROBE: Duration = Duration::from_secs(2);
/// How often a slot without a card is probed (a card is meant to go in with the power off).
const NO_CARD_PROBE: Duration = Duration::from_secs(10);
/// How often a card that cannot be used is looked at again.
const UNUSABLE_PROBE: Duration = Duration::from_secs(60);
/// How long the task waits for the mesh task to hand over a key.
const KEY_WAIT: Duration = Duration::from_secs(15);
/// How long a backup waits for the bridge's snapshot of the current tables.
const SNAPSHOT_WAIT: Duration = Duration::from_secs(5);
/// Plaintext bytes handed to the age writer at a time.
const EXPORT_PIECE: usize = 2048;
/// Encrypted bytes written to the backup file per step.
const BACKUP_WRITE: usize = 4096;
/// FAT blocks read per step of the free-space count (a 32 GB card has about 8000, at about
/// 1.7 ms each): a step holds the main executor for about 7 ms.
const FAT_STEP: u32 = 4;
/// Journal slots read per step of the message recount (a folder written before the card kept
/// its message counts, or a rebuilt one).
const RECOUNT_STEP: u16 = 4;
/// How long a halt waits at most for the task: append and commit the waiting records (well under
/// a second), then write the last contacts and channels snapshots. A snapshot is about one
/// block write per 472 bytes: 350 contacts take some 120 blocks, the overflow's cap of 10,000
/// contacts some 3,200, roughly 1 to 4 s on a typical card. The mesh loop stops waiting as soon
/// as the task is done, so this bound only matters for a very large list; a snapshot not
/// finished in time is left unlisted (the card keeps the previous one).
pub const HALT_HOLD_MS: u32 = 4000;
/// The part of [`HALT_HOLD_MS`] the snapshots may take (the rest is for the journal and the
/// commit that comes first, and a margin).
const HALT_SNAPSHOT_MS: u64 = 3300;
/// Most steps of `DeleteOtherIds`: each deletes one file or folder; past this the job stops (a
/// card whose folders never empty).
const DELETE_OLD_MAX_STEPS: u32 = 20_000;
/// Snapshot chunks (472 bytes each) read per step at start-up.
const SNAP_READ_CHUNKS: u32 = 8;

/// The ms clock since boot (64 bits: it never wraps).
fn now_ms() -> u64 {
    Instant::now().as_millis()
}

// --- the RNG -----------------------------------------------------------------------------------

/// The firmware's key-grade RNG (startup-tested, continuous test on every fill) behind the
/// `rand_core` traits em-sdstore and em-age take.
pub struct SdRng(CryptoHwRng<EspEntropy>);

impl core::fmt::Debug for SdRng {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SdRng").finish_non_exhaustive()
    }
}

impl SdRng {
    /// A new handle; `None` if the entropy source fails its startup test.
    fn new() -> Option<Self> {
        crate::RNG.confirm().ok().map(Self)
    }
}

impl rand_core::TryRng for SdRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        let mut b = [0u8; 4];
        self.0.fill_bytes(&mut b);
        Ok(u32::from_le_bytes(b))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut b = [0u8; 8];
        self.0.fill_bytes(&mut b);
        Ok(u64::from_le_bytes(b))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        self.0.fill_bytes(dst);
        Ok(())
    }
}

// Key-grade only: the wrapped handle is the startup-tested `CryptoHwRng`.
impl rand_core::TryCryptoRng for SdRng {}

// --- keys from the role ------------------------------------------------------------------------

/// The key hand-over between this task and the mesh task. Fixed buffers, wiped once taken.
struct Keys {
    want_root: bool,
    want_identity: bool,
    root: [u8; 32],
    /// The number of the identity that `root` is of (`UiRole::sd_identity_gen`), once it is there.
    root_ready: Option<u32>,
    identity: [u8; 64],
    /// `Some(false)`: the role has no key to give.
    identity_ready: Option<bool>,
}

static KEYS: Mutex<CriticalSectionRawMutex, RefCell<Keys>> = Mutex::new(RefCell::new(Keys {
    want_root: false,
    want_identity: false,
    root: [0; 32],
    root_ready: None,
    identity: [0; 64],
    identity_ready: None,
}));
/// Set while a key is wanted, so the mesh task checks [`KEYS`] only then.
static KEYS_WANTED: AtomicBool = AtomicBool::new(false);
static KEYS_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Called by the mesh task after each UI exchange: hands over the keys this task asked for. The
/// root key (an HKDF of the private key) when opening a card; the private key itself only for a
/// backup the user asked to include it in. A request the task has withdrawn (it timed out) is
/// not served: `want_*` is cleared then.
pub fn serve_keys(role: &mut dyn UiRole) {
    if !KEYS_WANTED.swap(false, Ordering::AcqRel) {
        return;
    }
    KEYS.lock(|k| {
        let mut k = k.borrow_mut();
        if k.want_root {
            let r = role.sd_root_key();
            k.root.copy_from_slice(&r[..]);
            k.root_ready = Some(role.sd_identity_gen());
            k.want_root = false;
        }
        if k.want_identity {
            match role.sd_identity_key() {
                Some(key) => {
                    k.identity.copy_from_slice(&key[..]);
                    k.identity_ready = Some(true);
                }
                None => k.identity_ready = Some(false),
            }
            k.want_identity = false;
        }
    });
    KEYS_READY.signal(());
}

/// Withdraws a key request that timed out: no later [`serve_keys`] fills the buffers, and
/// whatever it filled meanwhile is wiped.
fn withdraw_keys() {
    KEYS.lock(|k| {
        let mut k = k.borrow_mut();
        k.want_root = false;
        k.want_identity = false;
        k.root.zeroize();
        k.root_ready = None;
        k.identity.zeroize();
        k.identity_ready = None;
    });
    KEYS_WANTED.store(false, Ordering::Release);
}

/// Asks the mesh task for the root key and waits for it. Also the number of its identity.
async fn fetch_root() -> Option<(Zeroizing<[u8; 32]>, u32)> {
    KEYS.lock(|k| k.borrow_mut().want_root = true);
    KEYS_WANTED.store(true, Ordering::Release);
    MESH.raise(MeshEvent::TIMER);
    let got = with_timeout(KEY_WAIT, async {
        loop {
            KEYS_READY.wait().await;
            let mut out = Zeroizing::new([0u8; 32]);
            let ready = KEYS.lock(|k| {
                let mut k = k.borrow_mut();
                let identity = k.root_ready.take()?;
                out.copy_from_slice(&k.root);
                k.root.zeroize();
                Some(identity)
            });
            if let Some(identity) = ready {
                return (out, identity);
            }
        }
    })
    .await;
    if got.is_err() {
        withdraw_keys();
    }
    got.ok()
}

/// Asks the mesh task for the node's private key and waits for it.
async fn fetch_identity() -> Option<Zeroizing<[u8; 64]>> {
    KEYS.lock(|k| k.borrow_mut().want_identity = true);
    KEYS_WANTED.store(true, Ordering::Release);
    MESH.raise(MeshEvent::TIMER);
    let got = with_timeout(KEY_WAIT, async {
        loop {
            KEYS_READY.wait().await;
            let mut out = Zeroizing::new([0u8; 64]);
            let ready = KEYS.lock(|k| {
                let mut k = k.borrow_mut();
                let r = k.identity_ready.take()?;
                if r {
                    out.copy_from_slice(&k.identity);
                    k.identity.zeroize();
                }
                Some(r)
            });
            match ready {
                Some(true) => return Some(out),
                Some(false) => return None,
                None => {}
            }
        }
    })
    .await;
    if got.is_err() {
        withdraw_keys();
    }
    got.ok().flatten()
}

// --- the rollback counters ---------------------------------------------------------------------

struct Counters {
    table: CtrTable,
    /// The table changed since it was last handed to the mesh loop.
    dirty: bool,
    /// When it was last handed over (this boot).
    last_write: Option<u64>,
    /// The file waiting for the mesh loop.
    pending: Option<([u8; FILE_MAX], usize)>,
}

static CTR: Mutex<CriticalSectionRawMutex, RefCell<Counters>> =
    Mutex::new(RefCell::new(Counters {
        table: CtrTable::new(),
        dirty: false,
        last_write: None,
        pending: None,
    }));

/// Reads `/sd_ctr` at boot (a missing or damaged file is an empty table).
pub async fn load_counters<S: Storage>(s: &mut S) {
    let mut buf = [0u8; FILE_MAX + 1];
    let mut got = 0;
    let r = loop {
        match s.read(sd_policy::PATH, got as u32, &mut buf[got..]).await {
            Ok(0) => break Ok(()),
            Ok(n) => {
                got += n;
                if got == buf.len() {
                    break Ok(());
                }
            }
            Err(e) => break Err(e),
        }
    };
    let table = match r {
        Ok(()) => CtrTable::parse(&buf[..got]),
        Err(StoreError::NotFound) => CtrTable::new(),
        Err(e) => {
            warn!("sd: {} unreadable: {e}", sd_policy::PATH);
            CtrTable::new()
        }
    };
    info!("sd: rollback counters for {} card(s)", table.len());
    CTR.lock(|c| c.borrow_mut().table = table);
}

/// The mesh loop takes the counter file when one waits (see `MeshHooks::take_platform_file`).
pub fn take_counters(
    buf: &mut [u8; em_app::mesh_task::PLATFORM_FILE_MAX],
) -> Option<(&'static str, usize)> {
    let (b, n) = CTR.lock(|c| c.borrow_mut().pending.take())?;
    buf[..n].copy_from_slice(&b[..n]);
    Some((sd_policy::PATH, n))
}

/// The mesh loop's write result: a failed write is tried again with the next change.
pub fn counters_written(ok: bool) {
    if !ok {
        CTR.lock(|c| c.borrow_mut().dirty = true);
    }
}

/// The counter recorded for `card_id`.
fn min_counter(card_id: &[u8; 16]) -> u64 {
    CTR.lock(|c| c.borrow().table.get(card_id))
}

/// Records a committed counter and queues the file when a write is due.
fn note_counter(card_id: &[u8; 16], counter: u64) {
    let now = now_ms();
    CTR.lock(|c| {
        let mut c = c.borrow_mut();
        if c.table.note(card_id, counter) {
            c.dirty = true;
        }
        if c.pending.is_none() && sd_policy::ctr_write_due(c.dirty, c.last_write, now) {
            let mut b = [0u8; FILE_MAX];
            let n = c.table.encode(&mut b);
            c.pending = Some((b, n));
            c.dirty = false;
            c.last_write = Some(now);
        }
    });
}

// --- halt --------------------------------------------------------------------------------------

static HALT: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The store is open and in the ready loop (the only place with writes to finish at a halt).
static STORE_OPEN: AtomicBool = AtomicBool::new(false);
/// The halt work is done (or there was none).
static HALT_DONE: AtomicBool = AtomicBool::new(false);

/// The node is about to halt (the mesh loop has just run its last exchange, which produced the
/// final snapshot): the task stops any backup, writes its waiting records, commits, and writes
/// the snapshot. Returns how long the mesh loop may give it at most, ms; [`halt_done`] ends the
/// wait early.
pub fn prepare_halt() -> u32 {
    HALT_DONE.store(!STORE_OPEN.load(Ordering::Acquire), Ordering::Release);
    HALT.signal(());
    WAKE.signal(());
    HALT_HOLD_MS
}

/// Whether the halt work [`prepare_halt`] started is done.
pub fn halt_done() -> bool {
    HALT_DONE.load(Ordering::Acquire)
}

// --- bench hooks (`sd-bench` only) -------------------------------------------------------------

/// A bench request from the USB console (`tdeck::sd_console`).
#[cfg(feature = "sd-bench")]
#[derive(Clone, Copy, Debug)]
pub enum Bench {
    /// Hex-dump backup `n` to the log, so a test can decrypt it on a computer.
    Dump(u8),
    /// Delete backup `n`.
    Remove(u8),
}

#[cfg(feature = "sd-bench")]
static BENCH: Mutex<CriticalSectionRawMutex, RefCell<heapless::Deque<Bench, 64>>> =
    Mutex::new(RefCell::new(heapless::Deque::new()));

/// Queues a bench request (`sd-bench` only); false when the queue is full.
#[cfg(feature = "sd-bench")]
pub fn bench(b: Bench) -> bool {
    let ok = BENCH.lock(|q| q.borrow_mut().push_back(b).is_ok());
    WAKE.signal(());
    ok
}

/// Wakes the ready loop for a halt or a bench request.
static WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Wakes the ready loop for a request about apps ([`super::app_card`]). Apart from [`WAKE`], because an
/// app can ask without pause, and must not end the pause after a step of card work.
#[cfg(feature = "lua-apps")]
static APP_WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Has the ready loop look at the requests about apps, once it has paused.
#[cfg(feature = "lua-apps")]
pub(super) fn nudge() {
    APP_WAKE.signal(());
}

// --- the task ----------------------------------------------------------------------------------

/// Why a session with an open store ended.
enum End {
    /// A card error: probe again soon.
    Lost,
    /// The node has another identity: its own store is to be opened.
    Again,
    /// The card cannot be used as it is.
    Unusable,
}

/// Maps a store error: card and filesystem errors end the session (the store is reopened).
fn fatal(e: SdError) -> bool {
    matches!(e, SdError::Card | SdError::Fs)
}

struct Task {
    rng: SdRng,
    /// The identity whose store the last session was for, and the root key of that.
    identity: u32,
    root: Zeroizing<[u8; 32]>,
    /// The last session ended because the node has another identity, and the card has not started
    /// since.
    again: bool,
    /// The last contacts snapshot of a card (by its id and the snapshot's generation) that was made of
    /// the role's contacts, or that the role has taken: it holds all of them.
    contacts: Option<([u8; 16], u32)>,
    status: StorageStatus,
    /// Records taken from the bridge, not yet on the card.
    pending: heapless::Vec<LogRecord, 8>,
    /// When records were first seen waiting (for the 2 s rule).
    waiting_since: Option<u64>,
    appended: bool,
    last_checkpoint: u64,
    /// When to write again after a failure.
    retry: WriteRetry,
    /// Whether a write found the card full.
    full: FullCard,
    /// The manifest counter seen last: a higher one says that a commit worked.
    counter: u64,
    /// Whether the message history is still to be read.
    history: HistoryLoad,
    /// The channels snapshot that waits for the contacts snapshot to be written.
    channels: Option<Zeroizing<Vec<u8>>>,
    /// The backup written last this boot (`DeleteBackup` removes it).
    last_backup_no: Option<u8>,
    card_id: [u8; 16],
    /// The card's free space is known (counted in steps after each open).
    counted: bool,
    /// When the count started.
    count_start: Option<Instant>,
}

/// The task that runs the storage task's future from the heap (the PSRAM): the future is about
/// 8.7 KiB, which as an embassy task pool would sit in internal RAM for the whole run. The card
/// is slow, so the PSRAM's access time does not show, and the card's SPI transfers go through
/// the shared bus's own internal buffers, so no DMA reaches the future. Only this wrapper (the
/// pointer and the task header, which a waker may touch from an interrupt) stays in internal RAM.
#[embassy_executor::task]
pub async fn sd_host(task: Pin<Box<dyn Future<Output = ()>>>) {
    task.await;
}

/// The storage task's future, in the heap (the PSRAM), for [`sd_host`].
pub fn sd_task_boxed() -> Pin<Box<dyn Future<Output = ()>>> {
    Box::pin(sd_task())
}

/// The storage task.
async fn sd_task() {
    #[cfg(feature = "sd-bench")]
    warn!(
        "sd-bench: BENCH IMAGE: every backup passphrase is written to this log; never use it on a node in use"
    );
    let Some(mut rng) = SdRng::new() else {
        error!("sd: no key-grade RNG; no card storage");
        return;
    };
    let nonce = {
        use rand_core::TryRng as _;
        let Ok(n) = rng.try_next_u32();
        n
    };
    SD.set_boot_nonce(nonce);
    let mut t = Task {
        rng,
        identity: 0,
        root: Zeroizing::new([0; 32]),
        again: false,
        contacts: None,
        status: StorageStatus::default(),
        pending: heapless::Vec::new(),
        waiting_since: None,
        appended: false,
        last_checkpoint: now_ms(),
        retry: WriteRetry::new(),
        full: FullCard::new(),
        counter: 0,
        history: HistoryLoad::new(),
        channels: None,
        last_backup_no: None,
        card_id: [0; 16],
        counted: false,
        count_start: None,
    };
    t.run().await;
}

impl Task {
    fn set_state(&mut self, s: StorageState) {
        self.status.state = s;
        SD.set_status(self.status);
    }

    /// Takes commands that make no sense in the current state (no card, card unusable).
    fn drop_commands(&self) {
        while let Some(c) = SD.take_command() {
            info!("sd: command {c:?} ignored in state {:?}", self.status.state);
        }
    }

    async fn run(&mut self) -> ! {
        loop {
            let wait = match SdCard::init(SdPort) {
                Ok(card) => {
                    info!(
                        "sd: card {:?}, {} MiB",
                        card.kind(),
                        card.block_count() / 2048
                    );
                    match self.session(card).await {
                        End::Lost => {
                            self.status =
                                sd_policy::lost_status(&self.status, self.retry.is_failing());
                            SD.set_status(self.status);
                            LOST_PROBE
                        }
                        End::Again => {
                            self.again = true;
                            continue;
                        }
                        End::Unusable => UNUSABLE_PROBE,
                    }
                }
                Err((_, e)) => {
                    self.retry.card_failed(e == CardError::NoCard);
                    if core::mem::take(&mut self.again) {
                        // The messages of the new identity wait.
                        self.status = sd_policy::lost_status(&self.status, self.retry.is_failing());
                        SD.set_status(self.status);
                    }
                    if self.status.state == StorageState::NotWritable && !self.retry.is_failing() {
                        self.set_state(StorageState::Lost);
                    }
                    if sd_policy::card_may_return(self.status.state, false) {
                        LOST_PROBE
                    } else {
                        if self.status.state != StorageState::NoCard {
                            info!("sd: no card ({e})");
                        }
                        self.status = StorageStatus::default();
                        SD.set_status(self.status);
                        NO_CARD_PROBE
                    }
                }
            };
            if !matches!(
                self.status.state,
                StorageState::Lost | StorageState::NotWritable
            ) {
                self.drop_commands();
            }
            Timer::after(wait).await;
        }
    }

    /// Opens the store on `card`, then runs it until it fails.
    async fn session(&mut self, card: Card) -> End {
        self.again = false;
        if !self.retry.is_failing() {
            self.set_state(StorageState::Starting);
        }
        // Each time: the node may have another identity since the last session.
        let Some((root, identity)) = fetch_root().await else {
            error!("sd: no key from the role; tried again");
            return End::Lost;
        };
        self.use_identity(identity, &root);
        let mut t0 = Instant::now();
        let mut opened = open(card, root.clone(), false);
        if matches!(opened, Err(OpenError::NoFolder)) {
            self.set_state(StorageState::NeedsConsent);
            info!("sd: no folder for this node on the card; waiting for the user");
            loop {
                SD.changed().await;
                let mut go = false;
                while let Some(c) = SD.take_command() {
                    go |= c == StorageCommand::UseCard;
                }
                if SD.identity_changed() {
                    // Its folder may be there.
                    return End::Again;
                }
                if go {
                    break;
                }
            }
            self.set_state(StorageState::Starting);
            t0 = Instant::now();
            let Ok(card) = SdCard::init(SdPort) else {
                return End::Lost;
            };
            let mut room = RoomSearch::new(card);
            let found = loop {
                let step = room.step(FAT_STEP);
                embassy_futures::yield_now().await;
                if SD.identity_changed() {
                    return End::Again;
                }
                match step {
                    Ok(false) => {}
                    r => break r,
                }
            };
            opened = found.and_then(|_| open(room.into_card(), root, true));
        }
        let (mut store, rep) = match opened {
            Ok(x) => x,
            Err(e) => {
                warn!("sd: open failed: {e}");
                let nr = match e {
                    // Why is not known here. The next start tells whether the card is gone.
                    OpenError::Card => return End::Lost,
                    OpenError::NotFat => NotReadable::NotFat,
                    OpenError::HeaderDamaged => NotReadable::HeaderDamaged,
                    OpenError::Full => NotReadable::Full,
                    OpenError::Fs | OpenError::NoFolder => NotReadable::CardError,
                };
                self.set_state(StorageState::NotReadable(nr));
                return End::Unusable;
            }
        };
        info!(
            "sd: opened in {} ms: created {}, other ids {}, rolled back {}, rebuilt {}, orphans removed {} kept {}, corrupt {}, counter {}",
            t0.elapsed().as_millis(),
            rep.created,
            rep.other_ids,
            rep.rolled_back,
            rep.rebuilt,
            rep.orphans_removed,
            rep.orphans_kept,
            rep.corrupt,
            rep.counter
        );
        if rep.corrupt || rep.rebuilt {
            warn!("sd: stored data was damaged or rebuilt; some history may be missing");
        }
        self.card_id = rep.card_id;
        self.retry.opened(rep.card_id);
        self.status.other_ids = rep.other_ids;
        self.status.damaged = rep.corrupt;
        self.status.rebuilt = rep.rebuilt;
        if rep.rolled_back {
            match self.await_rollback(&mut store).await {
                Ok(()) => {}
                Err(e) => return self.fail(&store, e),
            }
        }
        self.counter = store.counter();
        note_counter(&self.card_id, self.counter);
        match self.start(&mut store, &rep).await {
            Ok(()) => {}
            Err(e) => return self.fail(&store, e),
        }
        match self.ready(&mut store).await {
            Err(e) => self.fail(&store, e),
        }
    }

    /// The next session is for the store of `identity`, with the key `root`. The folder of another one
    /// before it cannot be opened any more: what still waited for that goes, as nothing of it may get
    /// into this one. If the key was changed and changed back meanwhile, it is the same folder.
    fn use_identity(&mut self, identity: u32, root: &Zeroizing<[u8; 32]>) {
        let same = self.root == *root;
        let lost = SD.start_identity(identity, same);
        self.root.copy_from_slice(&root[..]);
        if identity == self.identity {
            return;
        }
        self.identity = identity;
        // The role has forgotten the contacts that only the card had.
        self.contacts = None;
        if same {
            info!("sd: the node has its identity of before again");
            return;
        }
        let lost = lost + self.pending.len();
        info!("sd: the node has another identity; {lost} records of the one before not written");
        self.pending.clear();
        self.waiting_since = None;
        self.appended = false;
        self.channels = None;
        self.last_backup_no = None;
        self.status = StorageStatus {
            state: self.status.state,
            ..StorageStatus::default()
        };
    }

    /// The state of an open store.
    fn open_state(&self) -> StorageState {
        if self.retry.is_failing() {
            StorageState::NotWritable
        } else {
            StorageState::Ready
        }
    }

    /// A write of this task failed.
    fn write_failed(&mut self, what: Write, e: SdError) {
        if !fatal(e) {
            return;
        }
        self.retry.failed(what, now_ms());
        warn!(
            "sd: a write failed; the next one in {} s at the earliest",
            self.retry.wait_ms(now_ms()) / 1000
        );
    }

    /// Reads a block, to learn whether the card is still the one that was started.
    fn probe(&mut self, store: &Store) -> Result<(), SdError> {
        store.probe().map_err(|e| {
            self.retry.card_failed(e == CardError::NoCard);
            SdError::Card
        })
    }

    fn fail(&mut self, store: &Store, e: SdError) -> End {
        if SD.identity_changed() {
            info!("sd: the store of the identity before is closed ({e})");
            return End::Again;
        }
        warn!("sd: store error: {e}");
        if fatal(e) {
            // A write also fails on a card that was put in again.
            let _ = self.probe(store);
            End::Lost
        } else {
            self.set_state(StorageState::NotReadable(match e {
                SdError::Full => NotReadable::Full,
                _ => NotReadable::CardError,
            }));
            End::Unusable
        }
    }

    /// Runs a write that may not fit: the oldest piece of the history makes room for it, if there
    /// is one. `None`: the card is full, which is no error of the card, so the session goes on.
    fn with_room<T>(
        &mut self,
        store: &mut Store,
        write: impl FnMut(&mut Store) -> Result<T, SdError>,
    ) -> Result<Option<T>, SdError> {
        let r = store.with_room(write)?;
        if r.is_none() {
            self.found_full(store)?;
        }
        Ok(r)
    }

    /// A write did not fit. The status says so from the next [`refresh`](Self::refresh) on.
    fn found_full(&mut self, store: &mut Store) -> Result<(), SdError> {
        if !self.full.is_full() {
            warn!("sd: card full; what does not fit is not written");
        }
        // Not counted yet (a halt): any free space counts as more room.
        let free = if self.counted {
            store.usage()?.free_bytes
        } else {
            0
        };
        self.full.found(free);
        Ok(())
    }

    /// The card holds older data than this node saw (or its manifests were rebuilt, so its age
    /// cannot be checked): read-only until the user accepts it. The rollback counter moves only
    /// then.
    async fn await_rollback(&mut self, store: &mut Store) -> Result<(), SdError> {
        if self.status.rebuilt {
            warn!("sd: the card's index was rebuilt and may be older; waiting for the user");
        } else {
            warn!("sd: the card is older than expected; waiting for the user");
        }
        self.set_state(StorageState::NotReadable(NotReadable::RolledBack));
        loop {
            SD.changed().await;
            let mut go = false;
            while let Some(c) = SD.take_command() {
                go |= c == StorageCommand::AcceptRollback;
            }
            if SD.identity_changed() {
                // Nothing may be written to it.
                return Err(SdError::RollbackPending);
            }
            if go {
                break;
            }
        }
        let c = store.accept_rollback()?;
        info!("sd: older card accepted, counter {c}");
        // The user chose this card: its counter replaces the higher one remembered.
        CTR.lock(|t| {
            let mut t = t.borrow_mut();
            t.table.set(&self.card_id, c);
            t.dirty = true;
        });
        Ok(())
    }

    /// After an open: the contacts snapshot to the bridge, the history preload, the status. Both
    /// reads go in bounded steps with a yield between them, or a pause when an app may run.
    async fn start(&mut self, store: &mut Store, rep: &OpenReport) -> Result<(), SdError> {
        // The record whose write failed may have arrived: the open has then recovered it, and it
        // must not be written twice.
        if let Some(r) = self.pending.first()
            && store.is_newest(r)?
        {
            self.pending.remove(0);
            self.appended = true;
        }
        let t0 = Instant::now();
        let mut cur = store.snapshot_begin(SnapKind::Contacts);
        // Reserved once for the whole snapshot: no reallocation leaves copies behind.
        let mut contacts: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::new());
        // Another card, or too little memory, may cost the role some of them: `refresh` sets it again.
        let held = self.contacts.take();
        if contacts.try_reserve_exact(cur.len()).is_err() {
            // Without the card's list the bridge must not produce snapshots (they would replace
            // the card's full list with the internal table): it is not handed anything.
            if held.is_some() && held == cur.generation().map(|g| (rep.card_id, g)) {
                SD.contacts_held();
                info!("sd: no memory for the contacts snapshot, and no need: they are all here");
            } else {
                SD.contacts_not_restored();
                warn!("sd: no memory for the contacts snapshot; contacts stay as they are");
            }
        } else {
            loop {
                let t = Instant::now();
                match store.snapshot_step(&mut cur, SNAP_READ_CHUNKS, &mut |b| {
                    contacts.extend_from_slice(b)
                }) {
                    Ok(true) if !self.history.is_due() => {
                        Timer::after_micros(u64::from(sd_policy::step_pause_us(
                            t.elapsed().as_micros(),
                            crate::chip::shared_spi::display_idle_ms(),
                        )))
                        .await;
                    }
                    Ok(true) => embassy_futures::yield_now().await,
                    Ok(false) => break,
                    Err(SdError::Corrupt) => {
                        warn!("sd: contacts snapshot damaged; not restored");
                        self.status.damaged = true;
                        contacts.clear();
                        break;
                    }
                    Err(e) => return Err(e),
                }
            }
            let n = contacts.len() / em_sdstore::CONTACT_RECORD_LEN;
            SD.restore_contacts(contacts);
            info!(
                "sd: {n} contacts from the card handed over in {} ms",
                t0.elapsed().as_millis()
            );
        }
        embassy_futures::yield_now().await;
        if self.history.is_due() {
            let t0 = Instant::now();
            let mut recs: Vec<LogRecord> = Vec::new();
            let mut card_error = None;
            if recs.try_reserve_exact(HISTORY_CAP).is_ok() {
                let mut cur = store.newest_begin(HISTORY_CAP);
                loop {
                    match store.newest_step(&mut cur, &mut |r| recs.push(r.clone())) {
                        Ok(true) => embassy_futures::yield_now().await,
                        Ok(false) => break,
                        Err(SdError::Corrupt) => {
                            warn!("sd: journal damaged; history preloaded up to the damage");
                            self.status.damaged = true;
                            break;
                        }
                        Err(e) => {
                            if !self.history.failed() {
                                warn!("sd: history not read: {e}; the next open tries again");
                                return Err(e);
                            }
                            // The records come newest first, so the ones read are the newest.
                            warn!("sd: history read up to a card error: {e}");
                            card_error = Some(e);
                            break;
                        }
                    }
                }
                self.history.done();
                let read_ms = t0.elapsed().as_millis();
                // The bridge takes them once its history exists (after the first exchange). Only
                // message records make history: without one there is nothing to wait for.
                let mut added = 0;
                if recs.iter().any(|r| r.kind == RecordKind::Msg) {
                    for _ in 0..10 {
                        added = SD.preload_older(&recs);
                        if added > 0 {
                            break;
                        }
                        Timer::after_millis(300).await;
                    }
                }
                info!(
                    "sd: {} records read in {read_ms} ms, {added} messages preloaded",
                    recs.len()
                );
                if let Some(e) = card_error {
                    return Err(e);
                }
            } else {
                self.history.done();
                warn!("sd: no memory for the history preload");
            }
        }
        self.status.backups = store.backup_count()?;
        self.status.last_backup = store.last_backup();
        self.full = FullCard::new();
        // The free space is counted in steps by the ready loop; until it is known only records
        // that fit in place are written (see `flush`).
        self.counted = false;
        self.count_start = Some(Instant::now());
        self.refresh(store)?;
        info!(
            "sd: ready ({} messages, {} backups){}",
            self.status.messages,
            self.status.backups,
            if rep.created { ", folder created" } else { "" }
        );
        self.set_state(self.open_state());
        Ok(())
    }

    /// Refreshes the card figures in the status, and whether writes fail.
    fn refresh(&mut self, store: &mut Store) -> Result<(), SdError> {
        if matches!(
            self.status.state,
            StorageState::Ready | StorageState::NotWritable
        ) {
            self.status.state = self.open_state();
        }
        if SD.contacts_whole() {
            let snap = store.snapshot_begin(SnapKind::Contacts);
            self.contacts = snap.generation().map(|g| (self.card_id, g));
        }
        if self.counted {
            let u = store.usage()?;
            self.status.total_mb = sd_policy::mb(u.total_bytes);
            self.status.free_mb = sd_policy::mb(u.free_bytes);
            self.status.warn = Retention::default().should_warn(&u);
            if self.full.made_room(u.free_bytes) {
                // The one that did not fit was skipped.
                SD.request_snapshot();
            }
        }
        self.status.full = self.full.is_full();
        // Messages only (not delivery or mark-read records). While a count is not known yet the
        // last figure stays; the recount in `count_step` fills it in.
        if let Some(n) = store.message_count() {
            self.status.messages = n;
        }
        SD.set_status(self.status);
        Ok(())
    }

    /// One step of the free-space count; `true` once it is known.
    fn count_step(&mut self, store: &mut Store) -> Result<bool, SdError> {
        if self.counted {
            return Ok(true);
        }
        // First the message counts a folder may lack. Records written in place between its steps
        // are counted too: it reads the open segment up to its current append point.
        if store.message_count().is_none() {
            if store.recount_step(RECOUNT_STEP)? {
                self.refresh(store)?;
                info!("sd: {} messages counted", self.status.messages);
            }
            return Ok(false);
        }
        if store.usage_step(FAT_STEP)? {
            self.counted = true;
            self.refresh(store)?;
            info!(
                "sd: {} MB free of {} MB, counted in {} ms",
                self.status.free_mb,
                self.status.total_mb,
                self.count_start.map_or(0, |t| t.elapsed().as_millis())
            );
            return Ok(true);
        }
        Ok(false)
    }

    /// Journal records waiting: in the bridge, or taken from it and not yet on the card.
    fn records_waiting(&self) -> usize {
        self.pending.len() + SD.records_waiting()
    }

    /// Appends waiting records when due (`force`: all of them now). While the free space is being
    /// counted only records that need no new clusters are written, unless forced.
    fn flush(&mut self, store: &mut Store, force: bool) -> Result<bool, SdError> {
        let now = now_ms();
        let waiting = self.records_waiting();
        if waiting == 0 || self.no_room_for_records(store)? {
            self.waiting_since = None;
            return Ok(false);
        }
        let since = *self.waiting_since.get_or_insert(now);
        let idle = sd_policy::since(super::last_input_ms(), now);
        if !force && !sd_policy::flush_due(waiting, sd_policy::since(since, now), idle) {
            return Ok(false);
        }
        let any = force || self.counted;
        if !any && !store.append_in_place() {
            return Ok(false);
        }
        SD.take_records(&mut self.pending);
        // One record per append, dropped from the buffer once on the card: if a later one
        // fails, the reopened store recovers the slots already written, and they must not be
        // appended twice.
        let mut full = false;
        let r = sd_policy::write_waiting(&mut self.pending, |r| {
            if !any && !store.append_in_place() {
                return Ok(false);
            }
            if store
                .with_room(|s| s.append(core::slice::from_ref(r)))?
                .is_none()
            {
                full = true;
                return Ok(false);
            }
            self.appended = true;
            self.retry.worked(Write::Record);
            Ok(true)
        });
        if let Err(e) = r {
            self.write_failed(Write::Record, e);
            return Err(e);
        }
        if full {
            // They wait until there is room.
            self.waiting_since = None;
            self.found_full(store)?;
            return Ok(false);
        }
        self.waiting_since = (self.records_waiting() > 0).then_some(now);
        let dropped = SD.take_dropped();
        if dropped > 0 {
            warn!("sd: {dropped} journal records were dropped while the card was away");
        }
        // Only once the free space is counted: `SdStore::prune` needs it to know how full the
        // card is.
        if self.counted {
            match store.prune(Retention::default()) {
                Ok(0) => {}
                Ok(n) => info!("sd: little free space; {n} oldest journal segments deleted"),
                Err(e) => {
                    self.write_failed(Write::Index, e);
                    return Err(e);
                }
            }
        }
        Ok(true)
    }

    /// Whether the card is full for records too: no slot left, no free space, no old piece of the
    /// history to delete. They are not tried again then until that changes.
    fn no_room_for_records(&self, store: &mut Store) -> Result<bool, SdError> {
        if !self.full.is_full() || !self.counted || store.append_in_place() {
            return Ok(false);
        }
        let u = store.usage()?;
        Ok(u.free_bytes == 0 && u.segments < 2)
    }

    /// Notes the manifest counter; a new one says that a commit worked.
    fn committed(&mut self, counter: u64) {
        note_counter(&self.card_id, counter);
        if counter != self.counter {
            self.counter = counter;
            self.retry.worked(Write::Index);
        }
    }

    /// Commits the manifest and notes the counter.
    fn checkpoint(&mut self, store: &mut Store) -> Result<(), SdError> {
        let c = self.with_room(store, |s| s.checkpoint())?;
        self.last_checkpoint = now_ms();
        if let Some(c) = c {
            self.appended = false;
            self.committed(c);
        }
        Ok(())
    }

    /// How long to sleep before the next flush is due (none waiting: a long time).
    fn flush_wait(&self) -> u32 {
        let now = now_ms();
        let Some(since) = self.waiting_since else {
            return 60_000;
        };
        let age = sd_policy::FLUSH_AGE_MS.saturating_sub(sd_policy::since(since, now));
        let idle = sd_policy::FLUSH_UI_IDLE_MS
            .saturating_sub(sd_policy::since(super::last_input_ms(), now));
        age.min(idle).max(10)
    }

    /// The open store's loop.
    async fn ready(&mut self, store: &mut Store) -> Result<core::convert::Infallible, SdError> {
        STORE_OPEN.store(true, Ordering::Release);
        let r = self.ready_loop(store).await;
        STORE_OPEN.store(false, Ordering::Release);
        // A snapshot that was being written is gone with the store, whatever has failed. It is also
        // what the next try writes when nothing else waits.
        SD.request_snapshot();
        r
    }

    async fn ready_loop(
        &mut self,
        store: &mut Store,
    ) -> Result<core::convert::Infallible, SdError> {
        let mut busy = false;
        // The folder the UI looks at, while it is being read.
        let mut browse: Option<(FolderId, BrowseCursor, u32)> = None;
        // How long the last pass worked, for the pause after it.
        let mut worked = Duration::from_ticks(0);
        // Answers every request that waits when this function ends, however it does.
        #[cfg(feature = "lua-apps")]
        let mut apps = super::app_card::Runner::new(self.card_id);
        loop {
            if SD.identity_changed() && !HALT.signaled() {
                #[cfg(feature = "lua-apps")]
                apps.begin_work(store).await?;
                // The bridge hands over only what belongs to this store.
                self.last_writes(store, Instant::now()).await?;
                // The session ends as with an error: see `fail`.
                return Err(SdError::Fs);
            }
            // A halt beats everything, checked at the top of every pass (busy or not).
            if HALT.try_take().is_some() {
                #[cfg(not(feature = "lua-apps"))]
                return self.halt(store).await;
                #[cfg(feature = "lua-apps")]
                return self.halt(store, apps).await;
            }
            // Until the free space is known only records that fit in place are written (anything
            // else starts the count over). Commands and other records wait for it, so it hurries
            // while one does.
            let t0 = Instant::now();
            if !self.count_step(store)? {
                // After a failure the count ends first: another one would start it over, and what
                // waits for its end, as an app's save does, would never have its turn.
                let write = !self.retry.is_failing();
                if write && self.flush(store, false)? {
                    self.refresh(store)?;
                }
                let worked = t0.elapsed();
                #[cfg(feature = "lua-apps")]
                let worked = worked + app_step(&mut apps, store, false).await?;
                let us = sd_policy::count_pause_us(
                    worked.as_micros(),
                    crate::chip::shared_spi::display_idle_ms(),
                    sd_policy::count_awaited(
                        SD.command_waiting(),
                        if write { self.records_waiting() } else { 0 },
                        store.append_in_place(),
                    ),
                );
                // A halt ends the sleep; the top of the loop takes it.
                select(Timer::after_micros(u64::from(us)), WAKE.wait()).await;
                // The sleep may have used up the wake of a bench request: the first pass after
                // the count looks at everything at once instead of sleeping until a wake.
                busy = true;
                continue;
            }
            let wait = if busy {
                Duration::from_micros(u64::from(sd_policy::step_pause_us(
                    worked.as_micros(),
                    crate::chip::shared_spi::display_idle_ms(),
                )))
            } else if self.retry.wait_ms(now_ms()) > 0 {
                Duration::from_millis(u64::from(self.retry.idle_ms(now_ms()).max(10)))
            } else {
                let ckpt = if self.appended {
                    sd_policy::CHECKPOINT_MS
                        .saturating_sub(sd_policy::since(self.last_checkpoint, now_ms()))
                } else {
                    60_000
                };
                Duration::from_millis(u64::from(self.flush_wait().min(ckpt).max(10)))
            };
            // Records, a command, a halt or a bench request end the pause early.
            #[cfg(not(feature = "lua-apps"))]
            select3(SD.changed(), Timer::after(wait), WAKE.wait()).await;
            // A request about apps does so only when the pause that its last step needs is over.
            #[cfg(feature = "lua-apps")]
            {
                let rest = sd_policy::step_pause_us(
                    worked.as_micros(),
                    crate::chip::shared_spi::display_idle_ms(),
                );
                let asked = async {
                    Timer::after_micros(u64::from(rest)).await;
                    APP_WAKE.wait().await;
                };
                select4(SD.changed(), Timer::after(wait), WAKE.wait(), asked).await;
            }
            if HALT.signaled() {
                continue;
            }
            while !SD.identity_changed()
                && let Some(c) = SD.take_command()
            {
                if let StorageCommand::ListFolder(id) = c {
                    let folder = id.0.map_or(Folder::Root, Folder::At);
                    // The request number is the newest one: a request taken here is always the
                    // one waiting, and a newer one replaces it before it is taken.
                    browse = Some((id, store.browse_begin(folder), SD.folder_request()));
                    continue;
                }
                #[cfg(feature = "lua-apps")]
                let long = matches!(
                    c,
                    StorageCommand::Backup { .. } | StorageCommand::DeleteOtherIds
                );
                #[cfg(feature = "lua-apps")]
                if long && let Err(e) = apps.begin_work(store).await {
                    // The command is taken, and the UI has not seen it begin.
                    if matches!(c, StorageCommand::Backup { .. }) {
                        warn!("sd: backup not started: an app's save before it failed");
                        super::app_shelf::backup_failed();
                    }
                    return Err(e);
                }
                // An app's save may have taken a while.
                if SD.identity_changed() {
                    info!("sd: command {c:?} not begun: the node has another identity");
                    #[cfg(feature = "lua-apps")]
                    if matches!(c, StorageCommand::Backup { .. }) {
                        super::app_shelf::backup_failed();
                    }
                } else {
                    self.command(store, c).await?;
                }
                #[cfg(feature = "lua-apps")]
                if long {
                    apps.end_work();
                }
                if HALT.signaled() {
                    break;
                }
            }
            #[cfg(feature = "sd-bench")]
            while let Some(b) = BENCH.lock(|q| q.borrow_mut().pop_front()) {
                self.bench(store, b).await?;
            }
            let t0 = Instant::now();
            #[cfg(feature = "lua-apps")]
            let app_waits = apps.count_awaited();
            #[cfg(not(feature = "lua-apps"))]
            let app_waits = false;
            if self.retry.look(now_ms()) {
                self.probe(store)?;
            }
            let mut did = false;
            busy = false;
            if self.retry.may_write(app_waits, now_ms()) {
                did = self.flush(store, false)?;
                busy = match self.background(store) {
                    Ok(more) => more,
                    Err(e) => {
                        self.write_failed(Write::Index, e);
                        return Err(e);
                    }
                };
            }
            if did || !busy {
                self.refresh(store)?;
            }
            worked = t0.elapsed();
            #[cfg(feature = "lua-apps")]
            {
                worked += app_step(&mut apps, store, true).await?;
                busy |= apps.has_work(true);
            }
            if browse.is_some() {
                // The other tasks run before it, as before an app's step.
                embassy_futures::yield_now().await;
                let t0 = Instant::now();
                browse_step(store, &mut browse)?;
                worked += t0.elapsed();
                busy |= browse.is_some();
            }
        }
    }

    /// One step of the writes besides the journal: a snapshot, a segment, a due commit. Whether
    /// more is to be done.
    fn background(&mut self, store: &mut Store) -> Result<bool, SdError> {
        if let Some(snap) = SD.take_snapshot() {
            self.put_snapshot(store, snap)?;
        }
        // Without room there is nothing more to do now.
        let mut busy = self.with_room(store, |s| s.step())?.unwrap_or(false);
        if !busy && let Some(ch) = self.channels.take() {
            let put = self.with_room(store, |s| s.put_snapshot(SnapKind::Channels, &ch))?;
            busy = put.is_some();
        }
        if sd_policy::checkpoint_due(self.appended, self.last_checkpoint, now_ms()) {
            self.checkpoint(store)?;
        } else {
            // Snapshot switches and segment rolls commit on their own.
            self.committed(store.counter());
        }
        Ok(busy)
    }

    /// The halt: the journal first (append everything waiting, commit), then the last snapshot
    /// the mesh loop produced, within [`HALT_SNAPSHOT_MS`]. Reports done and then waits for the
    /// reset.
    async fn halt(
        &mut self,
        store: &mut Store,
        #[cfg(feature = "lua-apps")] apps: super::app_card::Runner,
    ) -> Result<core::convert::Infallible, SdError> {
        let t0 = Instant::now();
        match self.last_writes(store, t0).await {
            Ok(()) => info!("sd: halt work done in {} ms", t0.elapsed().as_millis()),
            Err(e) => warn!("sd: halt work failed: {e}"),
        }
        // What an app has saved last, in the time that is left.
        #[cfg(feature = "lua-apps")]
        apps.halt(store, t0 + Duration::from_millis(HALT_SNAPSHOT_MS))
            .await;
        STORE_OPEN.store(false, Ordering::Release);
        HALT_DONE.store(true, Ordering::Release);
        loop {
            Timer::after_secs(3600).await;
        }
    }

    /// What belongs on the card before the store is left: records, a commit, the last snapshot.
    async fn last_writes(&mut self, store: &mut Store, t0: Instant) -> Result<(), SdError> {
        while self.flush(store, true)? {}
        match self.checkpoint(store) {
            Ok(()) => {}
            // A card held after a rollback takes no writes.
            Err(SdError::RollbackPending) => return Ok(()),
            Err(e) => return Err(e),
        }
        info!("sd: written and committed");
        let Some(snap) = SD.take_snapshot() else {
            info!("sd: no final snapshot to write");
            return Ok(());
        };
        let t1 = Instant::now();
        self.put_snapshot(store, snap)?;
        let deadline = t0 + Duration::from_millis(HALT_SNAPSHOT_MS);
        loop {
            if !store.snapshot_pending() {
                let Some(ch) = self.channels.take() else {
                    break;
                };
                self.with_room(store, |s| s.put_snapshot(SnapKind::Channels, &ch))?;
            }
            if Instant::now() >= deadline {
                warn!("sd: final snapshot not finished within the hold; the previous one stays");
                return Ok(());
            }
            self.with_room(store, |s| s.step())?;
            embassy_futures::yield_now().await;
        }
        info!(
            "sd: final snapshot written in {} ms",
            t1.elapsed().as_millis()
        );
        Ok(())
    }

    /// Runs a bench request (`sd-bench` only).
    #[cfg(feature = "sd-bench")]
    async fn bench(&mut self, store: &mut Store, b: Bench) -> Result<(), SdError> {
        match b {
            Bench::Remove(n) => {
                let gone = store.backup_delete(n)?;
                info!("sd-bench: backup {n} deleted: {gone}");
                self.status.backups = store.backup_count()?;
                self.refresh(store)?;
            }
            Bench::Dump(n) => {
                let mut off = 0u32;
                let mut buf = [0u8; 64];
                loop {
                    let got = match store.backup_read(n, off, &mut buf) {
                        Ok(g) => g,
                        Err(SdError::Fs) => {
                            warn!("sd-bench: no backup {n}");
                            return Ok(());
                        }
                        Err(e) => return Err(e),
                    };
                    if got == 0 {
                        break;
                    }
                    let mut hex = heapless::String::<128>::new();
                    for b in &buf[..got] {
                        let _ = core::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
                    }
                    info!("sd-bench: dump {n} {off} {hex}");
                    off += got as u32;
                    // Let the log drain.
                    Timer::after_millis(20).await;
                }
                info!("sd-bench: dump {n} end {off}");
            }
        }
        Ok(())
    }

    /// Starts writing a snapshot: contacts now (a bounded first unit, the rest in steps), then
    /// channels once the contacts are on the card. One that does not fit is skipped: the one before
    /// it stays.
    fn put_snapshot(&mut self, store: &mut Store, snap: Snapshot) -> Result<(), SdError> {
        let Snapshot { contacts, channels } = snap;
        self.with_room(store, |s| s.put_snapshot(SnapKind::Contacts, &contacts))?;
        // A newer one replaces a channels snapshot not yet written (dropping it wipes it).
        self.channels = Some(channels);
        Ok(())
    }

    async fn command(&mut self, store: &mut Store, c: StorageCommand) -> Result<(), SdError> {
        info!("sd: command {c:?}");
        match c {
            // `SetOverflow` is applied by the node and never reaches this task; `ListFolder` is
            // taken in the ready loop, which reads the folder.
            StorageCommand::UseCard
            | StorageCommand::AcceptRollback
            | StorageCommand::ListFolder(_)
            | StorageCommand::SetOverflow(_) => {}
            StorageCommand::Backup { include_identity } => {
                self.backup(store, include_identity).await?;
            }
            StorageCommand::DeleteBackup => {
                // The bridge only passes this on after a passphrase was handed out.
                if let Some(n) = self.last_backup_no.take() {
                    let gone = store.backup_delete(n)?;
                    info!("sd: backup {n} deleted: {gone}");
                    self.status.backups = store.backup_count()?;
                }
            }
            StorageCommand::DeleteOtherIds => {
                let total = self.status.other_ids.max(1);
                let mut steps = 0u32;
                loop {
                    if SD.identity_changed() {
                        // One of them may be its folder.
                        break;
                    }
                    let left = store.delete_other_step()?;
                    self.status.other_ids = left;
                    if left == 0 {
                        break;
                    }
                    steps += 1;
                    if steps >= DELETE_OLD_MAX_STEPS {
                        warn!("sd: folders of other identities do not empty; stopped");
                        break;
                    }
                    if HALT.signaled() {
                        info!("sd: deleting old folders stopped by the halt");
                        break;
                    }
                    let pct = sd_policy::pct(u64::from(total - left.min(total)), u64::from(total));
                    self.set_state(StorageState::Working {
                        what: StorageJob::DeleteOld,
                        pct,
                    });
                    embassy_futures::yield_now().await;
                }
                info!("sd: deleting folders of other identities ended");
            }
        }
        self.refresh(store)?;
        self.set_state(self.open_state());
        Ok(())
    }

    /// Writes a backup. The passphrase goes to the UI first; a failed backup is deleted.
    async fn backup(&mut self, store: &mut Store, include_identity: bool) -> Result<(), SdError> {
        let t0 = Instant::now();
        self.status.backup_full = false;
        self.set_state(StorageState::Working {
            what: StorageJob::Backup,
            pct: 0,
        });
        // The latest tables first.
        SD.request_snapshot();
        let fresh = with_timeout(SNAPSHOT_WAIT, async {
            loop {
                if let Some(s) = SD.take_snapshot() {
                    return Some(s);
                }
                if HALT.signaled() {
                    return None;
                }
                select(SD.changed(), WAKE.wait()).await;
            }
        })
        .await;
        if HALT.signaled() {
            // The halt writes the snapshot (if any came) itself.
            info!("sd: backup not started: halting");
            return Ok(());
        }
        if let Ok(Some(snap)) = fresh {
            self.put_snapshot(store, snap)?;
        } else {
            warn!("sd: no fresh snapshot for the backup; the last one is used");
        }
        loop {
            if !self.with_room(store, |s| s.step())?.unwrap_or(false) {
                let Some(ch) = self.channels.take() else {
                    break;
                };
                self.with_room(store, |s| s.put_snapshot(SnapKind::Channels, &ch))?;
            }
            if HALT.signaled() {
                info!("sd: backup not started: halting");
                return Ok(());
            }
            embassy_futures::yield_now().await;
        }
        while self.flush(store, true)? {}
        self.checkpoint(store)?;

        let identity = if include_identity {
            let k = fetch_identity().await;
            if k.is_none() {
                // No passphrase was made yet: nothing to take back.
                warn!("sd: the node key is not available; backup not made");
                return Ok(());
            }
            k
        } else {
            None
        };
        if SD.identity_changed() {
            // This store and the node's key and name do not belong together.
            info!("sd: backup not made: the node has another identity");
            return Ok(());
        }
        let st = UI_BRIDGE.handle().status();
        let meta = ExportMeta {
            node_name: st.name.as_str().into(),
            public_key: st.pub_key,
            firmware: st.firmware.into(),
            created: st.clock.unwrap_or(0),
            identity,
        };
        let estimate = 4096 + u64::from(store.record_count()) * 260;

        let pass = em_sdstore::passphrase(&mut self.rng);
        if !SD.put_passphrase(&pass) {
            error!("sd: the passphrase does not fit the UI; backup not made");
            return Ok(());
        }
        #[cfg(feature = "sd-bench")]
        warn!("sd-bench: backup passphrase {}", pass.as_str());

        let mut file = match store.backup_create() {
            Ok(f) => f,
            Err(e) => {
                warn!("sd: backup not made: {e}");
                SD.discard_passphrase();
                // With room left it is the names that ran out, which is the same error.
                self.status.backup_full = e == SdError::Full && store.usage()?.free_bytes == 0;
                // A full card is no error of the card: the session goes on.
                return if e == SdError::Full { Ok(()) } else { Err(e) };
            }
        };
        let number = file.number();
        let mut ex = store.export_begin(meta);
        let r = self
            .write_backup(store, &mut file, &mut ex, pass, estimate)
            .await;
        if ex.damaged() > 0 {
            warn!(
                "sd: backup {number}: {} damaged part(s) skipped",
                ex.damaged()
            );
            self.status.damaged = true;
        }
        store.export_end(ex);
        match r {
            Ok(true) => {
                store.backup_close(file)?;
                self.last_backup_no = Some(number);
                // It is complete: the UI hears of it before anything else can fail.
                let clock = UI_BRIDGE.handle().status().clock;
                sd_policy::backup_done(&mut self.status, clock);
                SD.set_status(self.status);
                info!(
                    "sd: backup {number} written in {} ms",
                    t0.elapsed().as_millis()
                );
                // The time goes into the card's manifest, so it is still shown after a
                // restart. Without a clock there is no time to keep.
                let Some(t) = clock else {
                    return Ok(());
                };
                match self.with_room(store, |s| s.set_last_backup(t)) {
                    Ok(Some(c)) => {
                        // That commit also took the records appended so far.
                        self.appended = false;
                        self.last_checkpoint = now_ms();
                        self.committed(c);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!("sd: the time of backup {number} was not kept: {e}");
                        // After an error of the card the store must be opened again. That is no
                        // failure of the backup.
                        if fatal(e) {
                            return Err(e);
                        }
                    }
                }
                Ok(())
            }
            Ok(false) => {
                info!("sd: backup {number} cancelled (by the user or a halt)");
                SD.discard_passphrase();
                store.backup_discard(file)
            }
            Err(e) => {
                warn!("sd: backup {number} failed: {e}");
                SD.discard_passphrase();
                let d = store.backup_discard(file);
                if fatal(e) {
                    return Err(e);
                }
                d
            }
        }
    }

    /// Encrypts the export into `file`. `Ok(false)`: cancelled by the user.
    async fn write_backup(
        &mut self,
        store: &mut Store,
        file: &mut BackupFile,
        ex: &mut Export,
        pass: em_sdstore::Passphrase,
        estimate: u64,
    ) -> Result<bool, SdError> {
        let mut out: Vec<u8> = Vec::new();
        out.try_reserve_exact(CHUNK_SIZE + 512)
            .map_err(|_| SdError::Full)?;
        let t0 = Instant::now();
        let mut w = {
            let mut emit = |b: &[u8]| {
                out.extend_from_slice(b);
                true
            };
            AgeWriter::new(
                pass.as_bytes(),
                DEFAULT_WRITE_LOG_N,
                &mut self.rng,
                &mut emit,
            )
            .map_err(|_| SdError::Full)?
        };
        // The writer holds only keys derived from it: the passphrase goes now.
        drop(pass);
        info!("sd: backup key derived in {} ms", t0.elapsed().as_millis());
        let mut piece = Zeroizing::new([0u8; EXPORT_PIECE]);
        let mut done = 0u64;
        let mut last_pct = 0;
        loop {
            if !self.drain(store, file, &mut out).await? {
                return Ok(false);
            }
            if HALT.signaled() {
                return Ok(false);
            }
            let n = store.export_fill(ex, &mut piece[..])?;
            if n == 0 {
                break;
            }
            done += n as u64;
            let mut emit = |b: &[u8]| {
                out.extend_from_slice(b);
                true
            };
            w.push(&piece[..n], &mut emit).map_err(|_| SdError::Full)?;
            let pct = sd_policy::pct(done, estimate.max(done + 1));
            if pct != last_pct {
                last_pct = pct;
                self.set_state(StorageState::Working {
                    what: StorageJob::Backup,
                    pct,
                });
            }
            // Journaling goes on during a long backup.
            self.flush(store, false)?;
        }
        piece.zeroize();
        {
            let mut emit = |b: &[u8]| {
                out.extend_from_slice(b);
                true
            };
            w.finish(&mut emit).map_err(|_| SdError::Full)?;
        }
        self.drain(store, file, &mut out).await
    }

    /// Writes the encrypted bytes waiting in `out` to the backup file, a piece per step.
    /// `Ok(false)` when the user asked to delete the backup meanwhile, or the node is halting.
    async fn drain(
        &mut self,
        store: &mut Store,
        file: &mut BackupFile,
        out: &mut Vec<u8>,
    ) -> Result<bool, SdError> {
        let mut at = 0;
        while at < out.len() {
            let end = (at + BACKUP_WRITE).min(out.len());
            if let Err(e) = store.backup_write(file, &out[at..end]) {
                self.status.backup_full = e == SdError::Full;
                return Err(e);
            }
            at = end;
            embassy_futures::yield_now().await;
            if HALT.signaled() {
                out.clear();
                return Ok(false);
            }
            while let Some(c) = SD.take_command() {
                if c == StorageCommand::DeleteBackup {
                    out.clear();
                    return Ok(false);
                }
                info!("sd: command {c:?} ignored during a backup");
            }
        }
        out.clear();
        Ok(true)
    }
}

/// One step of the folder list the UI asked for; hands it over, and empties `browse`, once it is
/// complete or has failed. Only an error of the card itself is one of the session: a damaged folder
/// of the user's is no damage of the store.
fn browse_step(
    store: &mut Store,
    browse: &mut Option<(FolderId, BrowseCursor, u32)>,
) -> Result<(), SdError> {
    let Some((id, cursor, request)) = browse else {
        return Ok(());
    };
    let r = match store.browse_step(cursor) {
        Ok(None) => return Ok(()),
        Ok(Some(list)) => Ok(list),
        Err(e) => Err(e),
    };
    let lost = r.as_ref().err() == Some(&SdError::Card);
    SD.put_folder(*request, folder_list(*id, r));
    *browse = None;
    if lost { Err(SdError::Card) } else { Ok(()) }
}

/// One step for the apps on the card, if something waits. The other tasks run before it, so that it
/// does not add to the step of the storage task's own work. Returns how long it took.
#[cfg(feature = "lua-apps")]
async fn app_step(
    apps: &mut super::app_card::Runner,
    store: &mut Store,
    counted: bool,
) -> Result<Duration, SdError> {
    if !apps.has_work(counted) {
        return Ok(Duration::from_ticks(0));
    }
    embassy_futures::yield_now().await;
    let t0 = Instant::now();
    apps.step(store, counted)?;
    Ok(t0.elapsed())
}

/// Opens the store on `card` with this task's RNG.
fn open(
    card: Card,
    root: Zeroizing<[u8; 32]>,
    create: bool,
) -> Result<(Store, OpenReport), OpenError> {
    let rng = SdRng::new().ok_or(OpenError::Card)?;
    SdStore::open(card, root, rng, create, &mut min_counter)
}
