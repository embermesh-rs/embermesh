//! The bridge's side of the microSD card store (feature `sd`): what the storage task takes from
//! the on-device UI and what it hands back.
//!
//! The storage task (firmware) owns the card. It talks to the bridge only through [`SdShared`]
//! (normally the static [`SD`]), and never touches the role:
//!
//! | Direction | What | API |
//! |---|---|---|
//! | bridge -> task | journal records (messages, delivery changes, mark-read) | [`SdShared::take_records`] |
//! | bridge -> task | contacts and channels snapshots: 60 s after the tables changed, at most every 15 min, or on request | [`SdShared::take_snapshot`], [`SdShared::request_snapshot`] |
//! | bridge -> task | UI commands (use card, backup, ...) | [`SdShared::take_command`] |
//! | task -> bridge | card state for the UI | [`SdShared::set_status`] |
//! | task -> bridge | the card's contacts snapshot at boot (loads the contacts only the card holds; the contact overflow setting decides whether they are used) | [`SdShared::restore_contacts`] |
//! | UI -> node | "Keep extra contacts on the card" (`StorageCommand::SetOverflow`): never reaches the storage task; the next mesh exchange sets it on the role (no restart), and the state shows in `StorageStatus::overflow` | |
//! | task -> bridge | older messages from the journal at boot | [`SdShared::preload_older`] |
//! | task -> bridge | a backup passphrase, shown once by the UI | [`SdShared::put_passphrase`] |
//! | task -> bridge | the folder the UI asked for with `StorageCommand::ListFolder` | [`folder_list`], [`SdShared::put_folder`] (with the request number) |
//!
//! # The storage task's loop
//!
//! 1. At boot, before anything else: [`SdShared::set_boot_nonce`] with a random `u32`. Journal
//!    uids are `boot_nonce << 32 | message id`, so they never repeat across boots.
//! 2. [`SdShared::set_status`] on every state change (`Starting`, `NeedsConsent`, `Ready`,
//!    `Lost`, ...). The bridge records journal entries only while the state is not `NoCard` and
//!    not an unrecoverable `NotReadable` (not FAT, card error, header damaged), so a node without
//!    a card does no journal work. While `Lost`, up to [`OUTBOX_CAP`] records wait (the oldest
//!    are dropped and counted, see [`SdShared::take_dropped`]).
//! 3. Once the store is open: read the contacts snapshot in steps (`SdStore::snapshot_begin`
//!    and `snapshot_step`, yielding between them) into a buffer reserved once for its length,
//!    and hand it over with [`SdShared::restore_contacts`] (empty when the card has none). This
//!    is mandatory: snapshots are produced only after it, so a contacts snapshot never replaces
//!    the card's full list with the internal table alone. Then read up to `HISTORY_CAP` journal
//!    records newest first in batches of 8 (`SdStore::newest_begin` and `newest_step`, yielding
//!    between them) and give them to [`SdShared::preload_older`] as read, then `Ready`.
//! 4. Loop: wait on [`SdShared::changed`] (or a timer); [`SdShared::take_records`] into an
//!    8-record buffer and append; [`SdShared::take_snapshot`] and `put_snapshot` both kinds;
//!    [`SdShared::take_command`] and run it. Snapshots come on their own at most every
//!    [`SNAPSHOT_MIN_INTERVAL_MS`] (15 min); before a backup call
//!    [`SdShared::request_snapshot`] and write the snapshot it produces, so the latest tables
//!    are on the card. Before an orderly shutdown or reboot the mesh loop asks for one itself
//!    and runs one last exchange (`MeshHooks::ui_halt_exchange`), so the snapshot waits in
//!    [`SdShared::take_snapshot`] when the task is told to halt. A backup creates its
//!    passphrase, hands it to the UI with [`SdShared::put_passphrase`] and wipes its own copy
//!    once the backup ends; on failure [`SdShared::discard_passphrase`]. `DeleteBackup` is
//!    refused ([`StorageError::Unavailable`]) unless a passphrase was handed out since the last
//!    `DeleteBackup` or failure, so the UI never reports a deletion that cannot happen.
//! 5. A store belongs to one identity of the node. Each session gets the root key with the number of
//!    its identity (`UiRole::sd_identity_gen`) and tells it with [`SdShared::start_identity`]. When
//!    the node gets another identity ([`SdShared::identity_changed`]), the task writes what it is still
//!    given, closes the store and starts a new session. Records and the last snapshot from before the
//!    change only go to the session before it, those from after it only to the next one.
//!
//! Every lock here is short: nothing allocates or frees under it (the outbox is reserved with
//! the history, snapshots are built on the mesh task outside the lock and swapped in, a taken
//! value is dropped by the caller).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use em_sdstore::browse::{DirKind, DirList};
use em_sdstore::{
    CHANNEL_ENTRY_LEN, Conv as JConv, Delivery as JDelivery, LogRecord, RecordKind, SENDER_MAX,
    SdError,
};
use em_ui::model::{
    ConvId, Delivery, FileKind, FileRow, FolderError, FolderId, FolderList, FolderRows, MsgId,
    NodeEvent, NotReadable, Passphrase as UiPassphrase, Route, StorageCommand, StorageError,
    StorageState, StorageStatus, TEXT_MAX,
};
use embermesh::role::MeshEvent;
use embermesh::ui_tap::{CONTACT_RECORD_SIZE, UiRole};
use zeroize::{Zeroize, Zeroizing};

use super::history::{Entry, History, LIVE_BASE, NewEntry};
use super::{CONVS_CAP, Conv, State, UI_BRIDGE, UiBridge, bump, convert};

