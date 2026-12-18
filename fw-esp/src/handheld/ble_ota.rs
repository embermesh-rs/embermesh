//! The Bluetooth upload (feature `handheld-ota`): the port behind em-app's update service, the
//! image ring, the writer task and the list of bonds trusted for updates.
//!
//! - The BLE task calls the port ([`BlePort`]) for every read and write of the service. Each
//!   call only parses, copies and queues, under one short lock: the session rules are
//!   [`crate::pure::handheld_ota::ble`], the install rules the update controller's
//!   ([`crate::handheld::ota`]).
//! - The writer task ([`writer_task`], on the main executor) does the slow work one job at a
//!   time, in the steps of [`crate::pure::handheld_ota::ble_writer`]: a CHECK or a BEGIN (the
//!   header and signature check), then the image from the ring into the inactive slot, then the
//!   read-back. The ring (8 KiB, on the heap) exists only while a session runs; the session ends
//!   when its link goes, on CANCEL, on a protocol violation, after a stall or the overall limit,
//!   and every such end counts against the Bluetooth gate.
//! - CHECK and BEGIN are taken only from a link whose bond the store holds and the trust list
//!   marks, while the PIN is one of the user's own ([`BleFacts::peer_refusal`]); BEGIN also
//!   needs the gate open.
//! - The trust list ([`TrustList`]) holds the bonds made while the stack ran with a passkey of
//!   the user's own, each with a tag of its keys, so a bond replaced under the same identity is
//!   never trusted. It follows the bond store through em-app's bond events, and the mesh loop
//!   keeps it in [`TRUST_PATH`].
//!
//! This module logs no passkey, key, image byte or bond address (a peer shows as the last two
//! octets of its address at most, as on the screen).

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use em_app::ble::ota_port::{BleOtaPort, BondEvent, OTA_NOTIFY, OtaLink, set_ota_port};
use em_app::ble::ota_proto::{
    self as proto, Check, Ctrl, CtrlError, INFO_LEN, Info, STATUS_LEN, State as Wire, text16,
};
use em_app::ble::{PeerId, StoredBond};
use embassy_futures::select::select;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use embermesh::ota_image::KeyPolicy;
use embermesh::storage::{Storage, StoreError};
use log::{info, warn};

use crate::chip::ota as chip_ota;
use crate::handheld::ota::{self, Upload};
use crate::pure::handheld_ota::ble::{
    DATA_SLOTS, DataOutcome, InfoFacts, Job, JobKind, KEY_TAG_LEN, MAX_TRUST, Notice, PeerKey,
    Port, RING_LEN, Refusal, StateView, TRUST_FILE_MAX, TRUST_PATH, TrustEntry, TrustList, WINDOW,
    decode_trust, info_flags, max_chunk, newer_code, reason_code, source_code, state_code,
    trust_code, window, worth_notifying,
};
use crate::pure::handheld_ota::ble_writer::{Hw, Writer};
use crate::pure::handheld_ota::controller::{BleFacts, PackageInfo, Source, State};
use crate::pure::handheld_ota::json::Reason;
use crate::pure::handheld_ota::ui_view::BleRowFacts;
use crate::reexport::alloc::boxed::Box;
use crate::reexport::alloc::vec::Vec;

const _: () = assert!(MAX_TRUST == em_app::ble::MAX_BONDS);
const _: () = assert!(KEY_TAG_LEN == em_app::ble::KEY_TAG_LEN);
const _: () = assert!(RING_LEN as u32 == proto::WINDOW && WINDOW == proto::WINDOW);
const _: () = assert!(TRUST_FILE_MAX <= em_app::mesh_task::PLATFORM_FILE_MAX);
// A full credit window of chunks waits in the stack's queue for the link (and holds as many
// packets of the pool) while the executor is held up: both have room for it and for the other
// traffic beside it (the 16 packets the stack ran with before, for the other link and the
// notifications), so no image write is ever dropped for want of room.
const _: () = assert!(trouble_host::config::L2CAP_RX_QUEUE_SIZE >= DATA_SLOTS as usize + 16);
const _: () = assert!(trouble_host::config::DEFAULT_PACKET_POOL_SIZE >= DATA_SLOTS as usize + 16);

/// Bytes the writer takes out of the ring per flash write call.
const CHUNK: usize = 1024;
/// While idle, how often the writer reads again whether an update could be taken (a flash
/// read of `otadata`), seconds.
const POSSIBLE_EVERY_S: u64 = 30;
/// The running image is confirmed this long after the boot when it stays healthy.
const CONFIRM_AFTER_S: u64 = crate::HEALTHY_AFTER.as_secs();

