//! The Bluetooth upload (feature `handheld-ota`): the port behind em-app's update service, the
//! image ring, the writer task and the list of bonds trusted for updates.
//!
//! - The BLE task calls the port ([`BlePort`]) for every read and write of the service. Each
//!   call only parses, copies and queues, under one short lock: the session rules are
//!   [`crate::pure::handheld_ota::ble`], the install rules the update controller's
//!   ([`crate::handheld::ota`]).
//! - The writer task ([`writer_task`], on the main executor) does the slow work one job at a
//!   time: a CHECK or a BEGIN (the header and signature check), then the image from the ring
//!   into the inactive slot, then the read-back. The ring (8 KiB, on the heap) exists only while
//!   a session runs; the session ends when its link goes, on CANCEL, on a protocol violation,
//!   after a stall or the overall limit, and every such end counts against the Bluetooth gate.
//! - The trust list ([`TrustList`]) holds the bonds made while the stack ran with a passkey of
//!   the user's own; a BEGIN from any other bond is refused. It follows the bond store through
//!   em-app's bond events, and the mesh loop keeps it in [`TRUST_PATH`].
//!
//! Nothing here logs a passkey, a key, a bond's address or image bytes.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use em_app::ble::PeerId;
use em_app::ble::ota_port::{BleOtaPort, BondEvent, OTA_NOTIFY, OtaLink, set_ota_port};
use em_app::ble::ota_proto::{
    self as proto, Check, Ctrl, CtrlError, INFO_LEN, Info, STATUS_LEN, State as Wire, text16,
};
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
    DataOutcome, InfoFacts, Job, JobKind, MAX_TRUST, Notice, PeerKey, Port, RING_LEN, Refusal,
    StateView, TRUST_FILE_MAX, TRUST_PATH, TrustList, WINDOW, decode_trust, info_flags, max_chunk,
    newer_code, reason_code, source_code, state_code, trust_code, worth_notifying,
};
use crate::pure::handheld_ota::controller::{BleFacts, Source, State};
use crate::pure::handheld_ota::json::Reason;
use crate::pure::handheld_ota::ui_view::BleRowFacts;
use crate::reexport::alloc::boxed::Box;
use crate::reexport::alloc::vec::Vec;

const _: () = assert!(MAX_TRUST == em_app::ble::MAX_BONDS);
const _: () = assert!(RING_LEN as u32 == proto::WINDOW && WINDOW == proto::WINDOW);
const _: () = assert!(TRUST_FILE_MAX <= em_app::mesh_task::PLATFORM_FILE_MAX);

/// Bytes the writer takes out of the ring per flash write call.
const CHUNK: usize = 1024;
/// While idle, how often the writer reads again whether an update could be taken (a flash
/// read of `otadata`), seconds.
const POSSIBLE_EVERY_S: u64 = 30;
/// The running image is confirmed this long after the boot when it stays healthy.
const CONFIRM_AFTER_S: u64 = 60;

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

/// The label of a peer on the device: the last two octets of its address as shown (`4F:2A`).
const fn label_of(k: &PeerKey) -> [u8; 2] {
    [k[2], k[1]]
}