/// Journal records waiting for the storage task; past it the oldest is dropped.
pub const OUTBOX_CAP: usize = 256;
/// A snapshot is produced this long after the first table change since the last one, ms
/// (but not before [`SNAPSHOT_MIN_INTERVAL_MS`] since the last snapshot).
pub const SNAPSHOT_DELAY_MS: u32 = 60_000;
/// Snapshots produced on their own are at least this far apart, ms (card wear: with a large
/// contact list a snapshot is over a megabyte). [`SdShared::request_snapshot`] is not limited.
pub const SNAPSHOT_MIN_INTERVAL_MS: u32 = 15 * 60_000;
/// UI commands waiting for the storage task; more answer [`StorageError::Busy`].
pub const COMMANDS_CAP: usize = 4;

/// The contacts and channels for the card's snapshots.
pub struct Snapshot {
    /// The full contact list (internal table plus overflow, each key once): concatenated
    /// [`CONTACT_RECORD_SIZE`]-byte `contacts3` records, for `SnapKind::Contacts`. Wiped on drop.
    pub contacts: Zeroizing<Vec<u8>>,
    /// Every configured channel: concatenated [`CHANNEL_ENTRY_LEN`]-byte entries (index, then
    /// the 68-byte channel record with its secret), for `SnapKind::Channels`. Wiped on drop.
    pub channels: Zeroizing<Vec<u8>>,
}

impl core::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Snapshot")
            .field("contacts", &(self.contacts.len() / CONTACT_RECORD_SIZE))
            .field("channels", &(self.channels.len() / CHANNEL_ENTRY_LEN))
            .finish()
    }
}

/// The journal outbox, inside the bridge state (records are made where the history changes).
pub(super) struct Journal {
    out: VecDeque<LogRecord>,
    dropped: u32,
    on: bool,
    nonce: u32,
    /// The node has another identity than the storage task's session: so many records at the front
    /// are from before that. Only those are for the session.
    old: Option<usize>,
    /// Messages before this one are of another identity: nothing about them is journaled.
    since: u32,
}

impl Journal {
    /// An empty outbox with room for [`OUTBOX_CAP`] records reserved now.
    pub(super) fn try_new() -> Option<Self> {
        let mut out = VecDeque::new();
        out.try_reserve_exact(OUTBOX_CAP).ok()?;
        Some(Self {
            out,
            dropped: 0,
            on: false,
            nonce: 0,
            old: None,
            since: 0,
        })
    }

    /// The records for the storage task's session.
    fn waiting(&self) -> usize {
        self.old.unwrap_or(self.out.len())
    }

    /// The node has another identity from here on.
    fn identity_changed(&mut self) {
        match self.old {
            None => self.old = Some(self.out.len()),
            // Once more: the one in between has never had a session.
            Some(n) => self.out.truncate(n),
        }
        // Not yet known: see `State::journal_from_here`.
        self.since = u32::MAX;
    }

    /// A new session begins, for the identity the node has now if `now`. With `same`, its store is
    /// that of the session before, and gets the old records too. Returns how many are dropped.
    fn start_identity(&mut self, now: bool, same: bool) -> usize {
        let Some(old) = self.old else { return 0 };
        let dropped = if same { 0 } else { old };
        self.out.drain(..dropped);
        self.old = (!now).then_some(old - dropped);
        dropped
    }

    /// Queues `r`, dropping the oldest when full. Never allocates.
    fn push(&mut self, r: LogRecord) {
        if self.out.len() >= OUTBOX_CAP.min(self.out.capacity()) {
            self.out.pop_front();
            self.old = self.old.map(|n| n.saturating_sub(1));
            self.dropped = self.dropped.saturating_add(1);
        }
        self.out.push_back(r);
    }
}

/// The card side's state that lives outside the (heap) bridge state, so the storage task can
/// report before the first exchange.
pub(super) struct SdSmall {
    status: Option<StorageStatus>,
    rev: u32,
    commands: heapless::Deque<StorageCommand, COMMANDS_CAP>,
    pass: Option<UiPassphrase>,
    /// A backup's passphrase was handed out and the backup was neither deleted nor discarded
    /// since: `DeleteBackup` has something to delete.
    backup_deletable: bool,
    /// The identity the node has (`UiRole::sd_identity_gen`), and the one of the storage task's
    /// session.
    identity: u32,
    session: u32,
    restore: Option<Zeroizing<Vec<u8>>>,
    /// The role is to turn the contact overflow off (`UiRole::ui_overflow_hold`).
    hold_overflow: bool,
    /// The role holds all contacts of the open store: only then may a snapshot replace them.
    restored: bool,
    snapshot: Option<Snapshot>,
    snap_gen: Option<u32>,
    snap_due: Option<u32>,
    /// When the last snapshot was produced (ms clock).
    snap_last: Option<u32>,
    /// The storage task asked for a snapshot now.
    snap_requested: bool,
    nonce: u32,
    /// The contact overflow setting as the UI shows it (the role's, once an exchange ran).
    overflow: bool,
    /// A new setting from the UI, for the role to take at the next exchange.
    overflow_req: Option<bool>,
    /// The folder the UI asked for, until it takes it.
    folder: Option<FolderList>,
    /// Number of the newest accepted folder request. A scan that began for an older one must not
    /// answer a newer request for the same folder ([`SdShared::put_folder`]).
    folder_req: u32,
}

impl SdSmall {
    pub(super) const fn new() -> Self {
        Self {
            status: None,
            rev: 0,
            commands: heapless::Deque::new(),
            pass: None,
            backup_deletable: false,
            identity: 0,
            session: 0,
            restore: None,
            hold_overflow: false,
            restored: false,
            snapshot: None,
            snap_gen: None,
            snap_due: None,
            snap_last: None,
            snap_requested: false,
            nonce: 0,
            overflow: false,
            overflow_req: None,
            folder: None,
            folder_req: 0,
        }
    }

    /// Whether the store that is open, or was last, belongs to another identity than the node has now:
    /// what the user asks for is not for that one, nor for the next.
    fn between_identities(&self) -> bool {
        self.identity != self.session
    }