/// The stack runs with the default passkey: set by a successful `chip::ble::start` only, so it
/// stays "default" (refusing) when BLE never started.
static BOOT_PASSKEY_DEFAULT: AtomicBool = AtomicBool::new(true);
/// The saved passkey is the default (mirrored from the prefs by the mesh loop).
static SAVED_PIN_DEFAULT: AtomicBool = AtomicBool::new(true);
/// The device restarts into a new image now.
static RESTARTING: AtomicBool = AtomicBool::new(false);
/// Wakes the writer task.
static WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// What the port keeps: the session rules, the ring, the trust list and what was notified.
struct Inner {
    port: Port,
    /// The image ring, while a session runs.
    ring: Option<Box<[u8]>>,
    trust: TrustList,
    /// The trust file was handed to the mesh loop and not reported yet.
    trust_in_flight: bool,
    /// The last STATE notified, and to which link.
    sent: Option<(u32, StateView)>,
    /// A periodic STATE is due (once a second while receiving).
    tick_due: bool,
    /// Whether an update could be taken, as last read (`otadata`; refreshed by the writer).
    possible: Result<(), Reason>,
    /// When `possible` was read, seconds since boot.
    possible_at_s: u64,
}

static INNER: Mutex<CriticalSectionRawMutex, RefCell<Inner>> = Mutex::new(RefCell::new(Inner {
    port: Port::new(),
    ring: None,
    trust: TrustList::new(),
    trust_in_flight: false,
    sent: None,
    tick_due: false,
    // Refusing until the writer read it.
    possible: Err(Reason::Busy),
    possible_at_s: 0,
}));

fn inner<R>(f: impl FnOnce(&mut Inner) -> R) -> R {
    INNER.lock(|i| f(&mut i.borrow_mut()))
}

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// A bond's identity as the trust list keeps it.
const fn key_of(p: PeerId) -> PeerKey {
    let a = p.addr;
    [p.addr_kind, a[0], a[1], a[2], a[3], a[4], a[5]]
}

/// A stored bond as the trust list keeps it.
const fn entry_of(b: &StoredBond) -> TrustEntry {
    TrustEntry {
        id: key_of(b.id),
        tag: b.key_tag,
    }
}

/// The label of a peer on the device: the last two octets of its address as shown (`4F:2A`).
const fn label_of(k: &PeerKey) -> [u8; 2] {
    [k[2], k[1]]
}

/// Records whether the stack runs with the default passkey, before its tasks are spawned
/// (`chip::ble::start`). Dropped without [`Self::keep`] (a spawn failed), it puts back
/// "default", which refuses.
#[must_use = "dropping it at once puts the default back"]
pub struct BootPasskey(());

impl BootPasskey {
    /// Records `default` for the stack about to start.
    pub fn arm(default: bool) -> Self {
        BOOT_PASSKEY_DEFAULT.store(default, Ordering::Release);
        Self(())
    }

    /// The stack started: the record stays.
    pub fn keep(self) {
        core::mem::forget(self);
    }
}

impl Drop for BootPasskey {
    fn drop(&mut self) {
        BOOT_PASSKEY_DEFAULT.store(true, Ordering::Release);
    }
}

/// Records whether the saved passkey is the default (the mesh loop, after every step).
pub fn note_saved_pin_default(default: bool) {
    SAVED_PIN_DEFAULT.store(default, Ordering::Release);
}

/// The device restarts into the new image now: STATE says so before the reboot.
pub fn note_restarting() {
    RESTARTING.store(true, Ordering::Release);
    OTA_NOTIFY.signal(());
}

fn pins() -> (bool, bool) {
    (
        BOOT_PASSKEY_DEFAULT.load(Ordering::Acquire),
        SAVED_PIN_DEFAULT.load(Ordering::Acquire),
    )
}

/// Whether the Bluetooth PIN is the default one: the passkey the stack runs with, or the saved
/// one. `start ota` over the app link is refused while it is.
pub fn pin_is_default() -> bool {
    let (live, saved) = pins();
    live || saved
}

/// The gate's facts for `peer`, as they are now.
fn facts(peer: Option<PeerKey>) -> BleFacts {
    let (live, saved) = pins();
    let (stored, trusted) = inner(|i| {
        peer.map_or((false, false), |p| {
            (i.trust.is_stored(&p), i.trust.is_trusted(&p))
        })
    });
    BleFacts {
        live_pin_default: live,
        saved_pin_default: saved,
        stored,
        trusted,
    }
}