/// Records whether the stack started with the default passkey (from `chip::ble::start`, on
/// success only).
pub fn note_boot_passkey_default(default: bool) {
    BOOT_PASSKEY_DEFAULT.store(default, Ordering::Release);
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
    let queued = inner(|i| i.port.request(link.conn_id, peer, kind, file_len)).map_err(ctrl_err)?;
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
            window: WINDOW,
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
            Ctrl::Check { file_len } => job(link, JobKind::Check, file_len),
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
                        version: text16(&info.version),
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
        let keys = |stored: &[PeerId]| {
            let mut ids = heapless::Vec::<PeerKey, MAX_TRUST>::new();
            for p in stored.iter().take(MAX_TRUST) {
                // `take` keeps it within capacity.
                let _ = ids.push(key_of(*p));
            }
            ids
        };
        inner(|i| match e {
            BondEvent::Paired {
                id,
                trusted_now,
                stored,
            } => {
                i.trust.paired(key_of(id), trusted_now, &keys(stored));
                info!(
                    "ota ble: pairing {} for updates; {} bond(s) trusted",
                    if trusted_now {
                        "trusted"
                    } else {
                        "not trusted"
                    },
                    i.trust.marks().len()
                );
            }
            BondEvent::Stored(stored) => i.trust.stored(&keys(stored)),
            BondEvent::FactoryReset => {
                i.trust.factory_reset();
                info!("ota ble: factory reset; no bond is trusted for updates");
            }
        });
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

/// The writer: CHECK and BEGIN jobs one at a time, then the session's image (see the module
/// docs).
#[embassy_executor::task]
pub async fn writer_task() -> ! {
    refresh_possible();
    let mut up: Option<Upload> = None;
    let mut buf = [0u8; CHUNK];
    let mut last_tick = now_ms();
    loop {
        select(WAKE.wait(), Timer::after_millis(1000)).await;
        if let Some(job) = inner(|i| i.port.take_job()) {
            run_job(&job, &mut up).await;
        }
        if up.is_some() {
            pump(&mut up, &mut buf).await;
            let now = now_ms();
            if now.saturating_sub(last_tick) >= 1000 {
                last_tick = now;
                inner(|i| i.tick_due = true);
                OTA_NOTIFY.signal(());
            }
        } else if Instant::now()
            .as_secs()
            .saturating_sub(inner(|i| i.possible_at_s))
            >= POSSIBLE_EVERY_S
        {
            refresh_possible();
        }
    }
}

/// One CHECK or BEGIN.
async fn run_job(job: &Job, up: &mut Option<Upload>) {
    match job.kind {
        JobKind::Check => {
            let v = ota::check_header(&job.header, job.file_len);
            inner(|i| i.port.check_done(job, v));
        }
        JobKind::Begin => {
            refresh_possible();
            let Some(peer) = job.peer else {
                // A link without a stored bond: the gate refuses it.
                inner(|i| i.port.begin_refused(job, Reason::NotBonded));
                OTA_NOTIFY.signal(());
                return;
            };
            if up.is_some() {
                inner(|i| i.port.begin_refused(job, Reason::Busy));
                OTA_NOTIFY.signal(());
                return;
            }
            match ota::begin_ble(
                label_of(&peer),
                facts(Some(peer)),
                &job.header,
                job.file_len,
            ) {
                Ok(u) => {
                    let Some(ring) = new_ring() else {
                        warn!("ota ble: no heap for the image ring");
                        u.abort(Reason::Busy);
                        inner(|i| i.port.begin_refused(job, Reason::Busy));
                        OTA_NOTIFY.signal(());
                        return;
                    };
                    let (id, len, now) = (u.id(), u.image_len(), now_ms());
                    let ok = inner(|i| {
                        i.ring = Some(ring);
                        let ok = i.port.begin_done(job, id, len, now);
                        if !ok {
                            i.ring = None;
                        }
                        ok
                    });
                    if ok {
                        *up = Some(u);
                    } else {
                        u.abort(Reason::LinkLost);
                    }
                }
                Err(r) => {
                    info!("ota ble: BEGIN refused: {}", r.as_str());
                    inner(|i| i.port.begin_refused(job, r));
                }
            }
        }
    }
    OTA_NOTIFY.signal(());
}

/// Moves what the ring holds into the slot, and ends the session when it must.
async fn pump(up: &mut Option<Upload>, buf: &mut [u8; CHUNK]) {
    loop {
        let now = now_ms();
        let (abort, n, complete) = inner(|i| {
            let abort = i.port.tick(now);
            if abort.is_some() {
                return (abort, 0, false);
            }
            let Inner { port, ring, .. } = i;
            let n = ring.as_deref().map_or(0, |r| port.take(r, buf));
            let complete = port
                .session()
                .is_some_and(|s| s.taken == s.image_len && s.received == s.image_len);
            (None, n, complete)
        });
        if let Some(r) = abort {
            if let Some(u) = up.take() {
                u.abort(r);
            }
            info!("ota ble: session ended: {}", r.as_str());
            end_session();
            return;
        }
        let Some(u) = up.as_mut() else {
            end_session();
            return;
        };
        if n > 0 {
            if let Err(r) = u.write(&buf[..n]).await {
                // Dropping the upload ends the session with the write's reason.
                drop(up.take());
                info!("ota ble: image write failed: {}", r.as_str());
                end_session();
                return;
            }
            OTA_NOTIFY.signal(());
            continue;
        }
        if complete {
            if let Some(u) = up.take()
                && let Err(r) = u.finish().await
            {
                info!("ota ble: image not staged: {}", r.as_str());
            }
            end_session();
        }
        return;
    }
}

/// The session ended (the upload was dropped or finished): the ring goes.
fn end_session() {
    inner(|i| {
        i.port.session_ended();
        i.ring = None;
    });
    refresh_possible();
    OTA_NOTIFY.signal(());
}