    /// The node has another identity: nothing that is for the folder of the one before may go on.
    /// Returns what the caller frees outside the lock. The snapshot is left: it may be the last one for
    /// that folder.
    #[must_use]
    fn set_identity(&mut self, identity: u32) -> (Option<Zeroizing<Vec<u8>>>, Option<FolderList>) {
        self.identity = identity;
        self.commands.clear();
        self.backup_deletable = false;
        self.hold_overflow = false;
        self.restored = false;
        self.snap_gen = None;
        self.snap_due = None;
        self.snap_requested = true;
        self.folder_req = self.folder_req.wrapping_add(1);
        (self.restore.take(), self.folder.take())
    }

    fn state(&self) -> StorageState {
        self.status.map(|s| s.state).unwrap_or_default()
    }

    /// Forgets a folder request that waits: its cluster may mean nothing on the next card.
    fn drop_folder_request(&mut self) {
        for _ in 0..self.commands.len() {
            if let Some(c) = self.commands.pop_front()
                && !matches!(c, StorageCommand::ListFolder(_))
            {
                // Cannot fail: a place has just become free.
                let _ = self.commands.push_back(c);
            }
        }
    }
}

/// What the card's `folder` holds, or why it could not be listed, for the UI
/// ([`SdShared::put_folder`]). Without memory for the rows there are none, and `more` is set.
pub fn folder_list(folder: FolderId, r: Result<DirList, SdError>) -> FolderList {
    let result = match r {
        Err(SdError::Card) => Err(FolderError::Card),
        Err(_) => Err(FolderError::Damaged),
        Ok(list) => {
            let mut rows = Vec::new();
            let room = rows.try_reserve_exact(list.rows.len()).is_ok();
            if room {
                rows.extend(list.rows.iter().map(|r| {
                    FileRow {
                        name: r
                            .name
                            .iter()
                            .take_while(|&&b| b != 0)
                            .map(|&b| char::from(b))
                            .collect(),
                        kind: match r.kind {
                            DirKind::Folder(c) => FileKind::Folder(FolderId(Some(c))),
                            DirKind::File { bytes } => FileKind::File { bytes },
                        },
                        hidden: r.hidden,
                    }
                }));
            }
            Ok(FolderRows {
                rows,
                more: list.more || !room,
            })
        }
    };
    FolderList { folder, result }
}

/// Whether the bridge journals in this state.
fn journal_on(st: StorageState) -> bool {
    !matches!(
        st,
        StorageState::NoCard
            | StorageState::NotReadable(
                NotReadable::NotFat
                    | NotReadable::CardError
                    | NotReadable::HeaderDamaged
                    | NotReadable::Full
            )
    )
}

fn jconv(c: ConvId) -> JConv {
    match c {
        ConvId::Dm(p) => JConv::Dm(p),
        ConvId::Channel(i) => JConv::Channel(i),
    }
}

fn uiconv(c: JConv) -> ConvId {
    match c {
        JConv::Dm(p) => ConvId::Dm(p),
        JConv::Channel(i) => ConvId::Channel(i),
    }
}

fn jdelivery(d: Option<Delivery>) -> JDelivery {
    match d {
        None => JDelivery::None,
        Some(Delivery::Sending) => JDelivery::Sending,
        // The journal has no "repeated" state: it is a sent message.
        Some(Delivery::Sent | Delivery::Repeated) => JDelivery::Sent,
        Some(Delivery::Acked) => JDelivery::Acked,
        Some(Delivery::Failed) => JDelivery::Failed,
    }
}

/// The delivery state of a message of an earlier boot: one still being sent then never will be.
fn old_delivery(d: JDelivery) -> Option<Delivery> {
    match d {
        JDelivery::None => None,
        JDelivery::Sending | JDelivery::Failed => Some(Delivery::Failed),
        JDelivery::Sent => Some(Delivery::Sent),
        JDelivery::Acked => Some(Delivery::Acked),
    }
}

fn route_byte(r: Route) -> u8 {
    match r {
        Route::Direct => 0xFE,
        Route::Flood { hops } => hops.min(0xFD),
        Route::Unknown => 0xFF,
    }
}

fn route_of(b: u8) -> Route {
    match b {
        0xFE => Route::Direct,
        0xFF => Route::Unknown,
        hops => Route::Flood { hops },
    }
}

impl State {
    /// The journal uid of a history entry.
    fn uid_of(&self, e: &Entry) -> u64 {
        e.old_uid
            .unwrap_or((u64::from(self.journal.nonce) << 32) | u64::from(e.id.0))
    }

    /// Whether what happens to message `id` is journaled.
    fn journals(&self, id: MsgId) -> bool {
        self.journal.on && id.0 >= self.journal.since
    }

    /// The messages from the next one on belong to the identity that the node has now. The ones that
    /// came with the change may belong to either, so they are not journaled.
    pub(super) fn journal_from_here(&mut self) {
        self.journal.since = self.hist.next_id();
    }

    /// Journals the message `id` (just stored).
    pub(super) fn journal_msg(&mut self, id: MsgId) {
        if !self.journals(id) {
            return;
        }
        let Some(e) = self.hist.get(id) else { return };
        let mut r = LogRecord::new(RecordKind::Msg, jconv(e.conv), self.uid_of(e), e.time);
        r.outgoing = e.outgoing;
        r.sent_as_flood = e.sent_as_flood;
        r.via_app = e.via_app;
        r.route = route_byte(e.route);
        r.snr_x4 = e.snr_x4.unwrap_or(0);
        r.delivery = jdelivery(e.delivery);
        #[cfg(feature = "apps")]
        super::card_apps::hide_unsent(e, &mut r);
        let s = e.sender.as_bytes();
        // Both fit by construction (names are 32 bytes, texts 160, as in the record).
        let _ = r.set_sender(&s[..s.len().min(SENDER_MAX)]);
        let t = e.text().as_bytes();
        let _ = r.set_text(&t[..t.len().min(em_sdstore::TEXT_MAX)]);
        #[cfg(feature = "apps")]
        super::card_apps::mark(e, &mut r);
        self.journal.push(r);
    }