/// What the update page's Bluetooth row shows.
pub fn row_facts(enabled: bool) -> BleRowFacts {
    let (live, saved) = pins();
    let (any_stored, any_trusted) = inner(|i| (i.trust.any_stored(), i.trust.any_trusted()));
    let (locked, busy) = ota::with(|m| (m.ble_gate().is_locked(), m.busy()));
    BleRowFacts {
        enabled,
        live_pin_default: live,
        saved_pin_default: saved,
        locked,
        busy,
        any_stored,
        any_trusted,
    }
}

const fn ctrl_err(r: Refusal) -> CtrlError {
    match r {
        Refusal::UnknownOp => CtrlError::UnknownOp,
        Refusal::BadLength => CtrlError::BadLength,
        Refusal::HeaderIncomplete => CtrlError::HeaderIncomplete,
        Refusal::NotThisSession => CtrlError::NotThisSession,
        Refusal::NotNow => CtrlError::NotNow,
    }
}

/// Whether the state shows a session's or an image's facts (not idle, not a URL check).
const fn shows_session(s: &State) -> bool {
    matches!(
        s,
        State::Receiving { .. }
            | State::Verifying
            | State::AwaitDecision { .. }
            | State::Activated { .. }
            | State::Failed(_)
    )
}

/// What STATE tells `link` now (redacted unless the link's identity owns what is shown).
fn view(link: &OtaLink) -> StateView {
    let now = now_ms();
    let (st, last, total, busy) =
        ota::with(|m| (m.state().clone(), m.last_session(), m.total(), m.busy()));
    let peer = link.peer.map(key_of);
    let (owned, taken) = inner(|i| {
        let owned = matches!(last, Some((id, Source::Ble { .. })) if i.port.owner_session() == Some(id))
            && i.port.mine(peer);
        (owned, i.port.session().map(|s| s.taken))
    });
    let mine = owned && shows_session(&st);
    let acked = match &st {
        State::Receiving { got, .. } => taken.unwrap_or(*got),
        State::Verifying | State::AwaitDecision { .. } | State::Activated { .. } => total,
        _ => 0,
    };
    let v = StateView {
        state: state_code(&st),
        reason: match st {
            State::Failed(r) => reason_code(r),
            _ => 0,
        },
        mine,
        refused: false,
        custom: matches!(
            st,
            State::AwaitDecision {
                deadline: Some(_),
                ..
            }
        ),
        restarting: RESTARTING.load(Ordering::Acquire),
        busy,
        session: last.map_or(0, |l| l.0),
        acked,
        total,
        left_s: st.left_s(now),
        source: source_code(last.map(|l| l.1)),
    };
    v.redacted()
}

fn wire(v: &StateView) -> [u8; STATUS_LEN] {
    let mut flags = 0;
    for (on, bit) in [
        (v.mine, proto::state_flags::MINE),
        (v.refused, proto::state_flags::REFUSED),
        (v.custom, proto::state_flags::CUSTOM),
        (v.restarting, proto::state_flags::RESTARTING),
        (v.busy, proto::state_flags::BUSY),
    ] {
        if on {
            flags |= bit;
        }
    }
    Wire {
        state: v.state,
        reason: v.reason,
        flags,
        session: v.session,
        acked: v.acked,
        total: v.total,
        left_s: v.left_s.map_or(proto::LEFT_NONE, |s| {
            u16::try_from(s).unwrap_or(proto::LEFT_NONE - 1)
        }),
        source: v.source,
    }
    .encode()
}

/// Queues a CHECK or BEGIN of `link` for the writer.
fn job(link: &OtaLink, kind: JobKind, file_len: u32) -> Result<(), CtrlError> {
    let peer = link.peer.map(key_of);
    let now = now_ms();
    let queued =
        inner(|i| i.port.request(link.conn_id, peer, kind, file_len, now)).map_err(ctrl_err)?;
    if queued {
        WAKE.signal(());
    } else {
        // A cached verdict waits as a notice.
        OTA_NOTIFY.signal(());
    }
    Ok(())
}

/// The port em-app's update service calls (see the module docs).
pub struct BlePort;