    /// Journals the delivery state of message `id` (just changed).
    pub(super) fn journal_delivery(&mut self, id: MsgId) {
        if !self.journals(id) {
            return;
        }
        let Some(e) = self.hist.get(id) else { return };
        let mut r = LogRecord::new(
            RecordKind::Delivery,
            jconv(e.conv),
            self.uid_of(e),
            self.rtc_now,
        );
        r.outgoing = e.outgoing;
        r.sent_as_flood = e.sent_as_flood;
        r.delivery = jdelivery(e.delivery);
        #[cfg(feature = "apps")]
        super::card_apps::hide_unsent(e, &mut r);
        self.journal.push(r);
    }

    /// Journals that `conv` was read up to message `last`.
    pub(super) fn journal_read(&mut self, conv: ConvId, last: MsgId) {
        if !self.journals(last) {
            return;
        }
        let uid = match self.hist.get(last) {
            Some(e) => self.uid_of(e),
            None => (u64::from(self.journal.nonce) << 32) | u64::from(last.0),
        };
        let r = LogRecord::new(RecordKind::MarkRead, jconv(conv), uid, self.rtc_now);
        self.journal.push(r);
    }

    /// Turns journaling on or off; off forgets what was waiting.
    fn set_journal(&mut self, on: bool, nonce: u32) {
        if !on {
            // Dropping records wipes them; the reserved memory stays (no free here).
            self.journal.out.clear();
            self.journal.old = self.journal.old.map(|_| 0);
        }
        self.journal.on = on;
        self.journal.nonce = nonce;
    }
}

/// One message of an earlier boot, as found in the journal.
struct Pre<'a> {
    r: &'a LogRecord,
    delivery: JDelivery,
    read: bool,
}

impl UiBridge {
    /// Runs `f` on the card side's state; `None` when called from inside another call on it.
    fn with_sd<R>(&self, f: impl FnOnce(&mut SdSmall) -> R) -> Option<R> {
        self.sd
            .lock(|c| c.try_borrow_mut().ok().map(|mut g| f(&mut g)))
    }

    /// The storage revision the UI sees.
    pub(super) fn sd_rev(&self) -> u32 {
        self.with_sd(|d| d.rev).unwrap_or(0)
    }

    /// The card state the UI sees. Before the storage task's first report it is `Starting`: the
    /// card is still being probed (the boot splash waits for it rather than let Home be drawn
    /// while the card holds the shared bus).
    pub(super) fn sd_status(&self) -> StorageStatus {
        let unreported = StorageStatus {
            state: StorageState::Starting,
            ..StorageStatus::default()
        };
        self.with_sd(|d| StorageStatus {
            overflow: d.overflow,
            ..d.status.unwrap_or(unreported)
        })
        .unwrap_or(unreported)
    }

    /// The UI asks the storage task to do something.
    pub(super) fn sd_command(&self, cmd: StorageCommand) -> Result<(), StorageError> {
        // A setting of the node, not a job for the storage task: allowed in every card state.
        if let StorageCommand::SetOverflow(on) = cmd {
            return self.sd_set_overflow(on);
        }
        if let StorageCommand::ListFolder(_) = cmd {
            return self.sd_ask_folder(cmd);
        }
        let r = self
            .with_sd(|d| match d.state() {
                StorageState::NoCard => Err(StorageError::Unavailable),
                _ if d.between_identities() => Err(StorageError::Busy),
                // No backup of this boot to delete: say so instead of a deletion that never
                // happens.
                _ if cmd == StorageCommand::DeleteBackup && !d.backup_deletable => {
                    Err(StorageError::Unavailable)
                }
                StorageState::Working { .. } if cmd != StorageCommand::DeleteBackup => {
                    Err(StorageError::Busy)
                }
                _ => {
                    d.commands.push_back(cmd).map_err(|_| StorageError::Busy)?;
                    if cmd == StorageCommand::DeleteBackup {
                        d.backup_deletable = false;
                    }
                    Ok(())
                }
            })
            .unwrap_or(Err(StorageError::Busy));
        if r.is_ok() {
            self.sd_wake.signal(());
        }
        r
    }

    /// The UI sets "Keep extra contacts on the card". The status shows it at once; the role takes
    /// it at the next exchange (woken here) and saves it with its prefs.
    fn sd_set_overflow(&self, on: bool) -> Result<(), StorageError> {
        let changed = self
            .with_sd(|d| {
                d.overflow_req = Some(on);
                let changed = d.overflow != on;
                if changed {
                    d.overflow = on;
                    bump(&mut d.rev);
                }
                changed
            })
            .ok_or(StorageError::Busy)?;
        if changed {
            self.with(|s| s.event(NodeEvent::Storage));
        }
        self.mesh.raise(MeshEvent::TIMER);
        Ok(())
    }

    /// The UI asks for a folder of the card: only on a ready card. The newest request is the one
    /// that counts, so it takes the place of one that still waits, and a list the UI has not taken
    /// goes.
    fn sd_ask_folder(&self, cmd: StorageCommand) -> Result<(), StorageError> {
        let (r, old) = self
            .with_sd(|d| {
                let r = match d.state() {
                    StorageState::Ready if d.between_identities() => Err(StorageError::Busy),
                    StorageState::Ready => {
                        let waits =
                            |c: &&mut StorageCommand| matches!(c, StorageCommand::ListFolder(_));
                        match d.commands.iter_mut().find(waits) {
                            Some(c) => {
                                *c = cmd;
                                Ok(())
                            }
                            None => d.commands.push_back(cmd).map_err(|_| StorageError::Busy),
                        }
                    }
                    StorageState::Working { .. } => Err(StorageError::Busy),
                    _ => Err(StorageError::Unavailable),
                };
                let old = if r.is_ok() {
                    d.folder_req = d.folder_req.wrapping_add(1);
                    d.folder.take()
                } else {
                    None
                };
                (r, old)
            })
            .unwrap_or((Err(StorageError::Busy), None));
        // Freed here, outside the lock.
        drop(old);
        if r.is_ok() {
            self.sd_wake.signal(());
        }
        r
    }

    /// The UI takes the folder it asked for (one-shot).
    pub(super) fn sd_take_folder(&self) -> Option<FolderList> {
        self.with_sd(|d| d.folder.take()).flatten()
    }

    /// The UI takes the backup passphrase (one-shot).
    pub(super) fn sd_take_passphrase(&self, out: &mut UiPassphrase) -> bool {
        self.with_sd(|d| {
            // Copied straight from our buffer into the UI's and wiped here, with no move of the
            // passphrase in between (a move would leave an unwiped copy behind).
            let Some(p) = d.pass.as_mut() else {
                return false;
            };
            let ok = out.set(p.as_bytes());
            p.clear();
            d.pass = None;
            ok
        })
        .unwrap_or(false)
    }

    /// Called by the UI paths that may have journaled something.
    pub(super) fn sd_poke(&self) {
        self.sd_wake.signal(());
    }

    /// At the start of an exchange, on the mesh task: whether the node has got another identity since
    /// the last one. The card's store belongs to the one before, so it is not told of anything new
    /// from here on. What it still gets are the records that wait and a last snapshot. The contacts
    /// that only that store and the overflow have are forgotten then, as by a restart.
    pub(super) fn sd_identity(&self, role: &mut dyn UiRole) -> bool {
        let identity = role.sd_identity_gen();
        let Some((false, restored)) = self.with_sd(|d| (d.identity == identity, d.restored)) else {
            return false;
        };
        let last = if restored { build_snapshot(role) } else { None };
        role.ui_overflow_forget();
        let old = self.with_sd(|d| {
            let old = d.set_identity(identity);
            (old, last.map(|s| d.snapshot.replace(s)))
        });
        // Wiped and freed here, outside the lock.
        drop(old);
        self.with(|s| s.journal.identity_changed());
        self.sd_wake.signal(());
        true
    }

    /// The card side of an exchange, on the mesh task: hands a restored contacts snapshot to
    /// the role, produces snapshots when due and wakes the storage task when records wait.
    pub(super) fn sd_exchange(&self, role: &mut dyn UiRole, now: u32) {
        let Some((on, nonce, restore)) =
            self.with_sd(|d| (journal_on(d.state()), d.nonce, d.restore.take()))
        else {
            return;
        };
        // Status reported before the state existed: bring the journal in line.
        self.with(|s| {
            if s.journal.on != on || s.journal.nonce != nonce {
                s.set_journal(on, nonce);
            }
        });
        if self.with_sd(|d| core::mem::take(&mut d.hold_overflow)) == Some(true) {
            role.ui_overflow_hold();
        }
        if let Some(bytes) = restore {
            let whole = role.ui_overflow_restore(&bytes).is_some();
            if !whole {
                ::log::warn!("sd: no memory for all contacts of the card; no snapshots");
            }
            self.with_sd(|d| d.restored = whole);
            // The bytes are freed here, outside the lock.
            drop(bytes);
        }
        // The UI's new setting goes to the role; what the role holds is what the UI then shows
        // (at boot, the setting from the prefs file).
        if let Some(on) = self.with_sd(|d| d.overflow_req.take()).flatten() {
            role.ui_set_overflow(on);
        }
        let actual = role.ui_overflow_enabled();
        let moved = self
            .with_sd(|d| {
                let moved = d.overflow != actual;
                if moved {
                    d.overflow = actual;
                    bump(&mut d.rev);
                }
                moved
            })
            .unwrap_or(false);
        if moved {
            self.with(|s| s.event(NodeEvent::Storage));
        }
        if self.with_sd(|d| d.restored) == Some(true) {
            self.sd_snapshot(role, now);
        }
        if self.with(|s| !s.journal.out.is_empty()).unwrap_or(false) {
            self.sd_wake.signal(());
        }
    }

    /// Produces a snapshot [`SNAPSHOT_DELAY_MS`] after the first table change since the last
    /// one, but at most once every [`SNAPSHOT_MIN_INTERVAL_MS`]; or at once when the storage
    /// task asked for one.
    fn sd_snapshot(&self, role: &mut dyn UiRole, now: u32) {
        let table_gen = role.ui_tables_gen();
        let due = self
            .with_sd(|d| {
                if d.snap_requested {
                    return true;
                }
                if d.snap_gen == Some(table_gen) {
                    d.snap_due = None;
                    return false;
                }
                match d.snap_due {
                    None => {
                        let mut t = now.wrapping_add(SNAPSHOT_DELAY_MS);
                        if let Some(last) = d.snap_last {
                            let earliest = last.wrapping_add(SNAPSHOT_MIN_INTERVAL_MS);
                            if (earliest.wrapping_sub(t) as i32) > 0 {
                                t = earliest;
                            }
                        }
                        d.snap_due = Some(t);
                        false
                    }
                    Some(t) => (now.wrapping_sub(t) as i32) >= 0,
                }
            })
            .unwrap_or(false);
        if !due {
            return;
        }
        match build_snapshot(role) {
            Some(snap) => {
                let old = self.with_sd(|d| {
                    d.snap_gen = Some(table_gen);
                    d.snap_due = None;
                    d.snap_last = Some(now);
                    d.snap_requested = false;
                    d.snapshot.replace(snap)
                });
                // A snapshot the task never took is freed here, outside the lock.
                drop(old);
                self.sd_wake.signal(());
            }
            None => {
                ::log::warn!("sd: no memory for the snapshot");
                // Tried again later, a request included.
                self.with_sd(|d| d.snap_due = Some(now.wrapping_add(SNAPSHOT_DELAY_MS)));
            }
        }
    }