impl BleOtaPort for BlePort {
    fn info(&self, link: &OtaLink, out: &mut [u8; INFO_LEN]) {
        let peer = link.peer.map(key_of);
        let f = facts(peer);
        let possible = inner(|i| i.possible);
        let (refusal, gate, busy) = ota::with(|m| (m.ble_refusal(Some(f)), m.ble_gate(), m.busy()));
        let refuse = refusal.or(busy.then_some(Reason::Busy)).or(possible.err());
        let key = match chip_ota::key_policy() {
            KeyPolicy::Release(k) => Some(k),
            KeyPolicy::DevUnsigned => None,
        };
        let unconfirmed = possible == Err(Reason::Unconfirmed);
        let (flags, flags2) = info_flags(InfoFacts {
            live_pin_default: f.live_pin_default,
            saved_pin_default: f.saved_pin_default,
            stored: f.stored,
            trusted: f.trusted,
            accepting: refuse.is_none(),
            has_key: key.is_some(),
            unconfirmed,
            ble_locked: gate.is_locked(),
            busy,
        });
        let (board, role) = chip_ota::target().unwrap_or(("", ""));
        let unconfirmed_s = if unconfirmed {
            let left = CONFIRM_AFTER_S.saturating_sub(Instant::now().as_secs());
            u16::try_from(left).unwrap_or(u16::MAX)
        } else {
            0
        };
        *out = Info {
            flags,
            refuse: refuse.map_or(0, reason_code),
            flags2,
            att_mtu: link.att_mtu,
            max_chunk: max_chunk(link.att_mtu),
            window: window(max_chunk(link.att_mtu)),
            slot_max: crate::chip::flash::ota_slots().map_or(0, |s| s.inactive.len),
            unconfirmed_s,
            board: text16(board),
            role: text16(role),
            version: text16(embermesh::version::VERSION),
            ota_pubkey: key.unwrap_or([0; 32]),
        }
        .encode();
    }

    fn ctrl(&self, link: &OtaLink, data: &[u8]) -> Result<(), CtrlError> {
        // The stack checks the attribute permission; checked again, it costs nothing.
        if !link.authenticated {
            return Err(CtrlError::NotNow);
        }
        let conn = link.conn_id;
        match Ctrl::parse(data)? {
            Ctrl::HeaderPut { off, data } => {
                inner(|i| i.port.header_put(conn, off, data)).map_err(ctrl_err)
            }
            Ctrl::Check { file_len } => {
                // Only a trusted bond under the user's PIN may have headers checked (the
                // signature check is costly); the lock does not matter to a CHECK.
                if facts(link.peer.map(key_of)).peer_refusal().is_some() {
                    return Err(CtrlError::NotNow);
                }
                job(link, JobKind::Check, file_len)
            }
            Ctrl::Begin { file_len } => job(link, JobKind::Begin, file_len),
            Ctrl::Cancel { session } => {
                // A staged or installed image is the device's to decide.
                if ota::with(|m| {
                    matches!(
                        m.state(),
                        State::AwaitDecision { .. } | State::Activated { .. }
                    )
                }) {
                    return Err(CtrlError::NotNow);
                }
                let id = inner(|i| i.port.cancel(conn, session)).map_err(ctrl_err)?;
                if !ota::with(|m| m.cancel_ble(id)) {
                    info!("ota ble: cancel of session {id} found it ending already");
                }
                WAKE.signal(());
                Ok(())
            }
        }
    }

    fn data(&self, link: &OtaLink, data: &[u8]) {
        // Too short for its offset: an empty chunk, which only a session refuses.
        let (off, payload) = proto::parse_data(data).unwrap_or((u32::MAX, &[]));
        let now = now_ms();
        let chunk = max_chunk(link.att_mtu);
        let r = inner(|i| {
            let Inner { port, ring, .. } = i;
            match ring.as_deref_mut() {
                Some(ring) => port.data(link.conn_id, off, payload, chunk, ring, now),
                None => DataOutcome::Dropped,
            }
        });
        match r {
            DataOutcome::Accepted => WAKE.signal(()),
            DataOutcome::Violation => {
                warn!("ota ble: image write out of order or over the credit; session fails");
                WAKE.signal(());
            }
            DataOutcome::Dropped => {}
        }
    }

    fn state(&self, link: &OtaLink, out: &mut [u8; STATUS_LEN]) {
        *out = wire(&view(link));
    }

    fn next_notify(&self, link: &OtaLink, out: &mut [u8; STATUS_LEN]) -> bool {
        let conn = link.conn_id;
        match inner(|i| i.port.take_notice(conn)) {
            Some(Notice::Check(v)) => {
                *out = match v {
                    Ok(info) => Check {
                        reason: 0,
                        trust: trust_code(info.trust),
                        newer: newer_code(info.newer),
                        // Bare, as INFO's (the header's text is `v1.19.0.2`).
                        version: text16(proto::bare_version(&info.version)),
                    },
                    Err(r) => Check {
                        reason: reason_code(r),
                        trust: 0,
                        newer: proto::newer::UNKNOWN,
                        version: [0; proto::TEXT_LEN],
                    },
                }
                .encode();
                return true;
            }
            Some(Notice::Refused(r)) => {
                *out = wire(&view(link).refusal(reason_code(r)));
                return true;
            }
            None => {}
        }
        let v = view(link);
        let send = inner(|i| {
            let send = match &i.sent {
                Some((c, old)) if *c == conn => worth_notifying(old, &v, i.tick_due),
                _ => true,
            };
            if send {
                i.sent = Some((conn, v));
                i.tick_due = false;
            }
            send
        });
        if send {
            *out = wire(&v);
        }
        send
    }

    fn link_down(&self, conn_id: u32) {
        inner(|i| {
            i.port.link_down(conn_id);
            if i.sent.is_some_and(|s| s.0 == conn_id) {
                i.sent = None;
            }
        });
        WAKE.signal(());
    }

    fn bond_event(&self, e: BondEvent<'_>) {
        let entries = |stored: &[StoredBond]| {
            let mut v = heapless::Vec::<TrustEntry, MAX_TRUST>::new();
            for b in stored.iter().take(MAX_TRUST) {
                // `take` keeps it within capacity.
                let _ = v.push(entry_of(b));
            }
            v
        };
        // The list changes under the lock; the log lines come after it.
        match e {
            BondEvent::Paired {
                id,
                trusted_now,
                stored,
            } => {
                let stored = stored.map(entries);
                let (trusted, marks) = inner(|i| {
                    let id = key_of(id);
                    i.trust.paired(id, trusted_now, stored.as_deref());
                    (i.trust.is_trusted(&id), i.trust.marks().len())
                });
                if stored.is_none() {
                    warn!(
                        "ota ble: bond store unreadable after a pairing; that bond is not trusted"
                    );
                }
                info!(
                    "ota ble: pairing {} for updates; {marks} bond(s) trusted",
                    if trusted { "trusted" } else { "not trusted" },
                );
            }
            BondEvent::Stored(stored) => {
                let stored = entries(stored);
                inner(|i| i.trust.stored(&stored));
            }
            BondEvent::FactoryReset => {
                inner(|i| i.trust.factory_reset());
                info!("ota ble: factory reset; no bond is trusted for updates");
            }
        }
    }

    fn boot_passkey_default(&self) -> bool {
        BOOT_PASSKEY_DEFAULT.load(Ordering::Acquire)
    }
}

static PORT: BlePort = BlePort;

/// Reads the trust list at boot (a missing or damaged file trusts no bond), sets the port, and
/// spawns the writer task. Call before BLE starts: its first bond event must find the port.
pub async fn install<S: Storage>(s: &mut S, spawner: embassy_executor::Spawner) {
    load_trust(s).await;
    set_ota_port(&PORT);
    match writer_task() {
        Ok(t) => spawner.spawn(t),
        Err(_) => warn!("ota ble: writer task not started; Bluetooth uploads are refused"),
    }
}