    /// Puts the messages of `recs` (journal records of earlier boots, newest first, as
    /// `SdStore::read_newest` yields them) into the history before this boot's messages, with
    /// the ids just below the first id of this boot. Delivery records set the state of their
    /// message (one still being sent then shows as failed); a mark-read record marks the
    /// conversation's earlier messages read, the rest count as unread. Conversations that only
    /// these messages have are added behind the live ones (up to the conversation cap).
    ///
    /// Takes as many of the newest messages as fit beside this boot's. Does nothing (returns 0)
    /// before the first exchange, after a preload, once this boot's messages filled the history
    /// or when the heap cannot hold the new history. Returns the messages added.
    ///
    /// The new history is built outside the lock; the lock only moves this boot's messages
    /// into it and swaps it in.
    pub fn preload_older(&self, recs: &[LogRecord]) -> usize {
        let mut pre: Vec<Pre<'_>> = Vec::new();
        if pre.try_reserve_exact(recs.len()).is_err() {
            return 0;
        }
        for r in recs.iter().rev() {
            match r.kind {
                RecordKind::Msg => pre.push(Pre {
                    r,
                    delivery: r.delivery,
                    read: r.outgoing,
                }),
                RecordKind::Delivery => {
                    if let Some(p) = pre.iter_mut().rev().find(|p| p.r.uid == r.uid) {
                        p.delivery = r.delivery;
                    }
                }
                RecordKind::MarkRead => {
                    for p in pre.iter_mut().filter(|p| p.r.conv == r.conv) {
                        p.read = true;
                    }
                }
            }
        }
        // A few tries: this boot's messages may grow while the new history is built.
        for _ in 0..3 {
            let Some((live, cap, first)) =
                self.with(|s| (s.hist.len(), s.hist.cap(), s.hist.first_id()))
            else {
                return 0;
            };
            if first != LIVE_BASE {
                // Already preloaded, or this boot's first message was evicted.
                return 0;
            }
            let k = pre.len().min(cap.saturating_sub(live));
            if k == 0 {
                return 0;
            }
            let kept = &pre[pre.len() - k..];
            let Some(mut ring) = History::try_new_at(cap, LIVE_BASE - k as u32) else {
                return 0;
            };
            let mut convs: Vec<Conv> = Vec::new();
            if convs.try_reserve_exact(CONVS_CAP).is_err() {
                return 0;
            }
            for p in kept {
                let r = p.r;
                let conv = uiconv(r.conv);
                let mut text: heapless::String<TEXT_MAX> = convert::lossy(r.text());
                let (id, _) = ring.push(NewEntry {
                    conv,
                    outgoing: r.outgoing,
                    sender: convert::name(r.sender()),
                    time: r.time,
                    text: &text,
                    delivery: old_delivery(p.delivery),
                    route: route_of(r.route),
                    snr_x4: (!r.outgoing).then_some(r.snr_x4),
                });
                text.zeroize();
                if let Some(e) = ring.get_mut(id) {
                    e.old_uid = Some(r.uid);
                    e.sent_as_flood = r.sent_as_flood;
                    e.via_app = r.via_app;
                    #[cfg(feature = "apps")]
                    super::card_apps::restore(e, r);
                }
                let unread = u16::from(!p.read);
                match convs.iter().position(|c| c.id == conv) {
                    Some(i) => {
                        let c = &mut convs[i];
                        c.last = id;
                        c.last_time = r.time;
                        c.unread = c.unread.saturating_add(unread);
                    }
                    None if convs.len() < CONVS_CAP => convs.push(Conv {
                        id: conv,
                        unread,
                        last: id,
                        last_time: r.time,
                    }),
                    None => {}
                }
            }
            // Newest activity first, as the bridge keeps them.
            super::small_sort::sort_by_key(&mut convs, |c| core::cmp::Reverse(c.last.0));
            let done = self
                .with(|s| {
                    if !ring.adopt(&mut s.hist) {
                        return false;
                    }
                    core::mem::swap(&mut s.hist, &mut ring);
                    for pc in convs.drain(..) {
                        match s.convs.iter().position(|c| c.id == pc.id) {
                            Some(i) => {
                                let c = &mut s.convs[i];
                                c.unread = c.unread.saturating_add(pc.unread);
                            }
                            // Reserved for CONVS_CAP: pushing never allocates here.
                            None if s.convs.len() < s.convs.capacity().min(CONVS_CAP) => {
                                s.convs.push(pc);
                            }
                            None => {}
                        }
                    }
                    bump(&mut s.revs.messages);
                    bump(&mut s.revs.convs);
                    bump(&mut s.revs.channels);
                    bump(&mut s.revs.status);
                    true
                })
                .unwrap_or(false);
            // The old (now empty, wiped) history or the unused new one is freed here.
            drop(ring);
            drop(convs);
            if done {
                self.changed.signal(());
                return k;
            }
        }
        0
    }
}

/// The snapshot of the role's tables, built on the heap (outside any lock). `None` when the
/// heap cannot hold it.
fn build_snapshot(role: &mut dyn UiRole) -> Option<Snapshot> {
    // Contacts (names and keys) are wiped on drop; reserve exactly once so no reallocation
    // leaves a copy behind.
    let mut count = 0usize;
    role.ui_for_each_contact_record(&mut |_| count += 1);
    let mut contacts: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::new());
    contacts
        .try_reserve_exact(count.saturating_mul(CONTACT_RECORD_SIZE))
        .ok()?;
    let mut ok = true;
    role.ui_for_each_contact_record(&mut |r| {
        if !ok || contacts.capacity() - contacts.len() < r.len() {
            // The table grew between the passes (cannot happen with the role borrowed): a
            // partial snapshot must not replace a good one.
            ok = false;
            return;
        }
        contacts.extend_from_slice(r);
    });
    if !ok {
        return None;
    }
    // Channels hold secrets: reserve exactly once so no reallocation leaves a copy behind.
    let mut n = 0usize;
    role.ui_for_each_channel(&mut |_, _| n += 1);
    let mut channels: Zeroizing<Vec<u8>> = Zeroizing::new(Vec::new());
    channels
        .try_reserve_exact(n.saturating_mul(CHANNEL_ENTRY_LEN))
        .ok()?;
    role.ui_for_each_channel(&mut |i, d| {
        if channels.capacity() - channels.len() < CHANNEL_ENTRY_LEN {
            return;
        }
        channels.push(i);
        channels.extend_from_slice(&[0; 4]);
        channels.extend_from_slice(&d.name);
        channels.extend_from_slice(&d.channel.secret);
    });
    Some(Snapshot { contacts, channels })
}