async fn load_trust<S: Storage>(s: &mut S) {
    let mut buf = [0u8; TRUST_FILE_MAX + 1];
    let mut got = 0;
    let r = loop {
        match s.read(TRUST_PATH, got as u32, &mut buf[got..]).await {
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
    match r {
        Ok(()) => match decode_trust(&buf[..got]) {
            Ok(ids) => {
                inner(|i| i.trust.loaded(&ids));
                info!("ota ble: {} bond(s) trusted for updates", ids.len());
            }
            Err(e) => warn!("ota ble: {TRUST_PATH} refused ({e:?}); no bond is trusted"),
        },
        Err(StoreError::NotFound) => {}
        Err(e) => warn!("ota ble: {TRUST_PATH} unreadable: {e}; no bond is trusted"),
    }
}

/// The mesh loop takes the trust file when it changed (see `MeshHooks::take_platform_file`).
pub fn take_trust_file(buf: &mut [u8; em_app::mesh_task::PLATFORM_FILE_MAX]) -> Option<usize> {
    inner(|i| {
        if i.trust_in_flight {
            return None;
        }
        let mut f = [0u8; TRUST_FILE_MAX];
        let n = i.trust.take_file(&mut f)?;
        buf.get_mut(..n)?.copy_from_slice(&f[..n]);
        i.trust_in_flight = true;
        Some(n)
    })
}

/// The mesh loop's write result: a failed write is tried again.
pub fn trust_file_written(ok: bool) {
    inner(|i| {
        i.trust_in_flight = false;
        if !ok {
            i.trust.file_failed();
        }
    });
    if !ok {
        warn!("ota ble: {TRUST_PATH} not written; will retry");
    }
}

// --- The writer task ----------------------------------------------------------------------------

/// The running image was just confirmed: INFO's `unconfirmed` flag and its countdown go now,
/// not at the next idle refresh (which never comes while a session runs).
pub fn running_confirmed() {
    refresh_possible();
}

/// Reads again whether an update could be taken (`otadata`).
fn refresh_possible() {
    let p = ota::possible_now();
    let at = Instant::now().as_secs();
    inner(|i| {
        i.possible = p;
        i.possible_at_s = at;
    });
}

/// The heap ring for a session; `None` when the heap has no room.
fn new_ring() -> Option<Box<[u8]>> {
    let mut v = Vec::new();
    v.try_reserve_exact(RING_LEN).ok()?;
    v.resize(RING_LEN, 0);
    Some(v.into_boxed_slice())
}

/// The device behind the writer's steps.
struct Device;

impl Hw for Device {
    type Up = Upload;

    fn now_ms(&self) -> u64 {
        now_ms()
    }

    fn with_port<R>(&self, f: impl FnOnce(&mut Port, Option<&mut [u8]>) -> R) -> R {
        inner(|i| {
            let Inner { port, ring, .. } = i;
            f(port, ring.as_deref_mut())
        })
    }

    fn alloc_ring(&self) -> bool {
        let Some(ring) = new_ring() else {
            warn!("ota ble: no heap for the image ring");
            return false;
        };
        inner(|i| i.ring = Some(ring));
        true
    }

    fn free_ring(&self) {
        // Taken out under the lock, freed after it.
        drop(inner(|i| i.ring.take()));
    }

    fn check(&self, job: &Job) -> Result<PackageInfo, Reason> {
        ota::check_header(&job.header, job.file_len)
    }

    fn begin(&self, job: &Job, peer: PeerKey) -> Result<Upload, Reason> {
        ota::begin_ble(
            label_of(&peer),
            facts(Some(peer)),
            &job.header,
            job.file_len,
        )
        .inspect_err(|r| info!("ota ble: BEGIN refused: {}", r.as_str()))
    }

    fn id(&self, up: &Upload) -> u32 {
        up.id()
    }

    fn image_len(&self, up: &Upload) -> u32 {
        up.image_len()
    }

    fn may_continue(&self, up: &Upload) -> bool {
        let id = up.id();
        ota::with(|m| m.may_continue(id))
    }

    async fn write(&self, up: &mut Upload, b: &[u8]) -> Result<(), Reason> {
        up.write(b).await
    }

    async fn finish(&self, up: Upload) -> Result<(), Reason> {
        up.finish()
            .await
            .inspect_err(|r| info!("ota ble: image not staged: {}", r.as_str()))
    }

    fn abort(&self, up: Upload, r: Reason) {
        info!("ota ble: session ended: {}", r.as_str());
        up.abort(r);
    }

    fn refresh_possible(&self) {
        refresh_possible();
    }

    fn notify(&self, tick: bool) {
        if tick {
            inner(|i| i.tick_due = true);
        }
        OTA_NOTIFY.signal(());
    }
}

/// The writer: CHECK and BEGIN jobs one at a time, then the session's image (see the module
/// docs).
#[embassy_executor::task]
pub async fn writer_task() -> ! {
    refresh_possible();
    let hw = Device;
    let mut w: Writer<Upload> = Writer::new();
    let mut buf = [0u8; CHUNK];
    loop {
        select(WAKE.wait(), Timer::after_millis(1000)).await;
        if let Some(job) = inner(|i| i.port.take_job()) {
            w.job(&hw, &job);
        }
        if w.running() {
            w.pump(&hw, &mut buf).await;
        } else if Instant::now()
            .as_secs()
            .saturating_sub(inner(|i| i.possible_at_s))
            >= POSSIBLE_EVERY_S
        {
            refresh_possible();
        }
    }
}