/// The storage task's handle on a [`UiBridge`]. See the module documentation for the loop it
/// runs.
#[derive(Clone, Copy)]
pub struct SdShared(&'static UiBridge);

impl core::fmt::Debug for SdShared {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("SdShared")
    }
}

/// The handle the firmware's storage task uses (on [`UI_BRIDGE`]).
pub static SD: SdShared = SdShared::new(&UI_BRIDGE);

impl SdShared {
    /// The handle on `bridge`.
    pub const fn new(bridge: &'static UiBridge) -> Self {
        Self(bridge)
    }

    /// Waits until records, a snapshot or a command wait (or the passphrase was taken).
    pub async fn changed(&self) {
        self.0.sd_wake.wait().await;
    }

    /// Sets the boot nonce: the high half of every journal uid of this boot. Call it once,
    /// first, before [`set_status`](Self::set_status).
    pub fn set_boot_nonce(&self, nonce: u32) {
        let on = self
            .0
            .with_sd(|d| {
                d.nonce = nonce;
                journal_on(d.state())
            })
            .unwrap_or(false);
        self.0.with(|s| s.set_journal(on, nonce));
    }

    /// Reports the card state to the UI. A change moves the storage revision and queues
    /// [`NodeEvent::Storage`]. Journaling follows the state (see the module documentation).
    pub fn set_status(&self, st: StorageStatus) {
        let Some((changed, nonce)) = self.0.with_sd(|d| {
            // The overflow setting is the node's, not the card's: a status from the storage task
            // never carries it.
            let st = StorageStatus {
                overflow: false,
                ..st
            };
            let changed = d.status != Some(st);
            if changed {
                d.status = Some(st);
                bump(&mut d.rev);
            }
            if st.state != StorageState::Ready {
                d.drop_folder_request();
            }
            (changed, d.nonce)
        }) else {
            return;
        };
        let on = journal_on(st.state);
        self.0.with(|s| {
            if s.journal.on != on {
                s.set_journal(on, nonce);
            }
            if changed {
                s.event(NodeEvent::Storage);
            }
        });
        if changed {
            self.0.changed.signal(());
        }
    }

    /// The card state last reported.
    pub fn status(&self) -> StorageStatus {
        self.0.sd_status()
    }

    /// Moves waiting journal records, oldest first, into `out` until it is full. Returns how
    /// many were moved. `SdStore::append` takes 8 at a time: use a `heapless::Vec<_, 8>`.
    pub fn take_records<const N: usize>(&self, out: &mut heapless::Vec<LogRecord, N>) -> usize {
        self.0
            .with(|s| {
                let mut n = 0;
                while !out.is_full() && s.journal.waiting() > 0 {
                    let Some(r) = s.journal.out.pop_front() else {
                        break;
                    };
                    s.journal.old = s.journal.old.map(|n| n - 1);
                    // Cannot fail: `out` is not full.
                    let _ = out.push(r);
                    n += 1;
                }
                n
            })
            .unwrap_or(0)
    }

    /// Journal records waiting for the storage task's session.
    pub fn records_waiting(&self) -> usize {
        self.0.with(|s| s.journal.waiting()).unwrap_or(0)
    }

    /// The storage task begins a session with the root key of `identity`
    /// (`UiRole::sd_identity_gen`). What is left of another identity before it can go nowhere: its
    /// folder cannot be opened any more. Returns how many records that were. With `same_key`, the key
    /// is that of the session before (it was changed and changed back): its records stay. Commands
    /// from before the change go in any case.
    pub fn start_identity(&self, identity: u32, same_key: bool) -> usize {
        let started = self.0.with_sd(|d| {
            if d.session == identity {
                return None;
            }
            d.session = identity;
            // Without a history there are no exchanges that would tell.
            let ahead = (identity.wrapping_sub(d.identity) as i32) > 0;
            let old = ahead.then(|| d.set_identity(identity));
            d.commands.clear();
            Some((d.identity == identity, (old, d.snapshot.take())))
        });
        let Some((now, old)) = started.flatten() else {
            return 0;
        };
        // Wiped and freed here, outside the lock.
        drop(old);
        self.0
            .with(|s| s.journal.start_identity(now, same_key))
            .unwrap_or(0)
    }

    /// Whether the node has another identity than the one of [`start_identity`](Self::start_identity).
    /// [`changed`](Self::changed) returns when that happens.
    pub fn identity_changed(&self) -> bool {
        self.0.with_sd(|d| d.between_identities()).unwrap_or(false)
    }

    /// Records dropped because the outbox was full, since the last call.
    pub fn take_dropped(&self) -> u32 {
        self.0
            .with(|s| core::mem::take(&mut s.journal.dropped))
            .unwrap_or(0)
    }

    /// Hands over the card's contacts snapshot (concatenated 152-byte records; empty when the
    /// card has none). The next mesh exchange gives it to the role, which turns the contact
    /// overflow on and keeps the contacts not in its internal table; snapshots are produced
    /// from then on, if there was memory for all contacts. Call it once per opened store; a second
    /// call merges again. A snapshot from before it is dropped, and made again: it may lack contacts
    /// that this card has. The records are wiped when the role has taken them.
    pub fn restore_contacts(&self, records: Zeroizing<Vec<u8>>) {
        self.hold_snapshots(Some(records));
        self.0.mesh.raise(MeshEvent::TIMER);
    }

    /// Instead of [`restore_contacts`](Self::restore_contacts), when the card's contacts cannot be
    /// read into memory: until the next opened store there are no snapshots, and no contact goes from
    /// the node's table into the overflow, where nothing would save it.
    pub fn contacts_not_restored(&self) {
        self.hold_snapshots(None);
        self.0
            .with_sd(|d| d.hold_overflow = d.identity == d.session);
        self.0.mesh.raise(MeshEvent::TIMER);
    }

    /// Instead of [`restore_contacts`](Self::restore_contacts), when the role has all contacts of
    /// the card's snapshot already (see [`contacts_whole`](Self::contacts_whole)): snapshots go on.
    pub fn contacts_held(&self) {
        self.0.with_sd(|d| {
            d.restored = d.identity == d.session;
            d.snap_requested = true;
        });
        self.0.mesh.raise(MeshEvent::TIMER);
    }

    /// Whether the role has every contact that the open store had, so that the snapshots are made
    /// from all of them.
    pub fn contacts_whole(&self) -> bool {
        self.0
            .with_sd(|d| d.restored && d.identity == d.session)
            .unwrap_or(false)
    }

    /// No snapshots until `restore` is with the role.
    fn hold_snapshots(&self, restore: Option<Zeroizing<Vec<u8>>>) {
        let old = self.0.with_sd(|d| {
            if d.between_identities() {
                // Of the identity before.
                return (restore, None);
            }
            d.restored = false;
            d.hold_overflow = false;
            let snapshot = d.snapshot.take();
            d.snap_requested |= snapshot.is_some();
            (core::mem::replace(&mut d.restore, restore), snapshot)
        });
        // Wiped and freed here, outside the lock.
        drop(old);
    }

    /// Asks for a snapshot of the current tables now, outside the 15-minute limit: before a
    /// backup and before an orderly shutdown or reboot. The next mesh exchange (woken here)
    /// produces it, even when nothing changed since the last one; take it with
    /// [`take_snapshot`](Self::take_snapshot) after [`changed`](Self::changed). Before
    /// [`restore_contacts`](Self::restore_contacts) the request waits until the restore.
    pub fn request_snapshot(&self) {
        self.0.with_sd(|d| d.snap_requested = true);
        self.0.mesh.raise(MeshEvent::TIMER);
    }

    /// Takes the latest snapshot (a newer one replaces one not taken).
    pub fn take_snapshot(&self) -> Option<Snapshot> {
        self.0.with_sd(|d| d.snapshot.take()).flatten()
    }

    /// Takes the next command of the UI.
    pub fn take_command(&self) -> Option<StorageCommand> {
        self.0.with_sd(|d| d.commands.pop_front()).flatten()
    }

    /// Whether a command of the UI waits ([`take_command`](Self::take_command) would return one).
    pub fn command_waiting(&self) -> bool {
        self.0.with_sd(|d| !d.commands.is_empty()).unwrap_or(false)
    }

    /// Hands a backup passphrase to the UI, which takes it once
    /// ([`UiNode::take_backup_passphrase`](em_ui::model::UiNode::take_backup_passphrase)); a
    /// passphrase not yet taken is wiped and replaced. Moves the storage revision and queues
    /// [`NodeEvent::Storage`]. False when it does not fit the UI's buffer (nothing is kept).
    pub fn put_passphrase(&self, p: &em_sdstore::Passphrase) -> bool {
        let ok = self
            .0
            .with_sd(|d| {
                // Written in place: no copy of the words is made on the way.
                let slot = d.pass.get_or_insert_with(UiPassphrase::new);
                let ok = slot.set(p.as_bytes());
                if !ok {
                    d.pass = None;
                }
                d.backup_deletable = ok;
                bump(&mut d.rev);
                ok
            })
            .unwrap_or(false);
        self.0.with(|s| s.event(NodeEvent::Storage));
        self.0.changed.signal(());
        ok
    }

    /// Wipes a passphrase the UI has not taken (the backup failed or was cancelled, and its file
    /// is gone): `DeleteBackup` is refused until the next passphrase.
    pub fn discard_passphrase(&self) {
        self.0.with_sd(|d| {
            d.backup_deletable = false;
            if let Some(p) = d.pass.as_mut() {
                p.clear();
                d.pass = None;
                bump(&mut d.rev);
            }
        });
    }

    /// Whether a passphrase waits for the UI.
    pub fn passphrase_waiting(&self) -> bool {
        self.0.with_sd(|d| d.pass.is_some()).unwrap_or(false)
    }

    /// The number of the newest accepted folder request. The storage task reads it when it takes
    /// a `ListFolder` command, and hands it back with the list ([`put_folder`](Self::put_folder)).
    pub fn folder_request(&self) -> u32 {
        self.0.with_sd(|d| d.folder_req).unwrap_or(0)
    }

    /// Hands a folder's list ([`folder_list`]) to the UI, which takes it once
    /// ([`UiNode::take_folder`](em_ui::model::UiNode::take_folder)); it replaces one not taken yet.
    /// `request` is the number the scan began under ([`folder_request`](Self::folder_request)): a
    /// list of a scan that a newer request has passed is dropped, because it would answer that
    /// request (for the same folder, say) with rows read before it. Moves the storage revision
    /// and queues [`NodeEvent::Storage`] when the list is kept.
    pub fn put_folder(&self, request: u32, list: FolderList) {
        let kept = self.0.with_sd(|d| {
            if d.folder_req != request {
                return (false, None);
            }
            bump(&mut d.rev);
            (true, d.folder.replace(list))
        });
        let Some((kept, old)) = kept else {
            return;
        };
        // Freed here, outside the lock.
        drop(old);
        if kept {
            self.0.with(|s| s.event(NodeEvent::Storage));
            self.0.changed.signal(());
        }
    }

    /// [`UiBridge::preload_older`].
    pub fn preload_older(&self, recs: &[LogRecord]) -> usize {
        self.0.preload_older(recs)
    }
}
